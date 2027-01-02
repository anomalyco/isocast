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
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

// Linux image-backed surface host for isocast-ui (X11 and Wayland):
// - AGM1 POSIX shared-memory seqlock reader (same-UID, mode 0600 verified)
// - memfd-unix shared_frames client (abstract Unix socket + SO_PEERCRED + SCM_RIGHTS + F_SEAL_SHRINK)
// - Thread-safe double-buffered RGBA staging: the worker thread never touches wgpu.
//   ish_linux_pump() uploads/releases external-slot images (UI_IMAGE_EXTERNAL | slot)
//   on the UI thread via pkg/ui/linux's blood_linux_image, and the worker wakes the
//   UI loop through blood_linux_wake_ui().
//
// pkg/ui/linux does not export a native wl_surface/xcb_window_t getter (the
// counterpart of blood_mac_nswindow), so ish_attach returns 2 (in-window image
// host, no behind-chrome hole punching) by default. Set ISOCAST_LINUX_SURFACE_HOST=0
// to disable it and exercise the portable RPC preview fallback.

extern uint64_t blood_linux_image(uint64_t host, uint64_t image, const uint8_t *rgba,
                                  uint64_t rgba_len, uint64_t w, uint64_t h) __attribute__((weak));
extern uint64_t blood_linux_image_release(uint64_t host, uint64_t image) __attribute__((weak));
extern void blood_linux_wake_ui(void) __attribute__((weak));
extern uint64_t blood_ui_now_ns(void) __attribute__((weak));

enum { ISH_TRACE_CAP = 8192, ISH_TRACE_VIDEO = 1, ISH_TRACE_METER = 2, ISH_TRACE_DROPPED = 3 };
typedef struct { uint64_t tag, t_ns; } IshTraceEv;
static _Atomic uint32_t g_trace_on = 0;
static IshTraceEv *g_trace_buf = NULL;
static uint32_t g_trace_head = 0, g_trace_len = 0, g_trace_dropped = 0;

static uint64_t ish_trace_now_ns(void) {
    if (blood_ui_now_ns) return blood_ui_now_ns();
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0u;
    return (uint64_t)ts.tv_sec * 1000000000uLL + (uint64_t)ts.tv_nsec;
}

// UI-thread only (called from ish_linux_pump); zero allocation or clock reads when off.
static inline void ish_trace_push(uint32_t kind, uint32_t slot) {
    if (__builtin_expect(!atomic_load_explicit(&g_trace_on, memory_order_relaxed), 1)) return;
    if (!g_trace_buf) return;
    if (g_trace_len >= ISH_TRACE_CAP) { g_trace_dropped++; return; }
    uint32_t at = (g_trace_head + g_trace_len) % ISH_TRACE_CAP;
    g_trace_buf[at] = (IshTraceEv){ ((uint64_t)(kind & 0xffu)) | ((uint64_t)slot << 8), ish_trace_now_ns() };
    g_trace_len++;
}

enum {
    SHM_MAGIC = 0x314d4853u,
    AGM_MAGIC = 0x314d4741u,
    SHM_HEAD = 64,
    AGM_ROW = 44,
    AGM_ROWS = 192,
    FEED_MAX = 3,
    RING_MAX = 8,
    SLOT_MAX = 64,
    SHARED_LINE_MAX = 4096,
    INBOX_CAP = 8192,
    OUTBOX_CAP = 4096,
    SIDE_MAX = 8192,
    PIXELS_MAX = 16777216,
    SHM_MAX_SIZE = 65536,
    RETIRE_MAX = 64,
    ATTACH_NONE = 0,
    ATTACH_IMAGES = 2,
    PUMP_VIDEO = 1,
    PUMP_METERS = 2,
    PUMP_METERS_LIVE = 4,
    SLOT_HAS_IMAGE = 1,
    SLOT_FAILED = 2,
    SLOT_ACTIVE = 4,
};

static const uint32_t UI_IMAGE_EXTERNAL = 0x80000000u;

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
    float cx, cy, cw, ch;
    uint32_t clipped;
    uint32_t clipped_out;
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
    uint32_t fail_count;
    bool is_bgra;
    bool cover_tags;
    bool saw_covered;
    bool drop_batch;
    uint64_t conn_id;
    uint64_t cover_epoch;
    uint64_t ring_gen;
    uint64_t seen_gen;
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
    // Double-buffered RGBA8 staging: worker writes `stage`, UI thread swaps into `upload`.
    uint8_t *stage;
    size_t stage_cap;
    size_t stage_len;
    uint32_t stage_w, stage_h;
    bool stage_ready;
    uint8_t *upload;
    size_t upload_cap;
    size_t upload_len;
    bool clear_pending;
    bool has_image;
    uint32_t shown_w, shown_h;
    uint64_t frames_rx;
    uint64_t frames_up;
} IshFeed;

static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static uint64_t g_host = 0;
static bool g_attached = false;
static bool g_running = false;
static int g_wake_fd = -1;
static pthread_t g_worker;
static _Atomic uint64_t g_ticks = 0;
static uint64_t g_next_conn = 1;
static bool g_video_dirty = false;
static uint32_t g_slot_covered[FEED_MAX];
static bool g_slot_clear[FEED_MAX];
// Feed fds closed from the UI thread are retired here so surface_worker never
// passes a closed or reused descriptor to poll().
static int g_retire_fds[RETIRE_MAX];
static size_t g_retire_len = 0;

static IshSlot g_slots[SLOT_MAX];
static IshFeed g_feeds[FEED_MAX];

static const uint8_t *g_shm = NULL;
static size_t g_shm_size = 0;
static char g_meter_path[64] = {0};
static double g_meter_check = 0.0;
static double g_meter_next = 0.0;
static uint64_t g_meter_seq = 0;
static bool g_meter_stopped = false;
static bool g_meters_live = false;
static bool g_meters_dirty = false;
static uint32_t g_meter_rows = 0;
static bool g_synth = false;
static float g_rows[AGM_ROWS][4];
static uint64_t g_clips[AGM_ROWS];
static double g_clip_until[AGM_ROWS];

