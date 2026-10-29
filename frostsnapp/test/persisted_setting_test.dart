import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

import '../test_driver/persisted_setting.dart';

void main() {
  late Directory dir;
  late String db;

  setUp(() async {
    dir = await Directory.systemTemp.createTemp('persisted-setting-test');
    db = '${dir.path}/frostsnap.sqlite';
    final made = await Process.run('sqlite3', [
      db,
      'CREATE TABLE fs_app_global_settings (key TEXT PRIMARY KEY, value TEXT);'
          "INSERT INTO fs_app_global_settings VALUES ('plain', 'tcp://127.0.0.1:1');"
          "INSERT INTO fs_app_global_settings VALUES ('empty', '');"
          "INSERT INTO fs_app_global_settings VALUES "
          "('padded', '  tcp://127.0.0.1:1 ' || char(10));"
          "INSERT INTO fs_app_global_settings VALUES ('it''s', 'say \"hi\"');"
          "INSERT INTO fs_app_global_settings VALUES ('nulled', NULL);",
    ]);
    expect(made.exitCode, 0, reason: '${made.stderr}');
  });

  tearDown(() => dir.delete(recursive: true));

  test('a stored value comes back as stored', () async {
    expect(await readPersistedSetting(db, 'plain'), 'tcp://127.0.0.1:1');
  });

  test('whitespace around a stored value is part of it', () async {
    expect(
      await readPersistedSetting(db, 'padded'),
      '  tcp://127.0.0.1:1 \n',
      reason: 'a url saved with stray whitespace is not the url that was typed',
    );
  });

  test('an empty value is a value, not an absent setting', () async {
    expect(await readPersistedSetting(db, 'empty'), '');
  });

  test('a key with no row, or no value, reads as absent', () async {
    expect(await readPersistedSetting(db, 'never-written'), isNull);
    expect(await readPersistedSetting(db, 'nulled'), isNull);
  });

  test('quotes in the key and the value survive', () async {
    expect(await readPersistedSetting(db, "it's"), 'say "hi"');
  });

  test('a database that cannot be read is an error, not an absent setting', () {
    expect(
      readPersistedSetting('${dir.path}/not-there.sqlite', 'plain'),
      throwsA(
        isA<StateError>().having(
          (e) => e.message,
          'message',
          contains('not-there.sqlite'),
        ),
      ),
    );
  });
}
