#define WIN32_LEAN_AND_MEAN
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0601
#endif
#define PSAPI_VERSION 2
#include <windows.h>
#include <aclapi.h>
#include <psapi.h>
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#ifdef _MSC_VER
/* The standalone IR bootstrap does not carry package-specific libraries. */
#pragma comment(lib, "advapi32.lib")
#endif

typedef union {
    TOKEN_USER user;
    BYTE storage[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
} Identity;

static PSID token_user(HANDLE token, Identity *out) {
    DWORD bytes = 0;
    BOOL ok = GetTokenInformation(token, TokenUser, out, sizeof(*out), &bytes);
    CloseHandle(token);
    if (!ok || bytes < sizeof(TOKEN_USER) || bytes > sizeof(*out)) return NULL;
    PSID sid = out->user.User.Sid;
    uintptr_t off = (uintptr_t)sid - (uintptr_t)out;
    if (off < sizeof(TOKEN_USER) || off > bytes - offsetof(SID, SubAuthority) ||
        off % _Alignof(SID) != 0) return NULL;
    size_t len = offsetof(SID, SubAuthority) + ((SID *)sid)->SubAuthorityCount * sizeof(DWORD);
    if (len > bytes - off || !IsValidSid(sid) || GetLengthSid(sid) != len) return NULL;
    return sid;
}

static PSID process_user(HANDLE process, Identity *out) {
    HANDLE token;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return NULL;
    return token_user(token, out);
}

/* Match the daemon's DOS path canonicalization and invariant case mapping. */
static bool wide(const char *s, size_t n, WCHAR *dst, int cap) {
    if (!n || n > INT_MAX || memchr(s, 0, n)) return false;
    int k = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s, (int)n, dst, cap - 1);
    if (!k) return false;
    dst[k] = 0;
    return true;
}

static bool disk_path(const WCHAR *path) {
    if (!wcsncmp(path, L"\\\\?\\", 4)) path += 4;
    return ((path[0] >= 'A' && path[0] <= 'Z') || (path[0] >= 'a' && path[0] <= 'z')) &&
           path[1] == ':' && path[2] == '\\';
}

