#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0a00
#endif
#include <windows.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

enum {
    MISSING = -1, EXISTS = -2, DENIED = -3, FORBIDDEN = -4, FULL = -5, LARGE = -6,
    PROTECTED = -7, LINK = -8, SPECIAL = -9, OFFLINE = -10, STALE = -11,
    BAD = -12, SLOTS = 512, PATH_ROOM = 32768
};

static int error(DWORD e) {
    switch (e) {
    case ERROR_FILE_NOT_FOUND: case ERROR_PATH_NOT_FOUND: return MISSING;
    case ERROR_FILE_EXISTS: case ERROR_ALREADY_EXISTS: return EXISTS;
    case ERROR_ACCESS_DENIED: case ERROR_PRIVILEGE_NOT_HELD: return DENIED;
    case ERROR_DISK_FULL: case ERROR_HANDLE_DISK_FULL: case ERROR_DISK_QUOTA_EXCEEDED: return FULL;
    case ERROR_FILE_TOO_LARGE: return LARGE;
    case ERROR_WRITE_PROTECT: return PROTECTED;
    case ERROR_DEVICE_NOT_CONNECTED: case ERROR_NOT_READY: case ERROR_BAD_NETPATH:
    case ERROR_NETNAME_DELETED: case ERROR_BAD_NET_NAME: case ERROR_UNEXP_NET_ERR: return OFFLINE;
    case ERROR_INVALID_HANDLE: return STALE;
    case ERROR_INVALID_PARAMETER: case ERROR_INVALID_NAME: case ERROR_NO_UNICODE_TRANSLATION: return BAD;
    default: return (int)e;
    }
}

/* Room for a wildcard or a unique publication suffix. Resolve relative paths
 * once so the two names of an atomic replacement use the same directory. */
static int wide(const uint8_t *s, size_t n, WCHAR **out) {
    if (!n || n > PATH_ROOM * 4 || memchr(s, 0, n)) return BAD;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)s, (int)n, NULL, 0);
    if (len <= 0 || len >= PATH_ROOM) return BAD;
    WCHAR *raw = malloc((len + 1) * sizeof(WCHAR));
    if (!raw) return ERROR_NOT_ENOUGH_MEMORY;
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)s, (int)n, raw, len)) {
        free(raw);
        return BAD;
    }
    raw[len] = 0;
    DWORD cap = GetFullPathNameW(raw, 0, NULL, NULL);
    if (!cap || cap >= PATH_ROOM) {
        int rc = cap ? BAD : error(GetLastError());
        free(raw);
        return rc;
    }
    WCHAR *p = malloc((cap + 32) * sizeof(WCHAR));
    if (!p) { free(raw); return ERROR_NOT_ENOUGH_MEMORY; }
    DWORD size = GetFullPathNameW(raw, cap, p, NULL);
    int rc = !size ? error(GetLastError()) : size >= cap ? BAD : 0;
    free(raw);
    if (rc) free(p);
    else *out = p;
    return rc;
}

static int utf8(const WCHAR *s, uint8_t *dst, size_t cap, uint64_t *len) {
    int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, s, (int)wcslen(s),
                                (char *)dst, (int)cap, NULL, NULL);
    if (n <= 0 || (size_t)n > cap) return BAD;
    *len = (uint64_t)n;
    return 0;
}

/* One lock per slot: a blocked device cannot serialize unrelated recordings.
 * The generation is never wrapped; closing waits for the last transfer. */
typedef struct {
    SRWLOCK lock;
    uint64_t owner;
    uint32_t gen;
    HANDLE h;
    int dir, first, writable, is_dir, hlist, list_more, list_restart;
    uint8_t *list_buf;
    size_t list_off;
    WIN32_FIND_DATAW entry;
} Slot;
static Slot slots[SLOTS];

static Slot *reserve(uint64_t owner, uint64_t *key) {
    for (uint32_t i = 0; i < SLOTS; ++i) {
        Slot *s = &slots[i];
        if (!TryAcquireSRWLockExclusive(&s->lock)) continue;
        if (!s->owner && s->gen != UINT32_MAX) {
            s->owner = owner;
            s->h = INVALID_HANDLE_VALUE;
            *key = ((uint64_t)++s->gen << 32) | i;
            return s;
        }
        ReleaseSRWLockExclusive(&s->lock);
    }
    return NULL;
}

static Slot *pin(uint64_t key) {
    uint32_t i = (uint32_t)key;
    if (i >= SLOTS) return NULL;
    Slot *s = &slots[i];
    AcquireSRWLockExclusive(&s->lock);
    if (s->owner && s->gen == key >> 32) return s;
    ReleaseSRWLockExclusive(&s->lock);
    return NULL;
}

static int done(Slot *s, int rc) {
    ReleaseSRWLockExclusive(&s->lock);
    return rc;
}

static int drop(Slot *s, int rc) {
    if (s->list_buf) { free(s->list_buf); s->list_buf = NULL; }
    int was_find = s->dir;
    s->dir = 0; s->is_dir = 0; s->hlist = 0; s->list_off = 0; s->list_more = 0; s->list_restart = 0;
    if (s->h != INVALID_HANDLE_VALUE && !(was_find ? FindClose(s->h) : CloseHandle(s->h)) && !rc)
        rc = error(GetLastError());
    s->h = INVALID_HANDLE_VALUE;
    s->owner = 0;
    return done(s, rc);
}

int blood_mediaio_win_close(uint64_t key) {
    Slot *s = pin(key);
    return s ? drop(s, 0) : STALE;
}

void blood_mediaio_win_release(uint64_t owner) {
    for (Slot *s = slots; s < slots + SLOTS; ++s) {
        AcquireSRWLockExclusive(&s->lock);
        if (owner && s->owner == owner) drop(s, 0);
        else done(s, 0);
    }
}

static int directory(const WCHAR *path) {
    DWORD attrs = GetFileAttributesW(path);
    if (attrs == INVALID_FILE_ATTRIBUTES) return error(GetLastError());
    return attrs & FILE_ATTRIBUTE_DIRECTORY ? 0 : SPECIAL;
}

static int start_find(Slot *s, WCHAR *path) {
    int rc = directory(path);
    if (rc) return rc;
    size_t n = wcslen(path);
    if (path[n - 1] != L'\\') path[n++] = L'\\';
    path[n++] = L'*';
    path[n] = 0;
    s->h = FindFirstFileW(path, &s->entry);
    s->first = s->h != INVALID_HANDLE_VALUE;
    if (s->first) return 0;
    DWORD e = GetLastError();
    return e == ERROR_FILE_NOT_FOUND ? 0 : error(e);
}

/* Distinguish name-redirecting reparse points (symlinks, junctions, mount points)
 * from non-name-surrogate tags such as cloud-sync placeholders (e.g. OneDrive). */
static int is_redirect_reparse_tag(DWORD tag) {
    return tag == 0 || IsReparseTagNameSurrogate(tag);
}

static int is_name_surrogate_handle(HANDLE h) {
    FILE_ATTRIBUTE_TAG_INFO tag_info;
    memset(&tag_info, 0, sizeof(tag_info));
    if (!GetFileInformationByHandleEx(h, FileAttributeTagInfo, &tag_info, (DWORD)sizeof(tag_info))) {
        return 1;
    }
    if (!(tag_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)) return 0;
    return is_redirect_reparse_tag(tag_info.ReparseTag);
}

static int open_disk_strict(Slot *s, const WCHAR *path, int mode, int direct, uint64_t reserve);

