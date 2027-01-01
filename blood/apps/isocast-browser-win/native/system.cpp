// Windows process, pipe, clock, canonical path, staging and profile operations.
#define WIN32_LEAN_AND_MEAN
#ifndef _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#define _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#endif
#include <windows.h>
#include <bcrypt.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

namespace {

constexpr size_t kMaxCmdLen = 256;
constexpr size_t kCmdQueueCap = 64;

HANDLE g_output = INVALID_HANDLE_VALUE;
HANDLE g_stdin = INVALID_HANDLE_VALUE;
DWORD g_main_thread_id = 0;

struct OutState {
    SRWLOCK lock = SRWLOCK_INIT;
    CONDITION_VARIABLE cv = CONDITION_VARIABLE_INIT;
    CONDITION_VARIABLE ack = CONDITION_VARIABLE_INIT;
    HANDLE thread = nullptr;
    uint8_t *buf = nullptr;
    size_t cap = 0;
    size_t len = 0;
    bool has_item = false;
    uint8_t *fail_buf = nullptr;
    size_t fail_len = 0;
    bool has_fail = false;
    bool fail_done = false;
    bool closed = false;
    bool shutdown = false;
    bool started = false;
};

OutState g_out;

struct CmdItem {
    uint8_t data[kMaxCmdLen];
    uint16_t len;
};

struct InState {
    SRWLOCK lock = SRWLOCK_INIT;
    CmdItem items[kCmdQueueCap];
    size_t head = 0;
    size_t count = 0;
    bool eof = false;
    bool too_long = false;
    uint8_t *prefix = nullptr;
    size_t prefix_len = 0;
};

InState g_in;
wchar_t *g_profile_dir = nullptr;

wchar_t *utf8_to_wide(const uint8_t *src, size_t len) {
    if (len == 0) {
        wchar_t *empty = static_cast<wchar_t *>(malloc(sizeof(wchar_t)));
        if (empty) empty[0] = 0;
        return empty;
    }
    if (len > 0x3fffffff) return nullptr;
    int need = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                                   reinterpret_cast<const char *>(src),
                                   static_cast<int>(len), nullptr, 0);
    if (need <= 0) return nullptr;
    wchar_t *out = static_cast<wchar_t *>(malloc(static_cast<size_t>(need + 1) * sizeof(wchar_t)));
    if (!out) return nullptr;
    int got = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                                  reinterpret_cast<const char *>(src),
                                  static_cast<int>(len), out, need);
    if (got != need) {
        free(out);
        return nullptr;
    }
    out[need] = 0;
    return out;
}

int32_t wide_to_utf8(const wchar_t *src, int src_len, uint8_t *dst, size_t cap) {
    if (!src) return -1;
    if (src_len == 0) return 0;
    int need = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, src_len,
                                   nullptr, 0, nullptr, nullptr);
    if (need <= 0) return -1;
    if (static_cast<size_t>(need) > cap) return -static_cast<int32_t>(ERROR_INSUFFICIENT_BUFFER);
    int got = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, src_len,
                                  reinterpret_cast<char *>(dst), static_cast<int>(cap),
                                  nullptr, nullptr);
    if (got != need) return -1;
    return static_cast<int32_t>(got);
}

bool write_all(HANDLE h, const uint8_t *data, size_t len) {
    size_t at = 0;
    while (at < len) {
        DWORD chunk = (len - at > 0x100000u) ? 0x100000u : static_cast<DWORD>(len - at);
        DWORD wrote = 0;
        if (!WriteFile(h, data + at, chunk, &wrote, nullptr) || wrote == 0) {
            return false;
        }
        at += wrote;
    }
    return true;
}

void wake_main() {
    if (g_main_thread_id != 0) {
        PostThreadMessageW(g_main_thread_id, WM_APP, 0, 0);
    }
}

