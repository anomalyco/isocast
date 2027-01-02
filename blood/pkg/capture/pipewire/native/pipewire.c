#define _GNU_SOURCE
#include "../../../frame/dmabuf/include/blood_dmabuf.h"
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>

#define PW_API(F) \
    F(init) F(thread_loop_new) F(thread_loop_destroy) F(thread_loop_get_loop) \
    F(thread_loop_start) F(thread_loop_stop) F(thread_loop_lock) F(thread_loop_unlock) \
    F(thread_loop_get_time) F(thread_loop_timed_wait_full) F(thread_loop_signal) \
    F(context_new) F(context_destroy) F(context_connect) F(context_connect_fd) \
    F(core_disconnect) F(proxy_destroy) F(properties_new) F(stream_new) \
    F(stream_add_listener) F(stream_connect) F(stream_destroy) F(stream_update_params) \
    F(stream_dequeue_buffer) F(stream_queue_buffer) F(stream_set_active)
#define DECL(name) __typeof__(&pw_##name) name;
static struct { PW_API(DECL) } pw;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool ready;

static void load(void) {
    void *lib = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define LOAD(name) if (!(pw.name = dlsym(lib, "pw_" #name))) return;
    PW_API(LOAD)
    pw.init(NULL, NULL);
    ready = true;
}

enum { STREAMS = 16, SLOTS = 4, TICKS = 141120000 };
enum { INVALID = -1, BAD = -2, FULL = -3, DISABLED = -4 };
typedef struct { uint32_t node, length; uint8_t name[256]; } Device;
typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} Sample;
typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline, retries, paused;
} Health;
typedef struct {
    Sample sample;
    struct pw_buffer *held;
    bool borrowed, imported;
    uint8_t shm_idx;
} Slot;

typedef struct {
    bool allocated;
    uint32_t width, height;
} ShmBank;

typedef struct {
    struct pw_thread_loop *thread;
    struct pw_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_stream *stream;
    struct spa_hook core_hook, registry_hook, stream_hook;
    struct spa_source *timer;
    bool started, synced, found, imported, gap, modifier, closing;
    bool saw_dma, got_frame;
    int sync;
    uint32_t node, width, height, req_width, req_height;
    uint32_t fps_num, fps_den, fourcc, format, capacity, buffers;
    unsigned stream_idx, active_shm;
    ShmBank shm[2];
    uint16_t bank;
    uint64_t epoch;
    int64_t duration, cutoff_ns;
    char target[128];
    Device *devices;
    size_t count, capacity_devices, packed_cap;
    Health health;
    Slot slots[SLOTS];
    uint8_t *packed;
} Capture;

/* The table guards handle lifetime. The thread loop serializes every callback
 * and slot transition. Callbacks never acquire the table lock or enter Blood. */
static pthread_mutex_t table = PTHREAD_MUTEX_INITIALIZER;
static Capture *streams[STREAMS];
static uint32_t generations[STREAMS], serials[STREAMS];

static int64_t ticks(int64_t ns) {
    return ns / 1000000000 * TICKS + ns % 1000000000 * TICKS / 1000000000;
}

static int64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0 || ts.tv_sec < 0 ||
        ts.tv_sec > (INT64_MAX - ts.tv_nsec) / 1000000000LL) return -1;
    return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static int64_t now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * TICKS + ticks(ts.tv_nsec);
}

static void done(void *data, uint32_t id, int seq) {
    Capture *c = data;
    if (id == PW_ID_CORE && seq == c->sync) {
        c->synced = true;
        pw.thread_loop_signal(c->thread, false);
    }
}

static void error(void *data, uint32_t id, int seq, int res, const char *message) {
    Capture *c = data;
    (void)seq; (void)message;
    if (id == PW_ID_CORE || res == -EPIPE) {
        c->health.offline = 1;
        pw.thread_loop_signal(c->thread, false);
    }
}