static int open_disk(Slot *s, const WCHAR *path, int mode, int nofollow, int direct, uint64_t reserve) {
    if (nofollow & 2) return open_disk_strict(s, path, mode, direct, reserve);
    DWORD flags = FILE_FLAG_BACKUP_SEMANTICS | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    if (nofollow & 1) flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    if (direct) flags |= FILE_FLAG_SEQUENTIAL_SCAN;
    DWORD create = mode == 0 ? CREATE_NEW : mode == 1 ? OPEN_ALWAYS : OPEN_EXISTING;
    s->writable = mode != 3;
    /* Share by file identity across renames and hard links. An exclusive
     * byte-range lock would also block readers of the live recording. */
    DWORD share = FILE_SHARE_READ | FILE_SHARE_DELETE;
    if (!s->writable) share |= FILE_SHARE_WRITE;
    s->h = CreateFileW(path, GENERIC_READ | (s->writable ? GENERIC_WRITE : 0),
                       share, NULL, create, flags, NULL);
    if (s->h == INVALID_HANDLE_VALUE) return error(GetLastError());
    int truncate_existing = mode == 1 && GetLastError() == ERROR_ALREADY_EXISTS;
    if (GetFileType(s->h) != FILE_TYPE_DISK) return SPECIAL;
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(s->h, &info)) return error(GetLastError());
    if ((nofollow & 1) && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) &&
        is_name_surrogate_handle(s->h)) return LINK;
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY)) return SPECIAL;

    /* Inspect existing targets on the open handle before any mutation. */
    if ((mode == 2 || truncate_existing) && info.nNumberOfLinks != 1) return FORBIDDEN;
    if (truncate_existing) {
        FILE_END_OF_FILE_INFO end = {0};
        if (!SetFileInformationByHandle(s->h, FileEndOfFileInfo, &end, sizeof(end)))
            return error(GetLastError());
    }
    if (mode <= 1 && reserve && reserve <= INT64_MAX) {
        FILE_ALLOCATION_INFO alloc;
        alloc.AllocationSize.QuadPart = (LONGLONG)reserve;
        (void)SetFileInformationByHandle(s->h, FileAllocationInfo, &alloc, sizeof(alloc));
    }
    return 0;
}

int blood_mediaio_win_open(uint64_t owner, const uint8_t *p, size_t n, int mode, int nofollow,
                           int direct, uint32_t perm, uint64_t reserve_bytes, uint64_t *key) {
    if (!owner || perm > 0777 || mode < 0 || mode > 4) return BAD;
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    Slot *s = reserve(owner, key);
    if (!s) { free(path); return ERROR_TOO_MANY_OPEN_FILES; }
    s->dir = mode == 4;
    rc = s->dir ? start_find(s, path) : open_disk(s, path, mode, nofollow, direct, reserve_bytes);
    free(path);
    return rc ? drop(s, rc) : done(s, 0);
}

int blood_mediaio_win_next(uint64_t key, uint8_t *dst, size_t cap, uint64_t *len, int *kind) {
    Slot *s = pin(key);
    if (!s) return STALE;
    if (s->hlist) {
        *len = 0;
        for (;;) {
            if (!s->list_more) {
                FILE_INFO_BY_HANDLE_CLASS cls = s->list_restart ? FileFullDirectoryRestartInfo : FileFullDirectoryInfo;
                s->list_restart = 0;
                memset(s->list_buf, 0, 65536);
                if (!GetFileInformationByHandleEx(s->h, cls, s->list_buf, 65536)) {
                    DWORD e = GetLastError();
                    return done(s, e == ERROR_NO_MORE_FILES ? 0 : error(e));
                }
                s->list_off = 0;
                s->list_more = 1;
            }
            FILE_FULL_DIR_INFO *fi = (FILE_FULL_DIR_INFO *)(s->list_buf + s->list_off);
            DWORD next_off = fi->NextEntryOffset;
            DWORD flen = fi->FileNameLength;
            DWORD attrs = fi->FileAttributes;
            size_t wchars = flen / 2;
            WCHAR tmp[1025];
            if (next_off == 0) s->list_more = 0;
            else s->list_off += next_off;
            if (wchars == 0 || wchars > 1024) return done(s, BAD);
            memcpy(tmp, fi->FileName, wchars * sizeof(WCHAR));
            tmp[wchars] = 0;
            if (!wcscmp(tmp, L".") || !wcscmp(tmp, L"..")) continue;
            int is_link = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) && is_redirect_reparse_tag(fi->EaSize);
            *kind = is_link ? 3 : attrs & FILE_ATTRIBUTE_DIRECTORY ? 2 :
                    attrs & FILE_ATTRIBUTE_DEVICE ? 0 : 1;
            return done(s, utf8(tmp, dst, cap, len));
        }
    }
    if (!s->dir) return done(s, BAD);
    *len = 0;
    while (s->h != INVALID_HANDLE_VALUE) {
        if (!s->first && !FindNextFileW(s->h, &s->entry)) {
            DWORD e = GetLastError();
            return done(s, e == ERROR_NO_MORE_FILES ? 0 : error(e));
        }
        s->first = 0;
        const WCHAR *name = s->entry.cFileName;
        if (!wcscmp(name, L".") || !wcscmp(name, L"..")) continue;
        DWORD a = s->entry.dwFileAttributes;
        int is_link = (a & FILE_ATTRIBUTE_REPARSE_POINT) && is_redirect_reparse_tag(s->entry.dwReserved0);
        *kind = is_link ? 3 : a & FILE_ATTRIBUTE_DIRECTORY ? 2 :
                a & FILE_ATTRIBUTE_DEVICE ? 0 : 1;
        return done(s, utf8(name, dst, cap, len));
    }
    return done(s, 0);
}

int blood_mediaio_win_cache(uint64_t key, int direct) {
    /* Cache policy is fixed at open. Reopening by name could select another
     * file; NO_BUFFERING would also break four-byte metadata patches. */
    (void)direct;
    Slot *s = pin(key);
    return s ? done(s, s->dir ? BAD : 0) : STALE;
}

int blood_mediaio_win_size(uint64_t key, uint64_t *out) {
    Slot *s = pin(key);
    if (!s) return STALE;
    LARGE_INTEGER size;
    if (!GetFileSizeEx(s->h, &size)) return done(s, error(GetLastError()));
    *out = (uint64_t)size.QuadPart;
    return done(s, 0);
}

/* Synchronous disk handles with explicit OVERLAPPED offsets: the stack
 * structure and borrowed spans are no longer in use when the call returns. */
static OVERLAPPED position(uint64_t at) {
    OVERLAPPED o = {0};
    o.Offset = (DWORD)at;
    o.OffsetHigh = (DWORD)(at >> 32);
    return o;
}

static DWORD chunk(size_t n) { return (DWORD)(n > 0x40000000 ? 0x40000000 : n); }

int blood_mediaio_win_read(uint64_t key, uint64_t at, uint8_t *dst, size_t n, uint64_t *out) {
    Slot *s = pin(key);
    if (!s) return STALE;
    if (at > INT64_MAX || n > INT64_MAX - at) return done(s, LARGE);
    *out = 0;
    while (*out < n) {
        OVERLAPPED o = position(at + *out);
        DWORD got;
        if (!ReadFile(s->h, dst + *out, chunk(n - *out), &got, &o)) {
            DWORD e = GetLastError();
            return done(s, e == ERROR_HANDLE_EOF ? 0 : error(e));
        }
        if (!got) break;
        *out += got;
    }
    return done(s, 0);
}

static int write_all(HANDLE h, uint64_t at, const uint8_t *p, size_t n) {
    while (n) {
        OVERLAPPED o = position(at);
        DWORD sent;
        if (!WriteFile(h, p, chunk(n), &sent, &o)) return error(GetLastError());
        if (!sent) return ERROR_WRITE_FAULT;
        at += sent;
        p += sent;
        n -= sent;
    }
    return 0;
}

int blood_mediaio_win_writev(uint64_t key, uint64_t at, const uint8_t *a, size_t na,
                             const uint8_t *b, size_t nb, const uint8_t *c, size_t nc,
                             const uint8_t *d, size_t nd) {
    Slot *s = pin(key);
    if (!s) return STALE;
    if (!s->writable || s->dir) return done(s, DENIED);
    const uint8_t *parts[] = {a, b, c, d};
    size_t sizes[] = {na, nb, nc, nd};
    uint64_t end = at;
    for (unsigned i = 0; i < 4; ++i) {
        if (end > INT64_MAX || sizes[i] > INT64_MAX - end) return done(s, LARGE);
        end += sizes[i];
    }
    uint8_t small[4096];
    if (end - at <= sizeof(small) && end - at > na) {
        size_t n = 0;
        for (unsigned i = 0; i < 4; ++i) {
            if (sizes[i]) memcpy(small + n, parts[i], sizes[i]);
            n += sizes[i];
        }
        return done(s, write_all(s->h, at, small, n));
    }
    for (unsigned i = 0; i < 4; ++i) {
        int rc = write_all(s->h, at, parts[i], sizes[i]);
        if (rc) return done(s, rc);
        at += sizes[i];
    }
    return done(s, 0);
}

int blood_mediaio_win_sync(uint64_t key, int full) {
    (void)full;
    Slot *s = pin(key);
    if (!s) return STALE;
    return done(s, FlushFileBuffers(s->h) ? 0 : error(GetLastError()));
}

int blood_mediaio_win_sync_dir(const uint8_t *p, size_t n) {
    /* Win32 has no directory fsync. Publication uses MOVEFILE_WRITE_THROUGH. */
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    rc = directory(path);
    free(path);
    return rc;
}

