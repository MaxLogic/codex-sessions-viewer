import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:codex_sessions_viewer/src/platform/crash_reporting.dart';
import 'package:codex_sessions_viewer/src/platform/windows_crash_record.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:sentry/sentry.dart';

void main() {
  test('only public HTTPS Sentry ingestion DSNs can opt in', () {
    const key = '0123456789abcdef0123456789abcdef';
    expect(isSentryDsn('https://$key@o42.ingest.de.sentry.io/123'), isTrue);
    for (final dsn in [
      '',
      'http://$key@o42.ingest.sentry.io/1',
      'https://$key:secret@o42.ingest.sentry.io/1',
      'https://$key@o42.ingest.sentry.io.local/1',
      'https://$key@o42.ingest.sentry.io/1?token=secret',
    ]) {
      expect(isSentryDsn(dsn), isFalse);
    }
  });

  test('Dart events contain only the category and viewer source locations', () {
    final captured = <SentryEvent>[];
    final reporter = CrashReporter((event) async {
      captured.add(event);
      return event.eventId;
    });
    reporter.report(
      const FileSystemException('private prompt', 'private folder'),
      StackTrace.fromString(
        '#0      Viewer.load (package:codex_sessions_viewer/src/config/app_settings.dart:12:8)\n'
        '#1      load (file:///private/session.json:1:1)\n'
        '#2      Ext|[] (package:codex_sessions_viewer/main.dart:42)\n'
        'private token\n',
      ),
      framework: false,
    );
    final event = captured.single;
    final exception = event.exceptions!.single;
    expect(exception.type, 'FileSystemException');
    expect(exception.stackTrace!.frames.map((frame) => frame.lineNo), [42, 12]);
    expect(exception.stackTrace!.frames.map((frame) => frame.colNo), [null, 8]);
    expect(jsonEncode(event.toJson()), isNot(contains('private')));
    expect(event.throwable, isNull);
    expect(event.user, isNull);
    expect(event.breadcrumbs, isNull);
  });

  test(
    'transport failures stay isolated and repeated reports are bounded',
    () async {
      var count = 0;
      final reporter = CrashReporter((_) async {
        count++;
        throw const SocketException('offline');
      });
      for (var i = 0; i < 50; i++) {
        reporter.report('private text', null, framework: true);
      }
      await Future<void>.delayed(Duration.zero);
      expect(count, 10);
    },
  );

  test('native report survives offline startup until acknowledged', () async {
    final dir = Directory.systemTemp.createTempSync('pending-');
    addTearDown(() => dir.deleteSync(recursive: true));
    final file = File.fromUri(dir.uri.resolve('pending'))
      ..writeAsStringSync('signature');
    final pending = (event: SentryEvent(), file: file);
    await CrashReporter(
      (_) async => const SentryId.empty(),
    ).sendPending(pending);
    expect(file.existsSync(), isTrue);
    await CrashReporter((event) async => event.eventId).sendPending(pending);
    expect(file.existsSync(), isFalse);
  });

  test('decode Windows crash signature and reject corrupt records', () {
    final bytes = ByteData(28)
      ..setUint32(0, 0x31565843, Endian.little)
      ..setUint32(4, 0xc0000005, Endian.little)
      ..setUint32(8, 2, Endian.little)
      ..setUint32(12, 0x6ae1093a, Endian.little)
      ..setUint32(16, 0x3c1ca, Endian.little)
      ..setUint64(20, 116444736000000000 + 17000000000000000, Endian.little);
    final record = bytes.buffer.asUint8List();
    final event = windowsCrashEvent(record)!;
    expect(event.level, SentryLevel.fatal);
    expect(event.timestamp!.millisecondsSinceEpoch, 1700000000000);
    expect(event.tags!['pe_timestamp'], '0x6ae1093a');
    expect(event.exceptions!.single.type, 'Windows 0xc0000005');
    expect(event.exceptions!.single.value, 'flutter_windows.dll+0x3c1ca');
    expect(windowsCrashEvent(record.sublist(1)), isNull);
    expect(windowsCrashEvent(Uint8List(28)), isNull);
    bytes.setUint32(8, 3, Endian.little);
    expect(windowsCrashEvent(record), isNull);
  });
}
