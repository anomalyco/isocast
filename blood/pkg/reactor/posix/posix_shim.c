#define _GNU_SOURCE
#define _DARWIN_C_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/event.h>
#include "recv_bytes.h"
#else
#include <linux/sock_diag.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#endif

extern int blood_ipc_peer(int, uint32_t *, uint32_t *, uint32_t *);
extern int blood_ipc_listen(int, const struct sockaddr_un *, struct stat *);
extern void blood_ipc_cleanup(const char *, const struct stat *);

enum { BLOCK = -1, END = -2, INVALID = -3, FULL = -4, BAD = -5, DENIED = -6,
       RESET = -7, IN_USE = -8, TOO_LARGE = -9 };
enum { ACCEPTED = 1, CONNECTED, READABLE, WRITABLE, CLOSED, WOKEN, TIMEOUT };
enum { LISTEN = 1, DIAL, STREAM, UDP };
enum { READ = 1, WRITE = 2, LOOPS = 64, BATCH = 64 };
typedef struct { uint32_t family, port, scope; uint8_t ip[16]; } Address;
typedef struct { uint32_t nodelay, lowat, rcv, snd; } Options;
typedef struct {
    uint64_t conn, listener;
    int32_t tag, err;
    uint32_t uid, gid, pid, local;
} Event;

typedef struct {
    int fd, kind, local, armed, want, turn, backoff, cut_need_query;
    int64_t retry;
    uint64_t id, cut_bytes, cut_pkts;
    struct sockaddr_un path;
    struct stat node;
} Slot;
typedef struct {
    _Atomic uint64_t state, owner;
    int queue, waker, pending_error;
    int64_t retry;
    uint32_t cap, next;
    Slot *slots;
} Loop;
static Loop loops[LOOPS];
static _Atomic uint64_t serial;
#define HIGH UINT64_C(0xffffffff00000000)
#define CLOSING UINT64_C(0x80000000)

static int status(int e) {
    if (e == EAGAIN || e == EWOULDBLOCK || e == EINTR) return BLOCK;
    if (e == ECONNRESET || e == EPIPE) return RESET;
    if (e == EACCES || e == EPERM) return DENIED;
    if (e == EADDRINUSE) return IN_USE;
    if (e == EMSGSIZE) return TOO_LARGE;
    return e;
}

static Loop *lookup(uint64_t key) {
    uint32_t i = (uint32_t)key;
    if (i >= LOOPS || !(key & HIGH)) return NULL;
    uint64_t state = atomic_load(&loops[i].state);
    return (state & (HIGH | CLOSING)) == (key & HIGH) ? &loops[i] : NULL;
}

static Slot *slot(Loop *q, uint64_t id) {
    uint32_t i = (uint32_t)id;
    if (!q || i >= q->cap || !id || q->slots[i].id != id) return NULL;
    return &q->slots[i];
}

/* The owner and every in-flight signal each hold one reference. Invalidating
 * the generation before dropping the owner prevents wake-after-fd-reuse. */
static void drop(Loop *q) {
    if ((atomic_fetch_sub(&q->state, 1) & ~HIGH) == CLOSING + 1) {
        if (q->waker >= 0) close(q->waker);
        if (q->queue >= 0) close(q->queue);
        atomic_store(&q->state, 0);
    }
}

