import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// `electrum_edit_during_reconnect` against servers that accept and never answer. Each attempt
// then costs the app its 5s connect timeout, so the loop is inside an attempt nearly all the
// time: a fix that can answer the dialog only between attempts makes the user wait out both of
// them. The edit must be answered while an attempt is in flight.
//
// Host only. Run: `./fsim test electrum_edit_during_hang`.

final _editWaits = ExpectedFailure(
  'a server edit made while every configured server hangs is answered at once',
  fixedBy: 'electrum-architecture (5e8439317)',
);

/// Only an edit answered mid-attempt makes it.
const _answerWithin = beforeConnectTimesOut;

/// Two full retry cycles (5s + 5s + 2s) and some, so a miss can be told apart: a late answer, a
/// loop still retrying with no probe sent, or a loop that stopped.
const _thenWatch = Duration(seconds: 30);

Future<void> main() async {
  if (skippedOnEmulator(doorUrlsAreHostOnly)) return;
  await SimHarness.runScenario(
    'electrum_edit_during_hang',
    withRegtest: true,
    expectedToFail: _editWaits,
    (h) async {
      final healthy = await editWhileEveryServerFails(
        h,
        walletName: 'SimEditHang',
        failing: 'hang',
        backupSlot: false,
        unanswered: _editWaits,
        answerWithin: _answerWithin,
        fromAnAttempt: true,
        thenWatch: _thenWatch,
      );
      if (healthy == null) return;
      stdout.writeln(
        'ELECTRUM_EDIT_DURING_HANG_OK: with both configured servers hanging, the edit to '
        '$healthy was answered within ${_answerWithin.inSeconds}s, saved, connected to, '
        'and synced a receive through',
      );
    },
  );
}
