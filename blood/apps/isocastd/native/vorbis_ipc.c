// Out-of-process, Seatbelt-sandboxed Vorbis decoder for macOS.
// Header parsing (including Ogg page framing) and packet decoding via
// stb_vorbis v1.25 execute exclusively in `isocastd --vorbis-decode` with an
// empty environment, only stdin/stdout/stderr open, RLIMIT_NOFILE=3,
// RLIMIT_CORE=0, RLIMIT_FSIZE=0, a per-request alarm(), and a deny-default
// Seatbelt sandbox. The parent enforces a global child cap, per-request
// wall-clock timeouts, a physical RSS cap, and strict reply/PCM validation.
#include "vorbis_ipc.h"

#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <sandbox.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define STB_VORBIS_HEADER_ONLY
#define STB_VORBIS_NO_PULLDATA_API
#define STB_VORBIS_NO_STDIO
#define STB_VORBIS_NO_INTEGER_CONVERSION
#define STB_VORBIS_NO_COMMENTS
#define STB_VORBIS_MAX_CHANNELS 2
#include "vendor/stb_vorbis.c"

enum {
    VORBIS_ARENA_BYTES = 2u * 1024u * 1024u,
    VORBIS_MAX_OGG_BYTES = 2u * 1024u * 1024u,
    VORBIS_MAX_HDR_OGG_BYTES = 5u * 1024u * 1024u,
    VORBIS_MAX_BATCH_FRAMES = ISO_VORBIS_BATCH_MAX_PKTS * ISO_VORBIS_MAX_FRAMES_PER_PKT,
    VORBIS_MAX_BATCH_PCM_BYTES = VORBIS_MAX_BATCH_FRAMES * 2u * 4u,
    VORBIS_MAX_PKT_ITERS = 256u,
    VORBIS_POLL_SLICE_MS = 20,
    VORBIS_CHILD_ALARM_SEC = 5u,
    VORBIS_SAMPLE_RATE_MIN = 1000u,
    VORBIS_SAMPLE_RATE_MAX = 384000u,
};

static const uint64_t VORBIS_INIT_TIMEOUT_NS = 3000ULL * 1000000ULL;
static const uint64_t VORBIS_BATCH_TIMEOUT_NS = 2000ULL * 1000000ULL;
static const uint64_t VORBIS_MAX_RSS_BYTES = 128ULL * 1024ULL * 1024ULL;
static const uint64_t VORBIS_RSS_CHECK_NS = 20ULL * 1000000ULL;

static void vbPutLe32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

static uint32_t vbGetLe32(const uint8_t *p) {
    return (uint32_t)p[0] |
           ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} VbBuf;

static bool vbReserve(VbBuf *b, size_t extra, size_t maxCap) {
    if (extra > maxCap || b->len > maxCap - extra) return false;
    size_t need = b->len + extra;
    if (need <= b->cap) return true;
    size_t nc = b->cap ? b->cap : 4096u;
    while (nc < need) {
        if (nc > maxCap / 2u) { nc = maxCap; break; }
        nc *= 2u;
    }
    uint8_t *p = (uint8_t *)realloc(b->data, nc);
    if (!p) return false;
    b->data = p;
    b->cap = nc;
    return true;
}

static float vbClampSample(float s) {
    if (!isfinite(s)) return 0.0f;
    if (s < -1.0f) return -1.0f;
    if (s > 1.0f) return 1.0f;
    return s;
}

// --- Child-only Ogg framing + stb_vorbis core (single-threaded) ---

static uint32_t gVbOggCrc[256];
static bool gVbOggCrcReady = false;

static uint32_t vbOggCrc32(const uint8_t *p, size_t n) {
    if (!gVbOggCrcReady) {
        for (uint32_t i = 0; i < 256u; ++i) {
            uint32_t r = i << 24;
            for (int b = 0; b < 8; ++b) {
                r = (r & 0x80000000u) ? ((r << 1) ^ 0x04c11db7u) : (r << 1);
            }
            gVbOggCrc[i] = r;
        }
        gVbOggCrcReady = true;
    }
    uint32_t crc = 0;
    for (size_t i = 0; i < n; ++i) {
        crc = (crc << 8) ^ gVbOggCrc[(crc >> 24) ^ p[i]];
    }
    return crc;
}