DWORD WINAPI out_thread_proc(LPVOID) {
    for (;;) {
        const uint8_t *ptr = nullptr;
        size_t len = 0;
        bool is_fail = false;

        AcquireSRWLockExclusive(&g_out.lock);
        while (!g_out.has_fail && !g_out.has_item && !g_out.shutdown) {
            SleepConditionVariableSRW(&g_out.cv, &g_out.lock, INFINITE, 0);
        }
        if (g_out.has_fail) {
            ptr = g_out.fail_buf;
            len = g_out.fail_len;
            is_fail = true;
        } else if (g_out.has_item) {
            ptr = g_out.buf;
            len = g_out.len;
        } else {
            ReleaseSRWLockExclusive(&g_out.lock);
            return 0;
        }
        ReleaseSRWLockExclusive(&g_out.lock);

        bool ok = write_all(g_output, ptr, len);
        if (!ok) {
            AcquireSRWLockExclusive(&g_out.lock);
            g_out.closed = true;
            g_out.has_item = false;
            g_out.has_fail = false;
            bool was_shutdown = g_out.shutdown;
            WakeAllConditionVariable(&g_out.ack);
            if (!was_shutdown) {
                ReleaseSRWLockExclusive(&g_out.lock);
                wake_main();
                // Wait up to 2 s for clean STA shutdown; terminate if wedged.
                AcquireSRWLockExclusive(&g_out.lock);
                ULONGLONG deadline = GetTickCount64() + 2000;
                while (!g_out.shutdown) {
                    ULONGLONG now = GetTickCount64();
                    if (now >= deadline) break;
                    SleepConditionVariableSRW(&g_out.cv, &g_out.lock,
                                              static_cast<DWORD>(deadline - now), 0);
                }
                bool still_alive = !g_out.shutdown;
                ReleaseSRWLockExclusive(&g_out.lock);
                if (still_alive) {
                    TerminateProcess(GetCurrentProcess(), 0);
                }
                return 0;
            }
            ReleaseSRWLockExclusive(&g_out.lock);
            return 0;
        }

        AcquireSRWLockExclusive(&g_out.lock);
        if (is_fail) {
            g_out.fail_done = true;
            g_out.closed = true;
            g_out.has_fail = false;
            free(g_out.fail_buf);
            g_out.fail_buf = nullptr;
            g_out.fail_len = 0;
            WakeAllConditionVariable(&g_out.ack);
            ReleaseSRWLockExclusive(&g_out.lock);
            return 0;
        }
        g_out.has_item = false;
        ReleaseSRWLockExclusive(&g_out.lock);
        wake_main();
    }
}

void push_cmd_line(const uint8_t *line, size_t len) {
    while (len > 0 && line[len - 1] == '\r') len--;
    if (len == 0) return;
    AcquireSRWLockExclusive(&g_in.lock);
    if (g_in.count == kCmdQueueCap) {
        g_in.head = (g_in.head + 1) % kCmdQueueCap;
        g_in.count--;
    }
    size_t slot = (g_in.head + g_in.count) % kCmdQueueCap;
    memcpy(g_in.items[slot].data, line, len);
    g_in.items[slot].len = static_cast<uint16_t>(len);
    g_in.count++;
    ReleaseSRWLockExclusive(&g_in.lock);
    wake_main();
}

bool feed_in_bytes(const uint8_t *data, size_t n, uint8_t *line, size_t *line_len) {
    for (size_t i = 0; i < n; ++i) {
        uint8_t c = data[i];
        if (c == '\n') {
            push_cmd_line(line, *line_len);
            *line_len = 0;
        } else {
            if (*line_len >= kMaxCmdLen) {
                AcquireSRWLockExclusive(&g_in.lock);
                g_in.too_long = true;
                ReleaseSRWLockExclusive(&g_in.lock);
                wake_main();
                return false;
            }
            line[(*line_len)++] = c;
        }
    }
    return true;
}

DWORD WINAPI in_thread_proc(LPVOID) {
    uint8_t line[kMaxCmdLen];
    size_t line_len = 0;

    if (g_in.prefix && g_in.prefix_len > 0) {
        bool ok = feed_in_bytes(g_in.prefix, g_in.prefix_len, line, &line_len);
        free(g_in.prefix);
        g_in.prefix = nullptr;
        g_in.prefix_len = 0;
        if (!ok) return 0;
    }

    uint8_t buf[4096];
    for (;;) {
        DWORD got = 0;
        if (!ReadFile(g_stdin, buf, sizeof(buf), &got, nullptr) || got == 0) {
            if (line_len > 0) push_cmd_line(line, line_len);
            AcquireSRWLockExclusive(&g_in.lock);
            g_in.eof = true;
            ReleaseSRWLockExclusive(&g_in.lock);
            wake_main();
            return 0;
        }
        if (!feed_in_bytes(buf, got, line, &line_len)) return 0;
    }
}