uint64_t mcp_pipe_fields(const char *src, size_t n, uint8_t *sid, size_t sid_cap,
                         uint8_t *folded, size_t cap) {
    WCHAR input[4096], absolute[4096], resolved[8192], *leaf = NULL;
    if (!wide(src, n, input, _countof(input))) return 0;
    /* Reject UNC and device paths before resolving or opening a parent.
     * A verbatim local drive (\\?\C:\...) is still a disk path. */
    if ((input[0] == '\\' || input[0] == '/') &&
        (input[1] == '\\' || input[1] == '/') && !disk_path(input)) return 0;
    DWORD count = GetFullPathNameW(input, _countof(absolute), absolute, &leaf);
    if (!count || count >= _countof(absolute) || !disk_path(absolute) || !leaf || !*leaf || wcschr(leaf, ':')) return 0;
    WCHAR filename[4096];
    memcpy(filename, leaf, (wcslen(leaf) + 1) * sizeof(WCHAR));
    *leaf = 0;
    if (leaf - absolute > 3 && leaf[-2] != ':') leaf[-1] = 0;
    HANDLE dir = CreateFileW(absolute, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (dir == INVALID_HANDLE_VALUE) {
        DWORD error = GetLastError();
        return error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND ? UINT64_MAX : 0;
    }
    count = GetFinalPathNameByHandleW(dir, resolved, _countof(resolved), FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(dir);
    if (!count || count >= _countof(resolved) || !disk_path(resolved) ||
        count + 1 + wcslen(filename) >= _countof(resolved)) return 0;
    if (resolved[count - 1] != '\\') resolved[count++] = '\\';
    size_t len = wcslen(filename);
    memcpy(resolved + count, filename, len * sizeof(WCHAR));
    WCHAR upper[16384];
    int units = LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_UPPERCASE, resolved, (int)(count + len),
                              upper, _countof(upper), NULL, NULL, 0);
    if (!units || (size_t)units * 2 > cap) return 0;
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    if (!me) return 0;
    DWORD bytes = GetLengthSid(me);
    if (bytes > sid_cap) return 0;
    memcpy(sid, me, bytes);
    memcpy(folded, upper, (size_t)units * 2);
    return ((uint64_t)bytes << 32) | ((uint64_t)units * 2);
}

static BOOL owned(HANDLE h, PSID me) {
    PSECURITY_DESCRIPTOR descriptor = NULL;
    PSID owner = NULL;
    DWORD rc = GetSecurityInfo(h, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &owner,
                               NULL, NULL, NULL, &descriptor);
    BOOL ok = rc == ERROR_SUCCESS && owner && IsValidSid(owner) && EqualSid(me, owner);
    if (descriptor) LocalFree(descriptor);
    return ok;
}

/* Accept only a local, single-component pipe path. This check also protects
 * direct C callers from accidentally dialing a remote UNC endpoint. */
static BOOL pipe_name(const WCHAR *path) {
    if (!path || _wcsnicmp(path, L"\\\\.\\pipe\\", 9)) return FALSE;
    const WCHAR *s = path + 9;
    if (!*s || !wcscmp(s, L".") || !wcscmp(s, L"..")) return FALSE;
    for (; *s; ++s) {
        WCHAR c = *s;
        if (s - path >= 255 || !((c >= L'a' && c <= L'z') || (c >= L'A' && c <= L'Z') ||
            (c >= L'0' && c <= L'9') || c == L'_' || c == L'-' || c == L'.')) return FALSE;
    }
    return TRUE;
}

/* Pin the live server until disconnect. Recheck the pipe PID after the
 * token check, so a change of server during authentication fails closed. */
static HANDLE peer_process(HANDLE pipe, PSID me) {
    ULONG id, again;
    if (!(GetNamedPipeServerProcessId(pipe, &id)))
        return NULL;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, id);
    if (!h) return NULL;
    Identity peer;
    PSID sid = process_user(h, &peer);
    if (!sid || !EqualSid(me, sid) || WaitForSingleObject(h, 0) != WAIT_TIMEOUT ||
        !(GetNamedPipeServerProcessId(pipe, &again)) ||
        again != id) {
        CloseHandle(h);
        return NULL;
    }
    return h;
}

/* Slot 0 is the synchronous single-connection MCP channel; slots 1..23 support
 * concurrent broker calls and watch streams during `run`. */
#define MCP_MAX_PIPES 24

typedef struct {
    HANDLE channel;
    HANDLE pin;
} PipeSlot;

static PipeSlot pipe_slots[MCP_MAX_PIPES];
static bool pipe_slots_init = false;

static void ensure_slots(void) {
    if (!pipe_slots_init) {
        for (int i = 0; i < MCP_MAX_PIPES; ++i) {
            pipe_slots[i].channel = INVALID_HANDLE_VALUE;
            pipe_slots[i].pin = NULL;
        }
        pipe_slots_init = true;
    }
}

static int32_t open_slot_into(PipeSlot *slot, const char *src, size_t n) {
    WCHAR path[256];
    if (slot->channel != INVALID_HANDLE_VALUE || !wide(src, n, path, 256) || !pipe_name(path)) return -2;
    for (int attempt = 0; attempt < 2; ++attempt) {
        slot->channel = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
        if (slot->channel != INVALID_HANDLE_VALUE) break;
        DWORD error = GetLastError();
        if (error == ERROR_FILE_NOT_FOUND) return -1;
        if (error != ERROR_PIPE_BUSY || attempt || !WaitNamedPipeW(path, 1000)) return -2;
    }
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    slot->pin = me && owned(slot->channel, me) ? peer_process(slot->channel, me) : NULL;
    if (!slot->pin) {
        CloseHandle(slot->channel);
        slot->channel = INVALID_HANDLE_VALUE;
        return -2;
    }
    return 0;
}