static bool vbOggAppendPacket(VbBuf *out, const uint8_t *pkt, size_t len,
                              uint32_t *seq, bool bos, size_t maxCap) {
    size_t off = 0;
    bool firstPage = true;
    bool needTerm = true;
    while (needTerm) {
        uint8_t segs[255];
        size_t nseg = 0;
        size_t body = 0;
        while (nseg < 255u && needTerm) {
            size_t rem = len - off - body;
            if (rem >= 255u) {
                segs[nseg++] = 255u;
                body += 255u;
            } else {
                segs[nseg++] = (uint8_t)rem;
                body += rem;
                needTerm = false;
            }
        }
        size_t pageLen = 27u + nseg + body;
        if (!vbReserve(out, pageLen, maxCap)) return false;
        uint8_t *pg = out->data + out->len;
        memset(pg, 0, 27u);
        memcpy(pg, "OggS", 4);
        pg[5] = (uint8_t)((bos && firstPage ? 0x02u : 0u) | (!firstPage ? 0x01u : 0u));
        // Granule stays 0 (never EOS, and below stb_vorbis's 1<<50 bound).
        vbPutLe32(pg + 14, 1u);
        vbPutLe32(pg + 18, (*seq)++);
        pg[26] = (uint8_t)nseg;
        memcpy(pg + 27, segs, nseg);
        if (body > 0) memcpy(pg + 27 + nseg, pkt + off, body);
        vbPutLe32(pg + 22, vbOggCrc32(pg, pageLen));
        out->len += pageLen;
        off += body;
        firstPage = false;
    }
    return true;
}

typedef struct {
    char *arena;
    stb_vorbis *dec;
    uint32_t seq;
    uint32_t channels;
    uint32_t sampleRate;
    VbBuf ogg;
} VbCore;

static void vbCoreReset(VbCore *c) {
    if (c->dec) { stb_vorbis_close(c->dec); c->dec = NULL; }
    free(c->arena);
    c->arena = NULL;
    free(c->ogg.data);
    c->ogg = (VbBuf){ NULL, 0, 0 };
    c->seq = 0;
    c->channels = 0;
    c->sampleRate = 0;
}

static bool vbValidHeaderTag(const uint8_t *p, size_t n, uint8_t tag) {
    return p && n >= 7u && p[0] == tag && memcmp(p + 1, "vorbis", 6) == 0;
}

static bool vbCoreInit(VbCore *c, const uint8_t *h0, size_t l0,
                       const uint8_t *h1, size_t l1,
                       const uint8_t *h2, size_t l2,
                       uint32_t wantChannels) {
    vbCoreReset(c);
    if (wantChannels < 1u || wantChannels > 2u) return false;
    if (l0 != 30u || l1 < 7u || l2 < 7u) return false;
    if (l1 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 ||
        l2 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 - l1) return false;
    if (!vbValidHeaderTag(h0, l0, 1u) ||
        !vbValidHeaderTag(h1, l1, 3u) ||
        !vbValidHeaderTag(h2, l2, 5u)) return false;

    VbBuf hdr = { NULL, 0, 0 };
    uint32_t seq = 0;
    if (!vbOggAppendPacket(&hdr, h0, l0, &seq, true, VORBIS_MAX_HDR_OGG_BYTES) ||
        !vbOggAppendPacket(&hdr, h1, l1, &seq, false, VORBIS_MAX_HDR_OGG_BYTES) ||
        !vbOggAppendPacket(&hdr, h2, l2, &seq, false, VORBIS_MAX_HDR_OGG_BYTES) ||
        hdr.len > (size_t)INT32_MAX) {
        free(hdr.data);
        return false;
    }

    c->arena = (char *)malloc(VORBIS_ARENA_BYTES);
    if (!c->arena) { free(hdr.data); return false; }
    stb_vorbis_alloc alloc = { c->arena, (int)VORBIS_ARENA_BYTES };
    int used = 0, err = 0;
    c->dec = stb_vorbis_open_pushdata(hdr.data, (int)hdr.len, &used, &err, &alloc);
    if (!c->dec || used < 0 || (size_t)used > hdr.len) {
        free(hdr.data);
        vbCoreReset(c);
        return false;
    }
    stb_vorbis_info info = stb_vorbis_get_info(c->dec);
    if (info.channels <= 0 || (uint32_t)info.channels != wantChannels ||
        info.sample_rate < VORBIS_SAMPLE_RATE_MIN ||
        info.sample_rate > VORBIS_SAMPLE_RATE_MAX) {
        free(hdr.data);
        vbCoreReset(c);
        return false;
    }
    if ((size_t)used < hdr.len) {
        size_t rem = hdr.len - (size_t)used;
        if (!vbReserve(&c->ogg, rem, VORBIS_MAX_OGG_BYTES)) {
            free(hdr.data);
            vbCoreReset(c);
            return false;
        }
        memcpy(c->ogg.data, hdr.data + used, rem);
        c->ogg.len = rem;
    }
    free(hdr.data);
    c->seq = seq;
    c->channels = (uint32_t)info.channels;
    c->sampleRate = info.sample_rate;
    return true;
}

