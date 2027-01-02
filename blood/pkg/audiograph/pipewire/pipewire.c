#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <pipewire/pipewire.h>
#include <pipewire/extensions/metadata.h>
#include <spa/param/audio/raw-utils.h>

/* Core, registry and metadata methods are inline interface dispatch.
 * Everything else, including the thread loop, is bound from one optional module. */
#define PW_API(X) \
    X(init) X(thread_loop_new) X(thread_loop_get_loop) X(thread_loop_start) \
    X(thread_loop_stop) X(thread_loop_lock) X(thread_loop_unlock) \
    X(thread_loop_signal) X(thread_loop_get_time) X(thread_loop_timed_wait_full) \
    X(thread_loop_destroy) X(context_new) X(context_destroy) X(context_connect) \
    X(core_disconnect) X(proxy_destroy) X(proxy_get_id) X(proxy_add_listener) \
    X(properties_new) X(properties_new_string) \
    X(properties_get) X(properties_set) \
    X(properties_free) X(stream_new) X(stream_destroy) X(stream_add_listener) \
    X(stream_connect) X(stream_disconnect) X(stream_dequeue_buffer) \
    X(stream_queue_buffer) X(stream_get_time_n) X(stream_get_node_id)
#define DECLARE(name) __typeof__(&pw_##name) name;
static struct { PW_API(DECLARE) } pw;
#undef DECLARE
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;
#if PW_CHECK_VERSION(1, 0, 5)
static bool has_buf_time;
#endif

static void load(void) {
    void *lib = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define BIND(name) if (!(pw.name = dlsym(lib, "pw_" #name))) { dlclose(lib); return; }
    PW_API(BIND)
#undef BIND
#if PW_CHECK_VERSION(1, 0, 5)
    bool (*check_ver)(int, int, int) = dlsym(lib, "pw_check_library_version");
    has_buf_time = check_ver && check_ver(1, 0, 5);
#endif
    pw.init(NULL, NULL);
    available = true;
}

enum { Q = 128, DEPTH = 32, SLOTS = 64, TICKS = 141120000, RATE = 48000, STEP = TICKS/RATE };
enum { STALE = -1, DEVICE = -2 };

static uint64_t ticks(uint64_t ns) {
    return ns / 1000000000 * TICKS + ns % 1000000000 * TICKS / 1000000000;
}

uint64_t blood_pw_now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return (uint64_t)ts.tv_sec*TICKS + ticks(ts.tv_nsec);
}

bool blood_pw_wait(uint64_t deadline) {
    struct timespec ts = { .tv_sec = deadline/TICKS,
                           .tv_nsec = (deadline%TICKS * 1000000000 + TICKS-1)/TICKS };
    int rc;
    do { rc = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, NULL); } while (rc == EINTR);
    return rc == 0;
}

bool blood_pw_realtime(uint32_t period, uint32_t computation, uint32_t constraint) {
    if (!computation || computation > constraint || constraint > period) return false;
    struct sched_param p = { .sched_priority = sched_get_priority_min(SCHED_FIFO) };
    int policy = SCHED_FIFO;
#ifdef SCHED_RESET_ON_FORK
    policy |= SCHED_RESET_ON_FORK;
#endif
    return p.sched_priority >= 0 && !pthread_setschedparam(pthread_self(), policy, &p);
}

typedef struct { int64_t pts; uint64_t gen; float pcm[2*Q]; } Block;
typedef struct {
    _Atomic uint32_t head, tail;
    Block cells[DEPTH];
} Ring;

static bool push(Ring *r, const Block *b) {
    uint32_t n = atomic_load_explicit(&r->tail, memory_order_relaxed);
    if (n - atomic_load_explicit(&r->head, memory_order_acquire) >= DEPTH) return false;
    r->cells[n % DEPTH] = *b;
    atomic_store_explicit(&r->tail, n+1, memory_order_release);
    return true;
}

static bool pop(Ring *r, Block *b) {
    uint32_t n = atomic_load_explicit(&r->head, memory_order_relaxed);
    if (n == atomic_load_explicit(&r->tail, memory_order_acquire)) return false;
    *b = r->cells[n % DEPTH];
    atomic_store_explicit(&r->head, n+1, memory_order_release);
    return true;
}

static void drop_older(Ring *r, uint64_t fg) {
    uint32_t start = atomic_load_explicit(&r->head, memory_order_relaxed);
    uint32_t tail = atomic_load_explicit(&r->tail, memory_order_acquire);
    uint32_t n = start;
    while (n != tail && r->cells[n % DEPTH].gen < fg) ++n;
    if (n != start) atomic_store_explicit(&r->head, n, memory_order_release);
}

typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp, blocked;
    char uid[512], name[512], model[256], manufacturer[256];
} Device;

typedef struct {
    uint32_t id, ch;
} PortEntry;

typedef struct {
    uint32_t node_id;
    uint32_t in_ports, out_ports, mon_ports, out_stored;
    PortEntry out_list[SPA_AUDIO_MAX_CHANNELS];
} PortCount;

/* Per-process tag stamped on playback streams so desktop-exclude-own: and app:
 * identify our own monitoring even when PIDs are absent or namespaced. */
static pthread_once_t instance_once = PTHREAD_ONCE_INIT;
static char instance_tag[96];
/* Number of open (or opening) local playback streams in this process. */
static _Atomic uint32_t active_outputs;

static void init_instance_tag(void) {
    struct timespec wall = {0}, mono = {0};
    clock_gettime(CLOCK_REALTIME, &wall);
    clock_gettime(CLOCK_MONOTONIC, &mono);
    unsigned long long w = (unsigned long long)wall.tv_sec * 1000000000ULL + (unsigned long long)wall.tv_nsec;
    unsigned long long m = (unsigned long long)mono.tv_sec * 1000000000ULL + (unsigned long long)mono.tv_nsec;
    snprintf(instance_tag, sizeof(instance_tag), "%u-%llx-%llx", (unsigned)getpid(), w, m);
}

static const char *pw_instance_id(void) {
    pthread_once(&instance_once, init_instance_tag);
    return instance_tag;
}

static uint64_t mono_ns(void) {
    struct timespec ts = {0};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

enum {
    PW_WARN_SKIPPED_FILTER = 1u << 0,
    PW_WARN_UNSUPPORTED_SINK = 1u << 1,
    PW_WARN_LINK_LOSS = 1u << 2,
    PW_WARN_GRAPH_OVERFLOW = 1u << 3,
};

struct Endpoint;
typedef struct Endpoint Endpoint;

typedef struct {
    uint32_t id, client_id, pid, proxy_id, n_input_ports;
    bool is_sink, is_app, is_virtual, informed, has_instance, own_instance, n_input_known, listening;
    char name[512], serial[64], link_group[128], group[128];
    struct pw_proxy *proxy;
    struct spa_hook hook;
    Endpoint *owner;
} DgNode;

typedef struct {
    uint32_t id, pid, proxy_id;
    bool informed, has_instance, own_instance, listening;
    struct pw_proxy *proxy;
    struct spa_hook hook;
    Endpoint *owner;
} DgClient;

typedef struct {
    uint32_t id, node_id;
    bool input, is_monitor;
    char channel[16];
} DgPort;

typedef struct {
    uint32_t id, out_node, out_port, in_node, in_port;
} DgRoute;

typedef struct {
    uint32_t out_node, out_port, in_node, in_port, proxy_id;
    bool failed, negotiated, listening, link_listening;
    uint64_t created_ns;
    struct pw_proxy *proxy;
    struct spa_hook hook, link_hook;
    Endpoint *owner;
} DgOwnedLink;

typedef struct {
    uint32_t out_node, out_port, in_node, in_port, count;
    uint64_t next_ns;
} DgLinkFail;

enum {
    DG_MAX_NODES = 1024,
    DG_MAX_CLIENTS = 1024,
    DG_MAX_PORTS = 4096,
    DG_MAX_ROUTES = 4096,
    DG_MAX_CAP_ROUTES = 64,
    DG_MAX_LINKS = 512,
    DG_MAX_RETIRED = 8192,
    DG_LINK_WARN_AFTER = 5,
};
static const uint64_t DG_UNLINK_HOLD_NS = 500000000ULL; /* 500 ms bound (< 2 s read watchdog) */

typedef struct {
    DgNode **nodes; size_t n_nodes, cap_nodes;
    DgClient **clients; size_t n_clients, cap_clients;
    DgPort *ports; size_t n_ports, cap_ports;
    DgRoute *routes; size_t n_routes, cap_routes;
    DgRoute in_cap[DG_MAX_CAP_ROUTES]; size_t n_in_cap;
    DgOwnedLink **owned; size_t n_owned, cap_owned;
    DgLinkFail *fails; size_t n_fails, cap_fails;
    uint32_t *retired; size_t n_retired, cap_retired;
    struct spa_source *retry_timer;
    bool in_reconcile, started, graph_ready, unsupported_sink, overflow, in_cap_overflow, unlink_hold;
    bool app_was_own, app_was_pending, pending_lost;
    int unlink_seq;
    uint64_t unlink_deadline_ns;
    uint32_t metadata_id;
} DesktopGraph;

struct Endpoint {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_metadata *metadata;
    struct pw_stream *stream;
    struct spa_hook core_hook, registry_hook, metadata_hook, stream_hook;
    bool started, synced, scan_done, streaming, paused, filtered_ready, metadata_listening;
    bool want_ports, want_defaults, want_app_id, check_app_upstream, filtered_desktop, filtered_app, counted_output;
    DesktopGraph *dg;
    int seq;
    Device *rows;
    uint32_t *row_nodes;
    uint8_t *row_kinds;
    char *row_names;
    char default_source[512], default_sink[512];
    PortCount *port_counts;
    size_t port_len, port_cap;
    size_t count, cap;
    char target[512];
    char target_serial[64];
    const char *kind;
    uint32_t target_id;
    uint8_t target_rank;
    bool input, stereo;
    uint32_t first, second, channels, target_channels;
    bool have_target_pos;
    uint32_t target_pos[SPA_AUDIO_MAX_CHANNELS];
    _Atomic bool broken, dg_safe, dg_pending;
    _Atomic uint32_t warnings;
    _Atomic uint64_t flush_gen;
    _Atomic uint64_t xruns, frames;
    uint64_t read_flush_gen; /* guarded by control mutex in blood_pw_read */
    Ring ring;
    /* Below this point only the data thread accesses state while active. */
    Block partial;
    uint32_t offset;
    uint64_t rt_flush_gen;
    bool have_pts;
    bool have_block_pts;
    int64_t last_raw_pts;
    int64_t last_end_pts;
    int64_t last_block_pts;
};

static void xrun(Endpoint *e) { atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed); }

static int64_t apply_pw_delay(uint64_t raw_ns, const struct pw_time *t, bool have_time) {
    uint64_t raw_ticks = ticks(raw_ns);
    int64_t start = raw_ticks > (uint64_t)INT64_MAX ? INT64_MAX : (int64_t)raw_ticks;
    if (have_time && t->delay > 0 && t->rate.denom && t->rate.num) {
        double delay = (double)t->delay * t->rate.num * TICKS / t->rate.denom;
        if (delay > 0.0 && delay < (double)start) start -= (int64_t)delay;
    }
    if (have_time && t->buffered > 0 && t->buffered < (uint64_t)(start / STEP)) {
        start -= (int64_t)(t->buffered * STEP);
    }
    return start;
}

static uint32_t input_frames(const Endpoint *e, const struct pw_buffer *pb) {
    const struct spa_buffer *b = pb ? pb->buffer : NULL;
    if (!b || !b->datas || (b->n_datas != 1 && b->n_datas != e->channels)) return 0;
    bool planar = b->n_datas > 1;
    uint32_t step = sizeof(float) * (planar ? 1 : e->channels);
    const struct spa_data *d = &b->datas[0];
    const struct spa_chunk *c = d->chunk;
    if (!d->data || !c || (c->flags & SPA_CHUNK_FLAG_CORRUPTED) ||
        c->offset > d->maxsize || c->size > d->maxsize - c->offset || c->stride < 0) return 0;
    uint32_t stride = c->stride ? (uint32_t)c->stride : step;
    if (stride < step || c->size % stride) return 0;
    return c->size / stride;
}

/* Without per-buffer pw_buffer.time, t.now (or CLOCK_MONOTONIC) belongs to the
 * latest queued cycle, so space earlier buffers in a callback burst backward
 * from it rather than projecting them into the future. */
static void stamp_burst(int64_t cycle_pts, const uint32_t *frames,
                        const bool *has_own, int64_t *pts, unsigned count) {
    bool anchored = false;
    int64_t cursor = cycle_pts;
    for (unsigned r = count; r > 0; --r) {
        unsigned i = r - 1;
        if (has_own[i]) {
            cursor = pts[i];
            anchored = true;
            continue;
        }
        if (!frames[i]) {
            pts[i] = cursor;
            continue;
        }
        if (!anchored) {
            pts[i] = cycle_pts;
            cursor = cycle_pts;
            anchored = true;
        } else {
            int64_t span = (int64_t)frames[i] * STEP;
            cursor = cursor > span ? cursor - span : 0;
            pts[i] = cursor;
        }
    }
}

typedef struct { uint8_t *data; size_t step; bool silent; } Plane;
static float sample(Plane p, unsigned i) {
    float x = 0;
    if (!p.silent) memcpy(&x, p.data + i*p.step, sizeof(x));
    return x;
}

static void transfer(Endpoint *e, Plane left, Plane right, uint32_t n, int64_t pts) {
    int64_t raw_pts = pts;
    /* Do not clamp distinct graph cycles to nominal n*STEP: that hides fast
     * device drift and ratchets positive jitter. Only space buffers that share
     * the exact same raw timestamp (a burst without per-buffer pw_buffer.time). */
    if (e->input && e->have_pts && raw_pts == e->last_raw_pts) {
        pts = e->last_end_pts;
    }
    for (uint32_t i = 0; i < n; ++i) {
        unsigned k = e->offset;
        if (e->input) {
            if (!k) {
                int64_t off = (int64_t)i * STEP;
                int64_t bp = pts <= INT64_MAX - off ? pts + off : INT64_MAX;
                if (e->have_block_pts && bp <= e->last_block_pts) {
                    bp = e->last_block_pts < INT64_MAX ? e->last_block_pts + 1 : INT64_MAX;
                }
                e->partial.pts = bp;
                e->partial.gen = e->rt_flush_gen;
                e->last_block_pts = bp;
                e->have_block_pts = true;
            }
            e->partial.pcm[k] = sample(left, i);
            e->partial.pcm[Q+k] = sample(right, i);
            if (k+1 == Q && !push(&e->ring, &e->partial)) xrun(e);
        } else {
            if (!k && !pop(&e->ring, &e->partial)) { xrun(e); break; }
            if (e->stereo) {
                memcpy(left.data + i*left.step, &e->partial.pcm[k], sizeof(float));
                memcpy(right.data + i*right.step, &e->partial.pcm[Q+k], sizeof(float));
            } else {
                float mono = 0.5f * (e->partial.pcm[k] + e->partial.pcm[Q+k]);
                memcpy(left.data + i*left.step, &mono, sizeof(float));
            }
        }
        e->offset = (k+1) % Q;
    }
    if (e->input) {
        int64_t span = (int64_t)n * STEP;
        e->last_raw_pts = raw_pts;
        e->last_end_pts = pts <= INT64_MAX - span ? pts + span : INT64_MAX;
        e->have_pts = true;
    }
    atomic_fetch_add_explicit(&e->frames, n, memory_order_relaxed);
}

/* Accept either negotiated layout. The ring always holds planar Q128.
 * Reject torn frames and never read beyond a mapped SPA chunk. */
static bool buffers(Endpoint *e, struct pw_buffer *pb, int64_t pts) {
    struct spa_buffer *b = pb->buffer;
    if (!b || !b->datas || (b->n_datas != 1 && b->n_datas != e->channels)) return false;
    bool planar = b->n_datas > 1;
    uint32_t step = sizeof(float) * (planar ? 1 : e->channels);
    uint32_t n = UINT32_MAX;
    Plane planes[SPA_AUDIO_MAX_CHANNELS];
    if (e->input) {
        struct spa_meta_header *hdr = spa_buffer_find_meta_data(b, SPA_META_Header, sizeof(*hdr));
        if (hdr && (hdr->flags & SPA_META_HEADER_FLAG_CORRUPTED)) return false;
        if (hdr && (hdr->flags & SPA_META_HEADER_FLAG_DISCONT)) { e->offset = 0; xrun(e); }
    }
    for (uint32_t i = 0; i < b->n_datas; ++i) {
        struct spa_data *d = &b->datas[i];
        struct spa_chunk *c = d->chunk;
        if (!d->data || !c) return false;
        if (e->input) {
            if ((c->flags & SPA_CHUNK_FLAG_CORRUPTED) || c->offset > d->maxsize ||
                c->size > d->maxsize - c->offset || c->stride < 0) return false;
            uint32_t stride = c->stride ? (uint32_t)c->stride : step;
            if (stride < step || c->size % stride || (i && n != c->size/stride)) return false;
            n = c->size/stride;
            planes[i] = (Plane){ (uint8_t *)d->data + c->offset, stride,
                                 (c->flags & SPA_CHUNK_FLAG_EMPTY) != 0 };
        } else {
            c->offset = c->size = c->flags = 0;
            c->stride = (int32_t)step;
            uint32_t capacity = d->maxsize / step;
            if (n > capacity) n = capacity;
            planes[i] = (Plane){ d->data, step, false };
        }
    }
    if (!e->input) {
        uint64_t request = pb->requested ? pb->requested : Q;
        if (request < n) n = (uint32_t)request;
        for (uint32_t i = 0; i < b->n_datas; ++i) {
            b->datas[i].chunk->size = n*step;
            memset(planes[i].data, 0, n*step);
        }
        pb->size = n;
    }
    if (!n) return true;
    uint32_t l = e->first, r = e->stereo ? e->second : e->first;
    Plane a = planes[planar ? l : 0], z = planes[planar ? r : 0];
    if (!planar) { a.data += l*sizeof(float); z.data += r*sizeof(float); }
    transfer(e, a, z, n, pts);
    return true;
}

