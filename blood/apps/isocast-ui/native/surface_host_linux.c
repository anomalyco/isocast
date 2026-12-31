#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

// Linux native surface host for isocast-ui:
// - AGM1 POSIX shared-memory seqlock reader (same-UID, mode 0600 verified)
// - memfd-unix shared_frames client (abstract Unix socket + SO_PEERCRED + SCM_RIGHTS + F_SEAL_SHRINK)
// - Video, meter, and recording clock RGBA upload helpers via pkg/ui/linux's blood_linux_image.
// Note: pkg/ui/linux currently does not export a native wl_surface/xcb_window_t handle getter
// (the counterpart of blood_mac_nswindow), and blood_linux_post_next is headless-only.
// Therefore ish_attach returns 0 by default (keeping crisp chrome fallbacks instead of empty holes),
// or 1 when ISOCAST_LINUX_SURFACE_HOST=1 is explicitly set for live surface-host integration checks.

extern uint64_t blood_linux_image(uint64_t host, uint64_t image, const uint8_t *rgba,
                                  uint64_t rgba_len, uint64_t w, uint64_t h) __attribute__((weak));
extern uint64_t blood_linux_image_release(uint64_t host, uint64_t image) __attribute__((weak));
extern void blood_linux_wake_ui(void) __attribute__((weak));

enum {
    SHM_MAGIC = 0x314d4853u,
    AGM_MAGIC = 0x314d4741u,
    SHM_HEAD = 64,
    AGM_ROW = 44,
    AGM_ROWS = 192,
    FEED_MAX = 3,
    RING_MAX = 8,
    SLOT_MAX = 64,
    IMG_BASE = 200,
    SHARED_LINE_MAX = 4096,
    INBOX_CAP = 8192,
    OUTBOX_CAP = 4096,
    SIDE_MAX = 8192,
};

enum { KIND_NONE = 0, KIND_VIDEO = 1, KIND_METER = 2, KIND_TIMER = 3 };
enum { PHASE_IDLE = 0, PHASE_REPLY = 1, PHASE_STREAM = 2, PHASE_BACKOFF = 3 };

typedef struct {
    bool used;
    uint32_t slot;
    uint32_t kind;
    uint32_t row;
    uint32_t muted;
    uint32_t day;
    uint32_t visible;
    uint32_t seen;
    float x, y, w, h, radius;
} IshSlot;

typedef struct {
    int fd;
    uint32_t w, h;
    uint8_t *map;
    size_t len;
} RingSlot;

typedef struct {
    bool active;
    uint32_t slot;
    uint32_t covered;
    uint32_t phase;
    uint32_t ring_slots;
    uint32_t backoff_ms;
    bool is_bgra;
    uint64_t ring_gen;
    double retry_at;
    int fd;
    char socket[1024];
    char request[1024];
    char service[256];
    uint8_t in[INBOX_CAP];
    size_t in_len;
    uint8_t out[OUTBOX_CAP];
    size_t out_len;
    RingSlot ring[RING_MAX];
    uint8_t *rgba_tmp;
    size_t rgba_cap;
    uint64_t frames_rx;
} IshFeed;

static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static uint64_t g_host = 0;
static bool g_attached = false;
static bool g_running = false;
static pthread_t g_worker;
static _Atomic uint64_t g_ticks = 0;

static IshSlot g_slots[SLOT_MAX];
static IshFeed g_feeds[FEED_MAX];

static const uint8_t *g_shm = NULL;
static size_t g_shm_size = 0;
static char g_meter_path[64] = {0};
static double g_meter_check = 0.0;
static uint64_t g_meter_seq = 0;
static bool g_meter_stopped = false;
static bool g_synth = false;
static float g_rows[AGM_ROWS][4];
static uint64_t g_clips[AGM_ROWS];
static double g_clip_until[AGM_ROWS];

static bool g_timer_running = false;
static uint32_t g_timer_day = 0;
static uint64_t g_timer_base_ms = 0;
static uint64_t g_timer_since_ms = 0;
static uint64_t g_timer_shown = UINT64_MAX;

