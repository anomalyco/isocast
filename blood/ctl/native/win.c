#define WIN32_LEAN_AND_MEAN
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0601
#endif
#include <windows.h>
#include <aclapi.h>
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
#include <limits.h>
#include <string.h>
#include <wchar.h>

#ifdef _MSC_VER
/* The standalone IR bootstrap does not carry package-specific libraries. */
#pragma comment(lib, "advapi32.lib")
#endif

static volatile LONG interrupted;

static BOOL WINAPI request_stop(DWORD event) {
    if (event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT) return FALSE;
    InterlockedExchange(&interrupted, 1);
    return TRUE;
}

int32_t ctl_record_signals(void) {
    return !SetConsoleCtrlHandler(request_stop, TRUE);
}

int32_t ctl_record_interrupted(void) {
    return InterlockedCompareExchange(&interrupted, 0, 0);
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

uint64_t ctl_pipe_fields(const char *src, size_t n, uint8_t *sid, size_t sid_cap,
                         uint8_t *folded, size_t cap) {
    WCHAR input[4096], absolute[4096], resolved[8192], *leaf = NULL;
    if (!wide(src, n, input, _countof(input))) return 0;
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
    HANDLE token;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } owner;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return 0;
    DWORD size;
    BOOL ok = GetTokenInformation(token, TokenUser, &owner, sizeof owner, &size);
    CloseHandle(token);
    if (!ok || !IsValidSid(owner.user.User.Sid)) return 0;
    DWORD bytes = GetLengthSid(owner.user.User.Sid);
    if (bytes > sid_cap) return 0;
    memcpy(sid, owner.user.User.Sid, bytes);
    memcpy(folded, upper, (size_t)units * 2);
    return ((uint64_t)bytes << 32) | ((uint64_t)units * 2);
}

/* Verify the endpoint owner and the live server process before sending bytes.
 * Hold the process handle until disconnect so its PID cannot be reused. */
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

static BOOL owned(HANDLE h, SE_OBJECT_TYPE type, PSID me) {
    PSECURITY_DESCRIPTOR descriptor = NULL;
    PSID owner = NULL;
    DWORD rc = GetSecurityInfo(h, type, OWNER_SECURITY_INFORMATION, &owner,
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

static HANDLE peer_process(HANDLE pipe, PSID me, DWORD *pid) {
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
    *pid = id;
    return h;
}

/* The synchronous ctl session has exactly one connection. Keep native
 * handles out of the 32-bit descriptor field and out of inherited stdio. */
static HANDLE channel = INVALID_HANDLE_VALUE;
static HANDLE pin;

int32_t ctl_pipe_open(const char *src, size_t n) {
    WCHAR path[256];
    if (channel != INVALID_HANDLE_VALUE || !wide(src, n, path, 256) || !pipe_name(path)) return -2;
    for (int attempt = 0; attempt < 2; ++attempt) {
        channel = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
        if (channel != INVALID_HANDLE_VALUE) break;
        DWORD error = GetLastError();
        if (error == ERROR_FILE_NOT_FOUND) return -1;
        if (error != ERROR_PIPE_BUSY || attempt || !WaitNamedPipeW(path, 1000)) return -2;
    }
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    DWORD pid;
    pin = me && owned(channel, SE_FILE_OBJECT, me) ? peer_process(channel, me, &pid) : NULL;
    if (!pin) {
        CloseHandle(channel);
        channel = INVALID_HANDLE_VALUE;
        return -2;
    }
    return 3;
}

void ctl_pipe_close(void) {
    if (channel != INVALID_HANDLE_VALUE) CloseHandle(channel);
    if (pin) CloseHandle(pin);
    channel = INVALID_HANDLE_VALUE;
    pin = NULL;
}

/* Never let an OVERLAPPED operation outlive its stack frame or Blood
 * buffer, including when completion races the cancellation. */
static int64_t transfer(void *buf, size_t len, DWORD timeout, bool send) {
    if (channel == INVALID_HANDLE_VALUE || len > MAXDWORD) return -1;
    OVERLAPPED op = {0};
    op.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!op.hEvent) return -1;
    DWORD count = 0;
    BOOL ok = send ? WriteFile(channel, buf, (DWORD)len, &count, &op)
                   : ReadFile(channel, buf, (DWORD)len, &count, &op);
    DWORD error = ok ? ERROR_SUCCESS : GetLastError();
    if (error == ERROR_IO_PENDING) {
        DWORD wait = WaitForSingleObject(op.hEvent, timeout ? timeout : INFINITE);
        if (wait != WAIT_OBJECT_0) CancelIoEx(channel, &op);
        ok = GetOverlappedResult(channel, &op, &count, TRUE);
        error = ok ? ERROR_SUCCESS : GetLastError();
        if (wait == WAIT_TIMEOUT && error == ERROR_OPERATION_ABORTED) error = ERROR_TIMEOUT;
    }
    CloseHandle(op.hEvent);
    if (!error) return count;
    if (!send && (error == ERROR_BROKEN_PIPE || error == ERROR_PIPE_NOT_CONNECTED)) return 0;
    return error == ERROR_TIMEOUT ? -2 : -1;
}

int64_t ctl_pipe_read(void *out, size_t cap, uint32_t ms) {
    return transfer(out, cap, ms, false);
}

int64_t ctl_pipe_write(const void *src, size_t len) {
    return transfer((void *)src, len, 45000, true);
}

/* The explicit file store must be local, owner-only and never open a
 * reparse target. Check the same handle that supplies the bytes. */
static int key_owner(PSID sid) {
    HANDLE token;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } owner;
    DWORD size;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return 0;
    BOOL ok = GetTokenInformation(token, TokenUser, &owner, sizeof owner, &size);
    CloseHandle(token);
    return ok && CopySid(SECURITY_MAX_SID_SIZE, sid, owner.user.User.Sid);
}

