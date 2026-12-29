import 'package:codex_sessions_viewer/src/platform/app_environment.dart';
import 'package:codex_sessions_viewer/src/commands/posix_command_line.dart';
import 'package:codex_sessions_viewer/src/commands/resume_command_generator.dart';
import 'package:codex_sessions_viewer/src/config/app_settings.dart';
import 'package:codex_sessions_viewer/src/platform/app_locations.dart';
import 'package:codex_sessions_viewer/src/platform/folder_launcher.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  const folder = r"/tmp/it's my $(touch test) & work";
  ResumeCommandSet commands(
    ResumeSessionSourceType source, {
    String harness = 'codex',
    String id = 'abc-123',
    String cwd = folder,
    String profile = 'x-terminal-emulator',
    AppHostPlatform host = AppHostPlatform.linux,
  }) {
    final terminal = AppSettings.terminalDefaults(host);
    final settings = AppSettings.defaults().copyWith(
      terminal: TerminalSettings(
        host: host,
        defaultTerminal: host == AppHostPlatform.windows
            ? 'alacritty'
            : profile,
        profiles: terminal.profiles,
      ),
    );
    return ResumeCommandGenerator(settings: settings).build(
      ResumeCommandSession(
        sessionId: id,
        sourceType: source,
        workingDirectory: cwd,
        harness: harness,
      ),
    );
  }

  test('native commands preserve quoted paths and round-trip terminal argv', () {
    for (final profile in [
      'x-terminal-emulator',
      'konsole',
      'gnome-terminal',
      'kitty',
      'alacritty',
    ]) {
      final result = commands(ResumeSessionSourceType.linux, profile: profile);
      expect(
        result.platformResumeCommand,
        r'''cd '/tmp/it'"'"'s my $(touch test) & work' && codex resume abc-123''',
      );
      final spec = result.terminalLaunchSpec!;
      expect(spec.executable, profile);
      expect(spec.arguments.last, result.platformResumeCommand);
      expect(spec.arguments, [
        ...const {
          'kitty': <String>[],
          'gnome-terminal': ['--'],
          'alacritty': ['-e'],
          'konsole': ['-e'],
          'x-terminal-emulator': ['-e'],
        }[profile]!,
        loginShell,
        '-l',
        '-c',
        result.platformResumeCommand,
      ]);
      expect(parsePosixCommandLine(result.terminalLaunchCommand!), spec);
      expect(
        parsePosixCommandLine(result.terminalForkCommand!),
        result.terminalForkLaunchSpec,
      );
      expect(
        result.terminalForkLaunchSpec!.arguments.last,
        endsWith('codex fork abc-123'),
      );
    }
    final claude = commands(ResumeSessionSourceType.linux, harness: 'claude');
    expect(claude.platformResumeCommand, endsWith('claude --resume abc-123'));
    expect(claude.terminalForkLaunchSpec, isNull);
  });
  test('copied sources allow copying but cannot launch locally', () {
    for (final source in [
      ResumeSessionSourceType.wsl,
      ResumeSessionSourceType.windows,
      ResumeSessionSourceType.macos,
    ]) {
      final copied = commands(source, cwd: '/home/user');
      expect(copied.plainResumeCommand, isNotNull);
      expect(copied.terminalLaunchSpec, isNull);
      expect(copied.terminalForkLaunchSpec, isNull);
    }
    expect(
      commands(
        ResumeSessionSourceType.linux,
        host: AppHostPlatform.windows,
      ).terminalLaunchSpec,
      isNull,
    );
    expect(
      commands(ResumeSessionSourceType.linux, id: 'a; echo injected').canResume,
      isFalse,
    );
    expect(
      commands(ResumeSessionSourceType.linux, cwd: 'relative').canResume,
      isFalse,
    );
  });
  test(
    'edited POSIX argv preserves empty words and rejects incomplete input',
    () {
      expect(parsePosixCommandLine("term '' 'one two' a\\ b")!.arguments, [
        '',
        'one two',
        'a b',
      ]);
      for (final bad in ["term '", 'term \\', 'x\ny', '']) {
        expect(parsePosixCommandLine(bad), isNull);
      }
    },
  );
  test('native reveal opens the containing folder with a single argument', () {
    const linux = FolderLauncher(AppHostPlatform.linux);
    final (tool, args) = linux.command('$folder/file.txt', reveal: true);
    expect(tool, 'xdg-open');
    expect(args, [folder]);
    expect(
      () => linux.command('file:///etc', reveal: false),
      throwsArgumentError,
    );
    expect(
      const FolderLauncher(
        AppHostPlatform.windows,
      ).command(r'C:\a.txt', reveal: true).$2,
      ['/select,', r'C:\a.txt'],
    );
    expect(
      const FolderLauncher(
        AppHostPlatform.macos,
      ).command('/a.txt', reveal: true).$2,
      ['-R', '/a.txt'],
    );
  });

  test('login shell only accepts known POSIX shells at trusted paths', () {
    for (final (shell, expected) in [
      ('/usr/bin/bash', '/usr/bin/bash'),
      ('/bin/zsh', '/bin/zsh'),
      ('/usr/bin/fish', '/bin/sh'),
      ('/tmp/sh', '/bin/sh'),
      ('/bin/sh -i', '/bin/sh'),
      (null, '/bin/sh'),
    ]) {
      AppEnvironment.scoped(
        environment: {'SHELL': ?shell},
        admit: (_, _, _, _) => fail('no processes expected'),
        workingDirectory: '/tmp',
        body: () {
          final spec = commands(
            ResumeSessionSourceType.linux,
          ).terminalLaunchSpec!;
          expect(spec.arguments[1], expected);
        },
      );
    }
    expect(
      ResumeSessionSourceType.macos.isLocalTo(AppHostPlatform.macos),
      isTrue,
    );
    expect(
      ResumeSessionSourceType.macos.canLaunchOn(AppHostPlatform.macos),
      isFalse,
    );
  });
}