static void global(void *data, uint32_t id, uint32_t perms, const char *type,
                   uint32_t version, const struct spa_dict *props) {
    Capture *c = data;
    (void)perms; (void)version;
    if (!props || strcmp(type, PW_TYPE_INTERFACE_Node)) return;
    const char *kind = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!kind || (strcmp(kind, "Video/Source") &&
                  (id != c->node || strcmp(kind, "Stream/Output/Video")))) return;
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    if (id == c->node) {
        const char *target = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
        if (!target) target = name;
        if (target && strlen(target) < sizeof(c->target)) {
            strcpy(c->target, target);
            c->found = true;
        }
    }
    if (!c->devices) return;
    if (c->count < c->capacity_devices) {
        Device *d = &c->devices[c->count];
        const char *label = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
        if (!label) label = name ? name : "Video";
        d->node = id;
        d->length = strnlen(label, sizeof(d->name));
        memcpy(d->name, label, d->length);
    }
    ++c->count;
}

static void removed(void *data, uint32_t id) {
    Capture *c = data;
    if (c->node == id && c->found) c->health.offline = 1;
}
static const struct pw_core_events core_events = {
    .version = PW_VERSION_CORE_EVENTS, .done = done, .error = error
};
static const struct pw_registry_events registry_events = {
    .version = PW_VERSION_REGISTRY_EVENTS, .global = global, .global_remove = removed
};

static int connect_remote(Capture *c, int fd) {
    pthread_once(&once, load);
    if (!ready) return DISABLED;
    c->thread = pw.thread_loop_new("screen-capture", NULL);
    if (!c->thread) return DISABLED;
    c->loop = pw.thread_loop_get_loop(c->thread);
    c->context = pw.context_new(c->loop, NULL, 0);
    if (!c->context) return DISABLED;
    if (fd < 0) c->core = pw.context_connect(c->context, NULL, 0);
    else {
        int owned = fcntl(fd, F_DUPFD_CLOEXEC, 3);
        if (owned < 0) return BAD;
        c->core = pw.context_connect_fd(c->context, owned, NULL, 0);
    }
    if (!c->core) return DISABLED;
    pw_core_add_listener(c->core, &c->core_hook, &core_events, c);
    c->registry = pw_core_get_registry(c->core, PW_VERSION_REGISTRY, 0);
    if (!c->registry) return DISABLED;
    pw_registry_add_listener(c->registry, &c->registry_hook, &registry_events, c);
    c->sync = pw_core_sync(c->core, PW_ID_CORE, 0);
    if (c->sync < 0 || pw.thread_loop_start(c->thread) < 0) return DISABLED;
    c->started = true;
    pw.thread_loop_lock(c->thread);
    struct timespec until;
    pw.thread_loop_get_time(c->thread, &until, 2000000000);
    while (!c->synced && !c->health.offline) {
        if (pw.thread_loop_timed_wait_full(c->thread, &until) < 0) break;
    }
    int rc = c->synced && !c->health.offline ? 0 : DISABLED;
    pw.thread_loop_unlock(c->thread);
    return rc;
}

static void recycle(Capture *c, Slot *slot) {
    uint64_t token = slot->sample.token;
    if (!token) return;
    if (slot->imported) blood_dmabuf_unbind(token);
    else blood_dmabuf_deactivate(token);
    if (slot->held) pw.stream_queue_buffer(c->stream, slot->held);
    *slot = (Slot){0};
}

static void discard(Capture *c) {
    for (unsigned i = 0; i < c->capacity; ++i) {
        Slot *s = c->slots + i;
        if (s->sample.token && !s->borrowed) {
            recycle(c, s);
            ++c->health.dropped;
        }
    }
    c->gap = true;
}

static void destroy(Capture *c) {
    if (c->started) pw.thread_loop_stop(c->thread);
    c->closing = true;
    for (unsigned i = 0; i < c->capacity; ++i) recycle(c, &c->slots[i]);
    if (c->timer) pw_loop_destroy_source(c->loop, c->timer);
    if (c->stream) pw.stream_destroy(c->stream);
    if (c->registry) pw.proxy_destroy((struct pw_proxy *)c->registry);
    if (c->core) pw.core_disconnect(c->core);
    if (c->context) pw.context_destroy(c->context);
    if (c->thread) pw.thread_loop_destroy(c->thread);
    for (unsigned k = 0; k < 2; ++k) {
        if (c->shm[k].allocated) blood_dmabuf_free_bank((uint16_t)(c->bank + k));
    }
    if (c->imported) blood_dmabuf_free_bank((uint16_t)(c->bank + 2));
    free(c->packed);
}

static bool shm_in_use(const Capture *c, unsigned k) {
    for (unsigned i = 0; i < c->capacity; ++i) {
        const Slot *s = &c->slots[i];
        if (s->sample.token && !s->imported && s->shm_idx == k) return true;
    }
    return false;
}

