import 'dart:ui' as ui;

import 'package:flutter/semantics.dart';
import 'package:flutter/widgets.dart';

import 'app_locations.dart';

/// The Windows bridge is created on the first MSAA/UIA request. It discards
/// updates sent before that, then adopts the first arriving subtree as its
/// root. A later update parenting that "root" crashes Flutter 3.47.9 in
/// AccessibilityBridge::CreateRemoveReparentedNodesUpdate.
void installWindowsSemanticsSync(WidgetsBinding binding) {
  if (AppLocations.currentPlatform != AppHostPlatform.windows) return;
  final dispatcher = binding.platformDispatcher;
  final previous = dispatcher.onSemanticsEnabledChanged;
  void sync() {
    if (!dispatcher.semanticsEnabled) return;
    for (final view in binding.renderViews) {
      final root = view.owner?.semanticsOwner?.rootSemanticsNode;
      if (root == null) continue; // Flutter will send the initial tree itself.
      markSemanticsTreeForResend(root);
      binding.scheduleFrame();
    }
  }

  dispatcher.onSemanticsEnabledChanged = () {
    previous?.call();
    sync();
  };
  sync();
}

/// Flutter exposes no public "resend" operation. Changing and immediately
/// restoring geometry marks a node dirty without publishing temporary bounds.
/// Include all children so the native tree can resolve every referenced ID.
void markSemanticsTreeForResend(SemanticsNode root) {
  final bounds = root.rect;
  root
    ..rect = bounds == ui.Rect.zero
        ? const ui.Rect.fromLTWH(0, 0, 1, 1)
        : ui.Rect.zero
    ..rect = bounds;
  root.visitChildren((child) {
    markSemanticsTreeForResend(child);
    return true;
  });
}
