#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <dxgi.h>
#include <d3d11.h>
#include <shellapi.h>
#include <bcrypt.h>
#include <aclapi.h>
#include <psapi.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
#include <wchar.h>
#include <stdio.h>
#include <shlobj.h>
#include <wtsapi32.h>
#include <setupapi.h>

extern uint64_t blood_dxgi_adapter_luid(void);
extern int32_t blood_dxgi_adapter_info(uint64_t *luid, char *name, size_t cap, int32_t *warp, int32_t *opened);
extern int32_t blood_dxgi_removed_reason(void);
extern int32_t blood_dxgi_is_retiring(void);
extern void iso_ring_release_idle(void);
extern void iso_still_release_all(void);
extern void iso_clips_close(void);
extern int32_t blood_dxgi_free_bank(uint16_t bank);
extern void iso_camera_stop(void);
extern void iso_camera_unbind(void);
extern void iso_decode_release_idle(void);

void iso_gpu_release_idle(void) {
    iso_ring_release_idle();
    iso_still_release_all();
    iso_clips_close();
    iso_camera_stop();
    iso_camera_unbind();
    iso_decode_release_idle();
    (void)blood_dxgi_free_bank(19192); /* EXIT_GHOST_BANK */
}

typedef struct { const WCHAR *name; const uint8_t *data; DWORD len; } Shader;
#if __has_include("shaders.h")
#include "shaders.h"
#else
// Allow native workspace checks before running build.ps1. Never open an
// engine without a complete shader set or an explicit external directory.
static const Shader shaders[] = {{NULL, NULL, 0}};
#endif

static bool wide(const char *s, size_t n, WCHAR *dst, int cap) {
    if (!n || n > INT_MAX || memchr(s, 0, n)) return false;
    int k = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s, (int)n, dst, cap - 1);
    if (!k) return false;
    dst[k] = 0;
    return true;
}

uint64_t iso_known_folder(bool profile, char *out, size_t cap) {
    WCHAR path[MAX_PATH];
    if (!cap || cap > INT_MAX || FAILED(SHGetFolderPathW(NULL, profile ? CSIDL_PROFILE : CSIDL_LOCAL_APPDATA,
                                                         NULL, SHGFP_TYPE_CURRENT, path))) return 0;
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, path, -1, out, (int)cap, NULL, NULL);
    return n > 0 ? (uint64_t)(n - 1) : 0;
}

// Only disk paths can participate in the rendezvous. Check before opening
// the parent, then again after resolving junctions and short names.
static bool disk_path(const WCHAR *path) {
    if (!wcsncmp(path, L"\\\\?\\", 4)) path += 4;
    return ((path[0] >= 'A' && path[0] <= 'Z') || (path[0] >= 'a' && path[0] <= 'z')) &&
           path[1] == ':' && path[2] == '\\';
}

uint64_t iso_pipe_fields(const char *src, size_t n, uint8_t *sid, size_t sid_cap,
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
    if (dir == INVALID_HANDLE_VALUE) return 0;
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

// The non-inheritable handle stays open until the kernel tears down the process.
int32_t iso_lock(const char *src, size_t n) {
    WCHAR path[4096];
    if (!wide(src, n, path, _countof(path))) return -1;
    HANDLE file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                              NULL, OPEN_ALWAYS, FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (file == INVALID_HANDLE_VALUE) return -1;
    BY_HANDLE_FILE_INFORMATION info;
    if (GetFileType(file) != FILE_TYPE_DISK || !GetFileInformationByHandle(file, &info) ||
        info.nNumberOfLinks != 1 || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)) {
        CloseHandle(file);
        return -1;
    }
    OVERLAPPED offset = {0};
    if (!LockFileEx(file, LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK, 0, MAXDWORD, MAXDWORD, &offset)) {
        int result = GetLastError() == ERROR_LOCK_VIOLATION ? 1 : -1;
        CloseHandle(file);
        return result;
    }
    char pid[32];
    int count = snprintf(pid, sizeof pid, "%lu\n", (unsigned long)GetCurrentProcessId());
    DWORD written;
    if (count <= 0 || count >= (int)sizeof pid || !SetEndOfFile(file) ||
        !WriteFile(file, pid, (DWORD)count, &written, NULL) || written != (DWORD)count) {
        CloseHandle(file);
        return -1;
    }
    return 0;
}

uint64_t iso_stamp(char *out, size_t cap) {
    static const char stamp[] =
#if __has_include("build.inc")
#include "build.inc"
#else
        "unknown::dev"
#endif
    ;
    if (cap < sizeof stamp - 1) return 0;
    memcpy(out, stamp, sizeof stamp - 1);
    return sizeof stamp - 1;
}

static bool create_file(const WCHAR *path, const uint8_t *data, DWORD n) {
    HANDLE h = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) return false;
    DWORD written = 0;
    bool ok = WriteFile(h, data, n, &written, NULL) && written == n;
    if (!CloseHandle(h) || !ok) { DeleteFileW(path); return false; }
    return true;
}

bool iso_publish(const char *from, size_t n, const char *to, size_t m) {
    WCHAR src[4096], dst[4096];
    return wide(from, n, src, _countof(src)) && wide(to, m, dst, _countof(dst)) &&
           MoveFileExW(src, dst, MOVEFILE_WRITE_THROUGH);
}