bool parse_profile_pid_w(const wchar_t *name, DWORD *out_pid) {
    if (!name || !name[0]) return false;
    const wchar_t *dash = wcschr(name, L'-');
    const wchar_t *pid_end = dash ? dash : (name + wcslen(name));
    if (pid_end == name) return false;
    uint64_t val = 0;
    for (const wchar_t *p = name; p < pid_end; ++p) {
        if (*p < L'0' || *p > L'9') return false;
        val = val * 10 + static_cast<uint64_t>(*p - L'0');
        if (val > 0xffffffffULL) return false;
    }
    if (dash) {
        const wchar_t *hex = dash + 1;
        if (!*hex) return false;
        for (const wchar_t *p = hex; *p; ++p) {
            wchar_t c = *p;
            bool ok = (c >= L'0' && c <= L'9') || (c >= L'a' && c <= L'f') || (c >= L'A' && c <= L'F');
            if (!ok) return false;
        }
    }
    *out_pid = static_cast<DWORD>(val);
    return true;
}

const wchar_t *basename_w(const wchar_t *path) {
    const wchar_t *last = path;
    for (const wchar_t *p = path; *p; ++p) {
        if (*p == L'\\' || *p == L'/') last = p + 1;
    }
    return last;
}

bool is_live_helper(DWORD pid, const wchar_t *own_exe_name) {
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!h) return false;
    DWORD code = 0;
    bool active = GetExitCodeProcess(h, &code) && code == STILL_ACTIVE;
    bool same = false;
    if (active) {
        wchar_t buf[1024];
        DWORD len = 1024;
        if (QueryFullProcessImageNameW(h, 0, buf, &len)) {
            const wchar_t *file = basename_w(buf);
            const wchar_t *expected = (own_exe_name && own_exe_name[0]) ? own_exe_name : L"isocast-browser.exe";
            same = _wcsicmp(file, expected) == 0;
        } else {
            same = true;
        }
    }
    CloseHandle(h);
    return same;
}

void remove_tree_safe(const wchar_t *path, int depth) {
    if (!path || depth > 64) return;
    DWORD attrs = GetFileAttributesW(path);
    if (attrs == INVALID_FILE_ATTRIBUTES) return;
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) {
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) RemoveDirectoryW(path);
        else DeleteFileW(path);
        return;
    }
    if (!(attrs & FILE_ATTRIBUTE_DIRECTORY)) {
        if (attrs & FILE_ATTRIBUTE_READONLY) SetFileAttributesW(path, attrs & ~FILE_ATTRIBUTE_READONLY);
        DeleteFileW(path);
        return;
    }
    size_t plen = wcslen(path);
    wchar_t *pattern = static_cast<wchar_t *>(malloc((plen + 3) * sizeof(wchar_t)));
    if (!pattern) return;
    memcpy(pattern, path, plen * sizeof(wchar_t));
    pattern[plen] = L'\\';
    pattern[plen + 1] = L'*';
    pattern[plen + 2] = 0;

    WIN32_FIND_DATAW fd;
    HANDLE find = FindFirstFileW(pattern, &fd);
    free(pattern);
    if (find != INVALID_HANDLE_VALUE) {
        do {
            if ((fd.cFileName[0] == L'.' && fd.cFileName[1] == 0) ||
                (fd.cFileName[0] == L'.' && fd.cFileName[1] == L'.' && fd.cFileName[2] == 0)) {
                continue;
            }
            size_t clen = wcslen(fd.cFileName);
            wchar_t *child = static_cast<wchar_t *>(malloc((plen + 1 + clen + 1) * sizeof(wchar_t)));
            if (!child) continue;
            memcpy(child, path, plen * sizeof(wchar_t));
            child[plen] = L'\\';
            memcpy(child + plen + 1, fd.cFileName, (clen + 1) * sizeof(wchar_t));
            if (fd.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) {
                if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) RemoveDirectoryW(child);
                else DeleteFileW(child);
            } else if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) {
                remove_tree_safe(child, depth + 1);
            } else {
                if (fd.dwFileAttributes & FILE_ATTRIBUTE_READONLY) {
                    SetFileAttributesW(child, fd.dwFileAttributes & ~FILE_ATTRIBUTE_READONLY);
                }
                DeleteFileW(child);
            }
            free(child);
        } while (FindNextFileW(find, &fd));
        FindClose(find);
    }
    if (attrs & FILE_ATTRIBUTE_READONLY) SetFileAttributesW(path, attrs & ~FILE_ATTRIBUTE_READONLY);
    RemoveDirectoryW(path);
}

