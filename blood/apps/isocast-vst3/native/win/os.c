// Windows process lifetime, overlapped named pipes, STA pump and module loader.
// Blood owns the greetings, framing and DSP thread.
#include "bridge.h"
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <objbase.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>

_Static_assert(sizeof(Lock) == sizeof(SRWLOCK) && _Alignof(Lock) == _Alignof(SRWLOCK), "SRWLOCK ABI");

void lock(Lock *p) { AcquireSRWLockExclusive((SRWLOCK *)p); }
void unlock(Lock *p) { ReleaseSRWLockExclusive((SRWLOCK *)p); }
bool try_lock(Lock *p) { return TryAcquireSRWLockExclusive((SRWLOCK *)p) != 0; }

static HANDLE ctrl_pipe = INVALID_HANDLE_VALUE;
static HANDLE audio_pipe = INVALID_HANDLE_VALUE;
static HANDLE ctrl_read_ev = NULL;
static HANDLE ctrl_write_ev = NULL;
static HANDLE audio_read_ev = NULL;
static HANDLE audio_write_ev = NULL;
static HANDLE wake_ev = NULL;
static DWORD owner_tid = 0;
static bool com_init = false;
static _Atomic bool orphaned = false;
static _Atomic bool audio_stopped = false;

static OVERLAPPED ctrl_rov;
static uint8_t ctrl_rbuf[8192];
static size_t ctrl_rpos = 0, ctrl_rlen = 0;
static bool ctrl_rpending = false, ctrl_eof = false;

static uint64_t monotonic_ns(void) {
    LARGE_INTEGER now, freq;
    QueryPerformanceCounter(&now);
    QueryPerformanceFrequency(&freq);
    return (uint64_t)(now.QuadPart / freq.QuadPart) * UINT64_C(1000000000) +
           (uint64_t)(now.QuadPart % freq.QuadPart) * UINT64_C(1000000000) / (uint64_t)freq.QuadPart;
}

bool main_thread(void) { return GetCurrentThreadId() == owner_tid; }

void wake_main(void) {
    // Keep wake_ev open through exit: late plugin callbacks may signal it.
    if (wake_ev) SetEvent(wake_ev);
}

static bool utf8_to_wide(const uint8_t *src, size_t n, WCHAR *dst, int cap) {
    if (!n || n > INT_MAX || memchr(src, 0, n)) return false;
    int got = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)src, (int)n, dst, cap - 1);
    if (got <= 0) return false;
    dst[got] = 0;
    return true;
}

static void wide_to_utf8(const WCHAR *src, char *dst, size_t cap) {
    if (!cap) return;
    int got = WideCharToMultiByte(CP_UTF8, 0, src, -1, dst, (int)cap, NULL, NULL);
    if (got <= 0) dst[0] = 0;
}

int32_t v3_stdin(uint8_t *data, size_t n) {
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (!h || h == INVALID_HANDLE_VALUE) return -1;
    DWORD want = n > (size_t)INT32_MAX ? (DWORD)INT32_MAX : (DWORD)n;
    DWORD got = 0;
    if (ReadFile(h, data, want, &got, NULL)) return (int32_t)got;
    return GetLastError() == ERROR_BROKEN_PIPE ? 0 : -1;
}

static DWORD WINAPI watch_parent(LPVOID arg) {
    (void)arg;
    uint8_t discard[1024];
    while (v3_stdin(discard, sizeof discard) > 0) {}
    atomic_store_explicit(&orphaned, true, memory_order_release);
    wake_main();
    // Terminate even if a third-party plugin is wedged in process() or DllMain.
    Sleep(2000);
    TerminateProcess(GetCurrentProcess(), 0);
    return 0;
}

bool v3_watch(void) {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    HRESULT hr = CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    if (FAILED(hr)) return false;
    com_init = true;
    owner_tid = GetCurrentThreadId();
    wake_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!wake_ev) return false;
    HANDLE th = CreateThread(NULL, 0, watch_parent, NULL, 0, NULL);
    if (!th) return false;
    CloseHandle(th);
    return true;
}