bool iso_save_png(const char *name, size_t len, const uint8_t *data, size_t count) {
    WCHAR path[4096];
    if (count > UINT32_MAX || count < 8 || memcmp(data, "\x89PNG\r\n\x1a\n", 8) ||
        !wide(name, len, path, _countof(path))) return false;
    size_t n = wcslen(path);
    return n > 7 && path[1] == ':' && (path[2] == '\\' || path[2] == '/') &&
           !wcschr(path + 2, ':') && !_wcsicmp(path + n - 4, L".png") &&
           create_file(path, data, (DWORD)count);
}

void iso_unlink(const char *name, size_t n) {
    WCHAR path[4096];
    if (wide(name, n, path, _countof(path))) DeleteFileW(path);
}

uint64_t iso_inode(const char *name, size_t n) {
    WCHAR path[4096];
    if (!wide(name, n, path, _countof(path))) return 0;
    HANDLE h = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (h == INVALID_HANDLE_VALUE) return 0;
    BY_HANDLE_FILE_INFORMATION info;
    uint64_t id = GetFileInformationByHandle(h, &info)
        ? ((uint64_t)info.nFileIndexHigh << 32) | info.nFileIndexLow : 0;
    CloseHandle(h);
    return id;
}

uint64_t iso_pid(void) { return GetCurrentProcessId(); }
bool iso_stdin_closed(void) {
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (!h || h == INVALID_HANDLE_VALUE) return true;
    DWORD type = GetFileType(h);
    if (type == FILE_TYPE_PIPE) {
        DWORD avail = 0;
        if (!PeekNamedPipe(h, NULL, 0, NULL, &avail, NULL)) return true;
        return avail > 0;
    }
    if (type == FILE_TYPE_CHAR) {
        DWORD mode = 0;
        return !GetConsoleMode(h, &mode);
    }
    return true;
}
uint64_t iso_wall(void) {
    FILETIME ft;
    GetSystemTimePreciseAsFileTime(&ft);
    return (((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime) / 10000 - 11644473600000ULL;
}
int32_t iso_tz_offset(int64_t unix_sec) {
    if (unix_sec < 0 || unix_sec > 253402300799LL) return 0;
    uint64_t ticks = ((uint64_t)unix_sec + 11644473600ULL) * 10000000ULL;
    FILETIME uft, lft;
    uft.dwLowDateTime = (DWORD)(ticks & 0xffffffffULL);
    uft.dwHighDateTime = (DWORD)(ticks >> 32);
    SYSTEMTIME ust, lst;
    if (!FileTimeToSystemTime(&uft, &ust)) return 0;
    if (!SystemTimeToTzSpecificLocalTime(NULL, &ust, &lst)) return 0;
    if (!SystemTimeToFileTime(&lst, &lft)) return 0;
    uint64_t lticks = ((uint64_t)lft.dwHighDateTime << 32) | lft.dwLowDateTime;
    int64_t diff = (lticks >= ticks)
        ? (int64_t)((lticks - ticks) / 10000000ULL)
        : -(int64_t)((ticks - lticks) / 10000000ULL);
    if (diff < -86400 || diff > 86400) return 0;
    return (int32_t)diff;
}
void iso_random(uint8_t *dst, size_t n) {
    // Host.random has no failure result. Never hand a caller partial entropy.
    while (n) {
        ULONG chunk = n > 65536 ? 65536 : (ULONG)n;
        if (BCryptGenRandom(NULL, dst, chunk, BCRYPT_USE_SYSTEM_PREFERRED_RNG) < 0) { Sleep(1); continue; }
        dst += chunk;
        n -= chunk;
    }
}

// Protect the directory before the first file exists. Its children inherit
// full control for this token's user, including when TEMP is shared.
static bool private_dir(const WCHAR *dir) {
    HANDLE token;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return false;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } owner;
    DWORD n;
    BOOL ok = GetTokenInformation(token, TokenUser, &owner, sizeof owner, &n);
    CloseHandle(token);
    union { ACL acl; BYTE bytes[sizeof(ACL) + sizeof(ACCESS_ALLOWED_ACE) + SECURITY_MAX_SID_SIZE]; } access;
    SECURITY_DESCRIPTOR sd;
    SECURITY_ATTRIBUTES sa = {sizeof sa, &sd, FALSE};
    return ok && InitializeAcl(&access.acl, sizeof access, ACL_REVISION) &&
           AddAccessAllowedAceEx(&access.acl, ACL_REVISION, OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                                 FILE_ALL_ACCESS, owner.user.User.Sid) &&
           InitializeSecurityDescriptor(&sd, SECURITY_DESCRIPTOR_REVISION) &&
           SetSecurityDescriptorDacl(&sd, TRUE, &access.acl, FALSE) &&
           SetSecurityDescriptorControl(&sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) &&
           CreateDirectoryW(dir, &sa);
}

// POSIX mode bits do not describe a Windows directory. Accept an existing
// book only when it has the same private, inheritable user ACL we create.
// Never take over an existing directory or follow a junction.
bool iso_private(const char *path, size_t n) {
    WCHAR dir[4096];
    if (!wide(path, n, dir, _countof(dir))) return false;
    if (private_dir(dir)) return true;
    if (GetLastError() != ERROR_ALREADY_EXISTS) return false;
    HANDLE h = CreateFileW(dir, READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (h == INVALID_HANDLE_VALUE) return false;
    BY_HANDLE_FILE_INFORMATION info;
    HANDLE token;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } owner;
    DWORD len;
    bool ok = OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token);
    if (ok) {
        ok = GetTokenInformation(token, TokenUser, &owner, sizeof owner, &len);
        CloseHandle(token);
    }
    PSECURITY_DESCRIPTOR sd = NULL;
    PACL acl = NULL;
    void *p = NULL;
    ok = ok && GetFileInformationByHandle(h, &info) &&
         (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) == FILE_ATTRIBUTE_DIRECTORY &&
         GetSecurityInfo(h, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, NULL, NULL, &acl, NULL, &sd) == ERROR_SUCCESS &&
         acl && acl->AceCount == 1 && GetAce(acl, 0, &p);
    if (ok) {
        ACCESS_ALLOWED_ACE *ace = p;
        ok = ace->Header.AceType == ACCESS_ALLOWED_ACE_TYPE &&
             ace->Header.AceFlags == (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE) &&
             EqualSid(&ace->SidStart, owner.user.User.Sid) && ace->Mask == FILE_ALL_ACCESS;
    }
    if (sd) LocalFree(sd);
    CloseHandle(h);
    return ok;
}