static uint64_t slot_image_id(uint32_t slot) {
    return (uint64_t)(UI_IMAGE_EXTERNAL | slot);
}

static void wake_worker_locked(void) {
    if (g_wake_fd < 0) return;
    uint64_t one = 1u;
    ssize_t wr;
    do { wr = write(g_wake_fd, &one, sizeof one); } while (wr < 0 && errno == EINTR);
}

static void drain_worker_wake(int fd) {
    if (fd < 0) return;
    uint64_t v = 0;
    for (;;) {
        ssize_t rd = read(fd, &v, sizeof v);
        if (rd > 0) continue;
        if (rd < 0 && errno == EINTR) continue;
        break;
    }
}

static void wake_ui(void) {
    if (blood_linux_wake_ui) blood_linux_wake_ui();
}

static double ish_now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0.0;
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static IshSlot *slot_find_locked(uint32_t slot) {
    for (unsigned i = 0; i < SLOT_MAX; ++i) {
        if (g_slots[i].used && g_slots[i].slot == slot) return &g_slots[i];
    }
    return NULL;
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

static float clamp_meter_db(float db) {
    if (db < -60.0f) return -60.0f;
    if (db > 36.0f) return 36.0f;
    return db;
}

static void ish_unmap_meters_locked(void) {
    if (g_shm) munmap((void *)g_shm, g_shm_size);
    g_shm = NULL;
    g_shm_size = 0;
    g_meter_seq = 0;
    g_meter_stopped = false;
    g_meter_rows = 0;
    if (g_meters_live && !g_synth) {
        g_meters_live = false;
        g_meters_dirty = true;
    }
    memset(g_clips, 0, sizeof g_clips);
    memset(g_clip_until, 0, sizeof g_clip_until);
    for (int i = 0; i < AGM_ROWS; ++i)
        for (int k = 0; k < 4; ++k) g_rows[i][k] = -120.0f;
}

static bool ish_open_meters_locked(void) {
    int fd = shm_open(g_meter_path, O_RDONLY, 0);
    if (fd < 0) return errno == ENOENT;
    struct stat st;
    bool ok = (fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_uid == geteuid() &&
               (st.st_mode & 0777) == 0600 && st.st_size >= SHM_HEAD &&
               st.st_size <= SHM_MAX_SIZE);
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
        if (n > cap) return false;
        size_t padded = ((size_t)n + 7u) & ~(size_t)7u;
        if (SHM_HEAD + padded > g_shm_size) return false;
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

static bool ish_meter_active_locked(void) {
    return g_synth || (g_meter_path[0] != '\0' && strcmp(g_meter_path, "/none") != 0);
}

uint32_t ish_display_hz(void);

static bool ish_sample_meters_locked(double t) {
    if (!ish_meter_active_locked()) return false;
    if (t < g_meter_next) return false;
    uint32_t hz = ish_display_hz();
    g_meter_next = t + 1.0 / (double)(hz > 0u ? hz : 60u);
    bool changed = false;
    if (g_meter_path[0] && t >= g_meter_check) {
        g_meter_check = t + 0.5;
        uint64_t was = g_meter_seq;
        if (g_shm) {
            g_meter_seq = ish_meter_seq_locked();
            if (g_meter_seq == was) {
                bool had = g_meters_live;
                ish_unmap_meters_locked();
                if (had) changed = true;
            }
        }
        if (!g_shm && ish_open_meters_locked() && g_shm) {
            g_meter_seq = ish_meter_seq_locked();
            g_meter_stopped = (was > 0 && g_meter_seq == was);
        }
    }
    if (g_meter_stopped && g_shm) {
        if (ish_meter_seq_locked() == g_meter_seq) {
            if (g_meters_live) { g_meters_live = false; g_meters_dirty = true; return true; }
            return changed;
        }
        g_meter_stopped = false;
    }
    uint8_t buf[32 + AGM_ROW * AGM_ROWS];
    uint32_t len = 0;
    if (ish_read_agm_locked(buf, sizeof buf, &len) && len >= 32) {
        uint32_t magic, inputs, buses;
        memcpy(&magic, buf, 4);
        memcpy(&inputs, buf + 24, 4);
        memcpy(&buses, buf + 28, 4);
        if (magic != AGM_MAGIC || inputs > AGM_ROWS || buses > AGM_ROWS - inputs) return changed;
        size_t rows = (size_t)inputs + (size_t)buses;
        if (32u + rows * AGM_ROW > len) return changed;
        if (!g_meters_live || g_meter_rows != (uint32_t)rows) changed = true;
        g_meters_live = true;
        g_meter_rows = (uint32_t)rows;
        for (size_t i = 0; i < rows; ++i) {
            const uint8_t *r = buf + 32u + i * AGM_ROW;
            for (int k = 0; k < 4; ++k) {
                float next = ish_db(ish_f32(r + 4 * k));
                if (fabsf(clamp_meter_db(next) - clamp_meter_db(g_rows[i][k])) >= 0.25f) changed = true;
                g_rows[i][k] = next;
            }
            uint64_t clips;
            memcpy(&clips, r + 36, 8);
            if (clips > g_clips[i]) { g_clip_until[i] = t + 1.5; changed = true; }
            g_clips[i] = clips;
        }
        if (changed) g_meters_dirty = true;
        return changed;
    }
    if (!g_synth) {
        if (g_meters_live) { g_meters_live = false; g_meters_dirty = true; changed = true; }
        return changed;
    }
    static const float base[8] = { -16, -24, -30, -11, -20, -26, -18, -22 };
    g_meters_live = true;
    g_meter_rows = 8;
    for (int i = 0; i < 8; ++i) {
        float rms = base[i] + 3.0f * sinf((float)t * 1.3f + (float)i) + 2.0f * sinf((float)t * 3.7f + 2.0f * (float)i);
        float peak = rms + 6.0f + 2.0f * fabsf(sinf((float)t * 5.1f + (float)i));
        g_rows[i][0] = peak;
        g_rows[i][1] = peak - 1.0f;
        g_rows[i][2] = rms;
        g_rows[i][3] = rms - 0.8f;
    }
    g_meters_dirty = true;
    return true;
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

static void feed_wipe_stage_locked(IshFeed *f) {
    if (f->stage && f->stage_cap > 0) memset(f->stage, 0, f->stage_cap);
    f->stage_len = 0;
    f->stage_w = 0;
    f->stage_h = 0;
    f->stage_ready = false;
}

static void feed_wipe_upload_locked(IshFeed *f) {
    if (f->upload && f->upload_cap > 0) memset(f->upload, 0, f->upload_cap);
    f->upload_len = 0;
}

static void drain_retired_fds_locked(void) {
    for (size_t i = 0; i < g_retire_len; ++i) {
        if (g_retire_fds[i] >= 0) close(g_retire_fds[i]);
    }
    g_retire_len = 0;
}

static void retire_fd_locked(int fd, bool defer_close) {
    if (fd < 0) return;
    if (defer_close && g_running && g_retire_len < RETIRE_MAX) {
        g_retire_fds[g_retire_len++] = fd;
        wake_worker_locked();
        return;
    }
    close(fd);
}

// Mark the slot's GPU texture for release on the UI thread; never call wgpu
// from the worker thread. Always bump cover_epoch so an in-flight first or
// post-clear upload in ish_linux_pump is undone instead of becoming visible.
static bool feed_mark_clear_locked(IshFeed *f) {
    f->cover_epoch++;
    bool was = f->stage_ready || f->has_image || !f->clear_pending;
    feed_wipe_stage_locked(f);
    if (f->has_image) {
        f->clear_pending = true;
        f->has_image = false;
        f->shown_w = 0;
        f->shown_h = 0;
        if (f->slot >= 1u && f->slot <= FEED_MAX) g_slot_clear[f->slot - 1u] = true;
        return true;
    }
    return was && f->clear_pending;
}

// UI-thread only: release the slot's GPU texture immediately.
static void release_slot_image_main(uint32_t slot) {
    if (g_host && blood_linux_image_release && slot >= 1u && slot <= FEED_MAX) {
        (void)blood_linux_image_release(g_host, slot_image_id(slot));
    }
}

static void feed_disconnect_locked(IshFeed *f, bool defer_close) {
    (void)feed_mark_clear_locked(f);
    if (f->fd >= 0) { retire_fd_locked(f->fd, defer_close); f->fd = -1; }
    f->in_len = 0;
    f->out_len = 0;
    f->seen_gen = 0;
    f->cover_tags = false;
    f->saw_covered = false;
    f->drop_batch = false;
    f->conn_id = ++g_next_conn;
    feed_drop_ring(f);
}

static void feed_fail_locked(IshFeed *f) {
    feed_disconnect_locked(f, false);
    f->phase = PHASE_BACKOFF;
    if (f->fail_count < UINT32_MAX) f->fail_count++;
    f->backoff_ms = f->backoff_ms == 0 ? 100u : (f->backoff_ms * 2u > 2000u ? 2000u : f->backoff_ms * 2u);
    f->retry_at = ish_now() + (double)f->backoff_ms / 1000.0;
    g_video_dirty = true;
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
        feed_fail_locked(f);
        return;
    }
    if (at > 0 && f->fd >= 0) {
        memmove(f->out, f->out + at, f->out_len - at);
        f->out_len -= at;
    }
}

static const char *find_json_val(const char *s, size_t n, const char *key) {
    char pat[64];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return NULL;
    const char *cur = s, *end = s + n;
    while (cur < end) {
        const char *hit = memmem(cur, (size_t)(end - cur), pat, (size_t)pl);
        if (!hit) return NULL;
        const char *q = hit + pl;
        while (q < end && (*q == ' ' || *q == '\t')) ++q;
        if (q < end && *q == ':') {
            ++q;
            while (q < end && (*q == ' ' || *q == '\t')) ++q;
            return q < end ? q : NULL;
        }
        cur = hit + pl;
    }
    return NULL;
}

static bool parse_json_str(const char *s, size_t n, const char *key, char *out, size_t cap) {
    const char *q = find_json_val(s, n, key), *end = s + n;
    if (!q || *q != '"') return false;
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
    const char *q = find_json_val(s, n, key), *end = s + n;
    if (!q || *q < '0' || *q > '9') return false;
    uint64_t v = 0;
    while (q < end && *q >= '0' && *q <= '9') {
        if (v > (UINT64_MAX - 9u) / 10u) return false;
        v = v * 10u + (uint64_t)(*q - '0');
        ++q;
    }
    *out = v;
    return true;
}

static bool parse_json_bool(const char *s, size_t n, const char *key, bool *out) {
    const char *q = find_json_val(s, n, key), *end = s + n;
    if (!q) return false;
    if ((size_t)(end - q) >= 4 && memcmp(q, "true", 4) == 0) { *out = true; return true; }
    if ((size_t)(end - q) >= 5 && memcmp(q, "false", 5) == 0) { *out = false; return true; }
    return false;
}

static bool has_json_error(const char *s, size_t n) {
    const char *q = find_json_val(s, n, "error"), *end = s + n;
    if (!q) return false;
    return !((size_t)(end - q) >= 4 && memcmp(q, "null", 4) == 0);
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
        if ((uint64_t)r->w * (uint64_t)r->h > PIXELS_MAX) goto reject;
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

static void copy_opaque_rgba(uint8_t *restrict dst, const uint8_t *restrict src, size_t pixels, bool is_bgra) {
    if (is_bgra) {
        for (size_t i = 0; i < pixels; ++i) {
            uint32_t px;
            memcpy(&px, src + i * 4u, 4u);
            uint32_t rgba = (px & 0x0000ff00u) | ((px & 0x000000ffu) << 16) |
                            ((px & 0x00ff0000u) >> 16) | 0xff000000u;
            memcpy(dst + i * 4u, &rgba, 4u);
        }
    } else {
        for (size_t i = 0; i < pixels; ++i) {
            uint32_t px;
            memcpy(&px, src + i * 4u, 4u);
            px |= 0xff000000u;
            memcpy(dst + i * 4u, &px, 4u);
        }
    }
}

static bool feed_handle_line(IshFeed *f, const char *line, size_t len, bool *dropped_frame) {
    if (f->phase == PHASE_REPLY) {
        if (has_json_error(line, len)) { feed_fail_locked(f); return true; }
        char svc[256] = {0}, fmt[64] = {0};
        if (!parse_json_str(line, len, "service", svc, sizeof svc) || svc[0] != '@') {
            feed_fail_locked(f);
            return true;
        }
        (void)parse_json_str(line, len, "format", fmt, sizeof fmt);
        bool tags = false;
        (void)parse_json_bool(line, len, "cover_tags", &tags);
        snprintf(f->service, sizeof f->service, "%s", svc);
        f->is_bgra = (strcmp(fmt, "rgba8unorm") != 0);
        f->cover_tags = tags;
        f->phase = PHASE_STREAM;
        return false;
    }
    if (find_json_val(line, len, "end")) { feed_fail_locked(f); return true; }
    if (find_json_val(line, len, "ring")) {
        char tok_hex[64] = {0};
        uint64_t gen = 0, slots = 0;
        uint8_t tok[16];
        if (!parse_json_str(line, len, "token", tok_hex, sizeof tok_hex) ||
            !decode_hex16(tok_hex, tok) ||
            !parse_json_u64(line, len, "generation", &gen) ||
            !parse_json_u64(line, len, "slots", &slots) || !slots || slots > RING_MAX) {
            feed_fail_locked(f);
            return true;
        }
        if (gen <= f->seen_gen) return false;
        f->seen_gen = gen;
        // The UI may cover, close or replace this feed during the handshake.
        // Track conn_id so a close+reopen cannot accept a stale ring.
        uint64_t saved_conn = f->conn_id;
        char service[sizeof f->service];
        memcpy(service, f->service, sizeof service);
        RingSlot ring[RING_MAX];
        for (unsigned i = 0; i < RING_MAX; ++i) ring[i] = (RingSlot){ .fd = -1 };
        pthread_mutex_unlock(&g_mu);
        bool ok = fetch_memfd_ring(service, tok, (uint32_t)slots, ring);
        pthread_mutex_lock(&g_mu);
        if (!g_running || !f->active || f->fd < 0 || f->conn_id != saved_conn) {
            if (ok) drop_slots(ring);
            return false;
        }
        if (!ok) { feed_fail_locked(f); return true; }
        feed_drop_ring(f);
        memcpy(f->ring, ring, sizeof ring);
        f->ring_gen = gen;
        f->ring_slots = (uint32_t)slots;
        return false;
    }
    if (find_json_val(line, len, "frame")) {
        uint64_t gen = 0, slot_idx = 0;
        if (!parse_json_u64(line, len, "generation", &gen) ||
            !parse_json_u64(line, len, "slot", &slot_idx)) return false;
        bool frame_cov = false;
        bool has_cov = parse_json_bool(line, len, "covered", &frame_cov);
        if (has_cov && frame_cov) {
            f->saw_covered = true;
            f->drop_batch = false;
        }
        bool wake = false;
        bool valid_slot = gen == f->ring_gen && slot_idx < f->ring_slots && f->ring[slot_idx].map != NULL;
        // Program (1) and extra canvas (3) never show a frame while covered,
        // nor if the engine tags the frame covered before the control socket arrives.
        bool preview_stale = f->slot == 2u && g_slot_covered[0] != 0u && has_cov && !frame_cov;
        bool hide = f->covered != 0u || (has_cov && frame_cov && f->slot != 2u) || preview_stale;
        if (hide) {
            wake = feed_mark_clear_locked(f);
            if (valid_slot) { f->backoff_ms = 0; f->fail_count = 0; }
        } else if (f->drop_batch) {
            if (dropped_frame) *dropped_frame = true;
            if (valid_slot) { f->backoff_ms = 0; f->fail_count = 0; }
        } else if (valid_slot) {
            RingSlot *rs = &f->ring[slot_idx];
            size_t need = rs->len;
            if (need > f->stage_cap) {
                uint8_t *nb = realloc(f->stage, need);
                if (nb) { f->stage = nb; f->stage_cap = need; }
            }
            if (f->stage && f->stage_cap >= need) {
                copy_opaque_rgba(f->stage, rs->map, (size_t)rs->w * (size_t)rs->h, f->is_bgra);
                f->stage_len = need;
                f->stage_w = rs->w;
                f->stage_h = rs->h;
                f->stage_ready = true;
                f->clear_pending = false;
                if (f->slot >= 1u && f->slot <= FEED_MAX) g_slot_clear[f->slot - 1u] = false;
                f->backoff_ms = 0;
                f->fail_count = 0;
                f->frames_rx++;
                wake = true;
            }
        }
        char rel[96];
        int rn = snprintf(rel, sizeof rel, "{\"release\":{\"generation\":%llu,\"slot\":%llu}}\n",
                          (unsigned long long)gen, (unsigned long long)slot_idx);
        if (rn > 0) feed_queue(f, rel, (size_t)rn);
        return wake;
    }
    return false;
}

static bool feed_connect(IshFeed *f) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    if (!f->socket[0] || strlen(f->socket) >= sizeof addr.sun_path) { feed_fail_locked(f); return true; }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) { feed_fail_locked(f); return true; }
    addr.sun_family = AF_UNIX;
    strcpy(addr.sun_path, f->socket);
    if (connect(fd, (const struct sockaddr *)&addr, sizeof addr) != 0 || !same_user(fd)) {
        close(fd);
        feed_fail_locked(f);
        return true;
    }
    f->fd = fd;
    f->conn_id = ++g_next_conn;
    f->phase = PHASE_REPLY;
    f->seen_gen = 0;
    feed_queue(f, f->request, strlen(f->request));
    feed_flush(f);
    return false;
}

static bool feed_poll_io(IshFeed *f, double now) {
    if (!f->active) return false;
    if (f->phase == PHASE_BACKOFF) {
        if (now >= f->retry_at) return feed_connect(f);
        return false;
    }
    if (f->fd < 0) return feed_connect(f);
    bool wake = false;
    bool dropped_frame = false;
    uint64_t saved_conn = f->conn_id;
    // After a fast Cover on->off with no covered frame observed yet, keep
    // f->drop_batch armed until at least one frame (and the rest of its readable
    // batch) has been discarded, so an in-transit pre-Cover frame cannot flash.
    for (int reads = 0; reads < 8 && f->fd >= 0; ++reads) {
        ssize_t n = recv(f->fd, f->in + f->in_len, INBOX_CAP - f->in_len, MSG_DONTWAIT);
        if (n == 0) { feed_fail_locked(f); return true; }
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            feed_fail_locked(f);
            return true;
        }
        f->in_len += (size_t)n;
        size_t at = 0;
        for (;;) {
            uint8_t *nl = memchr(f->in + at, '\n', f->in_len - at);
            if (!nl) break;
            size_t llen = (size_t)(nl - (f->in + at));
            if (llen > SHARED_LINE_MAX) { feed_fail_locked(f); return true; }
            if (feed_handle_line(f, (const char *)(f->in + at), llen, &dropped_frame)) wake = true;
            if (!g_running || !f->active || f->fd < 0 || f->conn_id != saved_conn) return wake;
            at += llen + 1u;
        }
        memmove(f->in, f->in + at, f->in_len - at);
        f->in_len -= at;
        if (f->in_len > SHARED_LINE_MAX) { feed_fail_locked(f); return true; }
    }
    if (dropped_frame && f->conn_id == saved_conn) f->drop_batch = false;
    if (f->fd >= 0 && f->out_len > 0) feed_flush(f);
    return wake;
}

