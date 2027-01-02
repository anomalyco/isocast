#define _GNU_SOURCE
#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

// VisualOn libvo-aacenc.so.0 public ABI. VO_U32 and VO_S32 are unsigned
// long and long (including on LP64). No codec implementation is linked here.
typedef unsigned long Status;
typedef struct { long size, flag; void *virt, *phys; } MemInfo;
typedef struct {
    Status (*alloc)(long, MemInfo *);
    Status (*free)(long, void *);
    Status (*set)(long, void *, uint8_t, Status);
    Status (*copy)(long, void *, void *, Status);
    Status (*check)(long, void *, Status);
    long (*compare)(long, void *, void *, Status);
    Status (*move)(long, void *, void *, Status);
} Memory;
typedef struct { int flag; void *data; Status reserved[2]; } Init;
typedef struct { int rate, bitrate; short channels, adts; } Params;
typedef struct { uint8_t *data; Status size; long long time; } Buffer;
typedef struct { long rate, channels, bits; Status used, reserved; } Info;
typedef struct {
    Status (*init)(void **, int, Init *);
    Status (*input)(void *, Buffer *);
    Status (*output)(void *, Buffer *, Info *);
    Status (*set)(void *, long, void *);
    Status (*get)(void *, long, void *);
    Status (*destroy)(void *);
} Api;
enum { CODING_AAC = 8, PARAMS = 0x42211040, FRAMES = 1024, DELAY = 1600, TICK = 2940 };
enum { SESSIONS = 32, LEASES = 1024, QUEUE = 8, INVALID = -1, STALE = -2, BUSY = -3, FAULT = -4, DISABLED = -5 };
static Memory mem;
static Api api;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;

static bool bind_aac(void *lib) {
    if (!lib) return false;
    long (*get_api)(Api *) = dlsym(lib, "voGetAACEncAPI");
    mem.alloc = dlsym(lib, "cmnMemAlloc");
    mem.free = dlsym(lib, "cmnMemFree");
    mem.set = dlsym(lib, "cmnMemSet");
    mem.copy = dlsym(lib, "cmnMemCopy");
    mem.check = dlsym(lib, "cmnMemCheck");
    mem.compare = dlsym(lib, "cmnMemCompare");
    mem.move = dlsym(lib, "cmnMemMove");
    bool ok = get_api && mem.alloc && mem.free && mem.set && mem.copy && mem.check &&
              mem.compare && mem.move && !get_api(&api) && api.init && api.input &&
              api.output && api.set && api.destroy;
    if (!ok) dlclose(lib);
    return ok;
}

#if __has_include("packaged.inc")
#include "packaged.inc"
#endif
#ifndef ISO_PACKAGED_BUILD
#define ISO_PACKAGED_BUILD 0
#endif
#if ISO_PACKAGED_BUILD
// Retained marker checked by scripts/package-linux.sh before staging a
// prebuilt daemon; survives full LTO, --gc-sections and strip.
__attribute__((used, retain))
static const char iso_packaged_marker[] = "isocast:packaged-linux-aac=1";
#endif

static void load(void) {
#if ISO_PACKAGED_BUILD
    char self[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n > 0 && (size_t)n < sizeof self - 1) {
        self[n] = '\0';
        char *slash = strrchr(self, '/');
        if (slash && slash > self) {
            *slash = '\0';
            // Limit private lookup to the RPM's installed prefix or the
            // tarball's own lib/ directory; never traverse into a shared
            // parent via "..". Debian installs in /usr/bin without
            // /usr/lib64/isocast and falls through to system resolution.
            char lib_path[PATH_MAX], notice_path[PATH_MAX];
            int wl, wn;
            if (strcmp(self, "/usr/bin") == 0) {
                wl = snprintf(lib_path, sizeof lib_path, "/usr/lib64/isocast/libvo-aacenc.so.0");
                wn = snprintf(notice_path, sizeof notice_path, "/usr/lib64/isocast/NOTICE-vo-aacenc");
            } else {
                wl = snprintf(lib_path, sizeof lib_path, "%s/lib/libvo-aacenc.so.0", self);
                wn = snprintf(notice_path, sizeof notice_path, "%s/lib/NOTICE-vo-aacenc", self);
            }
            if (wl > 0 && (size_t)wl < sizeof lib_path) {
                void *lib = dlopen(lib_path, RTLD_NOW | RTLD_LOCAL);
                if (lib) {
                    available = bind_aac(lib);
                    return;
                }
                struct stat st;
                if (lstat(lib_path, &st) == 0 ||
                    (wn > 0 && (size_t)wn < sizeof notice_path && lstat(notice_path, &st) == 0)) {
                    return;
                }
            }
        }
    }
#endif
    available = bind_aac(dlopen("libvo-aacenc.so.0", RTLD_NOW | RTLD_LOCAL));
}