static void remove_dir(WCHAR *dir, unsigned count) {
    size_t n = wcslen(dir);
    dir[n] = '\\';
    for (unsigned i = 0; i < count; ++i) {
        memcpy(dir + n + 1, shaders[i].name, (wcslen(shaders[i].name) + 1) * sizeof(WCHAR));
        DeleteFileW(dir);
    }
    dir[n] = 0;
    RemoveDirectoryW(dir);
}

uint64_t embed_shader_path(char *dst, size_t cap) {
    WCHAR dir[1024];
    DWORD n = GetTempPathW(_countof(dir), dir);
    if (!n || n > _countof(dir) - 64 || _countof(shaders) != 7 || cap > INT_MAX) return 0;
    uint8_t id[16];
    iso_random(id, sizeof id);
    for (unsigned i = 0; i < sizeof id; ++i) {
        dir[n++] = L"0123456789abcdef"[id[i] >> 4];
        dir[n++] = L"0123456789abcdef"[id[i] & 15];
    }
    dir[n] = 0;
    int len = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, dir, (int)n, dst, (int)cap, NULL, NULL);
    if (!len || !private_dir(dir)) return 0;
    dir[n] = '\\';
    for (unsigned i = 0; i < _countof(shaders); ++i) {
        memcpy(dir + n + 1, shaders[i].name, (wcslen(shaders[i].name) + 1) * sizeof(WCHAR));
        if (!create_file(dir, shaders[i].data, shaders[i].len)) {
            dir[n] = 0;
            remove_dir(dir, i);
            return 0;
        }
    }
    return (uint64_t)len;
}

// D3D11 consumes all blobs synchronously. Remove them before serving frames,
// including if opening the compositor failed. No files persist during a take.
void iso_remove_shaders(const char *s, size_t n) {
    WCHAR dir[1024];
    if (wide(s, n, dir, _countof(dir) - 32)) remove_dir(dir, _countof(shaders));
}

static HANDLE self_pipe = INVALID_HANDLE_VALUE;
static WCHAR signal_name[256];
static HANDLE wake;

static HANDLE open_signal_pipe(void) {
    return CreateFileW(signal_name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                       SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
}

static BOOL WINAPI control(DWORD code) {
    if (code != CTRL_C_EVENT && code != CTRL_BREAK_EVENT && code != CTRL_CLOSE_EVENT &&
        code != CTRL_SHUTDOWN_EVENT && code != CTRL_LOGOFF_EVENT) return FALSE;
    static const char msg[] = "{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n";
    DWORD written;
    SetEvent(wake);
    HANDLE pipe = self_pipe;
    if (pipe == INVALID_HANDLE_VALUE) pipe = open_signal_pipe();
    if (pipe == INVALID_HANDLE_VALUE) return FALSE;
    BOOL ok = WriteFile(pipe, msg, sizeof msg - 1, &written, NULL) && written == sizeof msg - 1;
    if (pipe != self_pipe) CloseHandle(pipe);
    return ok;
}

bool iso_signals(const char *path, size_t len) {
    if (!wide(path, len, signal_name, _countof(signal_name)) || _wcsnicmp(signal_name, L"\\\\.\\pipe\\", 9)) return false;
    wake = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!wake) return false;
    /* An external client can claim the first instance before the reactor
     * starts polling. Waiting here would block the next accept. */
    self_pipe = open_signal_pipe();
    if (self_pipe == INVALID_HANDLE_VALUE && GetLastError() != ERROR_PIPE_BUSY) return false;
    /* An SSH parent can pass down its ignore-Ctrl+C setting. */
    SetConsoleCtrlHandler(NULL, FALSE);
    return SetConsoleCtrlHandler(control, TRUE);
}

static HANDLE g_owner_file = INVALID_HANDLE_VALUE;
static HANDLE g_sweep_lock = INVALID_HANDLE_VALUE;

int32_t iso_process_started(uint32_t pid, uint64_t *created_out) {
    if (!created_out) return -1;
    *created_out = 0;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, (DWORD)pid);
    if (!h) return GetLastError() == ERROR_INVALID_PARAMETER ? 0 : -1;
    DWORD w = WaitForSingleObject(h, 0);
    if (w == WAIT_OBJECT_0) { CloseHandle(h); return 0; }
    if (w != WAIT_TIMEOUT) { CloseHandle(h); return -1; }
    FILETIME created, exited, kernel, user;
    BOOL ok = GetProcessTimes(h, &created, &exited, &kernel, &user);
    CloseHandle(h);
    if (!ok) return -1;
    *created_out = ((uint64_t)created.dwHighDateTime << 32) | (uint64_t)created.dwLowDateTime;
    return 1;
}