static int publish_atomic(const WCHAR *path, const uint8_t *data, size_t n, int allow_replace) {
    DWORD a = GetFileAttributesW(path);
    if (a != INVALID_FILE_ATTRIBUTES) {
        if (a & FILE_ATTRIBUTE_REPARSE_POINT) return LINK;
        if (!allow_replace) return EXISTS;
        if (a & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) return SPECIAL;
    } else {
        DWORD e = GetLastError();
        if (e != ERROR_FILE_NOT_FOUND) return error(e);
    }
    size_t len = wcslen(path);
    WCHAR *temp = malloc((len + 24) * sizeof(WCHAR));
    if (!temp) return ERROR_NOT_ENOUGH_MEMORY;
    memcpy(temp, path, len * sizeof(WCHAR));
    memcpy(temp + len, L".tmp-", 5 * sizeof(WCHAR));
    static volatile LONG serial;
    int rc = EXISTS;
    DWORD flags = MOVEFILE_WRITE_THROUGH | (allow_replace ? MOVEFILE_REPLACE_EXISTING : 0);
    for (int i = 0; i < 64; ++i) {
        uint64_t id = ((uint64_t)GetCurrentProcessId() << 32) | (DWORD)InterlockedIncrement(&serial);
        for (unsigned j = 0; j < 16; ++j) {
            temp[len + 5 + j] = L"0123456789abcdef"[id & 15];
            id >>= 4;
        }
        temp[len + 21] = 0;
        HANDLE h = CreateFileW(temp, GENERIC_WRITE, 0, NULL, CREATE_NEW,
                               FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
        if (h == INVALID_HANDLE_VALUE) {
            rc = error(GetLastError());
            if (rc == EXISTS) continue;
            break;
        }
        rc = write_all(h, 0, data, n);
        if (!rc && !FlushFileBuffers(h)) rc = error(GetLastError());
        if (!CloseHandle(h) && !rc) rc = error(GetLastError());
        if (!rc && !MoveFileExW(temp, path, flags))
            rc = error(GetLastError());
        if (rc) DeleteFileW(temp);
        break;
    }
    free(temp);
    return rc;
}

int blood_mediaio_win_atomic(const uint8_t *p, size_t n, const uint8_t *data, size_t size, uint32_t perm) {
    if (perm > 0777) return BAD;
    if (size > INT64_MAX) return LARGE;
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    rc = publish_atomic(path, data, size, 1);
    free(path);
    return rc;
}

int blood_mediaio_win_atomic_new(const uint8_t *p, size_t n, const uint8_t *data, size_t size, uint32_t perm) {
    if (perm > 0777) return BAD;
    if (size > INT64_MAX) return LARGE;
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    rc = publish_atomic(path, data, size, 0);
    free(path);
    return rc;
}

typedef struct {
    uint64_t device, block, total, avail, readonly, remote, length;
    uint8_t name[32];
} Volume;

static int volume(const WCHAR *path, Volume *v) {
    WCHAR *root = malloc(PATH_ROOM * sizeof(WCHAR));
    if (!root) return ERROR_NOT_ENOUGH_MEMORY;
    ULARGE_INTEGER available, total;
    DWORD serial, flags, sectors, bytes, unused, clusters;
    WCHAR name[32];
    int rc = 0;
    if (!GetVolumePathNameW(path, root, PATH_ROOM) ||
        !GetDiskFreeSpaceExW(root, &available, &total, NULL) ||
        !GetVolumeInformationW(root, NULL, 0, &serial, NULL, &flags, name, 32) ||
        !GetDiskFreeSpaceW(root, &sectors, &bytes, &unused, &clusters)) {
        rc = error(GetLastError());
    } else {
        v->device = serial;
        v->block = (uint64_t)sectors * bytes;
        v->total = total.QuadPart;
        v->avail = available.QuadPart;
        v->readonly = !!(flags & FILE_READ_ONLY_VOLUME);
        v->remote = GetDriveTypeW(root) == DRIVE_REMOTE;
        rc = utf8(name, v->name, sizeof(v->name), &v->length);
    }
    free(root);
    return rc;
}

int blood_mediaio_win_probe(const uint8_t *p, size_t n, Volume *out) {
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    rc = volume(path, out);
    free(path);
    return rc;
}

typedef LONG (WINAPI *PFN_NtCreateFile)(
    PHANDLE, ACCESS_MASK, PVOID, PVOID, PLARGE_INTEGER, ULONG, ULONG, ULONG, ULONG, PVOID, ULONG);
typedef LONG (WINAPI *PFN_NtSetInformationFile)(HANDLE, PVOID, PVOID, ULONG, ULONG);
typedef ULONG (WINAPI *PFN_RtlNtStatusToDosError)(LONG);

typedef struct { USHORT Length; USHORT MaximumLength; PWSTR Buffer; } NT_UNICODE_STRING;
typedef struct {
    ULONG Length;
    HANDLE RootDirectory;
    NT_UNICODE_STRING *ObjectName;
    ULONG Attributes;
    PVOID SecurityDescriptor;
    PVOID SecurityQualityOfService;
} NT_OBJECT_ATTRIBUTES;
typedef struct { union { LONG Status; PVOID Pointer; } u; ULONG_PTR Information; } NT_IO_STATUS_BLOCK;
typedef struct {
    ULONG Flags;
    HANDLE RootDirectory;
    ULONG FileNameLength;
    WCHAR FileName[1];
} NT_FILE_RENAME_INFO;

enum {
    NT_OBJ_CASE_INSENSITIVE = 0x00000040,
    NT_FILE_OPEN = 1,
    NT_FILE_CREATE = 2,
    NT_FILE_OPEN_IF = 3,
    NT_FILE_DIRECTORY_FILE = 0x00000001,
    NT_FILE_SYNCHRONOUS_IO_NONALERT = 0x00000020,
    NT_FILE_NON_DIRECTORY_FILE = 0x00000040,
    NT_FILE_OPEN_REPARSE_POINT = 0x00200000,
    NT_RENAME_CLASS_EX = 65,
    NT_RENAME_CLASS_LEGACY = 10,
    NT_RENAME_REPLACE = 0x00000001,
    NT_RENAME_POSIX = 0x00000002
};

static int nt_procs(PFN_NtCreateFile *create_fn, PFN_NtSetInformationFile *set_fn, PFN_RtlNtStatusToDosError *err_fn) {
    HMODULE nt = GetModuleHandleW(L"ntdll.dll");
    if (!nt) return DENIED;
    *create_fn = (PFN_NtCreateFile)(void *)GetProcAddress(nt, "NtCreateFile");
    *set_fn = (PFN_NtSetInformationFile)(void *)GetProcAddress(nt, "NtSetInformationFile");
    *err_fn = (PFN_RtlNtStatusToDosError)(void *)GetProcAddress(nt, "RtlNtStatusToDosError");
    return (*create_fn && *set_fn && *err_fn) ? 0 : DENIED;
}

static int leaf_wide(const uint8_t *s, size_t n, WCHAR **out, size_t *wlen) {
    if (!n || n > 1024 || memchr(s, 0, n) || memchr(s, '/', n) || memchr(s, '\\', n) || memchr(s, ':', n))
        return BAD;
    if ((n == 1 && s[0] == '.') || (n == 2 && s[0] == '.' && s[1] == '.')) return BAD;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)s, (int)n, NULL, 0);
    if (len <= 0 || len > 1024) return BAD;
    WCHAR *w = malloc(((size_t)len + 1) * sizeof(WCHAR));
    if (!w) return ERROR_NOT_ENOUGH_MEMORY;
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)s, (int)n, w, len)) {
        free(w);
        return BAD;
    }
    w[len] = 0;
    *out = w;
    *wlen = (size_t)len;
    return 0;
}

static int nt_open_rel(HANDLE root, const WCHAR *name, size_t wlen, ACCESS_MASK access,
                       ULONG share, ULONG disp, ULONG opts, HANDLE *out, ULONG_PTR *info_out) {
    PFN_NtCreateFile create_fn;
    PFN_NtSetInformationFile set_fn;
    PFN_RtlNtStatusToDosError err_fn;
    int prc = nt_procs(&create_fn, &set_fn, &err_fn);
    if (prc) return prc;
    NT_UNICODE_STRING u = { (USHORT)(wlen * 2), (USHORT)(wlen * 2), (PWSTR)name };
    NT_OBJECT_ATTRIBUTES oa = { sizeof(oa), root, &u, NT_OBJ_CASE_INSENSITIVE, NULL, NULL };
    NT_IO_STATUS_BLOCK iosb = {0};
    HANDLE h = INVALID_HANDLE_VALUE;
    LONG st = create_fn(&h, access, &oa, &iosb, NULL, FILE_ATTRIBUTE_NORMAL, share, disp, opts, NULL, 0);
    if (st < 0) return error(err_fn(st));
    *out = h;
    if (info_out) *info_out = iosb.Information;
    return 0;
}

