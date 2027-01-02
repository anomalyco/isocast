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
#include <winsock2.h>
#include <ws2tcpip.h>
#include <mswsock.h>
#include <mstcpip.h>
#include <windows.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

/* ipc.winpipe keeps the absolute descriptor and process-token storage private.
 * On success each returned process pin is owned by the stream. */
extern HANDLE blood_winipc_create_pipe(const WCHAR *path, BOOL first);
extern BOOL blood_winipc_verify_client(HANDLE pipe, DWORD *pid, HANDLE *pin);
extern HANDLE blood_winipc_connect_pipe(const WCHAR *path, HANDLE *pin);

enum {
    BLOCK = -1, END = -2, STALE = -3, FULL = -4, BAD = -5, DENIED = -6,
    RESET = -7, IN_USE = -8, LARGE = -9
};
enum { ACCEPTED = 1, CONNECTED, READABLE, WRITABLE, CLOSED, WOKEN, TIMED_OUT };
enum { LISTENER = 1, DIAL, STREAM, UDP };
enum { READ_INTEREST = 1, WRITE_INTEREST = 2, LOOPS = 64, BATCH = 64, BUFFER = 65536 };

typedef struct { uint32_t family, port, scope; uint8_t ip[16]; } Address;
typedef struct { uint32_t nodelay, lowat, rcv, snd; } Options;
typedef struct {
    uint64_t conn, listener;
    int32_t tag, err;
    uint32_t uid, gid, pid, local;
} Event;

typedef union {
    SOCKADDR sa;
    SOCKADDR_IN v4;
    SOCKADDR_IN6 v6;
} Name;

typedef struct Slot Slot;
typedef struct Loop Loop;
typedef struct {
    OVERLAPPED ov;
    Slot *slot;
} Op;
typedef struct { uint8_t rx[BUFFER], tx[BUFFER]; } Buffers;

struct Slot {
    Loop *loop;
    uint64_t id, listener;
    int kind, family, want, turn;
    int retiring, pending, hello, ended, error, reported, abandoned;
    HANDLE h, pin;
    DWORD pid;
    WCHAR pipe[256];
    char path[256];
    ULONGLONG retry, deadline;
    DWORD backoff;
    Options opts;

    /* AcceptEx and ConnectEx borrow the input operation only until completion.
     * All I/O storage, including address lengths, survives cancellation. */
    Op input, output;
    SOCKET incoming;
    uint8_t addresses[2 * (sizeof(SOCKADDR_IN6) + 16)];
    Name from, to;
    int from_len, to_len;
    WSABUF src[2], dst;
    DWORD flags, rx_at, rx_len, tx_at, tx_len, split, send_limit;
    int ready, writing;
    uint64_t rx_epoch, in_epoch, ready_epoch, cut_bytes, cut_pkts;
    int in_flight, cancelling_rx, cut_need_query, pre_cut;
    Buffers *buf;
};

struct Loop {
    uint64_t key, owner;
    HANDLE port;
    Slot **slots;
    uint32_t cap, next, free_hint;
    size_t pending;
    int woken, error;
};

/* Only a Waker can cross threads. Unpublish under this lock before closing a
 * port; signal holds a shared reference until PostQueuedCompletionStatus ends. */
static SRWLOCK registry = SRWLOCK_INIT;
static Loop *loops[LOOPS];
static volatile LONG64 serial;

static int status(DWORD e) {
    switch (e) {
    case ERROR_ACCESS_DENIED: case WSAEACCES: return DENIED;
    case ERROR_INVALID_PARAMETER: case ERROR_INVALID_NAME: case WSAEINVAL: return BAD;
    case ERROR_BROKEN_PIPE: case ERROR_PIPE_NOT_CONNECTED: case ERROR_NO_DATA:
    case ERROR_NETNAME_DELETED: case WSAECONNRESET: case WSAECONNABORTED:
    case WSAENOTCONN: case WSAESHUTDOWN: return RESET;
    case WSAEADDRINUSE: return IN_USE;
    case WSAEMSGSIZE: return LARGE;
    case WSAEWOULDBLOCK: return BLOCK;
    default: return (int)e;
    }
}

static int socket_error(void) { return status((DWORD)WSAGetLastError()); }
static SOCKET socket_of(const Slot *s) { return (SOCKET)(uintptr_t)s->h; }

static Loop *registered(uint64_t key) {
    uint32_t i = (uint32_t)key;
    Loop *q = i < LOOPS ? loops[i] : NULL;
    return q && q->key == key ? q : NULL;
}

static Loop *lookup(uint64_t key) {
    AcquireSRWLockShared(&registry);
    Loop *q = registered(key);
    ReleaseSRWLockShared(&registry);
    return q;
}

int blood_iocp_wake(uint64_t key) {
    AcquireSRWLockShared(&registry);
    Loop *q = registered(key);
    int rc = q ? 0 : STALE;
    if (q && !PostQueuedCompletionStatus(q->port, 0, 0, NULL)) rc = status(GetLastError());
    ReleaseSRWLockShared(&registry);
    return rc;
}