/* RT entry: no allocation, waits, locks, logging or runtime callbacks. */
static void process(void *data) {
    Endpoint *e = data;
    if (!e->input) {
        struct pw_buffer *b = pw.stream_dequeue_buffer(e->stream);
        if (!b) { xrun(e); return; }
        if (!buffers(e, b, 0)) { e->offset = 0; xrun(e); }
        if (pw.stream_queue_buffer(e->stream, b) < 0) xrun(e);
        return;
    }
    struct pw_buffer *batch[16];
    uint32_t frames[16];
    bool has_own[16];
    int64_t pts[16];
    unsigned seen = 0;
    for (; seen < 16; ++seen) {
        struct pw_buffer *b = pw.stream_dequeue_buffer(e->stream);
        if (!b) break;
        batch[seen] = b;
    }
    if (!seen) { xrun(e); return; }
    if (e->filtered_desktop || e->filtered_app) {
        uint64_t fg = atomic_load_explicit(&e->flush_gen, memory_order_acquire);
        if (fg != e->rt_flush_gen) { e->offset = 0; e->rt_flush_gen = fg; }
        bool allow_capture = atomic_load_explicit(&e->dg_safe, memory_order_acquire) ||
            (e->filtered_app && atomic_load_explicit(&e->dg_pending, memory_order_acquire));
        if (!allow_capture) {
            e->offset = 0;
            for (unsigned i = 0; i < seen; ++i) {
                if (pw.stream_queue_buffer(e->stream, batch[i]) < 0) xrun(e);
            }
            return;
        }
    }
    struct pw_time t = {0};
    bool have_time = !pw.stream_get_time_n(e->stream, &t, sizeof(t));
    bool need_cycle = false;
    for (unsigned i = 0; i < seen; ++i) {
        frames[i] = input_frames(e, batch[i]);
        has_own[i] = false;
        pts[i] = 0;
#if PW_CHECK_VERSION(1, 0, 5)
        /* pw_buffer.time is this buffer's own graph-cycle timestamp, even when
         * several cycles queued before one callback. */
        if (has_buf_time && batch[i]->time > 0) {
            pts[i] = apply_pw_delay(batch[i]->time, &t, have_time);
            has_own[i] = true;
            continue;
        }
#endif
        need_cycle = true;
    }
    if (need_cycle) {
        int64_t cycle_pts = (have_time && t.now > 0)
            ? apply_pw_delay((uint64_t)t.now, &t, true)
            : (int64_t)blood_pw_now();
        stamp_burst(cycle_pts, frames, has_own, pts, seen);
    }
    for (unsigned i = 0; i < seen; ++i) {
        if (!buffers(e, batch[i], pts[i])) {
            e->offset = 0;
            xrun(e);
        }
        if (pw.stream_queue_buffer(e->stream, batch[i]) < 0) xrun(e);
    }
}

static void signal_error(Endpoint *e) {
    atomic_store(&e->broken, true);
    pw.thread_loop_signal(e->loop, false);
}

static void dg_reconcile(Endpoint *e);
static bool dg_is_proxy(const DesktopGraph *dg, uint32_t proxy_id);

static void state(void *data, enum pw_stream_state old, enum pw_stream_state current, const char *error) {
    (void)error;
    Endpoint *e = data;
    e->streaming = current == PW_STREAM_STATE_STREAMING;
    e->paused = current == PW_STREAM_STATE_PAUSED;
    if (current == PW_STREAM_STATE_ERROR ||
        (current == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) {
        signal_error(e);
    } else {
        if ((e->filtered_desktop || e->filtered_app) && (e->streaming || e->paused)) dg_reconcile(e);
        pw.thread_loop_signal(e->loop, false);
    }
}

static void core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq; (void)message;
    Endpoint *e = data;
    if (e->filtered_desktop || e->want_app_id) {
        /* Benign removal race on vanished globals/proxies (matches Rust fatal_capture_error). */
        if (res == -ENOENT) return;
        if (id != PW_ID_CORE && dg_is_proxy(e->dg, id)) return;
    }
    if (id == PW_ID_CORE || res == -EPIPE || res == -ENODEV) signal_error(e);
}

static void done(void *data, uint32_t id, int seq) {
    Endpoint *e = data;
    if (id == PW_ID_CORE && e->seq == seq) {
        e->synced = true;
        pw.thread_loop_signal(e->loop, false);
    }
    if (id == PW_ID_CORE && (e->filtered_desktop || e->filtered_app) && e->dg && e->dg->unlink_hold && e->dg->unlink_seq == seq) {
        e->dg->unlink_hold = false;
        /* Drop any block pushed concurrently as dg_safe flipped to false. */
        atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
        dg_reconcile(e);
    }
}

static uint32_t number(const char *text, uint32_t fallback, uint32_t limit) {
    if (!text || !*text) return fallback;
    uint32_t x = 0;
    for (; *text; ++text) {
        unsigned digit = (unsigned)(*text - '0');
        if (digit > 9 || x > (limit - digit)/10) return fallback;
        x = x*10 + digit;
    }
    return x ? x : fallback;
}

static uint32_t parse_port_id(const char *text) {
    if (!text || !*text) return UINT32_MAX;
    uint32_t x = 0;
    for (; *text; ++text) {
        unsigned digit = (unsigned)(*text - '0');
        if (digit > 9 || x > (UINT32_MAX - 1u - digit)/10u) return UINT32_MAX;
        x = x*10u + digit;
    }
    return x;
}

static bool is_audio_dsp(const char *dsp) {
    return !dsp || !*dsp || strstr(dsp, "audio") != NULL;
}

static uint32_t parse_spa_channel(const char *s) {
    if (!s || !*s) return SPA_AUDIO_CHANNEL_UNKNOWN;
    static const struct { const char *name; uint32_t ch; } map[] = {
        {"MONO", SPA_AUDIO_CHANNEL_MONO}, {"FL", SPA_AUDIO_CHANNEL_FL},
        {"FR", SPA_AUDIO_CHANNEL_FR}, {"FC", SPA_AUDIO_CHANNEL_FC},
        {"LFE", SPA_AUDIO_CHANNEL_LFE}, {"SL", SPA_AUDIO_CHANNEL_SL},
        {"SR", SPA_AUDIO_CHANNEL_SR}, {"FLC", SPA_AUDIO_CHANNEL_FLC},
        {"FRC", SPA_AUDIO_CHANNEL_FRC}, {"RC", SPA_AUDIO_CHANNEL_RC},
        {"RL", SPA_AUDIO_CHANNEL_RL}, {"RR", SPA_AUDIO_CHANNEL_RR},
        {"TC", SPA_AUDIO_CHANNEL_TC}, {"TFL", SPA_AUDIO_CHANNEL_TFL},
        {"TFC", SPA_AUDIO_CHANNEL_TFC}, {"TFR", SPA_AUDIO_CHANNEL_TFR},
        {"TRL", SPA_AUDIO_CHANNEL_TRL}, {"TRC", SPA_AUDIO_CHANNEL_TRC},
        {"TRR", SPA_AUDIO_CHANNEL_TRR}, {"RLC", SPA_AUDIO_CHANNEL_RLC},
        {"RRC", SPA_AUDIO_CHANNEL_RRC}, {"FLW", SPA_AUDIO_CHANNEL_FLW},
        {"FRW", SPA_AUDIO_CHANNEL_FRW}, {"LFE2", SPA_AUDIO_CHANNEL_LFE2},
        {"FLH", SPA_AUDIO_CHANNEL_FLH}, {"FCH", SPA_AUDIO_CHANNEL_FCH},
        {"FRH", SPA_AUDIO_CHANNEL_FRH}, {"TFLC", SPA_AUDIO_CHANNEL_TFLC},
        {"TFRC", SPA_AUDIO_CHANNEL_TFRC}, {"TSL", SPA_AUDIO_CHANNEL_TSL},
        {"TSR", SPA_AUDIO_CHANNEL_TSR}, {"LLFE", SPA_AUDIO_CHANNEL_LLFE},
        {"LLFR", SPA_AUDIO_CHANNEL_LLFE}, {"RLFE", SPA_AUDIO_CHANNEL_RLFE},
        {"BC", SPA_AUDIO_CHANNEL_BC}, {"BLC", SPA_AUDIO_CHANNEL_BLC},
        {"BRC", SPA_AUDIO_CHANNEL_BRC},
    };
    for (size_t i = 0; i < sizeof(map)/sizeof(map[0]); ++i) {
        if (!strcmp(s, map[i].name)) return map[i].ch;
    }
    if (!strncmp(s, "AUX", 3) && s[3]) {
        uint32_t idx = 0;
        for (const char *p = s + 3; *p; ++p) {
            unsigned d = (unsigned)(*p - '0');
            if (d > 9 || idx > 64) return SPA_AUDIO_CHANNEL_UNKNOWN;
            idx = idx * 10 + d;
        }
        if (idx < SPA_AUDIO_MAX_CHANNELS) return SPA_AUDIO_CHANNEL_START_Aux + idx;
    }
    return SPA_AUDIO_CHANNEL_UNKNOWN;
}

enum { RK_SOURCE = 0, RK_SINK = 1, RK_MONITOR = 2, RK_APP = 3 };

static PortCount *port_count_for(Endpoint *e, uint32_t node_id, bool create) {
    for (size_t i = 0; i < e->port_len; ++i) {
        if (e->port_counts[i].node_id == node_id) return &e->port_counts[i];
    }
    if (!create || e->port_len >= 4096) return NULL;
    if (e->port_len == e->port_cap) {
        size_t ncap = e->port_cap ? e->port_cap * 2 : 64;
        if (ncap > 4096) ncap = 4096;
        PortCount *next = realloc(e->port_counts, ncap * sizeof(*next));
        if (!next) return NULL;
        e->port_counts = next;
        e->port_cap = ncap;
    }
    PortCount *pc = &e->port_counts[e->port_len++];
    *pc = (PortCount){ .node_id = node_id };
    return pc;
}

static uint32_t ports_for_kind(const PortCount *pc, uint8_t rkind) {
    if (!pc) return 0;
    if (rkind == RK_SINK) return pc->in_ports;
    if (rkind == RK_MONITOR) return pc->mon_ports ? pc->mon_ports : pc->in_ports;
    return pc->out_ports;
}

static uint8_t kind_code(const char *kind) {
    if (!strcmp(kind, "sink:")) return RK_SINK;
    if (!strcmp(kind, "monitor:")) return RK_MONITOR;
    if (!strcmp(kind, "app:")) return RK_APP;
    return RK_SOURCE;
}

static void apply_port_counts(Endpoint *e) {
    if (e->kind) {
        /* Only microphone sources (source:) preserve native multi-channel
         * positions; monitor: and app: stay <= 2 ch so PipeWire downmixes. */
        e->have_target_pos = false;
        if (e->target_id != PW_ID_ANY && !strcmp(e->kind, "source:")) {
            const PortCount *p = port_count_for(e, e->target_id, false);
            if (p && p->out_ports > 0 && p->out_ports <= SPA_AUDIO_MAX_CHANNELS) {
                uint32_t pc = p->out_ports;
                e->target_channels = pc;
                if (p->out_stored == pc) {
                    PortEntry sorted[SPA_AUDIO_MAX_CHANNELS];
                    memcpy(sorted, p->out_list, pc * sizeof(PortEntry));
                    /* Stable insertion sort by port.id (may be non-contiguous). */
                    for (uint32_t i = 1; i < pc; ++i) {
                        PortEntry cur = sorted[i];
                        uint32_t j = i;
                        while (j > 0 && sorted[j - 1].id > cur.id) {
                            sorted[j] = sorted[j - 1];
                            --j;
                        }
                        sorted[j] = cur;
                    }
                    bool all_known = true;
                    for (uint32_t i = 0; i < pc && all_known; ++i) {
                        if (sorted[i].ch == SPA_AUDIO_CHANNEL_UNKNOWN ||
                            (pc > 1 && sorted[i].id == UINT32_MAX)) {
                            all_known = false;
                            break;
                        }
                        for (uint32_t k = 0; k < i; ++k) {
                            if (sorted[k].ch == sorted[i].ch) { all_known = false; break; }
                        }
                    }
                    if (all_known) {
                        for (uint32_t i = 0; i < pc; ++i) e->target_pos[i] = sorted[i].ch;
                        e->have_target_pos = true;
                    }
                }
            }
        }
        return;
    }
    size_t limit = e->count < e->cap ? e->count : e->cap;
    for (size_t i = 0; i < limit; ++i) {
        uint8_t rk = e->row_kinds[i];
        uint32_t pc = ports_for_kind(port_count_for(e, e->row_nodes[i], false), rk);
        if (pc > 0 && pc <= SPA_AUDIO_MAX_CHANNELS) e->rows[i].channels = pc;
        if (e->row_names) {
            const char *rn = e->row_names + i * 512;
            if (rk == RK_SOURCE && e->default_source[0] && !strcmp(rn, e->default_source))
                e->rows[i].preferred = 1;
            else if ((rk == RK_SINK || rk == RK_MONITOR) && e->default_sink[0] && !strcmp(rn, e->default_sink))
                e->rows[i].preferred = 1;
        }
    }
}

/* Decide stream channel count, positions and whether to set stream.dont-remix.
 * Returns false if a non-source input asks for more than 2 channels. */
static bool plan_stream_layout(Endpoint *e, struct spa_audio_info_raw *info, bool *dont_remix) {
    *dont_remix = false;
    bool is_source = e->input && e->kind && !strcmp(e->kind, "source:");
    if (e->input && e->kind && !is_source && e->channels > 2) return false;
    if (is_source && e->have_target_pos &&
        e->target_channels >= e->channels && e->target_channels <= SPA_AUDIO_MAX_CHANNELS) {
        e->channels = e->target_channels;
        *dont_remix = true;
    }
    *info = (struct spa_audio_info_raw){
        .format = SPA_AUDIO_FORMAT_F32P,
        .rate = RATE,
        .channels = e->channels,
        .position = { SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR },
    };
    if (*dont_remix) {
        memcpy(info->position, e->target_pos, e->channels * sizeof(uint32_t));
    } else if (e->channels == 1) {
        info->position[0] = SPA_AUDIO_CHANNEL_MONO;
    } else if (e->channels > 2) {
        info->flags = SPA_AUDIO_FLAG_UNPOSITIONED;
    }
    return true;
}