int blood_reactor_wake(uint64_t key) {
    Loop *q = lookup(key);
    if (!q) return INVALID;
    uint64_t state = atomic_load(&q->state);
    do {
        if ((state & (HIGH | CLOSING)) != (key & HIGH) || (state & ~HIGH) == CLOSING-1) return INVALID;
    } while (!atomic_compare_exchange_weak(&q->state, &state, state + 1));
    int rc;
#ifdef __APPLE__
    struct kevent ev;
    EV_SET(&ev, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    do rc = kevent(q->queue, &ev, 1, NULL, 0, NULL); while (rc < 0 && errno == EINTR);
#else
    uint64_t one = 1;
    do rc = (int)write(q->waker, &one, sizeof(one)); while (rc < 0 && errno == EINTR);
    if (rc < 0 && errno == EAGAIN) rc = 0;
#endif
    int e = rc < 0 ? errno : 0;
    drop(q);
    return e;
}

int blood_reactor_open(uint64_t owner, uint32_t cap, uint64_t *key) {
    if (!cap || cap > 65536 || !owner) return BAD;
    uint64_t gen = atomic_fetch_add(&serial, 1) + 1;
    if (gen >= UINT32_MAX) return FULL;
    for (uint32_t i = 0; i < LOOPS; ++i) {
        Loop *q = &loops[i];
        uint64_t empty = 0;
        if (!atomic_compare_exchange_strong(&q->state, &empty, UINT64_MAX)) continue;
        q->waker = -1;
        q->queue = -1;
        q->slots = calloc(cap, sizeof(Slot));
        if (!q->slots) goto failed;
        q->pending_error = 0;
        q->retry = 0;
        q->next = 0;
        q->cap = cap;
#ifdef __APPLE__
        struct kevent ev;
        q->queue = kqueue();
        EV_SET(&ev, 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
        if (q->queue < 0 || fcntl(q->queue, F_SETFD, FD_CLOEXEC) ||
            kevent(q->queue, &ev, 1, NULL, 0, NULL)) goto failed;
#else
        struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 0};
        q->queue = epoll_create1(EPOLL_CLOEXEC);
        q->waker = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
        if (q->queue < 0 || q->waker < 0 || epoll_ctl(q->queue, EPOLL_CTL_ADD, q->waker, &ev)) goto failed;
#endif
        *key = (gen << 32) | i;
        atomic_store(&q->owner, owner);
        atomic_store(&q->state, (gen << 32) | 1);
        return 0;
failed: {
            int e = errno;
            free(q->slots);
            if (q->queue >= 0) close(q->queue);
            if (q->waker >= 0) close(q->waker);
            atomic_store(&q->state, 0);
            return e;
        }
    }
    return FULL;
}

static void retire(Slot *s) {
    if (s->path.sun_path[0]) blood_ipc_cleanup(s->path.sun_path, &s->node);
    close(s->fd); /* closing the sole descriptor removes all filters */
    s->id = 0;
}

void blood_reactor_close(uint64_t owner, uint64_t key) {
    for (uint32_t i = 0; i < LOOPS; ++i) {
        Loop *q = &loops[i];
        if (atomic_load(&q->owner) != owner || (key && lookup(key) != q)) continue;
        atomic_fetch_or(&q->state, CLOSING);
        atomic_store(&q->owner, 0);
        for (uint32_t j = 0; j < q->cap; ++j) if (q->slots[j].id) retire(&q->slots[j]);
        free(q->slots);
        drop(q);
    }
}

int blood_reactor_remove(uint64_t key, uint64_t id) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    retire(s);
    return 0;
}

static int arm(Loop *q, Slot *s, int mask) {
    if (mask == s->armed) return 0;
#ifdef __APPLE__
    for (int bit = READ; bit <= WRITE; bit <<= 1) {
        if (!((s->armed ^ mask) & bit)) continue;
        struct kevent ev;
        EV_SET(&ev, s->fd, bit == READ ? EVFILT_READ : EVFILT_WRITE,
               mask & bit ? EV_ADD : EV_DELETE, 0, 0, (void *)(uintptr_t)s->id);
        if (kevent(q->queue, &ev, 1, NULL, 0, NULL)) return errno;
        s->armed ^= bit;
    }
#else
    int op = !mask ? EPOLL_CTL_DEL : s->armed ? EPOLL_CTL_MOD : EPOLL_CTL_ADD;
    struct epoll_event ev = {.events = (mask & READ ? EPOLLIN | EPOLLRDHUP : 0) |
                                      (mask & WRITE ? EPOLLOUT : 0), .data.u64 = s->id};
    if (epoll_ctl(q->queue, op, s->fd, &ev)) return errno;
    s->armed = mask;
#endif
    return 0;
}