static bool vbCoreDecodePacket(VbCore *c, const uint8_t *pkt, size_t len,
                               VbBuf *pcmOut, uint32_t *framesAdded) {
    *framesAdded = 0;
    if (!c->dec || !pkt || len == 0 || len > ISO_VORBIS_MAX_PACKET_BYTES) return false;
    if (!vbOggAppendPacket(&c->ogg, pkt, len, &c->seq, false, VORBIS_MAX_OGG_BYTES)) return false;

    size_t off = 0;
    uint32_t pktFrames = 0;
    unsigned iters = 0;
    (void)stb_vorbis_get_error(c->dec);
    while (off < c->ogg.len) {
        if (++iters > VORBIS_MAX_PKT_ITERS) return false;
        int ch = 0, samples = 0;
        float **planes = NULL;
        int used = stb_vorbis_decode_frame_pushdata(
            c->dec, c->ogg.data + off, (int)(c->ogg.len - off), &ch, &planes, &samples);
        int err = stb_vorbis_get_error(c->dec);
        if (err != VORBIS__no_error && err != VORBIS_need_more_data) return false;
        if (used < 0 || (size_t)used > c->ogg.len - off) return false;
        if (samples < 0 || (uint32_t)samples > ISO_VORBIS_MAX_FRAMES_PER_PKT) return false;
        if (used == 0 && samples == 0) break;
        off += (size_t)used;
        if (samples > 0) {
            if (!planes || ch != (int)c->channels) return false;
            for (uint32_t ci = 0; ci < c->channels; ++ci) {
                if (!planes[ci]) return false;
            }
            if ((uint32_t)samples > ISO_VORBIS_MAX_FRAMES_PER_PKT - pktFrames) return false;
            size_t addBytes = (size_t)samples * c->channels * sizeof(float);
            if (!vbReserve(pcmOut, addBytes, VORBIS_MAX_BATCH_PCM_BYTES)) return false;
            float *dst = (float *)(pcmOut->data + pcmOut->len);
            for (int i = 0; i < samples; ++i) {
                for (uint32_t ci = 0; ci < c->channels; ++ci) {
                    dst[(size_t)i * c->channels + ci] = vbClampSample(planes[ci][i]);
                }
            }
            pcmOut->len += addBytes;
            pktFrames += (uint32_t)samples;
        }
        if (used == 0) break;
    }
    if (off > 0) {
        size_t rem = c->ogg.len - off;
        if (rem > 0) memmove(c->ogg.data, c->ogg.data + off, rem);
        c->ogg.len = rem;
    }
    *framesAdded = pktFrames;
    return true;
}

// Returns true if every packet in the batch decoded cleanly; false if the
// payload framing was invalid or a packet failed (any frames from earlier
// complete packets remain in pcmOut and *totalFramesOut).
static bool vbCoreDecodeBatch(VbCore *c, const uint8_t *payload, size_t payloadLen,
                              uint32_t count, VbBuf *pcmOut, uint32_t *totalFramesOut) {
    pcmOut->len = 0;
    *totalFramesOut = 0;
    if (!c->dec || !payload || count == 0 || count > ISO_VORBIS_BATCH_MAX_PKTS ||
        payloadLen > ISO_VORBIS_BATCH_MAX_PAYLOAD) {
        return false;
    }
    // Validate the whole batch's framing before decoding the first packet.
    size_t pos = 0;
    for (uint32_t i = 0; i < count; ++i) {
        if (payloadLen - pos < 4u) return false;
        uint32_t plen = vbGetLe32(payload + pos);
        pos += 4u;
        if (plen == 0 || plen > ISO_VORBIS_MAX_PACKET_BYTES || plen > payloadLen - pos) {
            return false;
        }
        pos += plen;
    }
    if (pos != payloadLen) return false;

    pos = 0;
    uint32_t total = 0;
    for (uint32_t i = 0; i < count; ++i) {
        uint32_t plen = vbGetLe32(payload + pos);
        pos += 4u;
        size_t savedLen = pcmOut->len;
        uint32_t added = 0;
        if (!vbCoreDecodePacket(c, payload + pos, plen, pcmOut, &added)) {
            pcmOut->len = savedLen;
            *totalFramesOut = total;
            return false;
        }
        total += added;
        pos += plen;
    }
    *totalFramesOut = total;
    return true;
}

// --- Child process loop (`isocastd --vorbis-decode`) ---

