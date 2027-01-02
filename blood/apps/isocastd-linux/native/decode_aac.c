// Linux ADTS AAC ingress decoder via the sibling isocast-media helper
// (media-v3 aac <pid>). Keeps isocastd-blood free of GStreamer DT_NEEDED
// and isolates untrusted AAC bitstreams in a hardened child process.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

enum {
    ISO_AAC_TICKS = 141120000,
    ISO_AAC_TX_CAP = 65536,
    ISO_AAC_RX_CAP = 131072,
    ISO_AAC_MAX_REC = 65544,
    ISO_AAC_MAX_FRAMES = 8192,
    ISO_AAC_PROV_CAP = 512,
};

typedef void (*IsoPcmSink)(void *ctx, int64_t sample_at, const float *lr,
                           size_t frames, int64_t rx_lo, int64_t rx_hi, uint64_t epoch);

static const unsigned ISO_AAC_RATES[13] = {
    96000, 88200, 64000, 48000, 44100, 32000, 24000,
    22050, 16000, 12000, 11025, 8000, 7350,
};

typedef struct {
    uint64_t synth_ns, dur_ns;
    int64_t at, rx_lo, rx_hi;
    unsigned rate;
} IsoAacProv;

typedef struct IsoAacDec {
    pid_t pid;
    int fd;
    bool ready, failed, has_last_prov, has_last_dec, has_last_out_end;
    int64_t spawn_at, last_dec_lo, last_dec_hi, last_out_end;
    uint64_t synth_ticks;
    uint8_t *tx, *rx;
    float *pcm;
    size_t tx_off, tx_len, rx_len;
    unsigned prov_head, prov_count;
    IsoAacProv last_prov;
    IsoAacProv prov[ISO_AAC_PROV_CAP];
} IsoAacDec;

static void prov_merge(bool *have, int64_t *lo, int64_t *hi, int64_t r_lo, int64_t r_hi) {
    if (r_lo <= 0 || r_hi < r_lo) {
        *have = true;
        *lo = -1;
        *hi = -1;
        return;
    }
    if (!*have) {
        *have = true;
        *lo = r_lo;
        *hi = r_hi;
        return;
    }
    if (*lo <= 0 || *hi < *lo) return;
    if (r_lo < *lo) *lo = r_lo;
    if (r_hi > *hi) *hi = r_hi;
}

static void prov_push(IsoAacDec *a, uint64_t synth_ns, uint64_t dur_ns,
                      int64_t at, int64_t rx_lo, int64_t rx_hi, unsigned rate) {
    if (a->prov_count == ISO_AAC_PROV_CAP) {
        // Fold the oldest entry into the next oldest so earlier receipts stay tracked.
        IsoAacProv *first = &a->prov[a->prov_head];
        unsigned next_i = (a->prov_head + 1u) % ISO_AAC_PROV_CAP;
        IsoAacProv *second = &a->prov[next_i];
        bool have = true;
        prov_merge(&have, &second->rx_lo, &second->rx_hi, first->rx_lo, first->rx_hi);
        a->prov_head = next_i;
        --a->prov_count;
    }
    unsigned idx = (a->prov_head + a->prov_count) % ISO_AAC_PROV_CAP;
    a->prov[idx] = (IsoAacProv){ synth_ns, dur_ns, at, rx_lo, rx_hi, rate };
    ++a->prov_count;
}

static void prov_drop(IsoAacDec *a, uint64_t synth_ns) {
    for (unsigned k = 0; k < a->prov_count; ++k) {
        unsigned idx = (a->prov_head + k) % ISO_AAC_PROV_CAP;
        if (a->prov[idx].synth_ns != synth_ns) continue;
        for (unsigned j = k + 1u; j < a->prov_count; ++j) {
            unsigned dst = (a->prov_head + j - 1u) % ISO_AAC_PROV_CAP;
            unsigned src = (a->prov_head + j) % ISO_AAC_PROV_CAP;
            a->prov[dst] = a->prov[src];
        }
        --a->prov_count;
        return;
    }
}

