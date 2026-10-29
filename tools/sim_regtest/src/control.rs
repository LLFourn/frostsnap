//! The faucet control socket: a unix-socket server that exposes the [`Regtest`] faucet over a
//! JSON line protocol, so the Dart `./fsim` layer can drive it (fund the app's wallet, mine,
//! query balance). The regtest faucet keeps its own control socket (it is NOT a device transport —
//! the device-input sockets were retired in app-channel-only-device-driving).
//!
//! Protocol: one JSON request object per line, one JSON reply object per line.
//! ```text
//!   {"cmd":"electrum_url"}                  -> {"ok":true,"url":"tcp://127.0.0.1:PORT"}  (front door `a`)
//!   {"cmd":"p2p_addr"}                      -> {"ok":true,"addr":"127.0.0.1:PORT"}  (BIP157 peer)
//!   {"cmd":"faucet_address"}                -> {"ok":true,"address":"bcrt1..."}
//!   {"cmd":"balance"}                       -> {"ok":true,"sat":N}
//!   {"cmd":"address_balance","address":"bcrt1.."} -> {"ok":true,"sat":N}  (electrs, confirmed)
//!   {"cmd":"height"}                         -> {"ok":true,"height":N}
//!   {"cmd":"fund","address":"bcrt1..","sats":N} -> {"ok":true,"txid":"<hex>"}   (UNCONFIRMED)
//!   {"cmd":"mine","blocks":N}               -> {"ok":true}
//!   {"cmd":"watch_descriptor","descriptor":"tr(..)#cks"} -> {"ok":true}
//!   {"cmd":"rpc","method":"<name>","params":[..]} -> {"ok":true,"result":<json>}   (raw bitcoind RPC)
//!   {"cmd":"create_psbt","address":"bcrt1..","sats":N}   -> {"ok":true,"psbt":"<base64>"}
//!   {"cmd":"ping"}                          -> {"ok":true,"pid":PID}
//!   {"cmd":"down"}                          -> {"ok":true,"down":true}   (then serve returns)
//! ```
//!
//! The electrum front doors (see [`crate::electrum`]) — `a` and `b` are the app's two
//! "servers", `c` is a healthy one it is not configured with:
//! ```text
//!   {"cmd":"electrum_list"}
//!     -> {"ok":true,"servers":[{"id":"a","url":"tcp://127.0.0.1:P","mode":"tcp",
//!                               "identity":null,"fingerprint":null,"connections":0,
//!                               "accepted":0}, ..]}
//!   {"cmd":"electrum_set_mode","id":"a","mode":"tcp"|"down"|"hang"}   -> {"ok":true,"url":".."}
//!   {"cmd":"electrum_set_mode","id":"a","mode":"tls","identity":"a1"
//!    [,"shape":"normal"|"expired"|"wrong_host"|"signed_by"][,"issuer":"a1"]}
//!                                                                    -> {"ok":true,"url":"ssl://.."}
//!   {"cmd":"electrum_drop_connections","id":"a"}         -> {"ok":true,"dropped":N}
//!   {"cmd":"electrum_stall_connections","id":"a"}        -> {"ok":true,"stalled":N}
//!   {"cmd":"electrum_close_connections","id":"a"}        -> {"ok":true,"closed":N}
//!   {"cmd":"electrum_release_connections","id":"a"}      -> {"ok":true,"held_ms":[MS, ..]}
//! ```
//! `identity` NAMES a certificate; `shape` says how to mint it the first time that name is
//! used and is an error if the name already exists as something else. The url comes back
//! because the scheme changes with the mode, and the test needs the exact string to type into
//! the app's Edit Server dialog. `down` drops connections rather than refusing them — a door
//! never releases its port, see [`crate::electrum::accept_loop`].
//! Anything malformed/unknown -> `{"ok":false,"error":"..."}`.
//!
//! Single-threaded + serial (one connection at a time): the faucet is low-throughput and its
//! ops mutate one chain, so there are no handler threads holding references — the caller keeps
//! sole ownership of [`Regtest`], which drops (and reaps bitcoind/electrs) the moment `serve`
//! returns. Clients (the `./fsim` forwarder, the tray) send a command and close, so serial
//! handling is not a bottleneck.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{anyhow, Context};
use serde_json::{json, Value};

