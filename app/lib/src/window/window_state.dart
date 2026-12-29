import 'dart:async';

import 'package:flutter/widgets.dart';
import 'package:screen_retriever/screen_retriever.dart';
import 'package:window_manager/window_manager.dart';

import '../config/app_settings.dart';
import '../platform/app_locations.dart';

class PersistedWindowState {
  const PersistedWindowState({
    required this.x,
    required this.y,
    required this.width,
    required this.height,
    required this.isMaximized,
  });

  final double x;
  final double y;
  final double width;
  final double height;
  final bool isMaximized;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is PersistedWindowState &&
          x == other.x &&
          y == other.y &&
          width == other.width &&
          height == other.height &&
          isMaximized == other.isMaximized;

  @override
  int get hashCode => Object.hash(x, y, width, height, isMaximized);
}

abstract interface class WindowStatePersistence {
  Future<PersistedWindowState?> load();
  Future<void> save(PersistedWindowState state);
}

class WindowStateStore implements WindowStatePersistence {
  const WindowStateStore(this.repository);

  final SettingsRepository repository;

  /// Window placement is restored before the first frame, so it never
  /// creates the settings file: creation may run first-run WSL detection,
  /// which belongs to the settings startup after the first frame. Until
  /// then there is no placement to restore and moves are not saved.
  @override
  Future<PersistedWindowState?> load() async {
    final placement = (await repository.loadIfPresent())?.ui.window;
    if (placement == null) {
      return null;
    }
    return PersistedWindowState(
      x: placement.x,
      y: placement.y,
      width: placement.width,
      height: placement.height,
      isMaximized: placement.isMaximized,
    );
  }

  @override
  Future<void> save(PersistedWindowState state) async {
    await repository.updateIfPresent(
      (settings) => settings.copyWith(
        ui: settings.ui.copyWith(
          window: WindowPlacementSettings(
            x: state.x,
            y: state.y,
            width: state.width,
            height: state.height,
            isMaximized: state.isMaximized,
          ),
        ),
      ),
    );
  }
}

abstract interface class AppWindowManager {
  Rect get bounds;
  set bounds(Rect value);
  bool get isMaximized;
  bool get isMinimized;
  void maximize();
  void startTracking(VoidCallback onChange);
  void dispose();
}

class PluginAppWindowManager implements AppWindowManager {
  // Resolve lazily inside best-effort startup, before the runner shows the
  // first frame. Keep the same native window even if focus later changes.
  Window? _window;
  Window get _target => _window ??=
      WindowManager.instance.getCurrent() ??
      (throw StateError('No viewer window available'));
  ListenerId? _listener;

  @override
  Rect get bounds => placementBounds(_target, AppLocations.currentPlatform);

  @visibleForTesting
  static Rect placementBounds(Window window, AppHostPlatform platform) {
    final frame = window.bounds.toRect();
    // GTK restores before mapping, when frame decorations measure zero.
    // Keep the frame origin but persist the content size, as gtk_window_resize
    // expects, so a title bar is never added again on the next launch.
    if (platform == AppHostPlatform.linux) {
      return frame.topLeft & window.contentBounds.toRect().size;
    }
    return frame;
  }

  @override
  set bounds(Rect value) => _target.bounds = value.toNative();

  @override
  bool get isMaximized => _target.isMaximized;

  @override
  bool get isMinimized => _target.isMinimized;

  @override
  void maximize() => _target.maximize();

  @override
  void startTracking(VoidCallback onChange) {
    _listener ??= _target.addListener((event) {
      if (event is WindowMovedEvent ||
          event is WindowResizedEvent ||
          event is WindowMaximizedEvent ||
          event is WindowRestoredEvent) {
        onChange();
      }
    });
  }

  @override
  void dispose() {
    final id = _listener;
    if (id != null) _window?.removeListener(id);
    _listener = null;
    _window?.dispose();
    _window = null;
  }
}

abstract interface class WindowDisplayProvider {
  Future<List<Rect>> visibleFrames();
}

class ScreenRetrieverDisplayProvider implements WindowDisplayProvider {
  const ScreenRetrieverDisplayProvider();

  @override
  Future<List<Rect>> visibleFrames() async {
    final displays = DisplayManager.instance.getAll();
    try {
      final frames = <Rect>[];
      for (final display in displays) {
        final area = display.workArea.toRect();
        if (!area.isEmpty) {
          frames.insert(display.isPrimary ? 0 : frames.length, area);
        }
      }
      return frames;
    } finally {
      for (final display in displays) {
        display.dispose();
      }
    }
  }
}

class AppWindowStateController {
  AppWindowStateController({
    required this.store,
    AppWindowManager? manager,
    this.displayProvider = const ScreenRetrieverDisplayProvider(),
  }) : windowManager = manager ?? PluginAppWindowManager(),
       super();

