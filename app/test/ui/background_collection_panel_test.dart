import 'package:codex_sessions_viewer/src/scanner/resident_collector_client.dart';
import 'package:codex_sessions_viewer/src/ui/widgets/collector_status.dart';
import '../support/scripted_collector_bridge.dart';
import 'dart:async';
import 'dart:io';
import '../support/autostart_fixture.dart';
import 'dart:ui' as ui;

import 'package:codex_sessions_viewer/src/accessibility/announcement_service.dart';
import 'package:codex_sessions_viewer/src/background_collection/background_collection.dart';
import 'package:codex_sessions_viewer/src/background_collection/collector_autostart.dart';
import 'package:codex_sessions_viewer/src/ui/screens/settings_screen.dart';
import 'package:codex_sessions_viewer/src/ui/widgets/app_button.dart';
import 'package:codex_sessions_viewer/src/ui/widgets/background_collection_panel.dart';
import 'package:material_ui/material_ui.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:path/path.dart' as p;

// The collector reports configuration paths in the host's own form.
final _home = Platform.isWindows ? r'C:\Users\a' : '/home/a';
final _claudeSettings = p.join(_home, '.claude', 'settings.json');

class _FakeCollection implements BackgroundCollection {
  _FakeCollection({
    HookInstallState codex = HookInstallState.notInstalled,
    HookInstallState claude = HookInstallState.notInstalled,
    this.schedule = const ScheduledScanState(installed: false),
    this.supported = true,
    this.claudeDetail,
    this.codexDetail,
    this.scan,
    this.update,
  }) : hooks = {
         CollectionHarness.codex: codex,
         CollectionHarness.claude: claude,
       };

  final Map<CollectionHarness, HookInstallState> hooks;
  ScheduledScanState schedule;
  final bool supported;
  final String? claudeDetail;
  final String? codexDetail;
  final String? scan;
  final AutostartUpdate? update;
  final calls = <String>[];
  String? failWith;
  Object? statusFailure;
  bool restores = true;
  Completer<void>? gate;
  Completer<void>? statusGate;

  @override
  bool get scheduleSupported => supported;

  @override
  Future<BackgroundCollectionStatus> status() async {
    await statusGate?.future;
    if (statusFailure != null) throw statusFailure!;
    return BackgroundCollectionStatus(
      hooks: {
        CollectionHarness.codex: HookStatus(
          hooks[CollectionHarness.codex]!,
          detail: codexDetail,
          configPath: p.join(_home, '.codex', 'config.toml'),
        ),
        CollectionHarness.claude: HookStatus(
          hooks[CollectionHarness.claude]!,
          detail: claudeDetail,
          configPath: _claudeSettings,
        ),
      },
      schedule: schedule,
      autostartUpdate: update,
      scheduleSupported: supported,
      lastScanFinishedUtc: scan,
      lastCollectionUtc: scan,
    );
  }

  Future<void> _work() async {
    await gate?.future;
    if (failWith != null) throw BackgroundCollectionException(failWith!);
  }

  @override
  Future<void> installHook(CollectionHarness harness) async {
    calls.add('install ${harness.id}');
    await _work();
    hooks[harness] = HookInstallState.installed;
  }

  @override
  Future<bool> removeHook(CollectionHarness harness) async {
    calls.add('remove ${harness.id}');
    await _work();
    hooks[harness] = HookInstallState.notInstalled;
    return restores;
  }

  @override
  Future<void> installSchedule() async {
    calls.add('schedule');
    await _work();
    schedule = ScheduledScanState(installed: true, intervalMinutes: 5);
  }

  @override
  Future<void> enableSchedule() async {
    calls.add('enable');
    await _work();
    schedule = ScheduledScanState(installed: true, outdated: schedule.outdated);
  }

  @override
  Future<void> removeSchedule() async {
    calls.add('unschedule');
    await _work();
    schedule = const ScheduledScanState(installed: false);
  }
}

Future<RecordingScreenReaderAnnouncer> _show(
  WidgetTester tester,
  BackgroundCollection collection, {
  Future<void> Function(String)? onOpenFolder,
  double width = 1000,
}) async {
  final announcer = RecordingScreenReaderAnnouncer();
  tester.view.physicalSize = Size(width, 1100);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(
    MaterialApp(
      home: Scaffold(
        body: SingleChildScrollView(
          child: Padding(
            padding: const EdgeInsets.all(24),
            child: BackgroundCollectionPanel(
              collection: collection,
              announcer: announcer,
              onOpenFolder: onOpenFolder,
            ),
          ),
        ),
      ),
    ),
  );
  await tester.pumpAndSettle();
  return announcer;
}