static void close_slot_ptr(PipeSlot *slot) {
    if (slot->channel != INVALID_HANDLE_VALUE) CloseHandle(slot->channel);
    if (slot->pin) CloseHandle(slot->pin);
    slot->channel = INVALID_HANDLE_VALUE;
    slot->pin = NULL;
}

/* Never let an OVERLAPPED operation outlive its stack frame or Blood
 * buffer, including when completion races the cancellation. */
static int64_t transfer_slot(PipeSlot *slot, void *buf, size_t len, DWORD timeout, bool send) {
    if (slot->channel == INVALID_HANDLE_VALUE || !slot->pin || len > MAXDWORD) return -1;
    OVERLAPPED op = {0};
    op.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!op.hEvent) return -1;
    DWORD count = 0;
    BOOL ok = send ? WriteFile(slot->channel, buf, (DWORD)len, &count, &op)
                   : ReadFile(slot->channel, buf, (DWORD)len, &count, &op);
    DWORD error = ok ? ERROR_SUCCESS : GetLastError();
    if (error == ERROR_IO_PENDING) {
        DWORD wait = WaitForSingleObject(op.hEvent, timeout ? timeout : INFINITE);
        if (wait != WAIT_OBJECT_0) CancelIoEx(slot->channel, &op);
        ok = GetOverlappedResult(slot->channel, &op, &count, TRUE);
        error = ok ? ERROR_SUCCESS : GetLastError();
        if (wait == WAIT_TIMEOUT && error == ERROR_OPERATION_ABORTED) error = ERROR_TIMEOUT;
    }
    CloseHandle(op.hEvent);
    if (!error) return count;
    if (!send && (error == ERROR_BROKEN_PIPE || error == ERROR_PIPE_NOT_CONNECTED)) return 0;
    return error == ERROR_TIMEOUT ? -2 : -1;
}

int32_t mcp_pipe_open(const char *src, size_t n) {
    ensure_slots();
    return open_slot_into(&pipe_slots[0], src, n);
}

void mcp_pipe_close(void) {
    ensure_slots();
    close_slot_ptr(&pipe_slots[0]);
}

int64_t mcp_pipe_read(void *out, size_t cap) {
    ensure_slots();
    return transfer_slot(&pipe_slots[0], out, cap, 0, false);
}
int64_t mcp_pipe_read_ms(void *out, size_t cap, uint32_t ms) {
    ensure_slots();
    return transfer_slot(&pipe_slots[0], out, cap, ms, false);
}

static WCHAR *mcp_build_env_w(const WCHAR *override_sock) {
    LPWCH raw = GetEnvironmentStringsW();
    if (!raw) return NULL;
    size_t extra = override_sock ? (15u + wcslen(override_sock) + 1u) : 0u;
    size_t total = 1u + extra;
    for (const WCHAR *p = raw; *p; p += wcslen(p) + 1u) {
        if (_wcsnicmp(p, L"ISOCAST_BOOTSTRAP_LOG=", 22) == 0) continue;
        if (override_sock && _wcsnicmp(p, L"ISOCAST_SOCKET=", 15) == 0) continue;
        total += wcslen(p) + 1u;
    }
    WCHAR *block = (WCHAR *)malloc(total * sizeof(WCHAR));
    if (!block) { FreeEnvironmentStringsW(raw); return NULL; }
    WCHAR *dst = block;
    for (const WCHAR *p = raw; *p; p += wcslen(p) + 1u) {
        size_t len = wcslen(p) + 1u;
        if (_wcsnicmp(p, L"ISOCAST_BOOTSTRAP_LOG=", 22) == 0) continue;
        if (override_sock && _wcsnicmp(p, L"ISOCAST_SOCKET=", 15) == 0) continue;
        memcpy(dst, p, len * sizeof(WCHAR));
        dst += len;
    }
    FreeEnvironmentStringsW(raw);
    if (override_sock) {
        memcpy(dst, L"ISOCAST_SOCKET=", 15u * sizeof(WCHAR));
        dst += 15u;
        size_t slen = wcslen(override_sock) + 1u;
        memcpy(dst, override_sock, slen * sizeof(WCHAR));
        dst += slen;
    }
    *dst = 0;
    return block;
}

