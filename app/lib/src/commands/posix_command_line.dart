import '../platform/app_environment.dart';
import 'resume_command_generator.dart';

String get loginShell {
  final shell = AppEnvironment.current['SHELL'] ?? '';
  // Only accept shells with POSIX quoting and -l -c semantics.
  return RegExp(
        r'^/(usr/(local/)?)?bin/(bash|sh|zsh|dash|ksh)$',
      ).hasMatch(shell)
      ? shell
      : '/bin/sh';
}

String quotePosixArgument(String value) =>
    "'${value.replaceAll("'", "'\"'\"'")}'";

/// Decode argv only. No expansion, redirects, or shell execution.
TerminalLaunchSpec? parsePosixCommandLine(String text) {
  if (text.contains(RegExp(r'[\x00\r\n]'))) return null;
  final args = <String>[];
  final word = StringBuffer();
  String? quote;
  var started = false;
  void finish() {
    if (started) args.add(word.toString());
    started = false;
    word.clear();
  }

  for (var i = 0; i < text.length; i++) {
    final c = text[i];
    if (quote == null && (c == ' ' || c == '\t')) {
      finish();
      continue;
    }
    started = true;
    if (quote == c) {
      quote = null;
    } else if (quote == null && (c == '"' || c == "'")) {
      quote = c;
    } else if (c == '\\' && quote != "'") {
      if (++i == text.length) return null;
      if (quote == '"' && !r'\"$`'.contains(text[i])) word.write('\\');
      word.write(text[i]);
    } else {
      word.write(c);
    }
  }
  if (quote != null) return null;
  finish();
  if (args.isEmpty || args.first.isEmpty) return null;
  return TerminalLaunchSpec(executable: args.first, arguments: args.sublist(1));
}
