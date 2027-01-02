#define WIN32_LEAN_AND_MEAN
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0601
#endif
#include <windows.h>
#include <aclapi.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <wchar.h>

#ifdef _MSC_VER
#pragma comment(lib, "advapi32.lib")
#endif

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

int32_t rc_key_read(const char *src, size_t n, uint8_t *out, size_t cap) {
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

int32_t rc_key_create(const char *src, size_t n, const uint8_t *data, size_t len) {
    HANDLE fd = key_file(src, n, true);
    if (fd == INVALID_HANDLE_VALUE) return -1;
    DWORD written = 0;
    bool ok = WriteFile(fd, data, (DWORD)len, &written, NULL) && written == len && FlushFileBuffers(fd);
    return CloseHandle(fd) && ok ? 0 : -1;
}

/* Pre-check an invitation export destination before opening a pairing window.
 * Returns 0 if creatable on a local drive, -1 if existing/symlink, -2 if parent
 * directory is missing, -3 if path or drive is invalid/network. */
int32_t rc_key_dest_ok(const char *src, size_t n) {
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
