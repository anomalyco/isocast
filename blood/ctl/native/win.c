#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0601
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#include <mswsock.h>
#include <iphlpapi.h>
#include <windows.h>
#include <aclapi.h>
#include <d3d11_1.h>
#include <dxgi1_2.h>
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
#pragma comment(lib, "ws2_32.lib")
#pragma comment(lib, "iphlpapi.lib")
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

/* Small table of authenticated local control pipes (supports a second short
 * connection such as `frames --shared --touch` alongside an active stream). */
enum { CTL_PIPE_SLOTS = 4, CTL_PIPE_FD_BASE = 3 };

typedef struct {
    HANDLE handle;
    HANDLE pin;
    DWORD pid;
} PipeSlot;

static PipeSlot g_pipes[CTL_PIPE_SLOTS];

static HANDLE pipe_handle(int32_t fd) {
    if (fd < CTL_PIPE_FD_BASE || fd >= CTL_PIPE_FD_BASE + CTL_PIPE_SLOTS) return INVALID_HANDLE_VALUE;
    HANDLE h = g_pipes[fd - CTL_PIPE_FD_BASE].handle;
    return h ? h : INVALID_HANDLE_VALUE;
}

static DWORD active_daemon_pid(void) {
    for (int i = 0; i < CTL_PIPE_SLOTS; ++i) {
        if (g_pipes[i].handle && g_pipes[i].handle != INVALID_HANDLE_VALUE && g_pipes[i].pid) {
            return g_pipes[i].pid;
        }
    }
    return 0;
}

int32_t ctl_pipe_open(const char *src, size_t n) {
    WCHAR path[256];
    if (!wide(src, n, path, 256) || !pipe_name(path)) return -2;
    int slot = -1;
    for (int i = 0; i < CTL_PIPE_SLOTS; ++i) {
        if (!g_pipes[i].handle || g_pipes[i].handle == INVALID_HANDLE_VALUE) {
            slot = i;
            break;
        }
    }
    if (slot < 0) return -2;
    HANDLE h = INVALID_HANDLE_VALUE;
    ULONGLONG deadline = GetTickCount64() + 5000u;
    for (;;) {
        h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
        if (h != INVALID_HANDLE_VALUE) break;
        DWORD error = GetLastError();
        if (error == ERROR_FILE_NOT_FOUND) return -1;
        if (error != ERROR_PIPE_BUSY) return -2;
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) return -2;
        DWORD wait = (DWORD)(deadline - now);
        if (wait > 250u) wait = 250u;
        if (!WaitNamedPipeW(path, wait) && GetLastError() == ERROR_FILE_NOT_FOUND) return -1;
    }
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    DWORD pid = 0;
    HANDLE pin = me && owned(h, SE_FILE_OBJECT, me) ? peer_process(h, me, &pid) : NULL;
    if (!pin) {
        CloseHandle(h);
        return -2;
    }
    g_pipes[slot].handle = h;
    g_pipes[slot].pin = pin;
    g_pipes[slot].pid = pid;
    return CTL_PIPE_FD_BASE + slot;
}

void ctl_pipe_close(int32_t fd) {
    if (fd < CTL_PIPE_FD_BASE || fd >= CTL_PIPE_FD_BASE + CTL_PIPE_SLOTS) return;
    PipeSlot *s = &g_pipes[fd - CTL_PIPE_FD_BASE];
    if (s->handle && s->handle != INVALID_HANDLE_VALUE) CloseHandle(s->handle);
    if (s->pin) CloseHandle(s->pin);
    s->handle = NULL;
    s->pin = NULL;
    s->pid = 0;
}

/* Never let an OVERLAPPED operation outlive its stack frame or Blood
 * buffer, including when completion races the cancellation. */
static int64_t transfer_handle(HANDLE h, void *buf, size_t len, DWORD timeout, bool send) {
    if (!h || h == INVALID_HANDLE_VALUE || len > MAXDWORD) return -1;
    OVERLAPPED op = {0};
    op.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!op.hEvent) return -1;
    DWORD count = 0;
    BOOL ok = send ? WriteFile(h, buf, (DWORD)len, &count, &op)
                   : ReadFile(h, buf, (DWORD)len, &count, &op);
    DWORD error = ok ? ERROR_SUCCESS : GetLastError();
    if (error == ERROR_IO_PENDING) {
        DWORD wait = WaitForSingleObject(op.hEvent, timeout ? timeout : INFINITE);
        if (wait != WAIT_OBJECT_0) CancelIoEx(h, &op);
        ok = GetOverlappedResult(h, &op, &count, TRUE);
        error = ok ? ERROR_SUCCESS : GetLastError();
        if (wait == WAIT_TIMEOUT && error == ERROR_OPERATION_ABORTED) error = ERROR_TIMEOUT;
    }
    CloseHandle(op.hEvent);
    if (!error) return count;
    if (!send && (error == ERROR_BROKEN_PIPE || error == ERROR_PIPE_NOT_CONNECTED)) return 0;
    return error == ERROR_TIMEOUT ? -2 : -1;
}