static void *surface_worker(void *arg) {
    (void)arg;
    for (;;) {
        struct pollfd pfds[FEED_MAX + 1];
        nfds_t nf = 0;
        int timeout_ms = -1;
        bool need_wake = false;
        int wfd = -1;
        pthread_mutex_lock(&g_mu);
        drain_retired_fds_locked();
        if (!g_running) { pthread_mutex_unlock(&g_mu); break; }
        wfd = g_wake_fd;
        if (wfd >= 0) {
            pfds[nf].fd = wfd;
            pfds[nf].events = POLLIN;
            pfds[nf].revents = 0;
            nf++;
        }
        double now = ish_now();
        if (ish_sample_meters_locked(now)) need_wake = true;
        if (ish_meter_active_locked()) {
            double rem = (g_meter_next - now) * 1000.0;
            int ms = rem <= 1.0 ? 1 : (rem > 500.0 ? 500 : (int)ceil(rem));
            if (timeout_ms < 0 || ms < timeout_ms) timeout_ms = ms;
        }
        for (int i = 0; g_running && i < FEED_MAX; ++i) {
            if (feed_poll_io(&g_feeds[i], now)) need_wake = true;
            if (!g_feeds[i].active) continue;
            if (g_feeds[i].fd >= 0) {
                pfds[nf].fd = g_feeds[i].fd;
                pfds[nf].events = POLLIN | (g_feeds[i].out_len > 0 ? POLLOUT : 0);
                pfds[nf].revents = 0;
                nf++;
            } else if (g_feeds[i].phase == PHASE_BACKOFF) {
                double rem = (g_feeds[i].retry_at - now) * 1000.0;
                int ms = rem <= 1.0 ? 1 : (rem > 2000.0 ? 2000 : (int)ceil(rem));
                if (timeout_ms < 0 || ms < timeout_ms) timeout_ms = ms;
            }
        }
        atomic_fetch_add(&g_ticks, 1);
        pthread_mutex_unlock(&g_mu);
        if (need_wake) wake_ui();
        if (nf > 0) {
            int rc = poll(pfds, nf, timeout_ms);
            if (rc > 0 && wfd >= 0 && (pfds[0].revents & POLLIN)) drain_worker_wake(wfd);
        } else {
            usleep(33000);
        }
    }
    return NULL;
}