int blood_iocp_open(uint64_t owner, uint32_t cap, uint64_t *key) {
    if (!owner || !cap || cap > 65536) return BAD;
    WSADATA data;
    int rc = WSAStartup(MAKEWORD(2, 2), &data);
    if (rc) return status(rc);
    Loop *q = calloc(1, sizeof(*q));
    if (!q || !(q->slots = calloc(cap, sizeof(Slot *)))) {
        free(q);
        WSACleanup();
        return FULL;
    }
    q->owner = owner;
    q->cap = cap;
    q->port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 1);
    if (q->port) {
        uint64_t gen = (uint64_t)InterlockedIncrement64(&serial);
        AcquireSRWLockExclusive(&registry);
        for (uint32_t i = 0; i < LOOPS && gen <= UINT32_MAX; ++i) {
            if (loops[i]) continue;
            loops[i] = q;
            *key = q->key = (gen << 32) | i;
            ReleaseSRWLockExclusive(&registry);
            return 0;
        }
        ReleaseSRWLockExclusive(&registry);
        CloseHandle(q->port);
        rc = FULL;
    } else rc = status(GetLastError());
    free(q->slots);
    free(q);
    WSACleanup();
    return rc;
}

static Slot *lookup_slot(Loop *q, uint64_t id) {
    uint32_t i = (uint32_t)id;
    Slot *s = q && i < q->cap ? q->slots[i] : NULL;
    return s && s->id == id ? s : NULL;
}

static Slot *reserve(Loop *q, int kind, int family) {
    for (uint32_t j = 0; j < q->cap; ++j) {
        uint32_t i = q->free_hint;
        q->free_hint = (i + 1) % q->cap;
        if (q->slots[i]) continue;
        uint64_t gen = (uint64_t)InterlockedIncrement64(&serial);
        if (gen > UINT32_MAX) return NULL;
        Slot *s = calloc(1, sizeof(*s));
        if (!s) return NULL;
        s->id = (gen << 32) | i;
        s->loop = q;
        s->kind = kind;
        s->family = family;
        s->h = INVALID_HANDLE_VALUE;
        s->incoming = INVALID_SOCKET;
        s->want = READ_INTEREST;
        s->send_limit = BUFFER;
        s->input.slot = s->output.slot = s;
        q->slots[i] = s;
        return s;
    }
    return NULL;
}

static void dispose(Slot *s) {
    free(s->buf);
    free(s);
}

/* Remove the public id immediately. Each successfully submitted operation
 * (including synchronous success) owns a reference until its packet dequeues.
 * Future users of this index get different storage and a new generation. */
static void retire(Slot *s) {
    s->loop->slots[(uint32_t)s->id] = NULL;
    s->retiring = 1;
    if (s->h != INVALID_HANDLE_VALUE) {
        (void)CancelIoEx(s->h, NULL);
        if (s->family) closesocket(socket_of(s));
        else CloseHandle(s->h);
    }
    if (s->incoming != INVALID_SOCKET) closesocket(s->incoming);
    if (s->pin) CloseHandle(s->pin);
    if (!s->pending) dispose(s);
}

static int associate(Slot *s) {
    return CreateIoCompletionPort(s->h, s->loop->port, 0, 0) ? 0 : status(GetLastError());
}

static int submitted(Slot *s, DWORD e) {
    if (e && e != ERROR_IO_PENDING) return status(e);
    ++s->pending;
    ++s->loop->pending;
    return 0;
}

static int encode(const Address *a, Name *to) {
    memset(to, 0, sizeof(*to));
    if (a->port > 65535) return 0;
    if (a->family == 4) {
        to->v4.sin_family = AF_INET;
        to->v4.sin_port = htons((u_short)a->port);
        memcpy(&to->v4.sin_addr, a->ip, 4);
        return sizeof(to->v4);
    }
    if (a->family != 6) return 0;
    to->v6.sin6_family = AF_INET6;
    to->v6.sin6_port = htons((u_short)a->port);
    to->v6.sin6_scope_id = a->scope;
    memcpy(&to->v6.sin6_addr, a->ip, 16);
    return sizeof(to->v6);
}

static void decode(const Name *n, Address *out) {
    *out = (Address){0};
    if (n->sa.sa_family == AF_INET) {
        out->family = 4;
        out->port = ntohs(n->v4.sin_port);
        memcpy(out->ip, &n->v4.sin_addr, 4);
    } else {
        out->family = 6;
        out->port = ntohs(n->v6.sin6_port);
        out->scope = n->v6.sin6_scope_id;
        memcpy(out->ip, &n->v6.sin6_addr, 16);
    }
}

static SOCKET new_socket(int family, BOOL udp) {
    return WSASocketW(family, udp ? SOCK_DGRAM : SOCK_STREAM, udp ? IPPROTO_UDP : IPPROTO_TCP,
                      NULL, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT);
}

/* These are independent hints. In particular, an older Winsock may
 * accept SO_KEEPALIVE but decline an individual TCP tuning option. */
static void keepalive(SOCKET fd) {
    const DWORD on = 1, idle = 10, interval = 1, probes = 3;
    (void)setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, (const char *)&on, sizeof(on));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, (const char *)&idle, sizeof(idle));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, (const char *)&interval, sizeof(interval));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, (const char *)&probes, sizeof(probes));
}

static int configure(Slot *s) {
    if (s->opts.rcv > INT_MAX || s->opts.snd > INT_MAX) return BAD;
    SOCKET fd = socket_of(s);
    int nodelay = !!s->opts.nodelay, rcv = (int)s->opts.rcv, snd = (int)s->opts.snd;
    if ((s->kind != UDP && setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, (char *)&nodelay, sizeof(nodelay))) ||
        (rcv && setsockopt(fd, SOL_SOCKET, SO_RCVBUF, (char *)&rcv, sizeof(rcv))) ||
        (snd && setsockopt(fd, SOL_SOCKET, SO_SNDBUF, (char *)&snd, sizeof(snd))))
        return socket_error();
    return 0;
}