int blood_mediaio_win_open_dir(uint64_t owner, const uint8_t *p, size_t n, int nofollow, uint64_t *key) {
    if (!owner) return BAD;
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    Slot *s = reserve(owner, key);
    if (!s) { free(path); return ERROR_TOO_MANY_OPEN_FILES; }
    DWORD flags = FILE_FLAG_BACKUP_SEMANTICS | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    if (nofollow) flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    s->h = CreateFileW(path, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                       FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                       NULL, OPEN_EXISTING, flags, NULL);
    free(path);
    if (s->h == INVALID_HANDLE_VALUE) return drop(s, error(GetLastError()));
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(s->h, &info)) return drop(s, error(GetLastError()));
    if (nofollow && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) &&
        is_name_surrogate_handle(s->h)) return drop(s, LINK);
    if (!(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)) return drop(s, SPECIAL);
    s->is_dir = 1;
    return done(s, 0);
}

int blood_mediaio_win_open_sub_dir(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, uint64_t *key) {
    if (!owner) return BAD;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    Slot *child = reserve(owner, key);
    if (!child) { free(leaf); return ERROR_TOO_MANY_OPEN_FILES; }
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return drop(child, STALE);
    }
    HANDLE h = INVALID_HANDLE_VALUE;
    rc = nt_open_rel(ds->h, leaf, wlen, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                     FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                     NT_FILE_OPEN,
                     NT_FILE_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                     &h, NULL);
    (void)done(ds, 0);
    free(leaf);
    if (rc) return drop(child, rc);
    child->h = h;
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(child->h, &info)) return drop(child, error(GetLastError()));
    if ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) &&
        is_name_surrogate_handle(child->h)) return drop(child, LINK);
    if (!(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)) return drop(child, SPECIAL);
    child->is_dir = 1;
    return done(child, 0);
}

int blood_mediaio_win_list_open(uint64_t owner, uint64_t dir_key, uint64_t *key) {
    if (!owner) return BAD;
    Slot *iter = reserve(owner, key);
    if (!iter) return ERROR_TOO_MANY_OPEN_FILES;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        return drop(iter, STALE);
    }
    HANDLE h = INVALID_HANDLE_VALUE;
    int rc = nt_open_rel(ds->h, L"", 0, FILE_LIST_DIRECTORY | SYNCHRONIZE,
                         FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                         NT_FILE_OPEN,
                         NT_FILE_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT,
                         &h, NULL);
    if (rc == (int)ERROR_CANT_RESOLVE_FILENAME) {
        rc = nt_open_rel(ds->h, L"", 0, FILE_LIST_DIRECTORY | SYNCHRONIZE,
                         FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                         NT_FILE_OPEN,
                         NT_FILE_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                         &h, NULL);
    }
    (void)done(ds, 0);
    if (rc) return drop(iter, rc);
    uint8_t *buf = malloc(65536);
    if (!buf) { CloseHandle(h); return drop(iter, ERROR_NOT_ENOUGH_MEMORY); }
    iter->h = h;
    iter->hlist = 1;
    iter->list_buf = buf;
    iter->list_off = 0;
    iter->list_more = 0;
    iter->list_restart = 1;
    return done(iter, 0);
}

int blood_mediaio_win_open_at(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, int mode,
                              int nofollow, int direct, uint32_t perm, uint64_t reserve_bytes, uint64_t *key) {
    (void)direct;
    if (!owner || perm > 0777 || mode < 0 || mode > 3) return BAD;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    Slot *child = reserve(owner, key);
    if (!child) { free(leaf); return ERROR_TOO_MANY_OPEN_FILES; }
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return drop(child, STALE);
    }
    child->writable = mode != 3;
    ACCESS_MASK access = FILE_GENERIC_READ | SYNCHRONIZE | (child->writable ? FILE_GENERIC_WRITE : 0);
    ULONG share = FILE_SHARE_READ | FILE_SHARE_DELETE | (child->writable ? 0 : FILE_SHARE_WRITE);
    ULONG disp = mode == 0 ? NT_FILE_CREATE : mode == 1 ? NT_FILE_OPEN_IF : NT_FILE_OPEN;
    ULONG opts = NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | (nofollow ? NT_FILE_OPEN_REPARSE_POINT : 0);
    HANDLE h = INVALID_HANDLE_VALUE;
    ULONG_PTR opened_info = 0;
    rc = nt_open_rel(ds->h, leaf, wlen, access, share, disp, opts, &h, &opened_info);
    (void)done(ds, 0);
    free(leaf);
    if (rc) return drop(child, rc);
    child->h = h;
    if (GetFileType(child->h) != FILE_TYPE_DISK) return drop(child, SPECIAL);
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(child->h, &info)) return drop(child, error(GetLastError()));
    if (nofollow && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) &&
        is_name_surrogate_handle(child->h)) return drop(child, LINK);
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY)) return drop(child, SPECIAL);
    int truncate_existing = mode == 1 && opened_info == 1;
    if ((mode == 2 || truncate_existing) && info.nNumberOfLinks != 1) return drop(child, FORBIDDEN);
    if (truncate_existing) {
        FILE_END_OF_FILE_INFO end = {0};
        if (!SetFileInformationByHandle(child->h, FileEndOfFileInfo, &end, sizeof(end)))
            return drop(child, error(GetLastError()));
    }
    if (mode <= 1 && reserve_bytes && reserve_bytes <= INT64_MAX) {
        FILE_ALLOCATION_INFO alloc;
        alloc.AllocationSize.QuadPart = (LONGLONG)reserve_bytes;
        (void)SetFileInformationByHandle(child->h, FileAllocationInfo, &alloc, sizeof(alloc));
    }
    return done(child, 0);
}

/* Even with FILE_RENAME_POSIX_SEMANTICS, NTFS refuses to replace a target
 * briefly opened without FILE_SHARE_DELETE (antivirus, search indexer, or an
 * external reader). Retry only the rename of the already-flushed temp file for
 * a short bounded window so callers stay responsive on real permission errors. */
static int is_transient_rename_status(LONG st) {
    return st == (LONG)0xC0000043L /* STATUS_SHARING_VIOLATION */
        || st == (LONG)0xC0000054L /* STATUS_LOCK_VIOLATION */
        || st == (LONG)0xC0000056L /* STATUS_DELETE_PENDING */
        || st == (LONG)0xC0000022L /* STATUS_ACCESS_DENIED */;
}