// Match an output buffer against the strictly increasing synthetic position
// assigned on push (spaced by each ADTS frame's exact nominal duration, so
// dur_ns / 4 matches at most one entry). Unmatched output gets invalid
// provenance for that output only without dropping pending entries.
static bool prov_take(IsoAacDec *a, uint64_t out_pts_ns, size_t frames,
                      int64_t *out_at, int64_t *out_lo, int64_t *out_hi) {
    *out_lo = -1;
    *out_hi = -1;
    unsigned match = a->prov_count;
    if (out_pts_ns != UINT64_MAX) {
        for (unsigned k = 0; k < a->prov_count; ++k) {
            IsoAacProv e = a->prov[(a->prov_head + k) % ISO_AAC_PROV_CAP];
            uint64_t tol = e.dur_ns / 4u;
            uint64_t diff = out_pts_ns >= e.synth_ns ? out_pts_ns - e.synth_ns : e.synth_ns - out_pts_ns;
            if (diff <= tol) { match = k; break; }
        }
    }
    if (match == a->prov_count) {
        if (a->has_last_out_end) {
            *out_at = a->last_out_end;
        } else if (a->prov_count > 0) {
            *out_at = a->prov[a->prov_head].at;
        } else {
            return false;
        }
        a->last_out_end = *out_at + (int64_t)frames * 2940;
        a->has_last_out_end = true;
        return true;
    }
    bool have = false;
    int64_t lo = -1, hi = -1;
    // AAC-LC overlap-add mixes the preceding coded frame into this output.
    if (a->has_last_prov) {
        prov_merge(&have, &lo, &hi, a->last_prov.rx_lo, a->last_prov.rx_hi);
    }
    IsoAacProv chosen = a->prov[a->prov_head];
    for (unsigned k = 0; k <= match; ++k) {
        IsoAacProv e = a->prov[a->prov_head];
        prov_merge(&have, &lo, &hi, e.rx_lo, e.rx_hi);
        chosen = e;
        a->last_prov = e;
        a->has_last_prov = true;
        a->prov_head = (a->prov_head + 1u) % ISO_AAC_PROV_CAP;
        --a->prov_count;
    }
    // Cache the decoded AU's contributor span (own receipt plus AAC overlap)
    // before merging audioresample history so the cache stays bounded.
    int64_t dec_lo = have ? lo : -1;
    int64_t dec_hi = have ? hi : -1;
    if (a->has_last_dec) {
        prov_merge(&have, &lo, &hi, a->last_dec_lo, a->last_dec_hi);
    }
    if (chosen.rate != 48000u) {
        a->last_dec_lo = dec_lo;
        a->last_dec_hi = dec_hi;
        a->has_last_dec = true;
    } else {
        a->last_dec_lo = 0;
        a->last_dec_hi = 0;
        a->has_last_dec = false;
    }
    uint64_t out_dur_ns = ((uint64_t)frames * UINT64_C(1000000000)) / 48000u;
    uint64_t out_end_ns = out_pts_ns <= UINT64_MAX - out_dur_ns ? out_pts_ns + out_dur_ns : UINT64_MAX;
    for (unsigned k = 0; k < a->prov_count; ++k) {
        IsoAacProv next = a->prov[(a->prov_head + k) % ISO_AAC_PROV_CAP];
        if (next.synth_ns >= out_end_ns) break;
        prov_merge(&have, &lo, &hi, next.rx_lo, next.rx_hi);
    }
    *out_at = chosen.at;
    a->last_out_end = chosen.at + (int64_t)frames * 2940;
    a->has_last_out_end = true;
    if (have) { *out_lo = lo; *out_hi = hi; }
    return true;
}

static uint32_t dec_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static uint64_t dec_u64_le(const uint8_t *p) {
    return (uint64_t)dec_u32_le(p) | ((uint64_t)dec_u32_le(p + 4) << 32);
}
static void enc_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}
static void enc_u64_le(uint8_t *p, uint64_t v) {
    enc_u32_le(p, (uint32_t)(v & 0xffffffffu));
    enc_u32_le(p + 4, (uint32_t)(v >> 32));
}

static bool find_media_helper(char *out, size_t cap) {
    const char *env = getenv("ISOCAST_MEDIA_BIN");
    if (!env || !env[0]) env = getenv("ISOCAST_MEDIA_HELPER");
    if (env && env[0]) {
        if (strlen(env) >= cap || access(env, X_OK) != 0) return false;
        strcpy(out, env);
        return true;
    }
    char self[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n <= 0 || (size_t)n >= sizeof self - 1) return false;
    self[n] = '\0';
    char *slash = strrchr(self, '/');
    if (!slash) return false;
    *slash = '\0';
    int wrote = snprintf(out, cap, "%s/isocast-media", self);
    return wrote > 0 && (size_t)wrote < cap && access(out, X_OK) == 0;
}

bool iso_aac_dec_available(void) {
    char exe[PATH_MAX];
    return find_media_helper(exe, sizeof exe);
}

static void close_helper(IsoAacDec *a, bool keep_failed) {
    if (a->fd >= 0) {
        close(a->fd);
        a->fd = -1;
    }
    if (a->pid > 0) {
        (void)kill(a->pid, SIGKILL);
        int st = 0;
        while (waitpid(a->pid, &st, 0) < 0 && errno == EINTR) {}
        a->pid = 0;
    }
    free(a->tx);
    free(a->rx);
    free(a->pcm);
    bool failed = keep_failed ? a->failed : false;
    memset(a, 0, sizeof *a);
    a->fd = -1;
    a->failed = failed;
}

