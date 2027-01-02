// The UI and the frame reader use the same authenticated local endpoint.
// Windows has no Unix socket pair or fd watch in the window runner.
#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <commctrl.h>
#include <shlobj.h>
#include <aclapi.h>
#include <bcrypt.h>
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>
#include <io.h>
#include <fcntl.h>
#include <ctype.h>
#include "update_win.h"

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

static uint64_t pipe_fields(const char *src, size_t n, uint8_t *sid, size_t sid_cap,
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
 * Keep the process pinned across both server PID checks. */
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


// Windows stat synthesizes 0644. Restrict access at creation and verify the
// security descriptor on the open file, including on elevated desktops.
static bool private_acl(HANDLE file,PSID me) {
    PSECURITY_DESCRIPTOR sd=NULL;
    PSID owner=NULL;
    PACL acl=NULL;
    ACCESS_ALLOWED_ACE *ace=NULL;
    bool ok=GetSecurityInfo(file,SE_FILE_OBJECT,OWNER_SECURITY_INFORMATION|DACL_SECURITY_INFORMATION,
                            &owner,NULL,&acl,NULL,&sd)==ERROR_SUCCESS && owner && EqualSid(owner,me) &&
            acl && acl->AceCount==1 && GetAce(acl,0,(void **)&ace) &&
            ace->Header.AceType==ACCESS_ALLOWED_ACE_TYPE && EqualSid(&ace->SidStart,me) &&
            (ace->Mask&FILE_READ_DATA) && (ace->Mask&FILE_WRITE_DATA);
    if (sd) LocalFree(sd);
    return ok;
}

bool ish_private(const char *name,size_t n) {
    WCHAR path[4096];
    Identity self;
    PSID me=process_user(GetCurrentProcess(),&self);
    if (!me || !wide(name,n,path,4096)) return false;
    HANDLE h=CreateFileW(path,READ_CONTROL,FILE_SHARE_READ,NULL,OPEN_EXISTING,FILE_FLAG_OPEN_REPARSE_POINT,NULL);
    if (h==INVALID_HANDLE_VALUE) return false;
    bool ok=private_acl(h,me);
    CloseHandle(h);
    return ok;
}

uint32_t ish_save(const char *name,size_t n,const BYTE *text,size_t len) {
    WCHAR path[4096],temp[4150];
    Identity self;
    PSID me=process_user(GetCurrentProcess(),&self);
    DWORD buf[(sizeof(ACL)+sizeof(ACCESS_ALLOWED_ACE)+SECURITY_MAX_SID_SIZE+3)/4];
    PACL acl=(PACL)buf;
    SECURITY_DESCRIPTOR sd;
    SECURITY_ATTRIBUTES sa={sizeof sa,&sd,FALSE};
    uint64_t nonce;
    if (!me || !wide(name,n,path,4096) || len>MAXDWORD ||
        BCryptGenRandom(NULL,(PUCHAR)&nonce,sizeof nonce,BCRYPT_USE_SYSTEM_PREFERRED_RNG)<0 ||
        !InitializeAcl(acl,sizeof buf,ACL_REVISION) || !AddAccessAllowedAce(acl,ACL_REVISION,FILE_ALL_ACCESS,me) ||
        !InitializeSecurityDescriptor(&sd,SECURITY_DESCRIPTOR_REVISION) ||
        !SetSecurityDescriptorOwner(&sd,me,FALSE) || !SetSecurityDescriptorDacl(&sd,TRUE,acl,FALSE) ||
        !SetSecurityDescriptorControl(&sd,SE_DACL_PROTECTED,SE_DACL_PROTECTED)) return ERROR_ACCESS_DENIED;
    swprintf(temp,ARRAYSIZE(temp),L"%ls.%016llx.new",path,(unsigned long long)nonce);
    HANDLE h=CreateFileW(temp,GENERIC_WRITE|READ_CONTROL,0,&sa,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,NULL);
    if (h==INVALID_HANDLE_VALUE) return GetLastError();
    DWORD done=0;
    bool ok=private_acl(h,me) && WriteFile(h,text,(DWORD)len,&done,NULL) && done==len && FlushFileBuffers(h);
    DWORD error=ok?ERROR_SUCCESS:GetLastError();
    CloseHandle(h);
    if (ok && MoveFileExW(temp,path,MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)) return 0;
    if (ok) error=GetLastError();
    DeleteFileW(temp);
    return error?error:ERROR_WRITE_FAULT;
}

static bool digest(const void *p, size_t n, WCHAR hex[65]) {
    BYTE bytes[32];
    if (BCryptHash(BCRYPT_SHA256_ALG_HANDLE, NULL, 0, (PUCHAR)p, (ULONG)n, bytes, sizeof bytes) < 0) return false;
    for (size_t i=0; i<sizeof bytes; i++) swprintf(hex+2*i, 3, L"%02x", bytes[i]);
    return true;
}

static bool endpoint(const char *s, size_t n, WCHAR path[256]) {
    if (n >= 9 && !_strnicmp(s, "\\\\.\\pipe\\", 9))
        return wide(s, n, path, 256) && pipe_name(path);
    BYTE sid[80], folded[32768], buf[33000];
    uint64_t count = pipe_fields(s,n,sid,sizeof sid,folded,sizeof folded);
    if (!count || count == UINT64_MAX) return false;
    uint64_t a = count>>32, b = (uint32_t)count;
    const char domain[] = "isocast.local-pipe\0v2";
    size_t pos = sizeof domain;
    memcpy(buf, domain, pos);
    memcpy(buf+pos, &a, 8); pos+=8;
    memcpy(buf+pos, sid, a); pos+=a;
    memcpy(buf+pos, &b, 8); pos+=8;
    memcpy(buf+pos, folded, b); pos+=b;
    WCHAR hash[65];
    return digest(buf, pos, hash) && swprintf(path, 256, L"\\\\.\\pipe\\isocast-%ls", hash) > 0;
}

bool ish_owned_map(HANDLE map) {
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    return me && owned(map, SE_KERNEL_OBJECT, me);
}

HANDLE ish_channel(const char *s, size_t n, DWORD expected, DWORD *server) {
    WCHAR path[256];
    if (!endpoint(s,n,path)) { SetLastError(ERROR_INVALID_NAME); return NULL; }
    HANDLE h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                          SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    if (h == INVALID_HANDLE_VALUE) return NULL;
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    HANDLE pin = me && owned(h, SE_FILE_OBJECT, me) ? peer_process(h, me, server) : NULL;
    DWORD mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    bool ok = pin && (!expected || expected == *server) && SetNamedPipeHandleState(h, &mode, NULL, NULL);
    if (pin) CloseHandle(pin);
    if (!ok) { CloseHandle(h); SetLastError(ERROR_ACCESS_DENIED); return NULL; }
    return h;
}

static int descriptor(HANDLE h) {
    if (!h || h == INVALID_HANDLE_VALUE) return -1;
    int fd = _open_osfhandle((intptr_t)h, _O_BINARY | _O_RDWR | _O_NOINHERIT);
    if (fd < 0) CloseHandle(h);
    return fd;
}

int32_t ish_pipe_open(const char *s, size_t n) {
    DWORD pid;
    ish_update_bind(s, n);
    HANDLE h = ish_channel(s,n,0,&pid);
    if (!h) return GetLastError() == ERROR_FILE_NOT_FOUND ? -2 : -1;
    return descriptor(h);
}

int32_t ish_pipe_close(int32_t fd) { return _close(fd); }

int32_t ish_pipe_pair(int32_t *out) {
    WCHAR path[128];
    uint64_t key[2];
    if (!out || BCryptGenRandom(NULL, (PUCHAR)key, sizeof key, BCRYPT_USE_SYSTEM_PREFERRED_RNG) < 0) return -1;
    swprintf(path, ARRAYSIZE(path), L"\\\\.\\pipe\\isocast-ui-%016llx%016llx",
             (unsigned long long)key[0], (unsigned long long)key[1]);
    HANDLE a = CreateNamedPipeW(path, PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 16384, 16384, 0, NULL);
    if (a == INVALID_HANDLE_VALUE) return -1;
    HANDLE b = CreateFileW(path, GENERIC_READ|GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                           SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    ULONG peer;
    DWORD mode = PIPE_NOWAIT;
    if (b == INVALID_HANDLE_VALUE || !GetNamedPipeClientProcessId(a,&peer) || peer != GetCurrentProcessId() ||
        !SetNamedPipeHandleState(b, &mode, NULL, NULL)) {
        if (b != INVALID_HANDLE_VALUE) CloseHandle(b);
        CloseHandle(a);
        return -1;
    }
    int first = descriptor(a);
    *out = descriptor(b);
    if (first >= 0 && *out >= 0) return first;
    if (first >= 0) _close(first);
    if (*out >= 0) _close(*out);
    return -1;
}

int32_t ish_pipe_read(int32_t fd, BYTE *buf, size_t n) {
    DWORD got = 0;
    HANDLE h = (HANDLE)_get_osfhandle(fd);
    if (ReadFile(h, buf, (DWORD)min(n,65536), &got, NULL)) return (int32_t)got;
    DWORD e = GetLastError();
    return e == ERROR_NO_DATA ? -2 : e == ERROR_BROKEN_PIPE ? 0 : -1;
}

int32_t ish_pipe_write(int32_t fd, const BYTE *buf, size_t n) {
    DWORD sent = 0;
    HANDLE h = (HANDLE)_get_osfhandle(fd);
    if (WriteFile(h, buf, (DWORD)min(n,16384), &sent, NULL)) return sent ? (int32_t)sent : -2;
    return GetLastError() == ERROR_PIPE_BUSY ? -2 : -1;
}

static int events = -1;
static HANDLE worker, quit, wake;
static SRWLOCK lock = SRWLOCK_INIT;
static char pending[16384];
static bool identity;
static HWND window;
static HMENU menu;
static unsigned entries;

static void say(const char *line) {
    if (events < 0) return;
    AcquireSRWLockExclusive(&lock);
    ish_pipe_write(events, (const BYTE *)line, strlen(line));
    ReleaseSRWLockExclusive(&lock);
}

static bool program_dir(WCHAR path[4096]) {
    DWORD n = GetModuleFileNameW(NULL, path, 4096);
    if (!n || n >= 4096) return false;
    WCHAR *last = wcsrchr(path, '\\');
    if (!last) return false;
    *last = 0;
    return true;
}

static bool state_dir(WCHAR path[4096]) {
    DWORD n = GetEnvironmentVariableW(L"LOCALAPPDATA", path, 4096);
    if (!n && FAILED(SHGetFolderPathW(NULL, CSIDL_LOCAL_APPDATA, NULL, SHGFP_TYPE_CURRENT, path))) return false;
    if (n >= 4096 || wcslen(path) > 4086) return false;
    wcscat(path,L"\\Isocast");
    return SHCreateDirectoryExW(NULL,path,NULL) == ERROR_SUCCESS || GetFileAttributesW(path) != INVALID_FILE_ATTRIBUTES;
}

// Resources (including fonts\) are next to the executable.
uint32_t ish_desktop_folder(uint32_t which, char *out, size_t cap) {
    WCHAR path[4096];
    if (!cap || cap > INT_MAX || !(which == 2 ? state_dir(path) : program_dir(path))) return 0;
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, path, -1, out, (int)cap, NULL, NULL);
    return n > 0 ? (uint32_t)n-1 : 0;
}

// Allow drive-rooted paths and full UNC file names. Never resolve a
// drive-relative name, a rooted name on the current drive, or a device.
static bool engine_path(const WCHAR *path) {
    if (wcschr(path, L'"')) return false;
    if (disk_path(path)) return true;
    if (wcsncmp(path, L"\\\\", 2)) return false;
    const WCHAR *server = path + 2;
    if (!wcsncmp(server, L"?\\UNC\\", 6)) server += 6;
    if (!*server || *server == L'.' || *server == L'?' || wcschr(server, L'/') || wcschr(server, L':')) return false;
    const WCHAR *share = wcschr(server, L'\\');
    if (!share || share == server) return false;
    const WCHAR *file = wcschr(share + 1, L'\\');
    return file && file > share + 1 && file[1];
}

static bool engine(WCHAR path[4096]) {
    DWORD n = GetEnvironmentVariableW(L"ISOCAST_DAEMON", path, 4096);
    if (n) return n < 4096 && engine_path(path);
    if (!program_dir(path) || wcslen(path) > 4070) return false;
    size_t len = wcslen(path);
    wcscpy(path+len,L"\\isocastd-blood.exe");
    if (GetFileAttributesW(path) == INVALID_FILE_ATTRIBUTES) wcscpy(path+len,L"\\isocastd.exe");
    return GetFileAttributesW(path) != INVALID_FILE_ATTRIBUTES;
}

static void json_escape_utf8(const char *src, char *dst, size_t cap) {
    size_t w = 0;
    for (const unsigned char *p = (const unsigned char *)src; *p && w + 2 < cap; ++p) {
        if (*p == '"' || *p == '\\') {
            if (w + 3 >= cap) break;
            dst[w++] = '\\';
            dst[w++] = (char)*p;
        } else if (*p >= 0x20) {
            dst[w++] = (char)*p;
        }
    }
    dst[w] = '\0';
}

/* Build a UTF-16LE environment block without ISOCAST_BOOTSTRAP_LOG and, when
 * override_sock is non-NULL, replacing ISOCAST_SOCKET with override_sock. */
static WCHAR *desk_build_env_w(const WCHAR *override_sock) {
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

static void ask_identity(void) {
    WCHAR path[4096], args[4200], bad_sock[4200];
    if (!engine(path)) { say("identity {\"error\":\"missing\"}\n"); return; }
    WCHAR resolved[4096];
    const WCHAR *canon_w = path;
    HANDLE fh = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            NULL, OPEN_EXISTING, 0, NULL);
    if (fh != INVALID_HANDLE_VALUE) {
        DWORD rlen = GetFinalPathNameByHandleW(fh, resolved, ARRAYSIZE(resolved), FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
        CloseHandle(fh);
        if (rlen > 0 && rlen < ARRAYSIZE(resolved)) canon_w = resolved;
    }
    char canon_utf8[4096] = {0}, esc_path[8192] = {0};
    int ulen = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, canon_w, -1, canon_utf8, (int)sizeof canon_utf8, NULL, NULL);
    if (ulen > 0) json_escape_utf8(canon_utf8, esc_path, sizeof esc_path);

    /* Impossible socket path inside the regular executable file so a legacy
     * engine ignoring --build-identity cannot bind a live endpoint. */
    swprintf(bad_sock, ARRAYSIZE(bad_sock), L"%ls\\probe.sock", path);
    WCHAR *env = desk_build_env_w(bad_sock);
    if (!env) { say("identity {\"error\":\"failed\"}\n"); return; }

    swprintf(args, ARRAYSIZE(args), L"\"%ls\" --build-identity", path);
    SECURITY_ATTRIBUTES sa = {sizeof sa,NULL,TRUE};
    HANDLE rx, tx;
    if (!CreatePipe(&rx,&tx,&sa,4096)) { free(env); say("identity {\"error\":\"failed\"}\n"); return; }
    STARTUPINFOEXW si = {0};
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdOutput = tx;
    PROCESS_INFORMATION pi = {0};
    SIZE_T size = 0;
    InitializeProcThreadAttributeList(NULL,1,0,&size);
    si.lpAttributeList = malloc(size);
    bool init = si.lpAttributeList && InitializeProcThreadAttributeList(si.lpAttributeList,1,0,&size);
    if (init && UpdateProcThreadAttribute(si.lpAttributeList,0,PROC_THREAD_ATTRIBUTE_HANDLE_LIST,&tx,sizeof tx,NULL,NULL))
        CreateProcessW(path,args,NULL,NULL,TRUE,CREATE_NO_WINDOW|CREATE_UNICODE_ENVIRONMENT|EXTENDED_STARTUPINFO_PRESENT,env,NULL,&si.StartupInfo,&pi);
    if (init) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    free(env);
    CloseHandle(tx);
    if (pi.hProcess) {
        HANDLE wait[] = {quit, pi.hProcess};
        DWORD code, n = 0;
        if (WaitForMultipleObjects(2,wait,FALSE,5000) != WAIT_OBJECT_0+1) {
            TerminateProcess(pi.hProcess,1);
            say("identity {\"error\":\"timeout\"}\n");
        } else if (!GetExitCodeProcess(pi.hProcess,&code) || code != 0) {
            say("identity {\"error\":\"failed\"}\n");
        } else if (PeekNamedPipe(rx,NULL,0,NULL,&n,NULL) && n && n < 2000) {
            char raw[2048] = {0};
            if (ReadFile(rx,raw,n,&n,NULL)) {
                raw[n] = 0;
                char *s = raw;
                while (*s == ' ' || *s == '\t' || *s == '\r' || *s == '\n') ++s;
                size_t slen = strcspn(s, "\r\n");
                while (slen > 0 && s[slen - 1] == ' ') --slen;
                s[slen] = 0;
                if (*s == '{' && slen >= 2 && s[slen - 1] == '}') {
                    char line[10500];
                    snprintf(line, sizeof line, "identity {\"build\":%s,\"path\":\"%s\",\"bundle_build\":\"\"}\n", s, esc_path);
                    say(line);
                } else {
                    say("identity {\"error\":\"invalid\"}\n");
                }
            } else {
                say("identity {\"error\":\"invalid\"}\n");
            }
        } else {
            say("identity {\"error\":\"invalid\"}\n");
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    } else {
        say("identity {\"error\":\"failed\"}\n");
    }
    CloseHandle(rx);
}

static HANDLE engine_lock(const char *socket, const WCHAR *suffix) {
    WCHAR path[4096];
    if (!wide(socket,strlen(socket),path,4096)) return NULL;
    if (pipe_name(path)) {
        WCHAR dir[4096], hash[65];
        char lower[256];
        size_t n = strlen(socket);
        if (n >= sizeof lower || !state_dir(dir)) return NULL;
        for (size_t i=0;i<n;i++) lower[i] = (char)tolower((unsigned char)socket[i]);
        if (!digest(lower,n,hash) || wcslen(dir) > 4000) return NULL;
        swprintf(path,ARRAYSIZE(path),L"%ls\\pipe-%ls.sock",dir,hash);
    }
    for (WCHAR *p=path; *p; p++) if (*p == '/') *p = '\\';
    if (!disk_path(path) || wcslen(path) > 4070) return NULL;
    WCHAR *leaf = wcsrchr(path,'\\');
    if (!leaf || !leaf[1]) return NULL;
    *leaf = 0;
    if (leaf > path+2) SHCreateDirectoryExW(NULL,path,NULL);
    *leaf = '\\';
    WCHAR *ext = wcsrchr(leaf,'.');
    wcscpy(ext && ext != leaf + 1 ? ext : path+wcslen(path), suffix);
    HANDLE h = CreateFileW(path,GENERIC_READ | GENERIC_WRITE,FILE_SHARE_READ | FILE_SHARE_WRITE,
                           NULL,OPEN_ALWAYS,FILE_FLAG_OPEN_REPARSE_POINT,NULL);
    if (h == INVALID_HANDLE_VALUE) return NULL;
    BY_HANDLE_FILE_INFORMATION info;
    OVERLAPPED off = {0};
    if (GetFileInformationByHandle(h,&info) && !(info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) &&
        info.nNumberOfLinks == 1 && LockFileEx(h,LOCKFILE_EXCLUSIVE_LOCK|LOCKFILE_FAIL_IMMEDIATELY,0,MAXDWORD,MAXDWORD,&off))
        return h;
    CloseHandle(h);
    return NULL;
}

// Both engines encode a successful shutdown_if_idle as this one unit
// result. Never infer success from EOF, a substring or a missing error.
// Use the original authenticated, nonblocking connection through hangup.
static bool idle_reply(int fd) {
    static const BYTE request[] =
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown_if_idle\",\"by\":\"isocast-ui\"}\n";
    static const BYTE accepted[] = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n";
    ULONGLONG start = GetTickCount64();
    size_t sent = 0;
    while (sent < sizeof request - 1) {
        if (GetTickCount64() - start >= 5000) return false;
        int n = ish_pipe_write(fd, request + sent, sizeof request - 1 - sent);
        if (n == -2) { Sleep(20); continue; }
        if (n <= 0) return false;
        sent += (size_t)n;
    }
    size_t used = 0;
    BYTE reply[sizeof accepted];
    while (used < sizeof accepted - 1) {
        if (GetTickCount64() - start >= 45000) return false;
        int n = ish_pipe_read(fd, reply + used, sizeof reply - used);
        if (n == -2) { Sleep(50); continue; }
        if (n <= 0) return false;
        used += (size_t)n;
        if (used >= sizeof accepted || memcmp(reply, accepted, used)) return false;
    }

    HANDLE pipe = (HANDLE)_get_osfhandle(fd);
    start = GetTickCount64();
    while (GetTickCount64() - start < 45000) {
        DWORD pending_bytes;
        if (!PeekNamedPipe(pipe, NULL, 0, NULL, &pending_bytes, NULL)) {
            DWORD e = GetLastError();
            return e == ERROR_BROKEN_PIPE || e == ERROR_PIPE_NOT_CONNECTED || e == ERROR_HANDLE_EOF;
        }
        if (pending_bytes) return false;
        Sleep(50);
    }
    return false;
}

// Keep the same launch lock used below while the UI notices the disconnect.
// Only a missing pipe AND an unheld instance lock mean no engine is running.
HANDLE ish_stop_for_update(const char *socket) {
    HANDLE gate = engine_lock(socket, L".launch.lock");
    if (!gate) return NULL;
    int fd = ish_pipe_open(socket, strlen(socket));
    if (fd == -2) {
        HANDLE instance = engine_lock(socket, L".lock");
        if (instance) { CloseHandle(instance); return gate; }
    } else if (fd >= 0) {
        bool stopped = idle_reply(fd);
        ish_pipe_close(fd);
        if (stopped) return gate;
    }
    CloseHandle(gate);
    return NULL;
}

void ish_update_quit(void) { say("update-quit\n"); }

static bool spawn_daemon_breakaway(const WCHAR *path, PROCESS_INFORMATION *pi, DWORD *err_out) {
    if (err_out) *err_out = 0;
    WCHAR args[4104];
    swprintf(args, ARRAYSIZE(args), L"\"%ls\"", path);
    HANDLE nul = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE,
                             FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    if (nul == INVALID_HANDLE_VALUE) { if (err_out) *err_out = GetLastError(); return false; }
    HANDLE nul_inh = NULL;
    BOOL dup_ok = DuplicateHandle(GetCurrentProcess(), nul, GetCurrentProcess(),
                                  &nul_inh, 0, TRUE, DUPLICATE_SAME_ACCESS);
    DWORD dup_err = dup_ok ? 0 : GetLastError();
    CloseHandle(nul);
    if (!dup_ok || !nul_inh) { if (err_out) *err_out = dup_err; return false; }

    SIZE_T size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &size);
    LPPROC_THREAD_ATTRIBUTE_LIST attrs = size ? (LPPROC_THREAD_ATTRIBUTE_LIST)malloc(size) : NULL;
    bool attr_ok = attrs && InitializeProcThreadAttributeList(attrs, 1, 0, &size) &&
                   UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                             &nul_inh, sizeof nul_inh, NULL, NULL);
    DWORD err = attr_ok ? 0 : GetLastError();
    WCHAR *env = attr_ok ? desk_build_env_w(NULL) : NULL;
    if (attr_ok && !env) err = GetLastError();
    bool ok = false;
    if (attr_ok && env) {
        STARTUPINFOEXW si = {0};
        si.StartupInfo.cb = sizeof si;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = nul_inh;
        si.StartupInfo.hStdOutput = nul_inh;
        si.StartupInfo.hStdError = nul_inh;
        si.lpAttributeList = attrs;
        ok = CreateProcessW(path, args, NULL, NULL, TRUE,
                            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB |
                                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                            env, NULL, &si.StartupInfo, pi) != 0;
        if (!ok) err = GetLastError();
    }
    if (env) free(env);
    if (attrs) {
        if (attr_ok) DeleteProcThreadAttributeList(attrs);
        free(attrs);
    }
    CloseHandle(nul_inh);
    if (!ok && err_out) *err_out = err;
    return ok;
}