static double ish_now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0.0;
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static uint64_t ish_wall_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static IshSlot *slot_get_locked(uint32_t slot, uint32_t kind) {
    IshSlot *empty = NULL;
    for (unsigned i = 0; i < SLOT_MAX; ++i) {
        if (g_slots[i].used && g_slots[i].slot == slot) {
            if (kind != KIND_NONE) g_slots[i].kind = kind;
            return &g_slots[i];
        }
        if (!g_slots[i].used && !empty) empty = &g_slots[i];
    }
    if (!empty) return NULL;
    memset(empty, 0, sizeof *empty);
    empty->used = true;
    empty->slot = slot;
    empty->kind = kind;
    return empty;
}

// --- AGM1 POSIX shared-memory seqlock reader ---

static uint64_t ish_meter_seq_locked(void) {
    return atomic_load_explicit((const _Atomic uint64_t *)(g_shm + 16), memory_order_acquire);
}

static void ish_unmap_meters_locked(void) {
    if (g_shm) munmap((void *)g_shm, g_shm_size);
    g_shm = NULL;
    g_shm_size = 0;
    g_meter_seq = 0;
    g_meter_stopped = false;
    memset(g_clips, 0, sizeof g_clips);
    memset(g_clip_until, 0, sizeof g_clip_until);
    for (int i = 0; i < AGM_ROWS; ++i)
        for (int k = 0; k < 4; ++k) g_rows[i][k] = -120.0f;
}

static bool ish_open_meters_locked(void) {
    int fd = shm_open(g_meter_path, O_RDONLY, 0);
    if (fd < 0) return errno == ENOENT;
    struct stat st;
    bool ok = (fstat(fd, &st) == 0 && st.st_uid == geteuid() &&
               (st.st_mode & 0777) == 0600 && st.st_size >= SHM_HEAD);
    if (ok) {
        void *p = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) ok = false;
        else { g_shm = (const uint8_t *)p; g_shm_size = (size_t)st.st_size; }
    }
    close(fd);
    return ok;
}

static bool ish_read_agm_locked(uint8_t *dst, size_t cap, uint32_t *len) {
    if (!g_shm || g_shm_size < SHM_HEAD) return false;
    const _Atomic uint32_t *magic = (const _Atomic uint32_t *)g_shm;
    const _Atomic uint32_t *n_at = (const _Atomic uint32_t *)(g_shm + 12);
    const _Atomic uint64_t *seq_at = (const _Atomic uint64_t *)(g_shm + 16);
    if (atomic_load_explicit(magic, memory_order_acquire) != SHM_MAGIC) return false;
    for (int attempt = 0; attempt < 4; ++attempt) {
        uint64_t a = atomic_load_explicit(seq_at, memory_order_acquire);
        if (a == 0 || (a & 1u)) continue;
        uint32_t n = atomic_load_explicit(n_at, memory_order_relaxed);
        if (n > cap || SHM_HEAD + (size_t)n > g_shm_size) return false;
        const _Atomic uint64_t *words = (const _Atomic uint64_t *)(g_shm + SHM_HEAD);
        for (size_t i = 0; i < n; i += 8) {
            uint64_t w = atomic_load_explicit(&words[i / 8], memory_order_relaxed);
            memcpy(dst + i, &w, n - i >= 8 ? 8 : n - i);
        }
        atomic_thread_fence(memory_order_acquire);
        if (a != atomic_load_explicit(seq_at, memory_order_relaxed)) continue;
        *len = n;
        return true;
    }
    return false;
}

static float ish_f32(const uint8_t *p) { float f; memcpy(&f, p, 4); return isfinite(f) ? f : 0.0f; }
static float ish_db(float amp) { return amp > 0.000001f ? 20.0f * log10f(amp) : -120.0f; }