static int win_atomic_at_impl(uint64_t dir_key, const uint8_t *p, size_t n,
                              const uint8_t *data, size_t size, uint32_t perm, int allow_replace) {
    if (perm > 0777) return BAD;
    if (size > INT64_MAX) return LARGE;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    PFN_NtCreateFile create_fn;
    PFN_NtSetInformationFile set_fn;
    PFN_RtlNtStatusToDosError err_fn;
    rc = nt_procs(&create_fn, &set_fn, &err_fn);
    if (rc) { free(leaf); return rc; }
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return STALE;
    }
    /* Refuse existing reparse point or non-regular target under this pinned dir. */
    HANDLE existing = INVALID_HANDLE_VALUE;
    int exist_rc = nt_open_rel(ds->h, leaf, wlen, FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                               FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                               NT_FILE_OPEN, NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                               &existing, NULL);
    int replace = 0;
    if (exist_rc == 0) {
        BY_HANDLE_FILE_INFORMATION einfo;
        if (!GetFileInformationByHandle(existing, &einfo)) {
            rc = error(GetLastError());
            CloseHandle(existing);
            free(leaf);
            return done(ds, rc);
        }
        int is_link = (einfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(existing);
        CloseHandle(existing);
        if (is_link) { free(leaf); return done(ds, LINK); }
        if (!allow_replace) { free(leaf); return done(ds, EXISTS); }
        if (einfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) { free(leaf); return done(ds, SPECIAL); }
        replace = 1;
    } else if (exist_rc != MISSING) {
        free(leaf);
        return done(ds, exist_rc);
    }
    static volatile LONG serial;
    WCHAR temp[40];
    HANDLE th = INVALID_HANDLE_VALUE;
    rc = EXISTS;
    for (int i = 0; i < 64; ++i) {
        uint64_t id = ((uint64_t)GetCurrentProcessId() << 32) | (DWORD)InterlockedIncrement(&serial);
        memcpy(temp, L".mediaio-", 9 * sizeof(WCHAR));
        for (unsigned j = 0; j < 16; ++j) {
            temp[9 + j] = L"0123456789abcdef"[id & 15];
            id >>= 4;
        }
        memcpy(temp + 25, L".partial", 9 * sizeof(WCHAR));
        rc = nt_open_rel(ds->h, temp, 33, FILE_GENERIC_WRITE | DELETE | SYNCHRONIZE,
                         0, NT_FILE_CREATE,
                         NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                         &th, NULL);
        if (rc == 0) break;
        if (rc != EXISTS) break;
    }
    if (rc == 0) {
        rc = write_all(th, 0, data, size);
        if (!rc && !FlushFileBuffers(th)) rc = error(GetLastError());
        if (!rc) {
            size_t rbytes = sizeof(NT_FILE_RENAME_INFO) + wlen * sizeof(WCHAR);
            NT_FILE_RENAME_INFO *ri = calloc(1, rbytes);
            if (!ri) {
                rc = ERROR_NOT_ENOUGH_MEMORY;
            } else {
                static const DWORD retry_ms[] = { 2, 4, 8, 12, 16, 20 };
                ri->Flags = replace ? (NT_RENAME_REPLACE | NT_RENAME_POSIX) : 0;
                ri->RootDirectory = ds->h;
                ri->FileNameLength = (ULONG)(wlen * sizeof(WCHAR));
                memcpy(ri->FileName, leaf, wlen * sizeof(WCHAR));
                ULONG rclass = NT_RENAME_CLASS_EX;
                ULONGLONG t0 = 0;
                LONG st = 0;
                for (size_t attempt = 0; ; ++attempt) {
                    NT_IO_STATUS_BLOCK iosb = {0};
                    st = set_fn(th, &iosb, ri, (ULONG)rbytes, rclass);
                    if (rclass == NT_RENAME_CLASS_EX &&
                        (st == (LONG)0xC0000003L || st == (LONG)0xC000000DL || st == (LONG)0xC00000BBL
                         || st == (LONG)0xC0000010L || st == (LONG)0xC0000002L)) {
                        rclass = NT_RENAME_CLASS_LEGACY;
                        ri->Flags = 0;
                        ((unsigned char *)&ri->Flags)[0] = (unsigned char)(replace ? 1 : 0);
                        iosb = (NT_IO_STATUS_BLOCK){0};
                        st = set_fn(th, &iosb, ri, (ULONG)rbytes, rclass);
                    }
                    if (st >= 0 || !replace || !is_transient_rename_status(st) ||
                        attempt >= sizeof(retry_ms) / sizeof(retry_ms[0])) break;
                    ULONGLONG now = GetTickCount64();
                    if (attempt == 0) t0 = now;
                    else if (now - t0 >= 60ULL) break;
                    Sleep(retry_ms[attempt]);
                }
                if (st < 0) rc = error(err_fn(st));
                free(ri);
            }
        }
        if (rc) {
            FILE_DISPOSITION_INFO di = { TRUE };
            (void)SetFileInformationByHandle(th, FileDispositionInfo, &di, sizeof(di));
        } else {
            (void)FlushFileBuffers(th);
        }
        if (!CloseHandle(th) && !rc) rc = error(GetLastError());
    }
    free(leaf);
    return done(ds, rc);
}

int blood_mediaio_win_sync_dir_fd(uint64_t dir_key) {
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        return STALE;
    }
    return done(ds, 0);
}
int blood_mediaio_win_atomic_at(uint64_t dir_key, const uint8_t *p, size_t n,
                                const uint8_t *data, size_t size, uint32_t perm) {
    return win_atomic_at_impl(dir_key, p, n, data, size, perm, 1);
}

int blood_mediaio_win_atomic_new_at(uint64_t dir_key, const uint8_t *p, size_t n,
                                    const uint8_t *data, size_t size, uint32_t perm) {
    return win_atomic_at_impl(dir_key, p, n, data, size, perm, 0);
}

static uint64_t sat_mul(uint64_t a, uint64_t b) {
    return b && a > UINT64_MAX / b ? UINT64_MAX : a * b;
}

static void strip_win_prefix(const WCHAR *in, const WCHAR **start, size_t *len) {
    const WCHAR *p = in;
    if (p[0] == L'\\' && p[1] == L'\\' && p[2] == L'?' && p[3] == L'\\') {
        if ((p[4] == L'U' || p[4] == L'u') && (p[5] == L'N' || p[5] == L'n') &&
            (p[6] == L'C' || p[6] == L'c') && p[7] == L'\\') {
            p += 7;
        } else {
            p += 4;
        }
    } else if (p[0] == L'\\' && p[1] == L'\\') {
        p += 1;
    }
    size_t n = wcslen(p);
    while (n > 1 && p[n - 1] == L'\\' && !(n == 3 && p[1] == L':')) n--;
    *start = p;
    *len = n;
}

static int verify_final_path_strict(HANDLE h, const WCHAR *expected) {
    WCHAR *actual = malloc(PATH_ROOM * sizeof(WCHAR));
    if (!actual) return ERROR_NOT_ENOUGH_MEMORY;
    DWORD got = GetFinalPathNameByHandleW(h, actual, PATH_ROOM, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (!got || (size_t)got >= PATH_ROOM) {
        int rc = got ? BAD : error(GetLastError());
        free(actual);
        return rc;
    }
    const WCHAR *as, *es;
    size_t alen, elen;
    strip_win_prefix(actual, &as, &alen);
    strip_win_prefix(expected, &es, &elen);
    int same = (alen == elen) && (CompareStringOrdinal(as, (int)alen, es, (int)elen, TRUE) == CSTR_EQUAL);
    free(actual);
    return same ? 0 : LINK;
}

static int check_dir_handle_no_link(HANDLE h) {
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(h, &info)) return error(GetLastError());
    if ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(h)) return LINK;
    if (!(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)) return SPECIAL;
    return 0;
}

static int open_dir_strict_direct(const WCHAR *path, HANDLE *out) {
    DWORD flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT |
                  SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    HANDLE h = CreateFileW(path, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                           FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, flags, NULL);
    if (h == INVALID_HANDLE_VALUE) return error(GetLastError());
    int rc = check_dir_handle_no_link(h);
    if (!rc) rc = verify_final_path_strict(h, path);
    if (rc) { CloseHandle(h); return rc; }
    *out = h;
    return 0;
}

/* Walk drive-qualified paths component by component, rejecting name-surrogate
 * reparse points (symlinks/junctions) while allowing cloud-sync placeholders
 * and avoiding GetFinalPathNameByHandleW failures on SMB or subst drives. */
static int open_dir_strict_handle(const WCHAR *path, HANDLE *out) {
    const WCHAR *p = NULL;
    size_t plen = 0;
    strip_win_prefix(path, &p, &plen);
    int is_drive = plen >= 3 &&
        ((p[0] >= L'A' && p[0] <= L'Z') || (p[0] >= L'a' && p[0] <= L'z')) &&
        p[1] == L':' && p[2] == L'\\';
    if (!is_drive) return open_dir_strict_direct(path, out);
    WCHAR drive[4] = { p[0], L':', L'\\', 0 };
    int root_only = (plen == 3);
    ACCESS_MASK root_acc = (root_only ? FILE_LIST_DIRECTORY : 0) | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    DWORD flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT |
                  SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    HANDLE cur = CreateFileW(drive, root_acc, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NULL, OPEN_EXISTING, flags, NULL);
    if (cur == INVALID_HANDLE_VALUE) {
        int rc = error(GetLastError());
        if (rc == DENIED && !root_only) return open_dir_strict_direct(path, out);
        return rc;
    }
    int rc = check_dir_handle_no_link(cur);
    if (rc) {
        CloseHandle(cur);
        if (rc == DENIED && !root_only) return open_dir_strict_direct(path, out);
        return rc;
    }
    size_t pos = 3;
    while (pos < plen) {
        while (pos < plen && p[pos] == L'\\') pos++;
        if (pos >= plen) break;
        size_t end = pos;
        while (end < plen && p[end] != L'\\') end++;
        size_t clen = end - pos;
        if (clen == 0 || clen > 1024 || (clen == 2 && p[pos] == L'.' && p[pos + 1] == L'.')) {
            CloseHandle(cur);
            return BAD;
        }
        size_t rest = end;
        while (rest < plen && p[rest] == L'\\') rest++;
        int is_last = (rest >= plen);
        ACCESS_MASK acc = (is_last ? FILE_LIST_DIRECTORY : 0) | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        HANDLE nxt = INVALID_HANDLE_VALUE;
        rc = nt_open_rel(cur, p + pos, clen, acc,
                         FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                         NT_FILE_OPEN,
                         NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                         &nxt, NULL);
        CloseHandle(cur);
        if (rc) {
            if (rc == DENIED && !is_last) return open_dir_strict_direct(path, out);
            return rc;
        }
        rc = check_dir_handle_no_link(nxt);
        if (rc) {
            CloseHandle(nxt);
            return rc;
        }
        cur = nxt;
        pos = rest;
    }
    *out = cur;
    return 0;
}

