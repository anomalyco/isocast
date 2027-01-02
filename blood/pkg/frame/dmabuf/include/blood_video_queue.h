#ifndef BLOOD_VIDEO_QUEUE_H
#define BLOOD_VIDEO_QUEUE_H
/* Native Linux encoder queue. Each provider instantiates a separate packet
 * bank and supplies the driver operations below. No driver call runs under
 * the packet lock. Sessions are individually serialized; leases outlive close. */
#include "blood_dmabuf.h"
#include <pthread.h>
#include <stdlib.h>
#include <string.h>

enum { SESSIONS = 32, DEPTH = 64, PACKETS = SESSIONS * DEPTH * 2,
       MAX_HEADER = 65536, MAX_SAMPLE = 64 * 1024 * 1024 };
enum { INVALID = -1, STALE = -2, FULL = -3, FAULT = -4, DISABLED = -5,
       OLD_EPOCH = -6, OVERFLOW = -7, NEED_CONFIG = -8 };
enum { AVC = 1, HEVC = 2, AV1 = 4, TEN_BIT = 8, B_FRAMES = 16, DYNAMIC = 32 };
enum { CBR, VBR, CQP, QVBR, QUALITY };

typedef struct {
    uint32_t codec, format, width, height, profile, level, keyint, bframes;
    uint32_t mode, kbps, peak, quality, qp_i, qp_p, qp_b;
    uint32_t primaries, transfer, matrix, full, constrained, preset, low;
    uint64_t num, den;
} Settings;

typedef struct {
    uint64_t token, length;
    int64_t pts, dts, duration;
    uint64_t epoch;
    uint32_t kind, track;
} Output;

typedef struct {
    Output out;
    uint64_t surface, serial;
    bool force;
} Input;

typedef struct {
    uint64_t id;
    Settings c;
    void *driver;
    uint64_t submitted, epoch, config_epoch;
    bool force, sent_config, eos, failed;
    int32_t status;
    unsigned pending, head, count, first, completed;
    Output ready[DEPTH];
    uint64_t returned[DEPTH];
    uint8_t header[MAX_HEADER], record[MAX_HEADER];
    uint32_t header_size, record_size;
} Session;

static int start(Session *);
static int submit(Session *, const BloodDmaSurface *, Input);
static int drain(Session *, bool);
static int change(Session *, uint32_t, uint32_t);
static void stop(Session *);

typedef struct {
    uint64_t owner;
    uint32_t generation;
    bool leased;
    uint8_t *data;
    size_t len;
} Packet;

static Packet packets[PACKETS];
static unsigned cursor;
static pthread_mutex_t packet_lock = PTHREAD_MUTEX_INITIALIZER;
static Session sessions[SESSIONS];
static pthread_mutex_t owners[SESSIONS];
static pthread_once_t session_once = PTHREAD_ONCE_INIT;
static uint32_t generations[SESSIONS];

static void init_sessions(void) {
    for (unsigned i = 0; i < SESSIONS; ++i) pthread_mutex_init(&owners[i], NULL);
}

static Session *get(uint64_t id) {
    unsigned i = (uint32_t)id;
    if (!id || i >= SESSIONS) return NULL;
    pthread_once(&session_once, init_sessions);
    pthread_mutex_lock(&owners[i]);
    if (sessions[i].id == id) return &sessions[i];
    pthread_mutex_unlock(&owners[i]);
    return NULL;
}

static int put(Session *s, int rc) {
    pthread_mutex_unlock(&owners[s - sessions]);
    return rc;
}

static uint64_t reserve(uint64_t owner) {
    uint64_t t = 0;
    pthread_mutex_lock(&packet_lock);
    for (unsigned n = 0; n < PACKETS; ++n) {
        unsigned i = cursor++ % PACKETS;
        Packet *p = &packets[i];
        if (p->owner || p->generation == UINT32_MAX) continue;
        p->owner = owner;
        t = ((uint64_t)PACKET_BANK << 48) | ((uint64_t)i << 32) | ++p->generation;
        break;
    }
    pthread_mutex_unlock(&packet_lock);
    return t;
}

static Packet *packet(uint64_t token) {
    uint16_t slot = token >> 32;
    if (token >> 48 != PACKET_BANK || slot >= PACKETS) return NULL;
    Packet *p = &packets[slot];
    return p->owner && p->generation == (uint32_t)token ? p : NULL;
}

static void discard(Packet *p) {
    free(p->data);
    p->data = NULL;
    p->len = p->owner = 0;
    p->leased = false;
}

static void cancel(uint64_t token) {
    pthread_mutex_lock(&packet_lock);
    Packet *p = packet(token);
    if (p && !p->leased) discard(p);
    pthread_mutex_unlock(&packet_lock);
}

