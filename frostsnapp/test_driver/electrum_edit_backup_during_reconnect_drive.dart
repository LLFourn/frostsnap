import 'dart:io';

import 'electrum_scenario.dart';
import 'sim_harness.dart';

// `electrum_edit_during_reconnect` for the other slot: with both configured servers down, the
// BACKUP is pointed at a healthy server. The primary stays down, so the app has to end up on the
// backup it was just given.
//
// Host only. Run: `./fsim test electrum_edit_backup_during_reconnect`.

final _editHangs = ExpectedFailure(
  'a backup-server edit made while every configured server is failing is answered',
  fixedBy: 'electrum-settings-hang (60901042c)',
);

Future<void> main() async {
  if (skippedOnEmulator(doorUrlsAreHostOnly)) return;
  await SimHarness.runScenario(
    'electrum_edit_backup_during_reconnect',
    withRegtest: true,
    expectedToFail: _editHangs,
    (h) async {
      final healthy = await editWhileEveryServerFails(
        h,
        walletName: 'SimEditBackup',
        failing: 'down',
        backupSlot: true,
        unanswered: _editHangs,
        answerWithin: const Duration(seconds: 30),
      );
      if (healthy == null) return;
      stdout.writeln(
        'ELECTRUM_EDIT_BACKUP_DURING_RECONNECT_OK: with both configured servers down, '
        'the backup was pointed at $healthy, connected to, and synced a receive through',
      );
    },
  );
}