bool iso_owner_register(const char *path, size_t n, const uint8_t *data, size_t len) {
    if (g_owner_file != INVALID_HANDLE_VALUE || !data || !len || len > 4096) return false;
    WCHAR wpath[4096];
    if (!wide(path, n, wpath, _countof(wpath))) return false;
    HANDLE h = CreateFileW(wpath, GENERIC_READ | GENERIC_WRITE,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, CREATE_NEW, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (h == INVALID_HANDLE_VALUE) return false;
    OVERLAPPED ov = {0};
    if (!LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, MAXDWORD, MAXDWORD, &ov)) {
        CloseHandle(h);
        DeleteFileW(wpath);
        return false;
    }
    DWORD written = 0;
    if (!WriteFile(h, data, (DWORD)len, &written, NULL) || written != (DWORD)len || !FlushFileBuffers(h)) {
        CloseHandle(h);
        DeleteFileW(wpath);
        return false;
    }
    g_owner_file = h;
    return true;
}

void iso_owner_unlock(void) {
    if (g_sweep_lock != INVALID_HANDLE_VALUE) {
        CloseHandle(g_sweep_lock);
        g_sweep_lock = INVALID_HANDLE_VALUE;
    }
}

int32_t iso_owner_try_lock(const char *path, size_t n, uint8_t *out, size_t cap, uint64_t *len_out) {
    iso_owner_unlock();
    if (!out || !len_out || cap == 0) return -1;
    *len_out = 0;
    WCHAR wpath[4096];
    if (!wide(path, n, wpath, _countof(wpath))) return -1;
    HANDLE h = CreateFileW(wpath, GENERIC_READ | GENERIC_WRITE,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        return GetLastError() == ERROR_SHARING_VIOLATION ? 0 : -1;
    }
    BY_HANDLE_FILE_INFORMATION info;
    if (GetFileType(h) != FILE_TYPE_DISK || !GetFileInformationByHandle(h, &info) ||
        (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) ||
        info.nFileSizeHigh != 0 || info.nFileSizeLow > cap) {
        CloseHandle(h);
        return -1;
    }
    OVERLAPPED ov = {0};
    if (!LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, MAXDWORD, MAXDWORD, &ov)) {
        DWORD err = GetLastError();
        CloseHandle(h);
        return (err == ERROR_LOCK_VIOLATION || err == ERROR_IO_PENDING) ? 0 : -1;
    }
    // Re-read metadata under the lock in case a writer finished just before LockFileEx.
    if (!GetFileInformationByHandle(h, &info) ||
        (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) ||
        info.nFileSizeHigh != 0 || info.nFileSizeLow > cap) {
        CloseHandle(h);
        return -1;
    }
    DWORD got = 0;
    if (info.nFileSizeLow > 0 && (!ReadFile(h, out, info.nFileSizeLow, &got, NULL) || got != info.nFileSizeLow)) {
        CloseHandle(h);
        return -1;
    }
    *len_out = (uint64_t)got;
    g_sweep_lock = h;
    return 1;
}

int32_t iso_is_plain(const char *path, size_t n) {
    WCHAR wpath[4096];
    if (!wide(path, n, wpath, _countof(wpath))) return 0;
    DWORD attr = GetFileAttributesW(wpath);
    if (attr == INVALID_FILE_ATTRIBUTES || (attr & FILE_ATTRIBUTE_REPARSE_POINT)) return 0;
    return (attr & FILE_ATTRIBUTE_DIRECTORY) ? 2 : 1;
}