static void ish_sample_meters_locked(double t) {
    if (g_meter_path[0] && t >= g_meter_check) {
        g_meter_check = t + 0.5;
        uint64_t was = g_meter_seq;
        if (g_shm) {
            g_meter_seq = ish_meter_seq_locked();
            if (g_meter_seq == was) ish_unmap_meters_locked();
        }
        if (!g_shm && ish_open_meters_locked() && g_shm) {
            g_meter_seq = ish_meter_seq_locked();
            g_meter_stopped = (was > 0 && g_meter_seq == was);
        }
    }
    if (g_meter_stopped && g_shm) {
        if (ish_meter_seq_locked() == g_meter_seq) return;
        g_meter_stopped = false;
    }
    uint8_t buf[32 + AGM_ROW * AGM_ROWS];
    uint32_t len = 0;
    if (ish_read_agm_locked(buf, sizeof buf, &len) && len >= 32) {
        uint32_t magic, inputs, buses;
        memcpy(&magic, buf, 4);
        memcpy(&inputs, buf + 24, 4);
        memcpy(&buses, buf + 28, 4);
        size_t rows = (size_t)inputs + (size_t)buses;
        if (magic != AGM_MAGIC || rows > AGM_ROWS || 32u + rows * AGM_ROW > len) return;
        for (size_t i = 0; i < rows; ++i) {
            const uint8_t *r = buf + 32u + i * AGM_ROW;
            for (int k = 0; k < 4; ++k) g_rows[i][k] = ish_db(ish_f32(r + 4 * k));
            uint64_t clips;
            memcpy(&clips, r + 36, 8);
            if (clips > g_clips[i]) g_clip_until[i] = t + 1.5;
            g_clips[i] = clips;
        }
        return;
    }
    if (!g_synth) return;
    static const float base[8] = { -16, -24, -30, -11, -20, -26, -18, -22 };
    for (int i = 0; i < 8; ++i) {
        float rms = base[i] + 3.0f * sinf((float)t * 1.3f + (float)i) + 2.0f * sinf((float)t * 3.7f + 2.0f * (float)i);
        float peak = rms + 6.0f + 2.0f * fabsf(sinf((float)t * 5.1f + (float)i));
        g_rows[i][0] = peak;
        g_rows[i][1] = peak - 1.0f;
        g_rows[i][2] = rms;
        g_rows[i][3] = rms - 0.8f;
    }
}

// --- memfd-unix shared_frames client ---

static void drop_slots(RingSlot *ring) {
    for (unsigned i = 0; i < RING_MAX; ++i) {
        if (ring[i].map) munmap(ring[i].map, ring[i].len);
        if (ring[i].fd >= 0) close(ring[i].fd);
        ring[i] = (RingSlot){ .fd = -1 };
    }
}

static void feed_drop_ring(IshFeed *f) {
    drop_slots(f->ring);
    f->ring_slots = 0;
    f->ring_gen = 0;
}

// Replace the entire texture, including when the producer has stopped.
// If the upload fails, release the old picture rather than leave it visible.
static void feed_black(const IshFeed *f) {
    static const uint8_t black[4] = {0, 0, 0, 255};
    if (!g_host) return;
    uint64_t image = IMG_BASE + f->slot;
    if (blood_linux_image && blood_linux_image(g_host, image, black, sizeof black, 1, 1)) return;
    if (blood_linux_image_release) (void)blood_linux_image_release(g_host, image);
}

static void feed_disconnect(IshFeed *f) {
    feed_black(f);
    if (f->fd >= 0) { close(f->fd); f->fd = -1; }
    f->in_len = 0;
    f->out_len = 0;
    feed_drop_ring(f);
}

static void feed_fail(IshFeed *f) {
    feed_disconnect(f);
    f->phase = PHASE_BACKOFF;
    f->backoff_ms = f->backoff_ms == 0 ? 100u : (f->backoff_ms * 2u > 2000u ? 2000u : f->backoff_ms * 2u);
    f->retry_at = ish_now() + (double)f->backoff_ms / 1000.0;
}

static void feed_queue(IshFeed *f, const char *s, size_t n) {
    if (f->fd < 0 || f->out_len + n > OUTBOX_CAP) return;
    memcpy(f->out + f->out_len, s, n);
    f->out_len += n;
}

static void feed_flush(IshFeed *f) {
    size_t at = 0;
    while (f->fd >= 0 && at < f->out_len) {
        ssize_t n = send(f->fd, f->out + at, f->out_len - at, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) { at += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) break;
        feed_fail(f);
        return;
    }
    if (at > 0 && f->fd >= 0) {
        memmove(f->out, f->out + at, f->out_len - at);
        f->out_len -= at;
    }
}