use crate::{IdentitySpec, Mode, Regtest, Shape};

/// How often the accept loop wakes to check `stop` while idle.
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// Bind the faucet control socket as a SINGLETON, refusing to clobber a backend already live at
/// `path`. The shared-node invariant is "one backend per well-known socket, attachable + cleanly
/// teardownable"; unconditionally unlinking the socket would orphan a running node (its
/// bitcoind/electrs stay alive but unreachable). So: if `bind` fails because the path exists, we
/// probe it — a successful `connect` means a live listener (the kernel accepts into the backlog
/// even before it calls `accept`, so this also catches a backend still in `Regtest::start`), and
/// we bail; only a stale file (connect refused) is removed and rebound. Call this BEFORE spawning
/// the node so two concurrent `regtest up` invocations can't both start one — the loser fails to
/// bind here and exits before touching bitcoind/electrs.
pub fn bind_control_socket(path: &str) -> anyhow::Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(_) => {
            if UnixStream::connect(path).is_ok() {
                anyhow::bail!(
                    "a regtest backend is already running at {path}; attach to it or shut it down first"
                );
            }
            std::fs::remove_file(path)
                .with_context(|| format!("remove stale control socket {path}"))?;
            UnixListener::bind(path).with_context(|| format!("bind control socket {path}"))
        }
    }
}

/// Serve the faucet control protocol on `listener` until `stop` is set (by a `down` command or
/// by the caller, e.g. on a signal). Runs on the calling thread; `regtest` stays owned by the
/// caller so it drops — reaping the child processes — right after this returns.
pub fn serve(regtest: &Regtest, listener: &UnixListener, stop: &AtomicBool) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => handle_conn(stream, regtest, stop)?,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(ACCEPT_POLL),
            Err(_) => break,
        }
    }
    Ok(())
}

fn handle_conn(stream: UnixStream, regtest: &Regtest, stop: &AtomicBool) -> std::io::Result<()> {
    // The listener is non-blocking for accept-polling; the accepted stream must block so
    // `read_line` waits for the next command instead of spinning.
    stream.set_nonblocking(false)?;
    let read_half = stream.try_clone()?;
    let mut writer = stream;
    for line in BufReader::new(read_half).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let (reply, shutdown) = dispatch(&line, regtest);
        if writeln!(writer, "{reply}").is_err() || writer.flush().is_err() {
            break;
        }
        if shutdown {
            stop.store(true, Ordering::Relaxed);
            break;
        }
    }
    Ok(())
}