static void feed_free_locked(IshFeed *f, bool defer_close) {
    feed_disconnect_locked(f, defer_close);
    feed_wipe_upload_locked(f);
    free(f->stage);
    free(f->upload);
    memset(f, 0, sizeof *f);
    f->fd = -1;
    for (int k = 0; k < RING_MAX; ++k) f->ring[k].fd = -1;
}

// --- Exports for isocast_ui.MacSurfaces (Linux native implementation). ---

uint32_t ish_attach(uint64_t host, const uint8_t *fonts, size_t fonts_len) {
    (void)fonts;
    (void)fonts_len;
    pthread_mutex_lock(&g_mu);
    if (g_attached) { pthread_mutex_unlock(&g_mu); return ATTACH_IMAGES; }
    for (int i = 0; i < AGM_ROWS; ++i)
        for (int k = 0; k < 4; ++k) g_rows[i][k] = -120.0f;
    for (int i = 0; i < FEED_MAX; ++i) {
        memset(&g_feeds[i], 0, sizeof g_feeds[i]);
        g_feeds[i].fd = -1;
        for (int k = 0; k < RING_MAX; ++k) g_feeds[i].ring[k].fd = -1;
        g_slot_covered[i] = 0;
        g_slot_clear[i] = false;
    }
    const char *opt = getenv("ISOCAST_LINUX_SURFACE_HOST");
    if (!host || !blood_linux_image || !blood_linux_image_release || (opt && strcmp(opt, "0") == 0)) {
        pthread_mutex_unlock(&g_mu);
        return ATTACH_NONE;
    }
    g_wake_fd = eventfd(0u, EFD_NONBLOCK | EFD_CLOEXEC);
    if (g_wake_fd < 0) {
        pthread_mutex_unlock(&g_mu);
        return ATTACH_NONE;
    }
    g_retire_len = 0;
    g_host = host;
    g_attached = true;
    g_running = true;
    g_video_dirty = false;
    g_meters_dirty = false;
    g_meters_live = false;
    g_meter_rows = 0;
    if (pthread_create(&g_worker, NULL, surface_worker, NULL) != 0) {
        if (g_wake_fd >= 0) { close(g_wake_fd); g_wake_fd = -1; }
        g_attached = false;
        g_running = false;
        g_host = 0;
        pthread_mutex_unlock(&g_mu);
        return ATTACH_NONE;
    }
    pthread_mutex_unlock(&g_mu);
    return ATTACH_IMAGES;
}