int blood_reactor_interest(uint64_t key, uint64_t id, int mask) {
    Loop *q = lookup(key);
    Slot *s = slot(q, id);
    if (!s) return INVALID;
    if (!s->kind || (mask & ~3) || (s->kind == LISTEN && (mask & WRITE))) return BAD;
    int rc = s->retry ? 0 : arm(q, s, s->kind == DIAL ? WRITE : mask);
    if (!rc) s->want = mask;
    return rc;
}

static Slot *reserve(Loop *q) {
    for (uint32_t j = 0; j < q->cap; ++j) {
        uint32_t i = q->next;
        q->next = (i + 1) % q->cap;
        if (q->slots[i].id) continue;
        uint64_t gen = atomic_fetch_add(&serial, 1) + 1;
        if (gen >= UINT32_MAX) return NULL;
        q->slots[i] = (Slot){.id = (gen << 32) | i, .want = READ};
        return &q->slots[i];
    }
    return NULL;
}

/* A peer can vanish without a FIN. Keepalive is best effort; a kernel
 * declining a tuning option must not reject an otherwise usable socket. */
static void keepalive(int fd) {
    const int on = 1, idle = 10, interval = 1, probes = 3;
    (void)setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &on, sizeof(on));
#ifdef __APPLE__
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPALIVE, &idle, sizeof(idle));
#else
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle));
#endif
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, &interval, sizeof(interval));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &probes, sizeof(probes));
}

static int configure(int fd, int tcp, const Options *o) {
#ifdef __APPLE__
    int on = 1;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) || fcntl(fd, F_SETFL, O_NONBLOCK) ||
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on))) return errno;
#endif
    if (!tcp) return 0;
    if (o->rcv > INT_MAX || o->snd > INT_MAX || o->lowat > INT_MAX) return BAD;
    if (setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &o->nodelay, 4) ||
        (o->rcv && setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &o->rcv, 4)) ||
        (o->snd && setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &o->snd, 4))) return errno;
#ifdef TCP_NOTSENT_LOWAT
    if (o->lowat) (void)setsockopt(fd, IPPROTO_TCP, TCP_NOTSENT_LOWAT, &o->lowat, 4);
#endif
    return 0;
}

typedef union { struct sockaddr sa; struct sockaddr_in v4; struct sockaddr_in6 v6; struct sockaddr_un un; } Name;
static socklen_t address(Name *x, const Address *a) {
    if (a->family == 4) {
        x->v4.sin_family = AF_INET;
        x->v4.sin_port = htons((uint16_t)a->port);
        memcpy(&x->v4.sin_addr, a->ip, 4);
        return sizeof(x->v4);
    }
    x->v6.sin6_family = AF_INET6;
    x->v6.sin6_port = htons((uint16_t)a->port);
    x->v6.sin6_scope_id = a->scope;
    memcpy(&x->v6.sin6_addr, a->ip, 16);
    return sizeof(x->v6);
}

static void decode(const Name *x, Address *a) {
    if (x->sa.sa_family == AF_INET) {
        a->family = 4; a->port = ntohs(x->v4.sin_port);
        memcpy(a->ip, &x->v4.sin_addr, 4);
    } else if (x->sa.sa_family == AF_INET6) {
        a->family = 6; a->port = ntohs(x->v6.sin6_port); a->scope = x->v6.sin6_scope_id;
        memcpy(a->ip, &x->v6.sin6_addr, 16);
    }
}