static bool parse_json_str(const char *s, size_t n, const char *key, char *out, size_t cap) {
    char pat[64];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return false;
    const char *hit = memmem(s, n, pat, (size_t)pl);
    if (!hit) return false;
    const char *q = hit + pl, *end = s + n;
    while (q < end && (*q == ' ' || *q == '\t' || *q == ':')) ++q;
    if (q >= end || *q != '"') return false;
    ++q;
    size_t j = 0;
    while (q < end && *q != '"' && j + 1 < cap) {
        if (*q == '\\' && q + 1 < end) ++q;
        out[j++] = *q++;
    }
    if (q >= end || *q != '"') return false;
    out[j] = '\0';
    return true;
}

static bool parse_json_u64(const char *s, size_t n, const char *key, uint64_t *out) {
    char pat[64];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return false;
    const char *hit = memmem(s, n, pat, (size_t)pl);
    if (!hit) return false;
    const char *q = hit + pl, *end = s + n;
    while (q < end && (*q == ' ' || *q == '\t' || *q == ':')) ++q;
    if (q >= end || *q < '0' || *q > '9') return false;
    uint64_t v = 0;
    while (q < end && *q >= '0' && *q <= '9') {
        if (v > (UINT64_MAX - 9u) / 10u) return false;
        v = v * 10u + (uint64_t)(*q - '0');
        ++q;
    }
    *out = v;
    return true;
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

static bool decode_hex16(const char *hex, uint8_t out[16]) {
    if (!hex || strlen(hex) != 32) return false;
    for (int i = 0; i < 16; ++i) {
        int hi = hex_val(hex[2 * i]), lo = hex_val(hex[2 * i + 1]);
        if (hi < 0 || lo < 0) return false;
        out[i] = (uint8_t)((hi << 4) | lo);
    }
    return true;
}

static uint32_t rd_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static bool same_user(int fd) {
    struct ucred cred;
    socklen_t len = sizeof cred;
    return getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 &&
           len == sizeof cred && cred.uid == geteuid();
}

static bool fetch_memfd_ring(const char *service, const uint8_t token[16], uint32_t slots, RingSlot *ring) {
    if (service[0] != '@' || slots == 0 || slots > RING_MAX) return false;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    size_t n = strlen(service);
    if (n < 2 || n >= sizeof addr.sun_path) return false;
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    memcpy(addr.sun_path + 1, service + 1, n - 1);
    socklen_t alen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + n);

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return false;
    struct timeval tv = { .tv_sec = 5, .tv_usec = 0 };
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) != 0 ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv) != 0 ||
        connect(fd, (const struct sockaddr *)&addr, alen) != 0 || !same_user(fd)) {
        close(fd);
        return false;
    }
    size_t sent = 0;
    while (sent < 16) {
        ssize_t w = send(fd, token + sent, 16u - sent, MSG_NOSIGNAL);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) { close(fd); return false; }
        sent += (size_t)w;
    }

    uint8_t hdr[4 + RING_MAX * 8];
    struct iovec iov = { .iov_base = hdr, .iov_len = sizeof hdr };
    union {
        struct cmsghdr align;
        uint8_t buf[CMSG_SPACE(sizeof(int) * RING_MAX)];
    } ctrl;
    memset(&ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = sizeof ctrl.buf;

    ssize_t got;
    do { got = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC); } while (got < 0 && errno == EINTR);
    close(fd);
    if (got < 0) return false;

    // Even a short or truncated reply can have installed descriptors. Take
    // ownership of every delivered right before looking at the payload.
    size_t received = 0;
    bool malformed = false;
    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
        if (cm->cmsg_level != SOL_SOCKET || cm->cmsg_type != SCM_RIGHTS) continue;
        if (cm->cmsg_len < CMSG_LEN(0)) { malformed = true; continue; }
        size_t bytes = cm->cmsg_len - CMSG_LEN(0);
        if (bytes % sizeof(int)) malformed = true;
        for (size_t i = 0; i < bytes / sizeof(int); ++i) {
            int right;
            memcpy(&right, CMSG_DATA(cm) + i * sizeof(int), sizeof right);
            if (received < RING_MAX) ring[received].fd = right;
            else close(right);
            ++received;
        }
    }
    if (malformed || (msg.msg_flags & (MSG_CTRUNC | MSG_TRUNC)) ||
        received != slots || (size_t)got != 4u + slots * 8u || rd_u32_le(hdr) != slots) goto reject;

    for (uint32_t i = 0; i < slots; ++i) {
        RingSlot *r = &ring[i];
        r->w = rd_u32_le(hdr + 4u + i * 8u);
        r->h = rd_u32_le(hdr + 8u + i * 8u);
        if (!r->w || !r->h || r->w > SIDE_MAX || r->h > SIDE_MAX) goto reject;
        r->len = (size_t)r->w * r->h * 4u;
        int seals = fcntl(r->fd, F_GET_SEALS);
        struct stat st;
        if (seals < 0 || !(seals & F_SEAL_SHRINK) || fstat(r->fd, &st) != 0 ||
            st.st_size < (off_t)r->len) goto reject;
        void *map = mmap(NULL, r->len, PROT_READ, MAP_SHARED, r->fd, 0);
        if (map == MAP_FAILED) goto reject;
        r->map = map;
    }
    return true;

