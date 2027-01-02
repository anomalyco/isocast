/* The host supplies Cisco's prebuilt binary. No automatic download, embedded
 * codec, or compile-time dependency on an OpenH264 SDK. */
#ifdef __linux__
#define _GNU_SOURCE
#endif
#include "abi.h"
#ifdef __linux__
#include "loader.h"
#endif
#include <limits.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
typedef HMODULE Library;
static SRWLOCK mutex = SRWLOCK_INIT;
static void lock(void) { AcquireSRWLockExclusive(&mutex); }
static void unlock(void) { ReleaseSRWLockExclusive(&mutex); }
static void unload(Library lib) { FreeLibrary(lib); }
static Library load(const char *path) {
    wchar_t name[32768];
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, path, -1, name, 32768)) return NULL;
    return LoadLibraryExW(name, NULL, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
}
#define RESOLVE(lib, name) GetProcAddress(lib, name)
#else
#include <dlfcn.h>
#include <pthread.h>
typedef void *Library;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static void lock(void) { pthread_mutex_lock(&mutex); }
static void unlock(void) { pthread_mutex_unlock(&mutex); }
static void unload(Library lib) { dlclose(lib); }
static Library load(const char *path) { return dlopen(path, RTLD_NOW | RTLD_LOCAL); }
#define RESOLVE(lib, name) dlsym(lib, name)
#endif

enum { INVALID = -1, STALE = -2, BUSY = -3, FAULT = -4, DISABLED = -5, OLD_EPOCH = -6, FULL = -7 };
enum { BANKS = 32, SLOTS = 64, SESSIONS = 32, PACKETS = 512, PACKET_BANK = 0x4f48,
       MAX_BYTES = 64 * 1024 * 1024, MAX_DIM = 4096, MAX_KBPS = 100000 };

typedef struct {
    Library lib;
    int (*create)(Encoder **);
    void (*destroy)(Encoder *);
    void (*version)(Version *);
    unsigned minor;
} Api;

static bool bind_handle(Api *api, Library lib) {
    if (!lib) return false;
#define GET(field, sym) do { \
    void (*addr)(void) = (void (*)(void))RESOLVE(lib, sym); \
    if (!addr) goto bad; \
    memcpy(&api->field, &addr, sizeof(addr)); \
} while (0)
    GET(version, "WelsGetCodecVersionEx");
    GET(create, "WelsCreateSVCEncoder");
    GET(destroy, "WelsDestroySVCEncoder");
#undef GET
    Version v = {0};
    api->version(&v);
#ifdef __linux__
    if (v.major != 2 || v.minor < 6) goto bad;
#else
    if (v.major != 2 || (v.minor != 5 && v.minor != 6)) goto bad;
#endif
    // Reject stub libraries such as Fedora's noopenh264, which export the
    // symbols and report version 2.6 but cannot create an encoder.
    Encoder *probe = NULL;
    if (api->create(&probe) || !probe || !*probe) {
        if (probe) api->destroy(probe);
        goto bad;
    }
    api->destroy(probe);
    api->lib = lib;
    api->minor = v.minor;
    return true;
bad:
    unload(lib);
    return false;
}

#ifdef __linux__
static bool bind_ctx(void *ctx, void *lib) {
    return bind_handle((Api *)ctx, lib);
}
#endif

static bool bind_library(Api *api, const char *name) {
#ifdef __linux__
    return oh264_bind_supplied(bind_ctx, api, load(name));
#else
    return bind_handle(api, load(name));
#endif
}

/* An explicit override is authoritative, including when incompatible. */
static bool resolve(Api *api, const uint8_t *path, size_t len) {
    if (len) {
        if (!path || len > 32767 || memchr(path, 0, len)) return false;
        char *p = malloc(len + 1);
        if (!p) return false;
        memcpy(p, path, len);
        p[len] = 0;
        bool ok = bind_library(api, p);
        free(p);
        return ok;
    }
#ifdef _WIN32
    /* Environment variables use UTF-16 independently of the C locale. */
    wchar_t wide[32768];
    DWORD n = GetEnvironmentVariableW(L"BLOOD_OPENH264_PATH", wide, 32768);
    if (n >= 32768) return false;
    if (n) return bind_handle(api, LoadLibraryExW(wide, NULL, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS));
    return bind_library(api, "openh264.dll");
#elif defined(__linux__)
    return oh264_load_default_linux(bind_ctx, api);
#else
    const char *override = getenv("BLOOD_OPENH264_PATH");
    if (override && *override) return bind_library(api, override);
#ifdef __APPLE__
    return bind_library(api, "libopenh264.dylib");
#else
    return bind_library(api, "libopenh264.so.8") || bind_library(api, "libopenh264.so.7") ||
           bind_library(api, "libopenh264.so");
#endif
#endif
}