int blood_reactor_add(uint64_t key, int kind, const Address *a, const char *path, size_t n,
                      const Options *o, uint64_t *id) {
    Loop *q = lookup(key);
    if (!q) return INVALID;
    Name x = {0};
    socklen_t len;
    if (!a->family) {
        if (!n || n >= sizeof(x.un.sun_path) || memchr(path, 0, n)) return BAD;
        x.un.sun_family = AF_UNIX;
        memcpy(x.un.sun_path, path, n);
        len = sizeof(x.un);
    } else len = address(&x, a);
    Slot *s = reserve(q);
    if (!s) return FULL;
    int type = kind == UDP ? SOCK_DGRAM : SOCK_STREAM;
#ifndef __APPLE__
    type |= SOCK_CLOEXEC | SOCK_NONBLOCK;
#endif
    int fd = socket(x.sa.sa_family, type, 0);
    if (fd < 0) { s->id = 0; return errno; }
    s->kind = kind; s->local = !a->family; s->fd = fd;
    int rc = configure(fd, !s->local && kind != UDP, o);
    if (!rc && kind == DIAL) {
        if (connect(fd, &x.sa, len) && errno != EINPROGRESS) rc = status(errno);
    } else if (!rc && s->local) {
        rc = status(blood_ipc_listen(fd, &x.un, &s->node));
        if (!rc) s->path = x.un;
    } else if (!rc) {
        int reuse = 1;
        if (kind == LISTEN && setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, sizeof(reuse))) rc = status(errno);
        else if (bind(fd, &x.sa, len) || (kind == LISTEN && listen(fd, SOMAXCONN))) rc = status(errno);
    }
    if (!rc) rc = arm(q, s, kind == DIAL ? WRITE : READ);
    if (rc) { retire(s); return rc; }
    *id = s->id;
    return 0;
}

int blood_reactor_peer(uint64_t key, uint64_t id, Address *a) {
    Slot *s = slot(lookup(key), id);
    if (!s || s->local || s->kind != STREAM) return INVALID;
    Name x = {0};
    socklen_t len = sizeof(x);
    if (getpeername(s->fd, &x.sa, &len)) return status(errno);
    decode(&x, a);
    return 0;
}

/* UDP connect selects the outgoing interface without sending a packet. */
int blood_reactor_route(const Address *peer, Address *src) {
    if (peer->family != 4 && peer->family != 6) return BAD;
    Name dest = {0}, local = {0};
    socklen_t len = address(&dest, peer), size = sizeof(local);
    int type = SOCK_DGRAM;
#ifndef __APPLE__
    type |= SOCK_CLOEXEC | SOCK_NONBLOCK;
#endif
    int fd = socket(dest.sa.sa_family, type, 0);
    if (fd < 0) return status(errno);
    int rc = configure(fd, 0, NULL);
    if (rc) rc = status(rc);
    if (!rc && (connect(fd, &dest.sa, len) || getsockname(fd, &local.sa, &size))) rc = status(errno);
    close(fd);
    if (!rc) { *src = (Address){0}; decode(&local, src); }
    return rc;
}

int blood_reactor_info(uint64_t key, uint64_t id, Address *a, Options *o, char *path, size_t cap) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    Name x = {0};
    socklen_t len = sizeof(x);
    if (getsockname(s->fd, &x.sa, &len)) return errno;
    if (s->local) {
        const char *name = s->kind == LISTEN ? s->path.sun_path : x.un.sun_path;
        size_t n = strnlen(name, sizeof(x.un.sun_path));
        if (n > cap) return BAD;
        memcpy(path, name, n);
        a->port = (uint32_t)n;
        return 0;
    }
    decode(&x, a);
    len = 4;
    if (s->kind != UDP) {
        if (getsockopt(s->fd, IPPROTO_TCP, TCP_NODELAY, &o->nodelay, &len)) return errno;
#ifdef TCP_NOTSENT_LOWAT
        (void)getsockopt(s->fd, IPPROTO_TCP, TCP_NOTSENT_LOWAT, &o->lowat, &len);
#endif
    }
    if (getsockopt(s->fd, SOL_SOCKET, SO_SNDBUF, &o->snd, &len) ||
        getsockopt(s->fd, SOL_SOCKET, SO_RCVBUF, &o->rcv, &len)) return errno;
    return 0;
}

int blood_reactor_send(uint64_t key, uint64_t id, const Address *addr, const void *a, size_t na,
                       const void *b, size_t nb, uint64_t *count) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    if (s->kind == DIAL) return BLOCK;
    if (s->kind != (addr->family ? UDP : STREAM)) return BAD;
    struct iovec v[2] = {{(void *)a, na}, {(void *)b, nb}};
    ssize_t n;
#ifdef __APPLE__
    if (!addr->family) n = writev(s->fd, v, 2);
    else
