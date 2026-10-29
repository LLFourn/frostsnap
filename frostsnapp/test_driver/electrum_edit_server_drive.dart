import 'dart:io';

import 'package:frostsnap/sim_faucet.dart';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// The Edit Server dialog's ordinary outcomes, on a CONNECTED app: a server that refuses, one
// that never answers, one that works, an edit to the slot the app is not on, Swap, and last a
// slow server the user backs out of before it answers, then waits for. What each must leave
// alone matters as much as what it changes, so every step reads the database and the live
// session's door as well as the page.
//
// Door `c` is the server typed in. Host only. Run: `./fsim test electrum_edit_server`.

final _dismissedSaves = ExpectedFailure(
  'a server edit dismissed before the server answers saves nothing',
  fixedBy: 'electrum-review-1-fixes (f583d5bd9)',
);

/// The slow server: no slot holds this door once the slots have been swapped.
const _slow = 'b';

/// How long an answer the user backed out of is given to show. The app would act on it the
/// moment the probe returns.
const _watch = Duration(seconds: 3);

void _step(String what) {
  stdout.writeln('ELECTRUM_EDIT_SERVER_STEP: $what');
}

/// Let the slow door serve the one connection it is holding, and say how long it held it. More
/// than one, or one already near its own timeout, and nothing that follows says anything about
/// the app.
Future<Duration> _letThrough(SimFaucet faucet, String what) async {
  final held = await faucet.electrumReleaseConnections(_slow);
  if (held.length != 1 || held.single >= beforeConnectTimesOut) {
    throw StateError(
      'the harness held ${held.length} connection(s) for '
      '${held.map((d) => '${d.inMilliseconds}ms').join(', ')} where it had to let $what, '
      'alone, through before its ${beforeConnectTimesOut.inSeconds}s were up',
    );
  }
  return held.single;
}