bool iso_aac_required(void) {
    return ISO_PACKAGED_BUILD != 0;
}

bool iso_aac_ready(void) {
    pthread_once(&once, load);
    return available;
}

typedef struct { uint64_t token, length; int64_t pts; uint64_t epoch; } Packet;
typedef struct { Packet meta; uint8_t data[2048]; } Lease;
typedef struct {
    uint64_t id, epoch;
    int64_t next;
    void *codec;
    uint32_t kbps, channels, head, count;
    bool started;
    Packet q[QUEUE];
} Session;

// Sessions have one media-thread owner. The writer borrows immutable packets;
// their generation-checked leases are independent of the session lifetime.
static _Thread_local Session sessions[SESSIONS];
static _Thread_local uint32_t serial;
static Lease leases[LEASES];
static uint32_t generation;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static Session *find(uint64_t id) {
    uint32_t i = id;
    return id && i < SESSIONS && sessions[i].id == id ? &sessions[i] : NULL;
}

static Lease *get(uint64_t token) {
    uint16_t i = token >> 32;
    return token && i < LEASES && leases[i].meta.token == token ? &leases[i] : NULL;
}

uint64_t iso_aac_read(uint64_t token, uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&lock);
    Lease *l = get(token);
    size_t n = l && cap >= l->meta.length ? l->meta.length : 0;
    if (n) memcpy(dst, l->data, n);
    pthread_mutex_unlock(&lock);
    return n;
}

void iso_aac_release(uint64_t token) {
    pthread_mutex_lock(&lock);
    Lease *l = get(token);
    if (l) l->meta.token = 0;
    pthread_mutex_unlock(&lock);
}

static bool start(Session *s) {
    Init init = {.data = &mem};
    Params params = {48000, (int)s->kbps * 1000, (short)s->channels, 0};
    if (api.init(&s->codec, CODING_AAC, &init) || !s->codec) return false;
    if (!api.set(s->codec, PARAMS, &params)) return true;
    api.destroy(s->codec);
    s->codec = NULL;
    return false;
}

int32_t iso_aac_open_ch(uint32_t kbps, uint32_t channels, uint64_t *id) {
    pthread_once(&once, load);
    if (!available) return DISABLED;
    if ((channels != 1 && channels != 2) || kbps < 64 || kbps > 320) return INVALID;
    for (unsigned i = 0; i < SESSIONS; i++) {
        Session *s = &sessions[i];
        if (s->id) continue;
        *s = (Session){.kbps = kbps, .channels = channels};
        if (!start(s)) return INVALID;
        if (!++serial) ++serial;
        *id = s->id = (uint64_t)serial << 32 | i;
        return 0;
    }
    return BUSY;
}

int32_t iso_aac_open(uint32_t kbps, uint64_t *id) {
    return iso_aac_open_ch(kbps, 2, id);
}

static int16_t sample(float x) {
    if (x >= 1) return INT16_MAX;
    if (x <= -1) return INT16_MIN;
    return x == x ? (int16_t)(x * 32768) : 0;
}