#endif
    {
        Name x = {0};
        struct msghdr msg = {.msg_iov = v, .msg_iovlen = 2};
        if (addr->family) { msg.msg_name = &x; msg.msg_namelen = address(&x, addr); }
#ifdef __APPLE__
        n = sendmsg(s->fd, &msg, 0);
#else
        n = sendmsg(s->fd, &msg, MSG_NOSIGNAL);
#endif
    }
    if (n < 0) return status(errno);
    *count = (uint64_t)n;
    return 0;
}

static int fd_poll_readable(int fd, int *has) {
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    int pr;
    do { pr = poll(&pfd, 1, 0); } while (pr < 0 && errno == EINTR);
    if (pr < 0) return status(errno);
    *has = pr > 0 && (pfd.revents & POLLIN) != 0;
    return 0;
}

static int mark_stream_slot(Slot *s) {
    int avail = 0;
    if (ioctl(s->fd, FIONREAD, &avail) < 0) {
        s->cut_need_query = 1;
        return status(errno);
    }
    s->cut_bytes = avail > 0 ? (uint64_t)avail : 0;
    s->cut_pkts = 0;
    s->cut_need_query = 0;
    return 0;
}

int blood_reactor_rx_mark(uint64_t key, uint64_t id, int *pending) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    if (!pending) return BAD;
    if (s->kind == DIAL) { *pending = 0; return 0; }
    if (s->kind == STREAM) {
        int rc = mark_stream_slot(s);
        if (rc) return rc;
        *pending = s->cut_bytes > 0 ? 1 : 0;
        return 0;
    }
    if (s->kind == UDP) {
#ifdef __APPLE__
        int avail = 0;
        if (ioctl(s->fd, FIONREAD, &avail) < 0) return status(errno);
        if (avail <= 0) {
            s->cut_bytes = 0;
            s->cut_pkts = 0;
        } else {
            int rcv = 0;
            socklen_t rlen = sizeof(rcv);
            if (getsockopt(s->fd, SOL_SOCKET, SO_RCVBUF, &rcv, &rlen) < 0) return status(errno);
            s->cut_bytes = (uint64_t)avail;
            s->cut_pkts = (rcv > 0 ? (uint64_t)rcv / 32u : 2048u) + 1u;
        }
#else
        uint32_t info[SK_MEMINFO_VARS] = {0};
        socklen_t ilen = sizeof(info);
        if (getsockopt(s->fd, SOL_SOCKET, SO_MEMINFO, info, &ilen) < 0) return status(errno);
        if (ilen < sizeof(uint32_t)) return BAD;
        uint64_t rmem = info[SK_MEMINFO_RMEM_ALLOC];
        s->cut_bytes = rmem;
        s->cut_pkts = rmem ? (rmem / 256u + 1u) : 0;
#endif
        s->cut_need_query = 0;
        *pending = s->cut_bytes > 0 ? 1 : 0;
        return 0;
    }
    if (s->kind == LISTEN) {
        int has = 0;
        int rc = fd_poll_readable(s->fd, &has);
        if (rc) return rc;
        if (!has) {
            s->cut_pkts = 0;
        } else {
            uint64_t limit = SOMAXCONN > 0 && SOMAXCONN <= 4096 ? (uint64_t)SOMAXCONN : 4096u;
#ifndef __APPLE__
            if (!s->local) {
                struct tcp_info ti;
                socklen_t tlen = sizeof(ti);
                if (getsockopt(s->fd, IPPROTO_TCP, TCP_INFO, &ti, &tlen) == 0 && ti.tcpi_unacked > 0)
                    limit = (uint64_t)ti.tcpi_unacked;
            }
#endif
            s->cut_pkts = limit;
        }
        s->cut_need_query = 0;
        *pending = s->cut_pkts > 0 ? 1 : 0;
        return 0;
    }
    return BAD;
}