struct SweepArgs {
    wchar_t *root;
    wchar_t *own_name;
    DWORD self_pid;
};

DWORD WINAPI sweep_thread_proc(LPVOID arg) {
    SweepArgs *sa = static_cast<SweepArgs *>(arg);
    wchar_t own_exe_path[1024] = {};
    const wchar_t *own_exe = nullptr;
    DWORD n = GetModuleFileNameW(nullptr, own_exe_path, 1024);
    if (n > 0 && n < 1024) own_exe = basename_w(own_exe_path);

    size_t rlen = wcslen(sa->root);
    wchar_t *pattern = static_cast<wchar_t *>(malloc((rlen + 3) * sizeof(wchar_t)));
    if (pattern) {
        memcpy(pattern, sa->root, rlen * sizeof(wchar_t));
        pattern[rlen] = L'\\';
        pattern[rlen + 1] = L'*';
        pattern[rlen + 2] = 0;

        WIN32_FIND_DATAW fd;
        HANDLE find = FindFirstFileW(pattern, &fd);
        free(pattern);
        if (find != INVALID_HANDLE_VALUE) {
            do {
                if ((fd.cFileName[0] == L'.' && fd.cFileName[1] == 0) ||
                    (fd.cFileName[0] == L'.' && fd.cFileName[1] == L'.' && fd.cFileName[2] == 0)) {
                    continue;
                }
                if (_wcsicmp(fd.cFileName, sa->own_name) == 0) continue;
                DWORD pid = 0;
                if (!parse_profile_pid_w(fd.cFileName, &pid)) continue;
                if (!(fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
                    (fd.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)) {
                    continue;
                }
                if (pid == sa->self_pid || !is_live_helper(pid, own_exe)) {
                    size_t clen = wcslen(fd.cFileName);
                    wchar_t *child = static_cast<wchar_t *>(malloc((rlen + 1 + clen + 1) * sizeof(wchar_t)));
                    if (child) {
                        memcpy(child, sa->root, rlen * sizeof(wchar_t));
                        child[rlen] = L'\\';
                        memcpy(child + rlen + 1, fd.cFileName, (clen + 1) * sizeof(wchar_t));
                        remove_tree_safe(child, 0);
                        free(child);
                    }
                }
            } while (FindNextFileW(find, &fd));
            FindClose(find);
        }
    }
    free(sa->root);
    free(sa->own_name);
    free(sa);
    return 0;
}

} // namespace

extern "C" {

bool br_isolate(void) {
    g_main_thread_id = GetCurrentThreadId();
    g_stdin = GetStdHandle(STD_INPUT_HANDLE);
    HANDLE orig = GetStdHandle(STD_OUTPUT_HANDLE);
    if (!orig || orig == INVALID_HANDLE_VALUE) return false;
    HANDLE self = GetCurrentProcess();
    if (!DuplicateHandle(self, orig, self, &g_output, 0, FALSE, DUPLICATE_SAME_ACCESS)) {
        return false;
    }
    // Clear inheritance on original stdout without closing it (UCRT fd 1),
    // and point STD_OUTPUT_HANDLE at NUL so DLLs/WebView2 never touch the pipe.
    SetHandleInformation(orig, HANDLE_FLAG_INHERIT, 0);
    HANDLE nul = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                             nullptr, OPEN_EXISTING, 0, nullptr);
    if (nul != INVALID_HANDLE_VALUE) {
        if (!SetStdHandle(STD_OUTPUT_HANDLE, nul)) {
            CloseHandle(nul);
        }
    }
    return true;
}

int32_t br_read_stdin(uint8_t *data, size_t cap) {
    if (g_stdin == INVALID_HANDLE_VALUE || !g_stdin) return -1;
    DWORD want = cap > 0x100000u ? 0x100000u : static_cast<DWORD>(cap);
    DWORD got = 0;
    if (!ReadFile(g_stdin, data, want, &got, nullptr)) {
        DWORD err = GetLastError();
        if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF) return 0;
        return -1;
    }
    return static_cast<int32_t>(got);
}

bool br_start_out(void) {
    AcquireSRWLockExclusive(&g_out.lock);
    if (g_out.started) {
        ReleaseSRWLockExclusive(&g_out.lock);
        return true;
    }
    g_out.thread = CreateThread(nullptr, 0, out_thread_proc, nullptr, 0, nullptr);
    g_out.started = (g_out.thread != nullptr);
    bool ok = g_out.started;
    ReleaseSRWLockExclusive(&g_out.lock);
    return ok;
}

