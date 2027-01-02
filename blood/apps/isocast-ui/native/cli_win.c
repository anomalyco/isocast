// Nonblocking stdin/stdout/stderr child runner for the bundled isocast CLI on
// Windows. Strips local-engine selectors and sets ISOCAST_NO_AUTOSTART=1.
#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#define ISH_CLI_MAX 16u

typedef struct {
    int32_t handle;
    HANDLE proc;
    HANDLE in_wr;
    HANDLE out_rd;
    HANDLE err_rd;
    bool active;
    bool exited;
    int32_t exit_code;
} IshCli;

static SRWLOCK g_cli_lock = SRWLOCK_INIT;
static IshCli g_cli[ISH_CLI_MAX];
static uint32_t g_cli_gen = 1u;
static HANDLE g_cli_job = NULL;

// Caller holds g_cli_lock. Non-inheritable kill-on-close job object so no CLI
// child (including one handed to an async stop thread) can outlive the app.
static HANDLE cli_ensure_job_locked(void) {
    if (g_cli_job) return g_cli_job;
    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) return NULL;
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limit;
    memset(&limit, 0, sizeof limit);
    limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limit, sizeof limit)) {
        CloseHandle(job);
        return NULL;
    }
    g_cli_job = job;
    return job;
}

static bool cli_wide(const uint8_t *s, size_t n, WCHAR *dst, int cap) {
    if (!dst || cap <= 0 || n > 0x7ffffff0u) return false;
    if (n == 0) { dst[0] = 0; return true; }
    if (!s || memchr(s, 0, n)) return false;
    int got = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)s, (int)n, dst, cap - 1);
    if (got <= 0 || got >= cap) return false;
    dst[got] = 0;
    return true;
}

static bool cli_append_arg(WCHAR *dst, size_t cap, size_t *pos, const WCHAR *arg) {
    size_t p = *pos;
    if (p > 0) {
        if (p + 1 >= cap) return false;
        dst[p++] = L' ';
    }
    if (p + 1 >= cap) return false;
    dst[p++] = L'"';
    size_t slashes = 0;
    for (const WCHAR *c = arg; *c; c++) {
        if (*c == L'\\') { slashes++; continue; }
        if (*c == L'"') {
            if (p + slashes * 2 + 2 >= cap) return false;
            for (size_t i = 0; i < slashes * 2 + 1; i++) dst[p++] = L'\\';
            dst[p++] = L'"';
            slashes = 0;
            continue;
        }
        if (p + slashes + 1 >= cap) return false;
        for (size_t i = 0; i < slashes; i++) dst[p++] = L'\\';
        slashes = 0;
        dst[p++] = *c;
    }
    if (p + slashes * 2 + 2 >= cap) return false;
    for (size_t i = 0; i < slashes * 2; i++) dst[p++] = L'\\';
    dst[p++] = L'"';
    dst[p] = 0;
    *pos = p;
    return true;
}

static WCHAR *cli_build_env_w(void) {
    LPWCH base = GetEnvironmentStringsW();
    if (!base) return NULL;
    size_t cap = 128;
    for (const WCHAR *p = base; *p; p += wcslen(p) + 1) cap += wcslen(p) + 1;
    WCHAR *block = calloc(cap, sizeof(WCHAR));
    if (!block) { FreeEnvironmentStringsW(base); return NULL; }
    size_t pos = 0;
    for (const WCHAR *p = base; *p; p += wcslen(p) + 1) {
        if (!_wcsnicmp(p, L"ISOCAST_ENGINE=", 15)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_SOCKET=", 15)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_DAEMON=", 15)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_PROJECTOR_ID=", 21)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_NO_AUTOSTART=", 21)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_", 8)) {
            const WCHAR *eq = wcschr(p, L'=');
            if (eq && eq[1] == 0) continue;
        }
        size_t n = wcslen(p) + 1;
        if (pos + n + 32 >= cap) break;
        memcpy(block + pos, p, n * sizeof(WCHAR));
        pos += n;
    }
    FreeEnvironmentStringsW(base);
    const WCHAR *flag = L"ISOCAST_NO_AUTOSTART=1";
    size_t fn = wcslen(flag) + 1;
    memcpy(block + pos, flag, fn * sizeof(WCHAR));
    pos += fn;
    block[pos] = 0;
    return block;
}