static bool final_dir_path(const char *path, size_t n, WCHAR *dst, DWORD cap) {
    WCHAR wpath[4096];
    if (!wide(path, n, wpath, _countof(wpath))) return false;
    HANDLE h = CreateFileW(wpath, FILE_READ_ATTRIBUTES,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (h == INVALID_HANDLE_VALUE) return false;
    DWORD len = GetFinalPathNameByHandleW(h, dst, cap, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(h);
    if (!len || len >= cap) return false;
    while (len > 7 && dst[len - 1] == L'\\') dst[--len] = 0;
    return true;
}

bool iso_same_dir(const char *a, size_t an, const char *b, size_t bn) {
    WCHAR fa[8192], fb[8192];
    return final_dir_path(a, an, fa, _countof(fa)) &&
           final_dir_path(b, bn, fb, _countof(fb)) &&
           _wcsicmp(fa, fb) == 0;
}

uint64_t iso_temp_dir(char *out, size_t cap) {
    WCHAR dir[4096];
    DWORD n = GetTempPathW(_countof(dir), dir);
    if (!n || n >= _countof(dir) || !cap || cap > INT_MAX) return 0;
    while (n > 3 && dir[n - 1] == L'\\') dir[--n] = 0;
    int len = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, dir, (int)n, out, (int)cap, NULL, NULL);
    return len > 0 ? (uint64_t)len : 0;
}

void iso_finish(void) {
    SetConsoleCtrlHandler(control, FALSE);
    iso_owner_unlock();
    if (g_owner_file != INVALID_HANDLE_VALUE) {
        CloseHandle(g_owner_file);
        g_owner_file = INVALID_HANDLE_VALUE;
    }
    if (self_pipe != INVALID_HANDLE_VALUE) {
        CloseHandle(self_pipe);
        self_pipe = INVALID_HANDLE_VALUE;
    }
    if (wake) { CloseHandle(wake); wake = NULL; }
}

/* WARP and the synchronous MFTs commit outside the runtime arena. The
 * measured 360p -> 720p increase is about 330 bytes per output pixel.
 * Reserve fixed graph costs and round up for alignment and first GOP. */
bool iso_media_budget(uint64_t pixels) {
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION job = {0};
    if (!QueryInformationJobObject(NULL, JobObjectExtendedLimitInformation, &job, sizeof job, NULL)) return true;
    DWORD flags = job.BasicLimitInformation.LimitFlags;
    if (!(flags & (JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY))) return true;
    PROCESS_MEMORY_COUNTERS_EX counters = {0};
    uint64_t needed = 128u * 1024u * 1024u + pixels * 352u;
    if (K32GetProcessMemoryInfo(GetCurrentProcess(), (PROCESS_MEMORY_COUNTERS *)&counters, sizeof counters))
        needed += counters.PrivateUsage;
    return (!(flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY) || job.ProcessMemoryLimit >= needed) &&
           (!(flags & JOB_OBJECT_LIMIT_JOB_MEMORY) || job.JobMemoryLimit >= needed);
}

void iso_delay(uint32_t ms) { if (ms) Sleep(1); }

// One timer per pacing task. The i32 handle in Host is a success tag, never
// a narrowed Windows HANDLE. The clock epoch is the same QPC as WASAPI.
static _Thread_local HANDLE pacing;
int32_t iso_timer(void) {
    pacing = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                   TIMER_MODIFY_STATE | SYNCHRONIZE);
    if (!pacing) pacing = CreateWaitableTimerW(NULL, FALSE, NULL);
    return pacing ? 1 : -1;
}
void iso_timer_close(int32_t fd) {
    if (fd >= 0 && pacing) { CloseHandle(pacing); pacing = NULL; }
}
bool iso_wait(int32_t fd, uint64_t due) {
    if (fd < 0 || !pacing) return false;
    HANDLE events[] = {pacing, wake};
    LARGE_INTEGER hz, now, relative;
    if (!QueryPerformanceFrequency(&hz)) return false;
    const uint64_t rate = 141120000, freq = hz.QuadPart;
    for (;;) {
        if (!QueryPerformanceCounter(&now)) return false;
        uint64_t t = now.QuadPart / freq * rate + now.QuadPart % freq * rate / freq;
        if (t >= due) return true;
        if (due - t > rate * 60) return false;
        relative.QuadPart = -(LONGLONG)(((due - t) * 10000000 + rate - 1) / rate);
        if (!SetWaitableTimer(pacing, &relative, 0, NULL, NULL, FALSE)) return false;
        DWORD result = WaitForMultipleObjects(wake ? 2 : 1, events, FALSE, INFINITE);
        if (result != WAIT_OBJECT_0) return result == WAIT_OBJECT_0 + 1;
    }
}

// Per-worker timing histograms; separate timer jitter from missed deadlines.
enum { stages = 13, bins = 4096 };
typedef struct { uint32_t n, counts[bins]; uint64_t max, at; } Histogram;
static _Thread_local struct {
    Histogram h[stages];
    uint64_t slot;
    LARGE_INTEGER hz;
} timings;

void iso_begin_times(void) {
    memset(&timings, 0, sizeof timings);
    QueryPerformanceFrequency(&timings.hz);
}

static void observe(unsigned stage, uint64_t us) {
    if (stage >= stages) return;
    Histogram *h = &timings.h[stage];
    if (us > h->max) { h->max = us; h->at = timings.slot; }
    unsigned shift = us < 256 ? 0 : 56 - __builtin_clzll(us);
    unsigned index = (unsigned)(us >> shift) + 128 * shift;
    ++h->counts[index < bins ? index : bins - 1];
    ++h->n;
}

uint64_t iso_mark(void) {
    LARGE_INTEGER counter;
    QueryPerformanceCounter(&counter);
    return counter.QuadPart;
}
void iso_span(uint32_t stage, uint64_t start) {
    uint64_t hz = timings.hz.QuadPart;
    if (hz) observe(stage, ((iso_mark() - start) * 1000000 + hz / 2) / hz);
}
void iso_wake(uint64_t slot, uint64_t us, bool slept, uint64_t wait_us, uint64_t media_us) {
    timings.slot = slot;
    observe(0, us);
    if (slept) { observe(1, us); observe(2, wait_us); }
    observe(9, media_us);
}
void iso_gpu(uint64_t ns) { observe(8, (ns+500)/1000); }
uint64_t iso_quantile(uint32_t stage, uint32_t pct) {
    if (stage >= stages) return 0;
    const Histogram *h = &timings.h[stage];
    if (pct == 102) return h->n;
    if (!h->n || pct == 100) return h->max;
    if (pct == 101) return h->at;
    uint64_t target = (uint64_t)h->n * pct / 100;
    for (unsigned i = 0; i < bins; ++i) {
        if (target < h->counts[i]) {
            unsigned shift = i < 256 ? 0 : i/128 - 1;
            return ((uint64_t)i - 128*shift) << shift;
        }
        target -= h->counts[i];
    }
    return h->max;
}