static int open_disk_strict(Slot *s, const WCHAR *path, int mode, int direct, uint64_t reserve) {
    (void)direct;
    const WCHAR *sep = wcsrchr(path, L'\\');
    if (!sep || !sep[1]) return BAD;
    const WCHAR *leaf = sep + 1;
    size_t wlen = wcslen(leaf);
    if (!wlen || wlen > 1024 || !wcscmp(leaf, L".") || !wcscmp(leaf, L"..")) return BAD;
    size_t plen = (size_t)(sep - path);
    if (plen == 2 && path[1] == L':') plen = 3;
    if (plen == 0) return BAD;
    WCHAR *parent = malloc((plen + 1) * sizeof(WCHAR));
    if (!parent) return ERROR_NOT_ENOUGH_MEMORY;
    memcpy(parent, path, plen * sizeof(WCHAR));
    parent[plen] = 0;
    HANDLE ph = INVALID_HANDLE_VALUE;
    int rc = open_dir_strict_handle(parent, &ph);
    free(parent);
    if (rc) return rc;
    s->writable = mode != 3;
    ACCESS_MASK access = FILE_GENERIC_READ | SYNCHRONIZE | (s->writable ? FILE_GENERIC_WRITE : 0);
    ULONG share = FILE_SHARE_READ | FILE_SHARE_DELETE | (s->writable ? 0 : FILE_SHARE_WRITE);
    ULONG disp = mode == 0 ? NT_FILE_CREATE : mode == 1 ? NT_FILE_OPEN_IF : NT_FILE_OPEN;
    ULONG opts = NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT;
    HANDLE h = INVALID_HANDLE_VALUE;
    ULONG_PTR opened_info = 0;
    rc = nt_open_rel(ph, leaf, wlen, access, share, disp, opts, &h, &opened_info);
    CloseHandle(ph);
    if (rc) return rc;
    s->h = h;
    if (GetFileType(s->h) != FILE_TYPE_DISK) return SPECIAL;
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(s->h, &info)) return error(GetLastError());
    if ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(s->h)) return LINK;
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY)) return SPECIAL;
    int truncate_existing = mode == 1 && opened_info == 1;
    if ((mode == 2 || truncate_existing) && info.nNumberOfLinks != 1) return FORBIDDEN;
    if (truncate_existing) {
        FILE_END_OF_FILE_INFO end = {0};
        if (!SetFileInformationByHandle(s->h, FileEndOfFileInfo, &end, sizeof(end)))
            return error(GetLastError());
    }
    if (mode <= 1 && reserve && reserve <= INT64_MAX) {
        FILE_ALLOCATION_INFO alloc;
        alloc.AllocationSize.QuadPart = (LONGLONG)reserve;
        (void)SetFileInformationByHandle(s->h, FileAllocationInfo, &alloc, sizeof(alloc));
    }
    return 0;
}

static int pin_two(uint64_t k1, uint64_t k2, Slot **out1, Slot **out2) {
    uint32_t i1 = (uint32_t)k1;
    uint32_t i2 = (uint32_t)k2;
    if (i1 >= SLOTS || i2 >= SLOTS || i1 == i2) return STALE;
    Slot *first = pin(i1 < i2 ? k1 : k2);
    if (!first) return STALE;
    Slot *second = pin(i1 < i2 ? k2 : k1);
    if (!second) {
        (void)done(first, 0);
        return STALE;
    }
    *out1 = i1 < i2 ? first : second;
    *out2 = i1 < i2 ? second : first;
    return 0;
}

static int nt_rename_noreplace(PFN_NtSetInformationFile set_fn, PFN_RtlNtStatusToDosError err_fn,
                               HANDLE target, HANDLE root_dir, const WCHAR *to, size_t tlen) {
    size_t rbytes = sizeof(NT_FILE_RENAME_INFO) + tlen * sizeof(WCHAR);
    NT_FILE_RENAME_INFO *ri = calloc(1, rbytes);
    if (!ri) return ERROR_NOT_ENOUGH_MEMORY;
    ri->Flags = 0;
    ri->RootDirectory = root_dir;
    ri->FileNameLength = (ULONG)(tlen * sizeof(WCHAR));
    memcpy(ri->FileName, to, tlen * sizeof(WCHAR));
    NT_IO_STATUS_BLOCK iosb = {0};
    LONG st = set_fn(target, &iosb, ri, (ULONG)rbytes, NT_RENAME_CLASS_EX);
    if (st == (LONG)0xC0000003L || st == (LONG)0xC000000DL || st == (LONG)0xC00000BBL
        || st == (LONG)0xC0000010L || st == (LONG)0xC0000002L) {
        ri->Flags = 0;
        st = set_fn(target, &iosb, ri, (ULONG)rbytes, NT_RENAME_CLASS_LEGACY);
    }
    free(ri);
    return st < 0 ? error(err_fn(st)) : 0;
}

int blood_mediaio_win_open_dir_strict(uint64_t owner, const uint8_t *p, size_t n, uint64_t *key) {
    if (!owner) return BAD;
    WCHAR *path;
    int rc = wide(p, n, &path);
    if (rc) return rc;
    Slot *s = reserve(owner, key);
    if (!s) { free(path); return ERROR_TOO_MANY_OPEN_FILES; }
    HANDLE h = INVALID_HANDLE_VALUE;
    rc = open_dir_strict_handle(path, &h);
    free(path);
    if (rc) return drop(s, rc);
    s->h = h;
    s->is_dir = 1;
    return done(s, 0);
}

int blood_mediaio_win_dup_dir(uint64_t owner, uint64_t dir_key, uint64_t *key) {
    if (!owner) return BAD;
    Slot *child = reserve(owner, key);
    if (!child) return ERROR_TOO_MANY_OPEN_FILES;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        return drop(child, STALE);
    }
    HANDLE dup = INVALID_HANDLE_VALUE;
    BOOL ok = DuplicateHandle(GetCurrentProcess(), ds->h, GetCurrentProcess(),
                              &dup, 0, FALSE, DUPLICATE_SAME_ACCESS);
    DWORD e = GetLastError();
    (void)done(ds, 0);
    if (!ok) return drop(child, error(e));
    child->h = dup;
    child->is_dir = 1;
    return done(child, 0);
}

int blood_mediaio_win_dir_is_linked(uint64_t dir_key, int *linked) {
    *linked = 0;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        return STALE;
    }
    FILE_STANDARD_INFO si;
    memset(&si, 0, sizeof(si));
    int rc = 0;
    if (!GetFileInformationByHandleEx(ds->h, FileStandardInfo, &si, (DWORD)sizeof(si))) {
        rc = error(GetLastError());
    } else {
        *linked = (!si.DeletePending && si.NumberOfLinks > 0) ? 1 : 0;
    }
    return done(ds, rc);
}