static IshCli *cli_find_locked(int32_t handle) {
    if (handle <= 0) return NULL;
    uint32_t idx = (uint32_t)(handle - 1) & 0x3fu;
    if (idx >= ISH_CLI_MAX) return NULL;
    IshCli *c = &g_cli[idx];
    if (!c->active || c->handle != handle) return NULL;
    return c;
}

static void cli_close_handle(HANDLE *h) {
    if (h && *h && *h != INVALID_HANDLE_VALUE) CloseHandle(*h);
    if (h) *h = NULL;
}

static void cli_check_exit_locked(IshCli *c) {
    if (!c || c->exited || !c->proc) return;
    DWORD code = 0;
    if (WaitForSingleObject(c->proc, 0) == WAIT_OBJECT_0) {
        if (!GetExitCodeProcess(c->proc, &code)) code = 1;
        c->exited = true;
        c->exit_code = (int32_t)(code & 0xffu);
    }
}

int32_t ish_cli_spawn(
    const uint8_t *exe, size_t exe_len,
    const uint8_t *args_nul, size_t args_len)
{
    WCHAR wexe[4096], cmdline[16384] = {0};
    if (!exe || exe_len == 0 || !cli_wide(exe, exe_len, wexe, (int)ARRAYSIZE(wexe))) return 0;
    size_t cpos = 0;
    if (!cli_append_arg(cmdline, ARRAYSIZE(cmdline), &cpos, wexe)) return 0;
    if (args_nul && args_len > 0) {
        size_t pos = 0;
        while (pos < args_len) {
            size_t end = pos;
            while (end < args_len && args_nul[end] != 0) end++;
            WCHAR warg[4096] = {0};
            if (!cli_wide(args_nul + pos, end - pos, warg, (int)ARRAYSIZE(warg))) return 0;
            if (!cli_append_arg(cmdline, ARRAYSIZE(cmdline), &cpos, warg)) return 0;
            pos = (end < args_len) ? (end + 1u) : args_len;
        }
    }

    WCHAR *env_block = cli_build_env_w();
    if (!env_block) return 0;

    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, TRUE };
    HANDLE in_rd = NULL, in_wr = NULL, out_rd = NULL, out_wr = NULL, err_rd = NULL, err_wr = NULL;
    if (!CreatePipe(&in_rd, &in_wr, &sa, 65536) ||
        !CreatePipe(&out_rd, &out_wr, &sa, 65536) ||
        !CreatePipe(&err_rd, &err_wr, &sa, 16384)) {
        cli_close_handle(&in_rd); cli_close_handle(&in_wr);
        cli_close_handle(&out_rd); cli_close_handle(&out_wr);
        cli_close_handle(&err_rd); cli_close_handle(&err_wr);
        free(env_block);
        return 0;
    }
    SetHandleInformation(in_wr, HANDLE_FLAG_INHERIT, 0);
    SetHandleInformation(out_rd, HANDLE_FLAG_INHERIT, 0);
    SetHandleInformation(err_rd, HANDLE_FLAG_INHERIT, 0);
    DWORD nowait = PIPE_NOWAIT;
    if (!SetNamedPipeHandleState(in_wr, &nowait, NULL, NULL)) {
        cli_close_handle(&in_rd); cli_close_handle(&in_wr);
        cli_close_handle(&out_rd); cli_close_handle(&out_wr);
        cli_close_handle(&err_rd); cli_close_handle(&err_wr);
        free(env_block);
        return 0;
    }

    HANDLE inherit_list[3] = { in_rd, out_wr, err_wr };
    STARTUPINFOEXW si;
    memset(&si, 0, sizeof si);
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = in_rd;
    si.StartupInfo.hStdOutput = out_wr;
    si.StartupInfo.hStdError = err_wr;
    PROCESS_INFORMATION pi;
    memset(&pi, 0, sizeof pi);
    SIZE_T attr_size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    si.lpAttributeList = malloc(attr_size);
    bool attr_ok = si.lpAttributeList && InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &attr_size);
    BOOL ok = FALSE;
    if (attr_ok && UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                             inherit_list, sizeof inherit_list, NULL, NULL)) {
        DWORD flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT;
        ok = CreateProcessW(wexe, cmdline, NULL, NULL, TRUE, flags, env_block, NULL, &si.StartupInfo, &pi);
    }
    if (attr_ok) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    free(env_block);
    cli_close_handle(&in_rd);
    cli_close_handle(&out_wr);
    cli_close_handle(&err_wr);
    if (!ok) {
        cli_close_handle(&in_wr);
        cli_close_handle(&out_rd);
        cli_close_handle(&err_rd);
        return 0;
    }
    int32_t handle = 0;
    AcquireSRWLockExclusive(&g_cli_lock);
    HANDLE job = cli_ensure_job_locked();
    if (job && AssignProcessToJobObject(job, pi.hProcess)) {
        for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
            if (!g_cli[i].active) {
                if (ResumeThread(pi.hThread) == (DWORD)-1) break;
                uint32_t gen = g_cli_gen++;
                if (gen == 0 || gen >= 0x1000000u) { gen = 1u; g_cli_gen = 2u; }
                handle = (int32_t)((gen << 6) | i) + 1;
                g_cli[i] = (IshCli){
                    .handle = handle,
                    .proc = pi.hProcess,
                    .in_wr = in_wr,
                    .out_rd = out_rd,
                    .err_rd = err_rd,
                    .active = true,
                    .exited = false,
                    .exit_code = 0,
                };
                break;
            }
        }
    }
    ReleaseSRWLockExclusive(&g_cli_lock);
    CloseHandle(pi.hThread);
    if (handle == 0) {
        cli_close_handle(&in_wr);
        cli_close_handle(&out_rd);
        cli_close_handle(&err_rd);
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hProcess);
        return 0;
    }
    return handle;
}

