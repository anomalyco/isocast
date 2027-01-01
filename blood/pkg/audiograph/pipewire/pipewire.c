#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/raw-utils.h>

/* Core and registry methods are inline interface dispatch. Everything
 * else, including the thread loop, is bound from one optional module. */
#define PW_API(X) \
    X(init) X(thread_loop_new) X(thread_loop_get_loop) X(thread_loop_start) \
    X(thread_loop_stop) X(thread_loop_lock) X(thread_loop_unlock) \
    X(thread_loop_signal) X(thread_loop_get_time) X(thread_loop_timed_wait_full) \
    X(thread_loop_destroy) X(context_new) X(context_destroy) X(context_connect) \
    X(core_disconnect) X(proxy_destroy) X(properties_new) X(properties_set) \
    X(properties_free) X(stream_new) X(stream_destroy) X(stream_add_listener) \
    X(stream_connect) X(stream_disconnect) X(stream_dequeue_buffer) \
    X(stream_queue_buffer) X(stream_get_time_n)
#define DECLARE(name) __typeof__(&pw_##name) name;
static struct { PW_API(DECLARE) } pw;
#undef DECLARE
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;

static void load(void) {
    void *lib = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define BIND(name) if (!(pw.name = dlsym(lib, "pw_" #name))) { dlclose(lib); return; }
    PW_API(BIND)
#undef BIND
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

typedef struct { int64_t pts; float pcm[2*Q]; } Block;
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

typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp;
    char uid[512], name[512];
} Device;

typedef struct {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_stream *stream;
    struct spa_hook core_hook, registry_hook, stream_hook;
    bool started, synced, streaming;
    int seq;
    Device *rows;
    size_t count, cap;
    char target[512];
    const char *kind;
    uint32_t target_id;
    bool input, stereo;
    uint32_t first, channels;
    _Atomic bool broken;
    _Atomic uint64_t xruns, frames;
    Ring ring;
    /* Below this point only the data thread accesses state while active. */
    Block partial;
    uint32_t offset;
    int64_t next_pts;
} Endpoint;

static void xrun(Endpoint *e) { atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed); }

static int64_t capture_time(Endpoint *e) {
    struct pw_time t = {0};
    if (!pw.stream_get_time_n(e->stream, &t, sizeof(t)) && t.now > 0) {
        int64_t start = (int64_t)ticks(t.now);
        if (t.delay > 0 && t.rate.denom && t.rate.num) {
            double delay = (double)t.delay * t.rate.num * TICKS / t.rate.denom;
            if (delay < start) start -= (int64_t)delay;
        }
        return start;
    }
    return (int64_t)blood_pw_now();
}

typedef struct { uint8_t *data; size_t step; bool silent; } Plane;
static float sample(Plane p, unsigned i) {
    float x = 0;
    if (!p.silent) memcpy(&x, p.data + i*p.step, sizeof(x));
    return x;
}

static void transfer(Endpoint *e, Plane left, Plane right, uint32_t n, int64_t pts) {
    if (e->input && pts < e->next_pts) pts = e->next_pts;
    for (uint32_t i = 0; i < n; ++i) {
        unsigned k = e->offset;
        if (e->input) {
            if (!k) e->partial.pts = pts + (int64_t)i*STEP;
            e->partial.pcm[k] = sample(left, i);
            e->partial.pcm[Q+k] = sample(right, i);
            if (k+1 == Q && !push(&e->ring, &e->partial)) xrun(e);
        } else {
            if (!k && !pop(&e->ring, &e->partial)) { xrun(e); break; }
            memcpy(left.data + i*left.step, &e->partial.pcm[k], sizeof(float));
            if (e->stereo) memcpy(right.data + i*right.step, &e->partial.pcm[Q+k], sizeof(float));
        }
        e->offset = (k+1) % Q;
    }
    if (e->input) e->next_pts = pts + (int64_t)n*STEP;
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
    uint32_t l = e->first, r = l + e->stereo;
    Plane a = planes[planar ? l : 0], z = planes[planar ? r : 0];
    if (!planar) { a.data += l*sizeof(float); z.data += r*sizeof(float); }
    transfer(e, a, z, n, pts);
    return true;
}

/* RT entry: no allocation, waits, locks, logging or runtime callbacks. */
static void process(void *data) {
    Endpoint *e = data;
    struct pw_buffer *b = pw.stream_dequeue_buffer(e->stream);
    if (!b) { xrun(e); return; }
    if (!buffers(e, b, e->input ? capture_time(e) : 0)) {
        e->offset = 0;
        xrun(e);
    }
    if (pw.stream_queue_buffer(e->stream, b) < 0) xrun(e);
}

static void signal_error(Endpoint *e) {
    atomic_store(&e->broken, true);
    pw.thread_loop_signal(e->loop, false);
}

static void state(void *data, enum pw_stream_state old, enum pw_stream_state current, const char *error) {
    (void)error;
    Endpoint *e = data;
    e->streaming = current == PW_STREAM_STATE_STREAMING;
    if (current == PW_STREAM_STATE_ERROR ||
        (current == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED))
        signal_error(e);
    else pw.thread_loop_signal(e->loop, false);
}

static void core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq; (void)message;
    if (id == PW_ID_CORE || res == -EPIPE || res == -ENODEV) signal_error(data);
}

static void done(void *data, uint32_t id, int seq) {
    Endpoint *e = data;
    if (id == PW_ID_CORE && e->seq == seq) {
        e->synced = true;
        pw.thread_loop_signal(e->loop, false);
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

static void describe(Endpoint *e, uint32_t id, const struct spa_dict *props, const char *kind) {
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *serial = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
    const char *key = serial && *serial ? serial : name;
    if (!key || !*key || strlen(key) + strlen(kind) >= sizeof(e->target)) return;
    if (e->kind) {
        if (!strcmp(e->kind, kind) && (!strcmp(e->target, key) || (name && !strcmp(e->target, name))))
            e->target_id = id;
        return;
    }
    if (e->count++ >= e->cap) return;
    Device *d = &e->rows[e->count-1];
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
    if (!label || !*label) label = name && *name ? name : key;
    memcpy(d->name, label, strnlen(label, sizeof(d->name)-1));
}

static void global(void *data, uint32_t id, uint32_t permissions, const char *type,
                   uint32_t version, const struct spa_dict *props) {
    (void)permissions; (void)version;
    Endpoint *e = data;
    if (!props || strcmp(type, PW_TYPE_INTERFACE_Node)) return;
    const char *cls = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!cls) return;
    if (!strcmp(cls, "Audio/Source") || !strcmp(cls, "Audio/Source/Virtual"))
        describe(e, id, props, "source:");
    else if (!strcmp(cls, "Audio/Sink")) {
        describe(e, id, props, "sink:");
        describe(e, id, props, "monitor:");
    } else if (!strcmp(cls, "Stream/Output/Audio")) describe(e, id, props, "app:");
}

static void removed(void *data, uint32_t id) {
    Endpoint *e = data;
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
    if (e->stream) {
        pw.stream_disconnect(e->stream);
        pw.stream_destroy(e->stream);
    }
    if (e->registry) pw.proxy_destroy((struct pw_proxy *)e->registry);
    if (e->core) pw.core_disconnect(e->core);
    if (e->context) pw.context_destroy(e->context);
    if (e->loop) pw.thread_loop_destroy(e->loop);
    free(e);
}

uint64_t blood_pw_list(Device *rows, size_t capacity) {
    Endpoint *e = calloc(1, sizeof(*e));
    if (!e) return 0;
    e->rows = rows;
    e->cap = rows ? capacity : 0;
    size_t n = 0;
    if (connect_graph(e)) {
        pw.thread_loop_lock(e->loop);
        if (await_state(e, &e->synced)) n = e->count;
        e->cap = 0;
        pw.thread_loop_unlock(e->loop);
    }
    destroy(e);
    return n;
}

static bool route(Endpoint *e, const uint8_t *uid, size_t n) {
    if (!n) return true;
    if (!uid || n >= sizeof(e->target) || memchr(uid, 0, n)) return false;
    const char *kinds[] = { "source:", "monitor:", "app:", "sink:" };
    for (unsigned i = 0; i < 4; ++i) {
        size_t len = strlen(kinds[i]);
        if (n <= len || memcmp(kinds[i], uid, len)) continue;
        if (e->input != (i != 3)) return false;
        e->kind = kinds[i];
        memcpy(e->target, uid+len, n-len);
        return true;
    }
    return false;
}

static bool link_stream(Endpoint *e) {
    if (!await_state(e, &e->synced) || (e->kind && e->target_id == PW_ID_ANY)) return false;
    struct pw_properties *props = pw.properties_new(
        PW_KEY_MEDIA_TYPE, "Audio", PW_KEY_MEDIA_CATEGORY, e->input ? "Capture" : "Playback",
        PW_KEY_MEDIA_ROLE, "Production", PW_KEY_NODE_LATENCY, "128/48000",
        PW_KEY_NODE_NAME, e->input ? "blood.capture" : "blood.render", NULL);
    if (!props) return false;
    if (e->kind && (pw.properties_set(props, PW_KEY_TARGET_OBJECT, e->target) < 0 ||
                    pw.properties_set(props, "node.dont-fallback", "true") < 0 ||
                    (!strcmp(e->kind, "monitor:") &&
                     pw.properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, "true") < 0))) {
        pw.properties_free(props);
        return false;
    }
    e->stream = pw.stream_new(e->core, e->input ? "Audio capture" : "Audio render", props);
    if (!e->stream) return false;
    pw.stream_add_listener(e->stream, &e->stream_hook, &stream_events, e);
    struct spa_audio_info_raw info = { .format = SPA_AUDIO_FORMAT_F32P,
        .rate = RATE, .channels = e->channels, .position = { SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR } };
    if (e->channels == 1) info.position[0] = SPA_AUDIO_CHANNEL_MONO;
    if (e->channels > 2) info.flags = SPA_AUDIO_FLAG_UNPOSITIONED;
    uint8_t data[2048];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(data, sizeof(data));
    const struct spa_pod *params[2];
    params[0] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    info.format = SPA_AUDIO_FORMAT_F32;
    params[1] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    enum pw_stream_flags flags = PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS |
                                 PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_DONT_RECONNECT;
    if (!params[0] || !params[1] ||
        pw.stream_connect(e->stream, e->input ? PW_DIRECTION_INPUT : PW_DIRECTION_OUTPUT,
                          PW_ID_ANY, flags, params, 2) < 0) return false;
    return await_state(e, &e->streaming);
}

typedef struct { Endpoint *endpoint; uint32_t gen; } Slot;
static Slot slots[SLOTS];
static pthread_mutex_t control = PTHREAD_MUTEX_INITIALIZER;

static Endpoint *lookup(uint64_t h) {
    uint32_t i = (uint32_t)h;
    return i < SLOTS && slots[i].gen == h >> 32 ? slots[i].endpoint : NULL;
}

uint64_t blood_pw_open(const uint8_t *uid, size_t n, uint32_t first, bool stereo, bool input) {
    if (first >= SPA_AUDIO_MAX_CHANNELS - (unsigned)stereo) return 0;
    Endpoint *e = calloc(1, sizeof(*e));
    if (!e) return 0;
    e->input = input;
    e->first = first;
    e->stereo = stereo;
    e->channels = first + 1 + stereo;
    if (!route(e, uid, n) || !connect_graph(e)) { destroy(e); return 0; }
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

int32_t blood_pw_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2*Q || !dst || !pts) return STALE;
    if (pthread_mutex_trylock(&control)) return 0;
    Endpoint *e = lookup(h);
    Block b;
    int rc = !e || !e->input ? STALE : atomic_load(&e->broken) ? DEVICE : (int)pop(&e->ring, &b);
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

int32_t blood_pw_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate, bool *hfp) {
    pthread_mutex_lock(&control);
    Endpoint *e = lookup(h);
    int rc = !e ? STALE : atomic_load(&e->broken) ? DEVICE : 1;
    if (rc == 1) {
        *xruns = atomic_load_explicit(&e->xruns, memory_order_relaxed);
        *frames = atomic_load_explicit(&e->frames, memory_order_relaxed);
        *rate = RATE;
        *hfp = false;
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

static bool check_buffers(void) {
    Endpoint e = { .input = true, .channels = 2, .stereo = true };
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
    return buffers(&e, &pb, 0) && l[0] == 0 && r[Q-1] == 0 && atomic_load(&e.xruns) == 1;
}

uint32_t blood_pw_ring_test(void) {
    if (!check_buffers()) return 0;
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