bool br_start_in(const uint8_t *prefix, size_t len) {
    if (len > 0) {
        g_in.prefix = static_cast<uint8_t *>(malloc(len));
        if (!g_in.prefix) return false;
        memcpy(g_in.prefix, prefix, len);
        g_in.prefix_len = len;
    }
    HANDLE h = CreateThread(nullptr, 0, in_thread_proc, nullptr, 0, nullptr);
    if (!h) {
        free(g_in.prefix);
        g_in.prefix = nullptr;
        g_in.prefix_len = 0;
        return false;
    }
    CloseHandle(h);
    return true;
}

bool br_out_busy(void) {
    AcquireSRWLockExclusive(&g_out.lock);
    bool busy = g_out.has_item || g_out.has_fail;
    ReleaseSRWLockExclusive(&g_out.lock);
    return busy;
}

bool br_out_closed(void) {
    AcquireSRWLockExclusive(&g_out.lock);
    bool closed = g_out.closed;
    ReleaseSRWLockExclusive(&g_out.lock);
    return closed;
}

bool br_out_submit(const uint8_t *data, size_t len) {
    AcquireSRWLockExclusive(&g_out.lock);
    if (g_out.closed || g_out.has_fail) {
        ReleaseSRWLockExclusive(&g_out.lock);
        return false;
    }
    if (g_out.has_item) {
        ReleaseSRWLockExclusive(&g_out.lock);
        return false;
    }
    if (len > g_out.cap) {
        uint8_t *nb = static_cast<uint8_t *>(realloc(g_out.buf, len));
        if (!nb) {
            ReleaseSRWLockExclusive(&g_out.lock);
            return false;
        }
        g_out.buf = nb;
        g_out.cap = len;
    }
    if (len > 0) memcpy(g_out.buf, data, len);
    g_out.len = len;
    g_out.has_item = true;
    WakeConditionVariable(&g_out.cv);
    ReleaseSRWLockExclusive(&g_out.lock);
    return true;
}

bool br_out_fail(const uint8_t *data, size_t len, uint32_t timeout_ms) {
    AcquireSRWLockExclusive(&g_out.lock);
    if (!g_out.started) {
        ReleaseSRWLockExclusive(&g_out.lock);
        if (g_output == INVALID_HANDLE_VALUE) return false;
        return write_all(g_output, data, len);
    }
    if (!g_out.closed && !g_out.has_fail) {
        uint8_t *fb = static_cast<uint8_t *>(malloc(len > 0 ? len : 1));
        if (fb) {
            if (len > 0) memcpy(fb, data, len);
            g_out.fail_buf = fb;
            g_out.fail_len = len;
            g_out.has_fail = true;
            WakeConditionVariable(&g_out.cv);
        }
    }
    ULONGLONG deadline = GetTickCount64() + timeout_ms;
    while (!g_out.fail_done && !g_out.closed) {
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) break;
        SleepConditionVariableSRW(&g_out.ack, &g_out.lock,
                                  static_cast<DWORD>(deadline - now), 0);
    }
    bool done = g_out.fail_done;
    ReleaseSRWLockExclusive(&g_out.lock);
    return done;
}

void br_stop_io(void) {
    HANDLE th = nullptr;
    AcquireSRWLockExclusive(&g_out.lock);
    g_out.shutdown = true;
    th = g_out.thread;
    g_out.thread = nullptr;
    WakeAllConditionVariable(&g_out.cv);
    WakeAllConditionVariable(&g_out.ack);
    ReleaseSRWLockExclusive(&g_out.lock);
    if (th) {
        if (WaitForSingleObject(th, 500) == WAIT_OBJECT_0) {
            free(g_out.buf);
            g_out.buf = nullptr;
            g_out.cap = 0;
            free(g_out.fail_buf);
            g_out.fail_buf = nullptr;
            g_out.fail_len = 0;
        }
        CloseHandle(th);
    }
    if (g_output != INVALID_HANDLE_VALUE) {
        CloseHandle(g_output);
        g_output = INVALID_HANDLE_VALUE;
    }
}