int blood_mediaio_win_file_matches_at(uint64_t dir_key, const uint8_t *p, size_t n, uint64_t file_key, int *same) {
    *same = 0;
    WCHAR *leaf = NULL;
    size_t wlen = 0;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    Slot *ds = NULL;
    Slot *fs = NULL;
    rc = pin_two(dir_key, file_key, &ds, &fs);
    if (rc) { free(leaf); return rc; }
    if (!ds->is_dir || ds->h == INVALID_HANDLE_VALUE || fs->is_dir || fs->dir || fs->h == INVALID_HANDLE_VALUE) {
        rc = STALE;
    } else {
        BY_HANDLE_FILE_INFORMATION finfo;
        FILE_STANDARD_INFO fsi;
        memset(&fsi, 0, sizeof(fsi));
        if (!GetFileInformationByHandle(fs->h, &finfo)) {
            rc = error(GetLastError());
        } else if (finfo.nNumberOfLinks == 0 ||
                   (GetFileInformationByHandleEx(fs->h, FileStandardInfo, &fsi, (DWORD)sizeof(fsi)) &&
                    (fsi.DeletePending || fsi.NumberOfLinks == 0))) {
            *same = 0;
        } else {
            HANDLE nh = INVALID_HANDLE_VALUE;
            int orc = nt_open_rel(ds->h, leaf, wlen, FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                                  FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                  NT_FILE_OPEN,
                                  NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                                  &nh, NULL);
            if (orc == 0) {
                BY_HANDLE_FILE_INFORMATION ninfo;
                if (GetFileInformationByHandle(nh, &ninfo) &&
                    !(ninfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) &&
                    !((ninfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(nh)) &&
                    ninfo.dwVolumeSerialNumber == finfo.dwVolumeSerialNumber &&
                    ninfo.nFileIndexHigh == finfo.nFileIndexHigh &&
                    ninfo.nFileIndexLow == finfo.nFileIndexLow) {
                    *same = 1;
                }
                CloseHandle(nh);
            } else if (orc != MISSING && orc != (int)ERROR_DELETE_PENDING) {
                rc = orc;
            }
        }
    }
    (void)done(fs, 0);
    free(leaf);
    return done(ds, rc);
}

int blood_mediaio_win_create_sub_dir_at(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n,
                                        uint32_t perm, uint64_t *key) {
    if (!owner || perm > 0777) return BAD;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    Slot *child = reserve(owner, key);
    if (!child) { free(leaf); return ERROR_TOO_MANY_OPEN_FILES; }
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return drop(child, STALE);
    }
    HANDLE h = INVALID_HANDLE_VALUE;
    rc = nt_open_rel(ds->h, leaf, wlen, FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                     FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                     NT_FILE_CREATE,
                     NT_FILE_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                     &h, NULL);
    (void)done(ds, 0);
    free(leaf);
    if (rc) return drop(child, rc);
    child->h = h;
    rc = check_dir_handle_no_link(child->h);
    if (rc) return drop(child, rc);
    child->is_dir = 1;
    return done(child, 0);
}

