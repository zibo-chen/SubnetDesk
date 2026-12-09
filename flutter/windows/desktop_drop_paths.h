#ifndef SUBNETDESK_WINDOWS_DESKTOP_DROP_PATHS_H_
#define SUBNETDESK_WINDOWS_DESKTOP_DROP_PATHS_H_

#include <windows.h>
#include <shellapi.h>

#include <climits>
#include <cstddef>
#include <string>

namespace subnetdesk {

inline std::wstring ReadDroppedPath(HDROP drop, UINT index) {
  const UINT length = DragQueryFileW(drop, index, nullptr, 0);
  if (length == 0 || length > static_cast<UINT>(INT_MAX)) return {};

  std::wstring path(static_cast<std::size_t>(length) + 1, L'\0');
  if (DragQueryFileW(drop, index, path.data(), length + 1) != length) {
    return {};
  }
  path.resize(length);
  return path;
}

}  // namespace subnetdesk

#endif  // SUBNETDESK_WINDOWS_DESKTOP_DROP_PATHS_H_