static void launch(const char *socket) {
    say("engine starting\n");
    HANDLE file = engine_lock(socket, L".launch.lock");
    if (!file) return; // A concurrent launcher holds the lock; relink will retry.
    WCHAR path[4096];
    PROCESS_INFORMATION pi = {0};
    char err_msg[160];
    const char *outcome = "engine down The local engine did not answer\n";
    for (unsigned attempt=0;attempt<400 && WaitForSingleObject(quit,0)==WAIT_TIMEOUT;attempt++) {
        DWORD pid;
        HANDLE h = ish_channel(socket,strlen(socket),0,&pid);
        if (h) { CloseHandle(h); outcome="engine up\n"; break; }
        if (!attempt) {
            if (!engine(path)) {
                outcome = GetEnvironmentVariableW(L"ISOCAST_DAEMON", NULL, 0)
                    ? "engine down ISOCAST_DAEMON must be an absolute path to an executable\n"
                    : "engine down Cannot find the engine beside Isocast\n";
                break;
            }
            DWORD spawn_err = 0;
            if (!spawn_daemon_breakaway(path, &pi, &spawn_err)) {
                if (spawn_err) {
                    snprintf(err_msg, sizeof err_msg,
                             "engine down Cannot start the local engine (Windows error %lu); open Isocast directly\n",
                             (unsigned long)spawn_err);
                    outcome = err_msg;
                } else {
                    outcome = "engine down Cannot start the local engine; open Isocast directly\n";
                }
                break;
            }
            CloseHandle(pi.hThread);
        }
        if (WaitForSingleObject(pi.hProcess,50) != WAIT_TIMEOUT) break;
    }
    if (pi.hProcess) CloseHandle(pi.hProcess);
    CloseHandle(file);
    say(outcome);
}