void ish_detach(void) {
    bool join = false;
    pthread_mutex_lock(&g_mu);
    if (g_running) {
        g_running = false;
        join = true;
        wake_worker_locked();
    }
    pthread_mutex_unlock(&g_mu);
    if (join) pthread_join(g_worker, NULL);
    atomic_store_explicit(&g_trace_on, 0u, memory_order_release);
    free(g_trace_buf);
    g_trace_buf = NULL;
    g_trace_head = g_trace_len = g_trace_dropped = 0;

    pthread_mutex_lock(&g_mu);
    for (int i = 0; i < FEED_MAX; ++i) {
        if (g_feeds[i].active) feed_free_locked(&g_feeds[i], false);
        g_slot_covered[i] = 0;
        g_slot_clear[i] = false;
    }
    drain_retired_fds_locked();
    for (uint32_t s = 1; s <= FEED_MAX; ++s) release_slot_image_main(s);
    memset(g_slots, 0, sizeof g_slots);
    g_meter_path[0] = '\0';
    g_synth = false;
    ish_unmap_meters_locked();
    if (g_wake_fd >= 0) { close(g_wake_fd); g_wake_fd = -1; }
    g_host = 0;
    g_attached = false;
    g_video_dirty = false;
    g_meters_dirty = false;
    pthread_mutex_unlock(&g_mu);
}