int blood_reactor_rx_pending(uint64_t key, uint64_t id, int *pending) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    if (!pending) return BAD;
    if (s->kind == DIAL) { *pending = 0; return 0; }
    if (s->kind == STREAM) {
        if (s->cut_need_query) {
            int rc = mark_stream_slot(s);
            if (rc) return rc;
        }
        *pending = s->cut_bytes > 0 ? 1 : 0;
        return 0;
    }
    if (s->kind == UDP) {
        if (s->cut_bytes > 0) {
#ifdef __APPLE__
            int avail = 0;
            if (ioctl(s->fd, FIONREAD, &avail) < 0) return status(errno);
            if (avail <= 0) { s->cut_bytes = 0; s->cut_pkts = 0; }
#else
            uint32_t info[SK_MEMINFO_VARS] = {0};
            socklen_t ilen = sizeof(info);
            if (getsockopt(s->fd, SOL_SOCKET, SO_MEMINFO, info, &ilen) < 0) return status(errno);
            if (ilen < sizeof(uint32_t)) return BAD;
            if (info[SK_MEMINFO_RMEM_ALLOC] == 0) { s->cut_bytes = 0; s->cut_pkts = 0; }
#endif
        }
        *pending = s->cut_bytes > 0 ? 1 : 0;
        return 0;
    }
    if (s->kind == LISTEN) {
        if (s->cut_pkts > 0) {
            int has = 0;
            int rc = fd_poll_readable(s->fd, &has);
            if (rc) return rc;
            if (!has) s->cut_pkts = 0;
        }
        *pending = s->cut_pkts > 0 ? 1 : 0;
        return 0;
    }
    return BAD;
}

int blood_reactor_recv(uint64_t key, uint64_t id, int udp, Address *addr, void *dst, size_t cap, uint64_t *count) {
    Slot *s = slot(lookup(key), id);
    if (!s) return INVALID;
    if (s->kind == DIAL) return BLOCK;
    if (s->kind != (udp ? UDP : STREAM)) return BAD;
    /* Stop a stream read at the marked boundary so pre- and post-edge bytes
     * are never mixed into the same read result. */
    if (!udp && s->cut_bytes > 0 && cap > s->cut_bytes) cap = (size_t)s->cut_bytes;
    Name x = {0};
    struct iovec v = {dst, cap};
    struct msghdr msg = {.msg_iov = &v, .msg_iovlen = 1};
    if (udp) { msg.msg_name = &x; msg.msg_namelen = sizeof(x); }
    ssize_t n;
#ifdef __APPLE__
    if (s->local) n = blood_recv_bytes(s->fd, dst, cap, 0);
    else
#endif
        n = recvmsg(s->fd, &msg, 0);
    if (n < 0) {
        int rc = status(errno);
        if (rc == BLOCK) { s->cut_bytes = 0; s->cut_pkts = 0; }
        return rc;
    }
    if (udp && s->cut_bytes > 0) {
        uint64_t used = (msg.msg_flags & MSG_TRUNC) ? (uint64_t)cap : (uint64_t)n;
#ifndef __APPLE__
        /* Each Linux sk_buff adds >256 bytes of metadata to sk_rmem_alloc, so
         * subtracting used + 256 stays strictly <= truesize while bounding
         * empty/tiny datagrams. */
        used += 256u;
#endif
        s->cut_bytes = s->cut_bytes > used ? s->cut_bytes - used : 0;
        if (s->cut_pkts) --s->cut_pkts;
        if (!s->cut_bytes || !s->cut_pkts) { s->cut_bytes = 0; s->cut_pkts = 0; }
    }
    if (msg.msg_flags & MSG_TRUNC) return TOO_LARGE;
    if (udp) decode(&x, addr);
    else if (!n && cap) { s->cut_bytes = 0; return END; }
    else if (s->cut_bytes > 0) {
        s->cut_bytes = s->cut_bytes > (uint64_t)n ? s->cut_bytes - (uint64_t)n : 0;
    }
    *count = (uint64_t)n;
    return 0;
}

static int64_t now_ns(void);

/* A level-triggered listener can stay readable throughout resource
 * exhaustion. Suspend only that filter; existing streams still run. */