int32_t br_poll_cmd(uint8_t *dst, size_t cap) {
    AcquireSRWLockExclusive(&g_in.lock);
    if (g_in.count > 0) {
        CmdItem item = g_in.items[g_in.head];
        g_in.head = (g_in.head + 1) % kCmdQueueCap;
        g_in.count--;
        ReleaseSRWLockExclusive(&g_in.lock);
        if (item.len > cap) return -2;
        memcpy(dst, item.data, item.len);
        return static_cast<int32_t>(item.len);
    }
    bool bad = g_in.too_long;
    bool eof = g_in.eof;
    ReleaseSRWLockExclusive(&g_in.lock);
    if (bad) return -2;
    if (eof) return -1;
    return 0;
}

uint64_t br_now(void) {
    LARGE_INTEGER t = {}, f = {};
    QueryPerformanceCounter(&t);
    QueryPerformanceFrequency(&f);
    if (f.QuadPart <= 0) return 0;
    uint64_t q = static_cast<uint64_t>(t.QuadPart);
    uint64_t d = static_cast<uint64_t>(f.QuadPart);
    return (q / d) * 1000000ULL + (q % d) * 1000000ULL / d;
}

int32_t br_get_env(const uint8_t *key, size_t key_len, uint8_t *dst, size_t cap) {
    wchar_t *wkey = utf8_to_wide(key, key_len);
    if (!wkey) return -1;
    DWORD need = GetEnvironmentVariableW(wkey, nullptr, 0);
    if (need == 0) {
        free(wkey);
        return -2;
    }
    wchar_t *wval = static_cast<wchar_t *>(malloc(static_cast<size_t>(need) * sizeof(wchar_t)));
    if (!wval) {
        free(wkey);
        return -1;
    }
    DWORD got = GetEnvironmentVariableW(wkey, wval, need);
    free(wkey);
    if (got == 0 || got >= need) {
        free(wval);
        return -2;
    }
    int32_t rc = wide_to_utf8(wval, static_cast<int>(got), dst, cap);
    free(wval);
    return rc;
}

bool br_set_env(const uint8_t *key, size_t key_len, const uint8_t *val, size_t val_len) {
    wchar_t *wkey = utf8_to_wide(key, key_len);
    if (!wkey) return false;
    wchar_t *wval = (val_len > 0) ? utf8_to_wide(val, val_len) : nullptr;
    if (val_len > 0 && !wval) {
        free(wkey);
        return false;
    }
    BOOL ok = SetEnvironmentVariableW(wkey, wval);
    free(wkey);
    free(wval);
    return ok != FALSE;
}

