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
#include <aclapi.h>
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#include <string.h>
#include <wchar.h>

/* TOKEN_USER points into its own backing allocation. Never copy a filled
 * buffer or the absolute security descriptor that refers to it. */
typedef union {
    TOKEN_USER user;
    BYTE storage[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
} Identity;

typedef struct {
    Identity user;
    DWORD acl[(sizeof(ACL) + sizeof(ACCESS_ALLOWED_ACE) + SECURITY_MAX_SID_SIZE + 3) / 4];
    SECURITY_DESCRIPTOR sd;
    SECURITY_ATTRIBUTES sa;
} Security;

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

static BOOL secure(Security *s, DWORD rights) {
    PSID me = process_user(GetCurrentProcess(), &s->user);
    PACL acl = (PACL)s->acl;
    if (!me || !InitializeAcl(acl, sizeof(s->acl), ACL_REVISION) ||
        !AddAccessAllowedAce(acl, ACL_REVISION, rights, me) ||
        !InitializeSecurityDescriptor(&s->sd, SECURITY_DESCRIPTOR_REVISION) ||
        !SetSecurityDescriptorOwner(&s->sd, me, FALSE) ||
        !SetSecurityDescriptorDacl(&s->sd, TRUE, acl, FALSE) ||
        !SetSecurityDescriptorControl(&s->sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED)) return FALSE;
    s->sa = (SECURITY_ATTRIBUTES){sizeof(s->sa), &s->sd, FALSE};
    return TRUE;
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

HANDLE blood_winipc_create_pipe(const WCHAR *path, BOOL first) {
    Security sec;
    if (!pipe_name(path)) { SetLastError(ERROR_INVALID_NAME); return INVALID_HANDLE_VALUE; }
    if (!secure(&sec, FILE_ALL_ACCESS)) { SetLastError(ERROR_ACCESS_DENIED); return INVALID_HANDLE_VALUE; }
    return CreateNamedPipeW(path, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED |
                           (first ? FILE_FLAG_FIRST_PIPE_INSTANCE : 0),
                           PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                           PIPE_UNLIMITED_INSTANCES, 65536, 65536, 0, &sec.sa);
}

/* A process handle pins the PID until the reactor retires the connection.
 * Recheck liveness and the endpoint after obtaining the pin, in both roles. */
static HANDLE peer_process(HANDLE pipe, BOOL server, PSID me, DWORD *pid) {
    ULONG id, again;
    if (!(server ? GetNamedPipeClientProcessId(pipe, &id) : GetNamedPipeServerProcessId(pipe, &id)))
        return NULL;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, id);
    if (!h) return NULL;
    Identity peer;
    PSID sid = process_user(h, &peer);
    if (!sid || !EqualSid(me, sid) || WaitForSingleObject(h, 0) != WAIT_TIMEOUT ||
        !(server ? GetNamedPipeClientProcessId(pipe, &again) : GetNamedPipeServerProcessId(pipe, &again)) ||
        again != id) {
        CloseHandle(h);
        return NULL;
    }
    *pid = id;
    return h;
}

BOOL blood_winipc_verify_client(HANDLE pipe, DWORD *pid, HANDLE *pin) {
    Identity self, peer;
    PSID me = process_user(GetCurrentProcess(), &self);
    HANDLE process = me ? peer_process(pipe, TRUE, me, pid) : NULL;
    BOOL ok = FALSE;
    if (process && ImpersonateNamedPipeClient(pipe)) {
        HANDLE token;
        PSID sid = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, TRUE, &token)
                       ? token_user(token, &peer) : NULL;
        ok = sid && EqualSid(me, sid);
        /* No return, allocation or user callback in the impersonation scope. */
        if (!RevertToSelf()) {
            (void)SetThreadToken(NULL, NULL);
            ok = FALSE;
        }
    }
    if (!ok) {
        if (process) CloseHandle(process);
        SetLastError(ERROR_ACCESS_DENIED);
        return FALSE;
    }
    *pin = process;
    return TRUE;
}