static void dg_copy_str(char *dst, size_t cap, const char *src) {
    if (!cap) return;
    dst[0] = '\0';
    if (!src) return;
    size_t n = strnlen(src, cap - 1);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static void dg_retire_proxy(DesktopGraph *dg, uint32_t proxy_id) {
    if (!dg || !proxy_id || proxy_id == PW_ID_ANY) return;
    for (size_t i = 0; i < dg->n_retired; ++i)
        if (dg->retired[i] == proxy_id) return;
    if (dg->n_retired >= DG_MAX_RETIRED) return;
    if (dg->n_retired == dg->cap_retired) {
        size_t ncap = dg->cap_retired ? dg->cap_retired * 2 : 64;
        if (ncap > DG_MAX_RETIRED) ncap = DG_MAX_RETIRED;
        uint32_t *next = realloc(dg->retired, ncap * sizeof(*next));
        if (!next) return;
        dg->retired = next;
        dg->cap_retired = ncap;
    }
    dg->retired[dg->n_retired++] = proxy_id;
}

static bool dg_is_proxy(const DesktopGraph *dg, uint32_t proxy_id) {
    if (!dg || !proxy_id || proxy_id == PW_ID_ANY) return false;
    for (size_t i = 0; i < dg->n_owned; ++i)
        if (dg->owned[i]->proxy_id == proxy_id) return true;
    for (size_t i = 0; i < dg->n_nodes; ++i)
        if (dg->nodes[i]->proxy_id == proxy_id) return true;
    for (size_t i = 0; i < dg->n_clients; ++i)
        if (dg->clients[i]->proxy_id == proxy_id) return true;
    for (size_t i = 0; i < dg->n_retired; ++i)
        if (dg->retired[i] == proxy_id) return true;
    return false;
}

static size_t dg_find_node_idx(const DesktopGraph *dg, uint32_t id) {
    for (size_t i = 0; i < dg->n_nodes; ++i)
        if (dg->nodes[i]->id == id) return i;
    return SIZE_MAX;
}

static DgNode *dg_find_node(const DesktopGraph *dg, uint32_t id) {
    size_t i = dg_find_node_idx(dg, id);
    return i == SIZE_MAX ? NULL : dg->nodes[i];
}

static DgClient *dg_find_client(const DesktopGraph *dg, uint32_t id) {
    for (size_t i = 0; i < dg->n_clients; ++i)
        if (dg->clients[i]->id == id) return dg->clients[i];
    return NULL;
}

static const DgPort *dg_find_port(const DesktopGraph *dg, uint32_t id) {
    for (size_t i = 0; i < dg->n_ports; ++i)
        if (dg->ports[i].id == id) return &dg->ports[i];
    return NULL;
}

static bool dg_node_is_own(const DgNode *n, const DgClient *c, uint32_t self_pid) {
    if (n->has_instance) return n->own_instance;
    if (c && c->has_instance) return c->own_instance;
    uint32_t pid = n->pid ? n->pid : (c ? c->pid : 0);
    return pid != 0 && pid == self_pid;
}

enum { DG_APP_EXTERNAL = 0, DG_APP_OWN = 1, DG_APP_UNKNOWN = 2 };

/* Direct Node/Client identity check for app: enumeration and open. Unrelated
 * graph overflow does not reject a node whose own node and client are known. */
static int dg_app_direct_status(const DesktopGraph *dg, uint32_t node_id, uint32_t self_pid) {
    if (!dg) return DG_APP_UNKNOWN;
    const DgNode *n = dg_find_node(dg, node_id);
    if (!n || !n->informed) return DG_APP_UNKNOWN;
    const DgClient *c = (n->client_id != PW_ID_ANY) ? dg_find_client(dg, n->client_id) : NULL;
    if (n->client_id != PW_ID_ANY && (!c || !c->informed)) return DG_APP_UNKNOWN;
    return dg_node_is_own(n, c, self_pid) ? DG_APP_OWN : DG_APP_EXTERNAL;
}

static bool dg_app_direct_allowed(const DesktopGraph *dg, uint32_t node_id, uint32_t self_pid) {
    return dg_app_direct_status(dg, node_id, self_pid) == DG_APP_EXTERNAL;
}

static bool dg_node_is_leaf(const DgNode *n) {
    return n && n->informed && n->n_input_known && n->n_input_ports == 0 &&
           !n->link_group[0] && !(n->is_virtual && n->group[0]);
}

/* Explicit node.link-group takes precedence so independent filter chains that
 * share a scheduling node.group are not conflated. Without node.link-group,
 * fall back to virtual node.group only within the same client and process. */
static bool dg_nodes_paired(const DgNode *n, const DgNode *m) {
    if (n->link_group[0] || m->link_group[0]) {
        return n->link_group[0] && m->link_group[0] && !strcmp(n->link_group, m->link_group);
    }
    if (!n->is_virtual || !m->is_virtual || !n->group[0] || strcmp(n->group, m->group)) {
        return false;
    }
    if (n->client_id != m->client_id) return false;
    if (n->pid && m->pid && n->pid != m->pid) return false;
    return true;
}

/* Walk routes and paired loopback/filter-chain nodes upstream from `start`
 * using indexed visited state sized to DG_MAX_NODES. Missing nodes, uninformed
 * nodes/clients on the walked branch, and registry overflow return
 * `pending = true`. When `strict_uninformed` is false, unrelated uninformed
 * nodes that are neither linked into the branch nor paired with it are ignored. */
static void dg_upstream_ownership_ex(const DesktopGraph *dg, uint32_t start, uint32_t self_pid,
                                     bool strict_uninformed, bool *out_own, bool *out_pending) {
    if (!dg || dg->overflow || dg->n_nodes > DG_MAX_NODES) {
        *out_own = false; *out_pending = true; return;
    }
    size_t start_idx = dg_find_node_idx(dg, start);
    if (start_idx == SIZE_MAX) {
        *out_own = false; *out_pending = true; return;
    }
    uint8_t seen[DG_MAX_NODES] = {0};
    uint16_t stack[DG_MAX_NODES];
    size_t sp = 0;
    bool pending = false;
    seen[start_idx] = 1;
    stack[sp++] = (uint16_t)start_idx;
    while (sp > 0) {
        const DgNode *n = dg->nodes[stack[--sp]];
        const DgClient *c = (n->client_id != PW_ID_ANY) ? dg_find_client(dg, n->client_id) : NULL;
        if (!n->informed || (n->client_id != PW_ID_ANY && (!c || !c->informed))) {
            pending = true;
        } else if (dg_node_is_own(n, c, self_pid)) {
            *out_own = true;
            *out_pending = false;
            return;
        }
        if (n->informed && (n->link_group[0] || (n->is_virtual && n->group[0]))) {
            for (size_t i = 0; i < dg->n_nodes; ++i) {
                if (seen[i]) continue;
                const DgNode *m = dg->nodes[i];
                if (!m->informed && !dg_nodes_paired(n, m)) {
                    if (strict_uninformed) pending = true;
                    continue;
                }
                if (dg_nodes_paired(n, m)) {
                    seen[i] = 1;
                    stack[sp++] = (uint16_t)i;
                }
            }
        }
        for (size_t i = 0; i < dg->n_routes; ++i) {
            if (dg->routes[i].in_node != n->id) continue;
            size_t idx = dg_find_node_idx(dg, dg->routes[i].out_node);
            if (idx == SIZE_MAX) {
                pending = true;
            } else if (!seen[idx]) {
                seen[idx] = 1;
                stack[sp++] = (uint16_t)idx;
            }
        }
    }
    *out_own = false;
    *out_pending = pending;
}

static void dg_upstream_ownership(const DesktopGraph *dg, uint32_t start, uint32_t self_pid,
                                  bool *out_own, bool *out_pending) {
    dg_upstream_ownership_ex(dg, start, self_pid, true, out_own, out_pending);
}

static bool dg_check_overflow_cap_routes(const DesktopGraph *dg, const DgRoute *list, size_t count,
                                         uint32_t target_id, uint32_t cap_id, uint32_t self_pid,
                                         bool *out_own, bool *out_pending, bool *out_overflow) {
    for (size_t i = 0; i < count; ++i) {
        const DgRoute *r = &list[i];
        if (r->in_node != cap_id || r->out_node == target_id) continue;
        int st = dg_app_direct_status(dg, r->out_node, self_pid);
        if (st == DG_APP_OWN) { *out_own = true; return false; }
        if (st != DG_APP_EXTERNAL || !dg_node_is_leaf(dg_find_node(dg, r->out_node))) {
            *out_pending = true;
            *out_overflow = true;
            return false;
        }
    }
    return true;
}

/* Check the selected app target and every node currently linked into the
 * capture stream while local playback is open. Direct leaf apps (zero input
 * ports, no virtual group) cannot receive upstream monitor audio, so unrelated
 * registry overflow does not silence them while links into cap_id remain
 * completely tracked and safe. */
static void dg_app_capture_ownership(const DesktopGraph *dg, uint32_t target_id, uint32_t cap_id,
                                     uint32_t self_pid, bool *out_own, bool *out_pending, bool *out_overflow) {
    *out_own = false;
    *out_pending = false;
    *out_overflow = false;
    if (!dg) { *out_pending = true; *out_overflow = true; return; }
    if (target_id == PW_ID_ANY) { *out_pending = true; return; }
    if (dg->overflow) {
        if (dg->in_cap_overflow) { *out_pending = true; *out_overflow = true; return; }
        int st = dg_app_direct_status(dg, target_id, self_pid);
        if (st == DG_APP_OWN) { *out_own = true; return; }
        if (st != DG_APP_EXTERNAL || !dg_node_is_leaf(dg_find_node(dg, target_id))) {
            *out_pending = true;
            *out_overflow = true;
            return;
        }
        if (cap_id != PW_ID_ANY && cap_id != 0) {
            if (!dg_check_overflow_cap_routes(dg, dg->routes, dg->n_routes, target_id, cap_id, self_pid,
                                              out_own, out_pending, out_overflow)) return;
            if (!dg_check_overflow_cap_routes(dg, dg->in_cap, dg->n_in_cap, target_id, cap_id, self_pid,
                                              out_own, out_pending, out_overflow)) return;
        } else if (dg->n_in_cap > 0) {
            *out_pending = true;
        }
        return;
    }
    bool own = false, pending = false;
    dg_upstream_ownership_ex(dg, target_id, self_pid, false, &own, &pending);
    if (!own && cap_id != PW_ID_ANY && cap_id != 0) {
        for (size_t i = 0; i < dg->n_routes; ++i) {
            const DgRoute *r = &dg->routes[i];
            if (r->in_node != cap_id || r->out_node == target_id) continue;
            bool r_own = false, r_pend = false;
            dg_upstream_ownership_ex(dg, r->out_node, self_pid, false, &r_own, &r_pend);
            if (r_own) { own = true; pending = false; break; }
            if (r_pend) pending = true;
        }
    }
    *out_own = own;
    *out_pending = pending;
}

static bool dg_sink_layout_ok(const DgPort *const *ports, size_t count) {
    if (count == 0) return false;
    bool standard = true;
    for (size_t i = 0; i < count; ++i) {
        const char *ch = ports[i]->channel;
        if (strcmp(ch, "MONO") && strcmp(ch, "FL") && strcmp(ch, "FR")) { standard = false; break; }
    }
    if (standard) return true;
    if (count > 2) return false;
    for (size_t i = 0; i < count; ++i) {
        const char *ch = ports[i]->channel;
        if (strcmp(ch, "AUX0") && strcmp(ch, "AUX1")) return false;
    }
    return true;
}

static void dg_destroy_owned(DesktopGraph *dg, DgOwnedLink *ol) {
    if (!ol) return;
    if (ol->proxy) {
        dg_retire_proxy(dg, ol->proxy_id);
        if (ol->link_listening) spa_hook_remove(&ol->link_hook);
        if (ol->listening) spa_hook_remove(&ol->hook);
        pw.proxy_destroy(ol->proxy);
    }
    free(ol);
}

static void dg_drop_all_owned(DesktopGraph *dg) {
    for (size_t i = 0; i < dg->n_owned; ++i) dg_destroy_owned(dg, dg->owned[i]);
    dg->n_owned = 0;
}

static void dg_destroy(DesktopGraph *dg, struct pw_thread_loop *loop) {
    if (!dg) return;
    if (dg->retry_timer && loop) {
        pw_loop_destroy_source(pw.thread_loop_get_loop(loop), dg->retry_timer);
        dg->retry_timer = NULL;
    }
    dg_drop_all_owned(dg);
    free(dg->owned);
    for (size_t i = 0; i < dg->n_nodes; ++i) {
        DgNode *n = dg->nodes[i];
        if (n->proxy) {
            if (n->listening) spa_hook_remove(&n->hook);
            pw.proxy_destroy(n->proxy);
        }
        free(n);
    }
    free(dg->nodes);
    for (size_t i = 0; i < dg->n_clients; ++i) {
        DgClient *c = dg->clients[i];
        if (c->proxy) {
            if (c->listening) spa_hook_remove(&c->hook);
            pw.proxy_destroy(c->proxy);
        }
        free(c);
    }
    free(dg->clients);
    free(dg->ports);
    free(dg->routes);
    free(dg->fails);
    free(dg->retired);
    free(dg);
}

static void dg_timer_cb(void *data, uint64_t expirations) {
    (void)expirations;
    Endpoint *e = data;
    if (e && (e->filtered_desktop || e->filtered_app)) dg_reconcile(e);
}

static void dg_schedule_retry_ms(Endpoint *e, uint64_t delay_ms) {
    DesktopGraph *dg = e ? e->dg : NULL;
    if (!dg || !e->loop || atomic_load(&e->broken)) return;
    struct pw_loop *l = pw.thread_loop_get_loop(e->loop);
    if (!l) return;
    if (!dg->retry_timer) {
        dg->retry_timer = pw_loop_add_timer(l, dg_timer_cb, e);
        if (!dg->retry_timer) return;
    }
    if (delay_ms == 0) delay_ms = 1;
    struct timespec val = {
        .tv_sec = (time_t)(delay_ms / 1000u),
        .tv_nsec = (long)((delay_ms % 1000u) * 1000000u),
    };
    pw_loop_update_timer(l, dg->retry_timer, &val, NULL, false);
}

static uint64_t dg_backoff_ns(uint32_t count) {
    if (count <= 1) return 100000000ULL;
    if (count == 2) return 200000000ULL;
    if (count == 3) return 400000000ULL;
    if (count == 4) return 800000000ULL;
    return 2000000000ULL;
}

static DgLinkFail *dg_find_fail(DesktopGraph *dg, uint32_t on, uint32_t op, uint32_t in_n, uint32_t ip) {
    for (size_t i = 0; i < dg->n_fails; ++i) {
        DgLinkFail *f = &dg->fails[i];
        if (f->out_node == on && f->out_port == op && f->in_node == in_n && f->in_port == ip) return f;
    }
    return NULL;
}

static uint64_t dg_note_fail(DesktopGraph *dg, uint32_t on, uint32_t op, uint32_t in_n, uint32_t ip, uint64_t now_ns) {
    DgLinkFail *f = dg_find_fail(dg, on, op, in_n, ip);
    if (!f) {
        if (dg->n_fails >= DG_MAX_LINKS) return now_ns + 500000000ULL;
        if (dg->n_fails == dg->cap_fails) {
            size_t ncap = dg->cap_fails ? dg->cap_fails * 2 : 16;
            if (ncap > DG_MAX_LINKS) ncap = DG_MAX_LINKS;
            DgLinkFail *next = realloc(dg->fails, ncap * sizeof(*next));
            if (!next) return now_ns + 500000000ULL;
            dg->fails = next;
            dg->cap_fails = ncap;
        }
        f = &dg->fails[dg->n_fails++];
        *f = (DgLinkFail){ .out_node = on, .out_port = op, .in_node = in_n, .in_port = ip };
    }
    if (f->count < UINT32_MAX) ++f->count;
    f->next_ns = now_ns + dg_backoff_ns(f->count);
    return f->next_ns;
}

static void dg_clear_fail(DesktopGraph *dg, uint32_t on, uint32_t op, uint32_t in_n, uint32_t ip) {
    for (size_t i = 0; i < dg->n_fails; ++i) {
        DgLinkFail *f = &dg->fails[i];
        if (f->out_node == on && f->out_port == op && f->in_node == in_n && f->in_port == ip) {
            dg->fails[i] = dg->fails[--dg->n_fails];
            return;
        }
    }
}

static void dg_link_error(void *data, int seq, int res, const char *message) {
    (void)seq; (void)res; (void)message;
    DgOwnedLink *ol = data;
    ol->failed = true;
    ol->negotiated = false;
    dg_schedule_retry_ms(ol->owner, 10);
}

static void dg_link_removed(void *data) {
    DgOwnedLink *ol = data;
    ol->failed = true;
    ol->negotiated = false;
    dg_schedule_retry_ms(ol->owner, 10);
}

static const struct pw_proxy_events dg_link_proxy_events = {
    .version = PW_VERSION_PROXY_EVENTS,
    .removed = dg_link_removed,
    .error = dg_link_error,
};

static void dg_link_info(void *data, const struct pw_link_info *info) {
    DgOwnedLink *ol = data;
    if (!info) return;
    if (info->state == PW_LINK_STATE_ERROR) {
        ol->failed = true;
        ol->negotiated = false;
        dg_schedule_retry_ms(ol->owner, 10);
        return;
    }
    bool neg = (info->state == PW_LINK_STATE_PAUSED || info->state == PW_LINK_STATE_ACTIVE);
    if (neg != ol->negotiated) {
        ol->negotiated = neg;
        dg_schedule_retry_ms(ol->owner, 1);
    }
}

static const struct pw_link_events dg_link_events = {
    .version = PW_VERSION_LINK_EVENTS,
    .info = dg_link_info,
};

static void dg_invalidate(Endpoint *e, uint32_t warn_mask) {
    DesktopGraph *dg = e->dg;
    atomic_store_explicit(&e->dg_safe, false, memory_order_release);
    if (dg->n_owned > 0) atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
    dg_drop_all_owned(dg);
    dg->graph_ready = false;
    e->filtered_ready = false;
    atomic_store_explicit(&e->warnings, warn_mask, memory_order_relaxed);
}

static void dg_reconcile_app(Endpoint *e) {
    DesktopGraph *dg = e->dg;
    if (!e->filtered_app || !dg || dg->in_reconcile || !e->stream || !e->core || atomic_load(&e->broken)) return;
    dg->in_reconcile = true;

    uint64_t now_ns = mono_ns();
    if (dg->unlink_hold && now_ns >= dg->unlink_deadline_ns) {
        dg->unlink_hold = false;
        atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
    }

    uint32_t cap_id = pw.stream_get_node_id(e->stream);
    if (cap_id != PW_ID_ANY && cap_id != 0 && dg->n_in_cap > 0) {
        size_t ck = 0;
        for (size_t i = 0; i < dg->n_in_cap; ++i)
            if (dg->in_cap[i].in_node == cap_id) dg->in_cap[ck++] = dg->in_cap[i];
        dg->n_in_cap = ck;
    }

    bool playback_open = atomic_load_explicit(&active_outputs, memory_order_acquire) > 0;
    if (playback_open) {
        uint32_t self_pid = (uint32_t)getpid();
        bool own = false, pending = false, overflow = false;
        dg_app_capture_ownership(dg, e->target_id, cap_id, self_pid, &own, &pending, &overflow);
        if (overflow || own) {
            /* Clear dg_pending and dg_safe before advancing flush_gen so process()
             * either stops or stamps a racing block with the revoked generation. */
            atomic_store_explicit(&e->dg_pending, false, memory_order_release);
            atomic_store_explicit(&e->dg_safe, false, memory_order_release);
            atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
            dg->app_was_own = true;
            dg->app_was_pending = false;
            dg->pending_lost = false;
            dg->unlink_hold = false;
            uint32_t warn_mask = overflow ? PW_WARN_GRAPH_OVERFLOW : 0;
            if (!overflow) {
                const DgNode *tn = (e->target_id != PW_ID_ANY) ? dg_find_node(dg, e->target_id) : NULL;
                const DgClient *tc = (tn && tn->client_id != PW_ID_ANY) ? dg_find_client(dg, tn->client_id) : NULL;
                if (!tn || !dg_node_is_own(tn, tc, self_pid)) warn_mask = PW_WARN_SKIPPED_FILTER;
            }
            atomic_store_explicit(&e->warnings, warn_mask, memory_order_relaxed);
            dg->in_reconcile = false;
            return;
        }
        if (pending) {
            if (dg->pending_lost) {
                dg->pending_lost = false;
                dg->app_was_own = true;
                atomic_store_explicit(&e->dg_pending, false, memory_order_release);
                atomic_store_explicit(&e->dg_safe, false, memory_order_release);
                atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
            } else if (!dg->app_was_own && !dg->unlink_hold) {
                /* Keep enqueueing into the bounded ring while holding delivery
                 * back until the uninformed node on this branch is classified. */
                atomic_store_explicit(&e->dg_pending, true, memory_order_release);
                atomic_store_explicit(&e->dg_safe, false, memory_order_release);
                dg->app_was_pending = true;
            } else {
                atomic_store_explicit(&e->dg_pending, false, memory_order_release);
                atomic_store_explicit(&e->dg_safe, false, memory_order_release);
            }
            dg->in_reconcile = false;
            return;
        }
    }

    if (dg->app_was_pending) {
        dg->app_was_pending = false;
        if (dg->pending_lost || !playback_open) dg->app_was_own = true;
        dg->pending_lost = false;
    }

    if (dg->app_was_own) {
        /* Hold delivery and discard revoked blocks until the server confirms
         * the graph change after an own-upstream or lost-pending branch clears. */
        dg->app_was_own = false;
        atomic_store_explicit(&e->dg_pending, false, memory_order_release);
        atomic_store_explicit(&e->dg_safe, false, memory_order_release);
        atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
        int seq = pw_core_sync(e->core, PW_ID_CORE, 0);
        if (seq >= 0) {
            dg->unlink_hold = true;
            dg->unlink_seq = seq;
            dg->unlink_deadline_ns = now_ns + DG_UNLINK_HOLD_NS;
        }
    }
    if (dg->unlink_hold) {
        uint64_t delay_ms = dg->unlink_deadline_ns > now_ns
            ? (dg->unlink_deadline_ns - now_ns + 999999ULL) / 1000000ULL : 1u;
        dg_schedule_retry_ms(e, delay_ms);
    }

    atomic_store_explicit(&e->warnings, 0, memory_order_relaxed);
    if (!dg->unlink_hold) {
        atomic_store_explicit(&e->dg_safe, true, memory_order_release);
        atomic_store_explicit(&e->dg_pending, false, memory_order_release);
    } else {
        atomic_store_explicit(&e->dg_pending, false, memory_order_release);
        atomic_store_explicit(&e->dg_safe, false, memory_order_release);
    }
    dg->in_reconcile = false;
}

static void dg_reconcile(Endpoint *e) {
    if (e->filtered_app) { dg_reconcile_app(e); return; }
    DesktopGraph *dg = e->dg;
    if (!e->filtered_desktop || !dg || dg->in_reconcile || !e->stream || !e->core || atomic_load(&e->broken)) return;
    uint32_t cap_id = pw.stream_get_node_id(e->stream);
    if (cap_id == PW_ID_ANY || cap_id == 0) return;
    dg->in_reconcile = true;

    if (dg->overflow) {
        dg_invalidate(e, PW_WARN_GRAPH_OVERFLOW);
        dg->in_reconcile = false;
        if (!dg->started) signal_error(e);
        return;
    }

    const DgNode *sink = NULL;
    for (size_t i = 0; i < dg->n_nodes; ++i) {
        const DgNode *n = dg->nodes[i];
        if (!n->is_sink) continue;
        if (e->target[0]) {
            if (!strcmp(n->name, e->target) || (n->serial[0] && !strcmp(n->serial, e->target))) {
                sink = n;
                break;
            }
        } else if (e->default_sink[0] && !strcmp(n->name, e->default_sink)) {
            sink = n;
            break;
        }
    }
    if (!sink) {
        dg_invalidate(e, 0);
        dg->in_reconcile = false;
        return;
    }

    const DgPort *sink_ports[SPA_AUDIO_MAX_CHANNELS];
    size_t n_sink_ports = 0;
    const DgPort *cap_ports[8];
    size_t n_cap_ports = 0;
    for (size_t i = 0; i < dg->n_ports; ++i) {
        const DgPort *p = &dg->ports[i];
        if (!p->input || p->is_monitor) continue;
        if (p->node_id == sink->id && n_sink_ports < SPA_AUDIO_MAX_CHANNELS)
            sink_ports[n_sink_ports++] = p;
        else if (p->node_id == cap_id && n_cap_ports < 8)
            cap_ports[n_cap_ports++] = p;
    }
    /* Drop any stale links from a previous sink while the new sink is incomplete. */
    if (n_sink_ports == 0 || !sink->n_input_known || n_sink_ports < sink->n_input_ports) {
        dg_invalidate(e, 0);
        dg->in_reconcile = false;
        return;
    }
    if (!dg_sink_layout_ok(sink_ports, n_sink_ports)) {
        dg->unsupported_sink = true;
        dg_invalidate(e, PW_WARN_UNSUPPORTED_SINK);
        dg->in_reconcile = false;
        if (!dg->started) signal_error(e);
        return;
    }
    dg->unsupported_sink = false;

    uint32_t warn_mask = 0;
    DgRoute desired[DG_MAX_LINKS];
    size_t n_desired = 0;
    bool all_informed = true;
    uint32_t self_pid = (uint32_t)getpid();
    for (size_t i = 0; i < dg->n_routes; ++i) {
        const DgRoute *r = &dg->routes[i];
        if (r->in_node != sink->id || r->out_node == cap_id) continue;
        const DgNode *out_n = dg_find_node(dg, r->out_node);
        if (!out_n) { all_informed = false; continue; }
        bool own = false, pending = false;
        dg_upstream_ownership(dg, r->out_node, self_pid, &own, &pending);
        if (own) {
            const DgClient *out_c = (out_n->client_id != PW_ID_ANY) ? dg_find_client(dg, out_n->client_id) : NULL;
            if (!dg_node_is_own(out_n, out_c, self_pid)) warn_mask |= PW_WARN_SKIPPED_FILTER;
            continue;
        }
        if (pending) { all_informed = false; continue; }
        const DgPort *sp = dg_find_port(dg, r->in_port);
        if (!sp) { all_informed = false; continue; }
        for (size_t k = 0; k < n_cap_ports; ++k) {
            const DgPort *cp = cap_ports[k];
            bool matched = false;
            if (!strcmp(sp->channel, "MONO")) matched = true;
            else if (!strcmp(sp->channel, "AUX0")) matched = (n_sink_ports == 1 || !strcmp(cp->channel, "FL"));
            else if (!strcmp(sp->channel, "AUX1")) matched = !strcmp(cp->channel, "FR");
            else matched = !strcmp(sp->channel, cp->channel);
            if (!matched) continue;
            bool dup = false;
            for (size_t d = 0; d < n_desired; ++d) {
                if (desired[d].out_node == r->out_node && desired[d].out_port == r->out_port &&
                    desired[d].in_node == cap_id && desired[d].in_port == cp->id) {
                    dup = true;
                    break;
                }
            }
            if (!dup) {
                if (n_desired < DG_MAX_LINKS) {
                    desired[n_desired++] = (DgRoute){
                        .id = 0, .out_node = r->out_node, .out_port = r->out_port,
                        .in_node = cap_id, .in_port = cp->id,
                    };
                } else {
                    warn_mask |= PW_WARN_LINK_LOSS;
                }
            }
        }
    }

    uint64_t now_ns = mono_ns();
    uint64_t next_retry_ns = 0;
    if (dg->unlink_hold && now_ns >= dg->unlink_deadline_ns) {
        dg->unlink_hold = false;
        atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
    }
    bool dropped_unsafe = false;
    /* Drop timed-out, failed, or no-longer-desired owned links. */
    size_t keep = 0;
    for (size_t i = 0; i < dg->n_owned; ++i) {
        DgOwnedLink *ol = dg->owned[i];
        if (!ol->failed && !ol->negotiated && now_ns > ol->created_ns &&
            now_ns - ol->created_ns > 1500000000ULL) {
            ol->failed = true;
        }
        bool in_desired = false;
        for (size_t d = 0; d < n_desired; ++d) {
            if (ol->out_node == desired[d].out_node && ol->out_port == desired[d].out_port &&
                ol->in_node == desired[d].in_node && ol->in_port == desired[d].in_port) {
                in_desired = true;
                break;
            }
        }
        if (in_desired && !ol->failed) {
            if (ol->negotiated) dg_clear_fail(dg, ol->out_node, ol->out_port, ol->in_node, ol->in_port);
            dg->owned[keep++] = ol;
        } else {
            if (in_desired && ol->failed) {
                uint64_t due = dg_note_fail(dg, ol->out_node, ol->out_port, ol->in_node, ol->in_port, now_ns);
                if (!next_retry_ns || due < next_retry_ns) next_retry_ns = due;
            } else if (!in_desired) {
                bool u_own = false, u_pend = false;
                dg_upstream_ownership(dg, ol->out_node, self_pid, &u_own, &u_pend);
                if (u_own || u_pend) dropped_unsafe = true;
            }
            dg_destroy_owned(dg, ol);
        }
    }
    dg->n_owned = keep;
    if (dropped_unsafe) {
        /* Hold delivery and discard buffered blocks until the server confirms
         * the link destruction (bounded by DG_UNLINK_HOLD_NS). */
        atomic_store_explicit(&e->dg_safe, false, memory_order_release);
        atomic_fetch_add_explicit(&e->flush_gen, 1, memory_order_acq_rel);
        int seq = pw_core_sync(e->core, PW_ID_CORE, 0);
        if (seq >= 0) {
            dg->unlink_hold = true;
            dg->unlink_seq = seq;
            dg->unlink_deadline_ns = now_ns + DG_UNLINK_HOLD_NS;
        }
    }
    if (dg->unlink_hold && (!next_retry_ns || dg->unlink_deadline_ns < next_retry_ns)) {
        next_retry_ns = dg->unlink_deadline_ns;
    }

    /* Prune failure records for links no longer desired. */
    size_t fkeep = 0;
    for (size_t i = 0; i < dg->n_fails; ++i) {
        const DgLinkFail *f = &dg->fails[i];
        bool in_desired = false;
        for (size_t d = 0; d < n_desired; ++d) {
            if (f->out_node == desired[d].out_node && f->out_port == desired[d].out_port &&
                f->in_node == desired[d].in_node && f->in_port == desired[d].in_port) {
                in_desired = true;
                break;
            }
        }
        if (in_desired) dg->fails[fkeep++] = *f;
    }
    dg->n_fails = fkeep;

    /* Create missing desired links with bounded backoff. */
    bool all_negotiated = true;
    for (size_t d = 0; d < n_desired; ++d) {
        const DgOwnedLink *existing = NULL;
        for (size_t i = 0; i < dg->n_owned; ++i) {
            const DgOwnedLink *ol = dg->owned[i];
            if (ol->out_node == desired[d].out_node && ol->out_port == desired[d].out_port &&
                ol->in_node == desired[d].in_node && ol->in_port == desired[d].in_port) {
                existing = ol;
                break;
            }
        }
        if (existing) {
            if (!existing->negotiated) {
                all_negotiated = false;
                uint64_t due = now_ns + 200000000ULL;
                if (!next_retry_ns || due < next_retry_ns) next_retry_ns = due;
            }
            continue;
        }
        all_negotiated = false;
        DgLinkFail *fl = dg_find_fail(dg, desired[d].out_node, desired[d].out_port,
                                      desired[d].in_node, desired[d].in_port);
        if (fl && fl->count >= DG_LINK_WARN_AFTER) warn_mask |= PW_WARN_LINK_LOSS;
        if (fl && now_ns < fl->next_ns) {
            if (!next_retry_ns || fl->next_ns < next_retry_ns) next_retry_ns = fl->next_ns;
            continue;
        }
        if (dg->n_owned >= DG_MAX_LINKS) { warn_mask |= PW_WARN_LINK_LOSS; continue; }
        if (dg->n_owned == dg->cap_owned) {
            size_t ncap = dg->cap_owned ? dg->cap_owned * 2 : 16;
            if (ncap > DG_MAX_LINKS) ncap = DG_MAX_LINKS;
            DgOwnedLink **next = realloc(dg->owned, ncap * sizeof(*next));
            if (!next) {
                uint64_t due = dg_note_fail(dg, desired[d].out_node, desired[d].out_port,
                                            desired[d].in_node, desired[d].in_port, now_ns);
                if (!next_retry_ns || due < next_retry_ns) next_retry_ns = due;
                continue;
            }
            dg->owned = next;
            dg->cap_owned = ncap;
        }
        char s_on[16], s_op[16], s_in[16], s_ip[16];
        snprintf(s_on, sizeof(s_on), "%u", desired[d].out_node);
        snprintf(s_op, sizeof(s_op), "%u", desired[d].out_port);
        snprintf(s_in, sizeof(s_in), "%u", desired[d].in_node);
        snprintf(s_ip, sizeof(s_ip), "%u", desired[d].in_port);
        struct pw_properties *lp = pw.properties_new(
            PW_KEY_LINK_OUTPUT_NODE, s_on,
            PW_KEY_LINK_OUTPUT_PORT, s_op,
            PW_KEY_LINK_INPUT_NODE, s_in,
            PW_KEY_LINK_INPUT_PORT, s_ip,
            PW_KEY_OBJECT_LINGER, "false",
            PW_KEY_LINK_PASSIVE, "true",
            NULL);
        struct pw_proxy *proxy = lp ? pw_core_create_object(
            e->core, "link-factory", PW_TYPE_INTERFACE_Link, PW_VERSION_LINK, &lp->dict, 0) : NULL;
        if (lp) pw.properties_free(lp);
        DgOwnedLink *ol = proxy ? calloc(1, sizeof(*ol)) : NULL;
        if (!proxy || !ol) {
            if (proxy) { dg_retire_proxy(dg, pw.proxy_get_id(proxy)); pw.proxy_destroy(proxy); }
            free(ol);
            uint64_t due = dg_note_fail(dg, desired[d].out_node, desired[d].out_port,
                                        desired[d].in_node, desired[d].in_port, now_ns);
            if (!next_retry_ns || due < next_retry_ns) next_retry_ns = due;
            continue;
        }
        ol->out_node = desired[d].out_node;
        ol->out_port = desired[d].out_port;
        ol->in_node = desired[d].in_node;
        ol->in_port = desired[d].in_port;
        ol->created_ns = now_ns;
        ol->proxy = proxy;
        ol->proxy_id = pw.proxy_get_id(proxy);
        ol->owner = e;
        pw.proxy_add_listener(proxy, &ol->hook, &dg_link_proxy_events, ol);
        ol->listening = true;
        if (pw_link_add_listener((struct pw_link *)proxy, &ol->link_hook, &dg_link_events, ol) >= 0)
            ol->link_listening = true;
        dg->owned[dg->n_owned++] = ol;
        uint64_t due = now_ns + 200000000ULL;
        if (!next_retry_ns || due < next_retry_ns) next_retry_ns = due;
    }

    if (next_retry_ns) {
        uint64_t delay_ms = next_retry_ns > now_ns ? (next_retry_ns - now_ns + 999999ULL) / 1000000ULL : 1u;
        dg_schedule_retry_ms(e, delay_ms);
    }

    atomic_store_explicit(&e->warnings, warn_mask, memory_order_relaxed);
    atomic_store_explicit(&e->dg_safe, !dg->unlink_hold, memory_order_release);
    dg->graph_ready = (n_cap_ports == 2 && all_informed && all_negotiated);
    if (dg->graph_ready && (e->streaming || e->paused)) {
        e->filtered_ready = true;
        pw.thread_loop_signal(e->loop, false);
    }
    dg->in_reconcile = false;
}

static void dg_apply_node_props(DgNode *n, const struct spa_dict *props) {
    if (!props) return;
    const char *inst = spa_dict_lookup(props, "isocast.instance");
    if (inst && *inst) {
        n->has_instance = true;
        n->own_instance = strcmp(inst, pw_instance_id()) == 0;
    }
    uint32_t pid = number(spa_dict_lookup(props, PW_KEY_APP_PROCESS_ID), 0, UINT32_MAX);
    if (pid) n->pid = pid;
    const char *cid_s = spa_dict_lookup(props, PW_KEY_CLIENT_ID);
    if (cid_s && *cid_s) {
        uint32_t cid = parse_port_id(cid_s);
        if (cid != UINT32_MAX) n->client_id = cid;
    }
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    if (name && *name) dg_copy_str(n->name, sizeof(n->name), name);
    const char *serial = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
    if (serial && *serial) dg_copy_str(n->serial, sizeof(n->serial), serial);
    const char *lg = spa_dict_lookup(props, PW_KEY_NODE_LINK_GROUP);
    if (lg && *lg) dg_copy_str(n->link_group, sizeof(n->link_group), lg);
    const char *grp = spa_dict_lookup(props, PW_KEY_NODE_GROUP);
    if (grp && *grp) dg_copy_str(n->group, sizeof(n->group), grp);
    const char *virt = spa_dict_lookup(props, "node.virtual");
    if (virt && !strcmp(virt, "true")) n->is_virtual = true;
    const char *cls = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (cls && !strcmp(cls, "Audio/Sink")) n->is_sink = true;
    if (cls && !strcmp(cls, "Stream/Output/Audio")) n->is_app = true;
}

static void dg_node_info(void *data, const struct pw_node_info *info) {
    DgNode *n = data;
    if (!info) return;
    n->n_input_ports = info->n_input_ports;
    n->n_input_known = true;
    if (info->props) dg_apply_node_props(n, info->props);
    n->informed = true;
    if (n->owner->filtered_desktop || n->owner->filtered_app) dg_reconcile(n->owner);
}

static const struct pw_node_events dg_node_events = {
    .version = PW_VERSION_NODE_EVENTS, .info = dg_node_info,
};

static void dg_client_info(void *data, const struct pw_client_info *info) {
    DgClient *c = data;
    if (!info) return;
    if (info->props) {
        const char *inst = spa_dict_lookup(info->props, "isocast.instance");
        if (inst && *inst) {
            c->has_instance = true;
            c->own_instance = strcmp(inst, pw_instance_id()) == 0;
        }
        uint32_t pid = number(spa_dict_lookup(info->props, PW_KEY_APP_PROCESS_ID), 0, UINT32_MAX);
        if (pid) c->pid = pid;
    }
    c->informed = true;
    if (c->owner->filtered_desktop || c->owner->filtered_app) dg_reconcile(c->owner);
}

static const struct pw_client_events dg_client_events = {
    .version = PW_VERSION_CLIENT_EVENTS, .info = dg_client_info,
};

static void dg_mark_overflow(Endpoint *e) {
    if (!e->dg) return;
    e->dg->overflow = true;
    if (e->filtered_desktop || e->filtered_app) dg_reconcile(e);
}

static void dg_add_client(Endpoint *e, uint32_t id, const struct spa_dict *props) {
    DesktopGraph *dg = e->dg;
    if (!dg || dg_find_client(dg, id)) return;
    if (dg->n_clients >= DG_MAX_CLIENTS) { dg_mark_overflow(e); return; }
    if (dg->n_clients == dg->cap_clients) {
        size_t ncap = dg->cap_clients ? dg->cap_clients * 2 : 32;
        if (ncap > DG_MAX_CLIENTS) ncap = DG_MAX_CLIENTS;
        DgClient **next = realloc(dg->clients, ncap * sizeof(*next));
        if (!next) { dg_mark_overflow(e); return; }
        dg->clients = next;
        dg->cap_clients = ncap;
    }
    DgClient *c = calloc(1, sizeof(*c));
    if (!c) { dg_mark_overflow(e); return; }
    c->id = id;
    c->owner = e;
    if (props) {
        const char *inst = spa_dict_lookup(props, "isocast.instance");
        if (inst && *inst) { c->has_instance = true; c->own_instance = strcmp(inst, pw_instance_id()) == 0; }
        c->pid = number(spa_dict_lookup(props, PW_KEY_APP_PROCESS_ID), 0, UINT32_MAX);
    }
    struct pw_client *bound = pw_registry_bind(e->registry, id, PW_TYPE_INTERFACE_Client, PW_VERSION_CLIENT, 0);
    if (!bound) { free(c); dg_mark_overflow(e); return; }
    c->proxy = (struct pw_proxy *)bound;
    c->proxy_id = pw.proxy_get_id(c->proxy);
    if (pw_client_add_listener(bound, &c->hook, &dg_client_events, c) >= 0) c->listening = true;
    else { dg_retire_proxy(dg, c->proxy_id); pw.proxy_destroy(c->proxy); free(c); dg_mark_overflow(e); return; }
    dg->clients[dg->n_clients++] = c;
}

static bool dg_evict_non_app(DesktopGraph *dg) {
    for (size_t i = 0; i < dg->n_nodes; ++i) {
        DgNode *m = dg->nodes[i];
        if (m->is_app) continue;
        if (m->proxy) {
            dg_retire_proxy(dg, m->proxy_id);
            if (m->listening) spa_hook_remove(&m->hook);
            pw.proxy_destroy(m->proxy);
        }
        free(m);
        dg->nodes[i] = dg->nodes[--dg->n_nodes];
        return true;
    }
    return false;
}

static void dg_add_node_ex(Endpoint *e, uint32_t id, const struct spa_dict *props, bool app_prio, bool allow_extra) {
    DesktopGraph *dg = e->dg;
    if (!dg || dg_find_node(dg, id)) return;
    size_t limit = allow_extra ? (size_t)DG_MAX_NODES + 1 : (size_t)DG_MAX_NODES;
    if (dg->n_nodes >= DG_MAX_NODES) {
        dg_mark_overflow(e);
        if (!(app_prio && dg_evict_non_app(dg)) && dg->n_nodes >= limit) return;
    }
    if (dg->n_nodes == dg->cap_nodes) {
        size_t ncap = dg->cap_nodes ? dg->cap_nodes * 2 : 32;
        if (ncap > limit) ncap = limit;
        DgNode **next = realloc(dg->nodes, ncap * sizeof(*next));
        if (!next) { dg_mark_overflow(e); return; }
        dg->nodes = next;
        dg->cap_nodes = ncap;
    }
    DgNode *n = calloc(1, sizeof(*n));
    if (!n) { dg_mark_overflow(e); return; }
    n->id = id;
    n->client_id = PW_ID_ANY;
    n->owner = e;
    dg_apply_node_props(n, props);
    struct pw_node *bound = pw_registry_bind(e->registry, id, PW_TYPE_INTERFACE_Node, PW_VERSION_NODE, 0);
    if (!bound) { free(n); dg_mark_overflow(e); return; }
    n->proxy = (struct pw_proxy *)bound;
    n->proxy_id = pw.proxy_get_id(n->proxy);
    if (pw_node_add_listener(bound, &n->hook, &dg_node_events, n) >= 0) n->listening = true;
    else { dg_retire_proxy(dg, n->proxy_id); pw.proxy_destroy(n->proxy); free(n); dg_mark_overflow(e); return; }
    dg->nodes[dg->n_nodes++] = n;
}

static void dg_add_node(Endpoint *e, uint32_t id, const struct spa_dict *props) {
    dg_add_node_ex(e, id, props, false, false);
}

/* Record a link into dg->routes; on overflow, still retain links entering an
 * active app capture stream (including before its node id is assigned). */
static void dg_record_link(Endpoint *e, bool track_cap, uint32_t cap_id, DgRoute r) {
    DesktopGraph *dg = e->dg;
    if (!dg) return;
    bool stored = false;
    if (dg->n_routes < DG_MAX_ROUTES) {
        if (dg->n_routes == dg->cap_routes) {
            size_t ncap = dg->cap_routes ? dg->cap_routes * 2 : 64;
            if (ncap > DG_MAX_ROUTES) ncap = DG_MAX_ROUTES;
            DgRoute *next = realloc(dg->routes, ncap * sizeof(*next));
            if (next) { dg->routes = next; dg->cap_routes = ncap; }
        }
        if (dg->n_routes < dg->cap_routes) {
            dg->routes[dg->n_routes++] = r;
            stored = true;
        }
    }
    if (stored) {
        dg_reconcile(e);
        return;
    }
    if (track_cap) {
        bool cap_known = cap_id != PW_ID_ANY && cap_id != 0;
        if (!cap_known || r.in_node == cap_id) {
            if (dg->n_in_cap < DG_MAX_CAP_ROUTES) dg->in_cap[dg->n_in_cap++] = r;
            else dg->in_cap_overflow = true;
        }
    }
    dg_mark_overflow(e);
}

static void dg_global(Endpoint *e, uint32_t id, const char *type, const struct spa_dict *props) {
    DesktopGraph *dg = e->dg;
    if (!dg) return;
    if (!strcmp(type, PW_TYPE_INTERFACE_Client)) {
        dg_add_client(e, id, props);
        return;
    }
    if (!strcmp(type, PW_TYPE_INTERFACE_Node)) {
        const char *cls = props ? spa_dict_lookup(props, PW_KEY_MEDIA_CLASS) : NULL;
        bool is_app = cls && !strcmp(cls, "Stream/Output/Audio");
        dg_add_node_ex(e, id, props, !e->filtered_desktop && is_app, false);
        dg_reconcile(e);
        return;
    }
    if (!strcmp(type, PW_TYPE_INTERFACE_Port)) {
        if (!e->filtered_desktop || !props || !is_audio_dsp(spa_dict_lookup(props, PW_KEY_FORMAT_DSP))) return;
        uint32_t nid = number(spa_dict_lookup(props, PW_KEY_NODE_ID), 0, UINT32_MAX);
        const char *dir = spa_dict_lookup(props, PW_KEY_PORT_DIRECTION);
        if (!nid || !dir) return;
        if (dg->n_ports >= DG_MAX_PORTS) { dg_mark_overflow(e); return; }
        if (dg->n_ports == dg->cap_ports) {
            size_t ncap = dg->cap_ports ? dg->cap_ports * 2 : 64;
            if (ncap > DG_MAX_PORTS) ncap = DG_MAX_PORTS;
            DgPort *next = realloc(dg->ports, ncap * sizeof(*next));
            if (!next) { dg_mark_overflow(e); return; }
            dg->ports = next;
            dg->cap_ports = ncap;
        }
        const char *mon = spa_dict_lookup(props, PW_KEY_PORT_MONITOR);
        DgPort p = {
            .id = id, .node_id = nid,
            .input = !strcmp(dir, "in"),
            .is_monitor = mon && !strcmp(mon, "true"),
        };
        dg_copy_str(p.channel, sizeof(p.channel), spa_dict_lookup(props, PW_KEY_AUDIO_CHANNEL));
        dg->ports[dg->n_ports++] = p;
        dg_reconcile(e);
        return;
    }
    if (!strcmp(type, PW_TYPE_INTERFACE_Link)) {
        if (!props) return;
        uint32_t on = number(spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_NODE), 0, UINT32_MAX);
        uint32_t op = number(spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_PORT), 0, UINT32_MAX);
        uint32_t in_n = number(spa_dict_lookup(props, PW_KEY_LINK_INPUT_NODE), 0, UINT32_MAX);
        uint32_t ip = number(spa_dict_lookup(props, PW_KEY_LINK_INPUT_PORT), 0, UINT32_MAX);
        if (!on || !op || !in_n || !ip) return;
        bool track_cap = e->filtered_app && e->stream != NULL;
        uint32_t cap_id = track_cap ? pw.stream_get_node_id(e->stream) : PW_ID_ANY;
        dg_record_link(e, track_cap, cap_id, (DgRoute){ .id = id, .out_node = on, .out_port = op, .in_node = in_n, .in_port = ip });
    }
}