static int encode(Session *s, int16_t *pcm, int64_t pts, uint64_t epoch) {
    if (s->count == QUEUE) return BUSY;
    if (!s->codec || pts > INT64_MAX - FRAMES*TICK || pts < INT64_MIN + DELAY*TICK) return INVALID;
    uint8_t bytes[2048];
    Buffer in = {(uint8_t *)pcm, (Status)(FRAMES * s->channels * sizeof(*pcm)), 0};
    Buffer out = {bytes, sizeof bytes, 0};
    Info info = {0};
    if (api.input(s->codec, &in) || api.output(s->codec, &out, &info) ||
        !out.size || out.size > sizeof bytes) return FAULT;
    pthread_mutex_lock(&lock);
    for (unsigned i = 0; i < LEASES; i++) {
        Lease *l = &leases[i];
        if (l->meta.token) continue;
        if (!++generation) ++generation;
        uint64_t token = UINT64_C(0x4141) << 48 | (uint64_t)i << 32 | generation;
        l->meta = (Packet){token, out.size, pts - DELAY*TICK, epoch};
        memcpy(l->data, bytes, out.size);
        s->q[(s->head + s->count++) % QUEUE] = l->meta;
        pthread_mutex_unlock(&lock);
        s->next = pts + FRAMES*TICK;
        s->epoch = epoch;
        s->started = true;
        return 0;
    }
    pthread_mutex_unlock(&lock);
    return BUSY;
}

int32_t iso_aac_submit(uint64_t id, const float *src, size_t n, int64_t pts, uint64_t epoch) {
    Session *s = find(id);
    if (!s) return STALE;
    if (n != (size_t)s->channels * FRAMES) return INVALID;
    int16_t pcm[2 * FRAMES];
    if (s->channels == 1) {
        for (unsigned i = 0; i < FRAMES; ++i) pcm[i] = sample(src[i]);
    } else {
        for (unsigned i = 0; i < FRAMES; ++i) {
            pcm[2*i] = sample(src[i]);
            pcm[2*i+1] = sample(src[i+FRAMES]);
        }
    }
    return encode(s, pcm, pts, epoch);
}

int32_t iso_aac_poll(uint64_t id, Packet *p) {
    Session *s = find(id);
    if (!s) return STALE;
    if (!s->count) return 0;
    *p = s->q[s->head++ % QUEUE];
    --s->count;
    return 1;
}

int32_t iso_aac_flush(uint64_t id) {
    Session *s = find(id);
    if (!s) return STALE;
    if (!s->started) return 0;
    int16_t silence[2 * FRAMES] = {0};
    for (unsigned i = 0; i < DELAY; i += FRAMES) {
        int rc = encode(s, silence, s->next, s->epoch);
        if (rc) return rc;
    }
    api.destroy(s->codec);
    s->codec = NULL;
    s->started = false;
    return start(s) ? 0 : FAULT;
}

void iso_aac_close(uint64_t id) {
    Session *s = find(id);
    if (!s) return;
    Packet p;
    while (iso_aac_poll(id, &p) == 1) iso_aac_release(p.token);
    if (s->codec) api.destroy(s->codec);
    *s = (Session){0};
}

// Viewer audio: accumulate planar graph blocks into 20 ms stereo Opus frames.
static _Thread_local struct {
    void *lib, *codec;
    int (*encode)(void *, const float *, int, uint8_t *, int);
    void (*destroy)(void *);
    unsigned used;
    float pcm[1920];
    bool tried;
} opus;

void iso_opus_close(void) {
    if (opus.codec) opus.destroy(opus.codec);
    if (opus.lib) dlclose(opus.lib);
    memset(&opus, 0, sizeof opus);
}

uint32_t iso_opus(const float *src, size_t n, uint8_t *dst, size_t cap) {
    if (n != 256 || cap < 1276 || cap > INT_MAX) return 0;
    if (!opus.tried) {
        opus.tried = true;
        opus.lib = dlopen("libopus.so.0", RTLD_NOW | RTLD_LOCAL);
        if (!opus.lib) return 0;
        void *(*create)(int, int, int, int *) = dlsym(opus.lib, "opus_encoder_create");
        opus.encode = dlsym(opus.lib, "opus_encode_float");
        opus.destroy = dlsym(opus.lib, "opus_encoder_destroy");
        int err = 0;
        if (create && opus.encode && opus.destroy) opus.codec = create(48000, 2, 2049, &err);
    }
    if (!opus.codec) return 0;
    int size = 0;
    for (unsigned i = 0; i < 128; ++i) {
        opus.pcm[opus.used++] = src[i];
        opus.pcm[opus.used++] = src[i+128];
        if (opus.used == 1920) {
            size = opus.encode(opus.codec, opus.pcm, 960, dst, (int)cap);
            opus.used = 0;
        }
    }
    return size > 0 ? (uint32_t)size : 0;
}