IsoAacDec *iso_aac_dec_new(void) {
    IsoAacDec *a = calloc(1, sizeof *a);
    if (a) a->fd = -1;
    return a;
}

void iso_aac_dec_reset(IsoAacDec *a) {
    if (a) close_helper(a, false);
}

void iso_aac_dec_free(IsoAacDec *a) {
    if (!a) return;
    close_helper(a, false);
    free(a);
}

static bool start_helper(IsoAacDec *a, int64_t now) {
    if (a->fd >= 0) return true;
    if (a->failed) return false;
    char exe[PATH_MAX];
    if (!find_media_helper(exe, sizeof exe)) { a->failed = true; return false; }
    a->tx = malloc(ISO_AAC_TX_CAP);
    a->rx = malloc(ISO_AAC_RX_CAP);
    a->pcm = malloc(ISO_AAC_MAX_FRAMES * 2u * sizeof(float));
    if (!a->tx || !a->rx || !a->pcm) { close_helper(a, false); a->failed = true; return false; }
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) {
        close_helper(a, false);
        a->failed = true;
        return false;
    }
    char pid_str[32];
    snprintf(pid_str, sizeof pid_str, "%ld", (long)getpid());
    pid_t pid = fork();
    if (pid < 0) {
        close(sv[0]);
        close(sv[1]);
        close_helper(a, false);
        a->failed = true;
        return false;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        if (dup2(sv[1], STDIN_FILENO) < 0 || dup2(sv[1], STDOUT_FILENO) < 0) _exit(127);
        close(sv[0]);
        close(sv[1]);
        char *argv[] = { exe, "media-v3", "aac", pid_str, NULL };
        execv(exe, argv);
        _exit(127);
    }
    close(sv[1]);
    int fl = fcntl(sv[0], F_GETFL);
    if (fl >= 0) (void)fcntl(sv[0], F_SETFL, fl | O_NONBLOCK);
    a->pid = pid;
    a->fd = sv[0];
    a->ready = false;
    a->synth_ticks = 0;
    a->has_last_prov = false;
    a->has_last_dec = false;
    a->last_dec_lo = a->last_dec_hi = 0;
    a->has_last_out_end = false;
    a->prov_head = a->prov_count = 0;
    a->spawn_at = now;
    a->tx_off = a->tx_len = a->rx_len = 0;
    return true;
}

static bool flush_tx(IsoAacDec *a) {
    if (!a->ready || a->tx_off >= a->tx_len) return true;
    while (a->tx_off < a->tx_len) {
        ssize_t w = send(a->fd, a->tx + a->tx_off, a->tx_len - a->tx_off, MSG_DONTWAIT | MSG_NOSIGNAL);
        if (w > 0) { a->tx_off += (size_t)w; continue; }
        if (w < 0 && errno == EINTR) continue;
        if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) break;
        a->failed = true;
        close_helper(a, true);
        return false;
    }
    if (a->tx_off == a->tx_len) a->tx_off = a->tx_len = 0;
    return true;
}