int64_t ctl_pipe_read(int32_t fd, void *out, size_t cap, uint32_t ms) {
    return transfer_handle(pipe_handle(fd), out, cap, ms, false);
}

int64_t ctl_pipe_write(int32_t fd, const void *src, size_t len) {
    return transfer_handle(pipe_handle(fd), (void *)src, len, 45000, true);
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

static bool write_handle_bytes(HANDLE h, const uint8_t *data, size_t len) {
    while (len) {
        DWORD chunk = len > 0x40000000u ? 0x40000000u : (DWORD)len;
        DWORD written = 0;
        if (!WriteFile(h, data, chunk, &written, NULL) || written == 0) return false;
        data += written;
        len -= written;
    }
    return true;
}

static bool is_name_surrogate_handle(HANDLE h) {
    FILE_ATTRIBUTE_TAG_INFO tag_info;
    if (!GetFileInformationByHandleEx(h, FileAttributeTagInfo, &tag_info, (DWORD)sizeof(tag_info))) {
        return true;
    }
    return (tag_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 &&
           IsReparseTagNameSurrogate(tag_info.ReparseTag);
}

static int check_existing_win_target(const WCHAR *path) {
    HANDLE h = CreateFileW(path, FILE_READ_ATTRIBUTES,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                           OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        return (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND) ? 0 : -1;
    }
    BY_HANDLE_FILE_INFORMATION info;
    int rc = 0;
    if (GetFileType(h) != FILE_TYPE_DISK || !GetFileInformationByHandle(h, &info) ||
        (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
        ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(h))) {
        rc = -3;
    }
    CloseHandle(h);
    return rc;
}

int32_t ctl_file_write(const char *src, size_t n, const uint8_t *data, size_t len, int32_t create_new) {
    WCHAR path[4096];
    if (!wide(src, n, path, _countof(path))) return -1;
    if (create_new) {
        HANDLE h = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_NEW,
                               FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
        if (h == INVALID_HANDLE_VALUE) {
            DWORD err = GetLastError();
            if (err == ERROR_FILE_EXISTS || err == ERROR_ALREADY_EXISTS) return -2;
            return -1;
        }
        BY_HANDLE_FILE_INFORMATION info;
        if (GetFileType(h) != FILE_TYPE_DISK || !GetFileInformationByHandle(h, &info) ||
            (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
            ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(h))) {
            CloseHandle(h);
            DeleteFileW(path);
            return -3;
        }
        bool ok = write_handle_bytes(h, data, len);
        if (!CloseHandle(h)) ok = false;
        if (!ok) { DeleteFileW(path); return -1; }
        return 0;
    }
    int target_ok = check_existing_win_target(path);
    if (target_ok != 0) return target_ok;
    size_t plen = wcslen(path);
    size_t dir_len = 0;
    for (size_t i = plen; i > 0; --i) {
        if (path[i - 1] == L'\\' || path[i - 1] == L'/') { dir_len = i; break; }
    }
    static LONG seq = 0;
    WCHAR tmp[4096];
    HANDLE h = INVALID_HANDLE_VALUE;
    static const WCHAR whex[] = L"0123456789abcdef";
    for (uint64_t attempt = 0; attempt < 32 && dir_len + 36u < _countof(tmp); ++attempt) {
        uint64_t tag = ((uint64_t)GetCurrentProcessId() << 32) ^
                       (uint64_t)(ULONG)InterlockedIncrement(&seq) ^ (attempt << 16);
        memcpy(tmp, path, dir_len * sizeof(WCHAR));
        tmp[dir_len + 0] = L'.'; tmp[dir_len + 1] = L'i'; tmp[dir_len + 2] = L's';
        tmp[dir_len + 3] = L'o'; tmp[dir_len + 4] = L'-';
        for (int i = 15; i >= 0; --i) { tmp[dir_len + 5 + i] = whex[tag & 15u]; tag >>= 4; }
        tmp[dir_len + 21] = L'.'; tmp[dir_len + 22] = L't'; tmp[dir_len + 23] = L'm';
        tmp[dir_len + 24] = L'p'; tmp[dir_len + 25] = 0;
        h = CreateFileW(tmp, GENERIC_WRITE, 0, NULL, CREATE_NEW,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
        if (h != INVALID_HANDLE_VALUE) break;
        DWORD err = GetLastError();
        if (err != ERROR_FILE_EXISTS && err != ERROR_ALREADY_EXISTS) break;
    }
    if (h == INVALID_HANDLE_VALUE) return -1;
    bool ok = write_handle_bytes(h, data, len);
    if (!CloseHandle(h)) ok = false;
    if (!ok) { DeleteFileW(tmp); return -1; }
    target_ok = check_existing_win_target(path);
    if (target_ok != 0) { DeleteFileW(tmp); return target_ok; }
    if (!MoveFileExW(tmp, path, MOVEFILE_REPLACE_EXISTING)) {
        DeleteFileW(tmp);
        return -1;
    }
    return 0;
}

int32_t ctl_local_v4_nets(uint8_t *out, size_t cap) {
    if (!out || cap < 5u) return 0;
    ULONG size = 15000;
    const ULONG flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    HANDLE heap = GetProcessHeap();
    for (int attempt = 0; attempt < 3 && size && size <= 1024u * 1024u; ++attempt) {
        IP_ADAPTER_ADDRESSES *head = (IP_ADAPTER_ADDRESSES *)HeapAlloc(heap, 0, size);
        if (!head) return 0;
        ULONG rc = GetAdaptersAddresses(AF_INET, flags, NULL, head, &size);
        if (rc == ERROR_BUFFER_OVERFLOW) { HeapFree(heap, 0, head); continue; }
        if (rc != NO_ERROR) { HeapFree(heap, 0, head); return 0; }
        size_t max_rows = cap / 5u;
        size_t count = 0;
        for (const IP_ADAPTER_ADDRESSES *p = head; p && count < max_rows; p = p->Next) {
            if (p->OperStatus != IfOperStatusUp) continue;
            for (const IP_ADAPTER_UNICAST_ADDRESS *a = p->FirstUnicastAddress; a && count < max_rows; a = a->Next) {
                const SOCKADDR *addr = a->Address.lpSockaddr;
                int alen = a->Address.iSockaddrLength;
                if (!addr || alen < (int)sizeof(SOCKADDR_IN) || addr->sa_family != AF_INET) continue;
                if (!a->OnLinkPrefixLength || a->OnLinkPrefixLength > 32) continue;
                memcpy(out + count * 5u, &((const SOCKADDR_IN *)addr)->sin_addr, 4u);
                out[count * 5u + 4u] = a->OnLinkPrefixLength;
                ++count;
            }
        }
        HeapFree(heap, 0, head);
        return (int32_t)count;
    }
    return 0;
}

int32_t ctl_mdns_enable_ttl(int32_t fd) {
    DWORD one = 1;
    SOCKET sock = (SOCKET)(uintptr_t)(uint32_t)fd;
    return setsockopt(sock, IPPROTO_IP, IP_RECVTTL, (const char *)&one, (int)sizeof(one)) == 0 ? 0 : -1;
}

int64_t ctl_mdns_recv(int32_t fd, uint8_t *buf, size_t cap, uint8_t *meta, size_t meta_cap) {
    if (!buf || !cap || !meta || meta_cap < 8u) return -2;
    SOCKET sock = (SOCKET)(uintptr_t)(uint32_t)fd;
    memset(meta, 0, 8u);
    LPFN_WSARECVMSG fn = NULL;
    GUID guid = WSAID_WSARECVMSG;
    DWORD bytes = 0;
    if (WSAIoctl(sock, SIO_GET_EXTENSION_FUNCTION_POINTER, &guid, (DWORD)sizeof(guid),
                 &fn, (DWORD)sizeof(fn), &bytes, NULL, NULL) == 0 && fn != NULL) {
        struct sockaddr_in src;
        memset(&src, 0, sizeof(src));
        WSABUF iov;
        iov.buf = (CHAR *)buf;
        iov.len = cap > 0x7fffffffu ? 0x7fffffffu : (ULONG)cap;
        char ctrl[128];
        memset(ctrl, 0, sizeof(ctrl));
        WSAMSG msg;
        memset(&msg, 0, sizeof(msg));
        msg.name = (LPSOCKADDR)&src;
        msg.namelen = (INT)sizeof(src);
        msg.lpBuffers = &iov;
        msg.dwBufferCount = 1;
        msg.Control.buf = ctrl;
        msg.Control.len = (ULONG)sizeof(ctrl);
        DWORD got = 0;
        if (fn(sock, &msg, &got, NULL, NULL) != 0) {
            int err = WSAGetLastError();
            if (err == WSAEWOULDBLOCK || err == WSAEINTR || err == WSAEMSGSIZE || err == WSAECONNRESET) return -1;
            return -2;
        }
        if ((size_t)msg.namelen >= sizeof(struct sockaddr_in) && src.sin_family == AF_INET) {
            memcpy(meta, &src.sin_addr, 4u);
            uint16_t port = ntohs(src.sin_port);
            meta[4] = (uint8_t)(port >> 8);
            meta[5] = (uint8_t)(port & 0xffu);
        }
        for (WSACMSGHDR *c = WSA_CMSG_FIRSTHDR(&msg); c != NULL; c = WSA_CMSG_NXTHDR(&msg, c)) {
            if (c->cmsg_level == IPPROTO_IP && c->cmsg_type == IP_TTL &&
                (size_t)c->cmsg_len >= (size_t)WSA_CMSG_LEN(sizeof(INT))) {
                INT v = 0;
                memcpy(&v, WSA_CMSG_DATA(c), sizeof(v));
                if (v >= 0 && v <= 255) { meta[6] = 1; meta[7] = (uint8_t)v; }
            }
        }
        return (int64_t)got;
    }
    struct sockaddr_in src;
    int srclen = (int)sizeof(src);
    memset(&src, 0, sizeof(src));
    int got = recvfrom(sock, (char *)buf, cap > 0x7fffffffu ? 0x7fffffff : (int)cap, 0,
                       (struct sockaddr *)&src, &srclen);
    if (got < 0) {
        int err = WSAGetLastError();
        if (err == WSAEWOULDBLOCK || err == WSAEINTR || err == WSAEMSGSIZE || err == WSAECONNRESET) return -1;
        return -2;
    }
    if ((size_t)srclen >= sizeof(struct sockaddr_in) && src.sin_family == AF_INET) {
        memcpy(meta, &src.sin_addr, 4u);
        uint16_t port = ntohs(src.sin_port);
        meta[4] = (uint8_t)(port >> 8);
        meta[5] = (uint8_t)(port & 0xffu);
    }
    return (int64_t)got;
}

/* Pre-check an invitation export destination before opening a pairing window.
 * Returns 0 if creatable on a local drive, -1 if existing/symlink, -2 if parent
 * directory is missing, -3 if path or drive is invalid/network. */
int32_t ctl_key_dest_ok(const char *src, size_t n) {
    WCHAR input[4096], path[4096], *leaf = NULL;
    if (!wide(src, n, input, _countof(input))) return -3;
    DWORD size = GetFullPathNameW(input, _countof(path), path, &leaf);
    if (!size || size >= _countof(path) || !local_drive(path) || path[0] == '\\' ||
        wcschr(path + 2, ':') || !leaf || !*leaf) return -3;
    DWORD attrs = GetFileAttributesW(path);
    if (attrs != INVALID_FILE_ATTRIBUTES) return -1;
    DWORD err = GetLastError();
    if (err != ERROR_FILE_NOT_FOUND) {
        return err == ERROR_PATH_NOT_FOUND ? -2 : -1;
    }
    *leaf = 0;
    if (leaf - path > 3 && leaf[-2] != ':') leaf[-1] = 0;
    DWORD dir_attrs = GetFileAttributesW(path);
    if (dir_attrs == INVALID_FILE_ATTRIBUTES || !(dir_attrs & FILE_ATTRIBUTE_DIRECTORY)) return -2;
    return 0;
}

/* Native `frames --shared` ring reader on Windows matching
 * `blood/apps/isocastd-win/native/ring.c` (Kind 1 keyed DXGI BGRA/RGBA texture
 * and Kind 2 read-only BGRA section). Loads d3d11.dll and dxgi.dll lazily so
 * ordinary CLI commands carry zero extra link or startup cost. */
enum {
    CTL_RING_SLOTS = 8,
    CTL_RING_MAX_SIDE = 8192,
    CTL_RING_TEXTURE = 1,
    CTL_RING_SECTION = 2,
};

typedef struct {
    uint32_t count;
    uint32_t kind;
    uint64_t luid;
    uint64_t handles[CTL_RING_SLOTS];
} CtlWinRingReply;

_Static_assert(sizeof(CtlWinRingReply) == 80, "Windows ring reply ABI");

static const GUID CTL_IID_IDXGIFactory1 =
    {0x770aae78, 0xf26f, 0x4dba, {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}};
static const GUID CTL_IID_IDXGIDevice =
    {0x54ec77fa, 0x1377, 0x44e6, {0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c}};
static const GUID CTL_IID_ID3D11Device1 =
    {0xa04bfb29, 0x08ef, 0x43d6, {0xa4, 0x9c, 0xa9, 0xbd, 0xbd, 0xcb, 0xe6, 0x86}};
static const GUID CTL_IID_ID3D11Texture2D =
    {0x6f15aaf2, 0xd208, 0x4e89, {0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c}};
static const GUID CTL_IID_IDXGIKeyedMutex =
    {0x9d8e1289, 0xd7b3, 0x465f, {0x81, 0x26, 0x25, 0x0e, 0x34, 0x9a, 0xf8, 0x5d}};

typedef HRESULT (WINAPI *fn_create_dxgi_factory1)(REFIID, void **);
typedef HRESULT (WINAPI *fn_d3d11_create_device)(
    IDXGIAdapter *, D3D_DRIVER_TYPE, HMODULE, UINT,
    const D3D_FEATURE_LEVEL *, UINT, UINT,
    ID3D11Device **, D3D_FEATURE_LEVEL *, ID3D11DeviceContext **);

static struct {
    bool tried;
    ID3D11Device *dev;
    ID3D11Device1 *dev1;
    ID3D11DeviceContext *ctx;
    uint64_t luid;
} g_d3d;

typedef struct {
    ID3D11Texture2D *tex;
    IDXGIKeyedMutex *key;
    uint8_t *section;
    size_t section_bytes;
} CtlWinRingSlot;

static CtlWinRingSlot g_ring[CTL_RING_SLOTS];
static ID3D11Texture2D *g_ring_staging;
static uint32_t g_ring_count;
static uint32_t g_ring_kind;
static uint32_t g_ring_w;
static uint32_t g_ring_h;
static uint32_t g_ring_bgra;
static DXGI_FORMAT g_ring_fmt;

static void ensure_d3d(void) {
    if (g_d3d.tried) return;
    g_d3d.tried = true;
    HMODULE dxgi_mod = LoadLibraryExW(L"dxgi.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    HMODULE d3d_mod = LoadLibraryExW(L"d3d11.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!dxgi_mod || !d3d_mod) return;
    fn_create_dxgi_factory1 create_factory = NULL;
    fn_d3d11_create_device create_device = NULL;
    FARPROC p1 = GetProcAddress(dxgi_mod, "CreateDXGIFactory1");
    FARPROC p2 = GetProcAddress(d3d_mod, "D3D11CreateDevice");
    if (!p1 || !p2) return;
    memcpy(&create_factory, &p1, sizeof create_factory);
    memcpy(&create_device, &p2, sizeof create_device);

    const D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
    IDXGIFactory1 *factory = NULL;
    if (SUCCEEDED(create_factory(&CTL_IID_IDXGIFactory1, (void **)&factory)) && factory) {
        IDXGIAdapter1 *a = NULL;
        for (UINT i = 0; !g_d3d.dev && SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &a)); ++i) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d)) &&
                !(d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
                !(d.VendorId == 0x1414 && d.DeviceId == 0x008c)) {
                (void)create_device((IDXGIAdapter *)a, D3D_DRIVER_TYPE_UNKNOWN, NULL,
                                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1,
                                    D3D11_SDK_VERSION, &g_d3d.dev, NULL, &g_d3d.ctx);
            }
            IDXGIAdapter1_Release(a);
            a = NULL;
        }
        IDXGIFactory1_Release(factory);
    }
    if (!g_d3d.dev) {
        (void)create_device(NULL, D3D_DRIVER_TYPE_WARP, NULL,
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1,
                            D3D11_SDK_VERSION, &g_d3d.dev, NULL, &g_d3d.ctx);
    }
    if (!g_d3d.dev) return;

    IDXGIDevice *dxdev = NULL;
    IDXGIAdapter *adapter = NULL;
    DXGI_ADAPTER_DESC adesc;
    bool ok = SUCCEEDED(ID3D11Device_QueryInterface(g_d3d.dev, &CTL_IID_ID3D11Device1, (void **)&g_d3d.dev1)) &&
              SUCCEEDED(ID3D11Device_QueryInterface(g_d3d.dev, &CTL_IID_IDXGIDevice, (void **)&dxdev)) &&
              SUCCEEDED(IDXGIDevice_GetAdapter(dxdev, &adapter)) &&
              SUCCEEDED(IDXGIAdapter_GetDesc(adapter, &adesc));
    if (adapter) IDXGIAdapter_Release(adapter);
    if (dxdev) IDXGIDevice_Release(dxdev);
    if (!ok) {
        if (g_d3d.dev1) { ID3D11Device1_Release(g_d3d.dev1); g_d3d.dev1 = NULL; }
        if (g_d3d.ctx) { ID3D11DeviceContext_Release(g_d3d.ctx); g_d3d.ctx = NULL; }
        if (g_d3d.dev) { ID3D11Device_Release(g_d3d.dev); g_d3d.dev = NULL; }
        return;
    }
    g_d3d.luid = ((uint64_t)(uint32_t)adesc.AdapterLuid.HighPart << 32) |
                 (uint32_t)adesc.AdapterLuid.LowPart;
}