/* Free any retired or mismatched SHM bank once no queued or borrowed slot refers to it. */
static void reap_shm(Capture *c) {
    for (unsigned k = 0; k < 2; ++k) {
        if (!c->shm[k].allocated || shm_in_use(c, k)) continue;
        bool keep = (k == c->active_shm && c->shm[k].width == c->width && c->shm[k].height == c->height);
        if (!keep) {
            blood_dmabuf_free_bank((uint16_t)(c->bank + k));
            c->shm[k] = (ShmBank){0};
        }
    }
}

/* Pick or allocate an SHM bank matching (c->width, c->height) without blocking on
 * a single borrowed frame from the previous size (two alternating banks per stream). */
static int select_shm_bank(Capture *c) {
    unsigned cur = c->active_shm;
    unsigned alt = 1u - cur;
    if (c->shm[cur].allocated && c->shm[cur].width == c->width && c->shm[cur].height == c->height) {
        return (int)cur;
    }
    if (c->shm[alt].allocated && c->shm[alt].width == c->width && c->shm[alt].height == c->height) {
        c->active_shm = alt;
        reap_shm(c);
        return (int)alt;
    }
    unsigned order[2] = { cur, alt };
    for (unsigned n = 0; n < 2; ++n) {
        unsigned k = order[n];
        if (shm_in_use(c, k)) continue;
        if (c->shm[k].allocated) {
            blood_dmabuf_free_bank((uint16_t)(c->bank + k));
            c->shm[k] = (ShmBank){0};
        }
        if (blood_dmabuf_alloc_bank((uint16_t)(c->bank + k), c->capacity, c->width, c->height, c->fourcc)) {
            return -1;
        }
        c->shm[k] = (ShmBank){ true, c->width, c->height };
        c->active_shm = k;
        return (int)k;
    }
    return -1;
}

int32_t blood_pwcap_list_devices(int32_t fd, Device *rows, size_t cap) {
    Capture c = { .devices = rows, .capacity_devices = cap, .node = PW_ID_ANY };
    int rc = connect_remote(&c, fd);
    destroy(&c);
    if (rc) return rc;
    return c.count > cap ? FULL : (int32_t)c.count;
}

uint32_t blood_pwcap_permission_status(void) {
    // With capacity zero, FULL means the registry has at least one node.
    int rc = blood_pwcap_list_devices(-1, NULL, 0);
    return rc == 0 || rc == FULL;
}

static unsigned row_bytes(const Capture *c) {
    if (c->fourcc == BLOOD_DRM_NV12) return c->width;
    if (c->fourcc == BLOOD_DRM_P010) return c->width * 2;
    if (c->format == SPA_VIDEO_FORMAT_RGB || c->format == SPA_VIDEO_FORMAT_BGR) return c->width * 3;
    return c->width * 4;
}

static bool compatible(const Capture *c, uint32_t format) {
    if (c->fourcc == BLOOD_DRM_NV12) return format == SPA_VIDEO_FORMAT_NV12;
    if (c->fourcc == BLOOD_DRM_P010) return format == SPA_VIDEO_FORMAT_P010_10LE;
    return format == SPA_VIDEO_FORMAT_BGRA || format == SPA_VIDEO_FORMAT_BGRx ||
           format == SPA_VIDEO_FORMAT_RGBA || format == SPA_VIDEO_FORMAT_RGBx ||
           format == SPA_VIDEO_FORMAT_RGB || format == SPA_VIDEO_FORMAT_BGR;
}

typedef struct {
    const uint8_t *data;
    BloodDmaPlane plane;
    size_t length;
} Plane;

/* Both single-block NV12/P010 and separate Y/UV descriptors occur. A chunk
 * may start partway into its mapping. Never read across the mapped extent. */