HANDLE blood_winipc_connect_pipe(const WCHAR *path, HANDLE *pin) {
    if (!pipe_name(path)) { SetLastError(ERROR_INVALID_NAME); return INVALID_HANDLE_VALUE; }
    HANDLE pipe = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                              FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    if (pipe == INVALID_HANDLE_VALUE) return pipe;
    Identity self;
    PSID me = process_user(GetCurrentProcess(), &self);
    DWORD pid;
    HANDLE server = me && owned(pipe, SE_FILE_OBJECT, me) ? peer_process(pipe, FALSE, me, &pid) : NULL;
    if (!server) {
        CloseHandle(pipe);
        SetLastError(ERROR_ACCESS_DENIED);
        return INVALID_HANDLE_VALUE;
    }
    *pin = server;
    return pipe;
}

/* The first reserved word carries logical unlink. NT section names disappear
 * only at last close, so creating a replacement must wait for old users. */
typedef _Atomic uint64_t Word;
typedef struct {
    _Alignas(64) _Atomic uint32_t magic;
    uint16_t version, reserved;
    uint32_t cap;
    _Atomic uint32_t len;
    Word seq, epoch, unlinked;
    uint64_t padding[3];
    Word data[];
} Header;
_Static_assert(sizeof(Header) == 64 && offsetof(Header, data) == 64, "snapshot ABI");
_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2 && ATOMIC_INT_LOCK_FREE == 2, "lock-free shared words");

enum { MAGIC = 0x314d4853, LIMIT = 67108864, VIEWS = 256 };
enum { MISSING = -1, EXISTS = -2, DENIED = -3, BAD = -4, BUSY = -5, STALE = -6, LARGE = -7 };

static int failure(DWORD e) {
    switch (e) {
    case ERROR_FILE_NOT_FOUND: return MISSING;
    case ERROR_ALREADY_EXISTS: return EXISTS;
    case ERROR_ACCESS_DENIED: return DENIED;
    case ERROR_INVALID_NAME: case ERROR_INVALID_PARAMETER: return BAD;
    default: return (int)e;
    }
}

static int local_name(WCHAR out[40], const char *s, size_t n) {
    if (n < 2 || n > 31 || s[0] != '/' || memchr(s, 0, n) || memchr(s + 1, '/', n - 1) ||
        memchr(s, '\\', n) || (n == 2 && s[1] == '.') || (n == 3 && !memcmp(s, "/..", 3))) return BAD;
    memcpy(out, L"Local\\", 6 * sizeof(WCHAR));
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s + 1, (int)n - 1, out + 6, 33);
    if (!len) return BAD;
    out[6 + len] = 0;
    return 0;
}

static size_t extent(uint32_t cap) { return sizeof(Header) + ((cap + 7u) & ~7u); }

typedef struct {
    HANDLE mapping;
    Header *h;
    uint32_t cap;
    int writer;
    uint64_t owner;
    Word seen, state;
} View;

static View views[VIEWS];
static SRWLOCK registry = SRWLOCK_INIT;
#define RETIRING UINT64_C(0x80000000)
#define GENERATION UINT64_C(0xffffffff00000000)

static void detach(View *v) {
    UnmapViewOfFile(v->h);
    CloseHandle(v->mapping);
    v->h = NULL;
    v->owner = 0;
}

