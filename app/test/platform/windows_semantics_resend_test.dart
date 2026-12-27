@TestOn('windows')
library;

import 'dart:ui' as ui;

import 'package:codex_sessions_viewer/src/platform/windows_semantics.dart';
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
    'a cached tree retries an incomplete first delta with original bounds',
    (tester) async {
      final dispatcher = tester.platformDispatcher;
      dispatcher.semanticsEnabledTestValue = false;
      try {
        Widget tree(String text) => Directionality(
          textDirection: TextDirection.ltr,
          child: Semantics(
            container: true,
            explicitChildNodes: true,
            label: 'parent',
            child: Semantics(
              container: true,
              label: text,
              child: const SizedBox.expand(),
            ),
          ),
        );
        await tester.pumpWidget(tree('first'));
        final root = binding
            .renderViews
            .single
            .owner!
            .semanticsOwner!
            .rootSemanticsNode!;
        final child = tester.getSemantics(find.bySemanticsLabel('first'));
        final bounds = [root.rect, child.rect];
        expect(binding.guarded, isNotEmpty);
        expect(binding.guarded, everyElement(isFalse));
        binding.guarded.clear();
        dispatcher.semanticsEnabledTestValue = true;
        await tester.pumpWidget(tree('second'));
        expect(binding.guarded, [true]);
        expect(binding.hasScheduledFrame, isTrue);
        await tester.pump();
        expect(binding.guarded, [true, true]);
        expect([root.rect, child.rect], bounds);
        await tester.pumpWidget(tree('third'));
        expect(binding.guarded, [true, true, false]);
        expect(
          tester.getSemantics(find.bySemanticsLabel('third')).id,
          child.id,
        );
      } finally {
        dispatcher.semanticsEnabledTestValue = false;
        dispatcher.clearSemanticsEnabledTestValue();
      }
    },
  );
}