reject:
    drop_slots(ring);
    return false;
}

static void feed_handle_line(IshFeed *f, const char *line, size_t len) {
    if (f->phase == PHASE_REPLY) {
        if (memmem(line, len, "\"error\"", 7)) { feed_fail(f); return; }
        char svc[256] = {0}, fmt[64] = {0};
        if (!parse_json_str(line, len, "service", svc, sizeof svc) || svc[0] != '@') {
            feed_fail(f);
            return;
        }
        (void)parse_json_str(line, len, "format", fmt, sizeof fmt);
        snprintf(f->service, sizeof f->service, "%s", svc);
        f->is_bgra = (strcmp(fmt, "rgba8unorm") != 0);
        f->phase = PHASE_STREAM;
        f->backoff_ms = 0;
        return;
    }
    if (memmem(line, len, "\"end\"", 5)) { feed_fail(f); return; }
    if (memmem(line, len, "\"ring\"", 6)) {
        char tok_hex[64] = {0};
        uint64_t gen = 0, slots = 0;
        uint8_t tok[16];
        if (!parse_json_str(line, len, "token", tok_hex, sizeof tok_hex) ||
            !decode_hex16(tok_hex, tok) ||
            !parse_json_u64(line, len, "generation", &gen) ||
            !parse_json_u64(line, len, "slots", &slots) || !slots || slots > RING_MAX) {
            feed_fail(f);
            return;
        }
        // The UI may cover, close or replace this feed during the handshake.
        // Only this worker opens control fds; close/replacement leaves fd == -1.
        char service[sizeof f->service];
        memcpy(service, f->service, sizeof service);
        RingSlot ring[RING_MAX];
        for (unsigned i = 0; i < RING_MAX; ++i) ring[i] = (RingSlot){ .fd = -1 };
        pthread_mutex_unlock(&g_mu);
        bool ok = fetch_memfd_ring(service, tok, (uint32_t)slots, ring);
        pthread_mutex_lock(&g_mu);
        if (!g_running || f->fd < 0) {
            if (ok) drop_slots(ring);
            return;
        }
        if (!ok) { feed_fail(f); return; }
        feed_drop_ring(f);
        memcpy(f->ring, ring, sizeof ring);
        f->ring_gen = gen;
        f->ring_slots = (uint32_t)slots;
        return;
    }
    if (memmem(line, len, "\"frame\"", 7)) {
        uint64_t gen = 0, slot_idx = 0;
        if (!parse_json_u64(line, len, "generation", &gen) ||
            !parse_json_u64(line, len, "slot", &slot_idx)) return;
        if (gen == f->ring_gen && slot_idx < f->ring_slots && f->ring[slot_idx].map) {
            RingSlot *rs = &f->ring[slot_idx];
            size_t need = rs->len;
            if (need > f->rgba_cap) {
                uint8_t *nb = realloc(f->rgba_tmp, need);
                if (nb) { f->rgba_tmp = nb; f->rgba_cap = need; }
            }
            if (f->rgba_tmp && f->rgba_cap >= need) {
                if (f->covered) {
                    memset(f->rgba_tmp, 0, need);
                    for (size_t p = 3; p < need; p += 4) f->rgba_tmp[p] = 255u;
                } else if (f->is_bgra) {
                    const uint8_t *src = rs->map;
                    for (size_t p = 0; p < need; p += 4) {
                        f->rgba_tmp[p] = src[p + 2];
                        f->rgba_tmp[p + 1] = src[p + 1];
                        f->rgba_tmp[p + 2] = src[p];
                        f->rgba_tmp[p + 3] = 255u;
                    }
                } else {
                    memcpy(f->rgba_tmp, rs->map, need);
                    for (size_t p = 3; p < need; p += 4) f->rgba_tmp[p] = 255u;
                }
                if (blood_linux_image && g_host) {
                    (void)blood_linux_image(g_host, IMG_BASE + f->slot, f->rgba_tmp, need, rs->w, rs->h);
                }
                f->frames_rx++;
            }
        }
        char rel[96];
        int rn = snprintf(rel, sizeof rel, "{\"release\":{\"generation\":%llu,\"slot\":%llu}}\n",
                          (unsigned long long)gen, (unsigned long long)slot_idx);
        if (rn > 0) feed_queue(f, rel, (size_t)rn);
    }
}