/* Detached daemon launch breaking away from any caller job object and
 * restricting handle inheritance to NUL so MCP stdio pipes never leak. */
int32_t mcp_spawn_daemon(const char *exe, size_t exe_len, const char *sock, size_t sock_len, int32_t explicit_socket) {
    WCHAR program[4096], command[4104], sock_w[4096];
    if (!wide(exe, exe_len, program, _countof(program)) || wcschr(program, L'"')) return -1;
    const WCHAR *override_sock = NULL;
    if (explicit_socket) {
        if (!wide(sock, sock_len, sock_w, _countof(sock_w))) return -1;
        override_sock = sock_w;
    }
    size_t plen = wcslen(program);
    if (plen + 3u > _countof(command)) return -1;
    command[0] = L'"';
    memcpy(command + 1, program, plen * sizeof(WCHAR));
    command[plen + 1] = L'"';
    command[plen + 2] = 0;

    HANDLE nul = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE,
                             FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    if (nul == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        return (int32_t)(err ? (err & 0x7fffffffu) : 1u);
    }
    HANDLE nul_inh = NULL;
    BOOL dup_ok = DuplicateHandle(GetCurrentProcess(), nul, GetCurrentProcess(),
                                  &nul_inh, 0, TRUE, DUPLICATE_SAME_ACCESS);
    DWORD dup_err = dup_ok ? 0u : GetLastError();
    CloseHandle(nul);
    if (!dup_ok || !nul_inh) return (int32_t)(dup_err ? (dup_err & 0x7fffffffu) : 1u);

    SIZE_T attr_size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    LPPROC_THREAD_ATTRIBUTE_LIST attrs = attr_size ? (LPPROC_THREAD_ATTRIBUTE_LIST)malloc(attr_size) : NULL;
    bool attr_ok = attrs && InitializeProcThreadAttributeList(attrs, 1, 0, &attr_size) &&
                   UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                             &nul_inh, sizeof nul_inh, NULL, NULL);
    DWORD err = attr_ok ? 0u : GetLastError();
    WCHAR *env = attr_ok ? mcp_build_env_w(override_sock) : NULL;
    if (attr_ok && !env) err = GetLastError();
    int32_t rc = -1;
    if (attr_ok && env) {
        STARTUPINFOEXW si;
        memset(&si, 0, sizeof si);
        si.StartupInfo.cb = sizeof si;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = nul_inh;
        si.StartupInfo.hStdOutput = nul_inh;
        si.StartupInfo.hStdError = nul_inh;
        si.lpAttributeList = attrs;
        PROCESS_INFORMATION pi;
        memset(&pi, 0, sizeof pi);
        if (CreateProcessW(program, command, NULL, NULL, TRUE,
                           CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB |
                               CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                           env, NULL, &si.StartupInfo, &pi)) {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            rc = 0;
        } else {
            err = GetLastError();
        }
    }
    if (rc != 0) rc = (int32_t)(err ? (err & 0x7fffffffu) : 1u);
    if (env) free(env);
    if (attrs) {
        if (attr_ok) DeleteProcThreadAttributeList(attrs);
        free(attrs);
    }
    CloseHandle(nul_inh);
    return rc;
}

int64_t mcp_pipe_write(const void *src, size_t len) {
    ensure_slots();
    return transfer_slot(&pipe_slots[0], (void *)src, len, 45000, true);
}