static bool describe(const Capture *c, const struct spa_buffer *buffer, unsigned i, Plane *out) {
    bool shared = i && buffer->n_datas == 1;
    const struct spa_data *d = &buffer->datas[shared ? 0 : i];
    const struct spa_chunk *chunk = d->chunk;
    if (!chunk || !chunk->size || !d->maxsize || chunk->stride < 0 ||
        (chunk->flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY))) return false;
    uint32_t stride = chunk->stride ? (uint32_t)chunk->stride : row_bytes(c);
    uint64_t offset = chunk->offset % d->maxsize;
    uint64_t skip = shared ? (uint64_t)stride * c->height : 0;
    uint64_t size = (uint64_t)stride * (i ? c->height / 2 : c->height);
    if (stride < row_bytes(c) || size + skip > chunk->size || offset + skip + size > d->maxsize ||
        d->mapoffset + offset + skip > UINT32_MAX) return false;
    if (d->type == SPA_DATA_DmaBuf) {
        if (d->fd < 0 || d->fd > INT_MAX) return false;
        out->plane = (BloodDmaPlane){ .fd = (int)d->fd, .offset = d->mapoffset + offset + skip,
                                      .stride = stride };
    } else {
        if ((d->type != SPA_DATA_MemFd && d->type != SPA_DATA_MemPtr) || !d->data) return false;
        out->data = (const uint8_t *)d->data + offset + skip;
        out->plane.stride = stride;
    }
    out->length = size;
    return true;
}

static bool publish(Capture *c, struct pw_buffer *buffer, unsigned index, bool dma) {
    struct spa_buffer *b = buffer->buffer;
    unsigned planes = c->fourcc == BLOOD_DRM_AR24 ? 1 : 2;
    const struct spa_meta_header *header = spa_buffer_find_meta_data(b, SPA_META_Header, sizeof(*header));
    if (header && (header->flags & SPA_META_HEADER_FLAG_CORRUPTED)) return false;
    if (header && (header->flags & SPA_META_HEADER_FLAG_DISCONT)) c->gap = true;
    Plane p[2] = {0};
    for (unsigned i = 0; i < planes; ++i) {
        if (!describe(c, b, i, &p[i]) || dma == (p[i].data != NULL)) return false;
    }
    unsigned source = c->stream_idx;
    if (serials[source] == UINT32_MAX) { c->health.offline = 1; return false; }
    int shm_idx = 0;
    if (!dma) {
        shm_idx = select_shm_bank(c);
        if (shm_idx < 0) return false;
    }
    uint16_t bank_id = (uint16_t)(c->bank + (dma ? 2u : (unsigned)shm_idx));
    uint64_t token = (uint64_t)bank_id << 48 | (uint64_t)index << 32 | ++serials[source];
    if (dma) {
        if (c->health.retries || (planes == 1 && c->format != SPA_VIDEO_FORMAT_BGRA)) return false;
        BloodDmaImport image = { .width = c->width, .height = c->height, .fourcc = c->fourcc,
                                .count = planes, .sync_fd = -1, .planes = { p[0].plane, p[1].plane } };
        if (blood_dmabuf_import_dmabuf(token, &image)) return false;
        c->imported = true;
    } else {
        if (planes == 1 && c->format != SPA_VIDEO_FORMAT_BGRA) {
            size_t length = (size_t)c->width * 4 * c->height;
            if (length > c->packed_cap) {
                uint8_t *grown = realloc(c->packed, length);
                if (!grown) return false;
                c->packed = grown;
                c->packed_cap = length;
            }
            bool packed3 = c->format == SPA_VIDEO_FORMAT_RGB || c->format == SPA_VIDEO_FORMAT_BGR;
            bool swap = c->format == SPA_VIDEO_FORMAT_RGBA || c->format == SPA_VIDEO_FORMAT_RGBx ||
                        c->format == SPA_VIDEO_FORMAT_RGB;
            for (unsigned y = 0; y < c->height; ++y) {
                const uint8_t *src = p[0].data + (size_t)y * p[0].plane.stride;
                uint8_t *dst = c->packed + (size_t)y * c->width * 4;
                if (packed3) {
                    for (unsigned x = 0; x < c->width; ++x, src += 3, dst += 4) {
                        dst[0] = src[swap ? 2 : 0];
                        dst[1] = src[1];
                        dst[2] = src[swap ? 0 : 2];
                        dst[3] = 255;
                    }
                } else {
                    for (unsigned x = 0; x < c->width; ++x, src += 4, dst += 4) {
                        dst[0] = src[swap ? 2 : 0];
                        dst[1] = src[1];
                        dst[2] = src[swap ? 0 : 2];
                        dst[3] = c->format == SPA_VIDEO_FORMAT_RGBA ? src[3] : 255;
                    }
                }
            }
            p[0].data = c->packed;
            p[0].plane.stride = c->width * 4;
            p[0].length = length;
        }
        if (blood_dmabuf_activate(token)) return false;
        for (unsigned i = 0; i < planes; ++i) {
            if (blood_dmabuf_write_plane(token, i, p[i].data, p[i].length, p[i].plane.stride)) {
                blood_dmabuf_deactivate(token);
                return false;
            }
        }
    }
    int64_t pts = header && header->pts > 0 ? ticks(header->pts) : now();
    if (pts <= c->health.last) { pts = c->health.last + 1; c->gap = true; }
    Slot *s = &c->slots[index];
    s->sample = (Sample){ token, c->epoch, pts, c->duration, c->width, c->height, c->gap };
    s->imported = dma;
    s->shm_idx = dma ? 0u : (uint8_t)shm_idx;
    s->held = dma ? buffer : NULL;
    c->health.last = pts;
    ++c->health.captured;
    c->gap = false;
    return true;
}