static void drop_win_slots(CtlWinRingSlot *slots) {
    for (unsigned i = 0; i < CTL_RING_SLOTS; ++i) {
        if (slots[i].key) { IDXGIKeyedMutex_Release(slots[i].key); slots[i].key = NULL; }
        if (slots[i].tex) { ID3D11Texture2D_Release(slots[i].tex); slots[i].tex = NULL; }
        if (slots[i].section) { UnmapViewOfFile(slots[i].section); slots[i].section = NULL; }
        slots[i].section_bytes = 0;
    }
}

void ctl_shared_close(void) {
    drop_win_slots(g_ring);
    if (g_ring_staging) {
        ID3D11Texture2D_Release(g_ring_staging);
        g_ring_staging = NULL;
    }
    g_ring_count = 0;
    g_ring_kind = 0;
    g_ring_w = 0;
    g_ring_h = 0;
    g_ring_bgra = 0;
    g_ring_fmt = DXGI_FORMAT_UNKNOWN;
}

int32_t ctl_shared_open(const char *service, size_t service_len,
                        const uint8_t *token, size_t token_len,
                        uint32_t slots, uint32_t is_bgra,
                        uint32_t *out_meta, size_t out_meta_len) {
    if (!service || !service_len || service_len > 96 || memchr(service, 0, service_len)) return -1;
    if (!token || token_len != 16 || slots < 2 || slots > CTL_RING_SLOTS) return -1;
    if (!out_meta || out_meta_len < 3) return -1;
    uint32_t ring_w = out_meta[0];
    uint32_t ring_h = out_meta[1];
    if (!ring_w || !ring_h || ring_w > CTL_RING_MAX_SIDE || ring_h > CTL_RING_MAX_SIDE ||
        (uint64_t)ring_w * (uint64_t)ring_h * (uint64_t)slots > 67108864u) return -1;

    WCHAR name_w[112];
    if (!wide(service, service_len, name_w, _countof(name_w))) return -1;
    WCHAR path[128] = L"\\\\.\\pipe\\";
    if (wcslen(name_w) + 10 > _countof(path)) return -1;
    memcpy(path + 9, name_w, (wcslen(name_w) + 1) * sizeof(WCHAR));
    if (!pipe_name(path)) return -1;

    ensure_d3d();

    ULONGLONG deadline = GetTickCount64() + 5000u;
    HANDLE broker = INVALID_HANDLE_VALUE;
    for (;;) {
        broker = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                             FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
        if (broker != INVALID_HANDLE_VALUE) break;
        DWORD err = GetLastError();
        if (err != ERROR_PIPE_BUSY) return -1;
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) return -2;
        DWORD wait = (DWORD)(deadline - now);
        if (wait > 250u) wait = 250u;
        (void)WaitNamedPipeW(path, wait);
    }

    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    DWORD server_pid = 0;
    HANDLE peer = me && owned(broker, SE_FILE_OBJECT, me) ? peer_process(broker, me, &server_pid) : NULL;
    DWORD want_pid = active_daemon_pid();
    if (!peer || (want_pid != 0 && server_pid != want_pid)) {
        if (peer) CloseHandle(peer);
        CloseHandle(broker);
        return -1;
    }

    uint8_t req[24];
    memcpy(req, token, 16);
    uint64_t luid = g_d3d.luid;
    memcpy(req + 16, &luid, sizeof luid);

    int64_t sent = transfer_handle(broker, req, sizeof req, 5000, true);
    CtlWinRingReply reply;
    memset(&reply, 0, sizeof reply);
    int64_t got = (sent == (int64_t)sizeof req)
        ? transfer_handle(broker, &reply, sizeof reply, 5000, false)
        : sent;
    CloseHandle(peer);
    CloseHandle(broker);
    if (got == -2) return -2;
    if (got != (int64_t)sizeof reply) return -1;

    if (reply.count == 0) return -3;

    CtlWinRingSlot next[CTL_RING_SLOTS];
    memset(next, 0, sizeof next);
    uint32_t handle_limit = reply.count <= CTL_RING_SLOTS ? reply.count : CTL_RING_SLOTS;
    bool ok = (reply.count == slots) &&
              ((reply.kind == CTL_RING_SECTION) ||
               (reply.kind == CTL_RING_TEXTURE && g_d3d.dev1 != NULL && reply.luid == g_d3d.luid));
    size_t bytes = (size_t)ring_w * (size_t)ring_h * 4u;
    DXGI_FORMAT fmt0 = DXGI_FORMAT_B8G8R8A8_UNORM;
    uint32_t actual_bgra = is_bgra ? 1u : 0u;

    for (uint32_t i = 0; i < handle_limit; ++i) {
        HANDLE h = (HANDLE)(uintptr_t)reply.handles[i];
        if (!h) { ok = false; continue; }
        if (ok) {
            if (reply.kind == CTL_RING_SECTION) {
                void *view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, bytes);
                MEMORY_BASIC_INFORMATION mbi;
                if (!view || VirtualQuery(view, &mbi, sizeof mbi) < sizeof mbi || mbi.RegionSize < bytes) {
                    if (view) UnmapViewOfFile(view);
                    ok = false;
                } else {
                    next[i].section = (uint8_t *)view;
                    next[i].section_bytes = bytes;
                }
            } else {
                ID3D11Texture2D *tex = NULL;
                IDXGIKeyedMutex *key = NULL;
                if (FAILED(ID3D11Device1_OpenSharedResource1(g_d3d.dev1, h, &CTL_IID_ID3D11Texture2D, (void **)&tex)) || !tex) {
                    ok = false;
                } else {
                    D3D11_TEXTURE2D_DESC d;
                    ID3D11Texture2D_GetDesc(tex, &d);
                    bool fmt_ok = (d.Format == DXGI_FORMAT_B8G8R8A8_UNORM || d.Format == DXGI_FORMAT_R8G8B8A8_UNORM);
                    if (d.Width != ring_w || d.Height != ring_h || !fmt_ok ||
                        d.ArraySize != 1 || d.MipLevels != 1 || d.SampleDesc.Count != 1 ||
                        (i > 0 && d.Format != fmt0) ||
                        FAILED(ID3D11Texture2D_QueryInterface(tex, &CTL_IID_IDXGIKeyedMutex, (void **)&key)) || !key) {
                        ID3D11Texture2D_Release(tex);
                        ok = false;
                    } else {
                        if (i == 0) {
                            fmt0 = d.Format;
                            actual_bgra = (d.Format == DXGI_FORMAT_B8G8R8A8_UNORM) ? 1u : 0u;
                        }
                        next[i].tex = tex;
                        next[i].key = key;
                    }
                }
            }
        }
        CloseHandle(h);
    }

    if (!ok) {
        drop_win_slots(next);
        return -4;
    }

    ctl_shared_close();
    memcpy(g_ring, next, sizeof next);
    g_ring_count = slots;
    g_ring_kind = reply.kind;
    g_ring_w = ring_w;
    g_ring_h = ring_h;
    g_ring_bgra = actual_bgra;
    g_ring_fmt = fmt0;
    out_meta[0] = ring_w;
    out_meta[1] = ring_h;
    out_meta[2] = actual_bgra;
    return 0;
}

