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
#include <pipewire/extensions/metadata.h>
#include <spa/param/audio/raw-utils.h>

/* Core, registry and metadata methods are inline interface dispatch.
 * Everything else, including the thread loop, is bound from one optional module. */
#define PW_API(X) \
    X(init) X(thread_loop_new) X(thread_loop_get_loop) X(thread_loop_start) \
    X(thread_loop_stop) X(thread_loop_lock) X(thread_loop_unlock) \
    X(thread_loop_signal) X(thread_loop_get_time) X(thread_loop_timed_wait_full) \
    X(thread_loop_destroy) X(context_new) X(context_destroy) X(context_connect) \
    X(core_disconnect) X(proxy_destroy) X(properties_new) X(properties_new_string) \
    X(properties_get) X(properties_set) \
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

typedef struct {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_metadata *metadata;
    struct pw_stream *stream;
    struct spa_hook core_hook, registry_hook, metadata_hook, stream_hook;
    bool started, synced, scan_done, streaming, metadata_listening;
    bool want_ports, want_defaults;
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
    const char *kind;
    uint32_t target_id;
    bool input, stereo;
    uint32_t first, second, channels, target_channels;
    bool have_target_pos;
    uint32_t target_pos[SPA_AUDIO_MAX_CHANNELS];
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
    uint32_t l = e->first, r = e->stereo ? e->second : e->first;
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

static int metadata_property(void *data, uint32_t subject, const char *key,
                             const char *type, const char *value) {
    (void)type;
    Endpoint *e = data;
    if (subject != 0 || e->scan_done) return 0;
    if (!key) {
        e->default_source[0] = '\0';
        e->default_sink[0] = '\0';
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
    return 0;
}

static const struct pw_metadata_events metadata_events = {
    .version = PW_VERSION_METADATA_EVENTS, .property = metadata_property
};

static void describe(Endpoint *e, uint32_t id, const struct spa_dict *props, const char *kind) {
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *serial = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
    const char *key = serial && *serial ? serial : name;
    if (!key || !*key || strlen(key) + strlen(kind) >= sizeof(e->target)) return;
    if (e->kind) {
        if (!strcmp(e->kind, kind) && (!strcmp(e->target, key) || (name && !strcmp(e->target, name)))) {
            e->target_id = id;
            e->target_channels = number(spa_dict_lookup(props, PW_KEY_AUDIO_CHANNELS), 0, SPA_AUDIO_MAX_CHANNELS);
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
    if (!props || e->scan_done) return;
    if (!strcmp(type, PW_TYPE_INTERFACE_Metadata)) {
        if (!e->want_defaults || e->metadata) return;
        const char *mname = spa_dict_lookup(props, PW_KEY_METADATA_NAME);
        if (!mname || strcmp(mname, "default")) return;
        e->metadata = pw_registry_bind(e->registry, id, type, PW_VERSION_METADATA, 0);
        if (e->metadata && pw_metadata_add_listener(e->metadata, &e->metadata_hook, &metadata_events, e) >= 0) {
            e->metadata_listening = true;
        }
        return;
    }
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

static bool sync_roundtrip(Endpoint *e) {
    e->synced = false;
    e->seq = pw_core_sync(e->core, PW_ID_CORE, 0);
    if (e->seq < 0) return false;
    return await_state(e, &e->synced);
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
    if (e->metadata) {
        if (e->metadata_listening) spa_hook_remove(&e->metadata_hook);
        pw.proxy_destroy((struct pw_proxy *)e->metadata);
    }
    if (e->registry) pw.proxy_destroy((struct pw_proxy *)e->registry);
    if (e->core) pw.core_disconnect(e->core);
    if (e->context) pw.context_destroy(e->context);
    if (e->loop) pw.thread_loop_destroy(e->loop);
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
        e->row_nodes = calloc(e->cap, sizeof(*e->row_nodes));
        e->row_kinds = calloc(e->cap, sizeof(*e->row_kinds));
        e->row_names = calloc(e->cap, 512);
        if (!e->row_nodes || !e->row_kinds || !e->row_names) { destroy(e); return 0; }
    }
    size_t n = 0;
    if (connect_graph(e)) {
        pw.thread_loop_lock(e->loop);
        /* First barrier discovers globals (including the "default" metadata
         * object); second barrier flushes its initial property events. */
        if (await_state(e, &e->synced) && (!e->metadata_listening || sync_roundtrip(e))) {
            e->scan_done = true;
            apply_port_counts(e);
            n = e->count;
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
        PW_KEY_NODE_NAME, e->input ? "blood.capture" : "blood.render", NULL);
    if (!props) return false;
    if (e->kind && (pw.properties_set(props, PW_KEY_TARGET_OBJECT, e->target) < 0 ||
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
    return true;
}

uint32_t blood_pw_ring_test(void) {
    if (!check_buffers() || !check_port_policy()) return 0;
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