// Returns 1 on full read, 0 on clean EOF at byte 0, -1 on short read or error.
static int vbReadExact(int fd, uint8_t *dst, size_t len) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = read(fd, dst + done, len - done);
        if (n > 0) { done += (size_t)n; continue; }
        if (n == 0) return done == 0 ? 0 : -1;
        if (errno == EINTR) continue;
        return -1;
    }
    return 1;
}

static bool vbWriteExact(int fd, const uint8_t *src, size_t len) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, src + done, len - done);
        if (n > 0) { done += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        return false;
    }
    return true;
}

static bool vbEnterChildSandbox(void) {
    (void)signal(SIGALRM, SIG_DFL);
    (void)signal(SIGPIPE, SIG_IGN);
    (void)fcntl(STDOUT_FILENO, F_SETNOSIGPIPE, 1);

    struct rlimit zero = { 0, 0 };
    if (setrlimit(RLIMIT_CORE, &zero) != 0) return false;
    if (setrlimit(RLIMIT_FSIZE, &zero) != 0) return false;
    struct rlimit cpu = { 3600, 3600 };
    if (setrlimit(RLIMIT_CPU, &cpu) != 0) return false;

    char *err = NULL;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    int rc = sandbox_init("(version 1)(deny default)", 0, &err);
    if (err) sandbox_free_error(err);
#pragma clang diagnostic pop
    if (rc != 0) return false;

    // Only stdin (0), stdout (1), and stderr (2) remain; forbid allocating any
    // new file descriptor (including sockets).
    struct rlimit nf = { 3, 3 };
    if (setrlimit(RLIMIT_NOFILE, &nf) != 0) return false;
    return true;
}

uint8_t iso_vorbis_child_main(void) {
    if (!vbEnterChildSandbox()) _exit(2);

    uint8_t ihdr[20];
    int rr = vbReadExact(STDIN_FILENO, ihdr, sizeof ihdr);
    if (rr == 0) _exit(0);
    if (rr < 0 || memcmp(ihdr, "IVBI", 4) != 0) _exit(2);

    uint32_t wantCh = vbGetLe32(ihdr + 4);
    uint32_t l0 = vbGetLe32(ihdr + 8);
    uint32_t l1 = vbGetLe32(ihdr + 12);
    uint32_t l2 = vbGetLe32(ihdr + 16);
    uint8_t irep[16] = { 'I', 'V', 'B', 'R', 0 };
    if (wantCh < 1u || wantCh > 2u || l0 != 30u || l1 < 7u || l2 < 7u ||
        l1 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 ||
        l2 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 - l1) {
        vbPutLe32(irep + 4, 1u);
        (void)vbWriteExact(STDOUT_FILENO, irep, sizeof irep);
        _exit(1);
    }
    size_t htot = (size_t)l0 + (size_t)l1 + (size_t)l2;
    uint8_t *hbuf = (uint8_t *)malloc(htot);
    if (!hbuf) _exit(1);
    if (vbReadExact(STDIN_FILENO, hbuf, htot) != 1) _exit(1);

    VbCore core = { 0 };
    (void)alarm(VORBIS_CHILD_ALARM_SEC);
    bool ok = vbCoreInit(&core, hbuf, l0, hbuf + l0, l1, hbuf + l0 + l1, l2, wantCh);
    (void)alarm(0);
    free(hbuf);

    if (!ok) {
        vbPutLe32(irep + 4, 1u);
        (void)vbWriteExact(STDOUT_FILENO, irep, sizeof irep);
        _exit(1);
    }
    vbPutLe32(irep + 4, 0u);
    vbPutLe32(irep + 8, core.channels);
    vbPutLe32(irep + 12, core.sampleRate);
    if (!vbWriteExact(STDOUT_FILENO, irep, sizeof irep)) _exit(0);

    uint8_t *reqBuf = NULL;
    size_t reqCap = 0;
    VbBuf pcm = { NULL, 0, 0 };

    for (;;) {
        uint8_t dhdr[12];
        rr = vbReadExact(STDIN_FILENO, dhdr, sizeof dhdr);
        if (rr == 0) _exit(0);
        if (rr < 0 || memcmp(dhdr, "IVBD", 4) != 0) _exit(2);
        uint32_t count = vbGetLe32(dhdr + 4);
        uint32_t plen = vbGetLe32(dhdr + 8);
        if (count == 0 || count > ISO_VORBIS_BATCH_MAX_PKTS ||
            plen < count * 5u || plen > ISO_VORBIS_BATCH_MAX_PAYLOAD) {
            uint8_t drep[16] = { 'I', 'V', 'B', 'P', 0 };
            vbPutLe32(drep + 4, 1u);
            vbPutLe32(drep + 8, core.channels);
            vbPutLe32(drep + 12, 0u);
            (void)vbWriteExact(STDOUT_FILENO, drep, sizeof drep);
            _exit(2);
        }
        if (plen > reqCap) {
            free(reqBuf);
            reqBuf = (uint8_t *)malloc(plen);
            reqCap = reqBuf ? plen : 0;
            if (!reqBuf) _exit(1);
        }
        if (vbReadExact(STDIN_FILENO, reqBuf, plen) != 1) _exit(1);

        uint32_t frames = 0;
        (void)alarm(VORBIS_CHILD_ALARM_SEC);
        bool dok = vbCoreDecodeBatch(&core, reqBuf, plen, count, &pcm, &frames);
        (void)alarm(0);

        size_t pcmBytes = (size_t)frames * core.channels * sizeof(float);
        if (pcmBytes != pcm.len || frames > count * ISO_VORBIS_MAX_FRAMES_PER_PKT) {
            _exit(1);
        }
        uint8_t drep[16] = { 'I', 'V', 'B', 'P', 0 };
        vbPutLe32(drep + 4, dok ? 0u : 1u);
        vbPutLe32(drep + 8, core.channels);
        vbPutLe32(drep + 12, frames);
        if (!vbWriteExact(STDOUT_FILENO, drep, sizeof drep)) _exit(0);
        if (pcmBytes > 0 && !vbWriteExact(STDOUT_FILENO, pcm.data, pcmBytes)) _exit(0);
        if (!dok) _exit(1);
    }
}