static void copy_samples(const uint8_t *base, size_t stride,
                         const uint32_t *coords, size_t count,
                         uint8_t *out_rgba, uint32_t bgra) {
    for (size_t i = 0; i < count; ++i) {
        uint32_t x = coords[i * 2u];
        uint32_t y = coords[i * 2u + 1u];
        const uint8_t *p = base + (size_t)y * stride + (size_t)x * 4u;
        if (bgra) {
            out_rgba[i * 4u + 0u] = p[2];
            out_rgba[i * 4u + 1u] = p[1];
            out_rgba[i * 4u + 2u] = p[0];
            out_rgba[i * 4u + 3u] = p[3];
        } else {
            out_rgba[i * 4u + 0u] = p[0];
            out_rgba[i * 4u + 1u] = p[1];
            out_rgba[i * 4u + 2u] = p[2];
            out_rgba[i * 4u + 3u] = p[3];
        }
    }
}

int32_t ctl_shared_sample(uint32_t slot, const uint32_t *coords, size_t coords_len,
                          uint8_t *out_rgba, size_t out_rgba_len) {
    if (slot >= g_ring_count) return -1;
    if ((coords_len & 1u) != 0) return -1;
    size_t count = coords_len / 2u;
    if (count == 0) return 0;
    if (!coords || !out_rgba || out_rgba_len < count * 4u) return -1;
    for (size_t i = 0; i < count; ++i) {
        if (coords[i * 2u] >= g_ring_w || coords[i * 2u + 1u] >= g_ring_h) return -1;
    }

    CtlWinRingSlot *s = &g_ring[slot];
    if (g_ring_kind == CTL_RING_SECTION) {
        if (!s->section) return -1;
        MemoryBarrier();
        copy_samples(s->section, (size_t)g_ring_w * 4u, coords, count, out_rgba, g_ring_bgra);
        return 0;
    }

    if (g_ring_kind != CTL_RING_TEXTURE || !g_d3d.dev || !g_d3d.ctx || !s->tex || !s->key) return -1;
    if (!g_ring_staging) {
        D3D11_TEXTURE2D_DESC sd;
        memset(&sd, 0, sizeof sd);
        sd.Width = g_ring_w;
        sd.Height = g_ring_h;
        sd.MipLevels = 1;
        sd.ArraySize = 1;
        sd.Format = g_ring_fmt;
        sd.SampleDesc.Count = 1;
        sd.Usage = D3D11_USAGE_STAGING;
        sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (FAILED(ID3D11Device_CreateTexture2D(g_d3d.dev, &sd, NULL, &g_ring_staging)) || !g_ring_staging) {
            return -1;
        }
    }

    HRESULT hr = IDXGIKeyedMutex_AcquireSync(s->key, 0, 2000);
    if (hr != S_OK) return -1;
    ID3D11DeviceContext_CopyResource(g_d3d.ctx, (ID3D11Resource *)g_ring_staging, (ID3D11Resource *)s->tex);
    HRESULT rel = IDXGIKeyedMutex_ReleaseSync(s->key, 0);
    if (FAILED(rel)) return -1;

    D3D11_MAPPED_SUBRESOURCE mapped;
    memset(&mapped, 0, sizeof mapped);
    if (FAILED(ID3D11DeviceContext_Map(g_d3d.ctx, (ID3D11Resource *)g_ring_staging, 0, D3D11_MAP_READ, 0, &mapped))) {
        return -1;
    }
    int32_t rc = 0;
    if (!mapped.pData || mapped.RowPitch < g_ring_w * 4u) {
        rc = -1;
    } else {
        copy_samples((const uint8_t *)mapped.pData, (size_t)mapped.RowPitch, coords, count, out_rgba, g_ring_bgra);
    }
    ID3D11DeviceContext_Unmap(g_d3d.ctx, (ID3D11Resource *)g_ring_staging, 0);
    return rc;
}
/* Build a UTF-16LE environment block without ISOCAST_BOOTSTRAP_LOG and, when
 * override_sock is non-NULL, replacing ISOCAST_SOCKET with override_sock. */
static WCHAR *ctl_build_env_w(const WCHAR *override_sock) {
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

/* Detached daemon launch matching crates/isocast-client/src/windows.rs:
 * break away from the caller's job object and restrict handle inheritance to NUL. */
int32_t ctl_spawn_daemon(const char *exe, size_t exe_len, const char *sock, size_t sock_len, int32_t explicit_socket) {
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
    WCHAR *env = attr_ok ? ctl_build_env_w(override_sock) : NULL;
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

int64_t ctl_stdin_read(uint8_t *data, size_t len) {
    if (!data || len == 0) return -2;
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (!h || h == INVALID_HANDLE_VALUE) return 0;
    DWORD avail = 0;
    if (!PeekNamedPipe(h, NULL, 0, NULL, &avail, NULL)) {
        DWORD err = GetLastError();
        if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF || err == ERROR_PIPE_NOT_CONNECTED) return 0;
        return -1;
    }
    if (avail == 0) return -2;
    DWORD want = (DWORD)(len > 65536u ? 65536u : len);
    if (want > avail) want = avail;
    DWORD got = 0;
    if (!ReadFile(h, data, want, &got, NULL)) {
        DWORD err = GetLastError();
        if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF) return 0;
        return -1;
    }
    return (int64_t)got;
}
