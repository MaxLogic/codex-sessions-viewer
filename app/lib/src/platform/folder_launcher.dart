import 'dart:io';
import 'package:path/path.dart' as p;

import 'app_environment.dart';
import 'app_locations.dart';

class FolderLauncher {
  const FolderLauncher(this.host);
  factory FolderLauncher.current() =>
      FolderLauncher(AppLocations.currentPlatform);
  final AppHostPlatform host;

  (String, List<String>) command(String path, {required bool reveal}) {
    if (host != AppHostPlatform.windows && !p.posix.isAbsolute(path)) {
      throw ArgumentError('An absolute local path is required.');
    }
    return switch (host) {
      AppHostPlatform.windows => (
        'explorer.exe',
        [if (reveal) '/select,', path],
      ),
      AppHostPlatform.linux => (
        'xdg-open',
        [reveal ? p.posix.dirname(path) : path],
      ),
      AppHostPlatform.macos => ('open', [if (reveal) '-R', path]),
    };
  }

  Future<void> open(String path, {bool reveal = false}) async {
    final (exe, args) = command(path, reveal: reveal);
    if (host == AppHostPlatform.windows) {
      await AppEnvironment.start(exe, args);
    } else {
      // xdg-open can stay alive for the lifetime of the file manager.
      // Report immediate failures without keeping the hub controls busy.
      final result = await Future.any<ProcessResult?>([
        AppEnvironment.run(exe, args),
        Future<ProcessResult?>.delayed(const Duration(seconds: 2), () => null),
      ]);
      if (result != null && result.exitCode != 0) {
        throw ProcessException(
          exe,
          args,
          'Unable to open the folder.',
          result.exitCode,
        );
      }
    }
  }
}
