import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// The v0.4.1 report: both configured servers were unreachable, and changing the server in
// settings then stayed pending for good. Driven as it was hit — the real Edit Server dialog,
// pointed at a healthy server the app is not configured with (door `c`) while doors `a` and `b`
// are both down.
//
// The connection loop read its control channel only while idle or connected. With every server
// failing it cycles connect -> backoff and reads nothing, so the dialog's probe is never sent.
//
// Host only. Run: `./fsim test electrum_edit_during_reconnect`.

final _editHangs = ExpectedFailure(
  'a server edit made while every configured server is failing is answered',
  fixedBy: 'electrum-settings-hang (60901042c)',
);

/// With both doors resetting connections at once, a fixed loop answers within one 2s backoff.
const _settleWithin = Duration(seconds: 30);

Future<void> main() async {
  if (skippedOnEmulator(doorUrlsAreHostOnly)) return;
  await SimHarness.runScenario(
    'electrum_edit_during_reconnect',
    withRegtest: true,
    expectedToFail: _editHangs,
    (h) async {
      final healthy = await editWhileEveryServerFails(
        h,
        walletName: 'SimEdit',
        failing: 'down',
        backupSlot: false,
        unanswered: _editHangs,
        answerWithin: _settleWithin,
      );
      if (healthy == null) return;
      stdout.writeln(
        'ELECTRUM_EDIT_DURING_RECONNECT_OK: with both configured servers down, the edit '
        'to $healthy was answered, saved to the database, connected to, and synced a '
        'receive through',
      );
    },
  );
}