static DWORD WINAPI dispatch(void *unused) {
    (void)unused;
    HANDLE wait[] = {quit,wake};
    while (WaitForMultipleObjects(2,wait,FALSE,INFINITE)==WAIT_OBJECT_0+1) {
        char socket[sizeof pending];
        AcquireSRWLockExclusive(&lock);
        strcpy(socket,pending);
        *pending = 0;
        bool check = identity;
        identity = false;
        ReleaseSRWLockExclusive(&lock);
        if (*socket) launch(socket);
        if (check) ask_identity();
    }
    return 0;
}

void ish_engine_identity(void) {
    if (!worker) return;
    AcquireSRWLockExclusive(&lock);
    identity = true;
    ReleaseSRWLockExclusive(&lock);
    SetEvent(wake);
}

void ish_engine_start(const char *socket,size_t n) {
    if (!worker || !n || n>=sizeof pending || memchr(socket,0,n)) return;
    AcquireSRWLockExclusive(&lock);
    memcpy(pending,socket,n);
    pending[n] = 0;
    ReleaseSRWLockExclusive(&lock);
    SetEvent(wake);
}

// How the pointer slants over a corner's handle, and whether number pad and media keys are listened for.
static uint32_t slant;
static bool listening, quiet;

// The number pad says its digits as arrows and the like with Num Lock off. Those have no
// extended bit, which the keys they're named after do.
static const char *spare_key(WPARAM key, LPARAM l) {
    static const char *const digits[] = {"numpad_0","numpad_1","numpad_2","numpad_3","numpad_4","numpad_5","numpad_6","numpad_7","numpad_8","numpad_9"};
    const bool extended = (l & (1L<<24)) != 0;
    if (key >= VK_NUMPAD0 && key <= VK_NUMPAD9) return digits[key-VK_NUMPAD0];
    switch (key) {
        case VK_DECIMAL: return "numpad_decimal";
        case VK_MULTIPLY: return "numpad_multiply";
        case VK_ADD: return "numpad_plus";
        case VK_SUBTRACT: return "numpad_minus";
        case VK_DIVIDE: return "numpad_divide";
        case VK_RETURN: return extended ? "numpad_enter" : NULL;
        case VK_MEDIA_PLAY_PAUSE: return "media_play_pause";
        case VK_MEDIA_NEXT_TRACK: return "media_next";
        case VK_MEDIA_PREV_TRACK: return "media_previous";
        case VK_VOLUME_UP: return "media_volume_up";
        case VK_VOLUME_DOWN: return "media_volume_down";
        case VK_VOLUME_MUTE: return "media_mute";
    }
    if (extended) return NULL;
    switch (key) {
        case VK_INSERT: return digits[0];
        case VK_END: return digits[1];
        case VK_DOWN: return digits[2];
        case VK_NEXT: return digits[3];
        case VK_LEFT: return digits[4];
        case VK_CLEAR: return digits[5];
        case VK_RIGHT: return digits[6];
        case VK_HOME: return digits[7];
        case VK_UP: return digits[8];
        case VK_PRIOR: return digits[9];
        case VK_DELETE: return "numpad_decimal";
    }
    return NULL;
}