int32_t mcp_pipe_open_slot(const char *src, size_t n) {
    ensure_slots();
    int free_idx = -1;
    for (int i = 1; i < MCP_MAX_PIPES; ++i) {
        if (pipe_slots[i].channel == INVALID_HANDLE_VALUE) {
            free_idx = i;
            break;
        }
    }
    if (free_idx < 0) return -2;
    int32_t rc = open_slot_into(&pipe_slots[free_idx], src, n);
    if (rc < 0) return rc;
    return free_idx;
}

void mcp_pipe_close_slot(int32_t idx) {
    ensure_slots();
    if (idx >= 1 && idx < MCP_MAX_PIPES) {
        close_slot_ptr(&pipe_slots[idx]);
    }
}

int64_t mcp_pipe_write_slot(int32_t idx, const void *src, size_t len, uint32_t timeout_ms) {
    ensure_slots();
    if (idx < 1 || idx >= MCP_MAX_PIPES) return -1;
    DWORD tmo = timeout_ms == 0 ? 50 : (DWORD)timeout_ms;
    return transfer_slot(&pipe_slots[idx], (void *)src, len, tmo, true);
}

/* When timeout_ms == 0, checks PeekNamedPipe first and returns -3 (WOULD_BLOCK)
 * immediately if no bytes are queued, enabling non-blocking multi-slot polling
 * across concurrent RPC and watch streams. */
int64_t mcp_pipe_read_slot(int32_t idx, void *out, size_t cap, uint32_t timeout_ms) {
    ensure_slots();
    if (idx < 1 || idx >= MCP_MAX_PIPES) return -1;
    PipeSlot *slot = &pipe_slots[idx];
    if (slot->channel == INVALID_HANDLE_VALUE || !slot->pin || cap == 0) return -1;
    if (timeout_ms == 0) {
        DWORD avail = 0;
        if (!PeekNamedPipe(slot->channel, NULL, 0, NULL, &avail, NULL)) {
            DWORD err = GetLastError();
            if (err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED) return 0;
            return -1;
        }
        if (avail == 0) return -3;
        size_t want = cap < (size_t)avail ? cap : (size_t)avail;
        return transfer_slot(slot, out, want, 50, false);
    }
    return transfer_slot(slot, out, cap, (DWORD)timeout_ms, false);
}

int32_t mcp_stdin_poll(void) {
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (h == INVALID_HANDLE_VALUE || h == NULL) return 0;
    DWORD ftype = GetFileType(h);
    if (ftype == FILE_TYPE_PIPE) {
        DWORD avail = 0;
        if (!PeekNamedPipe(h, NULL, 0, NULL, &avail, NULL)) {
            DWORD err = GetLastError();
            /* Only treat explicit pipe EOF as immediately readable so an
             * unrelated PeekNamedPipe error can never park in a blocking read. */
            if (err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED) return 1;
            return 0;
        }
        return avail > 0 ? 1 : 0;
    }
    if (ftype == FILE_TYPE_DISK) {
        return 1;
    }
    /* Never treat console input events as readable: mouse/focus/key-up events
     * signal the handle while ReadFile still blocks waiting for a full line. */
    return 0;
}

int32_t mcp_stdout_broken(void) {
    return 0;
}

uint64_t mcp_proc_rss_bytes(uint32_t pid) {
    if (pid == 0) return 0;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, FALSE, (DWORD)pid);
    if (!h) {
        h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, (DWORD)pid);
    }
    if (!h) return 0;
    PROCESS_MEMORY_COUNTERS_EX pmc;
    memset(&pmc, 0, sizeof(pmc));
    pmc.cb = sizeof(pmc);
    BOOL ok = K32GetProcessMemoryInfo(h, (PROCESS_MEMORY_COUNTERS *)&pmc, sizeof(pmc));
    CloseHandle(h);
    if (!ok) return 0;
    uint64_t ws = (uint64_t)pmc.WorkingSetSize;
    uint64_t priv = (uint64_t)pmc.PrivateUsage;
    return ws > priv ? ws : priv;
}