int32_t blood_oh264_probe(void) {
    Api a = {0};
    if (!resolve(&a, NULL, 0)) return DISABLED;
    unload(a.lib);
    return 0;
}

typedef struct {
    uint32_t width, height, format, level, keyint, mode, kbps, peak, quality, preset;
    uint32_t primaries, transfer, matrix, full;
    uint64_t num, den;
} Settings;

typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t track, force, width, height, format;
} Input;

typedef struct {
    uint64_t token, length;
    int64_t pts, duration;
    uint64_t epoch;
    uint32_t kind, track;
} Output;

typedef struct { uint8_t *pixels; uint32_t generation, format; } Image;
typedef struct { uint16_t id, count; uint32_t width, height; Image slots[SLOTS]; } Bank;
typedef struct { uint8_t *bytes; Output meta; bool leased; } Packet;
typedef struct {
    uint64_t handle, epoch;
    Api api;
    Encoder *encoder;
    Settings settings;
    int active_qp;
    int active_min_qp;
    int quality_warn_qp;
    int highest_warn_qp;
    uint32_t frames_since_dense;
    uint32_t recover_backoff;
    bool force, started, initialized, rc_fallback, degraded;
    uint8_t *config;
    size_t config_size;
    Packet *queue[SLOTS];
    unsigned head, count;
    /* Both slots are reserved before encoding: conversion cannot encounter
     * backpressure after the encoder has advanced its reference picture. */
    Packet *sample, *header;
} Session;

static Bank banks[BANKS];
static Session sessions[SESSIONS];
static Packet packets[PACKETS];
static uint32_t image_generation, session_generation, packet_generation;

static bool dimensions(uint32_t w, uint32_t h) {
    return w >= 16 && h >= 16 && w <= MAX_DIM && h <= MAX_DIM && !((w | h) & 1);
}

static Bank *bank(uint16_t id) {
    for (unsigned i = 0; i < BANKS; ++i) if (banks[i].id == id) return &banks[i];
    return NULL;
}

int32_t blood_oh264_alloc_bank(uint16_t id, uint16_t n, uint32_t w, uint32_t h) {
    if (!id || id == PACKET_BANK || !n || n > SLOTS || !dimensions(w, h)) return INVALID;
    lock();
    Bank *b = bank(id) ? NULL : bank(0);
    if (b) *b = (Bank){.id = id, .count = n, .width = w, .height = h};
    unlock();
    return b ? 0 : BUSY;
}

int32_t blood_oh264_free_bank(uint16_t id) {
    if (!id) return INVALID;
    lock();
    Bank *b = bank(id);
    if (b) {
        for (unsigned i = 0; i < b->count; ++i) free(b->slots[i].pixels);
        *b = (Bank){0};
    }
    unlock();
    return b ? 0 : INVALID;
}

/* Tight Y+UV or Y+U+V. Invalidate the previous token only on success. */
int32_t blood_oh264_write(uint16_t id, uint16_t index, uint32_t format,
                          const uint8_t *src, size_t len, uint64_t *token) {
    if (!id || !src || !token || format > 1) return INVALID;
    lock();
    int rc = INVALID;
    Bank *b = bank(id);
    if (!b || index >= b->count) goto done;
    size_t y = (size_t)b->width * b->height;
    if (len != y + y / 2) goto done;
    rc = FULL;
    if (image_generation == UINT32_MAX) goto done;
    Image *im = &b->slots[index];
    if (!im->pixels) im->pixels = malloc(len);
    if (!im->pixels) goto done;
    if (format == 1) memcpy(im->pixels, src, len);
    else {
        memcpy(im->pixels, src, y);
        for (size_t i = 0; i < y / 4; ++i) {
            im->pixels[y + i] = src[y + 2*i];
            im->pixels[y + y/4 + i] = src[y + 2*i + 1];
        }
    }
    im->format = format;
    im->generation = ++image_generation;
    *token = ((uint64_t)id << 48) | ((uint64_t)index << 32) | im->generation;
    rc = 0;
done:
    unlock();
    return rc;
}