static void backlog(Slot *s) {
    /* There is no TCP_NOTSENT_LOWAT on Windows. Bound the one owned write
     * instead; the ideal backlog is advisory and may be unavailable. */
    ULONG ideal = 0;
    DWORD bytes;
    if (!WSAIoctl(socket_of(s), SIO_IDEAL_SEND_BACKLOG_QUERY, NULL, 0, &ideal, sizeof(ideal),
                  &bytes, NULL, NULL) && ideal && ideal < BUFFER) s->send_limit = ideal;
    if (s->opts.lowat && s->opts.lowat < s->send_limit) s->send_limit = s->opts.lowat;
}

static int sock_readable(SOCKET fd, int *has) {
    WSAPOLLFD pfd = {.fd = fd, .events = POLLRDNORM};
    int pr = WSAPoll(&pfd, 1, 0);
    if (pr == SOCKET_ERROR) return socket_error();
    *has = pr > 0 && (pfd.revents & POLLRDNORM) != 0;
    return 0;
}

static int udp_has_queued(SOCKET fd, int *has) {
    u_long avail = 0;
    if (ioctlsocket(fd, FIONREAD, &avail) == SOCKET_ERROR) return socket_error();
    if (avail > 0) { *has = 1; return 0; }
    return sock_readable(fd, has);
}

/* Snapshot the finite pre-edge boundary while no overlapped input op is in
 * flight (s->in_flight == 0), avoiding any race between WSARecv/AcceptEx and
 * FIONREAD/WSAPoll. A failed query leaves cut_need_query set. */
static int snapshot_cut(Slot *s) {
    if (!s->family) {
        s->cut_bytes = s->ready ? (uint64_t)(s->rx_len - s->rx_at) : 0;
        s->cut_pkts = 0;
        s->cut_need_query = 0;
        return 0;
    }
    if (s->kind == LISTENER) {
        int has = 0;
        int rc = sock_readable(socket_of(s), &has);
        if (rc) { s->cut_need_query = 1; return rc; }
        s->cut_pkts = has ? 512u : 0;
        s->cut_need_query = 0;
        return 0;
    }
    if (s->kind == STREAM) {
        u_long avail = 0;
        if (ioctlsocket(socket_of(s), FIONREAD, &avail) == SOCKET_ERROR) {
            s->cut_need_query = 1;
            return socket_error();
        }
        s->cut_bytes = (s->ready ? (uint64_t)(s->rx_len - s->rx_at) : 0) + (uint64_t)avail;
        s->cut_pkts = 0;
        s->cut_need_query = 0;
        return 0;
    }
    if (s->kind == UDP) {
        int has = 0;
        int rc = udp_has_queued(socket_of(s), &has);
        if (rc) { s->cut_need_query = 1; return rc; }
        if (has) {
            int rcv = 0, rlen = sizeof(rcv);
            if (getsockopt(socket_of(s), SOL_SOCKET, SO_RCVBUF, (char *)&rcv, &rlen) == SOCKET_ERROR) {
                s->cut_need_query = 1;
                return socket_error();
            }
            uint64_t base = rcv > 0 ? (uint64_t)rcv : 65536u;
            s->cut_bytes = base + 65536u;
            s->cut_pkts = base / 32u + 64u;
        } else {
            s->cut_bytes = 0;
            s->cut_pkts = 0;
        }
        s->cut_need_query = 0;
        return 0;
    }
    return BAD;
}

static int start_read(Slot *s) {
    OVERLAPPED *ov = &s->input.ov;
    *ov = (OVERLAPPED){0};
    s->in_epoch = s->rx_epoch;
    int rc;
    if (!s->family) {
        BOOL ok = ReadFile(s->h, s->buf->rx, BUFFER, NULL, ov);
        rc = submitted(s, ok ? 0 : GetLastError());
    } else {
        s->flags = 0;
        s->dst = (WSABUF){BUFFER, (char *)s->buf->rx};
        s->from_len = sizeof(s->from);
        int wrc = s->kind == UDP
            ? WSARecvFrom(socket_of(s), &s->dst, 1, NULL, &s->flags, &s->from.sa, &s->from_len, ov, NULL)
            : WSARecv(socket_of(s), &s->dst, 1, NULL, &s->flags, ov, NULL);
        rc = submitted(s, wrc == SOCKET_ERROR ? (DWORD)WSAGetLastError() : 0);
    }
    if (!rc) s->in_flight = 1;
    return rc;
}

static int start_write(Slot *s) {
    OVERLAPPED *ov = &s->output.ov;
    *ov = (OVERLAPPED){0};
    uint8_t *p = s->buf->tx + s->tx_at;
    DWORD len = s->tx_len - s->tx_at;
    if (!s->family) {
        BOOL ok = WriteFile(s->h, p, len, NULL, ov);
        return submitted(s, ok ? 0 : GetLastError());
    }
    DWORD first = s->tx_at < s->split ? s->split - s->tx_at : len;
    s->src[0] = (WSABUF){first, (char *)p};
    s->src[1] = (WSABUF){len - first, (char *)p + first};
    int rc = s->kind == UDP
        ? WSASendTo(socket_of(s), s->src, 1, NULL, 0, &s->to.sa, s->to_len, ov, NULL)
        : WSASend(socket_of(s), s->src, first < len ? 2 : 1, NULL, 0, ov, NULL);
    return submitted(s, rc == SOCKET_ERROR ? (DWORD)WSAGetLastError() : 0);
}