/* One-shot retry on the loop, never destroy a stream from its own process
 * callback. A timeout covers peers that advertised a modifier but never
 * dequeue anything. Retain the core (portal sockets are single-use). */
static void arm(Capture *c, int seconds, long ns) {
    struct timespec value = {seconds, ns};
    if (pw_loop_update_timer(c->loop, c->timer, &value, NULL, false) < 0) c->health.offline = 1;
}

static const int64_t lead = 100000000LL;

/* Test the producer clock before importing a buffer or adjusting its PTS.
 * An old/undated frame is an ordinary drop, not a DMA negotiation failure. */
static bool fresh(const Capture *c, struct spa_buffer *buffer) {
    if (!c->cutoff_ns) return true;
    const struct spa_meta_header *h = spa_buffer_find_meta_data(buffer, SPA_META_Header, sizeof(*h));
    if (!h || h->pts <= c->cutoff_ns || (h->flags & SPA_META_HEADER_FLAG_CORRUPTED)) return false;
    // Target presentation can lead receipt by up to 100 ms. Discount the
    // same lead at the privacy edge so a pre-cut frame cannot cross it.
    int64_t received = monotonic_ns();
    return received > 0 && received <= INT64_MAX - lead &&
           h->pts <= received + lead && h->pts - lead > c->cutoff_ns;
}

static void process(void *data) {
    Capture *c = data;
    struct pw_buffer *buffer;
    while ((buffer = pw.stream_dequeue_buffer(c->stream))) {
        struct spa_buffer *b = buffer->buffer;
        bool empty = !b || !b->n_datas || !b->datas;
        bool dma = !empty && b->datas[0].type == SPA_DATA_DmaBuf;
        if (!empty && !fresh(c, b)) {
            ++c->health.dropped;
            c->gap = true;
            pw.stream_queue_buffer(c->stream, buffer);
            continue;
        }
        bool retry = c->modifier && !dma;
        bool ok = false;
        if (!c->health.paused && !c->health.offline && !retry && !empty && c->format) {
            unsigned index = c->capacity, oldest = c->capacity, held = 0;
            for (unsigned i = 0; i < c->capacity; ++i) {
                Slot *s = &c->slots[i];
                if (s->held) ++held;
                if (!s->sample.token) index = i;
                else if (!s->borrowed && (oldest == c->capacity ||
                         s->sample.pts < c->slots[oldest].sample.pts)) oldest = i;
            }
            /* Keep one buffer available to the producer even when the caller
             * holds every lease it is allowed to borrow. */
            if (dma && held + 1 >= c->buffers) index = c->capacity;
            if (index == c->capacity && oldest < c->capacity &&
                (!dma || held + 1 < c->buffers || c->slots[oldest].held)) {
                recycle(c, c->slots + oldest);
                ++c->health.dropped;
                c->gap = true;
                index = oldest;
            }
            if (index < c->capacity) {
                ok = publish(c, buffer, index, dma);
                if (!ok && dma) retry = true;
                if (ok) {
                    c->got_frame = true;
                    if (c->saw_dma) arm(c, 0, 0);
                }
            } else if (dma && c->buffers < 2) retry = true;
        }
        if (!ok) { ++c->health.dropped; c->gap = true; }
        if (!ok || !dma) pw.stream_queue_buffer(c->stream, buffer);
        if (retry && !c->health.retries) { arm(c, 0, 1); break; }
    }
}