static void dg_removed(Endpoint *e, uint32_t id) {
    DesktopGraph *dg = e->dg;
    if (!dg) return;
    bool changed = false;
    if (dg->metadata_id == id && e->metadata) {
        if (e->metadata_listening) { spa_hook_remove(&e->metadata_hook); e->metadata_listening = false; }
        pw.proxy_destroy((struct pw_proxy *)e->metadata);
        e->metadata = NULL;
        dg->metadata_id = 0;
        changed = true;
    }
    bool watch_pending = e->filtered_app && dg->app_was_pending;
    uint32_t self_pid = watch_pending ? (uint32_t)getpid() : 0;
    for (size_t i = 0; i < dg->n_nodes; ++i) {
        if (dg->nodes[i]->id == id) {
            DgNode *n = dg->nodes[i];
            if (watch_pending && !n->informed) dg->pending_lost = true;
            if (n->proxy) {
                dg_retire_proxy(dg, n->proxy_id);
                if (n->listening) spa_hook_remove(&n->hook);
                pw.proxy_destroy(n->proxy);
            }
            free(n);
            dg->nodes[i] = dg->nodes[--dg->n_nodes];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < dg->n_clients; ++i) {
        if (dg->clients[i]->id == id) {
            DgClient *c = dg->clients[i];
            if (watch_pending && !c->informed) dg->pending_lost = true;
            if (c->proxy) {
                dg_retire_proxy(dg, c->proxy_id);
                if (c->listening) spa_hook_remove(&c->hook);
                pw.proxy_destroy(c->proxy);
            }
            free(c);
            dg->clients[i] = dg->clients[--dg->n_clients];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < dg->n_ports; ++i) {
        if (dg->ports[i].id == id) {
            dg->ports[i] = dg->ports[--dg->n_ports];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < dg->n_routes; ++i) {
        if (dg->routes[i].id == id) {
            if (watch_pending) {
                bool ro = false, rp = false;
                dg_upstream_ownership_ex(dg, dg->routes[i].out_node, self_pid, false, &ro, &rp);
                if (ro || rp) dg->pending_lost = true;
            }
            dg->routes[i] = dg->routes[--dg->n_routes];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < dg->n_in_cap; ++i) {
        if (dg->in_cap[i].id == id) {
            if (watch_pending && dg_app_direct_status(dg, dg->in_cap[i].out_node, self_pid) != DG_APP_EXTERNAL)
                dg->pending_lost = true;
            dg->in_cap[i] = dg->in_cap[--dg->n_in_cap];
            changed = true;
            break;
        }
    }
    if (changed && (e->filtered_desktop || e->filtered_app)) dg_reconcile(e);
}

static void filter_own_app_rows(Endpoint *e) {
    if (!e->dg || !e->rows || !e->row_nodes || !e->row_kinds || e->count > e->cap) return;
    uint32_t self_pid = (uint32_t)getpid();
    size_t keep = 0;
    for (size_t i = 0; i < e->count; ++i) {
        uint32_t blocked = 0;
        if (e->row_kinds[i] == RK_APP) {
            int st = dg_app_direct_status(e->dg, e->row_nodes[i], self_pid);
            if (st == DG_APP_OWN) continue;
            if (st == DG_APP_UNKNOWN) {
                if (!e->check_app_upstream) continue;
                blocked = 1;
            } else if (e->check_app_upstream) {
                bool own = false, pending = false, overflow = false;
                dg_app_capture_ownership(e->dg, e->row_nodes[i], PW_ID_ANY, self_pid, &own, &pending, &overflow);
                if (own || pending || overflow) blocked = 1;
            }
        }
        if (keep != i) {
            e->rows[keep] = e->rows[i];
            e->row_nodes[keep] = e->row_nodes[i];
            e->row_kinds[keep] = e->row_kinds[i];
            if (e->row_names) memcpy(e->row_names + keep * 512, e->row_names + i * 512, 512);
        }
        e->rows[keep].blocked = blocked;
        ++keep;
    }
    e->count = keep;
}

static int metadata_property(void *data, uint32_t subject, const char *key,
                             const char *type, const char *value) {
    (void)type;
    Endpoint *e = data;
    if (subject != 0 || (e->scan_done && !e->filtered_desktop)) return 0;
    if (!key) {
        e->default_source[0] = '\0';
        e->default_sink[0] = '\0';
        if (e->filtered_desktop) dg_reconcile(e);
        return 0;
    }
    char *dst = NULL;
    if (!strcmp(key, "default.audio.source")) dst = e->default_source;
    else if (!strcmp(key, "default.audio.sink")) dst = e->default_sink;
    else return 0;
    dst[0] = '\0';
    if (value && *value) {
        struct pw_properties *p = pw.properties_new_string(value);
        if (p) {
            const char *name = pw.properties_get(p, "name");
            if (name && *name) {
                size_t len = strlen(name);
                if (len < 512) {
                    memcpy(dst, name, len);
                    dst[len] = '\0';
                }
            }
            pw.properties_free(p);
        }
    }
    if (e->filtered_desktop) dg_reconcile(e);
    return 0;
}

static const struct pw_metadata_events metadata_events = {
    .version = PW_VERSION_METADATA_EVENTS, .property = metadata_property
};

static void describe(Endpoint *e, uint32_t id, const struct spa_dict *props, const char *kind) {
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *serial = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
    /* Match Rust pipewire_audio: sources, sinks and monitors use the stable
     * node.name across restarts; app streams keep object.serial to stay unique.
     * Fall back to object.serial when name plus the longest routing prefix
     * (desktop-exclude-own: for monitor:) would not fit in Endpoint.target. */
    bool is_app = !strcmp(kind, "app:");
    size_t prefix_len = !strcmp(kind, "monitor:") ? (sizeof("desktop-exclude-own:") - 1) : strlen(kind);
    bool name_fits = name && *name && strlen(name) + prefix_len < sizeof(e->target);
    const char *key = (!is_app && name_fits) ? name : (serial && *serial ? serial : name);
    if (!key || !*key || strlen(key) + prefix_len >= sizeof(e->target)) return;
    if (e->kind) {
        if (!strcmp(e->kind, kind)) {
            uint8_t rank = 0;
            if (!strcmp(e->target, key)) rank = 2;
            else if ((name && !strcmp(e->target, name)) || (serial && !strcmp(e->target, serial))) rank = 1;
            if (rank > e->target_rank) {
                e->target_rank = rank;
                e->target_id = id;
                e->target_channels = number(spa_dict_lookup(props, PW_KEY_AUDIO_CHANNELS), 0, SPA_AUDIO_MAX_CHANNELS);
                e->target_serial[0] = '\0';
                if (serial && *serial && strlen(serial) < sizeof(e->target_serial))
                    memcpy(e->target_serial, serial, strlen(serial) + 1);
            }
        }
        return;
    }
    if (e->count++ >= e->cap) return;
    size_t idx = e->count - 1;
    if (e->row_nodes) e->row_nodes[idx] = id;
    if (e->row_kinds) e->row_kinds[idx] = kind_code(kind);
    if (e->row_names) {
        char *rn = e->row_names + idx * 512;
        rn[0] = '\0';
        if (name && *name && strlen(name) < 512) memcpy(rn, name, strlen(name) + 1);
    }
    Device *d = &e->rows[idx];
    *d = (Device){ .input = strcmp(kind, "sink:") != 0,
                   .rate = number(spa_dict_lookup(props, PW_KEY_AUDIO_RATE), RATE, 768000),
                   .channels = number(spa_dict_lookup(props, PW_KEY_AUDIO_CHANNELS), 2, SPA_AUDIO_MAX_CHANNELS) };
    memcpy(d->uid, kind, strlen(kind));
    memcpy(d->uid + strlen(kind), key, strlen(key));
    const char *label = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
    if (!strcmp(kind, "app:") || !label) {
        const char *app = spa_dict_lookup(props, PW_KEY_APP_NAME);
        if (app) label = app;
    }
    if (!label || !*label) {
        const char *nick = spa_dict_lookup(props, PW_KEY_NODE_NICK);
        label = nick && *nick ? nick : (name && *name ? name : key);
    }
    memcpy(d->name, label, strnlen(label, sizeof(d->name)-1));
    const char *model = spa_dict_lookup(props, "device.product.name");
    if (!model || !*model) model = spa_dict_lookup(props, "alsa.card_name");
    if (model && *model) memcpy(d->model, model, strnlen(model, sizeof(d->model)-1));
    const char *mfg = spa_dict_lookup(props, "device.vendor.name");
    if (mfg && *mfg) memcpy(d->manufacturer, mfg, strnlen(mfg, sizeof(d->manufacturer)-1));
}

static void global(void *data, uint32_t id, uint32_t permissions, const char *type,
                   uint32_t version, const struct spa_dict *props) {
    (void)permissions; (void)version;
    Endpoint *e = data;
    if (!strcmp(type, PW_TYPE_INTERFACE_Metadata)) {
        if (!props || (!e->filtered_desktop && e->scan_done) || !e->want_defaults || e->metadata) return;
        const char *mname = spa_dict_lookup(props, PW_KEY_METADATA_NAME);
        if (!mname || strcmp(mname, "default")) return;
        e->metadata = pw_registry_bind(e->registry, id, type, PW_VERSION_METADATA, 0);
        if (e->metadata && pw_metadata_add_listener(e->metadata, &e->metadata_hook, &metadata_events, e) >= 0) {
            e->metadata_listening = true;
            if (e->dg) e->dg->metadata_id = id;
        }
        return;
    }
    if (e->filtered_desktop) {
        dg_global(e, id, type, props);
        return;
    }
    if (e->filtered_app || (e->check_app_upstream && !e->scan_done)) {
        dg_global(e, id, type, props);
    } else if (e->want_app_id && !e->scan_done && !strcmp(type, PW_TYPE_INTERFACE_Client)) {
        dg_add_client(e, id, props);
        return;
    }
    if (!props || e->scan_done) return;
    if (!strcmp(type, PW_TYPE_INTERFACE_Port)) {
        if (!e->want_ports) return;
        if (!is_audio_dsp(spa_dict_lookup(props, PW_KEY_FORMAT_DSP))) return;
        uint32_t nid = number(spa_dict_lookup(props, PW_KEY_NODE_ID), 0, UINT32_MAX);
        const char *dir = spa_dict_lookup(props, PW_KEY_PORT_DIRECTION);
        if (!nid || !dir) return;
        PortCount *pc = port_count_for(e, nid, true);
        if (!pc) return;
        const char *mon = spa_dict_lookup(props, PW_KEY_PORT_MONITOR);
        bool is_mon = mon && !strcmp(mon, "true");
        if (!strcmp(dir, "in")) ++pc->in_ports;
        else if (!strcmp(dir, "out")) {
            if (is_mon) {
                ++pc->mon_ports;
            } else {
                if (pc->out_stored < SPA_AUDIO_MAX_CHANNELS) {
                    pc->out_list[pc->out_stored++] = (PortEntry){
                        .id = parse_port_id(spa_dict_lookup(props, PW_KEY_PORT_ID)),
                        .ch = parse_spa_channel(spa_dict_lookup(props, PW_KEY_AUDIO_CHANNEL)),
                    };
                }
                ++pc->out_ports;
            }
        }
        return;
    }
    if (strcmp(type, PW_TYPE_INTERFACE_Node)) return;
    const char *cls = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!cls) return;
    if (!strcmp(cls, "Audio/Source") || !strcmp(cls, "Audio/Source/Virtual"))
        describe(e, id, props, "source:");
    else if (!strcmp(cls, "Audio/Sink")) {
        describe(e, id, props, "sink:");
        describe(e, id, props, "monitor:");
    } else if (!strcmp(cls, "Stream/Output/Audio")) {
        if (e->want_app_id && !e->filtered_app && !e->check_app_upstream) dg_add_node(e, id, props);
        describe(e, id, props, "app:");
        if (e->filtered_app && e->target_id == id && e->dg && !dg_find_node(e->dg, id))
            dg_add_node_ex(e, id, props, true, true);
    }
}

static void removed(void *data, uint32_t id) {
    Endpoint *e = data;
    if (e->filtered_desktop) { dg_removed(e, id); return; }
    if (e->filtered_app || (e->want_app_id && !e->scan_done)) dg_removed(e, id);
    if (e->kind && id == e->target_id) signal_error(e);
}

static const struct pw_core_events core_events = {
    .version = PW_VERSION_CORE_EVENTS, .done = done, .error = core_error
};
static const struct pw_registry_events registry_events = {
    .version = PW_VERSION_REGISTRY_EVENTS, .global = global, .global_remove = removed
};
static const struct pw_stream_events stream_events = {
    .version = PW_VERSION_STREAM_EVENTS, .state_changed = state, .process = process
};

static bool await_state(Endpoint *e, const bool *ready) {
    struct timespec until;
    if (pw.thread_loop_get_time(e->loop, &until, 3000000000LL) < 0) return false;
    while (!*ready && !atomic_load(&e->broken))
        if (pw.thread_loop_timed_wait_full(e->loop, &until) < 0) return false;
    return !atomic_load(&e->broken);
}

static bool sync_roundtrip(Endpoint *e) {
    e->synced = false;
    e->seq = pw_core_sync(e->core, PW_ID_CORE, 0);
    if (e->seq < 0) return false;
    return await_state(e, &e->synced);
}

/* Flush initial info events for bound nodes and clients while local playback
 * is open, retrying briefly when a new global arrives mid-roundtrip. */
static bool dg_sync_informed(Endpoint *e) {
    for (int i = 0; i < 3; ++i) {
        if (!sync_roundtrip(e)) return false;
        if (!e->dg) return true;
        bool pending = false;
        for (size_t k = 0; k < e->dg->n_nodes; ++k) {
            if (e->dg->overflow && !e->dg->nodes[k]->is_app) continue;
            if (!e->dg->nodes[k]->informed) { pending = true; break; }
        }
        for (size_t k = 0; !pending && k < e->dg->n_clients; ++k)
            if (!e->dg->clients[k]->informed) { pending = true; break; }
        if (!pending) return true;
    }
    return true;
}

static void notify_app_endpoints(void);

static bool connect_graph(Endpoint *e) {
    pthread_once(&once, load);
    if (!available) return false;
    e->target_id = PW_ID_ANY;
    e->loop = pw.thread_loop_new("audio-io", NULL);
    if (!e->loop) return false;
    e->context = pw.context_new(pw.thread_loop_get_loop(e->loop), NULL, 0);
    if (!e->context) return false;
    e->core = pw.context_connect(e->context, NULL, 0);
    if (!e->core || pw_core_add_listener(e->core, &e->core_hook, &core_events, e) < 0) return false;
    e->registry = pw_core_get_registry(e->core, PW_VERSION_REGISTRY, 0);
    if (!e->registry || pw_registry_add_listener(e->registry, &e->registry_hook, &registry_events, e) < 0)
        return false;
    e->seq = pw_core_sync(e->core, PW_ID_CORE, 0);
    if (e->seq < 0 || pw.thread_loop_start(e->loop) < 0) return false;
    e->started = true;
    return true;
}

static void destroy(Endpoint *e) {
    if (e->started) pw.thread_loop_stop(e->loop);
    if (e->dg) { dg_destroy(e->dg, e->loop); e->dg = NULL; }
    if (e->stream) {
        pw.stream_disconnect(e->stream);
        pw.stream_destroy(e->stream);
    }
    if (e->metadata) {
        if (e->metadata_listening) spa_hook_remove(&e->metadata_hook);
        pw.proxy_destroy((struct pw_proxy *)e->metadata);
    }
    if (e->registry) pw.proxy_destroy((struct pw_proxy *)e->registry);
    if (e->core) pw.core_disconnect(e->core);
    if (e->context) pw.context_destroy(e->context);
    if (e->loop) pw.thread_loop_destroy(e->loop);
    if (e->counted_output) {
        e->counted_output = false;
        if (atomic_fetch_sub_explicit(&active_outputs, 1, memory_order_acq_rel) == 1) {
            notify_app_endpoints();
        }
    }
    free(e->row_nodes);
    free(e->row_kinds);
    free(e->row_names);
    free(e->port_counts);
    free(e);
}

uint64_t blood_pw_list(Device *rows, size_t capacity) {
    Endpoint *e = calloc(1, sizeof(*e));
    if (!e) return 0;
    e->rows = rows;
    e->cap = rows ? capacity : 0;
    if (e->cap > 0) {
        e->want_ports = true;
        e->want_defaults = true;
        e->want_app_id = true;
        e->check_app_upstream = atomic_load_explicit(&active_outputs, memory_order_acquire) > 0;
        e->dg = calloc(1, sizeof(*e->dg));
        e->row_nodes = calloc(e->cap, sizeof(*e->row_nodes));
        e->row_kinds = calloc(e->cap, sizeof(*e->row_kinds));
        e->row_names = calloc(e->cap, 512);
        if (!e->dg || !e->row_nodes || !e->row_kinds || !e->row_names) { destroy(e); return 0; }
    }
    size_t n = 0;
    if (connect_graph(e)) {
        pw.thread_loop_lock(e->loop);
        /* First barrier discovers globals (including the "default" metadata
         * object and app Node/Client binds); second flushes initial info events. */
        if (await_state(e, &e->synced)) {
            bool need_sync = e->metadata_listening || (e->dg && (e->dg->n_nodes > 0 || e->dg->n_clients > 0));
            if (!need_sync || (e->check_app_upstream ? dg_sync_informed(e) : sync_roundtrip(e))) {
                e->scan_done = true;
                apply_port_counts(e);
                filter_own_app_rows(e);
                n = e->count;
            }
        }
        e->scan_done = true;
        e->cap = 0;
        pw.thread_loop_unlock(e->loop);
    }
    destroy(e);
    return n;
}

static bool route(Endpoint *e, const uint8_t *uid, size_t n) {
    if (!n) return true;
    if (!uid || n >= sizeof(e->target) || memchr(uid, 0, n)) return false;
    static const char excl_prefix[] = "desktop-exclude-own:";
    size_t excl_len = sizeof(excl_prefix) - 1;
    if (n >= excl_len && !memcmp(excl_prefix, uid, excl_len)) {
        if (!e->input) return false;
        e->filtered_desktop = true;
        e->kind = excl_prefix;
        if (n > excl_len) memcpy(e->target, uid + excl_len, n - excl_len);
        return true;
    }
    const char *kinds[] = { "source:", "monitor:", "app:", "sink:" };
    for (unsigned i = 0; i < 4; ++i) {
        size_t len = strlen(kinds[i]);
        if (n <= len || memcmp(kinds[i], uid, len)) continue;
        if (e->input != (i != 3)) return false;
        e->kind = kinds[i];
        if (i == 2) e->filtered_app = true;
        memcpy(e->target, uid+len, n-len);
        return true;
    }
    return false;
}

static bool link_stream(Endpoint *e) {
    if (!await_state(e, &e->synced)) return false;
    if (!e->filtered_desktop && e->kind && e->target_id == PW_ID_ANY) return false;
    if (e->filtered_app) {
        bool check_up = atomic_load_explicit(&active_outputs, memory_order_acquire) > 0;
        if (!(check_up ? dg_sync_informed(e) : sync_roundtrip(e))) return false;
        if (!dg_app_direct_allowed(e->dg, e->target_id, (uint32_t)getpid())) return false;
        if (!check_up && atomic_load_explicit(&active_outputs, memory_order_acquire) == 0) {
            atomic_store_explicit(&e->dg_safe, true, memory_order_release);
        }
    }
    if (e->filtered_desktop && (!e->stereo || e->first != 0 || e->second != 1)) return false;
    e->scan_done = true;
    apply_port_counts(e);
    free(e->port_counts);
    e->port_counts = NULL;
    e->port_len = e->port_cap = 0;
    struct spa_audio_info_raw info;
    bool dont_remix = false;
    if (!plan_stream_layout(e, &info, &dont_remix)) return false;
    struct pw_properties *props = pw.properties_new(
        PW_KEY_MEDIA_TYPE, "Audio", PW_KEY_MEDIA_CATEGORY, e->input ? "Capture" : "Playback",
        PW_KEY_MEDIA_ROLE, "Production", PW_KEY_NODE_LATENCY, "128/48000",
        PW_KEY_NODE_NAME, e->input ? "isocast.capture" : "isocast.monitor", NULL);
    if (!props) return false;
    if (!e->input && pw.properties_set(props, "isocast.instance", pw_instance_id()) < 0) {
        pw.properties_free(props);
        return false;
    }
    if (e->filtered_desktop) {
        if (pw.properties_set(props, "node.autoconnect", "false") < 0 ||
            pw.properties_set(props, "node.passive", "true") < 0 ||
            pw.properties_set(props, "node.always-process", "true") < 0 ||
            pw.properties_set(props, "stream.dont-remix", "true") < 0) {
            pw.properties_free(props);
            return false;
        }
    } else if (e->kind && (pw.properties_set(props, PW_KEY_TARGET_OBJECT, e->target_serial[0] ? e->target_serial : e->target) < 0 ||
                    pw.properties_set(props, "node.dont-fallback", "true") < 0 ||
                    (dont_remix && pw.properties_set(props, "stream.dont-remix", "true") < 0) ||
                    (!strcmp(e->kind, "monitor:") &&
                     pw.properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, "true") < 0))) {
        pw.properties_free(props);
        return false;
    }
    e->stream = pw.stream_new(e->core, e->input ? "Audio capture" : "Audio render", props);
    if (!e->stream) return false;
    pw.stream_add_listener(e->stream, &e->stream_hook, &stream_events, e);
    uint8_t data[2048];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(data, sizeof(data));
    const struct spa_pod *params[2];
    params[0] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    info.format = SPA_AUDIO_FORMAT_F32;
    params[1] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    enum pw_stream_flags flags = PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS;
    if (!e->filtered_desktop) flags |= PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_DONT_RECONNECT;
    if (!params[0] || !params[1] ||
        pw.stream_connect(e->stream, e->input ? PW_DIRECTION_INPUT : PW_DIRECTION_OUTPUT,
                          PW_ID_ANY, flags, params, 2) < 0) return false;
    if (e->filtered_desktop) {
        /* Clear any pre-stream retired IDs so the stream's own proxy ID can never match. */
        if (e->dg) e->dg->n_retired = 0;
        if (!sync_roundtrip(e)) return false;
        dg_reconcile(e);
        if (!await_state(e, &e->filtered_ready)) return false;
        if (e->dg) e->dg->started = true;
        return true;
    }
    if (e->filtered_app) {
        /* Clear any pre-stream retired IDs so the stream's own proxy ID can never match. */
        if (e->dg) e->dg->n_retired = 0;
        if (!await_state(e, &e->streaming)) return false;
        if (atomic_load_explicit(&active_outputs, memory_order_acquire) > 0) {
            if (!dg_sync_informed(e)) return false;
            dg_reconcile_app(e);
        }
        if (atomic_load(&e->broken)) return false;
        if (e->dg) e->dg->started = true;
        return true;
    }
    return await_state(e, &e->streaming);
}

typedef struct { Endpoint *endpoint; uint32_t gen; } Slot;
static Slot slots[SLOTS];
static pthread_mutex_t control = PTHREAD_MUTEX_INITIALIZER;

static Endpoint *lookup(uint64_t h) {
    uint32_t i = (uint32_t)h;
    return i < SLOTS && slots[i].gen == h >> 32 ? slots[i].endpoint : NULL;
}

/* Lock order: control -> endpoint->loop. Callbacks on endpoint->loop never
 * acquire control. */
static void notify_app_endpoints(void) {
    pthread_mutex_lock(&control);
    for (uint32_t i = 0; i < SLOTS; ++i) {
        Endpoint *a = slots[i].endpoint;
        if (!a || !a->filtered_app || !a->started) continue;
        pw.thread_loop_lock(a->loop);
        dg_reconcile_app(a);
        pw.thread_loop_unlock(a->loop);
    }
    pthread_mutex_unlock(&control);
}

uint64_t blood_pw_open(const uint8_t *uid, size_t n, uint32_t first, uint32_t second, bool stereo, bool input) {
    uint32_t max_ch = stereo ? (first > second ? first : second) : first;
    if (max_ch >= SPA_AUDIO_MAX_CHANNELS || (stereo && first == second)) return 0;
    Endpoint *e = calloc(1, sizeof(*e));
    if (!e) return 0;
    e->input = input;
    e->first = first;
    e->second = stereo ? second : first;
    e->stereo = stereo;
    e->channels = max_ch + 1;
    if (!route(e, uid, n)) { destroy(e); return 0; }
    e->want_ports = e->input && e->kind && !strcmp(e->kind, "source:");
    atomic_init(&e->dg_safe, !e->filtered_desktop && !e->filtered_app);
    atomic_init(&e->dg_pending, false);
    if (e->filtered_desktop) {
        e->want_defaults = true;
        e->dg = calloc(1, sizeof(*e->dg));
        if (!e->dg) { destroy(e); return 0; }
    } else if (e->filtered_app) {
        e->want_app_id = true;
        e->dg = calloc(1, sizeof(*e->dg));
        if (!e->dg) { destroy(e); return 0; }
    } else if (!e->input) {
        /* Arm open app captures before the playback stream connects to PipeWire. */
        e->counted_output = true;
        if (atomic_fetch_add_explicit(&active_outputs, 1, memory_order_acq_rel) == 0) {
            notify_app_endpoints();
        }
    }
    if (!connect_graph(e)) { destroy(e); return 0; }
    pw.thread_loop_lock(e->loop);
    bool linked = link_stream(e);
    pw.thread_loop_unlock(e->loop);
    uint64_t h = 0;
    if (linked) {
        pthread_mutex_lock(&control);
        for (uint32_t i = 0; i < SLOTS; ++i) {
            if (slots[i].endpoint || slots[i].gen == UINT32_MAX) continue;
            slots[i].endpoint = e;
            h = (uint64_t)++slots[i].gen << 32 | i;
            break;
        }
        if (h && e->filtered_app && atomic_load_explicit(&active_outputs, memory_order_acquire) > 0) {
            pw.thread_loop_lock(e->loop);
            dg_reconcile_app(e);
            pw.thread_loop_unlock(e->loop);
        }
        pthread_mutex_unlock(&control);
    }
    if (!h) destroy(e);
    return h;
}

void blood_pw_close(uint64_t h) {
    pthread_mutex_lock(&control);
    Endpoint *e = lookup(h);
    if (e) slots[(uint32_t)h].endpoint = NULL;
    pthread_mutex_unlock(&control);
    if (e) destroy(e);
}

static int pop_gated(Endpoint *e, Block *b) {
    if (!e->filtered_desktop && !e->filtered_app) return (int)pop(&e->ring, b);
    bool safe = atomic_load_explicit(&e->dg_safe, memory_order_acquire);
    uint64_t fg = atomic_load_explicit(&e->flush_gen, memory_order_acquire);
    if (!safe) {
        if (e->filtered_desktop) {
            while (pop(&e->ring, b)) {}
        } else {
            drop_older(&e->ring, fg);
        }
        e->read_flush_gen = fg;
        return 0;
    }
    e->read_flush_gen = fg;
    while (pop(&e->ring, b)) {
        if (b->gen >= fg) return 1;
    }
    return 0;
}

int32_t blood_pw_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2*Q || !dst || !pts) return STALE;
    if (pthread_mutex_trylock(&control)) return 0;
    Endpoint *e = lookup(h);
    Block b;
    int rc = 0;
    if (!e || !e->input) {
        rc = STALE;
    } else if (atomic_load(&e->broken)) {
        rc = DEVICE;
    } else {
        rc = pop_gated(e, &b);
    }
    pthread_mutex_unlock(&control);
    if (rc == 1) { memcpy(dst, b.pcm, sizeof(b.pcm)); *pts = b.pts; }
    return rc;
}