int32_t br_canonical(const uint8_t *path, size_t path_len, uint8_t *dst, size_t cap, bool *is_regular) {
    if (is_regular) *is_regular = false;
    wchar_t *wpath = utf8_to_wide(path, path_len);
    if (!wpath) return -static_cast<int32_t>(ERROR_INVALID_PARAMETER);
    HANDLE h = CreateFileW(wpath, 0,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           nullptr, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, nullptr);
    free(wpath);
    if (h == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        return -static_cast<int32_t>(err ? err : ERROR_FILE_NOT_FOUND);
    }
    DWORD ftype = GetFileType(h);
    BY_HANDLE_FILE_INFORMATION info = {};
    if (is_regular && ftype == FILE_TYPE_DISK && GetFileInformationByHandle(h, &info)) {
        *is_regular = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0;
    }
    DWORD need = GetFinalPathNameByHandleW(h, nullptr, 0, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (need == 0) {
        DWORD err = GetLastError();
        CloseHandle(h);
        return -static_cast<int32_t>(err ? err : ERROR_GEN_FAILURE);
    }
    wchar_t *wout = static_cast<wchar_t *>(malloc(static_cast<size_t>(need) * sizeof(wchar_t)));
    if (!wout) {
        CloseHandle(h);
        return -static_cast<int32_t>(ERROR_OUTOFMEMORY);
    }
    DWORD got = GetFinalPathNameByHandleW(h, wout, need, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    DWORD err = GetLastError();
    CloseHandle(h);
    if (got == 0 || got >= need) {
        free(wout);
        return -static_cast<int32_t>(err ? err : ERROR_GEN_FAILURE);
    }
    int32_t rc = wide_to_utf8(wout, static_cast<int>(got), dst, cap);
    free(wout);
    return rc;
}

int32_t br_full_path(const uint8_t *path, size_t path_len, uint8_t *dst, size_t cap) {
    wchar_t *wpath = utf8_to_wide(path, path_len);
    if (!wpath) return -static_cast<int32_t>(ERROR_INVALID_PARAMETER);
    DWORD need = GetFullPathNameW(wpath, 0, nullptr, nullptr);
    if (need == 0) {
        free(wpath);
        return -static_cast<int32_t>(GetLastError());
    }
    wchar_t *wout = static_cast<wchar_t *>(malloc(static_cast<size_t>(need) * sizeof(wchar_t)));
    if (!wout) {
        free(wpath);
        return -static_cast<int32_t>(ERROR_OUTOFMEMORY);
    }
    DWORD got = GetFullPathNameW(wpath, need, wout, nullptr);
    free(wpath);
    if (got == 0 || got >= need) {
        free(wout);
        return -static_cast<int32_t>(GetLastError());
    }
    int32_t rc = wide_to_utf8(wout, static_cast<int>(got), dst, cap);
    free(wout);
    return rc;
}

int32_t br_win_error(int32_t code, uint8_t *dst, size_t cap) {
    DWORD err = code < 0 ? static_cast<DWORD>(-code) : static_cast<DWORD>(code);
    wchar_t *msg = nullptr;
    DWORD len = FormatMessageW(
        FORMAT_MESSAGE_ALLOCATE_BUFFER | FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
        nullptr, err, MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT),
        reinterpret_cast<LPWSTR>(&msg), 0, nullptr);
    if (!len || !msg) return 0;
    while (len > 0 && (msg[len - 1] == L'\r' || msg[len - 1] == L'\n' || msg[len - 1] == L' ')) {
        len--;
    }
    int32_t rc = wide_to_utf8(msg, static_cast<int>(len), dst, cap);
    LocalFree(msg);
    return rc > 0 ? rc : 0;
}

int32_t br_profile_create(uint8_t *dst, size_t cap) {
    wchar_t tmp[MAX_PATH + 1];
    DWORD tlen = GetTempPathW(MAX_PATH, tmp);
    if (tlen == 0 || tlen >= MAX_PATH) return -static_cast<int32_t>(ERROR_PATH_NOT_FOUND);
    while (tlen > 0 && tmp[tlen - 1] == L'\\') tlen--;
    tmp[tlen] = 0;

    const wchar_t *sub = L"\\isocast-browser";
    size_t rlen = tlen + wcslen(sub);
    wchar_t *root = static_cast<wchar_t *>(malloc((rlen + 1) * sizeof(wchar_t)));
    if (!root) return -static_cast<int32_t>(ERROR_OUTOFMEMORY);
    memcpy(root, tmp, tlen * sizeof(wchar_t));
    memcpy(root + tlen, sub, (wcslen(sub) + 1) * sizeof(wchar_t));

    if (!CreateDirectoryW(root, nullptr) && GetLastError() != ERROR_ALREADY_EXISTS) {
        DWORD err = GetLastError();
        free(root);
        return -static_cast<int32_t>(err);
    }

    DWORD pid = GetCurrentProcessId();
    wchar_t name[64];
    wchar_t *folder = nullptr;
    for (int attempt = 0; attempt < 8; ++attempt) {
        uint64_t nonce = 0;
        if (BCryptGenRandom(nullptr, reinterpret_cast<PUCHAR>(&nonce), sizeof(nonce),
                            BCRYPT_USE_SYSTEM_PREFERRED_RNG) != 0) {
            LARGE_INTEGER pc = {};
            QueryPerformanceCounter(&pc);
            nonce = static_cast<uint64_t>(pc.QuadPart) ^ (static_cast<uint64_t>(GetTickCount64()) << 16) ^
                    static_cast<uint64_t>(attempt * 0x9e3779b9U);
        }
        swprintf(name, 64, L"%lu-%016llx", static_cast<unsigned long>(pid),
                 static_cast<unsigned long long>(nonce));
        size_t flen = rlen + 1 + wcslen(name);
        wchar_t *cand = static_cast<wchar_t *>(malloc((flen + 1) * sizeof(wchar_t)));
        if (!cand) {
            free(root);
            return -static_cast<int32_t>(ERROR_OUTOFMEMORY);
        }
        memcpy(cand, root, rlen * sizeof(wchar_t));
        cand[rlen] = L'\\';
        memcpy(cand + rlen + 1, name, (wcslen(name) + 1) * sizeof(wchar_t));
        if (CreateDirectoryW(cand, nullptr)) {
            folder = cand;
            break;
        }
        DWORD err = GetLastError();
        free(cand);
        if (err == ERROR_ALREADY_EXISTS) continue;
        free(root);
        return -static_cast<int32_t>(err);
    }
    if (!folder) {
        free(root);
        return -static_cast<int32_t>(ERROR_ALREADY_EXISTS);
    }

    free(g_profile_dir);
    g_profile_dir = folder;

    // Sweep orphaned profile folders asynchronously so startup isn't delayed.
    SweepArgs *sa = static_cast<SweepArgs *>(malloc(sizeof(SweepArgs)));
    if (sa) {
        sa->root = root;
        sa->own_name = _wcsdup(name);
        sa->self_pid = pid;
        if (sa->own_name) {
            HANDLE th = CreateThread(nullptr, 0, sweep_thread_proc, sa, 0, nullptr);
            if (th) {
                CloseHandle(th);
            } else {
                free(sa->root);
                free(sa->own_name);
                free(sa);
            }
        } else {
            free(sa->root);
            free(sa);
        }
    } else {
        free(root);
    }

    return wide_to_utf8(g_profile_dir, static_cast<int>(wcslen(g_profile_dir)), dst, cap);
}

int32_t br_mkdir(const uint8_t *path, size_t len) {
    wchar_t *wpath = utf8_to_wide(path, len);
    if (!wpath) return -static_cast<int32_t>(ERROR_INVALID_PARAMETER);
    if (!CreateDirectoryW(wpath, nullptr)) {
        DWORD err = GetLastError();
        if (err != ERROR_ALREADY_EXISTS) {
            free(wpath);
            return -static_cast<int32_t>(err);
        }
    }
    free(wpath);
    return 0;
}

int32_t br_copy_regular(const uint8_t *src, size_t src_len, const uint8_t *dst, size_t dst_len) {
    wchar_t *wsrc = utf8_to_wide(src, src_len);
    wchar_t *wdst = utf8_to_wide(dst, dst_len);
    if (!wsrc || !wdst) {
        free(wsrc);
        free(wdst);
        return -static_cast<int32_t>(ERROR_INVALID_PARAMETER);
    }
    HANDLE in = CreateFileW(wsrc, GENERIC_READ,
                            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (in == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        free(wsrc);
        free(wdst);
        return -static_cast<int32_t>(err ? err : ERROR_FILE_NOT_FOUND);
    }
    BY_HANDLE_FILE_INFORMATION info = {};
    if (GetFileType(in) != FILE_TYPE_DISK || !GetFileInformationByHandle(in, &info) ||
        (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0) {
        CloseHandle(in);
        free(wsrc);
        free(wdst);
        return 1;
    }
    // Recheck the opened handle's canonical path to prevent TOCTOU target swaps.
    DWORD fneed = GetFinalPathNameByHandleW(in, nullptr, 0, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    bool same_target = false;
    if (fneed > 0) {
        wchar_t *fbuf = static_cast<wchar_t *>(malloc(static_cast<size_t>(fneed) * sizeof(wchar_t)));
        if (fbuf) {
            DWORD fgot = GetFinalPathNameByHandleW(in, fbuf, fneed, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
            same_target = (fgot > 0 && fgot < fneed && _wcsicmp(fbuf, wsrc) == 0);
            free(fbuf);
        }
    }
    free(wsrc);
    if (!same_target) {
        CloseHandle(in);
        free(wdst);
        return -static_cast<int32_t>(ERROR_ACCESS_DENIED);
    }
    HANDLE out = CreateFileW(wdst, GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS,
                             FILE_ATTRIBUTE_NORMAL, nullptr);
    free(wdst);
    if (out == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        CloseHandle(in);
        return -static_cast<int32_t>(err ? err : ERROR_ACCESS_DENIED);
    }
    uint8_t *buf = static_cast<uint8_t *>(malloc(65536));
    if (!buf) {
        CloseHandle(in);
        CloseHandle(out);
        return -static_cast<int32_t>(ERROR_OUTOFMEMORY);
    }
    int32_t rc = 0;
    for (;;) {
        DWORD got = 0;
        if (!ReadFile(in, buf, 65536, &got, nullptr)) {
            rc = -static_cast<int32_t>(GetLastError());
            break;
        }
        if (got == 0) break;
        if (!write_all(out, buf, got)) {
            rc = -static_cast<int32_t>(GetLastError());
            break;
        }
    }
    free(buf);
    CloseHandle(in);
    CloseHandle(out);
    return rc;
}

void br_profile_cleanup(void) {
    if (g_profile_dir) {
        remove_tree_safe(g_profile_dir, 0);
        free(g_profile_dir);
        g_profile_dir = nullptr;
    }
}

} // extern "C"