static bool local_drive(const WCHAR *path) {
    if (!disk_path(path)) return false;
    if (!wcsncmp(path, L"\\\\?\\", 4)) path += 4;
    WCHAR root[] = {path[0], ':', '\\', 0};
    UINT drive = GetDriveTypeW(root);
    return drive != DRIVE_REMOTE && drive != DRIVE_UNKNOWN && drive != DRIVE_NO_ROOT_DIR;
}

static HANDLE key_file(const char *src, size_t n, bool create) {
    WCHAR input[4096], path[4096];
    if (!wide(src, n, input, _countof(input))) return INVALID_HANDLE_VALUE;
    DWORD size = GetFullPathNameW(input, _countof(path), path, NULL);
    if (!size || size >= _countof(path) || !local_drive(path) || path[0] == '\\' ||
        wcschr(path + 2, ':')) return INVALID_HANDLE_VALUE;
    union { SID sid; BYTE bytes[SECURITY_MAX_SID_SIZE]; } user;
    union { ACL acl; BYTE bytes[sizeof(ACL) + sizeof(ACCESS_ALLOWED_ACE) + SECURITY_MAX_SID_SIZE]; } grants;
    SECURITY_DESCRIPTOR desc;
    SECURITY_ATTRIBUTES sa = { sizeof sa, &desc, FALSE };
    if (!key_owner(&user.sid) || !InitializeAcl(&grants.acl, sizeof grants, ACL_REVISION) ||
        !AddAccessAllowedAce(&grants.acl, ACL_REVISION, FILE_ALL_ACCESS, &user.sid) ||
        !InitializeSecurityDescriptor(&desc, SECURITY_DESCRIPTOR_REVISION) ||
        !SetSecurityDescriptorOwner(&desc, &user.sid, FALSE) ||
        !SetSecurityDescriptorDacl(&desc, TRUE, &grants.acl, FALSE) ||
        !SetSecurityDescriptorControl(&desc, SE_DACL_PROTECTED, SE_DACL_PROTECTED)) return INVALID_HANDLE_VALUE;
    HANDLE fd = CreateFileW(path, (create ? GENERIC_WRITE : GENERIC_READ) | READ_CONTROL,
                            0, &sa, create ? CREATE_NEW : OPEN_EXISTING,
                            FILE_FLAG_OPEN_REPARSE_POINT | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    if (fd == INVALID_HANDLE_VALUE) return !create && GetLastError() == ERROR_FILE_NOT_FOUND ? NULL : fd;
    BY_HANDLE_FILE_INFORMATION info;
    PSID owner = NULL;
    PACL acl = NULL;
    PSECURITY_DESCRIPTOR sd = NULL;
    void *ace = NULL;
    size = GetFinalPathNameByHandleW(fd, input, _countof(input), FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    bool ok = size && size < _countof(input) && local_drive(input) &&
        GetFileType(fd) == FILE_TYPE_DISK && GetFileInformationByHandle(fd, &info) &&
        !(info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) &&
        info.nNumberOfLinks == 1 && GetSecurityInfo(fd, SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION, &owner, NULL, &acl, NULL, &sd) == ERROR_SUCCESS &&
        owner && EqualSid(owner, &user.sid) && acl && acl->AceCount == 1 && GetAce(acl, 0, &ace) &&
        ((ACE_HEADER *)ace)->AceType == ACCESS_ALLOWED_ACE_TYPE &&
        EqualSid(&((ACCESS_ALLOWED_ACE *)ace)->SidStart, &user.sid);
    if (sd) LocalFree(sd);
    if (!ok) { CloseHandle(fd); return INVALID_HANDLE_VALUE; }
    return fd;
}

int32_t ctl_key_read(const char *src, size_t n, uint8_t *out, size_t cap) {
    HANDLE fd = key_file(src, n, false);
    if (!fd) return 0;
    if (fd == INVALID_HANDLE_VALUE) return -1;
    LARGE_INTEGER size;
    DWORD got = 0;
    bool ok = GetFileSizeEx(fd, &size) && size.QuadPart > 0 && (uint64_t)size.QuadPart < cap &&
              ReadFile(fd, out, (DWORD)size.QuadPart, &got, NULL) && got == size.QuadPart;
    CloseHandle(fd);
    return ok ? (int32_t)got : -1;
}

int32_t ctl_key_create(const char *src, size_t n, const uint8_t *data, size_t len) {
    HANDLE fd = key_file(src, n, true);
    if (fd == INVALID_HANDLE_VALUE) return -1;
    DWORD written = 0;
    bool ok = WriteFile(fd, data, (DWORD)len, &written, NULL) && written == len && FlushFileBuffers(fd);
    return CloseHandle(fd) && ok ? 0 : -1;
}