/// Returns once the probe of the slow door has its answer, which a healthy server gives as a
/// success: the door held the probe through [whileHeld] and let it through before the probe's
/// own timeout. Whether that was a success is shown by the step that waits for one; what the app
/// does with a success the user backed out of is the caller's to check.
Future<({int probe, Duration held})> _submitToSlowServer(
  AppSession h,
  SimFaucet faucet, {
  Future<void> Function()? whileHeld,
}) async {
  // Setting the mode again drops what the door still holds: it cannot see that the client of
  // a held connection gave up, so an earlier probe's would be let through with this one.
  await faucet.electrumSetMode(_slow, 'hang');
  await editServerResultsGone(h);
  final before = await acceptedBy(faucet, _slow);
  await h.tap('Connect & Save');
  final probe = await nextAccept(faucet, _slow, after: before);
  await whileHeld?.call();
  final held = await _letThrough(faucet, 'the probe');
  // The probe hangs up once it has its answer, and a connection after it is the app acting on
  // one.
  final deadline = DateTime.now().add(const Duration(seconds: 10));
  while (true) {
    final slow = await sessionsOn(faucet, _slow);
    if (slow.live == 0 || slow.accepted != probe) {
      return (probe: probe, held: held);
    }
    if (DateTime.now().isAfter(deadline)) {
      throw StateError('a probe the server answered never ended');
    }
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
}

Future<(String?, String?)> _stored(AppSession h) async => (
  await h.persistedSetting('electrum_server_regtest'),
  await h.persistedSetting('backup_electrum_server_regtest'),
);

Future<void> _expectStored(
  AppSession h, {
  required String primary,
  required String backup,
}) async {
  final stored = await _stored(h);
  if (stored != (primary, backup)) {
    throw StateError(
      'the database holds $stored, expected ($primary, $backup)',
    );
  }
}

Future<void> main() async {
  if (skippedOnEmulator(doorUrlsAreHostOnly)) return;
  await SimHarness.runScenario('electrum_edit_server', withRegtest: true, expectedToFail: _dismissedSaves, (
    h,
  ) async {
    final faucet = await h.faucet();
    final doors = await faucet.electrumServers();
    final cUrl = doors.firstWhere((d) => d['id'] == 'c')['url'] as String;
    await h.createWallet(name: 'SimEditServer');
    final start = await h.waitForElectrum(
      (st) => st.connectedTo(backup: false),
      describe: 'connected to the primary',
    );
    final (aUrl, bUrl) = (start.primaryUrl, start.backupUrl);
    await openElectrumSettings(h, regtestUrl: aUrl);

    /// The primary `a` with [backup] behind it, as stored and as connected, on the session
    /// door `a` had accepted by [session].
    Future<void> leftAlone(
      String what, {
      required String backup,
      required int session,
    }) async {
      await _expectStored(h, primary: aUrl, backup: backup);
      final st = await h.electrumStatus();
      if (!st.connectedTo(backup: false) || st.primaryUrl != aUrl) {
        throw StateError('$what disturbed the connection: $st');
      }
      if (await acceptedBy(faucet, 'a') != session) {
        throw StateError('$what reconnected the live session');
      }
    }

    final session = await acceptedBy(faucet, 'a');
    Future<void> nothingChanged(String what) =>
        leftAlone(what, backup: bUrl, session: session);

    _step('1 a server that refuses');
    await faucet.electrumSetMode('c', 'down');
    expectOutcome(
      await connectAndSave(h, currentUrl: aUrl, url: cUrl),
      EditServerOutcome.failed,
      'a server that refuses must fail',
    );
    await h.waitFor(RegExp('^connecting to ${RegExp.escape(cUrl)}: '));
    await nothingChanged('a refused probe');
    await h.tap('Try Again');

    _step('2 a server that never answers');
    await faucet.electrumSetMode('c', 'hang');
    expectOutcome(
      await submitServerEdit(h),
      EditServerOutcome.failed,
      'a server that never answers must fail',
    );
    await h.waitFor(RegExp('^connecting to ${RegExp.escape(cUrl)}: timed out'));
    await nothingChanged('a probe that timed out');
    await h.tap('Try Again');

    _step('3 a healthy server');
    await faucet.electrumSetMode('c', 'tcp');
    expectOutcome(
      await submitServerEdit(h),
      EditServerOutcome.saved,
      'a healthy plaintext server must save',
    );
    await h.tap('Done');
    await h.waitFor(serverTile(cUrl, slot: 'Primary'));
    await _expectStored(h, primary: cUrl, backup: bUrl);
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false) && st.primaryUrl == cUrl,
      describe: 'moved to the primary just saved',
    );

    _step('4 the slot the app is not on');
    // The backup is pointed at door `a`, free now. Its probe goes to `a`; the session on `c`
    // has no reason to be remade.
    final kept = await acceptedBy(faucet, 'c');
    final probedFrom = await acceptedBy(faucet, 'a');
    expectOutcome(
      await connectAndSave(h, currentUrl: bUrl, url: aUrl),
      EditServerOutcome.saved,
      'a healthy plaintext backup must save',
    );
    await h.tap('Done');
    await h.waitFor(serverTile(aUrl, slot: 'Backup'));
    await _expectStored(h, primary: cUrl, backup: aUrl);
    if (await acceptedBy(faucet, 'a') <= probedFrom) {
      throw StateError('the backup was saved without being probed');
    }
    // A reconnect caused by the save would follow it at once.
    await Future<void>.delayed(const Duration(seconds: 3));
    final undisturbed = await h.electrumStatus();
    if (!undisturbed.connectedTo(backup: false) ||
        await acceptedBy(faucet, 'c') != kept) {
      throw StateError(
        'editing the backup remade the primary\'s session: $undisturbed',
      );
    }

    _step('5 swap');
    final movedFrom = await acceptedBy(faucet, 'a');
    await tapSwap(h, backupUrl: aUrl);
    await h.waitFor(serverTile(aUrl, slot: 'Primary'));
    await h.waitFor(serverTile(cUrl, slot: 'Backup'));
    await _expectStored(h, primary: aUrl, backup: cUrl);
    await h.waitForElectrum(
      (st) =>
          st.connectedTo(backup: false) &&
          st.primaryUrl == aUrl &&
          st.backupUrl == cUrl,
      describe: 'on the new primary after the swap',
    );
    if (await acceptedBy(faucet, 'a') <= movedFrom) {
      throw StateError(
        'the app reports the new primary without having connected to it',
      );
    }

    _step('6 sync');
    await faucet.fund(await firstReceiveAddress(h, faucet), oneBtcSats);
    await backToWallet(h, shownUrl: aUrl);
    await h.waitFor(RegExp('Receiving'), timeout: const Duration(seconds: 90));
    await h.waitFor(
      RegExp(r'1\.00 000 000'),
      timeout: const Duration(seconds: 20),
    );

    // From here the primary is edited towards door `b`, which no slot holds any more.
    await openElectrumSettings(h, regtestUrl: aUrl);
    final settled = await acceptedBy(faucet, 'a');
    Future<void> stillOnA(String what) =>
        leftAlone(what, backup: cUrl, session: settled);

    _step('7 dismissed before the server answers');
    await openServerEdit(h, currentUrl: aUrl, url: bUrl);
    // Let through with no wait for the dialog to finish closing: the answer is meant to arrive
    // while it does.
    final dismissed = await _submitToSlowServer(
      h,
      faucet,
      whileHeld: () => tapOutsideEditServer(h),
    );
    await offStage(
      h,
      editServerDialog,
      orElse: 'the tap outside the Edit Server dialog did not close it',
    );
    await Future<void>.delayed(_watch);
    // The known defect is exactly one thing: the probe's success saved the url whose dialog the
    // user had dismissed. Anything else that changed is a different failure.
    final stored = await _stored(h);
    final savedAnyway = stored == (bUrl, cUrl);
    if (!savedAnyway) {
      await stillOnA('a probe dismissed before the server answered');
    }
    final known = await _dismissedSaves.guard(() async {
      if (savedAnyway) {
        throw StateError(
          'the database holds $stored: the server was saved after the dialog asking for it '
          'was dismissed',
        );
      }
    });
    if (known) {
      await faucet.close();
      return;
    }
    await h.waitFor(serverTile(aUrl, slot: 'Primary'));

    _step('8 cancelled before the server answers');
    await openServerEdit(h, currentUrl: aUrl, url: bUrl);
    final cancelled = await _submitToSlowServer(
      h,
      faucet,
      whileHeld: () async {
        await h.tap('Cancel');
        // Cancel leaves the stage only once the dialog has left its connecting state. With the
        // probe held, and let through short of its timeout, only the tap does that.
        await offStage(
          h,
          'Cancel',
          orElse: 'tapping Cancel did not take the dialog out of connecting',
        );
      },
    );
    final watched = Stopwatch()..start();
    while (watched.elapsed < _watch) {
      final labels = await h.semantics().labels();
      final shown = labels.where(editServerResults.contains);
      if (shown.isNotEmpty || !labels.contains('Connect & Save')) {
        throw StateError(
          'after Cancel the dialog left its input for the cancelled probe\'s result: '
          '${shown.isEmpty ? 'no Connect & Save' : shown.join(', ')}',
        );
      }
      await Future<void>.delayed(const Duration(milliseconds: 200));
    }
    await stillOnA('a probe cancelled before the server answered');

    _step('9 a slow server that answers');
    // From the dialog Cancel left open, against the same door, held and let through the same
    // way. This one saving is what says the two backed out of had a success to act on.
    final waited = await _submitToSlowServer(h, faucet);
    // The save sends the app to the server, whose door holds that connection too.
    await nextAccept(faucet, _slow, after: waited.probe);
    await _letThrough(faucet, 'the app\'s connection to the saved server');
    const within = Duration(seconds: 10);
    final saved = await editServerSettledBy(h, Stopwatch()..start(), within);
    expectOutcome(
      saved?.outcome ??
          (throw StateError(
            'a slow server\'s answer settled nothing within ${within.inSeconds}s',
          )),
      EditServerOutcome.saved,
      'a slow healthy server must save',
    );
    await h.tap('Done');
    await h.waitFor(serverTile(bUrl, slot: 'Primary'));
    await _expectStored(h, primary: bUrl, backup: cUrl);
    await h.waitForElectrum(
      (st) => st.connectedTo(backup: false) && st.primaryUrl == bUrl,
      describe: 'moved to the slow server once it answered',
    );

    await faucet.close();
    stdout.writeln(
      'ELECTRUM_EDIT_SERVER_OK: refused, timed out, saved and moved, other slot left '
      'alone, swapped, and a slow server dismissed and cancelled with its answer held for '
      '${dismissed.held.inMilliseconds}ms and ${cancelled.held.inMilliseconds}ms, then '
      'waited for',
    );
  });
}