int32_t blood_pw_write(uint64_t h, const float *src, size_t n) {
    if (n != 2*Q || !src) return STALE;
    Block b = {0};
    for (size_t i = 0; i < n; ++i) {
        float x = src[i];
        b.pcm[i] = x > 1 ? 1 : x < -1 ? -1 : x == x ? x : 0;
    }
    if (pthread_mutex_trylock(&control)) return 0;
    Endpoint *e = lookup(h);
    int rc = !e || e->input ? STALE : atomic_load(&e->broken) ? DEVICE : (int)push(&e->ring, &b);
    pthread_mutex_unlock(&control);
    return rc;
}

int32_t blood_pw_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate, bool *hfp, uint32_t *warnings) {
    pthread_mutex_lock(&control);
    Endpoint *e = lookup(h);
    int rc = !e ? STALE : atomic_load(&e->broken) ? DEVICE : 1;
    if (rc == 1) {
        *xruns = atomic_load_explicit(&e->xruns, memory_order_relaxed);
        *frames = atomic_load_explicit(&e->frames, memory_order_relaxed);
        *rate = RATE;
        *hfp = false;
        *warnings = atomic_load_explicit(&e->warnings, memory_order_relaxed);
    }
    pthread_mutex_unlock(&control);
    return rc;
}

