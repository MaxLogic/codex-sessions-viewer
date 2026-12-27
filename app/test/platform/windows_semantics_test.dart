@TestOn('windows')
library;

import 'dart:ui' as ui;

import 'package:codex_sessions_viewer/src/platform/windows_semantics.dart';
import 'package:flutter/semantics.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends AutomatedTestWidgetsFlutterBinding
    with WindowsSemanticsRoot {
  final guarded = <bool>[];
  @override
  ui.SemanticsUpdateBuilder createSemanticsUpdateBuilder() {
    final builder = super.createSemanticsUpdateBuilder();
    guarded.add(builder is InitialTreeBuilder);
    return builder;
  }
}

void main() {
  final binding = _Binding();
  testWidgets(
    'a child cannot become the first native root, then normal deltas pass',
    (tester) async {
      final dispatcher = tester.platformDispatcher;
      dispatcher.semanticsEnabledTestValue = false;
      try {
        Widget tree(String text) => Directionality(
          textDirection: TextDirection.ltr,
          child: Semantics(
            container: true,
            label: text,
            child: const SizedBox.expand(),
          ),
        );
        await tester.pumpWidget(tree('first'));
        expect(binding.renderViews.single.owner!.semanticsOwner, isNull);
        dispatcher.semanticsEnabledTestValue = true;
        // Recreate a partial first update before the actual tree is flushed.
        final orphanOwner = SemanticsOwner(
          onSemanticsUpdate: (update) => update.dispose(),
        );
        final child = SemanticsNode()..rect = const Rect.fromLTWH(0, 0, 20, 20);
        child.attach(orphanOwner);
        orphanOwner.sendSemanticsUpdate();
        orphanOwner.dispose();
        expect(binding.guarded, [true]);
        await tester.pump();
        expect(binding.guarded, [true, true]);
        final root = binding
            .renderViews
            .single
            .owner!
            .semanticsOwner!
            .rootSemanticsNode!;
        expect(root.id, 0);
        final id = tester.getSemantics(find.bySemanticsLabel('first')).id;
        await tester.pumpWidget(tree('updated'));
        final updated = tester.getSemantics(find.bySemanticsLabel('updated'));
        expect(updated.id, id);
        expect(updated.label, 'updated');
        expect(binding.guarded, [true, true, false]);
      } finally {
        dispatcher.semanticsEnabledTestValue = false;
        dispatcher.clearSemanticsEnabledTestValue();
      }
    },
    semanticsEnabled: false,
  );
}