static void defer_accept(Loop *q, Slot *s) {
    if (s->backoff < 200) s->backoff = s->backoff ? 2 * s->backoff : 50;
    (void)arm(q, s, 0);
    s->retry = now_ns() + (int64_t)s->backoff * 1000000;
    if (!q->retry || s->retry < q->retry) q->retry = s->retry;
}

static void resume_accepts(Loop *q, int64_t now) {
    if (!q->retry || now < q->retry) return;
    q->retry = 0;
    for (uint32_t i = 0; i < q->cap; ++i) {
        Slot *s = &q->slots[i];
        if (!s->id || !s->retry) continue;
        if (s->retry <= now) {
            s->retry = 0;
            if (arm(q, s, s->want)) defer_accept(q, s);
        } else if (!q->retry || s->retry < q->retry) q->retry = s->retry;
    }
}

static uint32_t live_slots(const Loop *q) {
    uint32_t n = 0;
    for (uint32_t i = 0; i < q->cap; ++i) {
        if (q->slots[i].id) ++n;
    }
    return n;
}

/* Leave descriptor headroom on both local and TCP accepts so network handshakes
 * cannot consume the reserve needed for media files, device imports and atomic
 * manifest writes. Also check free slots when near a low soft limit so a
 * recently closed low-numbered descriptor cannot bypass the reserve. */
static int low_headroom(const Loop *q, int accepted_fd, rlim_t reserve) {
    struct rlimit limit;
    if (getrlimit(RLIMIT_NOFILE, &limit) != 0 || limit.rlim_cur == RLIM_INFINITY) return 0;
    if (limit.rlim_cur <= reserve || (rlim_t)accepted_fd >= limit.rlim_cur - reserve) return 1;
    if (limit.rlim_cur > 4096 || (rlim_t)live_slots(q) + reserve + 64 < limit.rlim_cur) return 0;
    rlim_t free_fds = 0;
    for (rlim_t i = 0; i < limit.rlim_cur; ++i) {
        if (fcntl((int)i, F_GETFD) < 0 && errno == EBADF) {
            if (++free_fds >= reserve) return 0;
        }
    }
    return 1;
}

/* At most one event per kernel record, including on Linux when both directions
 * are ready. Alternate level-triggered directions so a one-entry batch is fair. */