static void finish(Slot *s, int rc) {
    if (s->ended) return;
    s->ended = 1;
    s->error = rc;
}

static void refill(Slot *s) {
    if (s->ended) return;
    int rc = start_read(s);
    if (rc) finish(s, !s->family && rc == RESET ? 0 : rc);
}

static int activate(Slot *s, int hello) {
    s->buf = malloc(sizeof(*s->buf));
    if (!s->buf) return FULL;
    if (s->kind != UDP) {
        s->kind = STREAM;
        if (s->family) backlog(s);
    }
    s->hello = hello;
    refill(s);
    return 0;
}

static ULONGLONG now_ms(void);

static void defer_accept(Slot *s) {
    if (s->backoff < 200) s->backoff = s->backoff ? 2 * s->backoff : 50;
    s->retry = now_ms() + s->backoff;
}

/* Keep exactly one outstanding AcceptEx or one retry timer. A synchronous
 * error owns no completion packet, so close that socket before trying the
 * next queued connection. Bound the work even under continuous resets. */
static void accept_tcp(Slot *s) {
    s->retry = 0;
    for (int attempt = 0; attempt < 4; ++attempt) {
        s->incoming = new_socket(s->family, FALSE);
        if (s->incoming == INVALID_SOCKET) break;
        DWORD bytes, space = sizeof(s->addresses) / 2;
        s->input.ov = (OVERLAPPED){0};
        s->in_epoch = s->rx_epoch;
        BOOL ok = AcceptEx(socket_of(s), s->incoming, s->addresses, 0, space, space, &bytes, &s->input.ov);
        int rc = submitted(s, ok ? 0 : (DWORD)WSAGetLastError());
        if (!rc) { s->in_flight = 1; return; }
        closesocket(s->incoming);
        s->incoming = INVALID_SOCKET;
        if (rc != RESET) break;
    }
    defer_accept(s);
}

static int dial_tcp(Slot *s) {
    GUID guid = WSAID_CONNECTEX;
    LPFN_CONNECTEX connect_ex;
    DWORD bytes;
    SOCKET fd = socket_of(s);
    if (WSAIoctl(fd, SIO_GET_EXTENSION_FUNCTION_POINTER, &guid, sizeof(guid),
                 &connect_ex, sizeof(connect_ex), &bytes, NULL, NULL)) return socket_error();
    Name local = {0};
    local.sa.sa_family = (ADDRESS_FAMILY)s->family;
    if (bind(fd, &local.sa, s->to_len)) return socket_error();
    BOOL ok = connect_ex(fd, &s->to.sa, s->to_len, NULL, 0, NULL, &s->input.ov);
    return submitted(s, ok ? 0 : (DWORD)WSAGetLastError());
}

static int start_socket(Slot *s) {
    SOCKET fd = new_socket(s->family, s->kind == UDP);
    if (fd == INVALID_SOCKET) return socket_error();
    s->h = (HANDLE)(uintptr_t)fd;
    int rc = configure(s);
    if (!rc) rc = associate(s);
    if (rc) return rc;
    if (s->kind == DIAL) return dial_tcp(s);
    BOOL exclusive = TRUE;
    if (setsockopt(fd, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, (char *)&exclusive, sizeof(exclusive)) ||
        bind(fd, &s->to.sa, s->to_len)) return socket_error();
    if (s->kind == UDP) return activate(s, 0);
    if (listen(fd, SOMAXCONN)) return socket_error();
    accept_tcp(s);
    return 0;
}

static int normalize(Slot *s, const char *path, size_t n) {
    static const char prefix[] = "\\\\.\\pipe\\";
    if (!n || n >= sizeof(s->path) || memchr(path, 0, n)) return BAD;
    memcpy(s->path, path, n);
    if (n >= 9 && !_strnicmp(path, prefix, 9)) { path += 9; n -= 9; }
    else if (n >= 2 && path[0] == '.' && path[1] == '/') { path += 2; n -= 2; }
    else if (path[0] == '/') { ++path; --n; }
    if (!n || n > 246) return BAD;
    memcpy(s->pipe, L"\\\\.\\pipe\\", 9 * sizeof(WCHAR));
    for (size_t i = 0; i < n; ++i) s->pipe[9 + i] = (unsigned char)path[i];
    /* The shared helper rejects separators, non-ASCII and dot components. */
    return 0;
}

static int accept_pipe(Slot *s, BOOL first) {
    s->h = blood_winipc_create_pipe(s->pipe, first);
    if (s->h == INVALID_HANDLE_VALUE) {
        DWORD e = GetLastError();
        return first && e == ERROR_ACCESS_DENIED ? IN_USE : status(e);
    }
    int rc = associate(s);
    if (rc) return rc;
    s->input.ov = (OVERLAPPED){0};
    BOOL ok = ConnectNamedPipe(s->h, &s->input.ov);
    DWORD e = ok ? 0 : GetLastError();
    /* The peer can both connect and close before ConnectNamedPipe.
     * Neither race posts a kernel completion. Replenish the listener via
     * the usual completion path, discarding an already closed instance. */
    s->abandoned = e == ERROR_NO_DATA;
    if (e == ERROR_PIPE_CONNECTED || s->abandoned)
        e = PostQueuedCompletionStatus(s->loop->port, 0, 0, &s->input.ov) ? 0 : GetLastError();
    return submitted(s, e);
}