static Image *lookup(const Input *in, const Settings *c) {
    Bank *b = bank((uint16_t)(in->token >> 48));
    unsigned i = (uint16_t)(in->token >> 32);
    if (!b || i >= b->count || b->width != c->width || b->height != c->height ||
        in->width != c->width || in->height != c->height || in->format != c->format) return NULL;
    Image *im = &b->slots[i];
    if (im->generation != (uint32_t)in->token || im->format != c->format || !im->pixels) return NULL;
    return im;
}

static Session *session(uint64_t id) {
    uint32_t i = (uint32_t)id;
    return id && i < SESSIONS && sessions[i].handle == id ? &sessions[i] : NULL;
}

static void reset_encoder(Session *s) {
    if (s->initialized && s->encoder) (*s->encoder)->uninitialize(s->encoder);
    if (s->encoder) s->api.destroy(s->encoder);
    s->encoder = NULL;
    s->initialized = false;
}

static int initialize_cfg(Session *s, const Settings *c, int rc_mode, int qp, int min_qp) {
    if (s->api.create(&s->encoder) || !s->encoder || !*s->encoder) return DISABLED;
    Encoder *enc = s->encoder;
    int quiet = 0;
    (*enc)->set(enc, OPT_TRACE, &quiet);
    Ext26 ext = {0};
    if ((*enc)->defaults(enc, &ext)) return FAULT;
    Ext25 *e = &ext.common;
    int target = (int)c->kbps * 1000;
    float fps = (float)((double)c->num / (double)c->den);
    e->base = (Base){0, (int)c->width, (int)c->height, target, rc_mode, fps};
    e->temporal_count = e->spatial_count = 1;
    e->period = c->keyint;
    e->strategy = 0;
    e->complexity = (int)c->preset;
    e->threads = 1;
    e->padding = (c->mode == 0 && rc_mode == RC_BITRATE) ? 1 : 0;
    e->entropy = 0;
    e->skip = false;
    e->scene_detect = false;
    e->crop = true;
    e->peak = (int)c->peak * 1000;
    if (min_qp >= 0) {
        e->min_qp = min_qp;
        if (e->max_qp < min_qp) e->max_qp = 51;
    }
    Spatial *l = &e->layers[0];
    l->width = (int)c->width;
    l->height = (int)c->height;
    l->fps = fps;
    l->bitrate = target;
    l->peak = e->peak;
    l->profile = BASELINE;
    l->level = (int)c->level;
    l->signal = l->color = true;
    l->full = c->full != 0;
    l->video_format = 5;
    l->primaries = (uint8_t)c->primaries;
    l->transfer = (uint8_t)c->transfer;
    l->matrix = (uint8_t)c->matrix;
    if (rc_mode == RC_OFF) {
        e->adaptive_qp = false;
        l->qp = qp;
    }
    if ((*enc)->initialize_ext(enc, &ext)) return INVALID;
    s->initialized = true;
    s->settings = *c;
    return 0;
}

/* Match Rust Linux's recording quality ladder (1..=100 -> QP 38..=16). */
static int quality_qp(uint32_t quality) {
    return 38 - (int)(quality * 22u / 100u);
}

static int initialize(Session *s, const Settings *c) {
    int rc_mode = c->mode == 2 ? RC_OFF : RC_BITRATE;
    int qp = c->mode == 2 ? quality_qp(c->quality) : 0;
    s->active_qp = c->mode == 2 ? qp : 0;
    s->active_min_qp = -1;
    s->quality_warn_qp = 0;
    s->highest_warn_qp = 0;
    s->frames_since_dense = 0;
    s->recover_backoff = 1;
    s->rc_fallback = false;
    s->degraded = false;
    return initialize_cfg(s, c, rc_mode, qp, -1);
}

static Packet *reserve(void) {
    if (packet_generation == UINT32_MAX) return NULL;
    for (unsigned i = 0; i < PACKETS; ++i) {
        Packet *p = &packets[i];
        if (!p->meta.token) {
            p->meta.token = ((uint64_t)PACKET_BANK << 48) | ((uint64_t)i << 32) | ++packet_generation;
            return p;
        }
    }
    return NULL;
}

static void discard(Packet *p) {
    if (!p) return;
    free(p->bytes);
    *p = (Packet){0};
}