static int ready(Loop *q, uint64_t id, int mask, int hup, int error, Event *ev) {
    *ev = (Event){.conn = id};
    if (!id) {
#ifndef __APPLE__
        uint64_t value;
        if (read(q->waker, &value, sizeof(value)) < 0) return status(errno);
#endif
        ev->tag = WOKEN;
        return 0;
    }
    Slot *s = slot(q, id);
    if (!s || !s->armed || s->retry) return BLOCK;
    if (s->kind == LISTEN) {
#ifdef __APPLE__
        int fd = accept(s->fd, NULL, NULL);
#else
        int fd = accept4(s->fd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
#endif
        if (fd < 0) {
            /* One accept per readiness record. The next record retries
             * an interrupted accept or a connection lost in the backlog. */
            if (status(errno) == BLOCK) s->cut_pkts = 0;
            else if (errno != ECONNRESET && errno != ECONNABORTED)
                defer_accept(q, s);
            return BLOCK;
        }
        int pre_cut = s->cut_pkts > 0;
        if (s->cut_pkts) --s->cut_pkts;
        rlim_t headroom = s->local ? 8 : 24;
        if (low_headroom(q, fd, headroom)) {
            close(fd);
            defer_accept(q, s);
            return BLOCK;
        }
        Options options = {.nodelay = 1};
        int rc = configure(fd, !s->local, &options);
        if (!rc && s->local) rc = blood_ipc_peer(fd, &ev->uid, &ev->gid, &ev->pid);
        /* A reset can race any step from accept through registration.
         * Reject only that child, including an unverified local peer. */
        if (rc) {
            close(fd);
            if (rc == ENOMEM || rc == ENOBUFS || rc == EMFILE || rc == ENFILE) defer_accept(q, s);
            return BLOCK;
        }
        if (!s->local) keepalive(fd);
        Slot *client = reserve(q);
        if (!client) { close(fd); defer_accept(q, s); return BLOCK; }
        client->fd = fd; client->kind = STREAM; client->local = s->local;
        rc = arm(q, client, READ);
        if (rc) { retire(client); defer_accept(q, s); return BLOCK; }
        if (pre_cut) (void)mark_stream_slot(client);
        s->backoff = 0;
        ev->tag = ACCEPTED; ev->listener = id; ev->conn = client->id; ev->local = s->local;
        return 0;
    }
    int rc = 0;
    if (s->kind == DIAL || error || hup) {
        socklen_t len = sizeof(rc);
        if (getsockopt(s->fd, SOL_SOCKET, SO_ERROR, &rc, &len)) rc = errno;
        if (error && !rc) rc = EIO;
    }
    if (!rc && s->kind == DIAL) {
        if (s->local) rc = blood_ipc_peer(s->fd, &ev->uid, &ev->gid, &ev->pid);
        if (!rc) rc = arm(q, s, s->want);
        if (!rc) { s->kind = STREAM; ev->tag = CONNECTED; return 0; }
    }
    if (hup && !rc && (s->want & READ)) {
        char byte;
        ssize_t n = recv(s->fd, &byte, 1, MSG_PEEK);
        if (n > 0) { ev->tag = READABLE; return 0; }
        if (n < 0) rc = errno;
    }
    if (rc || hup) {
        ev->tag = CLOSED;
        if (s->kind == DIAL) s->kind = 0;
        ev->err = status(rc);
        return arm(q, s, 0);
    }
    mask &= s->want;
    if (!mask) return BLOCK;
    ev->tag = (mask & READ) && (!(mask & WRITE) || !s->turn) ? READABLE : WRITABLE;
    s->turn = ev->tag == READABLE;
    return 0;
}

static int64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

int blood_reactor_wait(uint64_t key, int ms, Event *out, size_t cap, uint64_t *count) {
    Loop *q = lookup(key);
    if (!q) return INVALID;
    if (!cap) return BAD;
    if (q->pending_error) { int error = q->pending_error; q->pending_error = 0; return error; }
    int limit = cap > BATCH ? BATCH : (int)cap;
    int64_t deadline = ms < 0 ? INT64_MAX : now_ns() + (int64_t)ms * 1000000;
    *count = 0;
    for (;;) {
        int64_t now = now_ns();
        resume_accepts(q, now);
        int64_t until = q->retry && q->retry < deadline ? q->retry : deadline;
        int64_t left = until > now ? until - now : 0;
#ifdef __APPLE__
        struct kevent batch[BATCH];
        struct timespec ts = {left / 1000000000, left % 1000000000};
        int n = kevent(q->queue, NULL, 0, batch, limit, until == INT64_MAX ? NULL : &ts);
#else
        struct epoll_event batch[BATCH];
        int n = epoll_wait(q->queue, batch, limit, until == INT64_MAX ? -1 : (int)((left + 999999) / 1000000));
#endif
        if (n < 0 && errno != EINTR) return errno;
        for (int i = 0; i < n; ++i) {
#ifdef __APPLE__
            uint64_t id = (uintptr_t)batch[i].udata;
            int mask = batch[i].filter == EVFILT_READ ? READ : WRITE;
            int hup = batch[i].flags & EV_EOF, error = batch[i].flags & EV_ERROR;
#else
            uint64_t id = batch[i].data.u64;
            uint32_t flags = batch[i].events;
            int mask = (flags & EPOLLIN ? READ : 0) | (flags & EPOLLOUT ? WRITE : 0);
            int hup = flags & (EPOLLHUP | EPOLLRDHUP), error = flags & EPOLLERR;
#endif
            int rc = ready(q, id, mask, hup, error, &out[*count]);
            if (!rc) ++*count;
            else if (rc != BLOCK && !q->pending_error) q->pending_error = rc;
        }
        if (*count) return 0;
        if (q->pending_error) { int e = q->pending_error; q->pending_error = 0; return e; }
        if (ms == 0 || (ms > 0 && now_ns() >= deadline)) {
            out[0] = (Event){.tag = TIMEOUT};
            *count = 1;
            return 0;
        }
    }
}
