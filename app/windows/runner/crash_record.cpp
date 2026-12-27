#include <windows.h>

#include <cstdint>
#include <string>

namespace {
// Versioned little-endian record shared with windows_crash_record.dart.
// Never include process memory, strings, absolute addresses or file paths.
struct CrashRecord {
  DWORD magic = 0x31565843;  // CXV1
  DWORD exception;
  DWORD module = 0;
  DWORD timestamp = 0;
  DWORD offset = 0;
  FILETIME occurred;
};
static_assert(sizeof(CrashRecord) == 28);

struct Image {
  uintptr_t base;
  DWORD size;
  DWORD timestamp;
};

Image images[2];
std::wstring pending_path;
LPTOP_LEVEL_EXCEPTION_FILTER previous_filter;

Image DescribeImage(HMODULE module) {
  if (!module) return {};
  const auto base = reinterpret_cast<uintptr_t>(module);
  const auto dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(base);
  const auto nt = reinterpret_cast<const IMAGE_NT_HEADERS*>(base + dos->e_lfanew);
  return {base, nt->OptionalHeader.SizeOfImage, nt->FileHeader.TimeDateStamp};
}

LONG WINAPI RecordCrash(EXCEPTION_POINTERS* info) {
  // Avoid heap allocation, DLL lookups and networking on a faulting thread.
  CrashRecord record{};
  record.exception = info->ExceptionRecord->ExceptionCode;
  GetSystemTimeAsFileTime(&record.occurred);
  const auto address =
      reinterpret_cast<uintptr_t>(info->ExceptionRecord->ExceptionAddress);
  for (DWORD i = 0; i < ARRAYSIZE(images); ++i) {
    const auto offset = address - images[i].base;
    if (offset < images[i].size) {
      record.module = i + 1;
      record.timestamp = images[i].timestamp;
      record.offset = static_cast<DWORD>(offset);
      break;
    }
  }
  HANDLE file = CreateFileW(pending_path.c_str(), GENERIC_WRITE, 0, nullptr,
                            CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr);
  if (file != INVALID_HANDLE_VALUE) {
    DWORD written;
    WriteFile(file, &record, sizeof(record), &written, nullptr);
    CloseHandle(file);
  }
  return previous_filter ? previous_filter(info) : EXCEPTION_CONTINUE_SEARCH;
}
}  // namespace

// Called once by the primary instance, after checking the local opt-in.
extern "C" __declspec(dllexport) void InstallViewerCrashRecorder(
    const wchar_t* path) {
  if (!pending_path.empty()) return;
  pending_path = path;
  images[0] = DescribeImage(GetModuleHandleW(nullptr));
  images[1] = DescribeImage(GetModuleHandleW(L"flutter_windows.dll"));
  previous_filter = SetUnhandledExceptionFilter(RecordCrash);
}
