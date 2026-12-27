import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:path/path.dart' as p;
import 'package:sentry/sentry.dart';

import 'windows_crash_record.dart';

/// Only a local, explicitly configured public ingestion key enables reporting.
/// Use a standalone client, without global integrations, scope, breadcrumbs,
/// screenshots, user context, attachments, tracing or automatic exception text.
void installCrashReporting(Directory directory) {
  if (!kReleaseMode) return;
  try {
    final config = File(p.join(directory.path, 'sentry.dsn'));
    if (!config.existsSync() || config.lengthSync() > 512) return;
    final dsn = config.readAsStringSync().trim();
    if (!isSentryDsn(dsn)) return;
    final client = SentryClient(
      SentryOptions(dsn: dsn)
        ..sendDefaultPii = false
        ..sendClientReports = false
        ..attachStacktrace = false
        ..attachThreads = false,
    );
    final reporter = CrashReporter(client.captureEvent);
    final flutterHandler = FlutterError.onError;
    FlutterError.onError = (details) {
      reporter.report(details.exception, details.stack, framework: true);
      flutterHandler?.call(details);
    };
    final dispatcher = PlatformDispatcher.instance;
    final platformHandler = dispatcher.onError;
    dispatcher.onError = (error, stack) {
      reporter.report(error, stack, framework: false);
      return platformHandler?.call(error, stack) ?? false;
    };
    final pending = installNativeCrashRecorder(directory);
    if (pending != null) unawaited(reporter.sendPending(pending));
  } on Object {
    // Invalid settings or an unavailable native recorder cannot block startup.
  }
}

bool isSentryDsn(String value) => RegExp(
  r'^https://[a-f0-9]{32}@o[0-9]+\.ingest(?:\.[a-z]+)?\.sentry\.io/[0-9]+$',
).hasMatch(value);

class CrashReporter {
  CrashReporter(this._capture);

  final Future<SentryId> Function(SentryEvent) _capture;
  int _remaining = 10;

  void report(Object error, StackTrace? stack, {required bool framework}) {
    if (_remaining == 0) return;
    _remaining--;
    try {
      final type = switch (error) {
        FlutterError() => 'FlutterError',
        StateError() => 'StateError',
        RangeError() => 'RangeError',
        ArgumentError() => 'ArgumentError',
        FormatException() => 'FormatException',
        FileSystemException() => 'FileSystemException',
        TypeError() => 'TypeError',
        _ => 'Unhandled error',
      };
      final frames = _viewerFrames(stack);
      unawaited(
        _send(
          SentryEvent(
            release: const String.fromEnvironment(
              'VIEWER_RELEASE',
              defaultValue: 'codex-sessions-viewer@1.0.0+1',
            ),
            level: SentryLevel.error,
            exceptions: [
              SentryException(
                type: type,
                value: framework ? 'Flutter framework' : 'Dart isolate',
                mechanism: Mechanism(
                  type: framework ? 'flutter' : 'dart',
                  handled: framework,
                ),
                stackTrace: frames.isEmpty
                    ? null
                    : SentryStackTrace(frames: frames),
              ),
            ],
          ),
        ),
      );
    } on Object {
      // Preserve the original handler even for a malformed stack trace.
    }
  }

  Future<void> sendPending(PendingCrash pending) =>
      _send(pending.event, delivered: pending.file.deleteSync);

  Future<void> _send(SentryEvent event, {void Function()? delivered}) async {
    try {
      if (await _capture(event) != const SentryId.empty()) delivered?.call();
    } on Object {
      // Reporting is best effort. Never report a transport error recursively.
    }
  }
}

final _frame = RegExp(
  r'^#\d+[ \t]+[^\r\n]* \(package:codex_sessions_viewer/([a-z0-9_/]+\.dart):(\d{1,8})(?::(\d{1,8}))?\)$',
  multiLine: true,
);

List<SentryStackFrame> _viewerFrames(StackTrace? stack) {
  if (stack == null) return [];
  return _frame
      .allMatches(stack.toString())
      .take(20)
      .map(
        (match) => SentryStackFrame(
          fileName: match[1],
          lineNo: int.parse(match[2]!),
          colNo: int.tryParse(match[3] ?? ''),
          inApp: true,
        ),
      )
      .toList()
      .reversed
      .toList();
}
