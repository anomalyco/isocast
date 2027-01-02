// One offer per control connection. The control pipe supplied the peer PID
// and a fresh 128-bit ticket; neither is taken on trust from this pipe.
// Request: ticket[16], adapter LUID. Reply: slots, kind, LUID, handles[8].
// All integers little endian. Kind 1: keyed BGRA texture. Kind 2: read-only
// tightly packed BGRA section. The JSON release returns a slot to the writer.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <sddl.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include "../../../pkg/frame/dxgi/include/blood_dxgi.h"

extern void iso_random(uint8_t *, size_t);

typedef union { TOKEN_USER user; BYTE buf[sizeof(TOKEN_USER)+SECURITY_MAX_SID_SIZE]; } User;
static PSID user_sid(HANDLE process, User *u) {
    HANDLE token;
    DWORD n;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return NULL;
    BOOL ok = GetTokenInformation(token, TokenUser, u, sizeof(*u), &n);
    CloseHandle(token);
    return ok && IsValidSid(u->user.User.Sid) ? u->user.User.Sid : NULL;
}

// Caller owns the returned LocalAlloc descriptor. No inherited ACEs, no
// network clients, no Administrators-group access on elevated launches.
PSECURITY_DESCRIPTOR iso_user_security(void) {
    User u;
    PSID sid = user_sid(GetCurrentProcess(), &u);
    WCHAR *text = NULL, acl[512];
    if (!sid || !ConvertSidToStringSidW(sid, &text)) return NULL;
    int n = swprintf(acl, ARRAYSIZE(acl), L"O:%lsD:P(A;;GA;;;%ls)", text, text);
    LocalFree(text);
    PSECURITY_DESCRIPTOR sd = NULL;
    if (n <= 0 || !ConvertStringSecurityDescriptorToSecurityDescriptorW(acl, SDDL_REVISION_1, &sd, NULL))
        return NULL;
    return sd;
}

enum { TEXTURE = 1, SECTION = 2, BASE = 19800 };
typedef struct {
    uint32_t count, kind;
    uint64_t luid, handles[8];
} Reply;
typedef struct {
    Reply reply;
    HANDLE peer;
    BYTE ticket[16];
    BYTE *views[8];
    size_t bytes;
    bool writing[8];
} Offer;
static Offer offers[4];
static SRWLOCK guard = SRWLOCK_INIT;
static HANDLE server;
static ULONGLONG deadline;
static bool replied;
_Static_assert(sizeof(Reply) == 80, "ring reply ABI");

static void clear(Offer *o) {
    if (o->peer) CloseHandle(o->peer);
    for (unsigned i=0; i<o->reply.count; i++) {
        uint64_t h = o->reply.handles[i];
        if (o->views[i]) UnmapViewOfFile(o->views[i]);
        if (h && o->reply.kind == TEXTURE) blood_dxgi_close_shared_handle(h);
        else if (h) CloseHandle((HANDLE)(uintptr_t)h);
    }
    memset(o, 0, sizeof(*o));
}

bool iso_ring_open(const char *name, size_t n) {
    if (server) return true;
    WCHAR path[128] = L"\\\\.\\pipe\\";
    if (!n || n > 96 || memchr(name, 0, n) || memchr(name, '\\', n) || memchr(name, '/', n)) return false;
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, name, (int)n, path+9, 96)) return false;
    SECURITY_ATTRIBUTES sa = {sizeof sa, iso_user_security(), FALSE};
    if (!sa.lpSecurityDescriptor) return false;
    HANDLE pipe = CreateNamedPipeW(path, PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
        1, 256, 256, 0, &sa);
    LocalFree(sa.lpSecurityDescriptor);
    if (pipe == INVALID_HANDLE_VALUE) return false;
    server = pipe;
    return true;
}

void iso_ring_release_idle(void) {
    AcquireSRWLockExclusive(&guard);
    for (unsigned i=0; i<4; i++) clear(&offers[i]);
    ReleaseSRWLockExclusive(&guard);
    for (uint16_t b=19800; b<19804; b++) (void)blood_dxgi_free_bank(b);
}