static bool heard(UINT msg, WPARAM w, LPARAM l) {
    // The character a key that was taken would have typed comes right after it.
    if (msg == WM_CHAR || msg == WM_SYSCHAR) { const bool was = quiet; quiet = false; return was; }
    if (msg != WM_KEYDOWN && msg != WM_SYSKEYDOWN) return false;
    quiet = false;
    const char *name = listening ? spare_key(w,l) : NULL;
    if (!name) return false;
    const int mods = (GetKeyState(VK_CONTROL) < 0 ? 1 : 0)|(GetKeyState(VK_MENU) < 0 ? 2 : 0)|(GetKeyState(VK_SHIFT) < 0 ? 4 : 0)|(GetKeyState(VK_LWIN) < 0 || GetKeyState(VK_RWIN) < 0 ? 8 : 0);
    char line[48];
    snprintf(line,sizeof line,"key %s %d\n",name,mods);
    say(line);
    quiet = true;
    return true;
}

static LRESULT CALLBACK menu_proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l, UINT_PTR id, DWORD_PTR data) {
    (void)data;
    if (slant && msg == WM_SETCURSOR && LOWORD(l) == HTCLIENT) {
        SetCursor(LoadCursorW(NULL,slant == 1 ? IDC_SIZENWSE : IDC_SIZENESW));
        return TRUE;
    }
    if (heard(msg,w,l)) return 0;
    if (msg == WM_NCDESTROY) {
        RemoveWindowSubclass(hwnd,menu_proc,id);
        window = NULL;
        menu = NULL;
    }
    if (msg == WM_SYSCOMMAND && w >= 0x1100 && w < 0x1100+16*entries) {
        unsigned pos = (unsigned)(w-0x1100)/16;
        static const char *commands[] = {"menu palette\n","menu edit\n","menu lock\n","menu daylight\n","menu settings\n"};
        if (pos < ARRAYSIZE(commands)) say(commands[pos]);
        else {
            char line[32];
            snprintf(line,sizeof line,"layout %u\n", pos-(unsigned)ARRAYSIZE(commands));
            say(line);
        }
        return 0;
    }
    return DefSubclassProc(hwnd,msg,w,l);
}