static void pump_inner(IsoAacDec *a, int64_t now, uint64_t epoch, int wait_ms,
                       IsoPcmSink sink, void *ctx) {
    if (!a || a->fd < 0) return;
    if (!a->ready && now > a->spawn_at && now - a->spawn_at > (int64_t)ISO_AAC_TICKS * 5) {
        a->failed = true;
        close_helper(a, true);
        return;
    }
    if (!flush_tx(a)) return;
    if (wait_ms > 0) {
        struct pollfd pfd = { .fd = a->fd, .events = POLLIN, .revents = 0 };
        (void)poll(&pfd, 1, wait_ms);
    }
    for (unsigned step = 0; step < 8; ++step) {
        if (a->rx_len >= ISO_AAC_RX_CAP) { a->failed = true; close_helper(a, true); return; }
        ssize_t r = recv(a->fd, a->rx + a->rx_len, ISO_AAC_RX_CAP - a->rx_len, MSG_DONTWAIT);
        if (r > 0) {
            a->rx_len += (size_t)r;
            size_t pos = 0;
            while (a->rx_len - pos >= 8u) {
                const uint8_t *h = a->rx + pos;
                uint32_t len = dec_u32_le(h + 4);
                if (len > ISO_AAC_MAX_REC) { a->failed = true; close_helper(a, true); return; }
                if (a->rx_len - pos < 8u + (size_t)len) break;
                const uint8_t *body = h + 8;
                if (!memcmp(h, "INIT", 4)) {
                    // Wait for REDY once the GStreamer pipeline is playing.
                } else if (!memcmp(h, "REDY", 4)) {
                    a->ready = true;
                } else if (!memcmp(h, "DROP", 4) && len == 8u) {
                    prov_drop(a, dec_u64_le(body));
                } else if (!memcmp(h, "AF32", 4) && len >= 8u && ((len - 8u) & 7u) == 0u) {
                    uint64_t pts_ns = dec_u64_le(body);
                    size_t frames = ((size_t)len - 8u) / 8u;
                    if (frames > 0 && frames <= ISO_AAC_MAX_FRAMES) {
                        int64_t sample_at = 0, rx_lo = -1, rx_hi = -1;
                        if (prov_take(a, pts_ns, frames, &sample_at, &rx_lo, &rx_hi)) {
                            memcpy(a->pcm, body + 8, frames * 8u);
                            sink(ctx, sample_at, a->pcm, frames, rx_lo, rx_hi, epoch);
                        }
                    }
                } else {
                    a->failed = true;
                    close_helper(a, true);
                    return;
                }
                pos += 8u + (size_t)len;
            }
            if (pos > 0) {
                memmove(a->rx, a->rx + pos, a->rx_len - pos);
                a->rx_len -= pos;
            }
            continue;
        }
        if (r < 0 && errno == EINTR) continue;
        if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) break;
        a->failed = true;
        close_helper(a, true);
        return;
    }
    (void)flush_tx(a);
}

static bool valid_adts_block(const uint8_t *p, size_t n) {
    if (n < 7u || n > 65536u) return false;
    while (n > 0) {
        if (n < 7u) return false;
        unsigned h = (p[1] & 1u) ? 7u : 9u;
        unsigned ridx = (p[2] >> 2) & 15u;
        unsigned ch = (p[2] & 1u) * 4u + (p[3] >> 6);
        unsigned len = ((p[3] & 3u) << 11) | ((unsigned)p[4] << 3) | (p[5] >> 5);
        if (p[0] != 255u || (p[1] & 246u) != 240u || ridx > 12u ||
            (ch != 1u && ch != 2u) || (p[6] & 3u) || len <= h || len > n) return false;
        p += len;
        n -= len;
    }
    return true;
}

void iso_aac_dec_pump(IsoAacDec *a, int64_t now, uint64_t epoch,
                      IsoPcmSink sink, void *ctx) {
    pump_inner(a, now, epoch, 0, sink, ctx);
}

void iso_aac_dec_push(IsoAacDec *a, const uint8_t *data, size_t n,
                      int64_t at, int64_t now, int64_t rx_lo, int64_t rx_hi,
                      uint64_t epoch, IsoPcmSink sink, void *ctx) {
    if (!a || !valid_adts_block(data, n)) return;
    if (!start_helper(a, now)) return;
    const uint8_t *p = data;
    size_t rem = n;
    while (rem >= 7u) {
        unsigned ridx = (p[2] >> 2) & 15u;
        unsigned flen = ((p[3] & 3u) << 11) | ((unsigned)p[4] << 3) | (p[5] >> 5);
        unsigned rate = ISO_AAC_RATES[ridx];
        uint64_t frame_ticks = ((uint64_t)1024 * (uint64_t)ISO_AAC_TICKS) / (uint64_t)rate;
        uint64_t synth_ns = UINT64_C(1000000000) +
            (uint64_t)(((__uint128_t)a->synth_ticks * UINT64_C(1000000000)) / (uint64_t)ISO_AAC_TICKS);
        uint64_t dur_ns = ((uint64_t)1024 * UINT64_C(1000000000)) / (uint64_t)rate;
        size_t need = 16u + (size_t)flen;
        if (a->tx_off > 0 && ISO_AAC_TX_CAP - a->tx_len < need) {
            memmove(a->tx, a->tx + a->tx_off, a->tx_len - a->tx_off);
            a->tx_len -= a->tx_off;
            a->tx_off = 0;
        }
        if (ISO_AAC_TX_CAP - a->tx_len < need) break;
        uint8_t *q = a->tx + a->tx_len;
        memcpy(q, "ADTS", 4);
        enc_u32_le(q + 4, (uint32_t)(8u + flen));
        enc_u64_le(q + 8, synth_ns);
        memcpy(q + 16, p, flen);
        a->tx_len += need;
        prov_push(a, synth_ns, dur_ns, at, rx_lo, rx_hi, rate);
        a->synth_ticks += frame_ticks;
        at += (int64_t)frame_ticks;
        p += flen;
        rem -= flen;
    }
    pump_inner(a, now, epoch, a->ready ? 2 : 0, sink, ctx);
}