/// Dispatch one request line. Returns the reply and whether to shut the server down (`down`).
fn dispatch(line: &str, regtest: &Regtest) -> (Value, bool) {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return (err(format!("invalid json: {e}")), false),
    };

    let result: anyhow::Result<(Value, bool)> = (|| match req.get("cmd").and_then(Value::as_str) {
        // `pid` is the AUTHORITATIVE owner token: only the process that won `bind_control_socket`
        // serves, so its PID identifies the live backend. A Dart spawner compares this against the
        // child it started to decide whether it owns the node (and may tear it down) or merely
        // attached to a concurrent winner's.
        Some("ping") => Ok((json!({"ok": true, "pid": std::process::id()}), false)),
        Some("electrum_url") => Ok((json!({"ok": true, "url": regtest.electrum_url()}), false)),
        Some("p2p_addr") => Ok((json!({"ok": true, "addr": regtest.p2p_addr()}), false)),
        Some("faucet_address") => Ok((
            json!({"ok": true, "address": regtest.faucet_address()?}),
            false,
        )),
        Some("balance") => Ok((
            json!({"ok": true, "sat": regtest.faucet_balance_sat()?}),
            false,
        )),
        Some("address_balance") => {
            let address = req
                .get("address")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing/invalid string field `address`"))?;
            Ok((
                json!({"ok": true, "sat": regtest.electrs_address_balance_sat(address)?}),
                false,
            ))
        }
        Some("height") => Ok((json!({"ok": true, "height": regtest.block_height()}), false)),
        Some("mine") => {
            let blocks = req.get("blocks").and_then(Value::as_u64).unwrap_or(1) as usize;
            regtest.mine(blocks)?;
            Ok((json!({"ok": true}), false))
        }
        Some("fund") => {
            let address = req
                .get("address")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing/invalid string field `address`"))?;
            let sats = req
                .get("sats")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("missing/invalid integer field `sats`"))?;
            let txid = regtest.fund(address, sats)?;
            Ok((json!({"ok": true, "txid": txid}), false))
        }
        Some("rpc") => {
            let method = req
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing/invalid string field `method`"))?;
            let params = match req.get("params") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(params)) => params.clone(),
                Some(_) => return Err(anyhow!("`params` must be an array")),
            };
            Ok((
                json!({"ok": true, "result": regtest.rpc(method, &params)?}),
                false,
            ))
        }
        Some("watch_descriptor") => {
            let descriptor = req
                .get("descriptor")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing/invalid string field `descriptor`"))?;
            regtest.watch_descriptor(descriptor)?;
            Ok((json!({"ok": true}), false))
        }
        Some("create_psbt") => {
            let address = req
                .get("address")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing/invalid string field `address`"))?;
            let sats = req
                .get("sats")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("missing/invalid integer field `sats`"))?;
            Ok((
                json!({"ok": true, "psbt": regtest.create_psbt(address, sats)?}),
                false,
            ))
        }
        Some("electrum_list") => {
            let servers: Vec<Value> = regtest
                .electrum()
                .doors()
                .iter()
                .map(|door| {
                    let identity = door.identity();
                    json!({
                        "id": door.id(),
                        "url": door.url(),
                        "mode": door.mode().as_str(),
                        "identity": identity.as_ref().map(|(name, _)| name.clone()),
                        "fingerprint": identity.as_ref().map(|(_, fp)| fp.clone()),
                        "connections": door.connection_count(),
                        "accepted": door.accepted_count(),
                    })
                })
                .collect();
            Ok((json!({"ok": true, "servers": servers}), false))
        }
        Some("electrum_set_mode") => {
            let door = regtest.electrum().door(str_field(&req, "id")?)?;
            let mode = str_field(&req, "mode")?;
            let (mode, spec) = match mode {
                "tcp" => (Mode::Tcp, None),
                "down" => (Mode::Down, None),
                "hang" => (Mode::Hang, None),
                "tls" => {
                    let name = str_field(&req, "identity")
                        .context("mode `tls` needs an `identity` to present")?
                        .to_string();
                    let shape = match req.get("shape").and_then(Value::as_str) {
                        Some(shape) => Shape::parse(shape)?,
                        None => Shape::Normal,
                    };
                    let issuer = req.get("issuer").and_then(Value::as_str).map(str::to_owned);
                    (
                        Mode::Tls(name.clone()),
                        Some(IdentitySpec {
                            name,
                            shape,
                            issuer,
                        }),
                    )
                }
                other => return Err(anyhow!("unknown electrum mode `{other}`")),
            };
            Ok((
                json!({"ok": true, "url": door.set_mode(mode, spec)?}),
                false,
            ))
        }
        Some("electrum_drop_connections") => {
            let door = regtest.electrum().door(str_field(&req, "id")?)?;
            Ok((
                json!({"ok": true, "dropped": door.drop_connections()}),
                false,
            ))
        }
        Some("electrum_stall_connections") => {
            let door = regtest.electrum().door(str_field(&req, "id")?)?;
            Ok((
                json!({"ok": true, "stalled": door.stall_connections()}),
                false,
            ))
        }
        Some("electrum_release_connections") => {
            let door = regtest.electrum().door(str_field(&req, "id")?)?;
            let held_ms: Vec<u64> = door
                .release_connections()
                .iter()
                .map(|held| held.as_millis() as u64)
                .collect();
            Ok((json!({"ok": true, "held_ms": held_ms}), false))
        }
        Some("electrum_close_connections") => {
            let door = regtest.electrum().door(str_field(&req, "id")?)?;
            Ok((
                json!({"ok": true, "closed": door.close_connections()}),
                false,
            ))
        }
        Some("down") => Ok((json!({"ok": true, "down": true}), true)),
        Some(other) => Err(anyhow!("unknown cmd: {other}")),
        None => Err(anyhow!("missing `cmd`")),
    })();

    match result {
        Ok(reply) => reply,
        Err(e) => (err(e.to_string()), false),
    }
}