// Read the same device, per-user and desktop-app switches as Settings.
// A missing value is Windows' default (allow). No writes or COM activation.
static bool consent_denied(HKEY root, const WCHAR *path) {
    WCHAR value[16];
    DWORD bytes = sizeof value;
    return RegGetValueW(root, path, L"Value", RRF_RT_REG_SZ, NULL, value, &bytes) == ERROR_SUCCESS &&
           _wcsicmp(value, L"Deny") == 0;
}
static uint32_t consent_switch(const WCHAR *capability) {
    WCHAR path[256];
    int count = swprintf(path, _countof(path),
        L"SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\%ls", capability);
    if (count <= 0 || (size_t)count + _countof(L"\\NonPackaged") > _countof(path)) return 1;
    if (consent_denied(HKEY_LOCAL_MACHINE, path)) return 1;
    if (consent_denied(HKEY_CURRENT_USER, path)) return 2;
    memcpy(path + count, L"\\NonPackaged", sizeof L"\\NonPackaged");
    if (consent_denied(HKEY_LOCAL_MACHINE, path) || consent_denied(HKEY_CURRENT_USER, path)) return 3;
    return 0;
}
uint32_t iso_os_probe(uint32_t action) {
    if (action == 0) return consent_switch(L"webcam") | (consent_switch(L"microphone") << 2);
    if (action == 1) {
        // Presence alone cannot establish trust in a signed DirectShow pair.
        const WCHAR *key = L"Software\\Classes\\CLSID\\{56E72DF7-95EF-42FD-95B6-4491B625826B}\\InprocServer32";
        HKEY server;
        uint32_t found = 0;
        for (unsigned i = 0; i < 2; i++) {
            REGSAM view = i ? KEY_WOW64_64KEY : KEY_WOW64_32KEY;
            if (RegOpenKeyExW(HKEY_CURRENT_USER, key, 0, KEY_QUERY_VALUE | view, &server) == ERROR_SUCCESS) {
                found |= 1u << i;
                RegCloseKey(server);
            }
        }
        return found;
    }
    if (action < 2 || action > 4) return 0;
    SHELLEXECUTEINFOW info = {0};
    info.cbSize = sizeof info;
    info.fMask = SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC;
    info.lpVerb = L"open";
    info.lpFile = action == 2 ? L"ms-settings:privacy-webcam" :
                  action == 3 ? L"ms-settings:privacy-microphone" : L"ms-settings:privacy";
    info.nShow = SW_SHOWNORMAL;
    return ShellExecuteExW(&info) ? 1 : 0;
}

static bool win_json_esc(char *dst, size_t cap, size_t *pos, const char *src, size_t n) {
    for (size_t i = 0; i < n; ++i) {
        unsigned char c = (unsigned char)src[i];
        const char *rep = NULL;
        char esc[8];
        if (c == '"') rep = "\\\"";
        else if (c == '\\') rep = "\\\\";
        else if (c < 0x20) { snprintf(esc, sizeof esc, "\\u%04x", (unsigned)c); rep = esc; }
        if (rep) {
            size_t rlen = strlen(rep);
            if (*pos + rlen >= cap) return false;
            memcpy(dst + *pos, rep, rlen);
            *pos += rlen;
        } else {
            if (*pos + 1 >= cap) return false;
            dst[(*pos)++] = (char)c;
        }
    }
    dst[*pos] = '\0';
    return true;
}

static INIT_ONCE sw_gpu_once = INIT_ONCE_STATIC_INIT;
static bool sw_gpu_cached = false;

static BOOL CALLBACK probe_sw_gpu(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    bool hw = false;
    static const GUID k_iid_dxgi_factory1 = {0x770aae78, 0xf26f, 0x4dba, {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}};
    IDXGIFactory1 *factory = NULL;
    if (SUCCEEDED(CreateDXGIFactory1(&k_iid_dxgi_factory1, (void **)&factory))) {
        IDXGIAdapter1 *a = NULL;
        for (UINT i = 0; SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &a)); ++i) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d)) &&
                !(d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
                !(d.VendorId == 0x1414 && d.DeviceId == 0x008c)) {
                ID3D11Device *dev = NULL;
                ID3D11DeviceContext *dev_ctx = NULL;
                const D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
                if (SUCCEEDED(D3D11CreateDevice((IDXGIAdapter *)a, D3D_DRIVER_TYPE_UNKNOWN, NULL,
                                                D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1,
                                                D3D11_SDK_VERSION, &dev, NULL, &dev_ctx))) {
                    if (dev_ctx) ID3D11DeviceContext_Release(dev_ctx);
                    if (dev) ID3D11Device_Release(dev);
                    hw = true;
                }
            }
            IDXGIAdapter1_Release(a);
            if (hw) break;
        }
        IDXGIFactory1_Release(factory);
    }
    sw_gpu_cached = !hw;
    return TRUE;
}

static bool win_software_renderer(void) {
    InitOnceExecuteOnce(&sw_gpu_once, probe_sw_gpu, NULL, NULL);
    return sw_gpu_cached;
}

static const char *win_session_type(void) {
    static SRWLOCK lock = SRWLOCK_INIT;
    static ULONGLONG cached_at = 0;
    static const char *cached = NULL;
    ULONGLONG now = GetTickCount64();
    AcquireSRWLockExclusive(&lock);
    if (cached && now - cached_at < 1000ULL) {
        const char *hit = cached;
        ReleaseSRWLockExclusive(&lock);
        return hit;
    }
    const char *kind = "unknown";
    DWORD sid = 0;
    if (ProcessIdToSessionId(GetCurrentProcessId(), &sid)) {
        if (sid == 0) {
            kind = "service";
        } else {
            LPWSTR buf = NULL;
            DWORD bytes = 0;
            if (WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, sid, WTSClientProtocolType, &buf, &bytes)) {
                if (buf && bytes >= sizeof(USHORT)) {
                    USHORT proto = 0;
                    memcpy(&proto, buf, sizeof(proto));
                    if (proto == 0) kind = "console";
                    else if (proto == 2) kind = "rdp";
                }
                if (buf) WTSFreeMemory(buf);
            }
        }
    }
    cached = kind;
    cached_at = now;
    ReleaseSRWLockExclusive(&lock);
    return kind;
}

