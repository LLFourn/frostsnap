import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// The connection failures we have actually shipped, driven against two real servers.
//
// Every case asserts the app's OWN view (`electrumStatus`), or a door's `accepted` count, rather
// than a consequence: "the balance eventually appeared" passes just as well when no failover
// happened, and a live connection count cannot tell a kept connection from a remade one.
//
// What the app does when a live session is RESET is `electrum_session_death`: an emulator's
// port bridge cannot deliver a reset, and everything here can run on one.
//
// Run: `./fsim test electrum_failover [--android]`.

/// Progress marker. This scenario drives many distinct connection states, several of which wait
/// on backoffs, so a timeout that cannot say WHICH one was running is nearly useless.
void _step(String what) {
  stdout.writeln('ELECTRUM_FAILOVER_STEP: $what');
}

Future<void> main() async {
  await Scenario.run('electrum_failover', withRegtest: true, (s) async {
    final faucet = await s.faucet();

    // The primary is down BEFORE the app exists. `runScenario` provisions the app before handing
    // the body its session, which is already too late to test what happens at startup — hence
    // `Scenario.run` and ordering the setup by hand.
    await faucet.electrumSetMode('a', 'down');
    final h = await s.provisionInstance(0, totalInstances: 1, deviceCount: 1);
    await h.createWallet(name: 'SimFailover');

    _step('1 startup failover to the backup');
    // ---- 1. musdom's bug: a broken primary must not stop the failover completing ----
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'connected to the backup while the primary is down',
    );
    // And the connection is a working one, not just a socket: a receive syncs over it.
    final address = await firstReceiveAddress(h, faucet);
    await faucet.fund(address, oneBtcSats);
    await h.waitFor(RegExp('Receiving'), timeout: const Duration(seconds: 90));
    await h.waitFor(
      RegExp(r'1\.00 000 000'),
      timeout: const Duration(seconds: 20),
    );

    _step('3 primary returns, stay on backup');
    // ---- 3. The primary comes back. We STAY on the backup ----
    // Pinning what we actually do, not what one might assume: nothing restores a preference for
    // the primary, so the app keeps the working connection it has. A future change to that
    // should be deliberate, and should have to edit this.
    await faucet.electrumSetMode('a', 'tcp');
    final acceptedByPrimary = await acceptedBy(faucet, 'a');
    await Future<void>.delayed(const Duration(seconds: 6));
    final still = await h.electrumStatus();
    if (!still.connectedTo(backup: true)) {
      throw StateError('expected to stay on the backup, got $still');
    }
    if (await acceptedBy(faucet, 'a') != acceptedByPrimary) {
      throw StateError(
        'the app connected to the primary just because it came back — '
        'if that is now intended, this case is what changes',
      );
    }

    _step('move to the primary');
    // ---- Get onto the PRIMARY, which is where the next two cases have to start ----
    // Nothing restores a preference for the primary by itself (case 3), so the backup is
    // switched off under the app; it then stays on the primary when the backup is re-enabled,
    // which is case 6's subject.
    await h.setElectrumEnabled('primary_only');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'moved to the primary when the backup was disabled',
    );
    await h.setElectrumEnabled('all');
    await Future<void>.delayed(const Duration(seconds: 2));

    _step('6 slot-toggle isolation');
    // ---- 6. The #508 regression: touching the OTHER slot must not disturb this connection ----
    // Only unit coverage of `reconnect_needed` existed for this. `accepted` makes it exact: a
    // teardown-and-reconnect shows up as a new connection to the primary, where sampling the
    // status for a momentary Disconnected is a race the test loses.
    // Settle on a connection first, so `before` is not read mid-reconnect.
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'settled on the primary before toggling',
    );
    final beforeToggle = await acceptedBy(faucet, 'a');
    // Toggled REPEATEDLY, and each half waited out rather than slept through. Correct code
    // reconnects zero times no matter how often the other slot is toggled, so repetition costs
    // a correct run nothing; a broken one has to keep its reconnect outside every one of these
    // windows to escape. A single 3s sleep did not: the same mutation was caught here once and
    // slipped past to be caught by a later case the next time.
    for (var i = 0; i < 3; i++) {
      await h.setElectrumEnabled('primary_only');
      await h.waitForElectrum(
        (st) => st.connectedTo(backup: false),
        describe: 'still on the primary with the backup disabled (round $i)',
      );
      await h.setElectrumEnabled('all');
      await h.waitForElectrum(
        (st) => st.connectedTo(backup: false),
        describe: 'still on the primary with the backup re-enabled (round $i)',
      );
      if (await acceptedBy(faucet, 'a') != beforeToggle) {
        throw StateError(
          'toggling the backup slot reconnected the primary (round $i) — a live '
          'connection was torn down for a change that did not affect it',
        );
      }
    }

    _step('8 silent server');
    // ---- 8. A server that stops answering without closing: only the keep-alive can tell ----
    // Not a reset and not a refused connect (case 1). The socket stays open and says nothing,
    // so a client that waits to be told its session ended waits for good. The ping goes out
    // every 21s and gets 3s to be answered.
    final beforeSilence = await acceptedBy(faucet, 'b');
    if (await faucet.electrumStallConnections('a') == 0) {
      throw StateError('expected a live primary session to stall');
    }
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'on the backup after the primary went silent',
      timeout: const Duration(seconds: 45),
    );
    if (await acceptedBy(faucet, 'b') <= beforeSilence) {
      throw StateError(
        'the app reports the backup without having connected to it',
      );
    }

    _step('5 both down, still retrying');
    // ---- 5. Both gone: settle on disconnected, keep retrying, raise NO Flutter error ----
    await faucet.electrumSetMode('a', 'down');
    await faucet.electrumSetMode('b', 'down');
    await h.waitForElectrum(
      (st) => st.state == 'disconnected',
      describe: 'disconnected with both servers down',
      timeout: const Duration(seconds: 60),
    );
    // Still TRYING, not parked: the retry loop keeps knocking on both doors.
    final knocksA = await acceptedBy(faucet, 'a');
    final knocksB = await acceptedBy(faucet, 'b');
    await Future<void>.delayed(const Duration(seconds: 8));
    if (await acceptedBy(faucet, 'a') <= knocksA &&
        await acceptedBy(faucet, 'b') <= knocksB) {
      throw StateError(
        'the app stopped retrying while both servers were down — it would never '
        'notice either coming back',
      );
    }

    _step('7 usable with no chain');
    // ---- 7. A wallet with no chain connection stays usable and raises nothing hidden ----
    // Any Flutter error here fails the scenario through the harness's own checking, which is
    // what makes this worth driving. Spending in this state is `electrum_spend_offline`.
    await h.tap(RegExp('Receive'));
    await h.waitFor('Later');
    await h.tap('Later');
    await h.waitFor(RegExp('Share Address'));
    await h.dismissSheetOrDialog();

    _step('recovery');
    // ---- Recovery: one door back is enough, and the backup is as good as the primary ----
    await faucet.electrumSetMode('b', 'tcp');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'reconnected once the backup came back',
      timeout: const Duration(seconds: 60),
    );
    // Recovered to a WORKING connection, not just a status: a receive made now arrives.
    await faucet.fund(address, oneBtcSats);
    await h.waitFor(
      RegExp(r'2\.00 000 000'),
      timeout: const Duration(seconds: 90),
    );

    await faucet.close();
    stdout.writeln(
      'ELECTRUM_FAILOVER_DRIVE_OK: startup failover, slot-toggle isolation, silent server, '
      'both-down retry, recovery through the backup',
    );
  });
}