static void state_changed(void *data, enum pw_stream_state old, enum pw_stream_state state,
                          const char *message) {
    Capture *c = data;
    if (c->closing) return;
    if (state == PW_STREAM_STATE_ERROR && !c->got_frame && c->saw_dma &&
        !c->health.retries && message && (strstr(message, "alloc buffers") ||
                                         strstr(message, "Buffer allocation failed"))) {
        /* Tear down on the loop, outside the stream's own callback. */
        arm(c, 0, 1);
        return;
    }
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED))
        c->health.offline = 1;
}

static void param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    Capture *c = data;
    if (c->closing || id != SPA_PARAM_Format || !param) return;
    struct spa_video_info_raw info = {0};
    uint32_t type, subtype;
    if (spa_format_parse(param, &type, &subtype) < 0 || type != SPA_MEDIA_TYPE_video ||
        subtype != SPA_MEDIA_SUBTYPE_raw || spa_format_video_raw_parse(param, &info) < 0 ||
        !compatible(c, info.format) || !info.size.width || !info.size.height ||
        info.size.width > 16384 || info.size.height > 16384 ||
        (uint64_t)info.size.width * info.size.height > 67108864 ||
        (c->fourcc != BLOOD_DRM_AR24 && ((info.size.width | info.size.height) & 1))) {
        c->health.offline = 1;
        return;
    }
    if (info.size.width != c->width || info.size.height != c->height) {
        discard(c);
        c->width = info.size.width;
        c->height = info.size.height;
        unsigned alt = 1u - c->active_shm;
        if (c->shm[alt].allocated && c->shm[alt].width == c->width && c->shm[alt].height == c->height) {
            c->active_shm = alt;
        }
        reap_shm(c);
    }
    c->modifier = (info.flags & SPA_VIDEO_FLAG_MODIFIER) != 0;
    /* Format may change to SHM before the DMA allocation error arrives. */
    if (c->modifier) c->saw_dma = true;
    c->format = info.format;
    if (info.framerate.num && info.framerate.denom) {
        int64_t duration = ((int64_t)TICKS * info.framerate.denom + info.framerate.num / 2) / info.framerate.num;
        if (duration) c->duration = duration;
    }
    if (c->modifier && (info.modifier || c->health.retries)) {
        if (c->health.retries) c->health.offline = 1;
        else arm(c, 0, 1);
        return;
    }
    if (c->modifier && !c->got_frame) arm(c, 2, 0);
    /* SHM on a modifier format gives black frames on COSMIC. */
    int mask = c->modifier ? (1 << SPA_DATA_DmaBuf) :
                             (1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr);
    uint8_t storage[512];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
            SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(6, 2, 32),
            SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(mask)),
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
            SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
            SPA_PARAM_META_size, SPA_POD_Int((int)sizeof(struct spa_meta_header)))
    };
    if (pw.stream_update_params(c->stream, params, 2) < 0) c->health.offline = 1;
}

static void add_buffer(void *data, struct pw_buffer *buffer) {
    Capture *c = data;
    (void)buffer;
    ++c->buffers;
}

static void remove_buffer(void *data, struct pw_buffer *buffer) {
    Capture *c = data;
    if (c->buffers) --c->buffers;
    for (unsigned i = 0; i < c->capacity; ++i) {
        if (c->slots[i].held == buffer) c->slots[i].held = NULL;
    }
}

static const struct pw_stream_events stream_events = {
    .version = PW_VERSION_STREAM_EVENTS, .state_changed = state_changed, .param_changed = param_changed,
    .process = process, .add_buffer = add_buffer, .remove_buffer = remove_buffer
};