typedef struct { Ring ring; _Atomic bool quit; } Exercise;

static void *producer(void *data) {
    Exercise *x = data;
    for (int i = 1; i <= 10000; ++i) {
        Block b = { .pts = (int64_t)i*Q*STEP };
        b.pcm[0] = (float)i;
        b.pcm[2*Q-1] = -(float)i;
        while (!push(&x->ring, &b)) {
            if (atomic_load(&x->quit)) return NULL;
            sched_yield();
        }
    }
    return NULL;
}

static bool check_port_policy(void) {
    /* Extended SPA channel names and DSP filtering (S4). */
    if (parse_spa_channel("FLW") != SPA_AUDIO_CHANNEL_FLW ||
        parse_spa_channel("FRW") != SPA_AUDIO_CHANNEL_FRW ||
        parse_spa_channel("RLC") != SPA_AUDIO_CHANNEL_RLC ||
        parse_spa_channel("RRC") != SPA_AUDIO_CHANNEL_RRC ||
        parse_spa_channel("LFE2") != SPA_AUDIO_CHANNEL_LFE2 ||
        parse_spa_channel("TSL") != SPA_AUDIO_CHANNEL_TSL ||
        parse_spa_channel("TSR") != SPA_AUDIO_CHANNEL_TSR ||
        parse_spa_channel("LLFE") != SPA_AUDIO_CHANNEL_LLFE ||
        parse_spa_channel("LLFR") != SPA_AUDIO_CHANNEL_LLFE ||
        parse_spa_channel("AUX0") != SPA_AUDIO_CHANNEL_AUX0 ||
        parse_spa_channel("AUX63") != SPA_AUDIO_CHANNEL_START_Aux + 63 ||
        parse_spa_channel("UNK") != SPA_AUDIO_CHANNEL_UNKNOWN ||
        parse_spa_channel("UNKNOWN") != SPA_AUDIO_CHANNEL_UNKNOWN ||
        parse_spa_channel("NA") != SPA_AUDIO_CHANNEL_UNKNOWN) return false;
    if (!is_audio_dsp(NULL) || !is_audio_dsp("32 bit float mono audio") ||
        is_audio_dsp("8 bit raw midi")) return false;

    /* Out-of-order, non-zero-based port.id values sort stably for source:. */
    PortCount pc = {
        .node_id = 7, .out_ports = 4, .out_stored = 4,
        .out_list = { {12, SPA_AUDIO_CHANNEL_RL}, {10, SPA_AUDIO_CHANNEL_FL},
                      {13, SPA_AUDIO_CHANNEL_RR}, {11, SPA_AUDIO_CHANNEL_FR} },
    };
    Endpoint e = { .input = true, .kind = "source:", .target_id = 7, .channels = 3,
                   .port_counts = &pc, .port_len = 1, .port_cap = 1 };
    apply_port_counts(&e);
    struct spa_audio_info_raw info;
    bool dont_remix = false;
    if (!e.have_target_pos || !plan_stream_layout(&e, &info, &dont_remix) ||
        !dont_remix || info.channels != 4 ||
        info.position[0] != SPA_AUDIO_CHANNEL_FL || info.position[1] != SPA_AUDIO_CHANNEL_FR ||
        info.position[2] != SPA_AUDIO_CHANNEL_RL || info.position[3] != SPA_AUDIO_CHANNEL_RR) return false;

    /* Unknown or duplicate positions keep source: without dont-remix or widening. */
    pc.out_list[0].ch = SPA_AUDIO_CHANNEL_UNKNOWN;
    e.channels = 2;
    apply_port_counts(&e);
    if (e.have_target_pos || !plan_stream_layout(&e, &info, &dont_remix) ||
        dont_remix || info.channels != 2) return false;
    pc.out_list[0].ch = SPA_AUDIO_CHANNEL_FL; /* duplicate FL */
    e.channels = 2;
    apply_port_counts(&e);
    if (e.have_target_pos || !plan_stream_layout(&e, &info, &dont_remix) ||
        dont_remix || info.channels != 2) return false;

    /* monitor: and app: on 5.1 (6-ch) stay at 2 ch {FL, FR} without dont-remix (S4). */
    PortCount sur = { .node_id = 9, .in_ports = 6, .mon_ports = 6, .out_ports = 6 };
    for (int k = 0; k < 2; ++k) {
        Endpoint m = { .input = true, .kind = k == 0 ? "monitor:" : "app:", .target_id = 9,
                       .channels = 2, .target_channels = 6, .port_counts = &sur, .port_len = 1, .port_cap = 1 };
        apply_port_counts(&m);
        if (m.have_target_pos || !plan_stream_layout(&m, &info, &dont_remix) ||
            dont_remix || info.channels != 2 ||
            info.position[0] != SPA_AUDIO_CHANNEL_FL || info.position[1] != SPA_AUDIO_CHANNEL_FR) return false;
        m.channels = 3;
        if (plan_stream_layout(&m, &info, &dont_remix)) return false;
    }

    /* Default metadata marks preferred on source:, sink: and monitor: (S5). */
    Device rows[4] = { {.channels = 2}, {.channels = 2}, {.channels = 2}, {.channels = 2} };
    uint32_t rnodes[4] = { 1, 2, 3, 3 };
    uint8_t rkinds[4] = { RK_SOURCE, RK_SOURCE, RK_SINK, RK_MONITOR };
    char rnames[4 * 512] = {0};
    strcpy(rnames + 0 * 512, "mono_cam");
    strcpy(rnames + 1 * 512, "usb_quad");
    strcpy(rnames + 2 * 512, "hdmi_51");
    strcpy(rnames + 3 * 512, "hdmi_51");
    PortCount pcs[3] = {
        { .node_id = 1, .out_ports = 1 },
        { .node_id = 2, .out_ports = 4 },
        { .node_id = 3, .in_ports = 6, .mon_ports = 6 },
    };
    Endpoint list = { .rows = rows, .row_nodes = rnodes, .row_kinds = rkinds, .row_names = rnames,
                      .count = 4, .cap = 4, .port_counts = pcs, .port_len = 3, .port_cap = 3 };
    strcpy(list.default_source, "usb_quad");
    strcpy(list.default_sink, "hdmi_51");
    apply_port_counts(&list);
    if (rows[0].channels != 1 || rows[0].preferred != 0 ||
        rows[1].channels != 4 || rows[1].preferred != 1 ||
        rows[2].channels != 6 || rows[2].preferred != 1 ||
        rows[3].channels != 6 || rows[3].preferred != 1) return false;
    /* Long monitor: node.name (492+ B) falls back to object.serial so
     * desktop-exclude-own:<key> fits Endpoint.target; 300 B stays as node.name. */
    {
        char long_name[500], mid_name[301];
        memset(long_name, 'a', 495); long_name[495] = '\0';
        memset(mid_name, 'b', 300); mid_name[300] = '\0';
        Device out_rows[2] = {0};
        Endpoint le = { .rows = out_rows, .cap = 2 };
        struct spa_dict_item it_long[2] = { { PW_KEY_NODE_NAME, long_name }, { PW_KEY_OBJECT_SERIAL, "77" } };
        struct spa_dict_item it_mid[2] = { { PW_KEY_NODE_NAME, mid_name }, { PW_KEY_OBJECT_SERIAL, "78" } };
        struct spa_dict d_long = { 0, 2, it_long }, d_mid = { 0, 2, it_mid };
        describe(&le, 10, &d_long, "monitor:");
        describe(&le, 11, &d_mid, "monitor:");
        if (le.count != 2 || strcmp(out_rows[0].uid, "monitor:77") != 0) return false;
        if (strncmp(out_rows[1].uid, "monitor:", 8) != 0 || strcmp(out_rows[1].uid + 8, mid_name) != 0) return false;
        if (sizeof(((DgNode *)0)->name) < 512) return false;
    }
    /* Match precedence: exact key (node.name) beats object.serial fallback,
     * first match wins on ties, and matched object.serial is recorded. */
    {
        Endpoint me = { .input = true, .kind = "source:", .target_id = PW_ID_ANY };
        strcpy(me.target, "42");
        struct spa_dict_item i1[2] = { { PW_KEY_NODE_NAME, "other" }, { PW_KEY_OBJECT_SERIAL, "42" } };
        struct spa_dict_item i2[2] = { { PW_KEY_NODE_NAME, "42" }, { PW_KEY_OBJECT_SERIAL, "101" } };
        struct spa_dict_item i3[2] = { { PW_KEY_NODE_NAME, "42" }, { PW_KEY_OBJECT_SERIAL, "102" } };
        struct spa_dict_item i4[2] = { { PW_KEY_NODE_NAME, "later" }, { PW_KEY_OBJECT_SERIAL, "42" } };
        struct spa_dict d1 = { 0, 2, i1 }, d2 = { 0, 2, i2 }, d3 = { 0, 2, i3 }, d4 = { 0, 2, i4 };
        describe(&me, 1, &d1, "source:");
        if (me.target_id != 1 || me.target_rank != 1) return false;
        describe(&me, 2, &d2, "source:");
        describe(&me, 3, &d3, "source:");
        describe(&me, 4, &d4, "source:");
        if (me.target_id != 2 || me.target_rank != 2 || strcmp(me.target_serial, "101") != 0) return false;
    }
    return true;
}