// `way`: 1 from the top left down, 2 from the bottom left up, 0 the window's own pointer again.
void ish_desktop_slant(uint32_t way) {
    if (way == slant) return;
    slant = way;
    if (window) PostMessageW(window,WM_SETCURSOR,(WPARAM)window,MAKELPARAM(HTCLIENT,WM_MOUSEMOVE));
}

void ish_desktop_listen(uint32_t on) { listening = on != 0; }

void ish_desktop_window(HWND hwnd) {
    if (window && IsWindow(window)) {
        RemoveWindowSubclass(window,menu_proc,1);
        GetSystemMenu(window,TRUE);
    }
    window = hwnd;
    menu = NULL;
    if (window && SetWindowSubclass(window,menu_proc,1,0)) {
        menu = CreatePopupMenu();
        if (!AppendMenuW(GetSystemMenu(window,FALSE),MF_POPUP,(UINT_PTR)menu,L"Isocast")) {
            if (menu) DestroyMenu(menu);
            menu = NULL;
        }
    }
}

void ish_desktop_menus(const char *words,size_t n) {
    if (!menu) return;
    while (GetMenuItemCount(menu)>0) DeleteMenu(menu,0,MF_BYPOSITION);
    static const WCHAR *names[] = {L"Commands",L"Edit layout",L"Lock layout",L"Daylight",L"Settings"};
    for (entries=0;entries<ARRAYSIZE(names);entries++) AppendMenuW(menu,MF_STRING,0x1100+16*entries,names[entries]);
    const char *end = words+n, *p = memchr(words,'\n',n);
    while (p && entries<14) {
        p++;
        const char *q = memchr(p,'\n',(size_t)(end-p));
        WCHAR label[256];
        if (!wide(p,(size_t)((q?q:end)-p),label,256)) break;
        AppendMenuW(menu,MF_STRING,0x1100+16*entries++,label);
        p = q;
    }
}