static int dial_pipe(Slot *s) {
    s->h = blood_winipc_connect_pipe(s->pipe, &s->pin);
    if (s->h == INVALID_HANDLE_VALUE) {
        DWORD e = GetLastError();
        if (e != ERROR_PIPE_BUSY) return status(e);
        /* Never WaitNamedPipe on the owner thread. A busy listener retries
         * from poll, even if there are no other completions on this port. */
        ULONGLONG now = now_ms();
        if (!s->deadline) s->deadline = now + 5000;
        if (now >= s->deadline) return ERROR_SEM_TIMEOUT;
        s->retry = now + 1;
        return 0;
    }
    s->retry = 0;
    int rc = associate(s);
    return rc ? rc : activate(s, CONNECTED);
}

static void accepted(Slot *s, int result) {
    Loop *q = s->loop;
    HANDLE h;
    int rc;
    int pre_cut = 0;
    s->in_flight = 0;
    if (s->family) {
        h = (HANDLE)(uintptr_t)s->incoming;
        s->incoming = INVALID_SOCKET;
        int was_cancel = s->cancelling_rx;
        s->cancelling_rx = 0;
        if (was_cancel && (result == ERROR_OPERATION_ABORTED || result == WSA_OPERATION_ABORTED)) {
            closesocket((SOCKET)(uintptr_t)h);
            if (s->cut_need_query) (void)snapshot_cut(s);
            accept_tcp(s);
            return;
        }
        pre_cut = (s->in_epoch < s->rx_epoch) || s->cut_pkts > 0;
        if (s->cut_pkts > 0 && s->in_epoch >= s->rx_epoch) --s->cut_pkts;
        if (s->cut_need_query) (void)snapshot_cut(s);
        else if (s->cut_pkts > 0) {
            int has = 0;
            if (!sock_readable(socket_of(s), &has) && !has) s->cut_pkts = 0;
        }
        if (result) {
            closesocket((SOCKET)(uintptr_t)h);
            if (result == RESET) accept_tcp(s);
            else defer_accept(s);
            return;
        }
    } else {
        if (s->abandoned) result = RESET;
        h = s->h;
        s->h = INVALID_HANDLE_VALUE;
        /* Keep the old instance open until the next is created, so no other
         * process can seize the name between accepts. */
        rc = accept_pipe(s, FALSE);
        if (rc) finish(s, rc);
        if (result) { CloseHandle(h); return; }
    }
    Slot *c = reserve(q, STREAM, s->family);
    if (!c) {
        if (s->family) { closesocket((SOCKET)(uintptr_t)h); defer_accept(s); }
        else { CloseHandle(h); q->error = FULL; }
        return;
    }
    c->listener = s->id;
    c->h = h;
    c->opts = s->opts;
    if (s->family) {
        SOCKET listener = socket_of(s);
        rc = setsockopt(socket_of(c), SOL_SOCKET, SO_UPDATE_ACCEPT_CONTEXT,
                        (char *)&listener, sizeof(listener)) ? socket_error() : 0;
        if (!rc) rc = configure(c);
        if (!rc) keepalive(socket_of(c));
        if (!rc) rc = associate(c);
    } else {
        /* Already associated when the listener submitted ConnectNamedPipe. */
        memcpy(c->path, s->path, sizeof(c->path));
        rc = blood_winipc_verify_client(h, &c->pid, &c->pin) ? 0 : DENIED;
    }
    if (!rc && s->family && pre_cut) {
        c->pre_cut = 1;
        c->rx_epoch = 1;
        (void)snapshot_cut(c);
    }
    if (!rc) rc = activate(c, ACCEPTED);
    /* A failed first WSARecv is also a child setup error. */
    if (s->family && c->ended) rc = c->error;
    if (rc) {
        retire(c);
        if (!s->family && rc != DENIED && rc != RESET) q->error = rc;
    }
    if (s->family) {
        if (!rc) s->backoff = 0;
        if (rc && rc != RESET) defer_accept(s);
        else accept_tcp(s);
    }
}

static void received(Slot *s, int rc, DWORD n) {
    s->in_flight = 0;
    int was_cancel = s->cancelling_rx;
    s->cancelling_rx = 0;
    if (was_cancel && (rc == ERROR_OPERATION_ABORTED || rc == WSA_OPERATION_ABORTED)) {
        if (s->cut_need_query) (void)snapshot_cut(s);
        refill(s);
        return;
    }
    if (rc || (!n && s->kind != UDP)) {
        s->cut_need_query = 0;
        s->cut_bytes = 0;
        s->cut_pkts = 0;
        finish(s, !s->family && rc == RESET ? 0 : rc);
        return;
    }
    s->rx_at = 0;
    s->rx_len = n;
    s->ready = 1;
    s->ready_epoch = s->in_epoch;
    if (s->cut_need_query) (void)snapshot_cut(s);
}

static void sent(Slot *s, int rc, DWORD n) {
    s->writing = 0;
    if (rc || (!n && s->tx_len) || n > s->tx_len - s->tx_at) {
        finish(s, rc ? rc : RESET);
        return;
    }
    s->tx_at += n;
    if (s->tx_at == s->tx_len) return;
    if (s->kind == UDP) { finish(s, LARGE); return; }
    rc = start_write(s);
    if (rc) finish(s, rc);
    else s->writing = 1;
}

static int completion_error(Slot *s, OVERLAPPED_ENTRY *e) {
    if ((LONG)e->Internal >= 0) return 0;
    DWORD n, flags = 0;
    if (s->family) {
        if (!WSAGetOverlappedResult(socket_of(s), e->lpOverlapped, &n, FALSE, &flags))
            return socket_error();
    } else if (!GetOverlappedResult(s->h, e->lpOverlapped, &n, FALSE)) return status(GetLastError());
    return RESET;
}