static void cancel(Session *s) {
    discard(s->sample);
    discard(s->header);
    s->sample = s->header = NULL;
    s->force = true;
}

static void shutdown_encoder(Session *s) {
    cancel(s);
    for (unsigned i = 0; i < s->count; ++i) discard(s->queue[(s->head + i) % SLOTS]);
    free(s->config);
    if (s->initialized) (*s->encoder)->uninitialize(s->encoder);
    if (s->encoder) s->api.destroy(s->encoder);
    if (s->api.lib) unload(s->api.lib);
    *s = (Session){0};
}

static bool valid_level(unsigned level) {
    return !level || (level >= 9 && level <= 13) || (level >= 20 && level <= 22) ||
           (level >= 30 && level <= 32) || (level >= 40 && level <= 42) ||
           (level >= 50 && level <= 52);
}

int32_t blood_oh264_open(const Settings *c, const uint8_t *path, size_t len, uint64_t *id) {
    if (!c || !id || !dimensions(c->width, c->height) || c->format > 1 || c->mode > 2 ||
        !c->keyint || c->keyint > INT_MAX || !c->den || c->num < c->den ||
        (double)c->num / (double)c->den > 60 || (c->mode == 2 && c->quality == 0) || c->quality > 100 || c->preset > 2 ||
        !c->kbps || c->kbps > c->peak || c->peak > MAX_KBPS || !valid_level(c->level)) return INVALID;
    int rc = BUSY;
    lock();
    for (unsigned i = 0; i < SESSIONS; ++i) {
        Session *s = &sessions[i];
        if (s->handle) continue;
        if (session_generation == UINT32_MAX) { rc = FULL; break; }
        rc = resolve(&s->api, path, len) ? initialize(s, c) : DISABLED;
        if (!rc) *id = s->handle = ((uint64_t)++session_generation << 32) | i;
        else shutdown_encoder(s);
        break;
    }
    unlock();
    return rc;
}

static bool bs_valid(const Bitstream *bs, bool old, int *count_out, int *bytes_out, int *type_out) {
    int count = old ? bs->old.count : bs->current.count;
    int bytes = old ? bs->old.size : bs->current.size;
    int type = old ? bs->old.type : bs->current.type;
    if (count < 1 || count > 128 || bytes <= 0 || bytes > MAX_BYTES) return false;
    *count_out = count;
    *bytes_out = bytes;
    *type_out = type;
    return true;
}

/* OpenH264 allocates a fixed compressed frame buffer per resolution. On very
 * dense frames (dense text, high-contrast noise), EncodeFrame overflows it,
 * uninitializes its own context, and returns cmMallocMemeError (3). Rebuild
 * the encoder with a stepped-up QP and retry as an IDR so the take stays alive. */
static void note_degraded(Session *s, int qp) {
    s->degraded = true;
    s->frames_since_dense = 1;
    if (s->recover_backoff == 0) s->recover_backoff = 1;
    if (qp > s->highest_warn_qp) {
        s->highest_warn_qp = qp;
        s->quality_warn_qp = qp;
    }
}

static bool recover_dense(Session *s, const Picture26 *picture, Bitstream *bs, bool old,
                          int *count_out, int *bytes_out, int *type_out) {
    Settings cfg = s->settings;
    /* In CBR/VBR mode, first try raising min_qp under RC_BITRATE to keep rate control. */
    if (cfg.mode != 2 && !s->rc_fallback) {
        static const int min_qps[] = {30, 38, 46};
        for (size_t i = 0; i < sizeof(min_qps) / sizeof(min_qps[0]); ++i) {
            if (min_qps[i] <= s->active_min_qp) continue;
            reset_encoder(s);
            if (initialize_cfg(s, &cfg, RC_BITRATE, 0, min_qps[i]) != 0) continue;
            memset(bs, 0, sizeof(*bs));
            int erc = (*s->encoder)->encode(s->encoder, picture, bs);
            if (erc == 3) s->initialized = false;
            if (erc == 0 && bs_valid(bs, old, count_out, bytes_out, type_out)) {
                s->active_min_qp = min_qps[i];
                note_degraded(s, min_qps[i]);
                return true;
            }
        }
    }
    int base = s->active_qp > 0 ? s->active_qp : (cfg.mode == 2 ? quality_qp(cfg.quality) : 51);
    int qp = base + 6;
    if (qp < 26) qp = 26;
    if (qp > 51) qp = 51;
    for (;;) {
        reset_encoder(s);
        if (initialize_cfg(s, &cfg, RC_OFF, qp, -1) == 0) {
            memset(bs, 0, sizeof(*bs));
            int erc = (*s->encoder)->encode(s->encoder, picture, bs);
            if (erc == 3) s->initialized = false;
            if (erc == 0 && bs_valid(bs, old, count_out, bytes_out, type_out)) {
                s->active_qp = qp;
                s->active_min_qp = -1;
                if (cfg.mode != 2) s->rc_fallback = true;
                note_degraded(s, qp);
                return true;
            }
        }
        if (qp >= 51) break;
        qp += 6;
        if (qp > 51) qp = 51;
    }
    reset_encoder(s);
    return false;
}

