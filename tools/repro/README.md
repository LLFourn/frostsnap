# repro

`repro` rebuilds the Frostsnap desktop app from a commit of its public source, with its toolchain
pinned, so that independent builds of a commit come out byte for byte the same. A match with a
release's published unsigned manifest shows that you reproduced the publisher's unsigned build, for
that platform and architecture, from that source.

## Checking a release

**No published release can be checked yet.** Releases so far were built without `repro`, and their
tags don't contain it. The first one you can check is a release built with `repro` that publishes its
unsigned build's `manifest` beside the signed downloads. A signed bundle can't be compared directly:
signing adds signatures to the app's files, so it never matches an unsigned build.

For such a release, you need its tag, its signed `firmware.bin` and its unsigned `manifest`:

```sh
git clone https://github.com/frostsnap/frostsnap && cd frostsnap
git checkout <tag>
cargo build --release --manifest-path tools/repro/Cargo.toml
alias repro=$PWD/tools/repro/target/release/repro
repro verify macos --commit <tag> --firmware firmware.bin --out ~/repro-out --against manifest
repro verify linux --commit <tag> --firmware firmware.bin --out ~/repro-out --against manifest
```

`verify` builds the commit from scratch, then compares the result with `--against`, an unsigned
bundle or its manifest. It exits 0 only if both have the same paths, every file has the same bytes
and permission bits, and every symlink the same target. Otherwise it lists the entries that differ.

`repro build` makes the same build without comparing. It writes the bundle, its `manifest` (one line
per entry: path, type, and a file's mode and sha256 or a symlink's target) and `build.env` (what
went in) to `--out`. `repro compare <a> <b>` compares two bundles or manifests.

A build takes 10 to 30 minutes, and needs about 15 GB of disk and a network connection. It always
bundles the release's signed firmware, and checks its secure-boot signature first, as the release
build does.

### What you need

**macOS** (Apple silicon):
- Rust 1.95.0: `rustup toolchain install 1.95.0`. `repro` checks the `rustc` on your `PATH` and
  stops if it is a different version.
- The Xcode named in `macos.toml`, installed at the path given there (`/Applications/Xcode_27.1.app`,
  where GitHub's `xcode-27` image keeps it). `repro xcode-hash /Applications/Xcode_27.1.app` prints
  the hash it must match.

**Linux**, any distribution:
- `bubblewrap`, and unprivileged user namespaces (on by default almost everywhere). Arch:
  `pacman -S bubblewrap`. Debian or Ubuntu: `apt install bubblewrap uidmap`.
- A subordinate uid and gid range for your user, of at least 65535 ids, in `/etc/subuid` and
  `/etc/subgid`, and `newuidmap`/`newgidmap`. Most distributions set this up for every user; if not,
  `sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER`.
- On Ubuntu 23.10 and later, AppArmor blocks unprivileged user namespaces:
  `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`.
- `curl`, `tar` and `git`, and Rust to build `repro` itself.
- The build is for the machine's own architecture, `x86_64` or `aarch64`; `--arch` picks the other
  one if the machine can run its binaries.

**A Mac building Linux:** `tools/repro/linux/lima.yaml` makes a Lima VM with everything above, for
`aarch64`, and `x86_64` through Rosetta.

## What it checks, and what it trusts

Every build reinstalls its tools from re-checked downloads into one fixed path, and runs every build
command with a fixed, minimal environment, so nothing from your shell or from a previous build
reaches it. The source comes from `git archive <commit>`, not your checkout. What the build still
takes from the machine differs by platform:

| | Checked by hash | Checked by version only | The machine's own |
|---|---|---|---|
| Both | Flutter (by git commit), its Dart SDK and engine downloads; the code generators; every crate and Dart package, through the source's lockfiles | | `curl`, `tar` and `git`, which fetch and unpack inputs that are then checked |
| macOS | Xcode's whole installed tree; CocoaPods and each of its gems | Rust (`rustc --version`, which names its commit); the system Ruby | macOS itself, and the tools the build runs from it (`plutil`, `ditto`, `unzip`, `xcrun`). Only its OS build number is known to reach the app, and that is overwritten. |
| Linux | The Ubuntu base image, every package from one snapshot of the Ubuntu archive, and the complete installed package set; Rust's toolchain | | The kernel, bubblewrap, and for `--arch` the emulator that runs the other architecture |

Leaks found in a plain build are closed: the Xcode install path and the builder's macOS version
written into the app, another Xcode component taking over the Swift toolchain, Rust standard-library
paths that name your home directory, an object file's timestamp in the Dart snapshot's build ID, and
tools fetched at build time with no lockfile.

## What it doesn't prove

- **Signed releases.** `verify` compares your build with the published unsigned manifest only. It
  never reads the signed download, so a match says nothing about it: a swapped signed app beside the
  same manifest verifies the same. Linking the signed app to the manifest is a separate check, such
  as moving its signatures onto your build, which the tool doesn't do.
- **That the source is safe.** It proves the app matches the source, not that the source does what it
  should.
- **The toolchain.** Xcode, Flutter, Rust, Ubuntu's packages and the machine's own tools above are
  trusted as their publishers ship them.
- **The firmware.** The app bundles the release's `firmware.bin`, whose secure-boot signature is
  checked. Reproducing the firmware itself is a separate build (`just build-deterministic`).
- **Every platform.** Only macOS (arm64) and Linux (x86_64 and aarch64) are covered. The macOS build
  is arm64 only, because Xcode 27 can't build a universal app with Flutter 3.38.5.

## Config

All pins live beside the tool. Changing a version means changing its pin; anything that doesn't
match is refused.

| File | Pins |
|---|---|
| `repro.toml` | The build root, the Rust version (it must equal `rust-toolchain.toml`), Flutter (version, commit, Dart SDK and engine downloads, the lockfile for Flutter's own tools in `locks/`), and the code generators built with `cargo install`. |
| `macos.toml` | Xcode's path, build and tree hash; the system Ruby's version; and CocoaPods with its complete set of gems. |
| `linux.toml` | Ubuntu's base image per architecture, the archive snapshot, the packages and their versions, the hash of the installed package set per architecture, and Rust's toolchain per architecture. |

The fixed root is `/var/tmp/frostsnap-repro`. `repro clean` empties it apart from its download store;
`repro clean --downloads` removes everything.
