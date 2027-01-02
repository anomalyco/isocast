/* Optional SIMD-accelerated baseline MJPEG -> BGRA8 decoder backed by
 * libturbojpeg.so.0 loaded lazily via dlopen (zero DT_NEEDED, zero build-time
 * turbojpeg.h dependency, and no libjpeg.so.62 vs .8 struct-layout ABI drift).
 *
 * Returns:
 *   1  decoded cleanly into dst[0 .. (*out_w) * (*out_h) * 4] (alpha = 255)
 *   2  header, tables, and entropy-size lower bound validated and fast-path
 *      eligible, but dst_len is smaller than (*out_w) * (*out_h) * 4
 *   0  libturbojpeg unavailable, frame not strictly self-contained baseline
 *      SOF0, or fast-path decode failed (caller falls back to the pure-Blood
 *      capture.MjpegDecoder)
 *  -1  hard size/dimension/pixel limit exceeded, dimension mismatch, or
 *      truncated below the minimum baseline entropy-bit bound
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

/* Stable TurboJPEG 2.x/3.x C ABI constants and opaque-handle entry points. */
enum {
    TJPF_BGRA = 8,
    TJCS_RGB = 0,
    TJCS_YCbCr = 1,
    TJCS_GRAY = 2,
    TJFLAG_FASTUPSAMPLE = 256,
    TJFLAG_STOPONWARNING = 8192,
    MAX_MJPEG_DIM = 8192,
    MAX_MJPEG_PIXELS = 67108864,
    MAX_UNBOUNDED_MJPEG_PIXELS = 33554432,
    MAX_MJPEG_BYTES = 64 * 1024 * 1024,
    ANNEX_K_DHT_LEN = 2 + 2 + (1 + 16 + 12) + (1 + 16 + 162) + (1 + 16 + 12) + (1 + 16 + 162),
};

typedef void *(*tj_init_fn)(void);
typedef int (*tj_header3_fn)(void *, const unsigned char *, unsigned long,
                             int *, int *, int *, int *);
typedef int (*tj_decomp2_fn)(void *, const unsigned char *, unsigned long,
                             unsigned char *, int, int, int, int, int);
typedef int (*tj_destroy_fn)(void *);

static struct {
    bool ok;
    bool has_tls;
    tj_init_fn init;
    tj_header3_fn header3;
    tj_decomp2_fn decomp2;
    tj_destroy_fn destroy;
} tj;

typedef struct {
    void *handle;
    uint8_t *patched;
    size_t patched_cap;
} TjTls;

static pthread_once_t tj_once = PTHREAD_ONCE_INIT;
static pthread_key_t tj_tls_key;
static uint8_t annex_k_dht[ANNEX_K_DHT_LEN];

/* ITU-T T.81 Annex K default Huffman tables (UVC MJPEG frames commonly omit DHT). */
static const uint8_t DC_LUMA_BITS[16] = {0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0};
static const uint8_t DC_CHROMA_BITS[16] = {0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0};
static const uint8_t DC_VALUES[12] = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11};
static const uint8_t AC_LUMA_BITS[16] = {0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d};
static const uint8_t AC_LUMA_VALUES[162] = {
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
};
static const uint8_t AC_CHROMA_BITS[16] = {0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77};
static const uint8_t AC_CHROMA_VALUES[162] = {
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
};

static size_t append_dht_table(uint8_t *dst, size_t at, uint8_t id,
                               const uint8_t bits[16], const uint8_t *vals, size_t nvals) {
    dst[at++] = id;
    memcpy(dst + at, bits, 16);
    at += 16;
    memcpy(dst + at, vals, nvals);
    return at + nvals;
}

static void free_tls(void *ptr) {
    TjTls *t = (TjTls *)ptr;
    if (!t) return;
    if (t->handle && tj.destroy) tj.destroy(t->handle);
    free(t->patched);
    free(t);
}