void iso_ring_close(void) {
    if (server) CloseHandle(server);
    server = NULL;
    deadline = 0;
    replied = false;
    AcquireSRWLockExclusive(&guard);
    for (unsigned i=0; i<4; i++) clear(&offers[i]);
    ReleaseSRWLockExclusive(&guard);
}

static uint64_t token_for(unsigned bank, unsigned slot) {
    return (uint64_t)bank << 48 | (uint64_t)slot << 32 | 1;
}

// A token remains active for the bank's lifetime. The registry rejects a
// second activation of the same generation, even after deactivation.
static bool allocate(Offer *o, uint16_t bank, uint16_t count, UINT w, UINT h, bool shared) {
    if (blood_dxgi_alloc_bank(bank, count, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, shared, 0)) return false;
    o->reply.count = count;
    o->reply.kind = shared ? TEXTURE : SECTION;
    o->reply.luid = blood_dxgi_adapter_luid();
    o->bytes = (size_t)w*h*4;
    for (UINT i=0; i<count; i++) {
        uint64_t t = token_for(bank, i);
        if (blood_dxgi_activate(t)) goto fail;
        if (shared) {
            if (blood_dxgi_create_shared_handle(t, &o->reply.handles[i]) ||
                blood_dxgi_acquire_key(t, 0, 0) || blood_dxgi_release_key(t, 0)) goto fail;
        } else {
            uint64_t nonce[2];
            iso_random((BYTE *)nonce, sizeof nonce);
            if (!(nonce[0] | nonce[1])) goto fail;
            WCHAR name[80];
            swprintf(name, ARRAYSIZE(name), L"Local\\isocast-bgra-%016llx%016llx",
                     (unsigned long long)nonce[0], (unsigned long long)nonce[1]);
            SECURITY_ATTRIBUTES sa = {sizeof sa, iso_user_security(), FALSE};
            if (!sa.lpSecurityDescriptor) goto fail;
            // No predictable name for a stale client to reopen. Only the
            // authenticated peer receives a read-only duplicate.
            SetLastError(ERROR_SUCCESS);
            HANDLE map = CreateFileMappingW(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0, (DWORD)o->bytes, name);
            DWORD err = GetLastError();
            LocalFree(sa.lpSecurityDescriptor);
            if (!map) goto fail;
            if (err == ERROR_ALREADY_EXISTS) { CloseHandle(map); goto fail; }
            o->reply.handles[i] = (uintptr_t)map;
            o->views[i] = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, o->bytes);
            if (!o->views[i]) goto fail;
        }
    }
    return true;
fail:
    clear(o);
    blood_dxgi_free_bank(bank);
    return false;
}

bool iso_ring_alloc(uint16_t bank, uint16_t slots, UINT w, UINT h) {
    if (bank < BASE || bank >= BASE+4 || slots < 2 || slots > 8 || !w || !h ||
        w > 16384 || h > 16384 || (uint64_t)w*h*slots > 67108864) return false;
    Offer next = {0};
    if (!allocate(&next, bank, slots, w, h, true) && !allocate(&next, bank, slots, w, h, false)) return false;
    AcquireSRWLockExclusive(&guard);
    Offer *o = &offers[bank-BASE];
    clear(o);
    *o = next;
    ReleaseSRWLockExclusive(&guard);
    return true;
}

bool iso_ring_offer(uint32_t index, uint64_t pid, const BYTE *ticket, size_t n, uint16_t slots) {
    if (index >= 4 || !ticket || n != 16 || pid > MAXDWORD) return false;
    AcquireSRWLockExclusive(&guard);
    Offer *o = &offers[index];
    bool ok = false;
    if (!slots) { clear(o); ok = true; }
    else if (slots == o->reply.count && !o->peer && pid) {
        HANDLE peer = OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, (DWORD)pid);
        User us, them;
        PSID me = user_sid(GetCurrentProcess(), &us), other = peer ? user_sid(peer, &them) : NULL;
        if (me && other && EqualSid(me, other)) {
            o->peer = peer;
            memcpy(o->ticket, ticket, n);
            ok = true;
        } else if (peer) CloseHandle(peer);
    }
    ReleaseSRWLockExclusive(&guard);
    return ok;
}

