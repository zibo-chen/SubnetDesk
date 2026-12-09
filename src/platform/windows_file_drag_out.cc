#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <ole2.h>
#include <shellapi.h>

#include <cwchar>

namespace {

bool is_regular_drive_file(const wchar_t* path);

DWORD integrity_level(HANDLE process) {
    HANDLE token;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return 0;
    alignas(TOKEN_MANDATORY_LABEL) BYTE buffer[128];
    DWORD length;
    DWORD level = 0;
    if (GetTokenInformation(token, TokenIntegrityLevel, buffer, sizeof(buffer), &length)) {
        const PSID sid = reinterpret_cast<TOKEN_MANDATORY_LABEL*>(buffer)->Label.Sid;
        if (IsValidSid(sid) && *GetSidSubAuthorityCount(sid) > 0) {
            level = *GetSidSubAuthority(sid, *GetSidSubAuthorityCount(sid) - 1);
        }
    }
    CloseHandle(token);
    return level;
}

bool explorer_is_foreground() {
    HWND foreground = GetForegroundWindow();
    wchar_t name[32];
    if (!GetClassNameW(foreground, name, ARRAYSIZE(name)) ||
        (wcscmp(name, L"CabinetWClass") && wcscmp(name, L"ExploreWClass"))) {
        return false;
    }
    DWORD pid = 0;
    GetWindowThreadProcessId(foreground, &pid);
    HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!process) return false;
    wchar_t executable[MAX_PATH];
    DWORD length = ARRAYSIZE(executable);
    const bool read = QueryFullProcessImageNameW(process, 0, executable, &length);
    const DWORD explorer_level = integrity_level(process);
    CloseHandle(process);
    const DWORD target_level = integrity_level(GetCurrentProcess());
    if (!read || !target_level || target_level > explorer_level) return false;
    const wchar_t* basename = wcsrchr(executable, L'\\');
    return basename && _wcsicmp(basename + 1, L"explorer.exe") == 0;
}