static void complete(Loop *q, OVERLAPPED_ENTRY *e) {
    if (!e->lpOverlapped) { q->woken = 1; return; }
    Op *op = CONTAINING_RECORD(e->lpOverlapped, Op, ov);
    Slot *s = op->slot;
    --q->pending;
    --s->pending;
    if (s->retiring) {
        if (!s->pending) dispose(s);
        return;
    }
    int rc = completion_error(s, e);
    if (s->kind == LISTENER) accepted(s, rc);
    else if (s->kind == DIAL) {
        if (!rc && setsockopt(socket_of(s), SOL_SOCKET, SO_UPDATE_CONNECT_CONTEXT, NULL, 0))
            rc = socket_error();
        if (!rc) rc = activate(s, CONNECTED);
        if (rc) finish(s, rc);
    } else if (op == &s->input) received(s, rc, e->dwNumberOfBytesTransferred);
    else sent(s, rc, e->dwNumberOfBytesTransferred);
}

static int pump(Loop *q, DWORD ms) {
    OVERLAPPED_ENTRY batch[BATCH];
    ULONG n = 0;
    if (!GetQueuedCompletionStatusEx(q->port, batch, BATCH, &n, ms, FALSE)) {
        DWORD e = GetLastError();
        return e == WAIT_TIMEOUT ? 0 : status(e);
    }
    for (ULONG i = 0; i < n; ++i) complete(q, &batch[i]);
    return 0;
}

int blood_iocp_add(uint64_t key, int kind, const Address *a, const char *path, size_t n,
                   const Options *opts, uint64_t *id) {
    Loop *q = lookup(key);
    if (!q) return STALE;
    if ((kind != LISTENER && kind != DIAL && kind != UDP) || (!a->family && kind == UDP)) return BAD;
    /* A single loop can listen and initiate many connections before poll.
     * Complete previous accepts to keep a pipe instance available. */
    if (!a->family && kind == DIAL) {
        int rc = pump(q, 0);
        if (rc) return rc;
    }
    int family = a->family == 4 ? AF_INET : a->family == 6 ? AF_INET6 : 0;
    if (a->family && !family) return BAD;
    Slot *s = reserve(q, kind, family);
    if (!s) return FULL;
    s->opts = *opts;
    int rc;
    if (family) {
        s->to_len = encode(a, &s->to);
        rc = s->to_len ? start_socket(s) : BAD;
    } else {
        rc = normalize(s, path, n);
        if (!rc) rc = kind == LISTENER ? accept_pipe(s, TRUE) : dial_pipe(s);
    }
    if (rc) { retire(s); return rc; }
    *id = s->id;
    return 0;
}

int blood_iocp_peer(uint64_t key, uint64_t id, Address *a) {
    Slot *s = lookup_slot(lookup(key), id);
    if (!s || !s->family || s->kind != STREAM) return STALE;
    Name n = {0};
    int len = sizeof(n);
    if (getpeername(socket_of(s), &n.sa, &len)) return socket_error();
    decode(&n, a);
    return 0;
}

int blood_iocp_route(const Address *peer, Address *src) {
    Name dest, local;
    int len = encode(peer, &dest), size = sizeof(local);
    if (!len) return BAD;
    SOCKET fd = new_socket(dest.sa.sa_family, TRUE);
    if (fd == INVALID_SOCKET) return socket_error();
    int rc = 0;
    if (connect(fd, &dest.sa, len) || getsockname(fd, &local.sa, &size)) rc = socket_error();
    closesocket(fd);
    if (!rc) decode(&local, src);
    return rc;
}

int blood_iocp_info(uint64_t key, uint64_t id, Address *a, Options *o, char *path, size_t cap) {
    Slot *s = lookup_slot(lookup(key), id);
    if (!s) return STALE;
    *o = (Options){0};
    if (!s->family) {
        size_t len = strlen(s->path);
        if (len > cap) return LARGE;
        memcpy(path, s->path, len);
        *a = (Address){.port = (uint32_t)len};
        return 0;
    }
    Name n;
    int len = sizeof(n);
    SOCKET fd = socket_of(s);
    if (getsockname(fd, &n.sa, &len)) return socket_error();
    decode(&n, a);
    len = sizeof(uint32_t);
    if (getsockopt(fd, SOL_SOCKET, SO_RCVBUF, (char *)&o->rcv, &len) ||
        getsockopt(fd, SOL_SOCKET, SO_SNDBUF, (char *)&o->snd, &len)) return socket_error();
    if (s->kind != UDP) {
        if (getsockopt(fd, IPPROTO_TCP, TCP_NODELAY, (char *)&o->nodelay, &len)) return socket_error();
        o->lowat = s->opts.lowat;
    }
    return 0;
}

int blood_iocp_interest(uint64_t key, uint64_t id, int mask) {
    Slot *s = lookup_slot(lookup(key), id);
    if (!s) return STALE;
    if (mask < 0 || mask > 3 || s->kind == LISTENER) return BAD;
    s->want = mask;
    return 0;
}