bool iso_ring_write(uint64_t t, bool begin) {
    unsigned index = (unsigned)(t>>48) - BASE, slot = (uint16_t)(t>>32);
    if (index >= 4 || slot >= 8 || (uint32_t)t != 1) return false;
    AcquireSRWLockShared(&guard);
    Offer *o = &offers[index];
    bool ok = slot < o->reply.count && o->writing[slot] != begin;
    // The render worker alone owns writing[]. Never block it on a consumer.
    if (ok && o->reply.kind == TEXTURE)
        ok = !(begin ? blood_dxgi_acquire_key(t, 0, 0) : blood_dxgi_release_key(t, 0));
    if (ok && !begin && o->reply.kind == SECTION) {
        UINT pitch, height;
        ok = !blood_dxgi_read_plane(t, 0, o->views[slot], o->bytes, &pitch, &height);
        MemoryBarrier();
    }
    o->writing[slot] = begin && ok;
    ReleaseSRWLockShared(&guard);
    return ok;
}

static void redeem(const BYTE *ticket, uint64_t luid, DWORD pid) {
    Reply r = {0};
    HANDLE peer = NULL;
    bool ok = false;
    AcquireSRWLockExclusive(&guard);
    for (unsigned j=0; j<4; j++) {
        Offer *o = &offers[j];
        BYTE diff = 0;
        for (unsigned k=0; k<16; k++) diff |= o->ticket[k]^ticket[k];
        if (!o->peer || diff || GetProcessId(o->peer) != pid || WaitForSingleObject(o->peer, 0) != WAIT_TIMEOUT ||
            (o->reply.kind == TEXTURE && o->reply.luid != luid)) continue;
        peer = o->peer;
        o->peer = NULL;
        r.kind = o->reply.kind;
        r.luid = o->reply.luid;
        while (r.count < o->reply.count) {
            HANDLE h;
            if (!DuplicateHandle(GetCurrentProcess(), (HANDLE)(uintptr_t)o->reply.handles[r.count], peer, &h,
                                 r.kind == TEXTURE ? DXGI_SHARED_RESOURCE_READ : SECTION_MAP_READ, FALSE, 0)) break;
            r.handles[r.count++] = (uintptr_t)h;
        }
        ok = r.count == o->reply.count;
        break;
    }
    ReleaseSRWLockExclusive(&guard);
    DWORD n = 0;
    if (!ok || !WriteFile(server, &r, sizeof r, &n, NULL) || n != sizeof r) {
        for (unsigned i=0; i<r.count; i++)
            DuplicateHandle(peer, (HANDLE)(uintptr_t)r.handles[i], NULL, NULL, 0, FALSE, DUPLICATE_CLOSE_SOURCE);
        Reply refused = {0};
        WriteFile(server, &refused, sizeof refused, &n, NULL);
    }
    if (peer) CloseHandle(peer);
}

// Message mode + PIPE_NOWAIT: a slow reader never holds up the reactor.
// Wait for disconnect after the reply; DisconnectNamedPipe discards unread bytes.
void iso_ring_receive(void) {
    if (!server) return;
    if (!deadline) {
        if (!ConnectNamedPipe(server, NULL)) {
            DWORD e = GetLastError();
            if (e == ERROR_PIPE_LISTENING) return;
            if (e != ERROR_PIPE_CONNECTED) goto reset;
        }
        deadline = GetTickCount64()+1000;
    }
    if (GetTickCount64() >= deadline) goto reset;
    BYTE req[24];
    DWORD n = 0, pid;
    if (!ReadFile(server, req, sizeof req, &n, NULL)) {
        if (GetLastError() == ERROR_NO_DATA) return;
        goto reset;
    }
    if (replied || n != sizeof req || !GetNamedPipeClientProcessId(server, &pid)) goto reset;
    uint64_t luid;
    memcpy(&luid, req+16, sizeof luid);
    redeem(req, luid, pid);
    replied = true;
    return;
reset:
    DisconnectNamedPipe(server);
    deadline = 0;
    replied = false;
}