class FileDragTarget final : public IDropTarget {
public:
    FileDragTarget(wchar_t* paths, UINT capacity, UINT max_files)
        : paths_(paths), capacity_(capacity), max_files_(max_files) {}

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** result) override {
        if (!result) return E_POINTER;
        *result = nullptr;
        if (iid != __uuidof(IUnknown) && iid != __uuidof(IDropTarget)) return E_NOINTERFACE;
        *result = static_cast<IDropTarget*>(this);
        AddRef();
        return S_OK;
    }

    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&references_); }

    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG remaining = InterlockedDecrement(&references_);
        if (remaining == 0) delete this;
        return remaining;
    }

    HRESULT STDMETHODCALLTYPE DragEnter(IDataObject* data, DWORD keys, POINTL, DWORD* effect) override {
        *effect = DROPEFFECT_NONE;
        if (entered_) return S_OK;
        entered_ = true;
        if (!(keys & MK_LBUTTON) || !data) return S_OK;

        FORMATETC format = {CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
        STGMEDIUM medium = {};
        if (FAILED(data->GetData(&format, &medium))) return S_OK;
        if (medium.tymed == TYMED_HGLOBAL && medium.hGlobal) {
            const HDROP drop = static_cast<HDROP>(medium.hGlobal);
            captured_ = capture_paths(drop);
        }
        ReleaseStgMedium(&medium);
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE DragOver(DWORD, POINTL, DWORD* effect) override {
        *effect = DROPEFFECT_NONE;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE DragLeave() override { return S_OK; }
    HRESULT STDMETHODCALLTYPE Drop(IDataObject*, DWORD, POINTL, DWORD* effect) override {
        *effect = DROPEFFECT_NONE;
        return S_OK;
    }

    bool entered() const { return entered_; }
    UINT captured() const { return captured_; }
    void stop_capture() { entered_ = true; }

private:
    UINT capture_paths(HDROP drop) const {
        const UINT count = DragQueryFileW(drop, 0xFFFFFFFF, nullptr, 0);
        if (count > max_files_) return 0;

        UINT used = 0;
        for (UINT index = 0; index < count; ++index) {
            const UINT length = DragQueryFileW(drop, index, nullptr, 0);
            if (length == 0 || length >= capacity_ - used ||
                DragQueryFileW(drop, index, paths_ + used, length + 1) != length ||
                !is_regular_drive_file(paths_ + used)) {
                return 0;
            }
            used += length + 1;
        }
        return count;
    }

    LONG references_ = 1;
    wchar_t* paths_;
    UINT capacity_;
    UINT max_files_;
    bool entered_ = false;
    UINT captured_ = 0;
};

bool cancel_explorer_drag() {
    INPUT inputs[2] = {};
    for (auto& event : inputs) {
        event.type = INPUT_KEYBOARD;
        event.ki.wVk = VK_ESCAPE;
    }
    inputs[1].ki.dwFlags = KEYEVENTF_KEYUP;
    return SendInput(ARRAYSIZE(inputs), inputs, sizeof(INPUT)) == ARRAYSIZE(inputs);
}

bool is_regular_drive_file(const wchar_t* path) {
    if (!path[0] || path[1] != L':' || path[2] != L'\\') return false;
    wchar_t root[] = {path[0], L':', L'\\', 0};
    if (GetDriveTypeW(root) != DRIVE_FIXED) return false;
    const DWORD attributes = GetFileAttributesW(path);
    return attributes != INVALID_FILE_ATTRIBUTES &&
        !(attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT));
}

bool is_default_desktop(HDESK desktop) {
    wchar_t name[32];
    return desktop && GetUserObjectInformationW(desktop, UOI_NAME, name, sizeof(name), nullptr) &&
        _wcsicmp(name, L"Default") == 0;
}

UINT capture_drag(wchar_t* paths, UINT capacity, UINT max_files) {
    POINT cursor;
    if (!(GetAsyncKeyState(VK_LBUTTON) & 0x8000) ||
        !explorer_is_foreground() || !GetCursorPos(&cursor)) {
        return 0;
    }
    // A non-activating, nearly transparent drop target lets OLE deliver the
    // actual Explorer data object. Always reject the drop on this window.
    HWND target_window = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
        L"STATIC", L"", WS_POPUP | SS_NOTIFY, cursor.x - 12, cursor.y - 12, 25, 25,
        nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
    if (!target_window) return 0;

    auto* target = new FileDragTarget(paths, capacity, max_files);
    UINT captured = 0;
    if (SetLayeredWindowAttributes(target_window, 0, 1, LWA_ALPHA) &&
        SUCCEEDED(RegisterDragDrop(target_window, target))) {
        SetWindowPos(target_window, HWND_TOPMOST, 0, 0, 0, 0,
                     SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        // Explorer's OLE loop reevaluates the window on pointer motion.
        const int step = cursor.x == GetSystemMetrics(SM_XVIRTUALSCREEN) +
            GetSystemMetrics(SM_CXVIRTUALSCREEN) - 1 ? -1 : 1;
        SetCursorPos(cursor.x + step, cursor.y);

        const ULONGLONG deadline = GetTickCount64() + 300;
        while (!target->entered() && GetTickCount64() < deadline &&
               (GetAsyncKeyState(VK_LBUTTON) & 0x8000)) {
            MSG message;
            while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if (!target->entered()) {
                MsgWaitForMultipleObjectsEx(0, nullptr, 15, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
        // Reject callbacks still queued by OLE before releasing the output buffer.
        target->stop_capture();
        if (target->captured() &&
            (GetAsyncKeyState(VK_LBUTTON) & 0x8000) && explorer_is_foreground() &&
            cancel_explorer_drag()) {
            captured = target->captured();
        }
        RevokeDragDrop(target_window);
    }
    DestroyWindow(target_window);
    target->Release();
    return captured;
}

}  // namespace

// Only the interactive user desktop can capture an Explorer drag.
extern "C" UINT subnetdesk_capture_explorer_drag(wchar_t* paths, UINT capacity, UINT max_files) {
    if (!is_default_desktop(GetThreadDesktop(GetCurrentThreadId()))) return 0;
    const HDESK input = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
    if (!input) return 0;
    const bool can_capture = is_default_desktop(input);
    CloseDesktop(input);
    if (!can_capture || FAILED(OleInitialize(nullptr))) return 0;
    const UINT captured = capture_drag(paths, capacity, max_files);
    OleUninitialize();
    return captured;
}
