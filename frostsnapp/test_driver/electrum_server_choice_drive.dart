import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// The user's own say over the connection: which servers may be used at all, and which one to
// use now. The Server Status sheet (the wallet's chain-status icon) is tapped for real; the
// enable switches are set through the settings API.
//
// Run: `./fsim test electrum_server_choice [--android]`.

final _choiceWaits = ExpectedFailure(
  'choosing a server interrupts a connect attempt in flight',
  fixedBy: 'electrum-architecture (5e8439317)',
);

/// Only an interrupted attempt on a hanging server has the app somewhere else this soon.
const _onTime = beforeConnectTimesOut;

/// How soon after every server is disabled the app must be idle.
const _idleWithin = Duration(seconds: 3);

void _step(String what) {
  stdout.writeln('ELECTRUM_SERVER_CHOICE_STEP: $what');
}

Future<void> main() async {
  await SimHarness.runScenario('electrum_server_choice', withRegtest: true, expectedToFail: _choiceWaits, (
    h,
  ) async {
    final faucet = await h.faucet();
    await h.createWallet(name: 'SimChoice');
    final servers = await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'connected to the primary',
    );
    final primaryTile = serverTile(servers.primaryUrl, slot: 'Primary');
    final backupTile = serverTile(servers.backupUrl, slot: 'Backup');

    _step('primary only never uses the backup');
    await h.setElectrumEnabled('primary_only');
    final unused = await acceptedBy(faucet, 'b');
    final retriedFrom = await acceptedBy(faucet, 'a');
    await faucet.electrumSetMode('a', 'down');
    await h.waitForElectrum(
      (st) => st.state == 'disconnected',
      describe: 'disconnected with the only enabled server down',
    );
    // The Backup tile is inert while the backup is off. A tap that did anything would close
    // the sheet and ask for the backup.
    await openServerStatus(h);
    await h.tap(backupTile);
    // Long enough for two more attempts on the primary (one every 2s), each of them a chance
    // to fall over to the backup, and for a tap that did something to show.
    await Future<void>.delayed(const Duration(seconds: 6));
    final stillOff = await h.electrumStatus();
    if (stillOff.isConnected || await acceptedBy(faucet, 'b') != unused) {
      throw StateError(
        'the backup was used while only the primary is enabled: $stillOff',
      );
    }
    if (!await h.exists('Server Status')) {
      throw StateError('tapping a disabled Backup tile closed the sheet');
    }
    if (await acceptedBy(faucet, 'a') < retriedFrom + 2) {
      throw StateError('the app stopped retrying its only enabled server');
    }

    _step('disabling interrupts a connect in flight');
    // The count is read AFTER the door hangs: the app is retrying every 2s, and an attempt
    // counted before the change would be one the old mode had already refused.
    await faucet.electrumSetMode('a', 'hang');
    await nextAccept(faucet, 'a', after: await acceptedBy(faucet, 'a'));
    final sinceHung = Stopwatch()..start();
    await h.setElectrumEnabled('none');
    if (sinceHung.elapsed > actWithinOfAttempt) {
      throw StateError(
        'the harness took ${sinceHung.elapsedMilliseconds}ms to disable after an attempt '
        'began: it may no longer have been in flight',
      );
    }
    // Idle while the attempt is still in flight. It would give up by itself 5s after it began,
    // and a loop that honoured the disable only then would also end up idle, so idle counts only
    // if it is seen inside [_onTime] of the accept, and soon after the disable. Each time is
    // read after the status comes back: a slow read can only make it look later.
    final sinceDisabled = Stopwatch()..start();
    while (true) {
      final st = await h.electrumStatus();
      if (sinceHung.elapsed >= _onTime ||
          sinceDisabled.elapsed >= _idleWithin) {
        throw StateError(
          'not seen idle ${sinceDisabled.elapsedMilliseconds}ms after every server was '
          'disabled, ${sinceHung.elapsedMilliseconds}ms into the attempt on the hanging '
          'primary (last: $st): disabling did not interrupt it',
        );
      }
      if (st.state == 'idle') break;
      await Future<void>.delayed(const Duration(milliseconds: 100));
    }
    final quiet = (
      await acceptedBy(faucet, 'a'),
      await acceptedBy(faucet, 'b'),
    );
    // Longer than one retry cycle (a 5s attempt and a 2s backoff).
    await Future<void>.delayed(const Duration(seconds: 8));
    final later = (
      await acceptedBy(faucet, 'a'),
      await acceptedBy(faucet, 'b'),
    );
    final parked = await h.electrumStatus();
    if (later != quiet || parked.state != 'idle') {
      throw StateError(
        'a disabled app kept connecting: (a, b) accepts went $quiet -> $later, $parked',
      );
    }
    await faucet.electrumSetMode('a', 'tcp');
    await h.setElectrumEnabled('all');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'reconnected once re-enabled',
    );

    _step('the Primary tile is the way back from the backup');
    // Onto the backup by an outage, not by killing the session: an emulator's port bridge
    // delivers a reset as a clean close, which the app answers by reconnecting to the same
    // server. The primary is back before the tap, and the app stays where it is.
    await faucet.electrumSetMode('a', 'down');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'on the backup while the primary is down',
      timeout: const Duration(seconds: 60),
    );
    await faucet.electrumSetMode('a', 'tcp');
    final returnedFrom = await acceptedBy(faucet, 'a');
    // The sheet has been open since the first step: it follows the settings live, and on a
    // desktop only choosing a server closes it.
    await h.tap(primaryTile);
    await h.waitForAbsent('Server Status');
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'on the primary after choosing it',
    );
    if (await acceptedBy(faucet, 'a') <= returnedFrom) {
      throw StateError(
        'the app reports the primary without having connected to it',
      );
    }

    _step('the Backup tile interrupts an attempt on a hanging primary');
    await h.setElectrumEnabled('primary_only');
    final lostAt = await acceptedBy(faucet, 'a');
    await faucet.electrumSetMode('a', 'hang');
    // Losing its session makes the app prefer the OTHER server once. Let an attempt on the
    // primary use that up, or enabling the backup below would send it straight there with no
    // attempt on the primary to interrupt.
    await nextAccept(faucet, 'a', after: lostAt);
    await openServerStatus(h);
    final attemptsFrom = await acceptedBy(faucet, 'a');
    // Enabling the backup restarts the attempt, primary first.
    await h.setElectrumEnabled('all');
    await nextAccept(faucet, 'a', after: attemptsFrom);
    final sinceAttempt = Stopwatch()..start();
    final acceptsFrom = await acceptedBy(faucet, 'b');
    await h.tap(backupTile);
    // A slow tap ends the run; it is not retried. On the unfixed loop the tap's request stays
    // queued for as long as the primary hangs, so a second round would be judged with the first
    // round's request still to be served.
    if (sinceAttempt.elapsed > actWithinOfAttempt) {
      throw StateError(
        'the harness took ${sinceAttempt.elapsedMilliseconds}ms to tap after an attempt '
        'began: nothing can be said about the app',
      );
    }
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: true),
      describe: 'on the backup after choosing it',
    );
    final onBackupAfter = sinceAttempt.elapsed;
    // Long enough for a request served late to show as another connection.
    await Future<void>.delayed(const Duration(seconds: 6));
    final backupAccepts = await acceptedBy(faucet, 'b') - acceptsFrom;

    // The known defect is exactly one thing: the attempt ran out by itself, and the request,
    // served only then, remade the backup connection the app had just fallen over to. Every
    // other way of not being on time with one connection is a different failure.
    final tooLate = onBackupAfter >= _onTime;
    final replayed = tooLate && backupAccepts == 2;
    final observed =
        'on the backup ${onBackupAfter.inMilliseconds}ms after the attempt on the '
        'primary began, having connected to it ${backupAccepts}x';
    if (!replayed && (tooLate || backupAccepts != 1)) {
      throw StateError('choosing the backup mid-connect: $observed');
    }
    final waited = await _choiceWaits.guard(() async {
      if (replayed) {
        throw StateError(
          '$observed: the choice waited for the attempt to time out, and was then '
          'served against the connection the app had already made',
        );
      }
    });
    await faucet.close();
    if (waited) return;
    stdout.writeln(
      'ELECTRUM_SERVER_CHOICE_OK: primary-only, disable mid-connect, back to the '
      'primary, and the backup chosen mid-connect ($observed)',
    );
  });
}