static bool win_append_display_devices(char *dst, size_t cap, size_t *pos) {
    static const GUID k_guid_devclass_display = {0x4d36e968, 0xe325, 0x11ce, {0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18}};
    HDEVINFO set = SetupDiGetClassDevsW(&k_guid_devclass_display, NULL, NULL, DIGCF_PRESENT);
    if (set == INVALID_HANDLE_VALUE) {
        if (*pos + 5 >= cap) return false;
        memcpy(dst + *pos, "null", 4); *pos += 4; dst[*pos] = 0;
        return true;
    }
    size_t start = *pos;
    if (*pos + 2 >= cap) { SetupDiDestroyDeviceInfoList(set); return false; }
    dst[(*pos)++] = '[';
    bool first = true;
    bool ok = true;
    for (DWORD i = 0; i < 256; ++i) {
        SP_DEVINFO_DATA data;
        memset(&data, 0, sizeof data);
        data.cbSize = (DWORD)sizeof data;
        if (!SetupDiEnumDeviceInfo(set, i, &data)) {
            if (GetLastError() != ERROR_NO_MORE_ITEMS) ok = false;
            break;
        }
        WCHAR wbuf[512];
        const DWORD props[2] = {SPDRP_FRIENDLYNAME, SPDRP_DEVICEDESC};
        for (int p = 0; p < 2; ++p) {
            if (SetupDiGetDeviceRegistryPropertyW(set, &data, props[p], NULL, (PBYTE)wbuf, (DWORD)sizeof(wbuf), NULL)) {
                wbuf[511] = 0;
                char u8[1024];
                int un = WideCharToMultiByte(CP_UTF8, 0, wbuf, -1, u8, (int)sizeof(u8), NULL, NULL);
                if (un > 0) {
                    if (!first) { if (*pos + 1 >= cap) { ok = false; break; } dst[(*pos)++] = ','; }
                    if (*pos + 2 >= cap) { ok = false; break; }
                    dst[(*pos)++] = '"';
                    if (!win_json_esc(dst, cap, pos, u8, (size_t)(un - 1))) { ok = false; break; }
                    if (*pos + 2 >= cap) { ok = false; break; }
                    dst[(*pos)++] = '"';
                    first = false;
                }
                break;
            }
        }
        if (!ok) break;
    }
    SetupDiDestroyDeviceInfoList(set);
    if (!ok) {
        *pos = start;
        if (*pos + 5 >= cap) return false;
        memcpy(dst + *pos, "null", 4); *pos += 4; dst[*pos] = 0;
        return true;
    }
    if (*pos + 2 >= cap) return false;
    dst[(*pos)++] = ']';
    dst[*pos] = 0;
    return true;
}

static uint64_t win_gpu_route_json(bool inventory, char *dst, size_t cap) {
    uint64_t luid = 0;
    char aname[256] = {0};
    int32_t warp = 0, opened = 0;
    int32_t has = blood_dxgi_adapter_info(&luid, aname, sizeof aname, &warp, &opened);
    char ajson[640] = "null";
    if (has) {
        char esc[512] = {0};
        size_t ep = 0;
        if (!win_json_esc(esc, sizeof esc, &ep, aname, strlen(aname))) return 0;
        uint32_t lo = (uint32_t)(luid & 0xffffffffULL);
        int32_t hi = (int32_t)(uint32_t)(luid >> 32);
        int aw = snprintf(ajson, sizeof ajson, "{\"luid\":[%u,%d],\"name\":\"%s\",\"warp\":%s}",
                          (unsigned)lo, (int)hi, esc, warp ? "true" : "false");
        if (aw <= 0 || (size_t)aw >= sizeof ajson) return 0;
    }
    bool lost = blood_dxgi_removed_reason() != 0 || blood_dxgi_is_retiring() != 0;
    const char *rjson = (has && opened && !lost) ? ajson : "null";
    const char *scomp = (has && opened && !lost) ? "\"fxc (precompiled)\"" : "null";
    int head = snprintf(dst, cap,
        "{\"session_type\":\"%s\",\"graphics_adapter\":%s,\"render_adapter\":%s,\"shader_compiler\":%s,\"display_devices\":",
        win_session_type(), ajson, rjson, scomp);
    if (head <= 0 || (size_t)head >= cap) return 0;
    size_t pos = (size_t)head;
    if (inventory) {
        if (!win_append_display_devices(dst, cap, &pos)) return 0;
    } else {
        if (pos + 5 >= cap) return 0;
        memcpy(dst + pos, "null", 4); pos += 4;
    }
    const char *tail = ",\"captures\":[],\"encoders\":[]}";
    size_t tlen = strlen(tail);
    if (pos + tlen >= cap) return 0;
    memcpy(dst + pos, tail, tlen);
    pos += tlen;
    dst[pos] = 0;
    return (uint64_t)pos;
}