int32_t ish_cli_fd(int32_t handle) {
    (void)handle;
    return -1;
}

int32_t ish_cli_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle <= 0 || (!data && len > 0)) return -1;
    if (len == 0) return 0;
    DWORD want = (DWORD)(len > 16384u ? 16384u : len);
    HANDLE dup = NULL;
    HANDLE self = GetCurrentProcess();
    AcquireSRWLockExclusive(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && c->in_wr) {
        if (!DuplicateHandle(self, c->in_wr, self, &dup, 0, FALSE, DUPLICATE_SAME_ACCESS)) {
            dup = NULL;
        }
    }
    ReleaseSRWLockExclusive(&g_cli_lock);
    if (!dup) return -1;
    DWORD sent = 0;
    int32_t res = -1;
    if (WriteFile(dup, data, want, &sent, NULL)) {
        res = sent > 0 ? (int32_t)sent : -2;
    } else {
        DWORD e = GetLastError();
        res = (e == ERROR_NO_DATA || e == ERROR_PIPE_BUSY) ? -2 : -1;
    }
    CloseHandle(dup);
    return res;
}

void ish_cli_close_in(int32_t handle) {
    HANDLE h = NULL;
    AcquireSRWLockExclusive(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c) { h = c->in_wr; c->in_wr = NULL; }
    ReleaseSRWLockExclusive(&g_cli_lock);
    cli_close_handle(&h);
}