void LEAF(release)(uint64_t token) {
    pthread_mutex_lock(&packet_lock);
    Packet *p = packet(token);
    if (p && p->leased) discard(p);
    pthread_mutex_unlock(&packet_lock);
}

uint64_t LEAF(read)(uint64_t token, uint8_t *dst, size_t len) {
    pthread_mutex_lock(&packet_lock);
    Packet *p = packet(token);
    size_t n = p && p->leased && (!len || len >= p->len) ? p->len : 0;
    if (len && n) memcpy(dst, p->data, n);
    pthread_mutex_unlock(&packet_lock);
    return n;
}

uint32_t LEAF(occupied)(uint64_t id) {
    unsigned n = 0;
    pthread_mutex_lock(&packet_lock);
    if (id) for (unsigned i = 0; i < PACKETS; ++i) n += packets[i].owner == id;
    pthread_mutex_unlock(&packet_lock);
    return n;
}

static void complete(Session *s, uint64_t surface) {
    s->returned[(s->first + s->completed++) % DEPTH] = surface;
}

bool LEAF(completed)(uint64_t id, uint64_t *token) {
    Session *s = get(id);
    if (!s) return false;
    bool ready = s->completed != 0;
    if (ready) { *token = s->returned[s->first++ % DEPTH]; --s->completed; }
    put(s, 0);
    return ready;
}

/* Convert three- and four-byte Annex B prefixes, omitting parameter sets
 * from avc1/hvc1 samples. The Blood parsers build the configuration record. */
static size_t start_code(const uint8_t *src, size_t n, size_t i) {
    for (; i + 2 < n; ++i) if (!src[i] && !src[i+1] && src[i+2] == 1) return i;
    return n;
}

static int enqueue(Session *s, Output out, const uint8_t *src, size_t len) {
    if (!src || !len || len > MAX_SAMPLE || s->count >= DEPTH) return FAULT;
    uint8_t *dst = malloc(len + len / 3 + 4);
    if (!dst) return FAULT;
    size_t n = 0;
    bool collect = !s->header_size;
    if (s->c.codec == AV1) { memcpy(dst, src, len); n = len; }
    else for (size_t pos = start_code(src, len, 0); pos < len;) {
        size_t begin = pos + 3;
        pos = start_code(src, len, begin);
        size_t end = pos;
        while (end > begin && !src[end-1]) --end;
        if (begin == end) continue;
        bool avc = s->c.codec == AVC;
        unsigned type = avc ? src[begin] & 31 : (src[begin] >> 1) & 63;
        size_t size = end - begin;
        if (avc ? type == 7 || type == 8 : type >= 32 && type <= 34) {
            if (collect) {
                if (size + 4 > MAX_HEADER - s->header_size) { free(dst); return OVERFLOW; }
                memcpy(s->header + s->header_size, "\0\0\0\1", 4);
                memcpy(s->header + s->header_size + 4, src + begin, size);
                s->header_size += size + 4;
            }
            continue;
        }
        if (type == (avc ? 9u : 35u)) continue;
        dst[n++] = size >> 24; dst[n++] = size >> 16;
        dst[n++] = size >> 8; dst[n++] = size;
        memcpy(dst + n, src + begin, size);
        n += size;
    }
    if (!n || !s->header_size) { free(dst); return FAULT; }
    pthread_mutex_lock(&packet_lock);
    Packet *p = packet(out.token);
    if (!p || p->data) { pthread_mutex_unlock(&packet_lock); free(dst); return FAULT; }
    p->data = dst;
    p->len = n;
    pthread_mutex_unlock(&packet_lock);
    out.length = n;
    s->ready[(s->head + s->count++) % DEPTH] = out;
    return 0;
}

int32_t LEAF(open)(const Settings *c, uint64_t *id) {
    if (!c || !c->width || !c->height || !c->num || !c->den || !c->keyint ||
        c->width > 16384 || c->height > 16384 || ((c->width | c->height) & 1) ||
        c->num > UINT32_MAX || c->den > UINT32_MAX || c->peak > UINT32_MAX / 1000 ||
        c->kbps > UINT32_MAX / 1000 || c->bframes > 4) return INVALID;
    pthread_once(&session_once, init_sessions);
    for (unsigned i = 0; i < SESSIONS; ++i) {
        if (pthread_mutex_trylock(&owners[i])) continue;
        Session *s = &sessions[i];
        if (s->id || generations[i] == UINT32_MAX) { put(s, 0); continue; }
        memset(s, 0, sizeof(*s));
        s->c = *c;
        s->id = ((uint64_t)++generations[i] << 32) | i;
        int rc = start(s);
        if (rc) { stop(s); s->id = 0; }
        else *id = s->id;
        return put(s, rc);
    }
    return FULL;
}

