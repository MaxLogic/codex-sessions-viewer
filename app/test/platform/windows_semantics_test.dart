@TestOn('windows')
library;

import 'package:codex_sessions_viewer/src/platform/windows_semantics.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  testWidgets(
    'a late Windows accessibility request resends the whole tree once',
    (tester) async {
      final dispatcher = tester.platformDispatcher;
      final previous = dispatcher.onSemanticsEnabledChanged;
      dispatcher.semanticsEnabledTestValue = false;
      try {
        installWindowsSemanticsSync(tester.binding);
        Widget tree(String label) => Directionality(
          textDirection: TextDirection.ltr,
          child: Semantics(
            container: true,
            explicitChildNodes: true,
            label: 'parent',
            child: Semantics(
              container: true,
              label: label,
              child: const SizedBox.expand(),
            ),
          ),
        );
        await tester.pumpWidget(tree('child'));
        final root = tester
            .binding
            .renderViews
            .single
            .owner!
            .semanticsOwner!
            .rootSemanticsNode!;
        final child = tester.getSemantics(find.bySemanticsLabel('child'));
        final parent = child.parent!;
        final bounds = [root.rect, parent.rect, child.rect];
        expect(root.id, 0);
        expect(child.id, isNonZero);
        expect(root.debugIsDirty, isFalse);
        dispatcher.semanticsEnabledTestValue = true;
        expect(tester.binding.hasScheduledFrame, isTrue);
        for (final node in [root, parent, child]) {
          expect(node.debugIsDirty, isTrue);
        }
        expect([root.rect, parent.rect, child.rect], bounds);
        await tester.pumpWidget(tree('changed'));
        expect(root.debugIsDirty, isFalse);
        expect(
          tester.getSemantics(find.bySemanticsLabel('changed')).id,
          child.id,
        );
        expect(child.parent, same(parent));
        expect(child.debugIsDirty, isFalse);
      } finally {
        dispatcher.onSemanticsEnabledChanged = previous;
        dispatcher.semanticsEnabledTestValue = false;
        dispatcher.clearSemanticsEnabledTestValue();
      }
    },
  );
}