static const struct spa_pod *build_offer(struct spa_pod_builder *b, const Capture *c,
                                         bool with_modifier, bool capped) {
    struct spa_rectangle def_sz = SPA_RECTANGLE(c->req_width > 8192 ? 8192 : c->req_width,
                                                c->req_height > 8192 ? 8192 : c->req_height);
    struct spa_rectangle min_sz = SPA_RECTANGLE(1, 1);
    struct spa_rectangle max_sz = SPA_RECTANGLE(8192, 8192);
    struct spa_fraction def_fr = SPA_FRACTION(c->fps_num, c->fps_den);
    struct spa_fraction min_fr = SPA_FRACTION(0, 1);
    struct spa_fraction max_fr = capped ? SPA_FRACTION(c->fps_num, c->fps_den) : SPA_FRACTION(1000, 1);
    struct spa_pod_frame f;
    spa_pod_builder_push_object(b, &f, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
    spa_pod_builder_add(b,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        0);
    if (c->fourcc == BLOOD_DRM_NV12) {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_Id(SPA_VIDEO_FORMAT_NV12), 0);
    } else if (c->fourcc == BLOOD_DRM_P010) {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_Id(SPA_VIDEO_FORMAT_P010_10LE), 0);
    } else if (with_modifier) {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_Id(SPA_VIDEO_FORMAT_BGRA), 0);
    } else {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(7,
            SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_RGB, SPA_VIDEO_FORMAT_BGR), 0);
    }
    if (with_modifier) {
        spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier, SPA_POD_PROP_FLAG_MANDATORY);
        spa_pod_builder_long(b, 0); /* DRM_FORMAT_MOD_LINEAR */
    }
    spa_pod_builder_add(b,
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(&def_sz, &min_sz, &max_sz),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&def_fr, &min_fr, &max_fr),
        0);
    return spa_pod_builder_pop(b, &f);
}

