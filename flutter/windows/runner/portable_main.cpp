#include <windows.h>
#include <algorithm>
#include <cstdlib>

#include <string>
#include <vector>

static std::wstring ResolveDirectory(const std::wstring& path,
                                     std::vector<wchar_t>& buffer) {
  const auto last = path.find_last_not_of(L'\\');
  if (last == std::wstring::npos) return {};
  const auto directory = path[last] == L':' ? path : path.substr(0, last + 1);
  HANDLE handle = CreateFileW(directory.c_str(), 0,
                              FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                              nullptr, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, nullptr);
  if (handle == INVALID_HANDLE_VALUE) return {};
  const DWORD length = GetFinalPathNameByHandleW(handle, buffer.data(),
                                                static_cast<DWORD>(buffer.size()),
                                                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
  CloseHandle(handle);
  if (length == 0 || length >= buffer.size()) return {};
  return std::wstring(buffer.data(), length);
}

static bool ClearForeignDataDirectory(const std::wstring& root,
                                      std::vector<wchar_t>& buffer) {
  const DWORD length = GetEnvironmentVariableW(
      L"SUBNETDESK_PORTABLE_ROOT", buffer.data(), static_cast<DWORD>(buffer.size()));
  if (length == 0) return true;
  if (length < buffer.size()) {
    std::wstring inherited_root(buffer.data(), length);
    std::replace(inherited_root.begin(), inherited_root.end(), L'/', L'\\');
    const auto last = inherited_root.find_last_not_of(L'\\');
    if (last != std::wstring::npos &&
        CompareStringOrdinal(root.c_str(), static_cast<int>(root.size() - 1),
                             inherited_root.c_str(), static_cast<int>(last + 1),
                             TRUE) == CSTR_EQUAL) {
      return true;
    }
    // A directory junction can name the same package through another path.
    const auto inherited_directory = ResolveDirectory(inherited_root, buffer);
    if (!inherited_directory.empty() && inherited_directory == ResolveDirectory(root, buffer)) {
      return true;
    }
  }
  // An already running copy exports its profile for its own subprocesses.
  // Do not carry that profile into a different package's launcher.
  return SetEnvironmentVariableW(L"SUBNETDESK_DATA_DIR", nullptr) ||
         GetLastError() == ERROR_ENVVAR_NOT_FOUND;
}

// The directory package has one small entry point beside app/ and userdata/.
// Its manifest requests elevation before the host or any remote input starts.
int APIENTRY wWinMain(HINSTANCE, HINSTANCE, wchar_t* arguments, int) {
  std::vector<wchar_t> buffer(32768);
  const DWORD length = GetModuleFileNameW(nullptr, buffer.data(), static_cast<DWORD>(buffer.size()));
  if (length == 0 || length >= buffer.size()) return EXIT_FAILURE;
  const std::wstring own_path(buffer.data(), length);
  const auto separator = own_path.find_last_of(L"\\/");
  if (separator == std::wstring::npos) return EXIT_FAILURE;
  const std::wstring root = own_path.substr(0, separator + 1);
  const std::wstring directory = root + L"app";
  std::wstring executable = directory + L"\\SubnetDesk.exe";
  if (GetFileAttributesW(executable.c_str()) == INVALID_FILE_ATTRIBUTES) {
    executable = directory + L"\\rustdesk.exe";
  }
  std::wstring command = L"\"" + executable + L"\" ";
  if (arguments) command += arguments;
  STARTUPINFOW startup{};
  startup.cb = sizeof(startup);
  PROCESS_INFORMATION child{};
  // The runtime inherits the actual package directory from this launcher.
  if (!ClearForeignDataDirectory(root, buffer) ||
      !SetEnvironmentVariableW(L"SUBNETDESK_PORTABLE_ROOT", root.c_str()) ||
      !CreateProcessW(executable.c_str(), &command[0], nullptr, nullptr, FALSE,
                      CREATE_NO_WINDOW, nullptr, directory.c_str(), &startup,
                      &child)) {
    MessageBoxW(nullptr, L"Cannot start SubnetDesk. Extract the entire portable ZIP to a writable folder.",
                L"SubnetDesk", MB_OK | MB_ICONERROR);
    return EXIT_FAILURE;
  }
  CloseHandle(child.hThread);
  CloseHandle(child.hProcess);
  return EXIT_SUCCESS;
}