static void load_turbojpeg(void) {
    uint16_t seg_len = (uint16_t)(ANNEX_K_DHT_LEN - 2);
    annex_k_dht[0] = 0xff;
    annex_k_dht[1] = 0xc4;
    annex_k_dht[2] = (uint8_t)(seg_len >> 8);
    annex_k_dht[3] = (uint8_t)(seg_len & 0xff);
    size_t at = 4;
    at = append_dht_table(annex_k_dht, at, 0x00, DC_LUMA_BITS, DC_VALUES, sizeof(DC_VALUES));
    at = append_dht_table(annex_k_dht, at, 0x10, AC_LUMA_BITS, AC_LUMA_VALUES, sizeof(AC_LUMA_VALUES));
    at = append_dht_table(annex_k_dht, at, 0x01, DC_CHROMA_BITS, DC_VALUES, sizeof(DC_VALUES));
    (void)append_dht_table(annex_k_dht, at, 0x11, AC_CHROMA_BITS, AC_CHROMA_VALUES, sizeof(AC_CHROMA_VALUES));

    /* Keep the library mapped for process lifetime so TLS destructors stay valid. */
    void *lib = dlopen("libturbojpeg.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
    void *s_init = dlsym(lib, "tjInitDecompress");
    void *s_hdr = dlsym(lib, "tjDecompressHeader3");
    void *s_dec = dlsym(lib, "tjDecompress2");
    void *s_dst = dlsym(lib, "tjDestroy");
    if (!s_init || !s_hdr || !s_dec || !s_dst) {
        dlclose(lib);
        return;
    }
    memcpy(&tj.init, &s_init, sizeof(tj.init));
    memcpy(&tj.header3, &s_hdr, sizeof(tj.header3));
    memcpy(&tj.decomp2, &s_dec, sizeof(tj.decomp2));
    memcpy(&tj.destroy, &s_dst, sizeof(tj.destroy));
    if (pthread_key_create(&tj_tls_key, free_tls) != 0) {
        dlclose(lib);
        return;
    }
    tj.has_tls = true;
    tj.ok = true;
}

static TjTls *get_tls(void) {
    if (!tj.ok || !tj.has_tls) return NULL;
    TjTls *t = (TjTls *)pthread_getspecific(tj_tls_key);
    if (t) return t;
    t = (TjTls *)calloc(1, sizeof(*t));
    if (!t) return NULL;
    t->handle = tj.init();
    if (!t->handle || pthread_setspecific(tj_tls_key, t) != 0) {
        free_tls(t);
        return NULL;
    }
    return t;
}

enum {
    SCAN_REJECT = -1,
    SCAN_FALLBACK = 0,
    SCAN_OK = 1,
};

/* Walk JPEG markers strictly up to the first SOS without reading past `len`.
 * Accepts only self-contained 8-bit baseline sequential SOF0 (1 or 3
 * components, single interleaved scan) that carries every referenced DQT and
 * every referenced DHT (or no DHT marker at all, in which case Annex K is
 * injected) so a reused TurboJPEG handle can never leak tables across frames.
 * Everything else within the hard size limits returns SCAN_FALLBACK so the
 * pure-Blood decoder decides. */
static int scan_mjpeg_header(const uint8_t *src, size_t len,
                             size_t *sos_off, bool *inject_dht,
                             uint32_t *sof_w, uint32_t *sof_h) {
    if (!src || len < 4) return SCAN_REJECT;
    if (src[0] != 0xff || src[1] != 0xd8) return SCAN_FALLBACK;
    size_t pos = 2;
    bool saw_sof = false;
    bool saw_dht = false;
    uint32_t dqt_mask = 0, need_dqt_mask = 0, dht_mask = 0;
    uint32_t w = 0, h = 0, h_max = 1, v_max = 1, blocks_per_mcu = 0;
    uint8_t ncomp = 0;
    uint8_t comp_id[3] = {0, 0, 0};
    while (pos < len) {
        if (src[pos] != 0xff) return SCAN_FALLBACK;
        size_t marker_start = pos;
        while (pos < len && src[pos] == 0xff) ++pos;
        if (pos >= len) return SCAN_FALLBACK;
        uint8_t m = src[pos++];
        if (m == 0x00 || m == 0xd8 || m == 0xd9) return SCAN_FALLBACK;
        if (m == 0x01 || (m >= 0xd0 && m <= 0xd7)) continue;
        if (len - pos < 2) return SCAN_FALLBACK;
        size_t seg_len = ((size_t)src[pos] << 8) | (size_t)src[pos + 1];
        if (seg_len < 2 || seg_len > len - pos) return SCAN_FALLBACK;
        if (m == 0xc0) {
            if (saw_sof || seg_len < 8) return SCAN_FALLBACK;
            uint8_t prec = src[pos + 2];
            uint32_t sh = ((uint32_t)src[pos + 3] << 8) | (uint32_t)src[pos + 4];
            uint32_t sw = ((uint32_t)src[pos + 5] << 8) | (uint32_t)src[pos + 6];
            uint8_t nc = src[pos + 7];
            if (!sw || !sh || sw > MAX_MJPEG_DIM || sh > MAX_MJPEG_DIM ||
                (uint64_t)sw * (uint64_t)sh > MAX_MJPEG_PIXELS)
                return SCAN_REJECT;
            if (prec != 8 || (nc != 1 && nc != 3) || seg_len != 8u + 3u * (size_t)nc)
                return SCAN_FALLBACK;
            uint32_t ch_arr[3] = {0, 0, 0}, cv_arr[3] = {0, 0, 0};
            h_max = 1;
            v_max = 1;
            blocks_per_mcu = 0;
            need_dqt_mask = 0;
            for (uint8_t i = 0; i < nc; ++i) {
                uint8_t cid = src[pos + 8u + 3u * i];
                uint8_t sf = src[pos + 9u + 3u * i];
                uint8_t qt = src[pos + 10u + 3u * i];
                uint32_t ch = (uint32_t)(sf >> 4);
                uint32_t cv = (uint32_t)(sf & 0x0f);
                if (ch == 0 || ch > 2 || cv == 0 || cv > 2 || qt >= 4)
                    return SCAN_FALLBACK;
                for (uint8_t j = 0; j < i; ++j) {
                    if (comp_id[j] == cid) return SCAN_FALLBACK;
                }
                /* ITU-T T.81 A.2.2: single-component scans use 1x1 MCUs. */
                uint32_t eh = (nc == 1) ? 1u : ch;
                uint32_t ev = (nc == 1) ? 1u : cv;
                comp_id[i] = cid;
                ch_arr[i] = eh;
                cv_arr[i] = ev;
                if (eh > h_max) h_max = eh;
                if (ev > v_max) v_max = ev;
                blocks_per_mcu += eh * ev;
                need_dqt_mask |= 1u << qt;
            }
            if (nc == 3) {
                if (ch_arr[1] != ch_arr[2] || cv_arr[1] != cv_arr[2])
                    return SCAN_FALLBACK;
                for (uint8_t i = 0; i < 3; ++i) {
                    if ((h_max % ch_arr[i]) != 0 || (v_max % cv_arr[i]) != 0)
                        return SCAN_FALLBACK;
                }
            }
            w = sw;
            h = sh;
            ncomp = nc;
            saw_sof = true;
        } else if ((m >= 0xc1 && m <= 0xc3) || (m >= 0xc5 && m <= 0xc7) ||
                   (m >= 0xc9 && m <= 0xcb) || (m >= 0xcd && m <= 0xcf)) {
            /* Let the scalar decoder handle SOF1 and reject unsupported SOFs. */
            return SCAN_FALLBACK;
        } else if (m == 0xdb) {
            size_t p = pos + 2, end = pos + seg_len;
            while (p < end) {
                uint8_t info = src[p++];
                uint8_t pq = (uint8_t)(info >> 4);
                uint8_t tq = (uint8_t)(info & 0x0f);
                if (pq != 0 || tq >= 4 || end - p < 64) return SCAN_FALLBACK;
                dqt_mask |= 1u << tq;
                p += 64;
            }
        } else if (m == 0xc4) {
            saw_dht = true;
            size_t p = pos + 2, end = pos + seg_len;
            while (p < end) {
                if (end - p < 17) return SCAN_FALLBACK;
                uint8_t tc_th = src[p++];
                uint8_t tc = (uint8_t)(tc_th >> 4);
                uint8_t th = (uint8_t)(tc_th & 0x0f);
                if (tc > 1 || th > 1) return SCAN_FALLBACK;
                size_t count = 0;
                for (unsigned k = 0; k < 16; ++k) count += src[p + k];
                p += 16;
                if (count > end - p) return SCAN_FALLBACK;
                p += count;
                dht_mask |= 1u << (tc * 2u + th);
            }
        } else if (m == 0xda) {
            if (!saw_sof) return SCAN_FALLBACK;
            if (seg_len != 6u + 2u * (size_t)ncomp || src[pos + 2] != ncomp)
                return SCAN_FALLBACK;
            bool seen[3] = {false, false, false};
            uint32_t need_dht_mask = 0;
            for (uint8_t i = 0; i < ncomp; ++i) {
                uint8_t cid = src[pos + 3u + 2u * i];
                uint8_t sel = src[pos + 4u + 2u * i];
                uint8_t td = (uint8_t)(sel >> 4);
                uint8_t ta = (uint8_t)(sel & 0x0f);
                if (td > 1 || ta > 1) return SCAN_FALLBACK;
                uint8_t idx = ncomp;
                for (uint8_t c = 0; c < ncomp; ++c) {
                    if (comp_id[c] == cid) { idx = c; break; }
                }
                if (idx == ncomp || seen[idx]) return SCAN_FALLBACK;
                seen[idx] = true;
                need_dht_mask |= (1u << td) | (1u << (2u + ta));
            }
            uint8_t ss = src[pos + 3u + 2u * ncomp];
            uint8_t se = src[pos + 4u + 2u * ncomp];
            uint8_t ahal = src[pos + 5u + 2u * ncomp];
            if (ss != 0 || se != 63 || ahal != 0) return SCAN_FALLBACK;

            /* Match capture/mjpeg.blood: every baseline block needs at least
             * 1 DC bit and 1 AC/EOB bit; reject header-only bombs before the
             * caller grows its output buffer. */
            uint32_t mcu_w = h_max * 8u;
            uint32_t mcu_h = v_max * 8u;
            uint64_t mcus_x = ((uint64_t)w + mcu_w - 1u) / mcu_w;
            uint64_t mcus_y = ((uint64_t)h + mcu_h - 1u) / mcu_h;
            uint64_t min_bits = mcus_x * mcus_y * (uint64_t)blocks_per_mcu * 2u;
            size_t scan_start = pos + seg_len;
            if ((uint64_t)(len - scan_start) < (min_bits + 7u) / 8u)
                return SCAN_REJECT;

            /* Require every referenced DQT and DHT in this frame (or no DHT
             * marker at all, so Annex K fills all four slots 0..1 DC/AC). */
            if ((dqt_mask & need_dqt_mask) != need_dqt_mask)
                return SCAN_FALLBACK;
            if (saw_dht && (dht_mask & need_dht_mask) != need_dht_mask)
                return SCAN_FALLBACK;

            *sos_off = marker_start;
            *inject_dht = !saw_dht;
            *sof_w = w;
            *sof_h = h;
            return SCAN_OK;
        }
        pos += seg_len;
    }
    return SCAN_FALLBACK;
}

bool blood_v4l2_turbojpeg_available(void) {
    pthread_once(&tj_once, load_turbojpeg);
    return tj.ok;
}

int32_t blood_v4l2_decode_mjpeg(const uint8_t *src, size_t src_len,
                                uint32_t expected_w, uint32_t expected_h,
                                uint8_t *dst, size_t dst_len,
                                uint32_t *out_w, uint32_t *out_h) {
    if (!src || (!dst && dst_len > 0) || !out_w || !out_h) return -1;
    *out_w = 0;
    *out_h = 0;
    if (src_len < 4 || src_len > MAX_MJPEG_BYTES) return -1;
    if (expected_w > MAX_MJPEG_DIM || expected_h > MAX_MJPEG_DIM) return -1;
    if (expected_w && expected_h &&
        (uint64_t)expected_w * (uint64_t)expected_h > MAX_MJPEG_PIXELS)
        return -1;

    pthread_once(&tj_once, load_turbojpeg);
    if (!tj.ok) return 0;

    size_t sos_off = 0;
    bool inject_dht = false;
    uint32_t sof_w = 0, sof_h = 0;
    int sr = scan_mjpeg_header(src, src_len, &sos_off, &inject_dht, &sof_w, &sof_h);
    if (sr != SCAN_OK) return sr;
    if ((expected_w && sof_w != expected_w) || (expected_h && sof_h != expected_h)) return -1;
    if ((!expected_w || !expected_h) &&
        (uint64_t)sof_w * (uint64_t)sof_h > MAX_UNBOUNDED_MJPEG_PIXELS)
        return -1;

    TjTls *tls = get_tls();
    if (!tls) return 0;

    const uint8_t *in = src;
    size_t in_len = src_len;
    if (inject_dht) {
        size_t total = src_len + ANNEX_K_DHT_LEN;
        if (total > tls->patched_cap) {
            uint8_t *grown = (uint8_t *)realloc(tls->patched, total);
            if (!grown) return 0;
            tls->patched = grown;
            tls->patched_cap = total;
        }
        memcpy(tls->patched, src, sos_off);
        memcpy(tls->patched + sos_off, annex_k_dht, ANNEX_K_DHT_LEN);
        memcpy(tls->patched + sos_off + ANNEX_K_DHT_LEN, src + sos_off, src_len - sos_off);
        in = tls->patched;
        in_len = total;
    }

    int hw = 0, hh = 0, subsamp = 0, cs = 0;
    if (tj.header3(tls->handle, in, (unsigned long)in_len, &hw, &hh, &subsamp, &cs) != 0) {
        return 0;
    }
    if (hw != (int)sof_w || hh != (int)sof_h) return 0;
    if (cs != TJCS_RGB && cs != TJCS_YCbCr && cs != TJCS_GRAY) return 0;

    uint64_t need_bytes = (uint64_t)sof_w * (uint64_t)sof_h * 4u;
    if (need_bytes > (uint64_t)dst_len) {
        *out_w = sof_w;
        *out_h = sof_h;
        return 2;
    }

    int flags = TJFLAG_FASTUPSAMPLE | TJFLAG_STOPONWARNING;
    if (tj.decomp2(tls->handle, in, (unsigned long)in_len,
                   dst, hw, hw * 4, hh, TJPF_BGRA, flags) == 0) {
        *out_w = (uint32_t)hw;
        *out_h = (uint32_t)hh;
        return 1;
    }
    /* Let the pure-Blood decoder decide bounded frames TurboJPEG warns on or
     * fails to decode (e.g. missing EOI or padding before EOI). */
    return 0;
}
