// Linux memfd-unix shared-frame ring fetch and generational surface handle table.
// Matches blood/apps/isocastd-linux/native/ring.c and crates/isocast-surfaces/src/linux.rs:
// abstract Unix socket rendezvous, SO_PEERCRED verification (same UID + peer PID),
// SCM_RIGHTS sealed read-only memfds (F_SEAL_SHRINK + fstat size check), zero fd leaks.
#define _GNU_SOURCE
#include "projector_linux.h"

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

typedef struct {
    int fd;
    uint8_t *map;
    size_t len;
    uint32_t width;
    uint32_t height;
    bool is_bgra;
    uint32_t gen;
} LinuxSurfaceSlot;

static LinuxSurfaceSlot g_slots[ISOPROJ_MAX_SURFACES];
static uint32_t g_live_count = 0;
static uint32_t g_next_scan = 0;
static bool g_slots_inited = false;

static void ensure_slots_inited(void) {
    if (g_slots_inited) return;
    g_slots_inited = true;
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        g_slots[i].fd = -1;
    }
}

static uint32_t rd_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] |
           ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

static bool peer_cred(int fd, uid_t *uid_out, pid_t *pid_out) {
    struct ucred cred;
    socklen_t len = sizeof(cred);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) != 0 || len < sizeof(cred)) {
        return false;
    }
    if (uid_out) *uid_out = cred.uid;
    if (pid_out) *pid_out = cred.pid;
    return true;
}

static uint32_t alloc_handle(int fd, uint8_t *map, size_t len, uint32_t w, uint32_t h, bool is_bgra) {
    ensure_slots_inited();
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        uint32_t idx = (g_next_scan + i) % ISOPROJ_MAX_SURFACES;
        if (g_slots[idx].map == NULL) {
            uint32_t gen = (g_slots[idx].gen + 1u) & 0xFFFFu;
            if (gen == 0) gen = 1;
            g_slots[idx].gen = gen;
            g_slots[idx].fd = fd;
            g_slots[idx].map = map;
            g_slots[idx].len = len;
            g_slots[idx].width = w;
            g_slots[idx].height = h;
            g_slots[idx].is_bgra = is_bgra;
            g_live_count++;
            g_next_scan = (idx + 1u) % ISOPROJ_MAX_SURFACES;
            return (gen << 16) | (idx + 1u);
        }
    }
    return 0;
}

bool isoproj_surface_borrow(uint32_t handle, IsoProjLinuxSurface *out) {
    if (handle == 0 || !out) return false;
    ensure_slots_inited();
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return false;
    const LinuxSurfaceSlot *s = &g_slots[idx1 - 1u];
    if (s->map == NULL || s->gen != gen) return false;
    out->pixels = s->map;
    out->width = s->width;
    out->height = s->height;
    out->is_bgra = s->is_bgra;
    return true;
}

uint32_t isoproj_surface_in_use(uint32_t handle) {
    // host_linux.c composites synchronously from memfd into its own private
    // presentation buffer inside isoproj_tx_commit; once committed_seq advances,
    // no compositor holds a reference to the daemon's memfd.
    (void)handle;
    return 0u;
}

void isoproj_surface_release(uint32_t handle) {
    if (handle == 0) return;
    ensure_slots_inited();
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return;
    LinuxSurfaceSlot *s = &g_slots[idx1 - 1u];
    if (s->map != NULL && s->gen == gen) {
        munmap(s->map, s->len);
        if (s->fd >= 0) close(s->fd);
        s->map = NULL;
        s->fd = -1;
        s->len = 0;
        s->width = 0;
        s->height = 0;
        g_live_count--;
    }
}

uint32_t isoproj_surface_live_count(void) {
    return g_live_count;
}

void isoproj_surface_invalidate_service(void) {
    // Abstract Unix sockets are connected per ring fetch; no cached handle.
}

void isoproj_surface_shutdown(void) {
    ensure_slots_inited();
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        if (g_slots[i].map != NULL) {
            munmap(g_slots[i].map, g_slots[i].len);
            g_slots[i].map = NULL;
        }
        if (g_slots[i].fd >= 0) {
            close(g_slots[i].fd);
            g_slots[i].fd = -1;
        }
        g_slots[i].len = 0;
    }
    g_live_count = 0;
}