static int attach(View *v, const WCHAR *name, uint32_t cap, int unlinking) {
    HANDLE mapping;
    if (cap) {
        Security sec;
        if (!secure(&sec, GENERIC_ALL)) return DENIED;
        SetLastError(ERROR_SUCCESS);
        mapping = CreateFileMappingW(INVALID_HANDLE_VALUE, &sec.sa, PAGE_READWRITE, 0,
                                     (DWORD)extent(cap), name);
        if (!mapping) return failure(GetLastError());
        if (GetLastError() == ERROR_ALREADY_EXISTS) { CloseHandle(mapping); return EXISTS; }
    } else {
        Identity self;
        PSID me = process_user(GetCurrentProcess(), &self);
        if (!me) return DENIED;
        mapping = OpenFileMappingW(FILE_MAP_READ | READ_CONTROL | (unlinking ? FILE_MAP_WRITE : 0),
                                   FALSE, name);
        if (!mapping) return failure(GetLastError());
        if (!owned(mapping, SE_KERNEL_OBJECT, me)) { CloseHandle(mapping); return DENIED; }
    }
    Header *h = MapViewOfFile(mapping, cap || unlinking ? FILE_MAP_WRITE : FILE_MAP_READ, 0, 0, 0);
    if (!h) { int rc = failure(GetLastError()); CloseHandle(mapping); return rc; }
    v->mapping = mapping;
    v->h = h;
    v->writer = cap != 0;
    if (cap) {
        h->version = 1;
        h->cap = cap;
        atomic_init(&h->len, 0);
        atomic_init(&h->seq, 0);
        atomic_init(&h->epoch, 0);
        atomic_init(&h->unlinked, 0);
        atomic_store_explicit(&h->magic, MAGIC, memory_order_release);
    } else {
        MEMORY_BASIC_INFORMATION info;
        if (!VirtualQuery(h, &info, sizeof(info)) || info.State != MEM_COMMIT ||
            info.RegionSize < sizeof(Header) || atomic_load_explicit(&h->magic, memory_order_acquire) != MAGIC ||
            h->version != 1 || !(cap = h->cap) || cap > LIMIT || extent(cap) > info.RegionSize) {
            detach(v);
            return BAD;
        }
        if (atomic_load_explicit(&h->unlinked, memory_order_acquire)) {
            detach(v);
            return MISSING;
        }
    }
    v->cap = cap;
    atomic_store(&v->seen, 0);
    return 0;
}

int blood_winipc_unlink(const char *s, size_t n) {
    WCHAR name[40];
    if (local_name(name, s, n)) return BAD;
    View temp = {0};
    int rc = attach(&temp, name, 0, 1);
    if (rc) return rc;
    uint64_t old = atomic_exchange(&temp.h->unlinked, 1);
    detach(&temp);
    return old ? MISSING : 0;
}