uint64_t iso_os_info(const uint8_t *name, size_t n, uint8_t *dst, size_t cap) {
    if (!name || !n || !dst || !cap) return 0;
    SYSTEM_INFO si;
    GetSystemInfo(&si);
    uint32_t cores = si.dwNumberOfProcessors ? (uint32_t)si.dwNumberOfProcessors : 1u;
    if (n == 13 && memcmp(name, "keep_awake_on", 13) == 0) {
        EXECUTION_STATE prev = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        bool ok = prev != 0;
        int wrote = snprintf((char *)dst, cap, "{\"active\":%s,\"reason\":\"%s\"}",
                             ok ? "true" : "false",
                             ok ? "" : "Windows refused to hold the display awake.");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 14 && memcmp(name, "keep_awake_off", 14) == 0) {
        (void)SetThreadExecutionState(ES_CONTINUOUS);
        int wrote = snprintf((char *)dst, cap, "{\"active\":false,\"reason\":\"\"}");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 11 && memcmp(name, "power_state", 11) == 0) {
        SYSTEM_POWER_STATUS sps;
        bool bat = false, low = false;
        if (GetSystemPowerStatus(&sps)) {
            bat = sps.ACLineStatus == 0 && sps.BatteryFlag != 128 && sps.BatteryFlag != 255;
            low = sps.SystemStatusFlag == 1;
        }
        int wrote = snprintf((char *)dst, cap, "{\"battery\":%s,\"low_power\":%s,\"throttled\":false}",
                             bat ? "true" : "false", low ? "true" : "false");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 11 && memcmp(name, "gpu_adapter", 11) == 0) {
        uint64_t luid = 0;
        if (!blood_dxgi_adapter_info(&luid, NULL, 0, NULL, NULL) || !luid) {
            luid = blood_dxgi_adapter_luid();
        }
        if (!luid) return 0;
        uint32_t lo = (uint32_t)(luid & 0xffffffffULL);
        int32_t hi = (int32_t)(uint32_t)(luid >> 32);
        int wrote = snprintf((char *)dst, cap, "[%u,%d]", (unsigned)lo, (int)hi);
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 11 && memcmp(name, "windows_gpu", 11) == 0) {
        return win_gpu_route_json(false, (char *)dst, cap);
    }
    if (n == 21 && memcmp(name, "windows_gpu_inventory", 21) == 0) {
        return win_gpu_route_json(true, (char *)dst, cap);
    }
    if (n == 13 && memcmp(name, "process_usage", 13) == 0) {
        FILETIME cr, ex, kt, ut;
        if (!GetProcessTimes(GetCurrentProcess(), &cr, &ex, &kt, &ut)) return 0;
        uint64_t k = ((uint64_t)kt.dwHighDateTime << 32) | (uint64_t)kt.dwLowDateTime;
        uint64_t u = ((uint64_t)ut.dwHighDateTime << 32) | (uint64_t)ut.dwLowDateTime;
        uint64_t cpu_us = (k + u) / 10ULL;
        int wrote = snprintf((char *)dst, cap, "{\"cpu_us\":%llu,\"cores\":%u}",
                             (unsigned long long)cpu_us, (unsigned)cores);
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 12 && memcmp(name, "machine_info", 12) == 0) {
        char chip[128] = "unknown";
        DWORD bytes = (DWORD)sizeof(chip) - 1;
        if (RegGetValueA(HKEY_LOCAL_MACHINE,
                         "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0",
                         "ProcessorNameString", RRF_RT_REG_SZ, NULL, chip, &bytes) != ERROR_SUCCESS || !chip[0]) {
            snprintf(chip, sizeof chip, "unknown");
        }
        MEMORYSTATUSEX ms;
        ms.dwLength = sizeof ms;
        double mem_gb = GlobalMemoryStatusEx(&ms) ? (double)ms.ullTotalPhys / 1073741824.0 : 0.0;
        char chip_esc[256] = {0};
        size_t cp = 0;
        if (!win_json_esc(chip_esc, sizeof chip_esc, &cp, chip, strlen(chip))) return 0;
        int wrote = snprintf((char *)dst, cap,
            "{\"chip\":\"%s\",\"memory_gb\":%.2f,\"cores\":%u,\"os\":\"Windows\",\"hardware_encoders\":[],\"software_renderer\":%s}",
            chip_esc, mem_gb, (unsigned)cores, win_software_renderer() ? "true" : "false");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    return 0;
}

static volatile LONG emergency_wd_state = 0; /* 0 = idle, 1 = armed, 2 = disarmed */

static DWORD WINAPI emergency_wd_main(LPVOID arg) {
    ULONGLONG ms = (ULONGLONG)(uintptr_t)arg;
    ULONGLONG end = GetTickCount64() + ms;
    for (;;) {
        if (InterlockedCompareExchange(&emergency_wd_state, 0, 0) != 1) return 0;
        ULONGLONG now = GetTickCount64();
        if (now >= end) break;
        ULONGLONG rem = end - now;
        Sleep((DWORD)(rem > 100 ? 100 : rem));
    }
    if (InterlockedCompareExchange(&emergency_wd_state, 0, 0) == 1) {
        static const char msg[] = "isocastd: emergency finalization timed out; durable fragments retained\n";
        HANDLE err = GetStdHandle(STD_ERROR_HANDLE);
        if (err && err != INVALID_HANDLE_VALUE) {
            DWORD written = 0;
            (void)WriteFile(err, msg, (DWORD)(sizeof msg - 1), &written, NULL);
        }
        TerminateProcess(GetCurrentProcess(), 70);
    }
    return 0;
}

void iso_emergency_watchdog(uint32_t ms) {
    if (ms == 0) {
        InterlockedExchange(&emergency_wd_state, 2);
        return;
    }
    if (InterlockedCompareExchange(&emergency_wd_state, 1, 0) != 0) return;
    HANDLE th = CreateThread(NULL, 0, emergency_wd_main, (LPVOID)(uintptr_t)ms, 0, NULL);
    if (th) CloseHandle(th);
}
