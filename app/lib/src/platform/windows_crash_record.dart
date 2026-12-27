import 'dart:ffi';
import 'dart:io';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';
import 'package:path/path.dart' as p;
import 'package:sentry/sentry.dart';

import 'app_locations.dart';

typedef PendingCrash = ({SentryEvent event, File file});

/// Keep one fixed-size signature until delivery. Windows still handles
/// the exception normally and any Windows Error Reporting dump stays local.
PendingCrash? installNativeCrashRecorder(Directory directory) {
  if (AppLocations.currentPlatform != AppHostPlatform.windows) return null;
  final file = File(p.join(directory.path, 'viewer-crash.pending'));
  SentryEvent? event;
  if (file.existsSync()) {
    if (file.lengthSync() == 28) {
      event = windowsCrashEvent(file.readAsBytesSync());
    }
    if (event == null) file.deleteSync();
  }
  final install = DynamicLibrary.executable()
      .lookupFunction<
        Void Function(Pointer<Utf16>),
        void Function(Pointer<Utf16>)
      >('InstallViewerCrashRecorder');
  using((arena) => install(file.path.toNativeUtf16(allocator: arena)));
  return event == null ? null : (event: event, file: file);
}

/// Decode only the versioned fields written by runner/crash_record.cpp.
SentryEvent? windowsCrashEvent(Uint8List bytes) {
  if (bytes.length != 28) return null;
  final data = ByteData.sublistView(bytes);
  int field(int offset) => data.getUint32(offset, Endian.little);
  String hex(int offset) => '0x${field(offset).toRadixString(16)}';
  if (field(0) != 0x31565843 || field(8) > 2) return null;
  final module = const ['unknown', 'viewer', 'flutter_windows.dll'][field(8)];
  final timestamp = data.getUint64(20, Endian.little) ~/ 10000 - 11644473600000;
  if (timestamp <= 0 || timestamp > DateTime.now().millisecondsSinceEpoch) {
    return null;
  }
  final signature = '$module+${hex(16)}';
  return SentryEvent(
    timestamp: DateTime.fromMillisecondsSinceEpoch(timestamp, isUtc: true),
    level: SentryLevel.fatal,
    platform: 'native',
    tags: {'module': module, 'pe_timestamp': hex(12), 'offset': hex(16)},
    fingerprint: ['windows', hex(4), hex(12), signature],
    exceptions: [
      SentryException(
        type: 'Windows ${hex(4)}',
        value: signature,
        mechanism: Mechanism(type: 'seh', handled: false),
      ),
    ],
  );
}