static void feed_connect(IshFeed *f) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    if (!f->socket[0] || strlen(f->socket) >= sizeof addr.sun_path) { feed_fail(f); return; }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) { feed_fail(f); return; }
    addr.sun_family = AF_UNIX;
    strcpy(addr.sun_path, f->socket);
    if (connect(fd, (const struct sockaddr *)&addr, sizeof addr) != 0 || !same_user(fd)) {
        close(fd);
        feed_fail(f);
        return;
    }
    f->fd = fd;
    f->phase = PHASE_REPLY;
    feed_queue(f, f->request, strlen(f->request));
    feed_flush(f);
}

static void feed_poll_io(IshFeed *f, double now) {
    if (!f->active) return;
    if (f->phase == PHASE_BACKOFF) {
        if (now >= f->retry_at) feed_connect(f);
        return;
    }
    if (f->fd < 0) { feed_connect(f); return; }
    for (int reads = 0; reads < 8 && f->fd >= 0; ++reads) {
        ssize_t n = recv(f->fd, f->in + f->in_len, INBOX_CAP - f->in_len, MSG_DONTWAIT);
        if (n == 0) { feed_fail(f); return; }
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            feed_fail(f);
            return;
        }
        f->in_len += (size_t)n;
        size_t at = 0;
        for (;;) {
            uint8_t *nl = memchr(f->in + at, '\n', f->in_len - at);
            if (!nl) break;
            size_t llen = (size_t)(nl - (f->in + at));
            if (llen > SHARED_LINE_MAX) { feed_fail(f); return; }
            feed_handle_line(f, (const char *)(f->in + at), llen);
            if (!g_running || f->fd < 0) return;
            at += llen + 1u;
        }
        memmove(f->in, f->in + at, f->in_len - at);
        f->in_len -= at;
        if (f->in_len > SHARED_LINE_MAX) { feed_fail(f); return; }
    }
    if (f->fd >= 0 && f->out_len > 0) feed_flush(f);
}

static void *surface_worker(void *arg) {
    (void)arg;
    for (;;) {
        struct pollfd pfds[FEED_MAX];
        nfds_t nf = 0;
        pthread_mutex_lock(&g_mu);
        if (!g_running) { pthread_mutex_unlock(&g_mu); break; }
        double now = ish_now();
        ish_sample_meters_locked(now);
        for (int i = 0; g_running && i < FEED_MAX; ++i) {
            feed_poll_io(&g_feeds[i], now);
            if (g_feeds[i].active && g_feeds[i].fd >= 0) {
                pfds[nf].fd = g_feeds[i].fd;
                pfds[nf].events = POLLIN | (g_feeds[i].out_len > 0 ? POLLOUT : 0);
                pfds[nf].revents = 0;
                nf++;
            }
        }
        atomic_fetch_add(&g_ticks, 1);
        pthread_mutex_unlock(&g_mu);
        if (nf > 0) (void)poll(pfds, nf, 16);
        else usleep(16000);
    }
    return NULL;
}

// --- Exports for isocast_ui.MacSurfaces (Linux native implementation). ---

