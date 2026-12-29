@TestOn('windows')
library;

import 'dart:async';
import 'dart:io';

import 'package:codex_sessions_viewer/src/config/app_settings.dart';
import 'package:codex_sessions_viewer/src/database/database_migrator.dart';
import 'package:codex_sessions_viewer/src/scanner/resident_collector_client.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:sqlite3/sqlite3.dart';

import 'collector_fixture.dart';

void main() {
  testWidgets('a stalled exit preserves the timed-out guard command', (
    tester,
  ) async {
    final exit = Completer<int>();
    final reported = expectLater(
      failTimedOutFixtureCommand('resident stop', exit.future),
      throwsA(
        isA<StateError>().having(
          (error) => error.message,
          'message',
          'Fixture command timed out: resident stop (did not exit after kill)',
        ),
      ),
    );
    await tester.pump(const Duration(seconds: 3));
    await reported;
    exit.complete(1);
    await expectLater(
      failTimedOutFixtureCommand('resident stop', exit.future),
      throwsA(
        isA<StateError>().having(
          (error) => error.message,
          'message',
          'Fixture command timed out: resident stop',
        ),
      ),
    );
  });

  test('fixture teardown checks and removes deep transcript trees', () async {
    final root = await Directory.systemTemp.createTemp('csv_deep_');
    final nested = Directory(
      '${root.path}/${'a' * 110}/${'b' * 110}/subagents',
    );
    await nested.create(recursive: true);
    final file = File('${nested.path}/agent.jsonl');
    await file.writeAsString('{}');
    expect(nested.absolute.path.length, greaterThan(260));
    await deleteCollectorFixture(root);
    expect(root.existsSync(), isFalse);
  });

  test(
    'fixture guard reports an open SQLite handle before deleting files',
    () async {
      final root = await Directory.systemTemp.createTemp('csv_fixture_handle_');
      final marker = File('${root.path}/keep.txt')..writeAsStringSync('keep');
      final db = sqlite3.open('${root.path}/viewer.sqlite');
      db.execute('create table probe (id integer)');
      try {
        await expectLater(deleteCollectorFixture(root), throwsStateError);
        expect(marker.existsSync(), isTrue);
      } finally {
        db.close();
        await deleteCollectorFixture(root);
      }
    },
  );

  test(
    'fixture guard rejects an undisposed bridge, then stops its owned resident',
    () async {
      final root = await Directory.systemTemp.createTemp(
        'csv_fixture_resident_',
      );
      final db = File('${root.path}/viewer.sqlite');
      final settings = File('${root.path}/settings.toml');
      await SettingsRepository(settings).save(
        AppSettings.defaults().copyWith(
          paths: PathSettings(
            windowsCodexPath: '${root.path}/empty',
            wslCodexUncPath: '${root.path}/absent',
          ),
          scanner: const ScannerSettings(
            backgroundRescanEnabled: false,
            backgroundRescanIntervalSeconds: 3600,
          ),
        ),
      );
      expect(
        (await DatabaseMigrator(
          sqlRoot: Directory('../sql'),
        ).openAndMigrate(db)).canStartNormalUi,
        isTrue,
      );
      final client = ResidentCollectorClient(
        databaseFile: db,
        settingsFile: settings,
      );
      try {
        await client.connect();
        await expectLater(deleteCollectorFixture(root), throwsStateError);
        expect(root.existsSync(), isTrue);
        await client.dispose();
        // Production's viewer resident is still inside its 30-second idle grace.
        // The shared teardown must stop it and assert every handle is released.
        await deleteCollectorFixture(root);
        expect(root.existsSync(), isFalse);
      } finally {
        await client.dispose();
        if (root.existsSync()) await deleteCollectorFixture(root);
      }
    },
    timeout: const Timeout(Duration(seconds: 45)),
  );
}