uint32_t ish_meter_source(const uint8_t *name, size_t len) {
    pthread_mutex_lock(&g_mu);
    g_synth = (len == 0);
    g_meter_path[0] = '\0';
    ish_unmap_meters_locked();
    g_meter_next = 0.0;
    if (len == 0) {
        wake_worker_locked();
        pthread_mutex_unlock(&g_mu);
        return 1u;
    }
    if (!name || len < 2 || len >= sizeof g_meter_path || name[0] != '/' ||
        memchr(name, 0, len) || memchr(name + 1, '/', len - 1)) {
        pthread_mutex_unlock(&g_mu);
        return 0u;
    }
    memcpy(g_meter_path, name, len);
    g_meter_path[len] = '\0';
    g_meter_check = ish_now() + 0.1;
    bool ok = strcmp(g_meter_path, "/none") == 0 ? true : ish_open_meters_locked();
    wake_worker_locked();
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
    (void)base_ms;
    (void)since_ms;
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_TIMER);
    if (s) s->day = (look >> 1) & 1u;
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
        s->clipped = 0;
        s->clipped_out = 0;
    }
    pthread_mutex_unlock(&g_mu);
}

void ish_clip(uint32_t slot, float x, float y, float w, float h, uint32_t on) {
    pthread_mutex_lock(&g_mu);
    IshSlot *s = slot_get_locked(slot, KIND_NONE);
    if (s) {
        if (!on) {
            s->clipped = 0;
            s->clipped_out = 0;
        } else if (!(w > 0.0f && h > 0.0f && x == x && y == y && w <= 16384.0f && h <= 16384.0f && x > -32768.0f && x < 32768.0f && y > -32768.0f && y < 32768.0f)) {
            s->visible = 0;
            s->clipped = 1;
            s->clipped_out = 1;
        } else {
            s->cx = x; s->cy = y; s->cw = w; s->ch = h;
            s->clipped = 1;
            if (s->w > 0.0f && s->h > 0.0f) {
                float ix0 = s->x > x ? s->x : x;
                float iy0 = s->y > y ? s->y : y;
                float ix1 = (s->x + s->w) < (x + w) ? (s->x + s->w) : (x + w);
                float iy1 = (s->y + s->h) < (y + h) ? (s->y + s->h) : (y + h);
                if (!(ix1 > ix0 && iy1 > iy0)) {
                    s->visible = 0;
                    s->clipped_out = 1;
                } else {
                    s->clipped_out = 0;
                }
            } else {
                s->clipped_out = 0;
            }
        }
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

void ish_trace_enable(uint32_t on) {
    if (on) {
        if (!g_trace_buf) g_trace_buf = calloc(ISH_TRACE_CAP, sizeof(IshTraceEv));
        g_trace_head = g_trace_len = g_trace_dropped = 0;
        atomic_store_explicit(&g_trace_on, g_trace_buf ? 1u : 0u, memory_order_release);
    } else {
        atomic_store_explicit(&g_trace_on, 0u, memory_order_release);
        free(g_trace_buf);
        g_trace_buf = NULL;
        g_trace_head = g_trace_len = g_trace_dropped = 0;
    }
}

uint32_t ish_trace_drain(uint64_t *out, size_t out_len) {
    if (!out || out_len < 2u || !g_trace_buf) return 0u;
    size_t cap = out_len / 2u;
    uint32_t n = 0u;
    while (n < cap && g_trace_len > 0u) {
        IshTraceEv ev = g_trace_buf[g_trace_head];
        g_trace_head = (g_trace_head + 1u) % ISH_TRACE_CAP;
        g_trace_len--;
        out[n * 2u] = ev.tag;
        out[n * 2u + 1u] = ev.t_ns;
        n++;
    }
    if (n < cap && g_trace_dropped > 0u) {
        out[n * 2u] = (uint64_t)ISH_TRACE_DROPPED | ((uint64_t)g_trace_dropped << 8);
        out[n * 2u + 1u] = ish_trace_now_ns();
        g_trace_dropped = 0u;
        n++;
    }
    return n;
}

uint32_t ish_display_hz(void) {
    return 60u;
}

uint32_t ish_feed(uint32_t slot, const uint8_t *sock, size_t sock_len,
                  const uint8_t *req, size_t req_len) {
    if (slot < 1u || slot > FEED_MAX || !sock || !req || sock_len == 0 || req_len == 0 ||
        sock_len >= 1024 || req_len >= 1024 ||
        memchr(sock, 0, sock_len) || memchr(req, 0, req_len)) return 0u;
    bool release_now = false;
    pthread_mutex_lock(&g_mu);
    if (!g_attached) { pthread_mutex_unlock(&g_mu); return 0u; }
    IshFeed *f = &g_feeds[slot - 1u];
    if (f->active) {
        if (strlen(f->socket) == sock_len && memcmp(f->socket, sock, sock_len) == 0 &&
            strlen(f->request) == req_len && memcmp(f->request, req, req_len) == 0) {
            pthread_mutex_unlock(&g_mu);
            return 1u;
        }
        release_now = f->has_image || f->clear_pending;
        feed_disconnect_locked(f, true);
        feed_wipe_upload_locked(f);
        f->clear_pending = false;
        g_slot_clear[slot - 1u] = false;
    } else {
        memset(f, 0, sizeof *f);
        f->fd = -1;
        for (int k = 0; k < RING_MAX; ++k) f->ring[k].fd = -1;
    }
    f->active = true;
    f->slot = slot;
    f->covered = g_slot_covered[slot - 1u];
    f->phase = PHASE_IDLE;
    f->backoff_ms = 0;
    f->fail_count = 0;
    f->conn_id = ++g_next_conn;
    memcpy(f->socket, sock, sock_len);
    f->socket[sock_len] = '\0';
    memcpy(f->request, req, req_len);
    f->request[req_len] = '\0';
    (void)slot_get_locked(slot, KIND_VIDEO);
    if (release_now) g_video_dirty = true;
    wake_worker_locked();
    pthread_mutex_unlock(&g_mu);
    if (release_now) release_slot_image_main(slot);
    return 1u;
}

void ish_feed_close(uint32_t slot) {
    if (slot < 1u || slot > FEED_MAX) return;
    bool release_now = false;
    pthread_mutex_lock(&g_mu);
    IshFeed *f = &g_feeds[slot - 1u];
    if (f->active) {
        release_now = f->has_image || f->clear_pending || g_slot_clear[slot - 1u];
        feed_free_locked(f, true);
        g_slot_clear[slot - 1u] = false;
        if (release_now) g_video_dirty = true;
        wake_worker_locked();
    } else if (g_slot_clear[slot - 1u]) {
        g_slot_clear[slot - 1u] = false;
        release_now = true;
        g_video_dirty = true;
    }
    pthread_mutex_unlock(&g_mu);
    if (release_now) release_slot_image_main(slot);
}

void ish_feed_cover(uint32_t slot, uint32_t on) {
    if (slot < 1u || slot > FEED_MAX) return;
    uint32_t want = on ? 1u : 0u;
    bool release_now = false;
    pthread_mutex_lock(&g_mu);
    uint32_t prev = g_slot_covered[slot - 1u];
    g_slot_covered[slot - 1u] = want;
    IshFeed *f = &g_feeds[slot - 1u];
    if (want) {
        if (prev == 0u || (f->active && (f->covered == 0u || f->stage_ready || f->has_image)) || g_slot_clear[slot - 1u]) {
            release_now = true;
            g_video_dirty = true;
        }
        g_slot_clear[slot - 1u] = false;
        if (f->active && (f->covered == 0u || f->stage_ready || f->has_image)) {
            if (!f->covered) f->saw_covered = false;
            f->covered = 1u;
            f->cover_epoch++;
            f->drop_batch = false;
            feed_wipe_stage_locked(f);
            feed_wipe_upload_locked(f);
            f->clear_pending = false;
            f->has_image = false;
            f->shown_w = 0;
            f->shown_h = 0;
            wake_worker_locked();
        }
        if (slot == 1u && prev == 0u) { g_meter_next = 0.0; wake_worker_locked(); }
        if (slot == 1u && prev == 0u && g_feeds[1].active) {
            // Drop any pre-Cover preview frame until the engine sends a post-Cover one.
            g_feeds[1].saw_covered = false;
            if (feed_mark_clear_locked(&g_feeds[1])) g_video_dirty = true;
        }
    } else if (f->active && f->covered != 0u) {
        f->covered = 0u;
        f->cover_epoch++;
        // If Cover lifted before a tagged covered frame was seen, drop any
        // already-queued unread batch so pre-Cover frames cannot flash back.
        f->drop_batch = !f->saw_covered;
        f->saw_covered = false;
        wake_worker_locked();
    }
    pthread_mutex_unlock(&g_mu);
    if (release_now) release_slot_image_main(slot);
}

// UI-thread only: uploads staged RGBA frames, releases cleared/covered textures,
// and fills `out` (4 u32s per slot: flags, width, height, frames_uploaded).
// Returns a bitmask of PUMP_VIDEO | PUMP_METERS | PUMP_METERS_LIVE.
uint32_t ish_linux_pump(uint32_t *out, size_t out_len) {
    uint32_t ret = 0u;
    for (uint32_t i = 0; i < FEED_MAX; ++i) {
        uint32_t slot = i + 1u;
        bool do_release = false;
        bool do_upload = false;
        uint8_t *buf = NULL;
        size_t len = 0;
        uint32_t w = 0, h = 0;
        uint64_t epoch = 0, conn = 0;
        uint64_t host = 0;

        pthread_mutex_lock(&g_mu);
        host = g_host;
        IshFeed *f = &g_feeds[i];
        if (!g_attached || !host) {
            pthread_mutex_unlock(&g_mu);
            break;
        }
        IshSlot *sl = slot_find_locked(slot);
        bool clipped_out = sl != NULL && sl->clipped != 0u && sl->clipped_out != 0u;
        if (g_slot_clear[i] || (f->active && (f->clear_pending || f->covered || clipped_out))) {
            if (g_slot_clear[i] || (f->active && (f->clear_pending || f->has_image))) do_release = true;
            g_slot_clear[i] = false;
            if (f->active) {
                f->clear_pending = false;
                f->has_image = false;
                f->shown_w = 0;
                f->shown_h = 0;
                if (f->covered) feed_wipe_stage_locked(f);
            }
        } else if (f->active && !clipped_out && f->stage_ready && f->stage && f->stage_w > 0 && f->stage_h > 0) {
            uint8_t *tmp = f->upload;
            size_t tmp_cap = f->upload_cap;
            size_t tmp_len = f->upload_len;
            f->upload = f->stage;
            f->upload_cap = f->stage_cap;
            f->upload_len = f->stage_len;
            f->stage = tmp;
            f->stage_cap = tmp_cap;
            f->stage_len = tmp_len;
            w = f->stage_w;
            h = f->stage_h;
            len = f->upload_len;
            buf = f->upload;
            f->stage_w = 0;
            f->stage_h = 0;
            f->stage_ready = false;
            epoch = f->cover_epoch;
            conn = f->conn_id;
            do_upload = true;
        }
        pthread_mutex_unlock(&g_mu);

        if (do_release) {
            release_slot_image_main(slot);
            ret |= PUMP_VIDEO;
        } else if (do_upload && blood_linux_image) {
            bool ok = blood_linux_image(host, slot_image_id(slot), buf, (uint64_t)len, w, h) != 0u;
            bool undo = false;
            pthread_mutex_lock(&g_mu);
            if (f->active && !f->covered && f->cover_epoch == epoch && f->conn_id == conn && !f->clear_pending) {
                if (ok) {
                    f->has_image = true;
                    f->shown_w = w;
                    f->shown_h = h;
                    f->frames_up++;
                    ret |= PUMP_VIDEO;
                    ish_trace_push(ISH_TRACE_VIDEO, slot);
                }
            } else if (ok) {
                undo = true;
            }
            pthread_mutex_unlock(&g_mu);
            if (undo) {
                release_slot_image_main(slot);
                ret |= PUMP_VIDEO;
            }
        }

        if (out && out_len >= (size_t)(i + 1u) * 4u) {
            pthread_mutex_lock(&g_mu);
            uint32_t flags = 0u;
            if (f->active) flags |= SLOT_ACTIVE;
            IshSlot *sl = slot_find_locked(slot);
            bool clipped_out = sl != NULL && sl->clipped != 0u && sl->clipped_out != 0u;
            if (f->active && f->has_image && !f->covered && !clipped_out) flags |= SLOT_HAS_IMAGE;
            if (f->active && f->fail_count >= 2u && !f->has_image && !clipped_out) flags |= SLOT_FAILED;
            out[i * 4u + 0u] = flags;
            out[i * 4u + 1u] = (flags & SLOT_HAS_IMAGE) ? f->shown_w : 0u;
            out[i * 4u + 2u] = (flags & SLOT_HAS_IMAGE) ? f->shown_h : 0u;
            out[i * 4u + 3u] = (uint32_t)(f->frames_up & 0xffffffffu);
            pthread_mutex_unlock(&g_mu);
        }
    }

    pthread_mutex_lock(&g_mu);
    if (g_video_dirty) { ret |= PUMP_VIDEO; g_video_dirty = false; }
    if (g_meters_dirty) {
        ret |= PUMP_METERS;
        g_meters_dirty = false;
        if (g_meters_live) ish_trace_push(ISH_TRACE_METER, 0u);
    }
    if (g_meters_live) ret |= PUMP_METERS_LIVE;
    pthread_mutex_unlock(&g_mu);
    return ret;
}

// Copies [peak_l, peak_r, rms_l, rms_r] in dBFS for AGM1 `row`. Returns 1 when live.
uint32_t ish_linux_meter_read(uint32_t row, float *out, size_t out_len) {
    if (!out || out_len < 4u) return 0u;
    pthread_mutex_lock(&g_mu);
    if (!g_meters_live || row >= g_meter_rows || row >= AGM_ROWS) {
        pthread_mutex_unlock(&g_mu);
        return 0u;
    }
    memcpy(out, g_rows[row], 4u * sizeof(float));
    pthread_mutex_unlock(&g_mu);
    return 1u;
}
