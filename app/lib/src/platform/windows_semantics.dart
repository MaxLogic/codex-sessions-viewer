import 'dart:typed_data';
import 'dart:ui';

import 'package:flutter/semantics.dart' show SemanticsNode;
import 'package:flutter/widgets.dart';

import 'app_locations.dart';

void initializeViewerBinding() {
  if (AppLocations.currentPlatform == AppHostPlatform.windows) {
    _ViewerBinding();
  } else {
    WidgetsFlutterBinding.ensureInitialized();
  }
}

class _ViewerBinding extends WidgetsFlutterBinding with WindowsSemanticsRoot {}

/// Flutter on Windows (3.47.9 and 3.50.4) adopts the first arriving subtree as
/// its AXTree root. If this is a child, parenting it later dereferences null
/// in AccessibilityBridge::CreateRemoveReparentedNodesUpdate. Guard only the
/// initial snapshot of the viewer's single window. Deltas are normal after it.
mixin WindowsSemanticsRoot on WidgetsBinding {
  bool _ready = false;
  bool _retried = false;

  @override
  SemanticsUpdateBuilder createSemanticsUpdateBuilder() {
    final builder = super.createSemanticsUpdateBuilder();
    if (_ready || !platformDispatcher.semanticsEnabled) return builder;
    return InitialTreeBuilder(builder, (complete) {
      _ready = complete;
      if (complete || _retried) return;
      // Retry once after serialization has finished clearing its dirty set.
      // Avoid spinning the UI thread on a persistently malformed tree.
      _retried = true;
      scheduleFrameCallback((_) {
        if (_ready) return;
        for (final view in renderViews) {
          final root = view.owner?.semanticsOwner?.rootSemanticsNode;
          if (root != null) _markForResend(root);
        }
      });
    });
  }
}

/// Flutter exposes no public resend operation. Changing and immediately
/// restoring geometry marks the node dirty without publishing temporary bounds.
void _markForResend(SemanticsNode node) {
  final bounds = node.rect;
  node
    ..rect = bounds == Rect.zero ? const Rect.fromLTWH(0, 0, 1, 1) : Rect.zero
    ..rect = bounds;
  node.visitChildren((child) {
    _markForResend(child);
    return true;
  });
}

/// Forward Flutter's typed builder API unchanged, retaining only traversal
/// edges until build(). Windows constructs its AXTree in traversal order.
class InitialTreeBuilder implements SemanticsUpdateBuilder {
  InitialTreeBuilder(this._inner, this._onBuild);

  final SemanticsUpdateBuilder _inner;
  final void Function(bool complete) _onBuild;
  final _children = <int, Int32List>{};

  bool get _complete {
    final pending = [0];
    final seen = <int>{};
    while (pending.isNotEmpty) {
      final id = pending.removeLast();
      final children = _children[id];
      if (children == null || !seen.add(id)) return false;
      pending.addAll(children);
    }
    return seen.length == _children.length;
  }

  @override
  SemanticsUpdate build() {
    final complete = _complete;
    final update = _inner.build();
    _onBuild(complete);
    if (complete) return update;
    update.dispose();
    return SemanticsUpdateBuilder().build();
  }

  @override
  void updateCustomAction({
    required int id,
    String? label,
    String? hint,
    int overrideId = -1,
  }) {
    _inner.updateCustomAction(
      id: id,
      label: label,
      hint: hint,
      overrideId: overrideId,
    );
  }

  @override
  void updateNode({
    required int id,
    required SemanticsFlags flags,
    required int actions,
    required int maxValueLength,
    required int currentValueLength,
    required int textSelectionBase,
    required int textSelectionExtent,
    required int platformViewId,
    required int scrollChildren,
    required int scrollIndex,
    required int traversalParent,
    required double scrollPosition,
    required double scrollExtentMax,
    required double scrollExtentMin,
    required Rect rect,
    required String identifier,
    required String label,
    required List<StringAttribute> labelAttributes,
    required String value,
    required List<StringAttribute> valueAttributes,
    required String increasedValue,
    required List<StringAttribute> increasedValueAttributes,
    required String decreasedValue,
    required List<StringAttribute> decreasedValueAttributes,
    required String hint,
    required List<StringAttribute> hintAttributes,
    required String tooltip,
    required TextDirection? textDirection,
    required Float64List transform,
    required Float64List hitTestTransform,
    required Int32List childrenInTraversalOrder,
    required Int32List childrenInHitTestOrder,
    required Int32List additionalActions,
    int headingLevel = 0,
    String linkUrl = '',
    SemanticsRole role = SemanticsRole.none,
    required List<String>? controlsNodes,
    SemanticsValidationResult validationResult = SemanticsValidationResult.none,
    SemanticsHitTestBehavior hitTestBehavior = SemanticsHitTestBehavior.defer,
    required SemanticsInputType inputType,
    required Locale? locale,
    required String minValue,
    required String maxValue,
  }) {
    _children[id] = childrenInTraversalOrder;
    _inner.updateNode(
      id: id,
      flags: flags,
      actions: actions,
      maxValueLength: maxValueLength,
      currentValueLength: currentValueLength,
      textSelectionBase: textSelectionBase,
      textSelectionExtent: textSelectionExtent,
      platformViewId: platformViewId,
      scrollChildren: scrollChildren,
      scrollIndex: scrollIndex,
      traversalParent: traversalParent,
      scrollPosition: scrollPosition,
      scrollExtentMax: scrollExtentMax,
      scrollExtentMin: scrollExtentMin,
      rect: rect,
      identifier: identifier,
      label: label,
      labelAttributes: labelAttributes,
      value: value,
      valueAttributes: valueAttributes,
      increasedValue: increasedValue,
      increasedValueAttributes: increasedValueAttributes,
      decreasedValue: decreasedValue,
      decreasedValueAttributes: decreasedValueAttributes,
      hint: hint,
      hintAttributes: hintAttributes,
      tooltip: tooltip,
      textDirection: textDirection,
      transform: transform,
      hitTestTransform: hitTestTransform,
      childrenInTraversalOrder: childrenInTraversalOrder,
      childrenInHitTestOrder: childrenInHitTestOrder,
      additionalActions: additionalActions,
      headingLevel: headingLevel,
      linkUrl: linkUrl,
      role: role,
      controlsNodes: controlsNodes,
      validationResult: validationResult,
      hitTestBehavior: hitTestBehavior,
      inputType: inputType,
      locale: locale,
      minValue: minValue,
      maxValue: maxValue,
    );
  }
}