int blood_iocp_send(uint64_t key, uint64_t id, const Address *addr, const void *a, size_t na,
                    const void *b, size_t nb, uint64_t *count) {
    Slot *s = lookup_slot(lookup(key), id);
    if (!s) return STALE;
    if (s->ended) return RESET;
    if (s->kind == DIAL || s->writing) return BLOCK;
    if (s->kind != (addr->family ? UDP : STREAM)) return BAD;
    *count = 0;
    if (s->kind == UDP) {
        if (nb || na > (s->family == AF_INET ? 65507u : 65527u)) return LARGE;
        s->to_len = encode(addr, &s->to);
        if (!s->to_len || s->to.sa.sa_family != s->family) return BAD;
    } else if (!na && !nb) return 0;

    /* A successful write accepts this prefix into the one owned buffer.
     * Never retain either borrowed span beyond the call. */
    if (na > s->send_limit) na = s->send_limit;
    if (nb > s->send_limit - na) nb = s->send_limit - na;
    if (na) memcpy(s->buf->tx, a, na);
    if (nb) memcpy(s->buf->tx + na, b, nb);
    s->tx_len = (DWORD)(na + nb);
    s->tx_at = 0;
    s->split = (DWORD)na;
    int rc = start_write(s);
    if (rc) return rc;
    s->writing = 1;
    *count = s->tx_len;
    return 0;
}

int blood_iocp_recv(uint64_t key, uint64_t id, int udp, Address *addr, void *dst, size_t cap, uint64_t *count) {
    Slot *s = lookup_slot(lookup(key), id);
    if (!s) return STALE;
    if (s->kind == DIAL) return BLOCK;
    if (s->kind != (udp ? UDP : STREAM)) return BAD;
    *count = 0;
    if (!udp && !cap) return 0;
    if (!s->ready) return s->ended ? (s->error ? s->error : END) : BLOCK;
    size_t n = s->rx_len - s->rx_at;
    if (udp) {
        int too_large = n > cap;
        if (!too_large) {
            if (n) memcpy(dst, s->buf->rx + s->rx_at, n);
            decode(&s->from, addr);
            *count = n;
        }
        if (s->ready_epoch >= s->rx_epoch && s->cut_bytes > 0) {
            s->cut_bytes = s->cut_bytes > (uint64_t)n ? s->cut_bytes - (uint64_t)n : 0;
            if (s->cut_pkts) --s->cut_pkts;
            if (!s->cut_bytes || !s->cut_pkts) { s->cut_bytes = 0; s->cut_pkts = 0; }
        }
        s->ready = 0;
        /* Check the kernel queue while no WSARecvFrom is in flight. */
        if (s->cut_bytes > 0 && s->family) {
            int has = 0;
            if (!udp_has_queued(socket_of(s), &has) && !has) { s->cut_bytes = 0; s->cut_pkts = 0; }
        }
        refill(s);
        return too_large ? LARGE : 0;
    }
    if (s->cut_bytes > 0 && n > s->cut_bytes) n = (size_t)s->cut_bytes;
    if (n > cap) n = cap;
    if (n) memcpy(dst, s->buf->rx + s->rx_at, n);
    *count = n;
    s->rx_at += (DWORD)n;
    if (s->cut_bytes > 0) s->cut_bytes = s->cut_bytes > (uint64_t)n ? s->cut_bytes - (uint64_t)n : 0;
    if (s->rx_at == s->rx_len) {
        s->ready = 0;
        refill(s);
    }
    return 0;
}

static int pump_nonblock(Loop *q) {
    OVERLAPPED_ENTRY batch[BATCH];
    for (int round = 0; round < 32; ++round) {
        ULONG n = 0;
        if (!GetQueuedCompletionStatusEx(q->port, batch, BATCH, &n, 0, FALSE)) {
            DWORD e = GetLastError();
            return e == WAIT_TIMEOUT ? 0 : status(e);
        }
        for (ULONG i = 0; i < n; ++i) complete(q, &batch[i]);
        if (n < BATCH) break;
    }
    return 0;
}

static int slot_rx_pending(Loop *q, Slot *s) {
    if (s->kind == DIAL) return 0;
    if (s->kind == LISTENER) {
        if (s->cut_need_query || s->cut_pkts > 0) return 1;
        for (uint32_t i = 0; i < q->cap; ++i) {
            Slot *c = q->slots[i];
            if (c && c->listener == s->id && c->hello == ACCEPTED && c->pre_cut) return 1;
        }
        return 0;
    }
    if (s->ended && !s->ready) return 0;
    if (s->cut_need_query) return 1;
    if (s->ready && s->ready_epoch < s->rx_epoch) return 1;
    return s->cut_bytes > 0 ? 1 : 0;
}

static int cancel_inflight_rx(Slot *s) {
    if (s->cancelling_rx) return 0;
    s->cancelling_rx = 1;
    if (!CancelIoEx(s->h, &s->input.ov)) {
        DWORD e = GetLastError();
        if (e != ERROR_NOT_FOUND) {
            s->cancelling_rx = 0;
            return status(e);
        }
    }
    return 0;
}

static int mark_slot(Loop *q, Slot *s) {
    if (s->kind == DIAL) return 0;
    if (s->ended && !s->ready) {
        s->cut_need_query = 0; s->cut_bytes = 0; s->cut_pkts = 0;
        return 0;
    }
    s->rx_epoch++;
    if (s->kind == LISTENER) {
        for (uint32_t i = 0; i < q->cap; ++i) {
            Slot *c = q->slots[i];
            if (c && c->listener == s->id && c->hello == ACCEPTED) {
                c->pre_cut = 1;
                (void)mark_slot(q, c);
            }
        }
    }
    if (!s->in_flight) return snapshot_cut(s);
    s->cut_need_query = 1;
    return cancel_inflight_rx(s);
}