static bool write_overlapped(HANDLE pipe, HANDLE ev, const uint8_t *data, size_t n, uint64_t deadline_ns, bool check_stop) {
    while (n > 0) {
        if (check_stop && atomic_load_explicit(&audio_stopped, memory_order_acquire)) return false;
        DWORD chunk = n > 0x40000000u ? 0x40000000u : (DWORD)n;
        ResetEvent(ev);
        OVERLAPPED ov;
        memset(&ov, 0, sizeof ov);
        ov.hEvent = ev;
        DWORD written = 0;
        if (!WriteFile(pipe, data, chunk, &written, &ov)) {
            DWORD err = GetLastError();
            if (err != ERROR_IO_PENDING) return false;
            if (deadline_ns) {
                uint64_t now = monotonic_ns();
                DWORD ms = now >= deadline_ns ? 0 : (DWORD)((deadline_ns - now + 999999) / 1000000);
                DWORD w = WaitForSingleObject(ev, ms);
                if (w != WAIT_OBJECT_0) {
                    CancelIoEx(pipe, &ov);
                    DWORD dummy = 0;
                    GetOverlappedResult(pipe, &ov, &dummy, TRUE);
                    return false;
                }
            }
            if (!GetOverlappedResult(pipe, &ov, &written, TRUE)) return false;
        }
        if (written == 0) return false;
        data += written;
        n -= written;
    }
    return true;
}

bool v3_connect(uint8_t role, const uint8_t *path, size_t n, const uint8_t *hello, size_t len) {
    WCHAR wpath[1024];
    if (!utf8_to_wide(path, n, wpath, (int)(sizeof wpath / sizeof wpath[0]))) return false;
    uint64_t deadline = monotonic_ns() + 10 * UINT64_C(1000000000);
    HANDLE pipe = INVALID_HANDLE_VALUE;
    for (;;) {
        pipe = CreateFileW(
            wpath,
            GENERIC_READ | GENERIC_WRITE,
            0,
            NULL,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            NULL
        );
        if (pipe != INVALID_HANDLE_VALUE) break;
        DWORD err = GetLastError();
        uint64_t now = monotonic_ns();
        if ((err != ERROR_PIPE_BUSY && err != ERROR_FILE_NOT_FOUND) || now >= deadline) return false;
        uint64_t left_ms = (deadline - now + 999999) / 1000000;
        DWORD slice = left_ms > 50 ? 50 : (left_ms < 1 ? 1 : (DWORD)left_ms);
        if (err == ERROR_PIPE_BUSY) WaitNamedPipeW(wpath, slice);
        else Sleep(slice);
    }
    HANDLE rev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE wev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!rev || !wev || !write_overlapped(pipe, wev, hello, len, deadline, false)) {
        if (rev) CloseHandle(rev);
        if (wev) CloseHandle(wev);
        CloseHandle(pipe);
        return false;
    }
    if (role == 1) {
        ctrl_pipe = pipe;
        ctrl_read_ev = rev;
        ctrl_write_ev = wev;
        ctrl_rpos = ctrl_rlen = 0;
        ctrl_rpending = ctrl_eof = false;
    } else {
        audio_pipe = pipe;
        audio_read_ev = rev;
        audio_write_ev = wev;
        atomic_store_explicit(&audio_stopped, false, memory_order_release);
    }
    return true;
}

static void ctrl_kick_read(void) {
    if (ctrl_rpending || ctrl_eof || ctrl_rpos < ctrl_rlen || ctrl_pipe == INVALID_HANDLE_VALUE) return;
    ResetEvent(ctrl_read_ev);
    memset(&ctrl_rov, 0, sizeof ctrl_rov);
    ctrl_rov.hEvent = ctrl_read_ev;
    DWORD got = 0;
    if (ReadFile(ctrl_pipe, ctrl_rbuf, sizeof ctrl_rbuf, &got, &ctrl_rov)) {
        if (got == 0) ctrl_eof = true;
        else { ctrl_rpos = 0; ctrl_rlen = got; }
    } else {
        DWORD err = GetLastError();
        if (err == ERROR_IO_PENDING) ctrl_rpending = true;
        else ctrl_eof = true;
    }
}

int32_t v3_read(uint8_t *data, size_t n) {
    if (ctrl_pipe == INVALID_HANDLE_VALUE) return -1;
    if (!n) return 0;
    if (ctrl_rpos == ctrl_rlen && ctrl_rpending) {
        if (WaitForSingleObject(ctrl_read_ev, 0) == WAIT_OBJECT_0) {
            DWORD got = 0;
            BOOL ok = GetOverlappedResult(ctrl_pipe, &ctrl_rov, &got, FALSE);
            ctrl_rpending = false;
            if (!ok || got == 0) ctrl_eof = true;
            else { ctrl_rpos = 0; ctrl_rlen = got; }
        }
    }
    if (ctrl_rpos == ctrl_rlen && !ctrl_rpending && !ctrl_eof) ctrl_kick_read();
    if (ctrl_rpos < ctrl_rlen) {
        size_t avail = ctrl_rlen - ctrl_rpos;
        size_t take = n < avail ? n : avail;
        if (take > (size_t)INT32_MAX) take = (size_t)INT32_MAX;
        memcpy(data, ctrl_rbuf + ctrl_rpos, take);
        ctrl_rpos += take;
        return (int32_t)take;
    }
    return ctrl_eof ? -1 : 0;
}