int32_t isoproj_surface_fetch_ring(
    const uint8_t *service, size_t service_len,
    const uint8_t *token, size_t token_len,
    uint32_t expected_slots,
    uint32_t color_space,
    uint32_t timeout_ms,
    uint32_t *out_handles, size_t out_handles_len,
    uint32_t *out_meta, size_t out_meta_len)
{
    (void)color_space;
    ensure_slots_inited();

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    if (!service || service_len < 2 || service[0] != '@' ||
        service_len >= sizeof(addr.sun_path) || memchr(service, '\0', service_len) != NULL) {
        return ISOPROJ_FETCH_IO;
    }
    if (!token || token_len != 16) return ISOPROJ_FETCH_IO;
    if (expected_slots == 0 || expected_slots > ISOPROJ_MAX_SLOTS) return ISOPROJ_FETCH_IO;
    if (!out_handles || out_handles_len < expected_slots) return ISOPROJ_FETCH_IO;
    if (!out_meta || out_meta_len < 3) return ISOPROJ_FETCH_IO;
    if (ISOPROJ_MAX_SURFACES - g_live_count < expected_slots) return ISOPROJ_FETCH_TABLE_FULL;
    if (timeout_ms == 0) timeout_ms = 1;

    bool is_bgra = (out_meta[2] != ISOPROJ_FMT_RGBA);
    pid_t want_pid = 0;
    if (out_meta_len >= 4 && out_meta[3] > 0 && out_meta[3] < 0x7FFFFFFFu) {
        uid_t cuid = 0;
        pid_t cpid = 0;
        if (peer_cred((int)out_meta[3], &cuid, &cpid) && cuid == geteuid() && cpid > 0) {
            want_pid = cpid;
        }
    }

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return ISOPROJ_FETCH_IO;

    struct timeval tv;
    tv.tv_sec = (time_t)(timeout_ms / 1000u);
    tv.tv_usec = (suseconds_t)((timeout_ms % 1000u) * 1000u);
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) != 0 ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) != 0) {
        close(fd);
        return ISOPROJ_FETCH_IO;
    }

    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    memcpy(addr.sun_path + 1, service + 1, service_len - 1u);
    socklen_t alen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + service_len);

    int crc;
    do { crc = connect(fd, (const struct sockaddr *)&addr, alen); } while (crc < 0 && errno == EINTR);
    if (crc != 0) {
        int e = errno;
        close(fd);
        return (e == ENOENT || e == ECONNREFUSED) ? ISOPROJ_FETCH_LOOKUP : ISOPROJ_FETCH_IO;
    }

    uid_t puid = (uid_t)-1;
    pid_t ppid = 0;
    if (!peer_cred(fd, &puid, &ppid) || puid != geteuid() || (want_pid > 0 && ppid != want_pid)) {
        close(fd);
        return ISOPROJ_FETCH_LOOKUP;
    }

    size_t sent = 0;
    while (sent < 16u) {
        ssize_t w = send(fd, token + sent, 16u - sent, MSG_NOSIGNAL);
        if (w < 0 && errno == EINTR) continue;
        if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            close(fd);
            return ISOPROJ_FETCH_TIMEOUT;
        }
        if (w <= 0) {
            close(fd);
            return ISOPROJ_FETCH_IO;
        }
        sent += (size_t)w;
    }

    uint8_t hdr[4u + ISOPROJ_MAX_SLOTS * 8u];
    memset(hdr, 0, sizeof(hdr));
    struct iovec iov = { .iov_base = hdr, .iov_len = sizeof(hdr) };
    union {
        struct cmsghdr align;
        uint8_t buf[CMSG_SPACE(sizeof(int) * ISOPROJ_MAX_SLOTS)];
    } ctrl;
    memset(&ctrl, 0, sizeof(ctrl));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = sizeof(ctrl.buf);

    ssize_t got;
    do { got = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC); } while (got < 0 && errno == EINTR);
    int rerr = errno;
    close(fd);
    if (got < 0) {
        return (rerr == EAGAIN || rerr == EWOULDBLOCK) ? ISOPROJ_FETCH_TIMEOUT : ISOPROJ_FETCH_IO;
    }

    // Take ownership of every received descriptor before validating payload.
    int rfds[ISOPROJ_MAX_SLOTS];
    for (uint32_t i = 0; i < ISOPROJ_MAX_SLOTS; i++) rfds[i] = -1;
    size_t received = 0;
    bool malformed = false;
    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
        if (cm->cmsg_level != SOL_SOCKET || cm->cmsg_type != SCM_RIGHTS) continue;
        if (cm->cmsg_len < CMSG_LEN(0)) { malformed = true; continue; }
        size_t bytes = cm->cmsg_len - CMSG_LEN(0);
        if (bytes % sizeof(int) != 0) malformed = true;
        for (size_t i = 0; i < bytes / sizeof(int); i++) {
            int rfd = -1;
            memcpy(&rfd, CMSG_DATA(cm) + i * sizeof(int), sizeof(rfd));
            if (received < ISOPROJ_MAX_SLOTS) rfds[received] = rfd;
            else if (rfd >= 0) close(rfd);
            received++;
        }
    }

    if (got == 4 && rd_u32_le(hdr) == 0 && received == 0 && !malformed) {
        return ISOPROJ_FETCH_REFUSED;
    }

    int32_t rc = ISOPROJ_FETCH_OK;
    if (malformed || (msg.msg_flags & (MSG_CTRUNC | MSG_TRUNC)) != 0 ||
        received != expected_slots || (size_t)got != 4u + (size_t)expected_slots * 8u ||
        rd_u32_le(hdr) != expected_slots) {
        rc = ISOPROJ_FETCH_BAD_REPLY;
        goto fail_fds;
    }

    uint8_t *maps[ISOPROJ_MAX_SLOTS];
    size_t lens[ISOPROJ_MAX_SLOTS];
    memset(maps, 0, sizeof(maps));
    memset(lens, 0, sizeof(lens));
    uint32_t w0 = 0, h0 = 0;

    for (uint32_t i = 0; i < expected_slots; i++) {
        uint32_t w = rd_u32_le(hdr + 4u + (size_t)i * 8u);
        uint32_t h = rd_u32_le(hdr + 8u + (size_t)i * 8u);
        if (w == 0 || h == 0 || w > ISOPROJ_MAX_SIDE || h > ISOPROJ_MAX_SIDE) {
            rc = ISOPROJ_FETCH_BAD_FORMAT;
            goto fail_maps;
        }
        if (i == 0) {
            w0 = w;
            h0 = h;
        } else if (w != w0 || h != h0) {
            rc = ISOPROJ_FETCH_BAD_FORMAT;
            goto fail_maps;
        }
        uint64_t bytes64 = (uint64_t)w * (uint64_t)h * 4uLL;
        if (bytes64 == 0 || bytes64 > 268435456uLL) {
            rc = ISOPROJ_FETCH_BAD_FORMAT;
            goto fail_maps;
        }
        size_t bytes = (size_t)bytes64;
        int seals = fcntl(rfds[i], F_GET_SEALS);
        struct stat st;
        if (seals < 0 || (seals & F_SEAL_SHRINK) == 0 ||
            fstat(rfds[i], &st) != 0 || st.st_size < (off_t)bytes) {
            rc = ISOPROJ_FETCH_OPEN_FAIL;
            goto fail_maps;
        }
        void *m = mmap(NULL, bytes, PROT_READ, MAP_SHARED, rfds[i], 0);
        if (m == MAP_FAILED) {
            rc = ISOPROJ_FETCH_OPEN_FAIL;
            goto fail_maps;
        }
        maps[i] = (uint8_t *)m;
        lens[i] = bytes;
    }

    for (uint32_t i = 0; i < expected_slots; i++) {
        out_handles[i] = alloc_handle(rfds[i], maps[i], lens[i], w0, h0, is_bgra);
        rfds[i] = -1;
        maps[i] = NULL;
    }
    out_meta[0] = w0;
    out_meta[1] = h0;
    out_meta[2] = is_bgra ? ISOPROJ_FMT_BGRA : ISOPROJ_FMT_RGBA;
    return ISOPROJ_FETCH_OK;

fail_maps:
    for (uint32_t i = 0; i < expected_slots; i++) {
        if (maps[i]) munmap(maps[i], lens[i]);
    }
fail_fds:
    for (uint32_t i = 0; i < ISOPROJ_MAX_SLOTS; i++) {
        if (rfds[i] >= 0) close(rfds[i]);
    }
    return rc;
}