  final WindowStatePersistence store;
  final AppWindowManager windowManager;
  final WindowDisplayProvider displayProvider;

  Future<void> restoreAndTrack() async {
    // First launch and unreadable placements start maximized; a saved window
    // reopens the way it was left.
    var maximize = true;
    try {
      final state = await store.load();
      if (state != null) {
        final placement = await _validatedPlacement(state);
        windowManager.bounds = Rect.fromLTWH(
          placement.x,
          placement.y,
          placement.width,
          placement.height,
        );
        maximize = state.isMaximized;
      }
    } on Object {
      // A damaged saved placement must not prevent the startup maximize.
      // Normal settings startup reports configuration problems separately.
    }
    if (maximize) {
      windowManager.maximize();
    }
    windowManager.startTracking(_placementChanged);
  }

  bool _saving = false;
  bool _pending = false;
  bool _disposed = false;

  Future<void> dispose() async {
    _disposed = true;
    windowManager.dispose();
  }

  // Native move/resize events can arrive throughout a drag. Serialize writes
  // and read the latest bounds once more if the window changed during I/O.
  void _placementChanged() {
    if (_disposed) return;
    _pending = true;
    if (!_saving) unawaited(_saveBestEffort());
  }

  Future<void> _saveBestEffort() async {
    _saving = true;
    try {
      while (_pending && !_disposed) {
        _pending = false;
        try {
          await _saveCurrent();
        } on Object {
          // A failed save must not surface as an unhandled window event.
        }
      }
    } finally {
      _saving = false;
    }
  }

  Future<void> _saveCurrent() async {
    if (windowManager.isMinimized) return;
    // A restore event can mean either unminimize or unmaximize.
    if (windowManager.isMaximized) {
      // Keep the restored (normal) bounds so un-maximizing after a restart
      // returns to them. Without earlier bounds, use a centered default
      // rather than the maximized size.
      final previous = await store.load() ?? await _defaultNormalPlacement();
      if (previous == null || _disposed) return;
      await store.save(
        PersistedWindowState(
          x: previous.x,
          y: previous.y,
          width: previous.width,
          height: previous.height,
          isMaximized: true,
        ),
      );
      return;
    }
    final bounds = windowManager.bounds;
    if (bounds.isEmpty) return;
    await store.save(
      PersistedWindowState(
        x: bounds.left,
        y: bounds.top,
        width: bounds.width,
        height: bounds.height,
        isMaximized: false,
      ),
    );
  }

  Future<PersistedWindowState?> _defaultNormalPlacement() async {
    final frames = await displayProvider.visibleFrames();
    if (frames.isEmpty) {
      return null;
    }
    final frame = frames.first;
    final width = (frame.width * 0.8).roundToDouble();
    final height = (frame.height * 0.8).roundToDouble();
    return PersistedWindowState(
      x: (frame.left + (frame.width - width) / 2).roundToDouble(),
      y: (frame.top + (frame.height - height) / 2).roundToDouble(),
      width: width,
      height: height,
      isMaximized: false,
    );
  }

  Future<PersistedWindowState> _validatedPlacement(
    PersistedWindowState state,
  ) async {
    final frames = await displayProvider.visibleFrames();
    if (frames.isEmpty) {
      return state;
    }
    final saved = Rect.fromLTWH(state.x, state.y, state.width, state.height);
    if (frames.any((frame) => _isMeaningfullyVisible(saved, frame))) {
      return state;
    }
    final frame = frames.first;
    final inset = _fallbackInset(frame);
    final maxWidth = (frame.width - inset * 2).clamp(1, frame.width);
    final maxHeight = (frame.height - inset * 2).clamp(1, frame.height);
    final minWidth = 640.0.clamp(1, maxWidth).toDouble();
    final minHeight = 480.0.clamp(1, maxHeight).toDouble();
    final width = state.width.clamp(minWidth, maxWidth).toDouble();
    final height = state.height.clamp(minHeight, maxHeight).toDouble();
    return PersistedWindowState(
      x: (frame.left + inset).clamp(frame.left, frame.right - width).toDouble(),
      y: (frame.top + inset).clamp(frame.top, frame.bottom - height).toDouble(),
      width: width,
      height: height,
      isMaximized: state.isMaximized,
    );
  }
}

bool _isMeaningfullyVisible(Rect saved, Rect frame) {
  final visible = saved.intersect(frame);
  if (visible.isEmpty) {
    return false;
  }
  return visible.width >= 160 && visible.height >= 120;
}

double _fallbackInset(Rect frame) =>
    frame.width >= 320 && frame.height >= 240 ? 80 : 0;
