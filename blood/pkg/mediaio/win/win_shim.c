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
    int dir, first, writable;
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
    if (s->h != INVALID_HANDLE_VALUE && !(s->dir ? FindClose(s->h) : CloseHandle(s->h)) && !rc)
        rc = error(GetLastError());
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

static int open_disk(Slot *s, const WCHAR *path, int mode, int nofollow, int direct, uint64_t reserve) {
    DWORD flags = FILE_FLAG_BACKUP_SEMANTICS | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    if (nofollow) flags |= FILE_FLAG_OPEN_REPARSE_POINT;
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
    if (nofollow && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)) return LINK;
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
        *kind = a & FILE_ATTRIBUTE_REPARSE_POINT ? 3 : a & FILE_ATTRIBUTE_DIRECTORY ? 2 :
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