static bool start_stream(Capture *c) {
    c->saw_dma = c->got_frame = false;
    struct pw_properties *props = pw.properties_new(PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture", PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_TARGET_OBJECT, c->target, PW_KEY_NODE_NAME, "screen.capture", NULL);
    if (!props) return false;
    c->stream = pw.stream_new(c->core, "Screen capture", props);
    if (!c->stream) return false;
    pw.stream_add_listener(c->stream, &c->stream_hook, &stream_events, c);
    uint8_t storage[4096];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[4];
    unsigned n = 0;
    if (!c->health.retries) {
        params[n++] = build_offer(&builder, c, true, true);
        params[n++] = build_offer(&builder, c, true, false);
    }
    params[n++] = build_offer(&builder, c, false, true);
    params[n++] = build_offer(&builder, c, false, false);
    enum pw_stream_flags flags = PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS |
                                 PW_STREAM_FLAG_DONT_RECONNECT;
    if (c->health.paused) flags |= PW_STREAM_FLAG_INACTIVE;
    return pw.stream_connect(c->stream, PW_DIRECTION_INPUT, PW_ID_ANY, flags, params, n) >= 0;
}

static void retry_shm(void *data, uint64_t expirations) {
    Capture *c = data;
    (void)expirations;
    if (c->closing || c->health.offline || c->health.retries) return;
    ++c->health.retries;
    discard(c);
    c->closing = true;
    pw.stream_destroy(c->stream);
    c->stream = NULL;
    c->closing = false;
    c->modifier = false;
    c->buffers = c->format = 0;
    if (!start_stream(c)) c->health.offline = 1;
}

int32_t blood_pwcap_open(int32_t fd, uint32_t node, uint32_t width, uint32_t height,
                         uint32_t num, uint32_t den, uint32_t fourcc, uint16_t capacity,
                         uint64_t epoch, uint64_t *key) {
    bool any_size = (width == 0 && height == 0);
    if (!key || fd < -1 || node == PW_ID_ANY || (!any_size && (!width || !height)) ||
        width > 16384 || height > 16384 || (uint64_t)width * height > 67108864 ||
        !num || !den || !capacity || capacity > SLOTS ||
        (fourcc != BLOOD_DRM_AR24 && fourcc != BLOOD_DRM_NV12 && fourcc != BLOOD_DRM_P010) ||
        (!any_size && fourcc != BLOOD_DRM_AR24 && ((width | height) & 1))) return BAD;
    Capture *c = calloc(1, sizeof(*c));
    if (!c) return FULL;
    c->node = node;
    c->req_width = any_size ? 1920u : width;
    c->req_height = any_size ? 1080u : height;
    c->width = c->req_width;
    c->height = c->req_height;
    c->fps_num = num;
    c->fps_den = den;
    c->fourcc = fourcc;
    c->duration = ((int64_t)TICKS * den + num / 2) / num;
    c->capacity = capacity;
    c->epoch = epoch;
    if (epoch > 1) {
        int64_t opened = monotonic_ns();
        c->cutoff_ns = opened > lead ? opened - lead : INT64_MAX;
    }
    int rc = c->duration ? connect_remote(c, fd) : BAD;
    if (!rc) {
        pthread_mutex_lock(&table);
        pw.thread_loop_lock(c->thread);
        unsigned i = 0;
        while (i < STREAMS && (streams[i] || generations[i] == UINT32_MAX || serials[i] == UINT32_MAX)) ++i;
        if (!c->found || c->health.offline) rc = INVALID;
        else if (i == STREAMS) rc = FULL;
        else {
            c->stream_idx = i;
            c->bank = (uint16_t)(0xd500 + 3 * i);
            c->timer = pw_loop_add_timer(c->loop, retry_shm, c);
            if (!c->timer || !start_stream(c)) rc = DISABLED;
            else {
                streams[i] = c;
                *key = (uint64_t)++generations[i] << 32 | i;
            }
        }
        pw.thread_loop_unlock(c->thread);
        pthread_mutex_unlock(&table);
    }
    if (rc) { destroy(c); free(c); }
    return rc;
}

static Capture *acquire(uint64_t key) {
    uint32_t i = (uint32_t)key;
    pthread_mutex_lock(&table);
    Capture *c = i < STREAMS && generations[i] == key >> 32 ? streams[i] : NULL;
    if (c) pw.thread_loop_lock(c->thread);
    pthread_mutex_unlock(&table);
    return c;
}

int32_t blood_pwcap_poll(uint64_t key, Sample *out) {
    Capture *c = acquire(key);
    if (!c) return INVALID;
    int rc = c->health.offline ? 2 : 0;
    if (!rc && !c->health.paused) {
        Slot *next = NULL;
        for (unsigned i = 0; i < c->capacity; ++i) {
            Slot *s = c->slots + i;
            if (s->sample.token && !s->borrowed && (!next || next->sample.pts > s->sample.pts)) next = s;
        }
        if (next) { *out = next->sample; next->borrowed = true; rc = 1; }
    }
    pw.thread_loop_unlock(c->thread);
    return rc;
}

int32_t blood_pwcap_release(uint64_t key, uint64_t token) {
    Capture *c = acquire(key);
    if (!c) return INVALID;
    unsigned i = (uint16_t)(token >> 32);
    int rc = BAD;
    if (i < c->capacity && c->slots[i].borrowed && c->slots[i].sample.token == token) {
        bool was_shm = !c->slots[i].imported;
        recycle(c, c->slots + i);
        if (was_shm) reap_shm(c);
        rc = 0;
    }
    pw.thread_loop_unlock(c->thread);
    return rc;
}

int32_t blood_pwcap_health(uint64_t key, Health *out) {
    Capture *c = acquire(key);
    if (!c) return INVALID;
    *out = c->health;
    if (out->last && !out->paused) {
        int64_t ms = (now() - out->last) / (TICKS / 1000);
        out->stale = ms > UINT32_MAX ? UINT32_MAX : ms > 0 ? (uint32_t)ms : 0;
    }
    pw.thread_loop_unlock(c->thread);
    return 0;
}

int32_t blood_pwcap_set_epoch(uint64_t key, uint64_t epoch) {
    Capture *c = acquire(key);
    if (!c) return INVALID;
    if (c->epoch != epoch) {
        discard(c);
        c->cutoff_ns = monotonic_ns();
        if (c->cutoff_ns <= 0) c->cutoff_ns = INT64_MAX;
        c->epoch = epoch;
    }
    pw.thread_loop_unlock(c->thread);
    return 0;
}

int32_t blood_pwcap_set_paused(uint64_t key, uint32_t paused) {
    Capture *c = acquire(key);
    if (!c) return INVALID;
    if (c->health.paused != !!paused) {
        discard(c);
        c->health.paused = !!paused;
        if (!c->stream || pw.stream_set_active(c->stream, !paused) < 0) c->health.offline = 1;
    }
    pw.thread_loop_unlock(c->thread);
    return 0;
}

void blood_pwcap_close(uint64_t key) {
    uint32_t i = (uint32_t)key;
    pthread_mutex_lock(&table);
    if (i < STREAMS && generations[i] == key >> 32 && streams[i]) {
        Capture *c = streams[i];
        pw.thread_loop_lock(c->thread);
        c->closing = true;
        pw.thread_loop_unlock(c->thread);
        destroy(c);
        free(c);
        streams[i] = NULL;
    }
    pthread_mutex_unlock(&table);
}