static bool check_buffers(void) {
    Endpoint e = { .input = true, .channels = 2, .first = 0, .second = 1, .stereo = true };
    float interleaved[Q] = {0}, l[Q] = {0}, r[Q] = {0};
    for (int i = 0; i < Q; ++i) interleaved[i] = i%2 ? -0.5f : 0.25f;
    struct spa_chunk chunks[2] = { { .size = sizeof(interleaved), .stride = 8 }, {0} };
    struct spa_data data[2] = {
        { .chunk = chunks, .maxsize = sizeof(interleaved), .data = interleaved },
        { .chunk = chunks+1, .maxsize = sizeof(r), .data = r }
    };
    struct spa_buffer b = { .n_datas = 1, .datas = data };
    struct pw_buffer pb = { .buffer = &b, .requested = Q };
    if (!buffers(&e, &pb, 1) || !buffers(&e, &pb, 1+Q/2*STEP)) return false;
    e.input = false;
    b.n_datas = 2;
    data[0].data = l;
    if (!buffers(&e, &pb, 0) || l[0] != 0.25f || r[Q-1] != -0.5f) return false;
    if (!buffers(&e, &pb, 0) || l[0] != 0 || r[Q-1] != 0 || atomic_load(&e.xruns) != 1) return false;
    // Non-consecutive reversed channels [4, 2] (first=3, second=1) on 4-channel interleaved input.
    Endpoint nc = { .input = true, .channels = 4, .first = 3, .second = 1, .stereo = true };
    float quad[4 * Q];
    for (int i = 0; i < Q; ++i) {
        quad[4*i] = 0.9f; quad[4*i+1] = -0.375f; quad[4*i+2] = -0.9f; quad[4*i+3] = 0.625f;
    }
    struct spa_chunk qchunk = { .size = sizeof(quad), .stride = 16 };
    struct spa_data qdata = { .chunk = &qchunk, .maxsize = sizeof(quad), .data = quad };
    struct spa_buffer qb = { .n_datas = 1, .datas = &qdata };
    struct pw_buffer qpb = { .buffer = &qb, .requested = Q };
    Block out = {0};
    if (!buffers(&nc, &qpb, 100) || !pop(&nc.ring, &out)) return false;
    for (int i = 0; i < Q; ++i) {
        if (out.pcm[i] != 0.625f || out.pcm[Q+i] != -0.375f) return false;
    }
    /* Fast (+500 ppm) and slow (-500 ppm) clocks must pass through unratcheted. */
    float mono[Q] = {0};
    Plane mp = { .data = (uint8_t *)mono, .step = sizeof(float), .silent = true };
    const int64_t base = 10000000;
    for (int dir = -1; dir <= 1; dir += 2) {
        Endpoint ts = { .input = true, .channels = 1 };
        int64_t step = (int64_t)Q * STEP + dir * 188; /* ~+/-500 ppm */
        for (int i = 0; i < 16; ++i) {
            int64_t want = base + i * step;
            transfer(&ts, mp, mp, Q, want);
            if (!pop(&ts.ring, &out) || out.pts != want) return false;
        }
    }
    /* Positive jitter followed by negative jitter must not ratchet forward. */
    {
        Endpoint ts = { .input = true, .channels = 1 };
        const int64_t jit[4] = { 0, 70560, -70560, 0 };
        for (int i = 0; i < 4; ++i) {
            int64_t want = base + i * (int64_t)Q * STEP + jit[i];
            transfer(&ts, mp, mp, Q, want);
            if (!pop(&ts.ring, &out) || out.pts != want) return false;
        }
    }
    /* Same-timestamp burst spaces by Q*STEP, then follows the next distinct cycle. */
    {
        Endpoint ts = { .input = true, .channels = 1 };
        for (int i = 0; i < 3; ++i) transfer(&ts, mp, mp, Q, base);
        for (int i = 0; i < 3; ++i) {
            if (!pop(&ts.ring, &out) || out.pts != base + i * (int64_t)Q * STEP) return false;
        }
        int64_t next_fast = base + 3 * (int64_t)Q * STEP - 500;
        transfer(&ts, mp, mp, Q, next_fast);
        if (!pop(&ts.ring, &out) || out.pts != next_fast) return false;
        /* Distinct backward stamp stays strictly monotonic without nominal-step ratchet. */
        transfer(&ts, mp, mp, Q, next_fast - 10000);
        if (!pop(&ts.ring, &out) || out.pts != next_fast + 1) return false;
    }
    /* Burst without pb->time spaces backward from the latest cycle (now), so
     * the following cycle is never behind last_block_pts. */
    {
        const uint32_t fr[3] = { Q, 2 * Q, Q };
        const bool own[3] = { false, false, false };
        int64_t bp[3] = { 0, 0, 0 };
        int64_t now_pts = base + 10 * (int64_t)Q * STEP;
        stamp_burst(now_pts, fr, own, bp, 3);
        if (bp[2] != now_pts ||
            bp[1] != now_pts - 2 * (int64_t)Q * STEP ||
            bp[0] != now_pts - 3 * (int64_t)Q * STEP) return false;
        /* Trailing empty/corrupt buffer does not shift the anchor. */
        const uint32_t fr2[3] = { Q, Q, 0 };
        int64_t bp2[3] = { 0, 0, 0 };
        stamp_burst(now_pts, fr2, own, bp2, 3);
        if (bp2[1] != now_pts || bp2[0] != now_pts - (int64_t)Q * STEP) return false;
        /* Feed 3 equal Q128 buffers then next fast cycle without clamping. */
        const uint32_t fr3[3] = { Q, Q, Q };
        int64_t bp3[3] = { 0, 0, 0 };
        stamp_burst(now_pts, fr3, own, bp3, 3);
        Endpoint ts = { .input = true, .channels = 1 };
        for (int i = 0; i < 3; ++i) transfer(&ts, mp, mp, Q, bp3[i]);
        for (int i = 0; i < 3; ++i) {
            if (!pop(&ts.ring, &out) || out.pts != now_pts - (2 - i) * (int64_t)Q * STEP) return false;
        }
        int64_t next_cycle = now_pts + (int64_t)Q * STEP - 188;
        transfer(&ts, mp, mp, Q, next_cycle);
        if (!pop(&ts.ring, &out) || out.pts != next_cycle) return false;
    }
    return true;
}

