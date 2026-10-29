import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// What the app does when a live session DIES: the server took the connection, passed the probe,
// and then ended it, by a reset or by hanging up. The app has to leave the server either way.
//
// Apart from `electrum_failover` because an emulator's port bridge delivers the door's reset as
// a close, and this app answers a close by reconnecting to the SAME server: there the first
// step would fail for the reason the last one is expected to.
//
// Host only. Run: `./fsim test electrum_session_death`.

final _reconnectsToIt = ExpectedFailure(
  'the app leaves a server that hangs up on its session',
  fixedBy: 'electrum-review-1-fixes (f583d5bd9)',
);

/// How long the app is given to reach the other server. It backs off 2s before trying it.
const _leavesWithin = Duration(seconds: 20);

void _step(String what) {
  stdout.writeln('ELECTRUM_SESSION_DEATH_STEP: $what');
}

Future<void> main() async {
  if (skippedOnEmulator(
    'a session reset reaches an emulator app as a clean close, so it does not rotate',
  )) {
    return;
  }
  await SimHarness.runScenario('electrum_session_death', withRegtest: true, expectedToFail: _reconnectsToIt, (
    h,
  ) async {
    final faucet = await h.faucet();
    await h.createWallet(name: 'SimDeadSession');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'connected to the primary',
    );

    _step('rotate away from a dead session');
    // ---- adam's bug: a session that dies after the probe must rotate AWAY ----
    // The direction matters, and getting it backwards makes the test worthless. We are on the
    // PRIMARY, and the primary is the server `try_connect` tries FIRST by default — so a client
    // that simply retried would land right back on it and never notice. Only rotating away
    // produces the backup. (Asserting the mirror image — on the backup, expect the primary —
    // passes with or without the rotation, which is exactly what a mutation showed.)
    final beforeRotate = await acceptedBy(faucet, 'b');
    if (await faucet.electrumDropConnections('a') == 0) {
      throw StateError('expected a live primary session to kill');
    }
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'rotated to the backup after the primary session died',
      timeout: const Duration(seconds: 60),
    );
    if (await acceptedBy(faucet, 'b') <= beforeRotate) {
      throw StateError(
        'the app reports the backup without having connected to it',
      );
    }

    _step('past a hanging server');
    // ---- A server that accepts and never speaks ----
    // Distinct from `down`: the app spends its connect timeout before giving up, so this is the
    // case where a failover has to survive a SLOW failure rather than a fast one.
    //
    // We are on the backup, so it is the BACKUP's session that has to die: rotating away from it
    // is what sends the app to the hanging primary. Killing the primary's session instead touches
    // nothing the app is using, and the assertion below would pass without an attempt on `a`.
    await faucet.electrumSetMode('a', 'hang');
    final hangKnocks = await acceptedBy(faucet, 'a');
    final beforeHang = await acceptedBy(faucet, 'b');
    if (await faucet.electrumDropConnections('b') == 0) {
      throw StateError('expected a live backup session to kill');
    }
    // Waited for BEFORE the status: the status still reads "on the backup" until the app notices
    // its session died, so checking it first can pass before anything has happened.
    await nextAccept(faucet, 'a', after: hangKnocks);
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'failed over past a hanging primary',
      timeout: const Duration(seconds: 60),
    );
    if (await acceptedBy(faucet, 'b') <= beforeHang) {
      throw StateError(
        'the app reports the backup without having reconnected to it',
      );
    }

    _step('a session the server hangs up on');
    // From the PRIMARY again, for the first step's reason: reconnecting to the same server and
    // leaving it only look different from the server that is tried first.
    await faucet.electrumSetMode('a', 'tcp');
    if (await faucet.electrumDropConnections('b') == 0) {
      throw StateError('expected a live backup session to kill');
    }
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'back on the primary once the backup session died',
      timeout: const Duration(seconds: 60),
    );
    final before = (
      a: await acceptedBy(faucet, 'a'),
      b: await acceptedBy(faucet, 'b'),
    );
    if (await faucet.electrumCloseConnections('a') == 0) {
      throw StateError('expected a live primary session to close');
    }
    final sinceClosed = Stopwatch()..start();
    var st = await h.electrumStatus();
    while (!st.connectedTo(backup: true) &&
        sinceClosed.elapsed < _leavesWithin) {
      await Future<void>.delayed(const Duration(milliseconds: 200));
      st = await h.electrumStatus();
    }
    final after = (
      a: await acceptedBy(faucet, 'a'),
      b: await acceptedBy(faucet, 'b'),
    );
    final left = st.connectedTo(backup: true) && after.b > before.b;
    // The known defect is exactly one thing: back on the server that hung up, over a new
    // connection, with the backup never tried. Any other way of not reaching the backup is a
    // different failure.
    final cameBack =
        st.connectedTo(backup: false) &&
        after.a > before.a &&
        after.b == before.b;
    final observed =
        '${sinceClosed.elapsed.inSeconds}s after the primary hung up on the session: $st, '
        'connections accepted (a, b) $before -> $after';
    if (!left && !cameBack) throw StateError(observed);
    final known = await _reconnectsToIt.guard(() async {
      if (cameBack) {
        throw StateError(
          '$observed: the app reconnected to the server that hung up on it and never '
          'tried the backup',
        );
      }
    });
    await faucet.close();
    if (known) return;
    stdout.writeln(
      'ELECTRUM_SESSION_DEATH_OK: rotated away from a dead session, past a hanging '
      'primary, and away from a session the server hung up on',
    );
  });
}