uint32_t ish_desktop_updates(uint32_t ask) { return events < 0 ? 0 : ish_updates(ask); }

void ish_desktop_look(uint32_t flags,uint32_t layout) {
    ish_update_busy((flags & 4u) != 0);
    if (!menu) return;
    for (unsigned i=1;i<=2;i++) CheckMenuItem(menu,i,MF_BYPOSITION|((flags&(1u<<(i-1)))?MF_CHECKED:MF_UNCHECKED));
    if (entries > 5 && layout < entries-5) CheckMenuRadioItem(menu,5,entries-1,5+layout,MF_BYPOSITION);
}

void ish_proc_stop_all(void);

void ish_desktop_close(void) {
    ish_proc_stop_all();
    if (worker) SetEvent(quit);
    // Mark updates off and join SDK callbacks before closing worker or wake.
    ish_update_close();
    if (worker) { WaitForSingleObject(worker,INFINITE); CloseHandle(worker); }
    if (quit) CloseHandle(quit);
    if (wake) CloseHandle(wake);
    worker = quit = wake = NULL;
    events = -1;
    ish_desktop_window(NULL);
}

void ish_desktop_open(int32_t fd) {
    events = fd;
    quit = CreateEventW(NULL,TRUE,FALSE,NULL);
    wake = CreateEventW(NULL,FALSE,FALSE,NULL);
    if (quit && wake) worker = CreateThread(NULL,0,dispatch,NULL,0,NULL);
    if (!worker) ish_desktop_close();
}
// --- Projector child process primitives (portable ABI with macOS & Linux). ---

enum { ISH_PROC_MAX = 32 };

typedef struct {
    int32_t handle;
    HANDLE proc;
    HANDLE stdin_wr;
    bool active;
    bool exited;
    bool stopping;
    int32_t exit_code;
} IshProc;

static IshProc g_procs[ISH_PROC_MAX];
static uint32_t g_proc_gen = 1;
static SRWLOCK g_proc_lock = SRWLOCK_INIT;

static IshProc *proc_find_locked(int32_t handle) {
    if (handle <= 0) return NULL;
    uint32_t idx = (uint32_t)((handle - 1) & 63);
    if (idx >= ISH_PROC_MAX) return NULL;
    IshProc *p = &g_procs[idx];
    return (p->active && p->handle == handle) ? p : NULL;
}

uint32_t ish_proc_executable(const char *path, size_t len) {
    WCHAR wpath[4096];
    if (!path || !wide(path, len, wpath, (int)ARRAYSIZE(wpath))) return 0u;
    DWORD attr = GetFileAttributesW(wpath);
    return (attr != INVALID_FILE_ATTRIBUTES && !(attr & FILE_ATTRIBUTE_DIRECTORY)) ? 1u : 0u;
}

static bool append_quoted_arg(WCHAR *dst, size_t cap, size_t *pos, const WCHAR *arg) {
    if (*pos > 0) {
        if (*pos + 1 >= cap) return false;
        dst[(*pos)++] = L' ';
    }
    if (*pos + 1 >= cap) return false;
    dst[(*pos)++] = L'"';
    size_t slashes = 0;
    for (const WCHAR *p = arg; *p; p++) {
        if (*p == L'\\') {
            slashes++;
        } else if (*p == L'"') {
            if (*pos + slashes * 2 + 2 >= cap) return false;
            for (size_t i = 0; i < slashes * 2 + 1; i++) dst[(*pos)++] = L'\\';
            dst[(*pos)++] = L'"';
            slashes = 0;
        } else {
            if (*pos + slashes + 1 >= cap) return false;
            for (size_t i = 0; i < slashes; i++) dst[(*pos)++] = L'\\';
            dst[(*pos)++] = *p;
            slashes = 0;
        }
    }
    if (*pos + slashes * 2 + 2 >= cap) return false;
    for (size_t i = 0; i < slashes * 2; i++) dst[(*pos)++] = L'\\';
    dst[(*pos)++] = L'"';
    dst[*pos] = 0;
    return true;
}