uint32_t ish_attach(uint64_t host, const uint8_t *fonts, size_t fonts_len) {
    (void)fonts;
    (void)fonts_len;
    pthread_mutex_lock(&g_mu);
    if (g_attached) { pthread_mutex_unlock(&g_mu); return 1u; }
    for (int i = 0; i < AGM_ROWS; ++i)
        for (int k = 0; k < 4; ++k) g_rows[i][k] = -120.0f;
    for (int i = 0; i < FEED_MAX; ++i) {
        g_feeds[i].fd = -1;
        for (int k = 0; k < RING_MAX; ++k) g_feeds[i].ring[k].fd = -1;
    }
    // pkg/ui/linux does not yet expose a behind-chrome native wl_surface/xcb_window_t
    // getter (blood_mac_nswindow counterpart), so return 0 by default to let chrome draw
    // fallback monitors/meters instead of blank holes. Opt-in via ISOCAST_LINUX_SURFACE_HOST=1
    // enables the live AGM1 + memfd-unix worker and blood_linux_image upload path.
    const char *opt = getenv("ISOCAST_LINUX_SURFACE_HOST");
    if (!host || !opt || strcmp(opt, "1") != 0) {
        pthread_mutex_unlock(&g_mu);
        return 0u;
    }
    g_host = host;
    g_attached = true;
    g_running = true;
    if (pthread_create(&g_worker, NULL, surface_worker, NULL) != 0) {
        g_attached = false;
        g_running = false;
        g_host = 0;
        pthread_mutex_unlock(&g_mu);
        return 0u;
    }
    pthread_mutex_unlock(&g_mu);
    return 1u;
}

void ish_detach(void) {
    bool join = false;
    pthread_mutex_lock(&g_mu);
    if (g_running) { g_running = false; join = true; }
    pthread_mutex_unlock(&g_mu);
    if (join) pthread_join(g_worker, NULL);

    pthread_mutex_lock(&g_mu);
    for (int i = 0; i < FEED_MAX; ++i) {
        if (g_feeds[i].active) {
            feed_disconnect(&g_feeds[i]);
            free(g_feeds[i].rgba_tmp);
            memset(&g_feeds[i], 0, sizeof g_feeds[i]);
            g_feeds[i].fd = -1;
            for (int k = 0; k < RING_MAX; ++k) g_feeds[i].ring[k].fd = -1;
        }
    }
    if (blood_linux_image_release && g_host) {
        for (unsigned i = 0; i < SLOT_MAX; ++i) {
            if (g_slots[i].used) (void)blood_linux_image_release(g_host, IMG_BASE + g_slots[i].slot);
        }
    }
    memset(g_slots, 0, sizeof g_slots);
    g_meter_path[0] = '\0';
    ish_unmap_meters_locked();
    g_host = 0;
    g_attached = false;
    pthread_mutex_unlock(&g_mu);
}

uint32_t ish_meter_source(const uint8_t *name, size_t len) {
    pthread_mutex_lock(&g_mu);
    ish_unmap_meters_locked();
    g_synth = (len == 0);
    g_meter_path[0] = '\0';
    if (len == 0) { pthread_mutex_unlock(&g_mu); return 1u; }
    if (len >= sizeof g_meter_path || name[0] != '/' || memchr(name, 0, len)) {
        pthread_mutex_unlock(&g_mu);
        return 0u;
    }
    memcpy(g_meter_path, name, len);
    g_meter_path[len] = '\0';
    g_meter_check = ish_now() + 0.1;
    bool ok = ish_open_meters_locked();
    pthread_mutex_unlock(&g_mu);
    return ok ? 1u : 0u;
}

void ish_video(uint32_t slot, uint32_t picture) {
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_VIDEO);
    if (s) s->row = picture;
    pthread_mutex_unlock(&g_mu);
}

void ish_meter(uint32_t slot, uint32_t row, uint32_t look) {
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_METER);
    if (s) {
        s->row = row;
        s->muted = look & 1u;
        s->day = (look >> 1) & 1u;
    }
    pthread_mutex_unlock(&g_mu);
}