bool v3_write(const uint8_t *data, size_t n) {
    if (ctrl_pipe == INVALID_HANDLE_VALUE) return false;
    return write_overlapped(ctrl_pipe, ctrl_write_ev, data, n, 0, false);
}

bool v3_pump(uint32_t ms) {
    if (atomic_load_explicit(&orphaned, memory_order_acquire)) return false;
    if (ctrl_rpos == ctrl_rlen && !ctrl_rpending && !ctrl_eof) ctrl_kick_read();
    if (ctrl_rpos < ctrl_rlen || ctrl_eof) ms = 0;
    HANDLE handles[2];
    DWORD count = 0;
    if (wake_ev) handles[count++] = wake_ev;
    if (ctrl_rpending && ctrl_read_ev) handles[count++] = ctrl_read_ev;
    DWORD waited = MsgWaitForMultipleObjectsEx(count, handles, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    if (waited == WAIT_FAILED) return false;
    MSG msg;
    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) {
        if (msg.message == WM_QUIT) {
            win_request_close();
            break;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    return !atomic_load_explicit(&orphaned, memory_order_acquire);
}

bool v3_audio_write(const uint8_t *data, size_t n) {
    if (audio_pipe == INVALID_HANDLE_VALUE) return false;
    return write_overlapped(audio_pipe, audio_write_ev, data, n, 0, true);
}

bool v3_audio_read(uint8_t *data, size_t n) {
    if (audio_pipe == INVALID_HANDLE_VALUE) return false;
    while (n > 0) {
        if (atomic_load_explicit(&audio_stopped, memory_order_acquire)) return false;
        DWORD chunk = n > 0x40000000u ? 0x40000000u : (DWORD)n;
        ResetEvent(audio_read_ev);
        OVERLAPPED ov;
        memset(&ov, 0, sizeof ov);
        ov.hEvent = audio_read_ev;
        DWORD got = 0;
        if (!ReadFile(audio_pipe, data, chunk, &got, &ov)) {
            DWORD err = GetLastError();
            if (err != ERROR_IO_PENDING) return false;
            if (!GetOverlappedResult(audio_pipe, &ov, &got, TRUE)) return false;
        }
        if (got == 0) return false;
        data += got;
        n -= got;
    }
    return true;
}

void v3_stop(void) {
    atomic_store_explicit(&audio_stopped, true, memory_order_release);
    if (audio_pipe != INVALID_HANDLE_VALUE) CancelIoEx(audio_pipe, NULL);
}

static void close_handle_inv(HANDLE *h) {
    if (*h && *h != INVALID_HANDLE_VALUE) {
        CloseHandle(*h);
        *h = INVALID_HANDLE_VALUE;
    }
}

static void close_handle_null(HANDLE *h) {
    if (*h) {
        CloseHandle(*h);
        *h = NULL;
    }
}

void v3_close(void) {
    if (ctrl_rpending && ctrl_pipe != INVALID_HANDLE_VALUE) {
        CancelIoEx(ctrl_pipe, &ctrl_rov);
        DWORD dummy = 0;
        GetOverlappedResult(ctrl_pipe, &ctrl_rov, &dummy, TRUE);
        ctrl_rpending = false;
    }
    close_handle_inv(&audio_pipe);
    close_handle_inv(&ctrl_pipe);
    close_handle_null(&audio_read_ev);
    close_handle_null(&audio_write_ev);
    close_handle_null(&ctrl_read_ev);
    close_handle_null(&ctrl_write_ev);
    shutdown_plugin();
    if (com_init) {
        CoUninitialize();
        com_init = false;
    }
}

static bool canonicalize_w(const WCHAR *src, WCHAR *dst, DWORD cap, bool *is_dir) {
    HANDLE h = CreateFileW(
        src,
        FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
        NULL
    );
    if (h == INVALID_HANDLE_VALUE) return false;
    BY_HANDLE_FILE_INFORMATION fi;
    BOOL info_ok = GetFileInformationByHandle(h, &fi);
    DWORD len = GetFinalPathNameByHandleW(h, dst, cap, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(h);
    if (!info_ok || len == 0 || len >= cap) return false;
    while (len > 3 && dst[len - 1] == L'\\' && dst[len - 2] != L':') dst[--len] = 0;
    if (is_dir) *is_dir = (fi.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
    return true;
}

static const WCHAR *strip_verbatim_drive(const WCHAR *p) {
    if (wcsncmp(p, L"\\\\?\\", 4) == 0 &&
        ((p[4] >= L'A' && p[4] <= L'Z') || (p[4] >= L'a' && p[4] <= L'z')) &&
        p[5] == L':' && p[6] == L'\\') {
        return p + 4;
    }
    return p;
}

static bool (WINAPI *leave)(void);

void *module_open(const uint8_t *data, size_t n) {
    WCHAR input[4096], root[4096], cand[4096], binary[4096];
    char msg_path[1024];
    if (!utf8_to_wide(data, n, input, (int)(sizeof input / sizeof input[0]))) {
        problem("invalid VST3 bundle path");
        return NULL;
    }
    bool is_dir = false;
    if (!canonicalize_w(input, root, (DWORD)(sizeof root / sizeof root[0]), &is_dir)) {
        wide_to_utf8(input, msg_path, sizeof msg_path);
        problem("VST3 bundle %s: Windows error %lu", msg_path, (unsigned long)GetLastError());
        return NULL;
    }
    const WCHAR *slash = wcsrchr(root, L'\\');
    const WCHAR *stem = slash ? slash + 1 : root;
    const WCHAR *ext = wcsrchr(stem, L'.');
    if (!ext || ext == stem || _wcsicmp(ext, L".vst3") != 0) {
        problem("expected a .vst3 bundle");
        return NULL;
    }
    const WCHAR *image = root;
    if (is_dir) {
        int stem_len = (int)(ext - stem);
        const WCHAR *arch = NULL;
#if defined(_M_ARM64) || defined(__aarch64__)
        int probe_n = _snwprintf(cand, sizeof cand / sizeof cand[0], L"%ls\\Contents\\arm64-win\\%.*ls.vst3",
                                 root, stem_len, stem);
        DWORD attrs = (probe_n > 0 && (size_t)probe_n < sizeof cand / sizeof cand[0])
            ? GetFileAttributesW(cand) : INVALID_FILE_ATTRIBUTES;
        arch = (attrs != INVALID_FILE_ATTRIBUTES && !(attrs & FILE_ATTRIBUTE_DIRECTORY))
            ? L"arm64-win" : L"arm64ec-win";
#elif defined(_M_X64) || defined(__x86_64__)
        arch = L"x86_64-win";
#else
#error Unsupported VST3 Windows architecture
#endif
        int count = _snwprintf(cand, sizeof cand / sizeof cand[0], L"%ls\\Contents\\%ls\\%.*ls.vst3",
                               root, arch, stem_len, stem);
        if (count <= 0 || (size_t)count >= sizeof cand / sizeof cand[0]) {
            problem("invalid VST3 executable path");
            return NULL;
        }
        bool bin_dir = false;
        if (!canonicalize_w(cand, binary, (DWORD)(sizeof binary / sizeof binary[0]), &bin_dir)) {
            wide_to_utf8(cand, msg_path, sizeof msg_path);
            problem("VST3 executable %s: Windows error %lu", msg_path, (unsigned long)GetLastError());
            return NULL;
        }
        if (bin_dir) {
            wide_to_utf8(binary, msg_path, sizeof msg_path);
            problem("VST3 executable %s is not a file", msg_path);
            return NULL;
        }
        size_t rlen = wcslen(root);
        if (_wcsnicmp(binary, root, rlen) != 0 || binary[rlen] != L'\\') {
            wide_to_utf8(binary, msg_path, sizeof msg_path);
            problem("VST3 executable escapes its bundle: %s", msg_path);
            return NULL;
        }
        image = binary;
    }

    const WCHAR *load_path = strip_verbatim_drive(image);
    // Keep the image mapped through exit: unloading third-party TLS/COM is unsafe.
    HMODULE handle = LoadLibraryExW(load_path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
    if (!handle) {
        wide_to_utf8(load_path, msg_path, sizeof msg_path);
        problem("loading %s: Windows error %lu", msg_path, (unsigned long)GetLastError());
        return NULL;
    }
    typedef void *(WINAPI *GetFactoryFn)(void);
    typedef bool (WINAPI *InitDllFn)(void);
    GetFactoryFn factory = (GetFactoryFn)(uintptr_t)GetProcAddress(handle, "GetPluginFactory");
    if (!factory) {
        problem("missing VST3 GetPluginFactory export");
        return NULL;
    }
    InitDllFn enter = (InitDllFn)(uintptr_t)GetProcAddress(handle, "InitDll");
    if (enter && !enter()) {
        problem("VST3 InitDll failed");
        return NULL;
    }
    leave = (InitDllFn)(uintptr_t)GetProcAddress(handle, "ExitDll");
    void *result = factory();
    if (!result) problem("GetPluginFactory returned null");
    return result;
}

void module_close(void) {
    if (leave) {
        leave();
        leave = NULL;
    }
}