static WCHAR *proc_build_env_w(const WCHAR *id, const WCHAR *sock, const WCHAR *prefs) {
    LPWCH base = GetEnvironmentStringsW();
    if (!base) return NULL;
    size_t cap = 4096;
    for (const WCHAR *p = base; *p; p += wcslen(p) + 1) cap += wcslen(p) + 1;
    cap += (id ? wcslen(id) : 0) + (sock ? wcslen(sock) : 0) + (prefs ? wcslen(prefs) : 0) + 128;
    WCHAR *block = calloc(cap, sizeof(WCHAR));
    if (!block) { FreeEnvironmentStringsW(base); return NULL; }
    size_t pos = 0;
    for (const WCHAR *p = base; *p; p += wcslen(p) + 1) {
        if (!_wcsnicmp(p, L"ISOCAST_ENGINE=", 15)) continue;
        if (!_wcsnicmp(p, L"ISOCAST_PROJECTOR_ID=", 21)) continue;
        if (sock && *sock && !_wcsnicmp(p, L"ISOCAST_SOCKET=", 15)) continue;
        if (prefs && *prefs && !_wcsnicmp(p, L"ISOCAST_UI_PREFS=", 17)) continue;
        size_t n = wcslen(p) + 1;
        if (pos + n + 1 >= cap) break;
        memcpy(block + pos, p, n * sizeof(WCHAR));
        pos += n;
    }
    FreeEnvironmentStringsW(base);
    if (id && *id) {
        int n = swprintf(block + pos, cap - pos - 1, L"ISOCAST_PROJECTOR_ID=%ls", id);
        if (n > 0) pos += (size_t)n + 1;
    }
    if (sock && *sock) {
        int n = swprintf(block + pos, cap - pos - 1, L"ISOCAST_SOCKET=%ls", sock);
        if (n > 0) pos += (size_t)n + 1;
    }
    if (prefs && *prefs) {
        int n = swprintf(block + pos, cap - pos - 1, L"ISOCAST_UI_PREFS=%ls", prefs);
        if (n > 0) pos += (size_t)n + 1;
    }
    block[pos] = 0;
    return block;
}

typedef struct {
    int32_t handle;
    HANDLE proc;
} WinProcWait;

static DWORD WINAPI win_proc_reaper(LPVOID param) {
    WinProcWait *w = (WinProcWait *)param;
    int32_t handle = w->handle;
    HANDLE proc = w->proc;
    free(w);
    WaitForSingleObject(proc, INFINITE);
    DWORD code = 0;
    GetExitCodeProcess(proc, &code);
    bool notify = false;
    HANDLE wr = NULL;
    AcquireSRWLockExclusive(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p) {
        wr = p->stdin_wr;
        p->stdin_wr = NULL;
        p->proc = NULL;
        p->exited = true;
        p->exit_code = (int32_t)code;
        if (p->stopping) p->active = false;
        else notify = true;
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    if (wr) CloseHandle(wr);
    CloseHandle(proc);
    if (notify) {
        char line[64];
        snprintf(line, sizeof line, "projector-exit %d %d\n", handle, (int32_t)code);
        say(line);
    }
    return 0;
}

static DWORD WINAPI win_proc_stopper(LPVOID param) {
    int32_t handle = (int32_t)(intptr_t)param;
    for (int step = 0; step < 80; step++) {
        bool gone = false;
        AcquireSRWLockExclusive(&g_proc_lock);
        IshProc *q = proc_find_locked(handle);
        gone = (!q || q->exited);
        ReleaseSRWLockExclusive(&g_proc_lock);
        if (gone) return 0;
        Sleep(25);
    }
    AcquireSRWLockExclusive(&g_proc_lock);
    IshProc *q = proc_find_locked(handle);
    if (q && !q->exited && q->proc) TerminateProcess(q->proc, 1);
    ReleaseSRWLockExclusive(&g_proc_lock);
    return 0;
}

int32_t ish_proc_spawn(
    const char *exe, size_t exe_len,
    const char *args_nul, size_t args_len,
    const char *id, size_t id_len,
    const char *socket, size_t socket_len,
    const char *prefs, size_t prefs_len)
{
    WCHAR wexe[4096], wid[256] = {0}, wsock[4096] = {0}, wprefs[4096] = {0}, cmdline[16384] = {0};
    if (!exe || !wide(exe, exe_len, wexe, (int)ARRAYSIZE(wexe))) return 0;
    if (id_len > 0 && (!id || !wide(id, id_len, wid, (int)ARRAYSIZE(wid)))) return 0;
    if (socket_len > 0 && (!socket || !wide(socket, socket_len, wsock, (int)ARRAYSIZE(wsock)))) return 0;
    if (prefs_len > 0 && (!prefs || !wide(prefs, prefs_len, wprefs, (int)ARRAYSIZE(wprefs)))) return 0;

    size_t cpos = 0;
    if (!append_quoted_arg(cmdline, ARRAYSIZE(cmdline), &cpos, wexe)) return 0;
    if (args_nul && args_len > 0) {
        size_t pos = 0;
        while (pos < args_len) {
            size_t end = pos;
            while (end < args_len && args_nul[end] != 0) end++;
            WCHAR warg[4096] = {0};
            if (end > pos && !wide(args_nul + pos, end - pos, warg, (int)ARRAYSIZE(warg))) return 0;
            if (!append_quoted_arg(cmdline, ARRAYSIZE(cmdline), &cpos, warg)) return 0;
            pos = (end < args_len) ? (end + 1u) : args_len;
        }
    }

    WCHAR *env_block = proc_build_env_w(wid, wsock, wprefs);
    if (!env_block) return 0;

    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, TRUE };
    HANDLE rd = NULL, wr = NULL;
    if (!CreatePipe(&rd, &wr, &sa, 0)) { free(env_block); return 0; }
    SetHandleInformation(wr, HANDLE_FLAG_INHERIT, 0);
    HANDLE nul_out = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_WRITE | FILE_SHARE_READ, &sa, OPEN_EXISTING, 0, NULL);
    HANDLE err_h = GetStdHandle(STD_ERROR_HANDLE);

    HANDLE inherit_list[3];
    DWORD inherit_n = 0;
    inherit_list[inherit_n++] = rd;
    HANDLE std_out = (nul_out != INVALID_HANDLE_VALUE) ? nul_out : NULL;
    if (std_out) inherit_list[inherit_n++] = std_out;
    HANDLE std_err = (err_h && err_h != INVALID_HANDLE_VALUE) ? err_h : NULL;
    DWORD err_flags = 0;
    if (std_err && (!GetHandleInformation(std_err, &err_flags) || !(err_flags & HANDLE_FLAG_INHERIT))) {
        std_err = NULL;
    }
    if (std_err && std_err != rd && std_err != std_out) inherit_list[inherit_n++] = std_err;

    STARTUPINFOEXW si = {0};
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = rd;
    si.StartupInfo.hStdOutput = std_out;
    si.StartupInfo.hStdError = std_err ? std_err : std_out;
    PROCESS_INFORMATION pi = {0};
    SIZE_T attr_size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    si.lpAttributeList = malloc(attr_size);
    bool attr_ok = si.lpAttributeList && InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &attr_size);
    BOOL ok = FALSE;
    if (attr_ok && UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                             inherit_list, inherit_n * sizeof(HANDLE), NULL, NULL)) {
        DWORD flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT;
        ok = CreateProcessW(wexe, cmdline, NULL, NULL, TRUE, flags, env_block, NULL, &si.StartupInfo, &pi);
    }
    if (attr_ok) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    free(env_block);
    CloseHandle(rd);
    if (nul_out != INVALID_HANDLE_VALUE) CloseHandle(nul_out);
    if (!ok) {
        CloseHandle(wr);
        return 0;
    }
    CloseHandle(pi.hThread);

    int32_t handle = 0;
    AcquireSRWLockExclusive(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (!g_procs[i].active) {
            uint32_t gen = g_proc_gen++;
            if (gen == 0 || gen >= 0x1000000u) { gen = 1; g_proc_gen = 2; }
            handle = (int32_t)((gen << 6) | i) + 1;
            g_procs[i] = (IshProc){
                .handle = handle,
                .proc = pi.hProcess,
                .stdin_wr = wr,
                .active = true,
                .exited = false,
                .stopping = false,
                .exit_code = 0,
            };
            break;
        }
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    if (handle == 0) {
        CloseHandle(wr);
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hProcess);
        return 0;
    }

    WinProcWait *w = malloc(sizeof *w);
    if (w) {
        w->handle = handle;
        w->proc = pi.hProcess;
        HANDLE th = CreateThread(NULL, 0, win_proc_reaper, w, 0, NULL);
        if (th) CloseHandle(th);
        else free(w);
    }
    return handle;
}