static int encode(Session *s, const Input *in, Image *image, uint64_t *length) {
    bool want_key = s->force || in->force || (s->started && in->epoch != s->epoch);
    bool tried_recover = false;
    if (s->degraded && s->frames_since_dense >= 1) {
        uint32_t wait_frames = s->settings.keyint > 0 ? s->settings.keyint : 30u;
        uint32_t backoff = s->recover_backoff ? s->recover_backoff : 1u;
        uint64_t threshold = (uint64_t)wait_frames * (uint64_t)backoff;
        if (threshold > 480u) threshold = 480u;
        if ((want_key && s->frames_since_dense >= wait_frames) ||
            (uint64_t)s->frames_since_dense >= threshold) {
            Settings cfg = s->settings;
            int target_qp = cfg.mode == 2 ? quality_qp(cfg.quality) : 51;
            int try_rc = RC_BITRATE, try_qp = 0, try_min = -1;
            bool full_recover = true;
            if (cfg.mode == 2) {
                int next_qp = s->active_qp > 0 ? s->active_qp - 6 : target_qp;
                if (next_qp <= target_qp) {
                    next_qp = target_qp;
                    full_recover = true;
                } else {
                    full_recover = false;
                }
                try_rc = RC_OFF;
                try_qp = next_qp;
            } else if (!s->rc_fallback && s->active_min_qp > 30) {
                try_min = s->active_min_qp > 38 ? 38 : 30;
                full_recover = false;
            }
            reset_encoder(s);
            if (initialize_cfg(s, &cfg, try_rc, try_qp, try_min) == 0) {
                tried_recover = true;
                s->frames_since_dense = 1;
                if (cfg.mode == 2) {
                    s->active_qp = try_qp;
                    s->degraded = !full_recover;
                } else {
                    s->rc_fallback = false;
                    s->active_qp = 0;
                    s->active_min_qp = try_min;
                    s->degraded = !full_recover;
                }
            }
        }
    }
    if (!s->encoder || !s->initialized) {
        Settings cfg = s->settings;
        int rc_mode = (cfg.mode == 2 || s->rc_fallback) ? RC_OFF : RC_BITRATE;
        int qp = s->active_qp > 0 ? s->active_qp : (cfg.mode == 2 ? quality_qp(cfg.quality) : 51);
        int min_qp = rc_mode == RC_BITRATE ? s->active_min_qp : -1;
        reset_encoder(s);
        if (initialize_cfg(s, &cfg, rc_mode, qp, min_qp) != 0) return FAULT;
    }
    Encoder *enc = s->encoder;
    if (want_key && (*enc)->force(enc, true, -1)) return FAULT;
    int w = (int)in->width, h = (int)in->height, y = w * h;
    uint8_t *data = image->pixels;
    Picture26 picture = {.common = {I420, {w, w / 2, w / 2, 0},
        {data, data + y, data + y + y/4, NULL}, w, h, in->pts / 141120}};
    Bitstream bs = {0};
    bool old = s->api.minor == 5;
    int count = 0, bytes = 0, type = 0;
    int erc = (*enc)->encode(enc, &picture, &bs);
    if (erc == 3) s->initialized = false;
    if (erc != 0 || !bs_valid(&bs, old, &count, &bytes, &type)) {
        if (tried_recover && s->recover_backoff < 8u) s->recover_backoff *= 2u;
        if (!recover_dense(s, &picture, &bs, old, &count, &bytes, &type)) return FAULT;
    } else if (tried_recover) {
        s->recover_backoff = 1u;
        if (!s->degraded) s->highest_warn_qp = 0;
    } else if (s->degraded) {
        ++s->frames_since_dense;
    }
    Packet *p = s->sample;
    p->bytes = malloc((size_t)bytes);
    if (!p->bytes) return FULL;
    int used = 0;
    for (int i = 0; i < count; ++i) {
        const Layer25 *l = old ? &bs.old.layers[i] : &bs.current.layers[i].common;
        if (l->count < 1 || l->count > 128 || !l->data || !l->lengths) return FAULT;
        int n = 0;
        for (int j = 0; j < l->count; ++j) {
            int size = l->lengths[j];
            if (size <= 0 || size > bytes - used - n) return FAULT;
            n += size;
        }
        memcpy(p->bytes + used, l->data, (size_t)n);
        used += n;
    }
    if (used != bytes) return FAULT;
    p->meta = (Output){p->meta.token, (uint64_t)used, in->pts, in->duration,
                       in->epoch, type == IDR ? 0u : 1u, in->track};
    *length = (uint64_t)used;
    return 0;
}