int blood_winipc_map(uint64_t owner, const char *s, size_t n, uint32_t cap, uint64_t *key) {
    WCHAR name[40];
    if (!owner || cap > LIMIT || local_name(name, s, n)) return BAD;
    AcquireSRWLockExclusive(&registry);
    int rc = BUSY;
    for (uint32_t i = 0; i < VIEWS; ++i) {
        View *v = &views[i];
        uint64_t gen = atomic_load(&v->state) >> 32;
        if (v->owner || gen == UINT32_MAX) continue;
        rc = attach(v, name, cap, 0);
        if (!rc) {
            v->owner = owner;
            *key = ((gen + 1) << 32) | i;
            atomic_store(&v->state, *key & GENERATION);
        }
        break;
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

/* A pin is one low-word reference. The retiring bit blocks new pins before
 * teardown waits for existing copies. Only map/unmap take the registry lock. */
static View *pin_view(uint64_t owner, uint64_t key) {
    if (!owner || !(key >> 32) || (uint32_t)key >= VIEWS) return NULL;
    View *v = &views[(uint32_t)key];
    uint64_t state = atomic_load(&v->state);
    while ((state & GENERATION) == (key & GENERATION) && (uint32_t)state < RETIRING - 1) {
        if (atomic_compare_exchange_weak(&v->state, &state, state + 1)) {
            if (v->owner == owner) return v;
            atomic_fetch_sub(&v->state, 1);
            break;
        }
    }
    return NULL;
}

static int unpin(View *v, int rc) {
    atomic_fetch_sub(&v->state, 1);
    return rc;
}

static void retire(View *v) {
    atomic_fetch_or(&v->state, RETIRING);
    while ((uint32_t)atomic_load(&v->state) != RETIRING) YieldProcessor();
    detach(v);
}

void blood_winipc_unmap(uint64_t owner, uint64_t key) {
    if (!owner || (uint32_t)key >= VIEWS) return;
    AcquireSRWLockExclusive(&registry);
    View *v = &views[(uint32_t)key];
    if (v->owner == owner && (atomic_load(&v->state) >> 32) == (key >> 32)) retire(v);
    ReleaseSRWLockExclusive(&registry);
}

void blood_winipc_release(uint64_t owner) {
    if (!owner) return;
    AcquireSRWLockExclusive(&registry);
    for (View *v = views; v < views + VIEWS; ++v) if (v->owner == owner) retire(v);
    ReleaseSRWLockExclusive(&registry);
}

/* Payload words, including the padded tail, are atomic even during a failed
 * copy. The release/acquire fences bracket overlapping writes and reads. */
int blood_winipc_publish(uint64_t owner, uint64_t key, uint64_t epoch, const uint8_t *src, size_t n) {
    View *v = pin_view(owner, key);
    if (!v) return STALE;
    if (!v->writer) return unpin(v, DENIED);
    Header *h = v->h;
    uint64_t seq = atomic_load_explicit(&h->seq, memory_order_relaxed);
    if (n > v->cap || seq >= UINT64_MAX - 1) return unpin(v, LARGE);
    if ((seq & 1) || !atomic_compare_exchange_strong(&h->seq, &seq, seq + 1)) return unpin(v, BUSY);
    atomic_thread_fence(memory_order_release);
    atomic_store_explicit(&h->len, (uint32_t)n, memory_order_relaxed);
    atomic_store_explicit(&h->epoch, epoch, memory_order_relaxed);
    size_t words = n / 8;
    for (size_t i = 0; i < words; ++i) {
        uint64_t word;
        memcpy(&word, src + i * 8, 8);
        atomic_store_explicit(&h->data[i], word, memory_order_relaxed);
    }
    if (n % 8) {
        uint64_t tail = 0;
        memcpy(&tail, src + words * 8, n % 8);
        atomic_store_explicit(&h->data[words], tail, memory_order_relaxed);
    }
    atomic_store_explicit(&h->seq, seq + 2, memory_order_release);
    return unpin(v, 0);
}

int blood_winipc_read(uint64_t owner, uint64_t key, uint8_t *dst, size_t cap,
                      uint64_t *seq, uint64_t *epoch, uint32_t *len) {
    View *v = pin_view(owner, key);
    if (!v) return STALE;
    Header *h = v->h;
    *seq = 0;
    for (int i = 0; i < 8; ++i) {
        uint64_t a = atomic_load_explicit(&h->seq, memory_order_acquire);
        uint64_t seen = atomic_load_explicit(&v->seen, memory_order_relaxed);
        if (a <= seen) break;
        if (a & 1) continue;
        uint32_t n = atomic_load_explicit(&h->len, memory_order_relaxed);
        uint64_t e = atomic_load_explicit(&h->epoch, memory_order_relaxed);
        if (n <= cap && n <= v->cap) {
            size_t words = n / 8;
            for (size_t j = 0; j < words; ++j) {
                uint64_t word = atomic_load_explicit(&h->data[j], memory_order_relaxed);
                memcpy(dst + j * 8, &word, 8);
            }
            if (n % 8) {
                uint64_t tail = atomic_load_explicit(&h->data[words], memory_order_relaxed);
                memcpy(dst + words * 8, &tail, n % 8);
            }
        }
        atomic_thread_fence(memory_order_acquire);
        if (a != atomic_load_explicit(&h->seq, memory_order_relaxed)) continue;
        if (n > v->cap || n > cap) return unpin(v, LARGE);
        if (!atomic_compare_exchange_strong(&v->seen, &seen, a)) continue;
        *seq = a;
        *epoch = e;
        *len = n;
        break;
    }
    return unpin(v, 0);
}