int32_t LEAF(submit)(uint64_t id, uint64_t token, int64_t pts, int64_t duration,
                     uint64_t epoch, uint32_t track, bool force) {
    Session *s = get(id);
    if (!s) return STALE;
    if (s->eos || s->failed) return put(s, FAULT);
    if (duration <= 0 || s->submitted == UINT64_MAX) return put(s, INVALID);
    if (epoch < s->epoch) return put(s, OLD_EPOCH);
    if (s->count + s->pending >= DEPTH || s->completed + s->pending >= DEPTH) return put(s, FULL);
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return put(s, INVALID);
    Input in = { .out = { .pts = pts, .dts = pts, .duration = duration, .epoch = epoch, .track = track },
                 .surface = token, .serial = s->submitted + 1,
                 .force = force || s->force || !s->submitted || epoch != s->epoch };
    int rc = INVALID;
    if (v->image.width == s->c.width && v->image.height == s->c.height && v->image.fourcc == s->c.format) {
        in.out.token = reserve(id);
        rc = in.out.token ? submit(s, v, in) : FULL;
    }
    blood_dmabuf_release(v);
    if (rc) cancel(in.out.token);
    else { s->epoch = epoch; ++s->submitted; s->force = false; }
    return put(s, rc);
}

int32_t LEAF(poll)(uint64_t id, Output *out) {
    Session *s = get(id);
    if (!s) return STALE;
    if (!s->count && !s->failed) {
        int rc = drain(s, false);
        if (rc) return put(s, rc);
    }
    if (!s->count) return put(s, s->failed ? FAULT : 0);
    if (!s->record_size) return put(s, NEED_CONFIG);
    *out = s->ready[s->head % DEPTH];
    bool config = !s->sent_config || s->config_epoch != out->epoch;
    if (config) {
        uint64_t token = reserve(id);
        if (!token) return put(s, FULL);
        out->token = token; out->kind = 3; out->duration = 0; out->length = s->record_size;
    }
    pthread_mutex_lock(&packet_lock);
    Packet *p = packet(out->token);
    if (!p) { pthread_mutex_unlock(&packet_lock); return put(s, FAULT); }
    if (config) {
        p->data = malloc(s->record_size);
        if (!p->data) { discard(p); pthread_mutex_unlock(&packet_lock); return put(s, FAULT); }
        memcpy(p->data, s->record, s->record_size);
        p->len = s->record_size;
        s->sent_config = true; s->config_epoch = out->epoch;
    } else { ++s->head; --s->count; }
    p->leased = true;
    pthread_mutex_unlock(&packet_lock);
    return put(s, 1);
}

/* Format 0 is a cached record; otherwise return the raw sequence type. */
uint64_t LEAF(config)(uint64_t id, uint8_t *dst, size_t n, uint32_t *format) {
    Session *s = get(id);
    if (!s) return 0;
    *format = s->record_size ? 0 : s->c.codec;
    size_t size = s->record_size ? s->record_size : s->header_size;
    if (size && n >= size) memcpy(dst, s->record_size ? s->record : s->header, size);
    put(s, 0);
    return size;
}

int32_t LEAF(install)(uint64_t id, const uint8_t *src, size_t n) {
    Session *s = get(id);
    if (!s) return STALE;
    if (!n || n > MAX_HEADER) return put(s, INVALID);
    memcpy(s->record, src, n);
    s->record_size = n;
    return put(s, 0);
}

int32_t LEAF(status)(uint64_t id) {
    Session *s = get(id);
    return s ? put(s, s->status) : STALE;
}

int32_t LEAF(control)(uint64_t id, uint32_t op, uint32_t value) {
    Session *s = get(id);
    if (!s) return STALE;
    if (op == 4) { s->failed = true; return put(s, 0); }
    if (s->failed) return put(s, FAULT);
    if (s->eos) return put(s, op == 3 ? 0 : INVALID);
    if (op == 0) { s->force = true; return put(s, 0); }
    if (op == 1 && (!value || value > UINT32_MAX / 1000 || s->c.mode == CQP || s->c.mode == QUALITY))
        return put(s, INVALID);
    if (op == 3) {
        int rc = drain(s, true);
        if (!rc) s->eos = true;
        return put(s, rc);
    }
    return put(s, change(s, op, value));
}

void LEAF(close)(uint64_t id) {
    Session *s = get(id);
    if (!s) return;
    if (!s->failed && !s->eos) (void)drain(s, true);
    stop(s);
    pthread_mutex_lock(&packet_lock);
    for (unsigned i = 0; i < PACKETS; ++i) {
        Packet *p = &packets[i];
        if (p->owner == id && !p->leased) discard(p);
    }
    pthread_mutex_unlock(&packet_lock);
    s->id = 0;
    put(s, 0);
}
#endif