int32_t blood_oh264_encode(uint64_t id, const Input *in, uint64_t *length) {
    if (!in || !length || in->duration <= 0) return INVALID;
    lock();
    Session *s = session(id);
    int rc = STALE;
    if (!s) goto done;
    if (s->started && in->epoch < s->epoch) { rc = OLD_EPOCH; goto done; }
    Image *image = lookup(in, &s->settings);
    if (!image) { rc = INVALID; goto done; }
    rc = BUSY;
    if (s->sample || s->count > SLOTS - 2) goto done;
    s->sample = reserve();
    s->header = reserve();
    if (s->sample && s->header) rc = encode(s, in, image, length);
    if (rc) cancel(s);
done:
    unlock();
    return rc;
}

int32_t blood_oh264_annexb(uint64_t id, uint8_t *dst, size_t len) {
    lock();
    Session *s = session(id);
    bool ok = s && s->sample && dst && s->sample->meta.length == len;
    if (ok) memcpy(dst, s->sample->bytes, len);
    unlock();
    return ok ? 0 : FAULT;
}

static uint8_t *duplicate(const uint8_t *src, size_t n) {
    uint8_t *p = malloc(n);
    if (p) memcpy(p, src, n);
    return p;
}

static void enqueue(Session *s, Packet *p) {
    s->queue[(s->head + s->count) % SLOTS] = p;
    ++s->count;
}

/* Publish decoder configuration and its first sample atomically. */
int32_t blood_oh264_commit(uint64_t id, const uint8_t *cfg, size_t n, const uint8_t *src, size_t len) {
    lock();
    Session *s = session(id);
    int rc = STALE;
    if (!s || !s->sample) goto done;
    Packet *p = s->sample, *h = s->header;
    rc = FAULT;
    if (!src || !len || len > MAX_BYTES || n > 65536 || (n && !cfg) || (!n && !s->config)) goto fail;
    bool change = n && (n != s->config_size || memcmp(cfg, s->config, n));
    bool emit = change || !s->started || p->meta.epoch != s->epoch;
    rc = FULL;
    if (emit) {
        size_t size = n ? n : s->config_size;
        h->bytes = duplicate(n ? cfg : s->config, size);
        if (!h->bytes) goto fail;
        h->meta = (Output){h->meta.token, size, p->meta.pts, 0, p->meta.epoch, 3, p->meta.track};
    }
    free(p->bytes);
    p->bytes = duplicate(src, len);
    if (!p->bytes) goto fail;
    p->meta.length = len;
    if (change) {
        uint8_t *copy = duplicate(cfg, n);
        if (!copy) goto fail;
        free(s->config);
        s->config = copy;
        s->config_size = n;
    }
    if (emit) enqueue(s, h);
    else discard(h);
    enqueue(s, p);
    s->epoch = p->meta.epoch;
    s->started = true;
    s->force = false;
    s->sample = s->header = NULL;
    rc = 0;
    goto done;
fail:
    cancel(s);
done:
    unlock();
    return rc;
}

int32_t blood_oh264_poll(uint64_t id, Output *out) {
    if (!out) return INVALID;
    lock();
    Session *s = session(id);
    int rc = s ? 0 : STALE;
    if (s && s->count) {
        Packet *p = s->queue[s->head];
        s->head = (s->head + 1) % SLOTS;
        --s->count;
        p->leased = true;
        *out = p->meta;
        rc = 1;
    }
    unlock();
    return rc;
}