uint32_t ish_proc_write(int32_t handle, const BYTE *data, size_t len) {
    if (handle <= 0 || (!data && len > 0)) return 0u;
    if (len == 0) return 1u;
    HANDLE dup = NULL;
    AcquireSRWLockExclusive(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    HANDLE wr = (p && !p->exited && !p->stopping) ? p->stdin_wr : NULL;
    if (wr) {
        if (!DuplicateHandle(GetCurrentProcess(), wr, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS)) {
            dup = NULL;
        }
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    if (!dup) return 0u;
    size_t at = 0;
    bool ok = true;
    while (ok && at < len) {
        DWORD chunk = (len - at > 65536u) ? 65536u : (DWORD)(len - at);
        DWORD wrote = 0;
        if (WriteFile(dup, data + at, chunk, &wrote, NULL) && wrote > 0) at += (size_t)wrote;
        else ok = false;
    }
    CloseHandle(dup);
    return ok ? 1u : 0u;
}

int32_t ish_proc_poll_exit(int32_t handle) {
    if (handle <= 0) return -1;
    int32_t result = -1;
    AcquireSRWLockExclusive(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p && p->exited) {
        result = p->exit_code;
        p->active = false;
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    return result;
}

void ish_proc_stop(int32_t handle) {
    if (handle <= 0) return;
    HANDLE wr = NULL;
    bool need_wait = false;
    AcquireSRWLockExclusive(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p) {
        wr = p->stdin_wr;
        p->stdin_wr = NULL;
        p->stopping = true;
        if (p->exited) p->active = false;
        else need_wait = true;
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    if (wr) CloseHandle(wr);
    if (need_wait) {
        HANDLE th = CreateThread(NULL, 0, win_proc_stopper, (LPVOID)(intptr_t)handle, 0, NULL);
        if (th) CloseHandle(th);
    }
}

void ish_proc_stop_all(void) {
    HANDLE wrs[ISH_PROC_MAX];
    size_t nwrs = 0;
    AcquireSRWLockExclusive(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (!g_procs[i].active) continue;
        g_procs[i].stopping = true;
        if (g_procs[i].stdin_wr) {
            wrs[nwrs++] = g_procs[i].stdin_wr;
            g_procs[i].stdin_wr = NULL;
        }
        if (g_procs[i].exited) g_procs[i].active = false;
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
    for (size_t i = 0; i < nwrs; i++) CloseHandle(wrs[i]);

    for (int step = 0; step < 80; step++) {
        bool any = false;
        AcquireSRWLockExclusive(&g_proc_lock);
        for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
            if (g_procs[i].active && !g_procs[i].exited) { any = true; break; }
        }
        ReleaseSRWLockExclusive(&g_proc_lock);
        if (!any) return;
        Sleep(25);
    }

    AcquireSRWLockExclusive(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (g_procs[i].active && !g_procs[i].exited && g_procs[i].proc) {
            TerminateProcess(g_procs[i].proc, 1);
        }
    }
    ReleaseSRWLockExclusive(&g_proc_lock);
}

int32_t ish_desktop_tz_offset(int64_t unix_sec) {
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