int blood_iocp_rx_mark(uint64_t key, uint64_t id, int *pending) {
    Loop *q = lookup(key);
    Slot *s = lookup_slot(q, id);
    if (!s) return STALE;
    if (!pending) return BAD;
    if (s->kind != DIAL && s->kind != STREAM && s->kind != UDP && s->kind != LISTENER) return BAD;
    int rc = pump_nonblock(q);
    if (rc) return rc;
    rc = mark_slot(q, s);
    if (rc) return rc;
    if (s->cut_need_query) {
        rc = pump_nonblock(q);
        if (rc) return rc;
    }
    *pending = slot_rx_pending(q, s);
    return 0;
}

int blood_iocp_rx_pending(uint64_t key, uint64_t id, int *pending) {
    Loop *q = lookup(key);
    Slot *s = lookup_slot(q, id);
    if (!s) return STALE;
    if (!pending) return BAD;
    if (s->kind != DIAL && s->kind != STREAM && s->kind != UDP && s->kind != LISTENER) return BAD;
    if (s->cut_need_query) {
        int rc = pump_nonblock(q);
        if (rc) return rc;
        if (s->cut_need_query) {
            rc = s->in_flight ? cancel_inflight_rx(s) : snapshot_cut(s);
            if (rc) return rc;
        }
    }
    *pending = slot_rx_pending(q, s);
    return 0;
}

/* One event per handle per scan. Rotate the start and alternate simultaneous
 * read/write interest so even a one-entry output cannot starve another slot. */
static int event(Slot *s, Event *out) {
    Event ev = {.conn = s->id};
    if (s->hello) {
        ev.tag = s->hello;
        s->hello = 0;
        s->pre_cut = 0;
        ev.listener = s->listener;
        ev.local = !s->family;
        ev.pid = s->pid;
    } else if (s->ended && !s->ready && !s->reported) {
        ev.tag = CLOSED;
        ev.err = s->error;
        s->reported = 1;
    } else {
        int read = s->ready && (s->want & READ_INTEREST);
        int write = !s->ended && !s->writing && (s->want & WRITE_INTEREST) &&
                    (s->kind == STREAM || s->kind == UDP);
        if (!read && !write) return 0;
        ev.tag = read && (!write || !s->turn) ? READABLE : WRITABLE;
        s->turn = ev.tag == READABLE;
    }
    *out = ev;
    return 1;
}

static ULONGLONG now_ms(void) {
    LARGE_INTEGER counter, frequency;
    QueryPerformanceCounter(&counter);
    QueryPerformanceFrequency(&frequency);
    ULONGLONG ticks = (ULONGLONG)counter.QuadPart, hz = (ULONGLONG)frequency.QuadPart;
    return ticks / hz * 1000 + ticks % hz * 1000 / hz;
}

int blood_iocp_wait(uint64_t key, int ms, Event *out, size_t cap, uint64_t *count) {
    Loop *q = lookup(key);
    if (!q) return STALE;
    if (!cap) return BAD;
    *count = 0;
    ULONGLONG end = ms < 0 ? UINT64_MAX : now_ms() + (DWORD)ms;
    DWORD wait = 0;
    for (;;) {
        /* Drain a batch even if level-triggered work is already ready. */
        int rc = pump(q, wait);
        if (rc) return rc;
        if (q->error) { rc = q->error; q->error = 0; return rc; }
        if (q->woken) {
            q->woken = 0;
            out[(*count)++] = (Event){.tag = WOKEN};
        }
        ULONGLONG now = now_ms(), until = end;
        for (uint32_t j = 0; j < q->cap && *count < cap; ++j) {
            Slot *s = q->slots[q->next];
            q->next = (q->next + 1) % q->cap;
            if (!s) continue;
            if (s->retry && s->retry <= now) {
                if (s->kind == LISTENER && s->family) accept_tcp(s);
                else {
                    rc = dial_pipe(s);
                    if (rc) { s->retry = 0; finish(s, rc); }
                }
            }
            if (s->retry && s->retry < until) until = s->retry;
            if (event(s, &out[*count])) ++*count;
        }
        if (*count) return 0;
        now = now_ms();
        if (now >= end) {
            out[0] = (Event){.tag = TIMED_OUT};
            *count = 1;
            return 0;
        }
        wait = until == UINT64_MAX ? INFINITE : until <= now ? 0 : (DWORD)(until - now);
    }
}

int blood_iocp_remove(uint64_t key, uint64_t id) {
    Loop *q = lookup(key);
    Slot *s = lookup_slot(q, id);
    if (!s) return STALE;
    retire(s);
    /* Reclaim completed cancellations during churn without waiting for a slow
     * device. Pending slots are still owned by their outstanding packets. */
    return pump(q, 0);
}

static void destroy(Loop *q) {
    for (uint32_t i = 0; i < q->cap; ++i) if (q->slots[i]) retire(q->slots[i]);
    /* No further submissions or wakes. Close the port only after all input,
     * output, accept and connect references have been collected. */
    while (q->pending) {
        if (pump(q, INFINITE)) {
            /* A broken port cannot prove that storage is safe to reclaim. */
            return;
        }
    }
    CloseHandle(q->port);
    free(q->slots);
    free(q);
    WSACleanup();
}

void blood_iocp_close(uint64_t owner, uint64_t key) {
    for (uint32_t i = 0; i < LOOPS; ++i) {
        AcquireSRWLockExclusive(&registry);
        Loop *q = loops[i];
        if (q && q->owner == owner && (!key || q->key == key)) loops[i] = NULL;
        else q = NULL;
        ReleaseSRWLockExclusive(&registry);
        if (q) {
            destroy(q);
            if (key) return;
        }
    }
}