// --- Parent-side child pool and bounded IPC ---

static pthread_mutex_t gVbCountLock = PTHREAD_MUTEX_INITIALIZER;
static unsigned gVbLiveChildren = 0;

static bool vbAcquireSlot(bool isRestart) {
    unsigned limit = isRestart ? ISO_VORBIS_MAX_CHILDREN : ISO_VORBIS_MAX_OPEN_CHILDREN;
    bool ok = false;
    pthread_mutex_lock(&gVbCountLock);
    if (gVbLiveChildren < limit) {
        gVbLiveChildren++;
        ok = true;
    }
    pthread_mutex_unlock(&gVbCountLock);
    return ok;
}

static void vbReleaseSlot(void) {
    pthread_mutex_lock(&gVbCountLock);
    if (gVbLiveChildren > 0) gVbLiveChildren--;
    pthread_mutex_unlock(&gVbCountLock);
}

static uint64_t vbMonoNs(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static bool vbSelfExe(char out[PATH_MAX]) {
    char raw[PATH_MAX];
    uint32_t sz = (uint32_t)sizeof raw;
    if (_NSGetExecutablePath(raw, &sz) != 0) return false;
    if (!realpath(raw, out)) return false;
    return out[0] == '/';
}

struct IsoVorbisChild {
    pthread_mutex_t mu; // guards pid and killed for concurrent Cancel
    pid_t pid;
    bool killed;
    bool slotHeld;
    bool dead;
    int inFd;  // parent write end (owner thread only)
    int outFd; // parent read end (owner thread only)
    uint32_t channels;
    _Atomic int cancelled;
};

static bool vbIsCancelled(const IsoVorbisChild *v, IsoVorbisCancelFn fn, uint32_t cid) {
    if (atomic_load_explicit(&v->cancelled, memory_order_acquire)) return true;
    return fn && fn(cid);
}

static bool vbRssOk(pid_t pid) {
    struct proc_taskinfo ti;
    if (proc_pidinfo(pid, PROC_PIDTASKINFO, 0, &ti, (int)sizeof ti) == (int)sizeof ti) {
        if (ti.pti_resident_size > VORBIS_MAX_RSS_BYTES) return false;
    }
    return true;
}

void isoVorbisChildCancel(IsoVorbisChild *v) {
    if (!v) return;
    atomic_store_explicit(&v->cancelled, 1, memory_order_release);
    pthread_mutex_lock(&v->mu);
    if (v->pid > 0 && !v->killed) {
        (void)kill(v->pid, SIGKILL);
        v->killed = true;
    }
    pthread_mutex_unlock(&v->mu);
}

void isoVorbisChildClose(IsoVorbisChild *v) {
    if (!v) return;
    v->dead = true;
    if (v->inFd >= 0) { close(v->inFd); v->inFd = -1; }
    if (v->outFd >= 0) { close(v->outFd); v->outFd = -1; }

    pthread_mutex_lock(&v->mu);
    pid_t pid = v->pid;
    if (pid > 0 && !v->killed) {
        (void)kill(pid, SIGKILL);
        v->killed = true;
    }
    v->pid = 0;
    pthread_mutex_unlock(&v->mu);

    if (pid > 0) {
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    }
    if (v->slotHeld) {
        v->slotHeld = false;
        vbReleaseSlot();
    }
}

void isoVorbisChildDestroy(IsoVorbisChild *v) {
    if (!v) return;
    isoVorbisChildClose(v);
    pthread_mutex_destroy(&v->mu);
    free(v);
}

// Writes `hdr[hdrLen]` followed by `body[bodyLen]` while simultaneously polling
// `outFd` for the 16-byte reply header (avoiding pipe deadlock if the child
// rejects early or exits). Then if `readBodyFn` is requested, reads `bodyOut`.
typedef struct {
    const uint8_t *ptr;
    size_t len;
} VbIov;

static bool vbRpcHeader(IsoVorbisChild *v, const VbIov *segs, size_t nsegs,
                        uint8_t repHdr[16], uint64_t deadlineNs,
                        uint64_t *lastRssNs,
                        IsoVorbisCancelFn cancelFn, uint32_t cancelId) {
    size_t segIdx = 0, segOff = 0;
    size_t rOff = 0;
    bool writeDone = false;
    while (segIdx < nsegs && segs[segIdx].len == 0) segIdx++;
    if (segIdx >= nsegs) writeDone = true;

    while (rOff < 16u) {
        if (vbIsCancelled(v, cancelFn, cancelId)) return false;
        uint64_t now = vbMonoNs();
        if (now >= deadlineNs) return false;
        if (now - *lastRssNs >= VORBIS_RSS_CHECK_NS) {
            *lastRssNs = now;
            if (!vbRssOk(v->pid)) return false;
        }
        uint64_t remMs = (deadlineNs - now + 999999ULL) / 1000000ULL;
        int waitMs = remMs < (uint64_t)VORBIS_POLL_SLICE_MS ? (int)remMs : VORBIS_POLL_SLICE_MS;

        struct pollfd fds[2];
        fds[0] = (struct pollfd){ v->outFd, POLLIN, 0 };
        nfds_t nfds = 1;
        if (!writeDone) {
            fds[1] = (struct pollfd){ v->inFd, POLLOUT, 0 };
            nfds = 2;
        }
        int prc = poll(fds, nfds, waitMs);
        if (prc < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        if (nfds == 2 && (fds[1].revents & (POLLOUT | POLLERR | POLLHUP))) {
            if (fds[1].revents & (POLLERR | POLLHUP)) {
                writeDone = true; // stop writing; still read any early error reply or EOF
            } else {
                const VbIov *s = &segs[segIdx];
                size_t rem = s->len - segOff;
                size_t want = rem > 65536u ? 65536u : rem;
                ssize_t nw = write(v->inFd, s->ptr + segOff, want);
                if (nw > 0) {
                    segOff += (size_t)nw;
                    if (segOff >= s->len) {
                        segIdx++;
                        segOff = 0;
                        while (segIdx < nsegs && segs[segIdx].len == 0) segIdx++;
                        if (segIdx >= nsegs) writeDone = true;
                    }
                } else if (nw < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                    writeDone = true;
                }
            }
        }
        if (fds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            ssize_t nr = read(v->outFd, repHdr + rOff, 16u - rOff);
            if (nr > 0) {
                rOff += (size_t)nr;
            } else if (nr == 0) {
                return false;
            } else if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                return false;
            }
        }
    }
    // A compliant child only returns status 0 or non-empty output after consuming the whole request.
    if (segIdx < nsegs && (vbGetLe32(repHdr + 4) == 0u || vbGetLe32(repHdr + 12) != 0u)) return false;
    return true;
}

static bool vbReadBody(IsoVorbisChild *v, uint8_t *dst, size_t len,
                       uint64_t deadlineNs, uint64_t *lastRssNs,
                       IsoVorbisCancelFn cancelFn, uint32_t cancelId) {
    size_t rOff = 0;
    while (rOff < len) {
        if (vbIsCancelled(v, cancelFn, cancelId)) return false;
        uint64_t now = vbMonoNs();
        if (now >= deadlineNs) return false;
        if (now - *lastRssNs >= VORBIS_RSS_CHECK_NS) {
            *lastRssNs = now;
            if (!vbRssOk(v->pid)) return false;
        }
        // Try an immediate non-blocking read first; the reply body is usually
        // already sitting in the pipe right behind the 16-byte header.
        ssize_t nr = read(v->outFd, dst + rOff, len - rOff);
        if (nr > 0) { rOff += (size_t)nr; continue; }
        if (nr == 0) return false;
        if (errno == EINTR) continue;
        if (errno != EAGAIN && errno != EWOULDBLOCK) return false;

        uint64_t remMs = (deadlineNs - now + 999999ULL) / 1000000ULL;
        int waitMs = remMs < (uint64_t)VORBIS_POLL_SLICE_MS ? (int)remMs : VORBIS_POLL_SLICE_MS;
        struct pollfd pfd = { v->outFd, POLLIN, 0 };
        int prc = poll(&pfd, 1, waitMs);
        if (prc < 0 && errno != EINTR) return false;
    }
    return true;
}

IsoVorbisChild *isoVorbisChildOpen(const uint8_t *h0, size_t l0,
                                   const uint8_t *h1, size_t l1,
                                   const uint8_t *h2, size_t l2,
                                   uint32_t wantChannels, bool isRestart,
                                   IsoVorbisCancelFn cancelFn, uint32_t cancelId,
                                   uint32_t *sampleRateOut, bool *busyOut) {
    if (sampleRateOut) *sampleRateOut = 0;
    if (busyOut) *busyOut = false;
    if (wantChannels < 1u || wantChannels > 2u) return NULL;
    if (l0 != 30u || l1 < 7u || l2 < 7u) return NULL;
    if (l1 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 ||
        l2 > ISO_VORBIS_MAX_HEADERS_TOTAL - l0 - l1) return NULL;
    if (!vbValidHeaderTag(h0, l0, 1u) ||
        !vbValidHeaderTag(h1, l1, 3u) ||
        !vbValidHeaderTag(h2, l2, 5u)) return NULL;
    if (cancelFn && cancelFn(cancelId)) return NULL;

    char exe[PATH_MAX];
    if (!vbSelfExe(exe)) return NULL;

    if (!vbAcquireSlot(isRestart)) {
        if (busyOut) *busyOut = true;
        return NULL;
    }

    int inP[2] = { -1, -1 };
    int outP[2] = { -1, -1 };
    if (pipe(inP) != 0 || pipe(outP) != 0) {
        if (inP[0] >= 0) close(inP[0]);
        if (inP[1] >= 0) close(inP[1]);
        if (outP[0] >= 0) close(outP[0]);
        if (outP[1] >= 0) close(outP[1]);
        vbReleaseSlot();
        return NULL;
    }
    (void)fcntl(inP[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(inP[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(outP[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(outP[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(inP[1], F_SETNOSIGPIPE, 1);

    int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (devnull < 0) {
        close(inP[0]); close(inP[1]); close(outP[0]); close(outP[1]);
        vbReleaseSlot();
        return NULL;
    }

    posix_spawn_file_actions_t fa;
    posix_spawnattr_t attr;
    posix_spawn_file_actions_init(&fa);
    posix_spawnattr_init(&attr);
    sigset_t allSigs, emptySigs;
    sigfillset(&allSigs);
    sigdelset(&allSigs, SIGKILL);
    sigdelset(&allSigs, SIGSTOP);
    sigemptyset(&emptySigs);
    (void)posix_spawnattr_setsigdefault(&attr, &allSigs);
    (void)posix_spawnattr_setsigmask(&attr, &emptySigs);
    (void)posix_spawnattr_setflags(
        &attr, POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK);
    (void)posix_spawn_file_actions_adddup2(&fa, inP[0], STDIN_FILENO);
    (void)posix_spawn_file_actions_adddup2(&fa, outP[1], STDOUT_FILENO);
    (void)posix_spawn_file_actions_adddup2(&fa, devnull, STDERR_FILENO);

    char *argv[] = { exe, (char *)"--vorbis-decode", NULL };
    char *envp[] = { NULL };
    pid_t pid = 0;
    int rc = posix_spawn(&pid, exe, &fa, &attr, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    posix_spawnattr_destroy(&attr);
    close(inP[0]);
    close(outP[1]);
    close(devnull);
    if (rc != 0 || pid <= 0) {
        close(inP[1]);
        close(outP[0]);
        vbReleaseSlot();
        return NULL;
    }
    (void)fcntl(inP[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(outP[0], F_SETFL, O_NONBLOCK);

    IsoVorbisChild *v = (IsoVorbisChild *)calloc(1, sizeof *v);
    if (!v) {
        close(inP[1]);
        close(outP[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        vbReleaseSlot();
        return NULL;
    }
    pthread_mutex_init(&v->mu, NULL);
    v->pid = pid;
    v->slotHeld = true;
    v->inFd = inP[1];
    v->outFd = outP[0];
    v->channels = wantChannels;

    uint8_t ihdr[20] = { 'I', 'V', 'B', 'I', 0 };
    vbPutLe32(ihdr + 4, wantChannels);
    vbPutLe32(ihdr + 8, (uint32_t)l0);
    vbPutLe32(ihdr + 12, (uint32_t)l1);
    vbPutLe32(ihdr + 16, (uint32_t)l2);
    VbIov segs[4] = { { ihdr, sizeof ihdr }, { h0, l0 }, { h1, l1 }, { h2, l2 } };

    uint64_t start = vbMonoNs();
    uint64_t lastRss = start;
    uint8_t rep[16] = { 0 };
    if (!vbRpcHeader(v, segs, 4, rep, start + VORBIS_INIT_TIMEOUT_NS,
                     &lastRss, cancelFn, cancelId) ||
        !vbRssOk(v->pid) ||
        memcmp(rep, "IVBR", 4) != 0 ||
        vbGetLe32(rep + 4) != 0u) {
        isoVorbisChildDestroy(v);
        return NULL;
    }
    uint32_t ch = vbGetLe32(rep + 8);
    uint32_t sr = vbGetLe32(rep + 12);
    if (ch != wantChannels || sr < VORBIS_SAMPLE_RATE_MIN || sr > VORBIS_SAMPLE_RATE_MAX) {
        isoVorbisChildDestroy(v);
        return NULL;
    }
    if (sampleRateOut) *sampleRateOut = sr;
    return v;
}

bool isoVorbisChildDecodeBatch(IsoVorbisChild *v,
                               const uint8_t *payload, size_t payloadLen,
                               uint32_t pktCount,
                               IsoVorbisCancelFn cancelFn, uint32_t cancelId,
                               uint8_t **pcmBuf, size_t *pcmCap,
                               uint32_t *framesOut, bool *streamErrOut) {
    if (framesOut) *framesOut = 0;
    if (streamErrOut) *streamErrOut = false;
    if (!v || v->dead || v->inFd < 0 || v->outFd < 0 || !payload || !pcmBuf || !pcmCap ||
        pktCount == 0 || pktCount > ISO_VORBIS_BATCH_MAX_PKTS ||
        payloadLen < (size_t)pktCount * 5u || payloadLen > ISO_VORBIS_BATCH_MAX_PAYLOAD) {
        if (v) isoVorbisChildClose(v);
        return false;
    }

    uint8_t dhdr[12] = { 'I', 'V', 'B', 'D', 0 };
    vbPutLe32(dhdr + 4, pktCount);
    vbPutLe32(dhdr + 8, (uint32_t)payloadLen);
    VbIov segs[2] = { { dhdr, sizeof dhdr }, { payload, payloadLen } };

    uint64_t start = vbMonoNs();
    uint64_t deadline = start + VORBIS_BATCH_TIMEOUT_NS;
    uint64_t lastRss = start;
    uint8_t rep[16] = { 0 };
    if (!vbRpcHeader(v, segs, 2, rep, deadline, &lastRss, cancelFn, cancelId) ||
        memcmp(rep, "IVBP", 4) != 0) {
        isoVorbisChildClose(v);
        return false;
    }
    uint32_t status = vbGetLe32(rep + 4);
    uint32_t ch = vbGetLe32(rep + 8);
    uint32_t frames = vbGetLe32(rep + 12);
    uint32_t maxFrames = pktCount * ISO_VORBIS_MAX_FRAMES_PER_PKT;
    if ((status != 0u && status != 1u) || ch != v->channels || frames > maxFrames) {
        isoVorbisChildClose(v);
        return false;
    }
    size_t sampleCount = (size_t)frames * v->channels;
    size_t pcmBytes = sampleCount * sizeof(float);
    if (pcmBytes > VORBIS_MAX_BATCH_PCM_BYTES) {
        isoVorbisChildClose(v);
        return false;
    }
    if (pcmBytes > 0) {
        if (*pcmCap < pcmBytes) {
            uint8_t *nb = (uint8_t *)malloc(pcmBytes);
            if (!nb) { isoVorbisChildClose(v); return false; }
            free(*pcmBuf);
            *pcmBuf = nb;
            *pcmCap = pcmBytes;
        }
        if (!vbReadBody(v, *pcmBuf, pcmBytes, deadline, &lastRss, cancelFn, cancelId)) {
            isoVorbisChildClose(v);
            return false;
        }
        // Never trust PCM returned by the child: sanitize every sample here.
        float *samples = (float *)(void *)*pcmBuf;
        for (size_t i = 0; i < sampleCount; ++i) {
            samples[i] = vbClampSample(samples[i]);
        }
    }
    if (!vbRssOk(v->pid)) {
        isoVorbisChildClose(v);
        return false;
    }
    if (status != 0u) {
        isoVorbisChildClose(v);
        if (streamErrOut) *streamErrOut = true;
    }
    if (framesOut) *framesOut = frames;
    return true;
}