int blood_mediaio_win_rename_dir_at(uint64_t dir_key, uint64_t child_key,
                                    const uint8_t *fp, size_t fn, const uint8_t *tp, size_t tn,
                                    int allow_fallback) {
    (void)allow_fallback;
    WCHAR *from = NULL;
    WCHAR *to = NULL;
    size_t flen = 0, tlen = 0;
    int rc = leaf_wide(fp, fn, &from, &flen);
    if (rc) return rc;
    rc = leaf_wide(tp, tn, &to, &tlen);
    if (rc) { free(from); return rc; }
    PFN_NtCreateFile create_fn;
    PFN_NtSetInformationFile set_fn;
    PFN_RtlNtStatusToDosError err_fn;
    rc = nt_procs(&create_fn, &set_fn, &err_fn);
    if (rc) { free(from); free(to); return rc; }
    Slot *ds = NULL;
    Slot *cs = NULL;
    rc = pin_two(dir_key, child_key, &ds, &cs);
    if (rc) { free(from); free(to); return rc; }
    if (!ds->is_dir || ds->h == INVALID_HANDLE_VALUE || !cs->is_dir || cs->h == INVALID_HANDLE_VALUE) {
        rc = STALE;
    } else {
        BY_HANDLE_FILE_INFORMATION cinfo;
        if (!GetFileInformationByHandle(cs->h, &cinfo)) {
            rc = error(GetLastError());
        } else if ((cinfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(cs->h)) {
            rc = LINK;
        } else if (!(cinfo.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)) {
            rc = SPECIAL;
        } else {
            HANDLE th = INVALID_HANDLE_VALUE;
            rc = nt_open_rel(ds->h, from, flen, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                             FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NT_FILE_OPEN,
                             NT_FILE_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                             &th, NULL);
            if (!rc) {
                BY_HANDLE_FILE_INFORMATION oinfo;
                if (!GetFileInformationByHandle(th, &oinfo)) {
                    rc = error(GetLastError());
                } else if ((oinfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(th)) {
                    rc = LINK;
                } else if (!(oinfo.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
                           oinfo.dwVolumeSerialNumber != cinfo.dwVolumeSerialNumber ||
                           oinfo.nFileIndexHigh != cinfo.nFileIndexHigh ||
                           oinfo.nFileIndexLow != cinfo.nFileIndexLow) {
                    rc = FORBIDDEN;
                } else if (wcscmp(from, to) != 0) {
                    rc = nt_rename_noreplace(set_fn, err_fn, th, ds->h, to, tlen);
                }
                CloseHandle(th);
            }
        }
    }
    (void)done(cs, 0);
    free(from);
    free(to);
    return done(ds, rc);
}

int blood_mediaio_win_publish_file_at(uint64_t dir_key, uint64_t file_key,
                                      const uint8_t *fp, size_t fn, const uint8_t *tp, size_t tn,
                                      int allow_fallback) {
    (void)allow_fallback;
    WCHAR *from = NULL;
    WCHAR *to = NULL;
    size_t flen = 0, tlen = 0;
    int rc = leaf_wide(fp, fn, &from, &flen);
    if (rc) { (void)blood_mediaio_win_close(file_key); return rc; }
    rc = leaf_wide(tp, tn, &to, &tlen);
    if (rc) { free(from); (void)blood_mediaio_win_close(file_key); return rc; }
    PFN_NtCreateFile create_fn;
    PFN_NtSetInformationFile set_fn;
    PFN_RtlNtStatusToDosError err_fn;
    rc = nt_procs(&create_fn, &set_fn, &err_fn);
    if (rc) { free(from); free(to); (void)blood_mediaio_win_close(file_key); return rc; }
    Slot *ds = NULL;
    Slot *fs = NULL;
    rc = pin_two(dir_key, file_key, &ds, &fs);
    if (rc) { free(from); free(to); (void)blood_mediaio_win_close(file_key); return rc; }
    HANDLE th = INVALID_HANDLE_VALUE;
    if (!ds->is_dir || ds->h == INVALID_HANDLE_VALUE || fs->is_dir || fs->dir || fs->h == INVALID_HANDLE_VALUE) {
        rc = STALE;
    } else {
        BY_HANDLE_FILE_INFORMATION finfo;
        if (!GetFileInformationByHandle(fs->h, &finfo)) {
            rc = error(GetLastError());
        } else if (finfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) {
            rc = SPECIAL;
        } else {
            rc = nt_open_rel(ds->h, from, flen, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                             FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NT_FILE_OPEN,
                             NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                             &th, NULL);
            if (!rc) {
                BY_HANDLE_FILE_INFORMATION oinfo;
                if (!GetFileInformationByHandle(th, &oinfo)) {
                    rc = error(GetLastError());
                } else if ((oinfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(th)) {
                    rc = LINK;
                } else if ((oinfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) ||
                           oinfo.dwVolumeSerialNumber != finfo.dwVolumeSerialNumber ||
                           oinfo.nFileIndexHigh != finfo.nFileIndexHigh ||
                           oinfo.nFileIndexLow != finfo.nFileIndexLow) {
                    rc = FORBIDDEN;
                }
            }
        }
    }
    /* Close the writer handle before renaming the verified DELETE handle `th`
     * so filesystems that disallow renaming with an active writer succeed. */
    int crc = drop(fs, 0);
    if (!rc && crc) rc = crc;
    if (!rc && th != INVALID_HANDLE_VALUE && wcscmp(from, to) != 0) {
        rc = nt_rename_noreplace(set_fn, err_fn, th, ds->h, to, tlen);
    }
    if (th != INVALID_HANDLE_VALUE) CloseHandle(th);
    free(from);
    free(to);
    return done(ds, rc);
}

int blood_mediaio_win_discard_file_at(uint64_t dir_key, uint64_t file_key, const uint8_t *p, size_t n) {
    WCHAR *leaf = NULL;
    size_t wlen = 0;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) { (void)blood_mediaio_win_close(file_key); return rc; }
    Slot *ds = NULL;
    Slot *fs = NULL;
    rc = pin_two(dir_key, file_key, &ds, &fs);
    if (rc) { free(leaf); (void)blood_mediaio_win_close(file_key); return rc; }
    HANDLE th = INVALID_HANDLE_VALUE;
    int matched = 0;
    if (!ds->is_dir || ds->h == INVALID_HANDLE_VALUE || fs->is_dir || fs->dir || fs->h == INVALID_HANDLE_VALUE) {
        rc = STALE;
    } else {
        if (fs->writable) {
            LARGE_INTEGER zero;
            zero.QuadPart = 0;
            if (SetFilePointerEx(fs->h, zero, NULL, FILE_BEGIN)) (void)SetEndOfFile(fs->h);
        }
        BY_HANDLE_FILE_INFORMATION finfo;
        if (!GetFileInformationByHandle(fs->h, &finfo)) {
            rc = error(GetLastError());
        } else if (finfo.nNumberOfLinks > 0 &&
                   !(finfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE))) {
            int orc = nt_open_rel(ds->h, leaf, wlen, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                                  FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                  NT_FILE_OPEN,
                                  NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                                  &th, NULL);
            if (orc == 0) {
                BY_HANDLE_FILE_INFORMATION oinfo;
                if (GetFileInformationByHandle(th, &oinfo) &&
                    !(oinfo.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) &&
                    !((oinfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(th)) &&
                    oinfo.dwVolumeSerialNumber == finfo.dwVolumeSerialNumber &&
                    oinfo.nFileIndexHigh == finfo.nFileIndexHigh &&
                    oinfo.nFileIndexLow == finfo.nFileIndexLow) {
                    matched = 1;
                }
            } else if (orc != MISSING && orc != (int)ERROR_DELETE_PENDING) {
                rc = orc;
            }
        }
    }
    int crc = drop(fs, 0);
    if (!rc && crc) rc = crc;
    if (matched && th != INVALID_HANDLE_VALUE) {
        FILE_DISPOSITION_INFO di;
        di.DeleteFile = TRUE;
        if (!SetFileInformationByHandle(th, FileDispositionInfo, &di, (DWORD)sizeof(di)) && !rc) {
            rc = error(GetLastError());
        }
    }
    if (th != INVALID_HANDLE_VALUE) CloseHandle(th);
    free(leaf);
    return done(ds, rc);
}

typedef LONG (WINAPI *PFN_NtQueryVolumeInformationFile)(HANDLE, PVOID, PVOID, ULONG, ULONG);
typedef struct {
    LARGE_INTEGER TotalAllocationUnits;
    LARGE_INTEGER CallerAvailableAllocationUnits;
    LARGE_INTEGER ActualAvailableAllocationUnits;
    ULONG SectorsPerAllocationUnit;
    ULONG BytesPerSector;
} NT_FS_FULL_SIZE_INFO;
typedef struct {
    ULONG DeviceType;
    ULONG Characteristics;
} NT_FS_DEVICE_INFO;

int blood_mediaio_win_probe_fd(uint64_t dir_key, Volume *out) {
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        return STALE;
    }
    /* Query volume info directly on the held handle to avoid path re-resolution. */
    HMODULE nt = GetModuleHandleW(L"ntdll.dll");
    PFN_NtQueryVolumeInformationFile qv = nt
        ? (PFN_NtQueryVolumeInformationFile)(void *)GetProcAddress(nt, "NtQueryVolumeInformationFile")
        : NULL;
    DWORD serial = 0, flags = 0;
    WCHAR name[32] = {0};
    if (qv && GetVolumeInformationByHandleW(ds->h, NULL, 0, &serial, NULL, &flags, name, 32)) {
        NT_IO_STATUS_BLOCK iosb = {0};
        NT_FS_FULL_SIZE_INFO fsi;
        NT_FS_DEVICE_INFO dev;
        memset(&fsi, 0, sizeof(fsi));
        memset(&dev, 0, sizeof(dev));
        LONG st_sz = qv(ds->h, &iosb, &fsi, (ULONG)sizeof(fsi), 7);
        LONG st_dv = qv(ds->h, &iosb, &dev, (ULONG)sizeof(dev), 4);
        if (st_sz >= 0 && fsi.TotalAllocationUnits.QuadPart >= 0 && fsi.CallerAvailableAllocationUnits.QuadPart >= 0) {
            uint64_t block = (uint64_t)fsi.SectorsPerAllocationUnit * (uint64_t)fsi.BytesPerSector;
            out->device = serial;
            out->block = block;
            out->total = sat_mul(block, (uint64_t)fsi.TotalAllocationUnits.QuadPart);
            out->avail = sat_mul(block, (uint64_t)fsi.CallerAvailableAllocationUnits.QuadPart);
            out->readonly = !!(flags & FILE_READ_ONLY_VOLUME);
            out->remote = (st_dv >= 0) ? !!(dev.Characteristics & 0x00000010u) : 0;
            return done(ds, utf8(name, out->name, sizeof(out->name), &out->length));
        }
    }
    WCHAR *path = malloc(PATH_ROOM * sizeof(WCHAR));
    if (!path) return done(ds, ERROR_NOT_ENOUGH_MEMORY);
    DWORD got = GetFinalPathNameByHandleW(ds->h, path, PATH_ROOM, VOLUME_NAME_DOS);
    int rc = 0;
    if (!got || (size_t)got >= PATH_ROOM) rc = got ? BAD : error(GetLastError());
    else rc = volume(path, out);
    free(path);
    return done(ds, rc);
}

int blood_mediaio_win_acquire_lease(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, uint64_t *key) {
    *key = 0;
    if (!owner) return BAD;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    uint64_t minted = 0;
    Slot *child = reserve(owner, &minted);
    if (!child) { free(leaf); return ERROR_TOO_MANY_OPEN_FILES; }
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return drop(child, STALE);
    }
    HANDLE h = INVALID_HANDLE_VALUE;
    int writable = 1;
    /* Deny write and delete sharing so the lock file cannot be replaced while held. */
    rc = nt_open_rel(ds->h, leaf, wlen, FILE_GENERIC_READ | FILE_GENERIC_WRITE | SYNCHRONIZE,
                     FILE_SHARE_READ,
                     NT_FILE_OPEN_IF,
                     NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                     &h, NULL);
    if (rc == DENIED) {
        /* An existing read-only lock file can still be leased exclusively with no sharing. */
        int rrc = nt_open_rel(ds->h, leaf, wlen, FILE_GENERIC_READ | SYNCHRONIZE,
                              0,
                              NT_FILE_OPEN,
                              NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                              &h, NULL);
        if (rrc == 0) { rc = 0; writable = 0; }
        else if (rrc != MISSING) rc = rrc;
    }
    (void)done(ds, 0);
    free(leaf);
    if (rc) return drop(child, rc);
    child->h = h;
    child->writable = writable;
    if (GetFileType(child->h) != FILE_TYPE_DISK) return drop(child, SPECIAL);
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(child->h, &info)) return drop(child, error(GetLastError()));
    if ((info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) && is_name_surrogate_handle(child->h)) return drop(child, LINK);
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY)) return drop(child, SPECIAL);
    if (info.nNumberOfLinks != 1) return drop(child, FORBIDDEN);
    *key = minted;
    return done(child, 0);
}

int blood_mediaio_win_is_locked_at(uint64_t dir_key, const uint8_t *p, size_t n, int *locked) {
    *locked = 0;
    WCHAR *leaf;
    size_t wlen;
    int rc = leaf_wide(p, n, &leaf, &wlen);
    if (rc) return rc;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->h == INVALID_HANDLE_VALUE) {
        if (ds) (void)done(ds, 0);
        free(leaf);
        return STALE;
    }
    HANDLE h = INVALID_HANDLE_VALUE;
    rc = nt_open_rel(ds->h, leaf, wlen, FILE_GENERIC_READ | FILE_GENERIC_WRITE | SYNCHRONIZE,
                     FILE_SHARE_READ | FILE_SHARE_DELETE,
                     NT_FILE_OPEN,
                     NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                     &h, NULL);
    if (rc == DENIED) {
        int rrc = nt_open_rel(ds->h, leaf, wlen, FILE_GENERIC_READ | SYNCHRONIZE,
                              0,
                              NT_FILE_OPEN,
                              NT_FILE_NON_DIRECTORY_FILE | NT_FILE_SYNCHRONOUS_IO_NONALERT | NT_FILE_OPEN_REPARSE_POINT,
                              &h, NULL);
        if (rrc != MISSING) rc = rrc;
    }
    (void)done(ds, 0);
    free(leaf);
    if (rc == 0) {
        CloseHandle(h);
        return 0;
    }
    if (rc == MISSING || rc == PROTECTED) return 0;
    if (rc == (int)ERROR_SHARING_VIOLATION || rc == (int)ERROR_LOCK_VIOLATION) {
        *locked = 1;
        return 0;
    }
    return rc;
}