void ish_timer(uint32_t slot, uint32_t look, uint64_t base_ms, uint64_t since_ms) {
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_TIMER);
    if (s) s->day = (look >> 1) & 1u;
    g_timer_running = (look & 1u) != 0;
    g_timer_day = (look >> 1) & 1u;
    g_timer_base_ms = base_ms;
    g_timer_since_ms = since_ms;
    g_timer_shown = UINT64_MAX;
    (void)ish_wall_ms();
    pthread_mutex_unlock(&g_mu);
}

void ish_sync_begin(void) {
    pthread_mutex_lock(&g_mu);
    for (unsigned i = 0; i < SLOT_MAX; ++i) g_slots[i].seen = 0;
    pthread_mutex_unlock(&g_mu);
}

void ish_place(uint32_t slot, float x, float y, float w, float h, float radius, uint32_t visible) {
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_NONE);
    if (s) {
        s->seen = 1;
        s->x = x; s->y = y; s->w = w; s->h = h; s->radius = radius;
        s->visible = visible;
    }
    pthread_mutex_unlock(&g_mu);
}

void ish_sync_end(void) {
    pthread_mutex_lock(&g_mu);
    for (unsigned i = 0; i < SLOT_MAX; ++i) {
        if (g_slots[i].used && !g_slots[i].seen) g_slots[i].visible = 0;
    }
    pthread_mutex_unlock(&g_mu);
}

uint64_t ish_ticks(void) {
    return atomic_load(&g_ticks);
}

uint32_t ish_feed(uint32_t slot, const uint8_t *sock, size_t sock_len,
                  const uint8_t *req, size_t req_len) {
    if (!sock || !req || sock_len == 0 || req_len == 0 ||
        sock_len >= 1024 || req_len >= 1024 ||
        memchr(sock, 0, sock_len) || memchr(req, 0, req_len)) return 0u;
    pthread_mutex_lock(&g_mu);
    IshFeed *f = NULL, *empty = NULL;
    for (int i = 0; i < FEED_MAX; ++i) {
        if (g_feeds[i].active && g_feeds[i].slot == slot) { f = &g_feeds[i]; break; }
        if (!g_feeds[i].active && !empty) empty = &g_feeds[i];
    }
    if (f) {
        if (strlen(f->socket) == sock_len && memcmp(f->socket, sock, sock_len) == 0 &&
            strlen(f->request) == req_len && memcmp(f->request, req, req_len) == 0) {
            pthread_mutex_unlock(&g_mu);
            return 1u;
        }
        feed_disconnect(f);
    } else {
        f = empty;
        if (!f) { pthread_mutex_unlock(&g_mu); return 0u; }
        memset(f, 0, sizeof *f);
        f->fd = -1;
        for (int k = 0; k < RING_MAX; ++k) f->ring[k].fd = -1;
    }
    f->active = true;
    f->slot = slot;
    f->phase = PHASE_IDLE;
    memcpy(f->socket, sock, sock_len);
    f->socket[sock_len] = '\0';
    memcpy(f->request, req, req_len);
    f->request[req_len] = '\0';
    (void)slot_get_locked(slot, KIND_VIDEO);
    pthread_mutex_unlock(&g_mu);
    return 1u;
}

void ish_feed_close(uint32_t slot) {
    pthread_mutex_lock(&g_mu);
    for (int i = 0; i < FEED_MAX; ++i) {
        if (g_feeds[i].active && g_feeds[i].slot == slot) {
            feed_disconnect(&g_feeds[i]);
            free(g_feeds[i].rgba_tmp);
            memset(&g_feeds[i], 0, sizeof g_feeds[i]);
            g_feeds[i].fd = -1;
            for (int k = 0; k < RING_MAX; ++k) g_feeds[i].ring[k].fd = -1;
            break;
        }
    }
    pthread_mutex_unlock(&g_mu);
}

void ish_feed_cover(uint32_t slot, uint32_t on) {
    pthread_mutex_lock(&g_mu);
    for (int i = 0; i < FEED_MAX; ++i) {
        if (g_feeds[i].active && g_feeds[i].slot == slot) {
            if (on && !g_feeds[i].covered) feed_black(&g_feeds[i]);
            g_feeds[i].covered = on ? 1u : 0u;
            break;
        }
    }
    pthread_mutex_unlock(&g_mu);
}