/// A required string field, named in the error so a malformed request says which one.
fn str_field<'a>(req: &'a Value, name: &str) -> anyhow::Result<&'a str> {
    req.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing/invalid string field `{name}`"))
}

fn err(message: String) -> Value {
    json!({"ok": false, "error": message})
}

#[cfg(test)]
mod tests {
    use super::*;
    use electrsd::electrum_client::ElectrumApi;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

    // Per process: several worktrees run these tests at once on one machine, and a fixed name let
    // one run's live socket fail another's "stale socket is reclaimed" check.
    fn temp_socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{}-{name}", std::process::id()))
    }

    // The control socket is a SINGLETON: bind_control_socket refuses to clobber a LIVE backend
    // (so a second `regtest up` can't orphan the first's node), but reclaims a stale socket file.
    // Light — no node spawned.
    #[test]
    fn bind_control_socket_is_a_singleton() {
        let path = temp_socket("sim_regtest_singleton_test.sock");
        let _ = std::fs::remove_file(&path);
        let path = path.to_str().unwrap();

        // Fresh path: binds.
        let live = bind_control_socket(path).expect("first bind");
        // A second bind while the first is live: refused (don't clobber the running backend).
        assert!(
            bind_control_socket(path).is_err(),
            "must refuse a live socket"
        );

        // Drop the listener -> the socket FILE is now stale (no listener); bind reclaims it.
        drop(live);
        let reclaimed = bind_control_socket(path).expect("rebind over a stale socket");
        drop(reclaimed);
        let _ = std::fs::remove_file(path);
    }

    // Spawns a REAL regtest bitcoind + electrs and proves BOTH the lib faucet API (matured
    // balance, electrs synced to the tip, fund a regtest address — the require_network guard)
    // AND the control socket (round-trips every command, including `down` to stop the server).
    // Heavy (spawns processes); only runs under `cargo test -p sim_regtest` (the crate is not
    // in the workspace default-members).
    #[test]
    fn faucet_lib_and_control_socket() {
        let regtest = Regtest::start().expect("spawn regtest node");

        // ---- direct lib API (guards the regtest-network + electrs-sync invariants) ----
        assert!(
            regtest.faucet_balance_sat().expect("balance") > 0,
            "faucet should have matured coins"
        );
        assert!(
            regtest.electrs_tip_height().expect("tip") >= 101,
            "electrs should be synced to the mined tip"
        );
        let filter_index = regtest.rpc("getindexinfo", &[]).expect("getindexinfo");
        assert!(
            filter_index.get("basic block filter index").is_some(),
            "bitcoind must index compact block filters for BIP157 peers: {filter_index}"
        );
        let services = regtest.rpc("getnetworkinfo", &[]).expect("getnetworkinfo")
            ["localservicesnames"]
            .clone();
        assert!(
            services
                .as_array()
                .unwrap()
                .contains(&json!("COMPACT_FILTERS")),
            "bitcoind must advertise compact filters to peers: {services}"
        );
        let target = regtest.faucet_address().expect("regtest address");
        // fund broadcasts an UNCONFIRMED tx: it returns a txid but must NOT advance the chain, and
        // (since fund waits for indexing) electrs must already see it as unconfirmed before mine.
        let height_before = regtest.block_height();
        let funded = regtest.fund(&target, 100_000).expect("fund");
        assert_eq!(funded.len(), 64, "fund returns a hex txid");
        assert_eq!(
            regtest.block_height(),
            height_before,
            "fund must not mine — the receive stays unconfirmed until mine"
        );
        let unconfirmed = regtest
            .electrs_tx_height(&target, &funded)
            .expect("electrs query")
            .expect("funded tx must be visible to electrs before any mine");
        assert!(
            unconfirmed <= 0,
            "funded tx must be unconfirmed in electrs, got height {unconfirmed}"
        );
        regtest.mine(1).expect("mine");
        assert_eq!(
            regtest.block_height(),
            height_before + 1,
            "mine advances the chain height"
        );
        // electrs can advance its header tip before its per-script index reflects the new block,
        // so poll until the tx reads confirmed (height > 0) rather than checking once.
        let mut confirmed = 0;
        for _ in 0..50 {
            confirmed = regtest
                .electrs_tx_height(&target, &funded)
                .expect("electrs query")
                .unwrap_or(0);
            if confirmed > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            confirmed > 0,
            "after mine the tx should confirm in electrs within ~10s, got height {confirmed}"
        );
        // The per-address (electrs) balance is scoped to `target` and so reflects exactly the
        // funded amount — coinbase to the faucet's OWN address does not pollute it.
        assert_eq!(
            regtest
                .electrs_address_balance_sat(&target)
                .expect("address balance"),
            100_000,
            "electrs address balance must be exactly the confirmed amount funded to it"
        );
        assert!(regtest.electrum_url().starts_with("tcp://127.0.0.1:"));

        // ---- the front door is transparent to a REAL electrum client ----
        // The fast tests in `electrum` prove the modes against an echo backend; only this one
        // proves a door in front of actual electrs still speaks electrum. Every door, because
        // each is its own listener.
        for door in regtest.electrum().doors() {
            let url = door.url();
            let authority = url.split_once("://").unwrap().1;
            let through_door = electrsd::electrum_client::raw_client::RawClient::new(
                authority,
                Some(Duration::from_secs(10)),
            )
            .unwrap_or_else(|e| panic!("electrum client via door `{}` ({url}): {e}", door.id()));
            assert_eq!(
                through_door
                    .block_headers_subscribe()
                    .unwrap_or_else(|e| panic!("headers via door `{}`: {e}", door.id()))
                    .height,
                regtest.electrs_tip_height().expect("tip"),
                "door `{}` must report the same tip as electrs itself",
                door.id()
            );
        }

        // ---- control socket round-trip ----
        let sock = temp_socket("sim_regtest_control_test.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind control socket");
        let stop = Arc::new(AtomicBool::new(false));

        // The client runs on its own thread (only socket I/O, no Regtest access); `serve` runs
        // on this thread and returns once the client sends `down`.
        let client = {
            let sock = sock.clone();
            let target = target.clone();
            thread::spawn(move || -> Vec<Value> {
                let stream = UnixStream::connect(&sock).expect("connect control socket");
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut call = |line: &str| -> Value {
                    writeln!(writer, "{line}").unwrap();
                    writer.flush().unwrap();
                    let mut reply = String::new();
                    reader.read_line(&mut reply).unwrap();
                    serde_json::from_str(&reply).unwrap()
                };
                vec![
                    call(r#"{"cmd":"ping"}"#),
                    call(r#"{"cmd":"electrum_url"}"#),
                    call(r#"{"cmd":"balance"}"#),
                    call(r#"{"cmd":"height"}"#),
                    call(&format!(
                        r#"{{"cmd":"fund","address":"{target}","sats":50000}}"#
                    )),
                    call(r#"{"cmd":"mine","blocks":2}"#),
                    call(&format!(
                        r#"{{"cmd":"address_balance","address":"{target}"}}"#
                    )),
                    call(r#"{"cmd":"rpc","method":"getblockcount","params":[]}"#),
                    call(r#"{"cmd":"rpc","method":"definitelynotanrpc"}"#),
                    call(r#"{"cmd":"electrum_list"}"#),
                    call(r#"{"cmd":"electrum_set_mode","id":"b","mode":"tls","identity":"b1"}"#),
                    call(r#"{"cmd":"electrum_list"}"#),
                    call(r#"{"cmd":"electrum_drop_connections","id":"a"}"#),
                    call(r#"{"cmd":"electrum_stall_connections","id":"a"}"#),
                    call(r#"{"cmd":"electrum_release_connections","id":"a"}"#),
                    call(r#"{"cmd":"electrum_close_connections","id":"a"}"#),
                    call(r#"{"cmd":"electrum_set_mode","id":"a","mode":"nonsense"}"#),
                    call(r#"{"cmd":"nope"}"#),
                    call(r#"{"cmd":"p2p_addr"}"#),
                    call(r#"{"cmd":"down"}"#),
                ]
            })
        };

        serve(&regtest, &listener, &stop).expect("serve");
        let replies = client.join().expect("client thread");

        assert_eq!(replies[0]["ok"], json!(true), "ping");
        assert_eq!(
            replies[0]["pid"].as_u64(),
            Some(std::process::id() as u64),
            "ping reports the serving process's pid (the owner token)"
        );
        assert!(
            replies[1]["url"]
                .as_str()
                .unwrap()
                .starts_with("tcp://127.0.0.1:"),
            "electrum_url: {:?}",
            replies[1]
        );
        assert!(replies[2]["sat"].as_u64().unwrap() > 0, "balance");
        assert!(
            replies[3]["height"].as_u64().unwrap() >= 101,
            "height: {:?}",
            replies[3]
        );
        assert_eq!(replies[4]["txid"].as_str().unwrap().len(), 64, "fund txid");
        assert_eq!(replies[5]["ok"], json!(true), "mine");
        // 100_000 (lib section) + 50_000 (just funded) confirmed to `target`, coinbase-free.
        assert_eq!(
            replies[6]["sat"].as_u64(),
            Some(150_000),
            "address_balance: {:?}",
            replies[6]
        );
        // The passthrough's envelope must carry a NON-OBJECT result verbatim…
        assert_eq!(replies[7]["ok"], json!(true), "rpc: {:?}", replies[7]);
        assert!(
            replies[7]["result"].as_u64().unwrap() >= 103,
            "rpc getblockcount returns the bare number: {:?}",
            replies[7]
        );
        // …and a Core-side failure must surface as the normal error reply.
        assert_eq!(
            replies[8]["ok"],
            json!(false),
            "unknown rpc method is a clean error: {:?}",
            replies[8]
        );
        assert!(
            replies[8]["error"]
                .as_str()
                .unwrap()
                .contains("definitelynotanrpc"),
            "the error names the failing method: {:?}",
            replies[8]
        );
        // Every door is listed, `a` first, each with the url the app would be pointed at.
        let servers = replies[9]["servers"].as_array().expect("electrum_list");
        assert_eq!(servers.len(), 3, "three front doors: {:?}", replies[9]);
        assert_eq!(servers[0]["id"], json!("a"));
        assert_eq!(servers[1]["id"], json!("b"));
        assert_eq!(servers[2]["id"], json!("c"));
        assert_eq!(servers[0]["mode"], json!("tcp"));
        assert_eq!(
            servers[0]["fingerprint"],
            json!(null),
            "a plaintext door presents no certificate"
        );
        // Serving TLS changes the scheme and starts reporting the identity, so a test can
        // assert the app was shown THIS certificate.
        assert!(
            replies[10]["url"].as_str().unwrap().starts_with("ssl://"),
            "tls url: {:?}",
            replies[10]
        );
        let after = replies[11]["servers"].as_array().unwrap();
        assert_eq!(after[1]["mode"], json!("tls"));
        assert_eq!(after[1]["identity"], json!("b1"));
        assert_eq!(
            after[1]["fingerprint"].as_str().map(str::len),
            Some(64),
            "fingerprint is a hex sha256: {:?}",
            after[1]
        );
        assert_eq!(after[0]["mode"], json!("tcp"), "door `a` is untouched");
        assert!(
            replies[12]["dropped"].as_u64().is_some(),
            "drop_connections reports a count: {:?}",
            replies[12]
        );
        assert!(
            replies[13]["stalled"].as_u64().is_some(),
            "stall_connections reports a count: {:?}",
            replies[13]
        );
        assert!(
            replies[14]["held_ms"].is_array(),
            "release_connections reports how long each was held: {:?}",
            replies[14]
        );
        assert!(
            replies[15]["closed"].as_u64().is_some(),
            "close_connections reports a count: {:?}",
            replies[15]
        );
        assert_eq!(
            replies[16]["ok"],
            json!(false),
            "an unknown mode is a clean error, not a door left half-changed: {:?}",
            replies[16]
        );
        assert_eq!(
            replies[17]["ok"],
            json!(false),
            "unknown cmd is a clean error"
        );
        assert_eq!(
            replies[18]["addr"].as_str(),
            Some(regtest.p2p_addr().as_str()),
            "p2p_addr: {:?}",
            replies[18]
        );
        assert_eq!(replies[19]["down"], json!(true), "down");

        let _ = std::fs::remove_file(&sock);
    }
}