String _text(WidgetTester tester, String key) =>
    tester.widget<Text>(find.byKey(Key(key))).data!;

/// The key of the [AppButton] that owns keyboard focus, if any.
Key? _focusedButton() {
  final context = FocusManager.instance.primaryFocus?.context;
  return context?.findAncestorWidgetOfExactType<AppButton>()?.key;
}

ButtonStyleButton _button(WidgetTester tester, String key) =>
    tester.widget<ButtonStyleButton>(
      find.descendant(
        of: find.byKey(Key(key)),
        matching: find.byWidgetPredicate((w) => w is ButtonStyleButton),
      ),
    );

void main() {
  testWidgets('resident reconnect and maintenance status have live semantics', (
    tester,
  ) async {
    late ScriptedBridge bridge;
    late ResidentCollectorClient client;
    await tester.runAsync(() async {
      bridge = ScriptedBridge();
      client = ResidentCollectorClient(
        databaseFile: File('fixture.sqlite'),
        settingsFile: File('fixture.toml'),
        start: (_, _) async {
          bridge.emit({'event': 'bridge', 'state': 'connected'});
          return bridge;
        },
      );
      await client.connect();
    });
    final semantics = tester.ensureSemantics();
    try {
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(body: CollectorStatus(client: client)),
        ),
      );
      void check(String label) {
        final data = tester
            .getSemantics(find.bySemanticsLabel(label))
            .getSemanticsData();
        expect(data.flagsCollection.isLiveRegion, isTrue);
        expect(find.text(label), findsOneWidget);
        // ignore: avoid_print
        print(
          'collector_status label="$label" live_region=${data.flagsCollection.isLiveRegion}',
        );
      }

      for (final state in ['replaced', 'reconnecting']) {
        await tester.runAsync(() async {
          bridge.emit({'event': 'bridge', 'state': state});
          await Future<void>.delayed(Duration.zero);
        });
        await tester.pumpAndSettle();
        check('Reconnecting to session collection…');
      }
      bridge.onRequest = (request) => bridge.emit({
        'id': request['id'],
        'event': request['op'] == 'pause' ? 'paused' : 'resumed',
      });
      await tester.runAsync(() async {
        bridge.emit({'event': 'bridge', 'state': 'connected'});
        await Future<void>.delayed(Duration.zero);
      });
      final pause = await tester.runAsync(client.pause);
      await tester.pumpAndSettle();
      check('Session collection is paused during database maintenance.');
      await tester.runAsync(pause!.dispose);
      await tester.runAsync(() async {
        bridge.emit({'event': 'bridge', 'state': 'failed'});
        await Future<void>.delayed(Duration.zero);
      });
      await tester.pumpAndSettle();
      check(
        'Session collection is unavailable. Saved sessions are still shown. Select Refresh to try again.',
      );
      await expectLater(tester, meetsGuideline(labeledTapTargetGuideline));
    } finally {
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.runAsync(client.dispose);
      semantics.dispose();
    }
  });

  for (final disabled in [false, true]) {
    testWidgets(
      'outdated task automatically rewrites with backup; disabled=$disabled',
      (tester) async {
        final root = (await tester.runAsync(
          () => Directory.systemTemp.createTemp('cxv185-panel-'),
        ))!;
        addTearDown(() => root.delete(recursive: true));
        final fixture = AutostartFixture(root, enabled: !disabled);
        // The real startup action completes before opening Settings.
        await tester.runAsync(fixture.collection.initialize);
        final semantics = tester.ensureSemantics();
        final status = (await tester.runAsync(fixture.collection.status))!;
        await _show(
          tester,
          _FakeCollection(
            schedule: status.schedule,
            update: status.autostartUpdate,
          ),
        );
        await tester.pumpAndSettle();
        expect(fixture.creates, 1);
        expect(fixture.backupBeforeCreate, isTrue);
        expect(
          find.textContaining('Start at sign-in was updated.'),
          findsOneWidget,
        );
        final node = tester.getSemantics(
          find.byKey(const Key('background-autostart-update')),
        );
        expect(node.flagsCollection.isLiveRegion, isFalse);
        expect(node.label, isNot(contains(fixture.backups.single.path)));
        expect(find.byKey(const Key('background-backup-path')), findsOneWidget);
        expect(
          RegExp('Installed but turned off').allMatches(node.label).length,
          disabled ? 1 : 0,
        );
        debugPrint(
          'autostart_update label="${node.label}" live_region=${node.flagsCollection.isLiveRegion}',
        );
        semantics.dispose();
      },
    );
  }
  testWidgets('outdated task failure is reported with Retry update', (
    tester,
  ) async {
    final root = (await tester.runAsync(
      () => Directory.systemTemp.createTemp('cxv185-panel-'),
    ))!;
    addTearDown(() => root.delete(recursive: true));
    final fixture = AutostartFixture(root)..createFailure = 'Access is denied.';
    await tester.runAsync(fixture.collection.initialize);
    final status = (await tester.runAsync(fixture.collection.status))!;
    await _show(
      tester,
      _FakeCollection(
        schedule: status.schedule,
        update: status.autostartUpdate,
      ),
    );
    await tester.pumpAndSettle();
    expect(
      find.textContaining('Could not update start at sign-in.'),
      findsOneWidget,
    );
    expect(find.textContaining('Access is denied.'), findsOneWidget);
    expect(find.text('Retry update'), findsOneWidget);
    expect(fixture.creates, 1);
  });

  for (final failRestore in [false, true]) {
    testWidgets('outdated recovery is actionable; failRestore=$failRestore', (
      tester,
    ) async {
      final root = (await tester.runAsync(
        () => Directory.systemTemp.createTemp('cxv185-panel-'),
      ))!;
      addTearDown(() => root.delete(recursive: true));
      final fixture = AutostartFixture(root)
        ..disableReplacement = true
        ..failRestore = failRestore;
      final status = (await tester.runAsync(fixture.collection.status))!;
      final message = failRestore
          ? 'Start at sign-in could not be updated, and the previous setting could not be put back, so it may not run. Choose Retry update. If that fails, import the saved backup shown below in Windows Task Scheduler.'
          : 'Could not update start at sign-in. The previous setting was restored. Choose Retry update.';
      final semantics = tester.ensureSemantics();
      final announcer = await _show(
        tester,
        _FakeCollection(
          schedule: status.schedule,
          update: status.autostartUpdate,
        ),
      );
      expect(find.text(message), findsOneWidget);
      final note = tester.getSemantics(
        find.byKey(const Key('background-autostart-update')),
      );
      expect(note.label, contains(message));
      expect(note.label, isNot(contains(root.path)));
      expect(note.flagsCollection.isLiveRegion, isFalse);
      expect(announcer.messages, [message]);
      expect(announcer.messages.single, isNot(contains(root.path)));
      expect(find.text('Retry update'), findsOneWidget);
      expect(find.text('Copy backup path'), findsOneWidget);
      expect(
        find.byKey(const Key('background-autostart-detail')),
        findsOneWidget,
      );
      expect(
        tester
            .getSemantics(find.byKey(const Key('background-autostart-detail')))
            .label,
        contains('could not be verified'),
      );
      semantics.dispose();
    });
  }

  testWidgets(
    'outdated upgrade note is announced once across two panel opens',
    (tester) async {
      final update = AutostartUpdate(backupPath: r'C:\fixture\previous.xml');
      final collection = _FakeCollection(
        schedule: const ScheduledScanState(installed: true),
        update: update,
      );
      final first = await _show(tester, collection);
      expect(first.messages, [update.message]);
      expect(first.messages.single, isNot(contains('C:')));
      final semantics = tester.ensureSemantics();
      final node = tester.getSemantics(
        find.byKey(const Key('background-autostart-update')),
      );
      expect(node.flagsCollection.isLiveRegion, isFalse);
      expect(find.text('Copy backup path'), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
      final second = await _show(tester, collection);
      expect(second.messages, isEmpty);
      semantics.dispose();
    },
  );
  testWidgets('disabled Background collection has an explicit Turn on action', (
    tester,
  ) async {
    final collection = _FakeCollection(
      schedule: const ScheduledScanState(installed: true, enabled: false),
    );
    final announcer = await _show(tester, collection);
    expect(find.text('Installed but turned off.'), findsOneWidget);
    await tester.tap(find.text('Turn on'));
    await tester.pumpAndSettle();
    expect(collection.calls, ['enable']);
    expect(announcer.messages.last, 'Background collection was turned on.');
    expect(collection.schedule.enabled, isTrue);
  });

  testWidgets('outdated Retry update announces updated rather than installed', (
    tester,
  ) async {
    final collection = _FakeCollection(
      schedule: const ScheduledScanState(installed: true, outdated: true),
      update: AutostartUpdate(error: 'Access is denied.'),
    );
    final announcer = await _show(tester, collection);
    await tester.tap(find.text('Retry update'));
    await tester.pumpAndSettle();
    expect(collection.calls, ['schedule']);
    expect(announcer.messages.last, 'Start at sign-in was updated.');
  });

  testWidgets('off: explains autostart without an interval control', (
    tester,
  ) async {
    await _show(tester, _FakeCollection());
    expect(find.text('Background collection is off.'), findsOneWidget);
    final explanation = _text(tester, 'background-explanation');
    expect(explanation, contains('saved immediately'));
    expect(explanation, contains('not part of Save settings'));
    expect(explanation, contains('Codex hooks.json'));
    expect(explanation, contains('Claude Code settings.json'));
    expect(explanation, contains('backups beside changed files'));
    expect(explanation, contains('migrates supported legacy notify chains'));
    expect(explanation, contains('/hooks'));
    expect(explanation, contains('scheduled task'));
    expect(_text(tester, 'background-codex-state'), 'Not installed');
    expect(_text(tester, 'background-schedule-state'), 'Not scheduled');
    expect(find.byKey(const Key('background-interval')), findsNothing);
  });

  testWidgets('installing shows progress, announces it and keeps focus', (
    tester,
  ) async {
    final collection = _FakeCollection()..gate = Completer<void>();
    final announcer = await _show(tester, collection);
    await tester.tap(find.byKey(const Key('background-codex-install')));
    await tester.pump();
    expect(
      _text(tester, 'background-message'),
      'Installing Codex lifecycle hooks…',
    );
    expect(announcer.messages.last, 'Installing Codex lifecycle hooks…');
    collection.gate!.complete();
    await tester.pumpAndSettle();
    expect(announcer.messages, [
      'Installing Codex lifecycle hooks…',
      'Codex lifecycle hooks installed. Review them in Codex '
          '/hooks and restart the session to activate them.',
    ]);
    expect(_text(tester, 'background-codex-state'), 'Installed');
    expect(
      find.text(
        'Background collection is partly on: '
        'Claude Code hooks not installed; start at sign-in is not installed.',
      ),
      findsOneWidget,
    );
    // The Install button is gone; focus moves to the row's Remove button.
    expect(_focusedButton(), const Key('background-codex-remove'));
  });

  testWidgets('removing restores focus to Install and says what happened', (
    tester,
  ) async {
    final collection = _FakeCollection(codex: HookInstallState.installed);
    final announcer = await _show(tester, collection);
    await tester.tap(find.byKey(const Key('background-codex-remove')));
    await tester.pumpAndSettle();
    expect(collection.calls, ['remove codex']);
    expect(_text(tester, 'background-codex-state'), 'Not installed');
    expect(
      announcer.messages.last,
      'Codex lifecycle hooks removed. The previous hook configuration was restored.',
    );
    expect(_focusedButton(), const Key('background-codex-install'));
    collection.restores = false;
    await tester.tap(find.byKey(const Key('background-codex-install')));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('background-codex-remove')));
    await tester.pumpAndSettle();
    expect(announcer.messages.last, 'Codex lifecycle hooks removed.');
  });

  testWidgets('focus survives the schedule row and refresh', (tester) async {
    final collection = _FakeCollection();
    await _show(tester, collection);
    await tester.tap(find.byKey(const Key('background-schedule-install')));
    await tester.pumpAndSettle();
    expect(_focusedButton(), const Key('background-schedule-install'));
    await tester.tap(find.byKey(const Key('background-schedule-remove')));
    await tester.pumpAndSettle();
    expect(_focusedButton(), const Key('background-schedule-install'));
    await tester.tap(find.byKey(const Key('background-refresh')));
    await tester.pumpAndSettle();
    expect(_focusedButton(), const Key('background-refresh'));
  });

  testWidgets('a failure names the action and returns focus to its button', (
    tester,
  ) async {
    final collection = _FakeCollection()..failWith = 'Access is denied.';
    final announcer = await _show(tester, collection);
    await tester.tap(find.byKey(const Key('background-schedule-install')));
    await tester.pumpAndSettle();
    expect(
      announcer.messages.last,
      'Could not set start at sign-in. Access is denied.',
    );
    expect(_text(tester, 'background-message'), announcer.messages.last);
    expect(_text(tester, 'background-schedule-state'), 'Not scheduled');
    expect(_focusedButton(), const Key('background-schedule-install'));
    await tester.tap(find.byKey(const Key('background-claude-install')));
    await tester.pumpAndSettle();
    expect(
      announcer.messages.last,
      'Could not install Claude Code hooks. Access is denied.',
    );
  });

  testWidgets('a failed last run needs attention, a running one does not', (
    tester,
  ) async {
    final collection = _FakeCollection(
      codex: HookInstallState.installed,
      claude: HookInstallState.installed,
      schedule: ScheduledScanState(
        installed: true,
        intervalMinutes: 5,
        lastRun: DateTime(2026, 9, 30, 20, 14, 44),
        lastResult: 3,
      ),
      scan: '2026-09-30T18:14:44.000Z',
    );
    await _show(tester, collection);
    expect(
      _text(tester, 'background-summary'),
      'Background collection needs attention: '
      'the last scheduled scan failed (code 3).',
    );
    expect(
      _text(tester, 'background-schedule-state'),
      'Starts at sign-in; checked every 5 minutes; last ran 2026-09-30 20:14, '
      'failed with code 3',
    );
    collection.schedule = ScheduledScanState(
      installed: true,
      intervalMinutes: 5,
      lastRun: DateTime(2026, 9, 30, 20, 14, 44),
      lastResult: 267009,
    );
    await tester.tap(find.byKey(const Key('background-refresh')));
    await tester.pumpAndSettle();
    expect(_text(tester, 'background-summary'), 'Background collection is on.');
    expect(
      _text(tester, 'background-schedule-state'),
      'Starts at sign-in; checked every 5 minutes; running now',
    );
  });

  testWidgets('every timestamp is one local format', (tester) async {
    final collection = _FakeCollection(scan: '2026-09-30T18:14:44.000Z');
    await _show(tester, collection);
    final expected = BackgroundCollectionPanel.formatLocal(
      DateTime.parse('2026-09-30T18:14:44Z'),
    );
    expect(find.text('Last scan finished: $expected'), findsOneWidget);
    expect(find.text('Last session collected: $expected'), findsOneWidget);
    expect(expected, matches(RegExp(r'^\d{4}-\d\d-\d\d \d\d:\d\d$')));
    expect(BackgroundCollectionPanel.formatStored(null), 'Never');
    expect(BackgroundCollectionPanel.formatStored('not a date'), 'Never');
  });

  testWidgets('legacy notify explains the wrapper and missing link', (
    tester,
  ) async {
    const detail =
        'Collector registered through legacy notify. Wrapper → gone.exe (missing).';
    await _show(
      tester,
      _FakeCollection(codex: HookInstallState.outdated, codexDetail: detail),
    );
    expect(_text(tester, 'background-codex-state'), contains(detail));
    expect(find.text('Update Codex lifecycle hooks'), findsOneWidget);
  });

  testWidgets('a broken configuration shows its path with copy and open', (
    tester,
  ) async {
    final collection = _FakeCollection(
      claude: HookInstallState.error,
      claudeDetail: 'invalid Claude JSON; repair configuration before setup',
      codex: HookInstallState.outdated,
    );
    final opened = <String>[];
    final copied = <String>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          copied.add((call.arguments as Map)['text'] as String);
        }
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    final announcer = await _show(
      tester,
      collection,
      onOpenFolder: (folder) async => opened.add(folder),
    );
    expect(
      _text(tester, 'background-summary'),
      startsWith('Background collection needs attention: '),
    );
    expect(
      _text(tester, 'background-claude-state'),
      'Needs attention: invalid Claude JSON; repair configuration before setup',
    );
    expect(
      _text(tester, 'background-claude-path'),
      'Configuration file: $_claudeSettings',
    );
    expect(find.byKey(const Key('background-claude-install')), findsNothing);
    expect(find.byKey(const Key('background-claude-remove')), findsNothing);
    expect(
      _text(tester, 'background-codex-state'),
      'Out of date. Update to fix.',
    );
    expect(find.text('Update Codex lifecycle hooks'), findsOneWidget);
    await tester.tap(find.byKey(const Key('background-claude-copy-path')));
    await tester.pumpAndSettle();
    expect(copied, [_claudeSettings]);
    expect(announcer.messages.last, 'Path copied.');
    await tester.tap(find.byKey(const Key('background-claude-open-folder')));
    await tester.pumpAndSettle();
    expect(opened, [p.join(_home, '.claude')]);
  });

  testWidgets('an unsupported scheduler shows a plain statement', (
    tester,
  ) async {
    await _show(tester, _FakeCollection(supported: false));
    expect(
      _text(tester, 'background-schedule-state'),
      'Not available on this operating system yet.',
    );
    expect(find.byKey(const Key('background-schedule-install')), findsNothing);
    expect(find.byKey(const Key('background-interval')), findsNothing);
  });

  testWidgets('a status failure clears stale rows and retry recovers', (
    tester,
  ) async {
    final collection = _FakeCollection(codex: HookInstallState.installed);
    await _show(tester, collection);
    expect(find.byKey(const Key('background-codex-state')), findsOneWidget);
    collection.statusFailure = const BackgroundCollectionException(
      'The session collector could not be started.',
    );
    await tester.tap(find.byKey(const Key('background-refresh')));
    await tester.pumpAndSettle();
    expect(
      _text(tester, 'background-summary'),
      'Status unavailable: The session collector could not be started.',
    );
    expect(find.byKey(const Key('background-codex-state')), findsNothing);
    expect(find.byKey(const Key('background-codex-remove')), findsNothing);
    collection.statusFailure = null;
    await tester.tap(find.byKey(const Key('background-refresh')));
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('background-codex-state')), findsOneWidget);
  });

  testWidgets('buttons are disabled while a change runs', (tester) async {
    final collection = _FakeCollection()..gate = Completer<void>();
    await _show(tester, collection);
    await tester.tap(find.byKey(const Key('background-codex-install')));
    await tester.pump();
    expect(_button(tester, 'background-claude-install').onPressed, isNull);
    collection.gate!.complete();
    await tester.pumpAndSettle();
    expect(_button(tester, 'background-claude-install').onPressed, isNotNull);
  });

  testWidgets(
    'buttons stay disabled through the whole change, refresh included',
    (tester) async {
      final collection = _FakeCollection();
      await _show(tester, collection);
      collection.statusGate = Completer<void>();
      await tester.tap(find.byKey(const Key('background-codex-install')));
      await tester.pump();
      await tester.pump();
      // The change itself is done and the status is being re-read.
      expect(collection.calls, ['install codex']);
      expect(_button(tester, 'background-claude-install').onPressed, isNull);
      expect(_button(tester, 'background-refresh').onPressed, isNull);
      collection.statusGate!.complete();
      await tester.pumpAndSettle();
      expect(_button(tester, 'background-claude-install').onPressed, isNotNull);
    },
  );

  testWidgets('focus falls back to Refresh when the target button is gone', (
    tester,
  ) async {
    final collection = _FakeCollection()..failWith = 'Access is denied.';
    await _show(tester, collection);
    collection.statusFailure = const BackgroundCollectionException('Down.');
    await tester.tap(find.byKey(const Key('background-schedule-install')));
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('background-schedule-install')), findsNothing);
    expect(_focusedButton(), const Key('background-refresh'));
  });

  testWidgets('a folder that cannot be opened is announced', (tester) async {
    final collection = _FakeCollection(
      claude: HookInstallState.error,
      claudeDetail: 'invalid Claude JSON',
    );
    final announcer = await _show(
      tester,
      collection,
      onOpenFolder: (_) async => throw const FileSystemException('nope'),
    );
    await tester.tap(find.byKey(const Key('background-claude-open-folder')));
    await tester.pumpAndSettle();
    expect(announcer.messages.last, 'Could not open the folder.');
    expect(_text(tester, 'background-message'), 'Could not open the folder.');
  });

  testWidgets('a stopped run reads as stopped, not failed', (tester) async {
    final collection = _FakeCollection(
      codex: HookInstallState.installed,
      claude: HookInstallState.installed,
      schedule: ScheduledScanState(
        installed: true,
        intervalMinutes: 5,
        lastRun: DateTime(2026, 9, 30, 20, 14),
        lastResult: 267014,
      ),
    );
    await _show(tester, collection);
    expect(_text(tester, 'background-summary'), 'Background collection is on.');
    expect(
      _text(tester, 'background-schedule-state'),
      'Starts at sign-in; checked every 5 minutes; last ran 2026-09-30 20:14, stopped',
    );
  });

  testWidgets('keyboard: tab reaches a button and Enter activates it', (
    tester,
  ) async {
    final collection = _FakeCollection();
    await _show(tester, collection);
    var reached = false;
    for (var i = 0; i < 10 && !reached; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      reached = _focusedButton() == const Key('background-codex-install');
    }
    expect(reached, isTrue);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(collection.calls, ['install codex']);
    // Keyboard users keep their place: focus is on Remove, so Enter or Space
    // would act on the button they are looking at.
    expect(_focusedButton(), const Key('background-codex-remove'));
  });

  testWidgets(
    'semantics: live summary and named buttons without interval control',
    (tester) async {
      final semantics = tester.ensureSemantics();
      final collection = _FakeCollection(codex: HookInstallState.installed);
      await _show(tester, collection);
      final summary = tester.getSemantics(
        find.byKey(const Key('background-summary')),
      );
      expect(
        summary.label,
        'Background collection is partly on: Claude Code hooks not installed; '
        'start at sign-in is not installed.',
      );
      expect(summary.flagsCollection.isLiveRegion, isTrue);
      final remove = tester.getSemantics(
        find.byKey(const Key('background-codex-remove')),
      );
      expect(remove.label, contains('Remove Codex lifecycle hooks'));
      expect(remove.flagsCollection.isButton, isTrue);
      expect(remove.getSemanticsData().hasAction(SemanticsAction.tap), isTrue);
      final install = tester.getSemantics(
        find.byKey(const Key('background-claude-install')),
      );
      expect(install.label, contains('Install Claude Code hooks'));
      expect(find.byKey(const Key('background-interval')), findsNothing);
      final message = tester.getSemantics(
        find.byKey(const Key('background-message')),
      );
      expect(message.flagsCollection.isLiveRegion, isTrue);
      semantics.dispose();
    },
  );

  testWidgets('a narrow window stacks each row instead of overflowing', (
    tester,
  ) async {
    await _show(tester, _FakeCollection(), width: 560);
    expect(tester.takeException(), isNull);
    expect(find.byKey(const Key('background-codex-install')), findsOneWidget);
  });

  testWidgets('the settings screen hides the section without a collector', (
    tester,
  ) async {
    await tester.pumpWidget(MaterialApp(home: SettingsScreen()));
    expect(find.text('Background collection'), findsNothing);
    await tester.pumpWidget(
      MaterialApp(
        home: SettingsScreen(backgroundCollection: _FakeCollection()),
      ),
    );
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(
      find.text('Background collection'),
      200,
      scrollable: find.byType(Scrollable).first,
    );
    expect(find.text('Background collection'), findsOneWidget);
    expect(find.text('Background collection is off.'), findsOneWidget);
  });

  // Headless screenshots for the UX review. Set CXV_EVIDENCE_DIR to write them.
  final evidenceDir = Platform.environment['CXV_EVIDENCE_DIR'];
  testWidgets('evidence: panel screenshots per state', skip: evidenceDir == null, (
    tester,
  ) async {
    await tester.runAsync(() async {
      final loader = FontLoader('Segoe UI');
      loader.addFont(
        File(
          r'C:\Windows\Fonts\segoeui.ttf',
        ).readAsBytes().then((b) => ByteData.view(b.buffer)),
      );
      await loader.load();
    });
    Future<void> shoot(
      String name,
      _FakeCollection collection, {
      Brightness brightness = Brightness.light,
      bool highContrast = false,
      double width = 1100,
      Future<void> Function()? act,
    }) async {
      final key = GlobalKey();
      tester.view.physicalSize = Size(width, 760);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        RepaintBoundary(
          key: key,
          child: MaterialApp(
            theme: ThemeData(
              brightness: brightness,
              fontFamily: 'Segoe UI',
              colorScheme: ColorScheme.fromSeed(
                seedColor: Colors.blueGrey,
                brightness: brightness,
                contrastLevel: highContrast ? 1 : 0,
              ),
            ),
            builder: (context, child) => MediaQuery(
              data: MediaQuery.of(context).copyWith(highContrast: highContrast),
              child: child!,
            ),
            home: Scaffold(
              body: Padding(
                padding: const EdgeInsets.all(24),
                child: SingleChildScrollView(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      const Text(
                        'Settings / Background collection',
                        style: TextStyle(fontSize: 20),
                      ),
                      const SizedBox(height: 12),
                      BackgroundCollectionPanel(
                        collection: collection,
                        onOpenFolder: (_) async {},
                      ),
                    ],
                  ),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      await act?.call();
      await tester.runAsync(() async {
        final boundary =
            key.currentContext!.findRenderObject() as RenderRepaintBoundary;
        final image = await boundary.toImage();
        final data = await image.toByteData(format: ui.ImageByteFormat.png);
        await File(
          '$evidenceDir/$name.png',
        ).writeAsBytes(data!.buffer.asUint8List());
      });
    }

    for (final failRestore in [false, true]) {
      final root = (await tester.runAsync(
        () => Directory.systemTemp.createTemp('cxv185-panel-'),
      ))!;
      addTearDown(() => root.delete(recursive: true));
      final fixture = AutostartFixture(root)
        ..disableReplacement = true
        ..failRestore = failRestore;
      final status = (await tester.runAsync(fixture.collection.status))!;
      for (final dark in [false, true]) {
        await shoot(
          'background-recovery-${failRestore ? 'failed' : 'restored'}-${dark ? 'dark' : 'light'}',
          _FakeCollection(
            schedule: status.schedule,
            update: status.autostartUpdate,
          ),
          brightness: dark ? Brightness.dark : Brightness.light,
          highContrast: dark,
        );
      }
    }
    final ran = DateTime(2026, 9, 30, 20, 14, 44);
    const scan = '2026-09-30T18:14:44.000Z';
    await shoot('background-off', _FakeCollection());
    await shoot(
      'background-updated',
      _FakeCollection(
        schedule: const ScheduledScanState(installed: true),
        update: AutostartUpdate(
          backupPath:
              r'C:\AppData\CodexSessionViewer\logs\task-backups\background-collection-2026-10-23.xml',
        ),
      ),
    );
    await shoot(
      'background-updated-disabled',
      _FakeCollection(
        schedule: const ScheduledScanState(installed: true, enabled: false),
        update: AutostartUpdate(
          backupPath:
              r'C:\AppData\CodexSessionViewer\logs\task-backups\background-collection-2026-10-23.xml',
          keptDisabled: true,
        ),
      ),
    );
    await shoot(
      'background-outdated-retry',
      _FakeCollection(
        schedule: const ScheduledScanState(installed: true, outdated: true),
        update: AutostartUpdate(
          error: 'Task Scheduler refused the task: Access is denied.',
        ),
      ),
    );

    for (final dark in [false, true]) {
      for (final contrast in [false, true]) {
        if (!dark && !contrast) continue;
        final suffix =
            '${dark ? 'dark' : 'light'}${contrast ? '-high-contrast' : ''}';
        await shoot(
          'background-updated-disabled-$suffix',
          _FakeCollection(
            schedule: const ScheduledScanState(installed: true, enabled: false),
            update: AutostartUpdate(
              backupPath:
                  r'C:\AppData\CodexSessionViewer\logs\task-backups\previous.xml',
              keptDisabled: true,
            ),
          ),
          brightness: dark ? Brightness.dark : Brightness.light,
          highContrast: contrast,
        );
        await shoot(
          'background-outdated-retry-$suffix',
          _FakeCollection(
            schedule: const ScheduledScanState(installed: true, outdated: true),
            update: AutostartUpdate(
              error: 'Windows could not update the setting. Access is denied.',
            ),
          ),
          brightness: dark ? Brightness.dark : Brightness.light,
          highContrast: contrast,
        );
      }
    }
    await shoot(
      'background-installed',
      _FakeCollection(
        codex: HookInstallState.installed,
        claude: HookInstallState.installed,
        schedule: ScheduledScanState(
          installed: true,
          intervalMinutes: 5,
          lastRun: ran,
          lastResult: 0,
        ),
        scan: scan,
      ),
    );
    await shoot(
      'background-partial',
      _FakeCollection(
        codex: HookInstallState.installed,
        claude: HookInstallState.outdated,
        schedule: ScheduledScanState(
          installed: true,
          intervalMinutes: 15,
          lastRun: ran,
          lastResult: 0,
        ),
        scan: scan,
      ),
    );
    await shoot(
      'background-attention-failed-run',
      _FakeCollection(
        codex: HookInstallState.installed,
        claude: HookInstallState.installed,
        schedule: ScheduledScanState(
          installed: true,
          intervalMinutes: 5,
          lastRun: ran,
          lastResult: 3,
        ),
        scan: scan,
      ),
    );
    await shoot(
      'background-error-config-path',
      _FakeCollection(
        codex: HookInstallState.installed,
        claude: HookInstallState.error,
        claudeDetail: 'invalid Claude JSON; repair configuration before setup',
      ),
    );
    await shoot(
      'background-focus-after-install',
      _FakeCollection(),
      act: () async {
        await tester.tap(find.byKey(const Key('background-codex-install')));
        await tester.pumpAndSettle();
      },
    );
    await shoot(
      'background-keyboard-focus-ring',
      _FakeCollection(),
      act: () async {
        // Keyboard highlight mode: the ring shows on the surviving button.
        FocusManager.instance.highlightStrategy =
            FocusHighlightStrategy.alwaysTraditional;
        addTearDown(
          () => FocusManager.instance.highlightStrategy =
              FocusHighlightStrategy.automatic,
        );
        await tester.tap(find.byKey(const Key('background-codex-install')));
        await tester.pumpAndSettle();
        expect(_focusedButton(), const Key('background-codex-remove'));
      },
    );
    await shoot(
      'background-narrow',
      _FakeCollection(
        codex: HookInstallState.installed,
        claude: HookInstallState.notInstalled,
      ),
      width: 560,
    );
    await shoot(
      'background-unsupported-dark',
      _FakeCollection(codex: HookInstallState.installed, supported: false),
      brightness: Brightness.dark,
    );
  });
}