int32_t ish_cli_read(int32_t handle, uint32_t which, uint8_t *buf, size_t cap) {
    if (handle <= 0 || !buf || cap == 0 || which > 1u) return -1;
    AcquireSRWLockExclusive(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    HANDLE h = c ? (which == 0u ? c->out_rd : c->err_rd) : NULL;
    int32_t res = -1;
    if (h) {
        DWORD avail = 0;
        if (!PeekNamedPipe(h, NULL, 0, NULL, &avail, NULL)) {
            DWORD e = GetLastError();
            res = (e == ERROR_BROKEN_PIPE || e == ERROR_HANDLE_EOF || e == ERROR_PIPE_NOT_CONNECTED) ? 0 : -1;
        } else if (avail == 0) {
            res = -2;
        } else {
            DWORD want = (DWORD)(cap > 65536u ? 65536u : cap);
            if (want > avail) want = avail;
            DWORD got = 0;
            if (ReadFile(h, buf, want, &got, NULL)) res = (int32_t)got;
            else {
                DWORD e = GetLastError();
                res = (e == ERROR_BROKEN_PIPE || e == ERROR_HANDLE_EOF) ? 0 : -1;
            }
        }
    }
    ReleaseSRWLockExclusive(&g_cli_lock);
    return res;
}

int32_t ish_cli_poll(int32_t handle) {
    int32_t res = -2;
    AcquireSRWLockExclusive(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c) {
        cli_check_exit_locked(c);
        res = c->exited ? c->exit_code : -1;
    }
    ReleaseSRWLockExclusive(&g_cli_lock);
    return res;
}

static DWORD WINAPI cli_stop_thread(LPVOID param) {
    HANDLE proc = (HANDLE)param;
    if (proc) {
        if (WaitForSingleObject(proc, 200) != WAIT_OBJECT_0) {
            TerminateProcess(proc, 1);
            (void)WaitForSingleObject(proc, 500);
        }
        CloseHandle(proc);
    }
    return 0;
}

void ish_cli_stop(int32_t handle) {
    HANDLE proc = NULL, in_wr = NULL, out_rd = NULL, err_rd = NULL;
    AcquireSRWLockExclusive(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c) {
        proc = c->proc; in_wr = c->in_wr; out_rd = c->out_rd; err_rd = c->err_rd;
        memset(c, 0, sizeof *c);
    }
    ReleaseSRWLockExclusive(&g_cli_lock);
    cli_close_handle(&in_wr);
    cli_close_handle(&out_rd);
    cli_close_handle(&err_rd);
    if (!proc) return;
    if (WaitForSingleObject(proc, 0) == WAIT_OBJECT_0) {
        CloseHandle(proc);
        return;
    }
    HANDLE th = CreateThread(NULL, 0, cli_stop_thread, proc, 0, NULL);
    if (th) {
        CloseHandle(th);
        return;
    }
    TerminateProcess(proc, 1);
    CloseHandle(proc);
}

void ish_cli_stop_all(void) {
    IshCli snap[ISH_CLI_MAX];
    size_t n = 0;
    HANDLE job = NULL;
    AcquireSRWLockExclusive(&g_cli_lock);
    for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
        if (g_cli[i].active) {
            snap[n++] = g_cli[i];
            memset(&g_cli[i], 0, sizeof g_cli[i]);
        }
    }
    job = g_cli_job;
    g_cli_job = NULL;
    ReleaseSRWLockExclusive(&g_cli_lock);
    // Close every pipe first so all children observe EOF in parallel.
    for (size_t i = 0; i < n; i++) {
        cli_close_handle(&snap[i].in_wr);
        cli_close_handle(&snap[i].out_rd);
        cli_close_handle(&snap[i].err_rd);
    }
    for (int step = 0; step < 10; step++) {
        bool any = false;
        for (size_t i = 0; i < n; i++) {
            if (!snap[i].proc) continue;
            if (WaitForSingleObject(snap[i].proc, 0) == WAIT_OBJECT_0) {
                CloseHandle(snap[i].proc);
                snap[i].proc = NULL;
            } else {
                any = true;
            }
        }
        if (!any) break;
        Sleep(20);
    }
    for (size_t i = 0; i < n; i++) {
        if (!snap[i].proc) continue;
        TerminateProcess(snap[i].proc, 1);
        (void)WaitForSingleObject(snap[i].proc, 200);
        CloseHandle(snap[i].proc);
    }
    // Also terminate any child still in an async ish_cli_stop grace window
    // (and any descendant) before returning.
    if (job) {
        TerminateJobObject(job, 1);
        CloseHandle(job);
    }
}
