#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

// Abstract-namespace Unix socket rendezvous for Linux memfd-unix shared_frames.
// Each slot is a sealed, tightly packed BGRA8 memfd (stride = width * 4).
// Offers are one-time, same-UID + same-PID (SO_PEERCRED), and send read-only
// reopened descriptors over SCM_RIGHTS without blocking the control reactor.
enum {
    RING_MAX = 4,
    RING_SLOTS = 8,
    RING_CLIENTS = 16,
    RING_MAX_SIDE = 8192,
    RING_BANK_BASE = 19800,
};

typedef struct {
    int fds[RING_SLOTS];
    uint32_t count;
    uint32_t width;
    uint32_t height;
} Kept;

typedef struct {
    uint64_t pid;
    uint8_t token[16];
    uint32_t count;
    uint32_t width;
    uint32_t height;
    int fds[RING_SLOTS];
} Offer;

typedef struct {
    int fd;
    uint64_t pid;
    uint8_t tok[16];
    size_t got;
    uint64_t deadline_ns;
} Client;

static pthread_mutex_t ring_lock = PTHREAD_MUTEX_INITIALIZER;
static Kept kept[RING_MAX];
static Offer offers[RING_MAX];
static Client clients[RING_CLIENTS];
static int listen_fd = -1;

static uint64_t ring_now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

static bool eq16(const uint8_t a[16], const uint8_t b[16]) {
    uint8_t diff = 0;
    for (size_t i = 0; i < 16; ++i) diff |= (uint8_t)(a[i] ^ b[i]);
    return diff == 0;
}

static void clear_offer_locked(Offer *o) {
    for (uint32_t i = 0; i < o->count && i < RING_SLOTS; ++i) {
        if (o->fds[i] >= 0) close(o->fds[i]);
    }
    memset(o, 0, sizeof *o);
    for (uint32_t i = 0; i < RING_SLOTS; ++i) o->fds[i] = -1;
}

static void clear_kept_locked(Kept *k) {
    for (uint32_t i = 0; i < k->count && i < RING_SLOTS; ++i) {
        if (k->fds[i] >= 0) close(k->fds[i]);
    }
    memset(k, 0, sizeof *k);
    for (uint32_t i = 0; i < RING_SLOTS; ++i) k->fds[i] = -1;
}

static void clear_client(Client *c) {
    if (c->fd >= 0) close(c->fd);
    memset(c, 0, sizeof *c);
    c->fd = -1;
}

static void init_once_state(void) {
    static bool initialized = false;
    if (initialized) return;
    initialized = true;
    for (unsigned i = 0; i < RING_MAX; ++i) {
        for (unsigned j = 0; j < RING_SLOTS; ++j) {
            kept[i].fds[j] = -1;
            offers[i].fds[j] = -1;
        }
    }
    for (unsigned i = 0; i < RING_CLIENTS; ++i) clients[i].fd = -1;
}