static bool check_desktop_graph_policy(void) {
    /* Sink layout policy: MONO, FL/FR, AUX0, AUX0/AUX1 accepted; 5.1 and 3-ch AUX rejected. */
    DgPort p_mono = { .channel = "MONO" }, p_fl = { .channel = "FL" }, p_fr = { .channel = "FR" };
    DgPort p_fc = { .channel = "FC" }, p_a0 = { .channel = "AUX0" }, p_a1 = { .channel = "AUX1" }, p_a2 = { .channel = "AUX2" };
    const DgPort *l_mono[] = { &p_mono };
    const DgPort *l_st[] = { &p_fl, &p_fr };
    const DgPort *l_a1[] = { &p_a0 };
    const DgPort *l_a2[] = { &p_a0, &p_a1 };
    const DgPort *l_a3[] = { &p_a0, &p_a1, &p_a2 };
    const DgPort *l_sur[] = { &p_fl, &p_fr, &p_fc };
    if (!dg_sink_layout_ok(l_mono, 1) || !dg_sink_layout_ok(l_st, 2) ||
        !dg_sink_layout_ok(l_a1, 1) || !dg_sink_layout_ok(l_a2, 2)) return false;
    if (dg_sink_layout_ok(NULL, 0) || dg_sink_layout_ok(l_a3, 3) || dg_sink_layout_ok(l_sur, 3)) return false;

    /* Upstream ownership: instance tag beats PID, filter chain propagates own,
     * uninformed node/client stays pending (fail closed), cycles terminate. */
    DgNode n_own_inst = { .id = 1, .client_id = PW_ID_ANY, .informed = true, .has_instance = true, .own_instance = true, .pid = 999 };
    DgNode n_other_inst = { .id = 2, .client_id = PW_ID_ANY, .informed = true, .has_instance = true, .own_instance = false, .pid = 42 };
    DgNode n_own_pid = { .id = 3, .client_id = PW_ID_ANY, .informed = true, .pid = 42 };
    DgNode n_filter = { .id = 4, .client_id = PW_ID_ANY, .informed = true, .pid = 77 };
    DgNode n_ext = { .id = 5, .client_id = 10, .informed = true, .pid = 88 };
    DgNode n_uninf = { .id = 6, .client_id = PW_ID_ANY, .informed = false };
    DgNode n_cyc_a = { .id = 7, .client_id = PW_ID_ANY, .informed = true, .pid = 88 };
    DgNode n_cyc_b = { .id = 8, .client_id = PW_ID_ANY, .informed = true, .pid = 89 };
    DgNode *nodes[] = { &n_own_inst, &n_other_inst, &n_own_pid, &n_filter, &n_ext, &n_uninf, &n_cyc_a, &n_cyc_b };
    DgClient c_uninf = { .id = 10, .informed = false, .pid = 88 };
    DgClient *clients[] = { &c_uninf };
    DgRoute routes[] = {
        { .id = 100, .out_node = 1, .out_port = 1, .in_node = 4, .in_port = 1 },
        { .id = 101, .out_node = 7, .out_port = 1, .in_node = 8, .in_port = 1 },
        { .id = 102, .out_node = 8, .out_port = 1, .in_node = 7, .in_port = 1 },
    };
    DesktopGraph dg = {
        .nodes = nodes, .n_nodes = 8,
        .clients = clients, .n_clients = 1,
        .routes = routes, .n_routes = 3,
    };
    bool own = false, pend = false;
    dg_upstream_ownership(&dg, 1, 42, &own, &pend); if (!own || pend) return false;
    dg_upstream_ownership(&dg, 2, 42, &own, &pend); if (own || pend) return false;
    dg_upstream_ownership(&dg, 3, 42, &own, &pend); if (!own || pend) return false;
    dg_upstream_ownership(&dg, 4, 42, &own, &pend); if (!own || pend) return false;
    dg_upstream_ownership(&dg, 5, 42, &own, &pend); if (own || !pend) return false;
    c_uninf.informed = true;
    dg_upstream_ownership(&dg, 5, 42, &own, &pend); if (own || pend) return false;
    dg_upstream_ownership(&dg, 6, 42, &own, &pend); if (own || !pend) return false;
    dg_upstream_ownership(&dg, 7, 42, &own, &pend); if (own || pend) return false;

    /* Split loopback/filter-chain pairing via node.link-group (no explicit link between halves). */
    DgNode n_lb_in = { .id = 20, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-1" };
    DgNode n_lb_out = { .id = 21, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-1" };
    DgNode n_vg_in = { .id = 22, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .group = "fc-1" };
    DgNode n_vg_out = { .id = 23, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .group = "fc-1" };
    DgNode *lb_nodes[] = { &n_own_inst, &n_lb_in, &n_lb_out, &n_vg_in, &n_vg_out };
    DgRoute lb_routes[] = {
        { .id = 200, .out_node = 1, .out_port = 1, .in_node = 20, .in_port = 1 },
        { .id = 201, .out_node = 1, .out_port = 1, .in_node = 22, .in_port = 1 },
        { .id = 202, .out_node = 999, .out_port = 1, .in_node = 21, .in_port = 1 }, /* missing node 999 */
    };
    DesktopGraph dg_lb = { .nodes = lb_nodes, .n_nodes = 5, .routes = lb_routes, .n_routes = 3 };
    dg_upstream_ownership(&dg_lb, 21, 42, &own, &pend); if (!own) return false;
    dg_upstream_ownership(&dg_lb, 23, 42, &own, &pend); if (!own) return false;
    /* Missing upstream node and overflow are unknown (pending), never external. */
    dg_upstream_ownership(&dg_lb, 999, 42, &own, &pend); if (own || !pend) return false;
    dg_lb.overflow = true;
    dg_upstream_ownership(&dg_lb, 21, 42, &own, &pend); if (own || !pend) return false;
    /* Direct app: guard rejects own, uninformed, and missing, without failing
     * an informed external node on unrelated graph overflow. */
    if (dg_app_direct_allowed(&dg, 1, 42) || dg_app_direct_allowed(&dg, 3, 42) ||
        dg_app_direct_allowed(&dg, 6, 42) || dg_app_direct_allowed(&dg, 999, 42)) return false;
    if (!dg_app_direct_allowed(&dg, 2, 42) || !dg_app_direct_allowed(&dg, 5, 42)) return false;
    dg.overflow = true;
    if (!dg_app_direct_allowed(&dg, 5, 42)) return false;
    dg.overflow = false;

    /* Upstream app: guard rejects own-fed filters and paired branches; overflow
     * blocks grouped/non-leaf targets while keeping zero-input leaf apps open. */
    bool ovf = false;
    dg_app_capture_ownership(&dg_lb, 21, PW_ID_ANY, 42, &own, &pend, &ovf);
    if (own || !pend || !ovf) return false;
    dg_lb.overflow = false;
    dg_app_capture_ownership(&dg_lb, 21, PW_ID_ANY, 42, &own, &pend, &ovf); if (!own || ovf) return false;
    dg_app_capture_ownership(&dg_lb, 23, PW_ID_ANY, 42, &own, &pend, &ovf); if (!own || ovf) return false;
    dg_app_capture_ownership(&dg, 4, PW_ID_ANY, 42, &own, &pend, &ovf); if (!own || ovf) return false;
    DgNode n_leaf = { .id = 29, .client_id = PW_ID_ANY, .informed = true, .n_input_known = true, .n_input_ports = 0, .pid = 88 };
    DgNode *ovf_nodes[] = { &n_leaf, &n_lb_out };
    DesktopGraph dg_ovf = { .nodes = ovf_nodes, .n_nodes = 2, .overflow = true };
    dg_app_capture_ownership(&dg_ovf, 29, PW_ID_ANY, 42, &own, &pend, &ovf);
    if (own || pend || ovf) return false;
    dg_app_capture_ownership(&dg_ovf, 21, PW_ID_ANY, 42, &own, &pend, &ovf);
    if (own || !pend || !ovf) return false;

    /* External-only paired filter chain stays allowed; unrelated uninformed node
     * does not mark it pending, while an uninformed node linked into it does. */
    DgNode n_ext_fc_in = { .id = 30, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .link_group = "ext-fc" };
    DgNode n_ext_fc_out = { .id = 31, .client_id = PW_ID_ANY, .informed = true, .is_virtual = true, .pid = 77, .link_group = "ext-fc" };
    DgNode n_cap = { .id = 32, .client_id = PW_ID_ANY, .informed = true, .pid = 42 };
    DgNode n_new = { .id = 33, .client_id = PW_ID_ANY, .informed = false };
    DgNode *fc_nodes[] = { &n_ext, &n_own_inst, &n_ext_fc_in, &n_ext_fc_out, &n_cap, &n_new };
    DgRoute fc_routes[] = {
        { .id = 250, .out_node = 5, .out_port = 1, .in_node = 30, .in_port = 1 },
        { .id = 251, .out_node = 31, .out_port = 1, .in_node = 32, .in_port = 1 },
        { .id = 252, .out_node = 1, .out_port = 1, .in_node = 32, .in_port = 2 },
    };
    DesktopGraph dg_fc = { .nodes = fc_nodes, .n_nodes = 6, .clients = clients, .n_clients = 1, .routes = fc_routes, .n_routes = 2 };
    dg_app_capture_ownership(&dg_fc, 31, 32, 42, &own, &pend, &ovf); if (own || pend || ovf) return false;
    dg_upstream_ownership(&dg_fc, 31, 42, &own, &pend); if (own || !pend) return false;
    /* Extra own link directly into the capture stream is rejected. */
    dg_fc.n_routes = 3;
    dg_app_capture_ownership(&dg_fc, 31, 32, 42, &own, &pend, &ovf); if (!own || pend) return false;
    /* Uninformed node linked into the captured branch is pending. */
    fc_routes[2] = (DgRoute){ .id = 253, .out_node = 33, .out_port = 1, .in_node = 30, .in_port = 2 };
    dg_app_capture_ownership(&dg_fc, 31, 32, 42, &own, &pend, &ovf); if (own || !pend) return false;
    /* Own monitoring routed into the filter chain's input half blocks it, not the direct external app. */
    fc_routes[2] = (DgRoute){ .id = 254, .out_node = 1, .out_port = 1, .in_node = 30, .in_port = 2 };
    dg_app_capture_ownership(&dg_fc, 31, 32, 42, &own, &pend, &ovf); if (!own) return false;
    dg_app_capture_ownership(&dg_fc, 5, PW_ID_ANY, 42, &own, &pend, &ovf); if (own || pend) return false;

    /* filter_own_app_rows drops direct own rows and marks indirect own rows blocked
     * (keeping them selectable internally) only when check_app_upstream is true. */
    Device frows[3] = { {.channels = 2}, {.channels = 2}, {.channels = 2} };
    uint32_t fnodes[3] = { 1, 31, 5 };
    uint8_t fkinds[3] = { RK_APP, RK_APP, RK_APP };
    Endpoint fl = { .dg = &dg_fc, .rows = frows, .row_nodes = fnodes, .row_kinds = fkinds, .count = 3, .cap = 3, .check_app_upstream = true };
    filter_own_app_rows(&fl);
    if (fl.count != 2 || fnodes[0] != 31 || frows[0].blocked != 1 || fnodes[1] != 5 || frows[1].blocked != 0) return false;
    fl.check_app_upstream = false;
    filter_own_app_rows(&fl);
    if (fl.count != 2 || frows[0].blocked != 0 || frows[1].blocked != 0) return false;

    /* Distinct node.link-group values do not merge through a shared node.group. */
    DgNode a_in = { .id = 40, .client_id = 10, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-a", .group = "sched-1" };
    DgNode a_out = { .id = 41, .client_id = 10, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-a", .group = "sched-1" };
    DgNode b_in = { .id = 42, .client_id = 10, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-b", .group = "sched-1" };
    DgNode b_out = { .id = 43, .client_id = 10, .informed = true, .is_virtual = true, .pid = 77, .link_group = "loopback-b", .group = "sched-1" };
    DgNode v_c1 = { .id = 44, .client_id = 10, .informed = true, .is_virtual = true, .pid = 77, .group = "sched-2" };
    DgNode v_c2 = { .id = 45, .client_id = 11, .informed = true, .is_virtual = true, .pid = 78, .group = "sched-2" };
    DgClient c11 = { .id = 11, .informed = true, .pid = 78 };
    DgClient *sg_clients[] = { &c_uninf, &c11 };
    DgNode *sg_nodes[] = { &n_ext, &n_own_inst, &a_in, &a_out, &b_in, &b_out, &v_c1, &v_c2 };
    DgRoute sg_routes[] = {
        { .id = 260, .out_node = 5, .out_port = 1, .in_node = 40, .in_port = 1 },
        { .id = 261, .out_node = 1, .out_port = 1, .in_node = 42, .in_port = 1 },
        { .id = 262, .out_node = 1, .out_port = 1, .in_node = 44, .in_port = 1 },
    };
    DesktopGraph dg_sg = { .nodes = sg_nodes, .n_nodes = 8, .clients = sg_clients, .n_clients = 2, .routes = sg_routes, .n_routes = 3 };
    dg_app_capture_ownership(&dg_sg, 41, PW_ID_ANY, 42, &own, &pend, &ovf); if (own || pend) return false;
    dg_app_capture_ownership(&dg_sg, 43, PW_ID_ANY, 42, &own, &pend, &ovf); if (!own) return false;
    dg_app_capture_ownership(&dg_sg, 45, PW_ID_ANY, 42, &own, &pend, &ovf); if (own || pend) return false;

    /* Large external graph (2-half remap + 200 distinct upstream nodes) does not truncate. */
    enum { BIG_N = 203 };
    DgNode *big_store = calloc(BIG_N, sizeof(*big_store));
    DgNode **big_ptrs = calloc(BIG_N, sizeof(*big_ptrs));
    DgRoute *big_routes = calloc(BIG_N, sizeof(*big_routes));
    if (!big_store || !big_ptrs || !big_routes) { free(big_store); free(big_ptrs); free(big_routes); return false; }
    for (uint32_t i = 0; i < BIG_N; ++i) {
        big_store[i] = (DgNode){ .id = 500 + i, .client_id = PW_ID_ANY, .informed = true, .pid = 88 };
        big_ptrs[i] = &big_store[i];
    }
    big_store[0].is_virtual = big_store[1].is_virtual = true;
    strcpy(big_store[0].link_group, "big-rm");
    strcpy(big_store[1].link_group, "big-rm");
    for (uint32_t i = 0; i < 200; ++i) {
        big_routes[i] = (DgRoute){ .id = 700 + i, .out_node = 502 + i, .out_port = 1,
                                   .in_node = i == 0 ? 500 : 501 + i, .in_port = 1 };
    }
    DesktopGraph dg_big = { .nodes = big_ptrs, .n_nodes = 202, .routes = big_routes, .n_routes = 200 };
    dg_app_capture_ownership(&dg_big, 501, PW_ID_ANY, 42, &own, &pend, &ovf);
    bool big_ok = !own && !pend && !ovf;
    big_store[202].has_instance = true; big_store[202].own_instance = true;
    big_routes[200] = (DgRoute){ .id = 901, .out_node = 702, .out_port = 1, .in_node = 701, .in_port = 1 };
    dg_big.n_nodes = 203; dg_big.n_routes = 201;
    dg_app_capture_ownership(&dg_big, 501, PW_ID_ANY, 42, &own, &pend, &ovf);
    big_ok = big_ok && own && !pend && !ovf;
    free(big_store); free(big_ptrs); free(big_routes);
    if (!big_ok) return false;

    /* Ring generation gating: preserves onset and quarantined blocks, drops only revoked ones. */
    Endpoint ge = { .input = true, .filtered_app = true };
    atomic_init(&ge.dg_safe, true);
    Block gb0 = { .pts = 10, .gen = 0 }, gb1 = { .pts = 20, .gen = 0 }, gb2 = { .pts = 30, .gen = 1 }, gout = {0};
    if (!push(&ge.ring, &gb0) || pop_gated(&ge, &gout) != 1 || gout.pts != 10) return false;
    if (!push(&ge.ring, &gb1)) return false;
    atomic_store(&ge.dg_safe, false); /* pending quarantine: flush_gen unchanged */
    if (pop_gated(&ge, &gout) != 0) return false;
    atomic_store(&ge.dg_safe, true);
    if (pop_gated(&ge, &gout) != 1 || gout.pts != 20) return false;
    if (!push(&ge.ring, &gb0)) return false;
    atomic_store(&ge.dg_safe, false);
    atomic_store(&ge.flush_gen, 1);
    atomic_store(&ge.dg_safe, true);
    if (!push(&ge.ring, &gb2)) return false;
    if (pop_gated(&ge, &gout) != 1 || gout.pts != 30 || pop_gated(&ge, &gout) != 0) return false;
    /* Pending read after a generation advance drops only gen < fg, keeping current-gen blocks. */
    Block stale = { .pts = 40, .gen = 1 }, cur1 = { .pts = 50, .gen = 2 }, cur2 = { .pts = 60, .gen = 2 };
    if (!push(&ge.ring, &stale) || !push(&ge.ring, &cur1) || !push(&ge.ring, &cur2)) return false;
    atomic_store(&ge.flush_gen, 2);
    atomic_store(&ge.dg_safe, false); /* read_flush_gen is still 1 */
    if (pop_gated(&ge, &gout) != 0) return false;
    atomic_store(&ge.dg_safe, true);
    if (pop_gated(&ge, &gout) != 1 || gout.pts != 50) return false;
    if (pop_gated(&ge, &gout) != 1 || gout.pts != 60 || pop_gated(&ge, &gout) != 0) return false;

    /* Unchecked app rows stay retained internally as blocked=1 when checking upstream. */
    Device urows[2] = { {.channels = 2}, {.channels = 2} };
    uint32_t unodes[2] = { 9001, 5 }; /* 9001 absent from dg_fc */
    uint8_t ukinds[2] = { RK_APP, RK_APP };
    Endpoint ul = { .dg = &dg_fc, .rows = urows, .row_nodes = unodes, .row_kinds = ukinds, .count = 2, .cap = 2, .check_app_upstream = true };
    filter_own_app_rows(&ul);
    if (ul.count != 2 || unodes[0] != 9001 || urows[0].blocked != 1 || unodes[1] != 5 || urows[1].blocked != 0) return false;
    /* Evicting a non-app node makes room for app identity bindings at the node cap. */
    DgNode *ev_non = calloc(1, sizeof(*ev_non));
    DgNode *ev_app = calloc(1, sizeof(*ev_app));
    if (!ev_non || !ev_app) { free(ev_non); free(ev_app); return false; }
    ev_non->id = 800; ev_non->is_app = false;
    ev_app->id = 801; ev_app->is_app = true;
    DgNode *ev_arr[2] = { ev_app, ev_non };
    DesktopGraph dg_ev = { .nodes = ev_arr, .n_nodes = 2, .cap_nodes = 2 };
    if (!dg_evict_non_app(&dg_ev) || dg_ev.n_nodes != 1 || dg_ev.nodes[0]->id != 801) { free(ev_app); return false; }
    if (dg_evict_non_app(&dg_ev)) { free(ev_app); return false; }
    free(ev_app);

    /* Route overflow still tracks links entering the live capture stream (including pre-id). */
    DgRoute *full_routes = calloc(DG_MAX_ROUTES, sizeof(*full_routes));
    if (!full_routes) return false;
    for (uint32_t i = 0; i < DG_MAX_ROUTES; ++i)
        full_routes[i] = (DgRoute){ .id = 10000 + i, .out_node = 29, .out_port = 1, .in_node = 900, .in_port = 1 };
    DgNode *ro_nodes[] = { &n_leaf, &n_own_inst, &n_lb_out };
    DesktopGraph dg_ro = { .nodes = ro_nodes, .n_nodes = 3, .routes = full_routes, .n_routes = DG_MAX_ROUTES, .cap_routes = DG_MAX_ROUTES };
    Endpoint re = { .input = true, .filtered_app = true, .dg = &dg_ro, .target_id = 29 };
    /* Unrelated 4097th link overflows general table, leaving direct leaf safe. */
    dg_record_link(&re, true, 32, (DgRoute){ .id = 20000, .out_node = 29, .out_port = 1, .in_node = 901, .in_port = 1 });
    dg_app_capture_ownership(&dg_ro, 29, 32, 42, &own, &pend, &ovf);
    bool ro_ok = dg_ro.overflow && !own && !pend && !ovf && dg_ro.n_in_cap == 0;
    /* 4098th link from own monitor into cap_id (even before cap_id is known) is retained and blocks. */
    dg_record_link(&re, true, PW_ID_ANY, (DgRoute){ .id = 20001, .out_node = 1, .out_port = 1, .in_node = 32, .in_port = 1 });
    dg_app_capture_ownership(&dg_ro, 29, 32, 42, &own, &pend, &ovf);
    ro_ok = ro_ok && own;
    /* Removing that link restores leaf safety; overflowing in_cap fails closed with overflow=true. */
    dg_removed(&re, 20001);
    dg_app_capture_ownership(&dg_ro, 29, 32, 42, &own, &pend, &ovf);
    ro_ok = ro_ok && !own && !pend && !ovf;
    for (uint32_t i = 0; i <= DG_MAX_CAP_ROUTES; ++i)
        dg_record_link(&re, true, 32, (DgRoute){ .id = 21000 + i, .out_node = 29, .out_port = 1, .in_node = 32, .in_port = 1 });
    dg_app_capture_ownership(&dg_ro, 29, 32, 42, &own, &pend, &ovf);
    ro_ok = ro_ok && !own && pend && ovf;
    free(full_routes);
    if (!ro_ok) return false;

    /* Losing an unresolved pending route marks pending_lost so quarantined audio is revoked. */
    DgRoute pl_routes[1] = { { .id = 30000, .out_node = 33, .out_port = 1, .in_node = 30, .in_port = 1 } };
    DesktopGraph dg_pl = { .nodes = fc_nodes, .n_nodes = 6, .clients = clients, .n_clients = 1, .routes = pl_routes, .n_routes = 1, .app_was_pending = true };
    Endpoint ple = { .input = true, .filtered_app = true, .dg = &dg_pl, .target_id = 31 };
    dg_removed(&ple, 30000);
    if (!dg_pl.pending_lost) return false;

    /* 300 duplicate external edges + 1 own edge must not drop the own edge. */
    DgRoute many[301];
    for (uint32_t i = 0; i < 300; ++i) many[i] = (DgRoute){ .id = 300 + i, .out_node = 5, .out_port = 1, .in_node = 4, .in_port = 1 };
    many[300] = (DgRoute){ .id = 999, .out_node = 1, .out_port = 1, .in_node = 4, .in_port = 1 };
    DesktopGraph dg_many = { .nodes = nodes, .n_nodes = 8, .clients = clients, .n_clients = 1, .routes = many, .n_routes = 301 };
    dg_upstream_ownership(&dg_many, 4, 42, &own, &pend); if (!own) return false;
    /* 300 distinct missing upstream nodes overflow the walk stack -> pending=true, never external. */
    for (uint32_t i = 0; i < 300; ++i) many[i] = (DgRoute){ .id = 300 + i, .out_node = 1000 + i, .out_port = 1, .in_node = 4, .in_port = 1 };
    dg_many.n_routes = 300;
    dg_upstream_ownership(&dg_many, 4, 42, &own, &pend); if (own || !pend) return false;

    /* route() parses desktop-exclude-own: only for input. */
    Endpoint ei = { .input = true }, eo = { .input = false };
    const char *u = "desktop-exclude-own:";
    if (!route(&ei, (const uint8_t *)u, strlen(u)) || !ei.filtered_desktop || ei.target[0] != '\0') return false;
    if (route(&eo, (const uint8_t *)u, strlen(u))) return false;
    Endpoint ai = { .input = true }, ao = { .input = false };
    const char *au = "app:88";
    if (!route(&ai, (const uint8_t *)au, strlen(au)) || !ai.filtered_app || ai.filtered_desktop || strcmp(ai.target, "88")) return false;
    if (route(&ao, (const uint8_t *)au, strlen(au))) return false;
    return true;
}

uint32_t blood_pw_ring_test(void) {
    if (!check_buffers() || !check_port_policy() || !check_desktop_graph_policy()) return 0;
    Exercise x = {0};
    Block b = {0};
    for (unsigned i = 0; i < DEPTH; ++i) if (!push(&x.ring, &b)) return 0;
    if (push(&x.ring, &b)) return 0;
    for (unsigned i = 0; i < DEPTH; ++i) if (!pop(&x.ring, &b)) return 0;
    pthread_t thread;
    if (pthread_create(&thread, NULL, producer, &x)) return 0;
    uint64_t until = blood_pw_now() + 5*TICKS;
    uint32_t count = 0;
    while (count < 10000 && blood_pw_now() < until) {
        if (!pop(&x.ring, &b)) { sched_yield(); continue; }
        float value = (float)(count+1);
        if (b.pts != (int64_t)(count+1)*Q*STEP || b.pcm[0] != value || b.pcm[2*Q-1] != -value) break;
        ++count;
    }
    atomic_store(&x.quit, true);
    pthread_join(thread, NULL);
    return count;
}
