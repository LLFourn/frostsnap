/// Reading the app's settings off disk, kept free of the harness so it is unit-testable against
/// a database made by hand (`test/persisted_setting_test.dart`).
library;

import 'dart:convert';
import 'dart:io';

/// Global setting [key] exactly as the app database at [dbPath] holds it, or null if it holds
/// no value for it. An empty string is a value. A database that cannot be read is an error,
/// never an absent setting. Needs `sqlite3` on PATH.
Future<String?> readPersistedSetting(String dbPath, String key) async {
  final ProcessResult read;
  try {
    read = await Process.run('sqlite3', [
      '-readonly',
      dbPath,
      // JSON-quoted, because the CLI prints one line per row: a bare value could not be told
      // from its line ending, nor an empty one from no row at all.
      'SELECT json_quote(value) FROM fs_app_global_settings '
          "WHERE key = '${key.replaceAll("'", "''")}'",
    ]);
  } on ProcessException catch (e) {
    throw StateError(
      'reading a persisted setting needs the sqlite3 command-line tool: $e',
    );
  }
  if (read.exitCode != 0) {
    throw StateError(
      'sqlite3 exited ${read.exitCode} reading "$key" from $dbPath: ${read.stderr}',
    );
  }
  final row = (read.stdout as String).trim();
  if (row.isEmpty) return null;
  return jsonDecode(row) as String?;
}