static int create_sealed_memfd(size_t bytes) {
    int fd = memfd_create("isocast-frame", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return -1;
    int rc;
    do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    if (rc < 0) { close(fd); return -1; }
    do { rc = fallocate(fd, 0, 0, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    if (rc < 0 && errno != EOPNOTSUPP && errno != ENOSYS) { close(fd); return -1; }
    // Imported planes have no persistent mapping. blood_dmabuf_write_plane
    // creates writable shared mappings on demand. F_SEAL_FUTURE_WRITE
    // would also prevent the daemon from publishing subsequent frames.
    int seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
    if (fcntl(fd, F_ADD_SEALS, seals) < 0) { close(fd); return -1; }
    return fd;
}

static int reopen_readonly(int fd) {
    char path[64];
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    int ro;
    do { ro = open(path, O_RDONLY | O_CLOEXEC); } while (ro < 0 && errno == EINTR);
    return ro;
}

bool iso_ring_open(const uint8_t *name, size_t n) {
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    if (listen_fd >= 0) {
        pthread_mutex_unlock(&ring_lock);
        return true;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    if (!name || n < 2 || name[0] != '@' || n >= sizeof addr.sun_path || memchr(name, 0, n)) {
        pthread_mutex_unlock(&ring_lock);
        return false;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) {
        pthread_mutex_unlock(&ring_lock);
        return false;
    }
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    memcpy(addr.sun_path + 1, name + 1, n - 1);
    socklen_t len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + n);
    if (bind(fd, (const struct sockaddr *)&addr, len) != 0 || listen(fd, 16) != 0) {
        close(fd);
        pthread_mutex_unlock(&ring_lock);
        return false;
    }
    listen_fd = fd;
    pthread_mutex_unlock(&ring_lock);
    return true;
}

void iso_ring_close(void) {
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    if (listen_fd >= 0) {
        close(listen_fd);
        listen_fd = -1;
    }
    for (unsigned i = 0; i < RING_CLIENTS; ++i) clear_client(&clients[i]);
    for (unsigned i = 0; i < RING_MAX; ++i) {
        clear_offer_locked(&offers[i]);
        clear_kept_locked(&kept[i]);
    }
    pthread_mutex_unlock(&ring_lock);
}

bool iso_ring_alloc(uint32_t index, uint32_t slots, uint32_t width, uint32_t height) {
    if (index >= RING_MAX || slots == 0 || slots > RING_SLOTS ||
        width == 0 || height == 0 || width > RING_MAX_SIDE || height > RING_MAX_SIDE) {
        return false;
    }
    size_t bytes = (size_t)width * (size_t)height * 4u;
    int fds[RING_SLOTS];
    for (uint32_t i = 0; i < RING_SLOTS; ++i) fds[i] = -1;
    for (uint32_t i = 0; i < slots; ++i) {
        fds[i] = create_sealed_memfd(bytes);
        if (fds[i] < 0) {
            for (uint32_t j = 0; j < i; ++j) close(fds[j]);
            return false;
        }
    }
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    clear_offer_locked(&offers[index]);
    clear_kept_locked(&kept[index]);
    kept[index].count = slots;
    kept[index].width = width;
    kept[index].height = height;
    for (uint32_t i = 0; i < slots; ++i) kept[index].fds[i] = fds[i];
    pthread_mutex_unlock(&ring_lock);
    return true;
}

bool iso_ring_free(uint32_t index) {
    if (index >= RING_MAX) return false;
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    clear_offer_locked(&offers[index]);
    clear_kept_locked(&kept[index]);
    pthread_mutex_unlock(&ring_lock);
    (void)blood_dmabuf_free_bank((uint16_t)(RING_BANK_BASE + index));
    return true;
}

bool iso_ring_offer(uint32_t index, uint64_t pid, const uint8_t *key, size_t n, uint32_t slots) {
    if (index >= RING_MAX || n != 16 || !key || slots > RING_SLOTS) return false;
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    clear_offer_locked(&offers[index]);
    if (slots == 0) {
        pthread_mutex_unlock(&ring_lock);
        return true;
    }
    Kept *k = &kept[index];
    if (slots > k->count) {
        pthread_mutex_unlock(&ring_lock);
        return false;
    }
    Offer *o = &offers[index];
    o->pid = pid;
    memcpy(o->token, key, 16);
    o->count = slots;
    o->width = k->width;
    o->height = k->height;
    for (uint32_t i = 0; i < slots; ++i) {
        o->fds[i] = reopen_readonly(k->fds[i]);
        if (o->fds[i] < 0) {
            clear_offer_locked(o);
            pthread_mutex_unlock(&ring_lock);
            return false;
        }
    }
    pthread_mutex_unlock(&ring_lock);
    return true;
}

bool iso_ring_bind(uint32_t index, uint32_t slot, uint64_t token) {
    if (index >= RING_MAX || slot >= RING_SLOTS) return false;
    int fd = -1;
    uint32_t w = 0, h = 0;
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    Kept *k = &kept[index];
    if (slot < k->count && k->fds[slot] >= 0) {
        fd = fcntl(k->fds[slot], F_DUPFD_CLOEXEC, 0);
        w = k->width;
        h = k->height;
    }
    pthread_mutex_unlock(&ring_lock);
    if (fd < 0) return false;
    BloodDmaImport im;
    memset(&im, 0, sizeof im);
    im.width = w;
    im.height = h;
    im.fourcc = BLOOD_DRM_AR24;
    im.count = 1;
    im.sync_fd = -1;
    im.planes[0].fd = fd;
    im.planes[0].offset = 0;
    im.planes[0].stride = w * 4u;
    im.planes[0].modifier = 0;
    im.planes[0].opaque_size = 0;
    int32_t rc = blood_dmabuf_import_dmabuf(token, &im);
    close(fd);
    return rc == 0;
}

bool iso_ring_unbind(uint64_t token) {
    uint16_t bank = (uint16_t)(token >> 48);
    (void)blood_dmabuf_unbind(token);
    // Reset slot generation so subsequent gen=1 renders on the same ring slot succeed.
    (void)blood_dmabuf_free_bank(bank);
    return true;
}

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

static void send_empty_reply(int fd) {
    uint8_t zero[4] = {0, 0, 0, 0};
    ssize_t rc;
    do { rc = send(fd, zero, sizeof zero, MSG_NOSIGNAL | MSG_DONTWAIT); } while (rc < 0 && errno == EINTR);
}

static void send_offer_reply(int fd, const Offer *o) {
    uint8_t hdr[4 + RING_SLOTS * 8];
    put_u32_le(hdr, o->count);
    for (uint32_t i = 0; i < o->count; ++i) {
        put_u32_le(hdr + 4u + i * 8u, o->width);
        put_u32_le(hdr + 4u + i * 8u + 4u, o->height);
    }
    struct iovec iov = { .iov_base = hdr, .iov_len = 4u + (size_t)o->count * 8u };
    union {
        struct cmsghdr align;
        uint8_t buf[CMSG_SPACE(sizeof(int) * RING_SLOTS)];
    } ctrl;
    memset(&ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = CMSG_SPACE(sizeof(int) * o->count);
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int) * o->count);
    memcpy(CMSG_DATA(cmsg), o->fds, sizeof(int) * o->count);
    ssize_t rc;
    do { rc = sendmsg(fd, &msg, MSG_NOSIGNAL | MSG_DONTWAIT); } while (rc < 0 && errno == EINTR);
}

void iso_ring_receive(void) {
    pthread_mutex_lock(&ring_lock);
    init_once_state();
    int lfd = listen_fd;
    pthread_mutex_unlock(&ring_lock);
    if (lfd < 0) return;

    uint64_t now = ring_now_ns();
    uid_t me = geteuid();

    // Accept pending clients without blocking.
    for (unsigned n = 0; n < RING_CLIENTS; ++n) {
        int cfd = accept4(lfd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
        if (cfd < 0) break;
        struct ucred cred;
        socklen_t clen = sizeof cred;
        if (getsockopt(cfd, SOL_SOCKET, SO_PEERCRED, &cred, &clen) != 0 ||
            clen < sizeof cred || cred.uid != me) {
            close(cfd);
            continue;
        }
        int slot = -1;
        for (int i = 0; i < RING_CLIENTS; ++i) {
            if (clients[i].fd < 0) { slot = i; break; }
        }
        if (slot < 0) { close(cfd); continue; }
        clients[slot].fd = cfd;
        clients[slot].pid = (uint64_t)cred.pid;
        clients[slot].got = 0;
        clients[slot].deadline_ns = now + UINT64_C(5000000000);
    }

    // Progress active clients.
    for (unsigned i = 0; i < RING_CLIENTS; ++i) {
        Client *c = &clients[i];
        if (c->fd < 0) continue;
        if (now > c->deadline_ns) { clear_client(c); continue; }
        while (c->got < 16) {
            ssize_t r = recv(c->fd, c->tok + c->got, 16u - c->got, MSG_DONTWAIT);
            if (r > 0) { c->got += (size_t)r; continue; }
            if (r == 0) { clear_client(c); break; }
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            clear_client(c);
            break;
        }
        if (c->fd < 0 || c->got < 16) continue;

        Offer matched;
        memset(&matched, 0, sizeof matched);
        for (unsigned j = 0; j < RING_SLOTS; ++j) matched.fds[j] = -1;
        pthread_mutex_lock(&ring_lock);
        for (unsigned j = 0; j < RING_MAX; ++j) {
            Offer *o = &offers[j];
            if (!o->count || o->pid != c->pid || !eq16(o->token, c->tok)) continue;
            matched = *o;
            memset(o, 0, sizeof *o);
            for (unsigned k = 0; k < RING_SLOTS; ++k) o->fds[k] = -1;
            break;
        }
        pthread_mutex_unlock(&ring_lock);

        if (matched.count > 0) {
            send_offer_reply(c->fd, &matched);
            for (uint32_t k = 0; k < matched.count; ++k) {
                if (matched.fds[k] >= 0) close(matched.fds[k]);
            }
        } else {
            send_empty_reply(c->fd);
        }
        clear_client(c);
    }
}