static Packet *leased(uint64_t token) {
    unsigned i = (uint16_t)(token >> 32);
    if (i >= PACKETS || packets[i].meta.token != token || !packets[i].leased) return NULL;
    return &packets[i];
}

static uint64_t copy_out(uint8_t *dst, size_t cap, const uint8_t *src, size_t len) {
    if (!cap) return len;
    if (!dst || !src || cap < len) return 0;
    memcpy(dst, src, len);
    return len;
}

uint64_t blood_oh264_read(uint64_t token, uint8_t *dst, size_t cap) {
    lock();
    Packet *p = leased(token);
    uint64_t n = p ? copy_out(dst, cap, p->bytes, p->meta.length) : 0;
    unlock();
    return n;
}

uint64_t blood_oh264_config(uint64_t id, uint8_t *dst, size_t cap) {
    lock();
    Session *s = session(id);
    uint64_t n = s ? copy_out(dst, cap, s->config, s->config_size) : 0;
    unlock();
    return n;
}

void blood_oh264_release(uint64_t token) {
    lock();
    discard(leased(token));
    unlock();
}

static int set_max_bitrate(Encoder *enc, int bps) {
    /* OpenH264 updates sSpatialLayers[0].iMaxSpatialBitrate for BASE_LAYER
     * and iMaxBitrate for ALL_LAYERS. Update both together. */
    Bitrate layer = {BASE_LAYER, bps};
    Bitrate total = {ALL_LAYERS, bps};
    return (*enc)->set(enc, OPT_MAX_BITRATE, &layer) || (*enc)->set(enc, OPT_MAX_BITRATE, &total);
}

static int tune(Session *s, unsigned kbps) {
    Settings *c = &s->settings;
    if (!kbps || kbps > MAX_KBPS || c->mode == 2 || (c->mode == 1 && kbps > c->peak)) return INVALID;
    if (s->rc_fallback || !s->encoder || !s->initialized) {
        Settings next = *c;
        if (!next.mode) next.peak = kbps;
        next.kbps = kbps;
        reset_encoder(s);
        if (initialize_cfg(s, &next, RC_BITRATE, 0, -1) != 0) return FAULT;
        s->rc_fallback = false;
        s->active_qp = 0;
        s->active_min_qp = -1;
        s->degraded = false;
        s->frames_since_dense = 0;
        s->recover_backoff = 1u;
        s->force = true;
        return 0;
    }
    Encoder *enc = s->encoder;
    if (!enc) return FAULT;
    int next = (int)kbps * 1000, prev_peak = (int)c->peak * 1000;
    Bitrate target = {ALL_LAYERS, next};
    Bitrate prev = {ALL_LAYERS, (int)c->kbps * 1000};
    bool raise = !c->mode && kbps > c->peak;
    if (raise && set_max_bitrate(enc, next)) {
        (void)set_max_bitrate(enc, prev_peak);
        return FAULT;
    }
    if ((*enc)->set(enc, OPT_BITRATE, &target)) {
        if (raise) (void)set_max_bitrate(enc, prev_peak);
        return FAULT;
    }
    if (!c->mode && kbps < c->peak && set_max_bitrate(enc, next)) {
        (void)set_max_bitrate(enc, prev_peak);
        (void)(*enc)->set(enc, OPT_BITRATE, &prev);
        return FAULT;
    }
    if (!c->mode) c->peak = kbps;
    c->kbps = kbps;
    return 0;
}

int32_t blood_oh264_control(uint64_t id, uint32_t op, uint32_t value) {
    lock();
    Session *s = session(id);
    int rc = STALE;
    if (s) {
        rc = 0;
        if (op == 4) cancel(s);
        else if (s->sample) rc = BUSY;
        else if (op == 0) s->force = true;
        else if (op == 1) rc = tune(s, value);
        else if (op == 5) { rc = s->quality_warn_qp; s->quality_warn_qp = 0; }
        else if (op == 6) {
            if (!s->degraded) rc = 0;
            else if (s->active_qp > 0) rc = s->active_qp;
            else rc = s->active_min_qp > 0 ? s->active_min_qp : 0;
        }
        /* No GPU work or delayed pictures: hint and flush are fences. */
        else if (op != 2 && op != 3) rc = INVALID;
    }
    unlock();
    return rc;
}

void blood_oh264_close(uint64_t id) {
    lock();
    Session *s = session(id);
    if (s) shutdown_encoder(s);
    unlock();
}
