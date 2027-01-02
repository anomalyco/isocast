#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const char alphabet[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

static void be32(uint8_t *p, uint32_t x) {
    p[0] = (uint8_t)(x >> 24); p[1] = (uint8_t)(x >> 16);
    p[2] = (uint8_t)(x >> 8); p[3] = (uint8_t)x;
}

static void chunk(uint8_t *p, const char tag[4], uint32_t n) {
    be32(p, n);
    memcpy(p + 4, tag, 4);
    uint32_t crc = UINT32_MAX;
    for (size_t i = 4; i < (size_t)n + 8; ++i) {
        crc ^= p[i];
        for (int j = 0; j < 8; ++j) crc = (crc >> 1) ^ ((crc & 1) ? 0xedb88320u : 0);
    }
    be32(p + 8 + n, ~crc);
}

static uint32_t rev_bits(uint32_t v, int n) {
    uint32_t r = 0;
    for (int i = 0; i < n; ++i) r = (r << 1) | ((v >> i) & 1u);
    return r;
}

typedef struct {
    uint8_t *buf;
    size_t len, cap;
    uint64_t bits;
    int nbits;
    bool overflow;
} BitOut;

static void put_bits(BitOut *o, uint32_t v, int n) {
    o->bits |= (uint64_t)v << o->nbits;
    o->nbits += n;
    while (o->nbits >= 8) {
        if (o->len >= o->cap) { o->overflow = true; o->nbits = 0; return; }
        o->buf[o->len++] = (uint8_t)(o->bits & 0xffu);
        o->bits >>= 8;
        o->nbits -= 8;
    }
}

static void put_lit(BitOut *o, unsigned sym) {
    if (sym <= 143) put_bits(o, rev_bits(48u + sym, 8), 8);
    else if (sym <= 255) put_bits(o, rev_bits(400u + (sym - 144u), 9), 9);
    else if (sym <= 279) put_bits(o, rev_bits(sym - 256u, 7), 7);
    else put_bits(o, rev_bits(192u + (sym - 280u), 8), 8);
}

// RFC 1951 fixed-Huffman LZ77 DEFLATE wrapped in a zlib stream.
static size_t zlib_deflate(const uint8_t *raw, size_t n, size_t stride,
                           uint32_t adler, uint8_t *dst, size_t zcap) {
    static const uint16_t lbase[29] = {
        3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258
    };
    static const uint8_t lext[29] = {
        0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0
    };
    static const uint16_t dbase[30] = {
        1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,
        1025,1537,2049,3073,4097,6145,8193,12289,16385,24577
    };
    static const uint8_t dext[30] = {
        0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13
    };
    if (zcap < 7) return 0;
    enum { HSIZE = 32768, HMASK = HSIZE - 1 };
    uint32_t *head = malloc(HSIZE * sizeof *head);
    if (!head) return 0;
    memset(head, 0xff, HSIZE * sizeof *head);
    dst[0] = 0x78; dst[1] = 0x01;
    BitOut o = { .buf = dst + 2, .len = 0, .cap = zcap - 6 };
    put_bits(&o, 3u, 3); // BFINAL=1, BTYPE=01 (fixed Huffman)
    size_t i = 0;
    while (i < n && !o.overflow) {
        size_t best_len = 0, best_dist = 0;
        size_t max_len = n - i < 258 ? n - i : 258;
        if (max_len >= 3) {
            uint32_t h = (((uint32_t)raw[i] << 10) ^ ((uint32_t)raw[i + 1] << 5) ^ raw[i + 2]) & HMASK;
            uint32_t prev = head[h];
            head[h] = (uint32_t)i;
            size_t cands[3];
            unsigned nc = 0;
            if (i > 0 && raw[i - 1] == raw[i]) cands[nc++] = i - 1;
            if (stride > 1 && stride <= 32768 && i >= stride && raw[i - stride] == raw[i]) cands[nc++] = i - stride;
            if (prev != UINT32_MAX && i > prev && i - prev <= 32768) cands[nc++] = prev;
            for (unsigned c = 0; c < nc; ++c) {
                size_t p = cands[c];
                if (raw[p] == raw[i] && raw[p + 1] == raw[i + 1] && raw[p + 2] == raw[i + 2]) {
                    size_t l = 3;
                    while (l < max_len && raw[p + l] == raw[i + l]) ++l;
                    if (l > best_len) {
                        best_len = l;
                        best_dist = i - p;
                        if (l == max_len) break;
                    }
                }
            }
        }
        if (best_len >= 3) {
            unsigned lc = 0;
            while (lc < 28 && best_len >= lbase[lc + 1]) ++lc;
            put_lit(&o, 257u + lc);
            if (lext[lc]) put_bits(&o, (uint32_t)(best_len - lbase[lc]), lext[lc]);
            unsigned dc = 0;
            while (dc < 29 && best_dist >= dbase[dc + 1]) ++dc;
            put_bits(&o, rev_bits(dc, 5), 5);
            if (dext[dc]) put_bits(&o, (uint32_t)(best_dist - dbase[dc]), dext[dc]);
            size_t step_end = i + best_len < n - 2 ? i + best_len : n - 2;
            size_t cap_step = i + 4 < step_end ? i + 4 : step_end;
            for (size_t k = i + 1; k < cap_step; ++k) {
                uint32_t hk = (((uint32_t)raw[k] << 10) ^ ((uint32_t)raw[k + 1] << 5) ^ raw[k + 2]) & HMASK;
                head[hk] = (uint32_t)k;
            }
            i += best_len;
        } else {
            put_lit(&o, raw[i++]);
        }
    }
    put_lit(&o, 256u); // EOB
    if (o.nbits > 0) {
        if (o.len >= o.cap) o.overflow = true;
        else o.buf[o.len++] = (uint8_t)(o.bits & 0xffu);
    }
    free(head);
    if (o.overflow) return 0;
    be32(dst + 2 + o.len, adler);
    return 6 + o.len;
}

static size_t image_base64(const uint8_t *data, size_t size, uint8_t *out, size_t cap) {
    if (size > (cap / 4) * 3) return 0;
    size_t used = 0;
    for (size_t i = 0; i < size; i += 3) {
        uint32_t x = (uint32_t)data[i] << 16;
        if (i + 1 < size) x |= (uint32_t)data[i + 1] << 8;
        if (i + 2 < size) x |= data[i + 2];
        out[used++] = (uint8_t)alphabet[x >> 18];
        out[used++] = (uint8_t)alphabet[(x >> 12) & 63];
        out[used++] = i + 1 < size ? (uint8_t)alphabet[(x >> 6) & 63] : '=';
        out[used++] = i + 2 < size ? (uint8_t)alphabet[x & 63] : '=';
    }
    return used;
}

// GdkPixbuf also handles JPEG input in media.c. Keep its registered GObject
// types resident without adding a link-time dependency on the desktop stack.
static size_t jpeg_base64(const uint8_t *src, uint32_t w, uint32_t h, double quality, uint8_t *out, size_t cap) {
    void *lib = dlopen("libgdk_pixbuf-2.0.so.0", RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE);
    if (!lib) return 0;
    void *(*create)(const uint8_t *, int, int, int, int, int, int, void (*)(uint8_t *, void *), void *) =
        dlsym(lib, "gdk_pixbuf_new_from_data");
    int (*save)(void *, char **, size_t *, const char *, char **, char **, void **) =
        dlsym(lib, "gdk_pixbuf_save_to_bufferv");
    void (*unref)(void *) = dlsym(lib, "g_object_unref");
    void (*release)(void *) = dlsym(lib, "g_free");
    size_t used = 0, size = 0;
    if (!create || !save || !unref || !release) goto done;
    uint8_t *rgb = malloc((size_t)w * h * 3);
    if (!rgb) goto done;
    // Discarding alpha from premultiplied BGRA composites onto black.
    for (size_t i = 0; i < (size_t)w * h; ++i) {
        rgb[3*i] = src[4*i+2];
        rgb[3*i+1] = src[4*i+1];
        rgb[3*i+2] = src[4*i];
    }
    double clamped = (quality == quality) ? quality : 0.75;
    if (clamped < 0.0) clamped = 0.0;
    if (clamped > 1.0) clamped = 1.0;
    unsigned q = (unsigned)(clamped * 100.0 + 0.5);
    if (q > 100) q = 100;
    char qstr[4];
    if (q == 100) { qstr[0] = '1'; qstr[1] = '0'; qstr[2] = '0'; qstr[3] = 0; }
    else if (q >= 10) { qstr[0] = (char)('0' + q / 10); qstr[1] = (char)('0' + q % 10); qstr[2] = 0; }
    else { qstr[0] = (char)('0' + q); qstr[1] = 0; }
    char *keys[] = { "quality", NULL };
    char *vals[] = { qstr, NULL };
    void *pix = create(rgb, 0, 0, 8, (int)w, (int)h, (int)w * 3, NULL, NULL);
    if (pix) {
        char *data = NULL;
        if (save(pix, &data, &size, "jpeg", keys, vals, NULL)) {
            used = image_base64((const uint8_t *)data, size, out, cap);
            release(data);
        }
        unref(pix);
    }
    free(rgb);
done:
    dlclose(lib);
    return used;
}

uint64_t iso_jpeg(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                  double quality, uint8_t *out, size_t cap) {
    if (!w || !h || (uint64_t)w * h > 16777216 || count != (size_t)w * h * 4) return 0;
    return jpeg_base64(src, w, h, quality, out, cap);
}

// PNG with Sub-filtered scanlines and fixed-Huffman DEFLATE (stored fallback when
// incompressible). The RPC expects base64 bounded by the caller's reply budget.
uint64_t iso_png(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                 bool jpeg, uint8_t *out, size_t cap) {
    if (!w || !h || (uint64_t)w * h > 16777216 || count != (size_t)w * h * 4) return 0;
    if (jpeg) return jpeg_base64(src, w, h, 0.75, out, cap);
    size_t max_png = (cap / 4) * 3;
    if (max_png < 64) return 0;
    unsigned channels = 3;
    for (size_t i = 3; i < count; i += 4) if (src[i] != 255) { channels = 4; break; }
    size_t stride = 1 + (size_t)channels * w, raw_len = stride * h;
    uint8_t *raw = malloc(raw_len);
    if (!raw) return 0;
    uint32_t a = 1, b = 0;
    const uint8_t *sp = src;
    uint8_t *rp = raw;
    for (uint32_t y = 0; y < h; ++y) {
        *rp++ = 1; // PNG Sub filter
        a = (a + 1u) % 65521u; b = (b + a) % 65521u;
        uint8_t prev[4] = {0, 0, 0, 0};
        for (uint32_t x = 0; x < w; ++x, sp += 4) {
            uint8_t cur[4];
            unsigned alpha = sp[3];
            for (unsigned c = 0; c < channels; ++c) {
                unsigned v = sp[c == 3 ? 3 : 2 - c];
                if (c < 3 && alpha && alpha < 255) {
                    v = (v * 255u + alpha / 2u) / alpha;
                    if (v > 255u) v = 255u;
                }
                cur[c] = (uint8_t)v;
                uint8_t diff = (uint8_t)(cur[c] - prev[c]);
                *rp++ = diff;
                a = (a + diff) % 65521u; b = (b + a) % 65521u;
            }
            memcpy(prev, cur, channels);
        }
    }
    uint32_t adler = (b << 16) | a;
    size_t stored_z = 6 + raw_len + 5 * ((raw_len + 65534) / 65535);
    size_t zcap = max_png - 57;
    if (stored_z < zcap) zcap = stored_z;
    if (zcap > UINT32_MAX) zcap = UINT32_MAX;
    uint8_t *png = malloc(57 + zcap);
    if (!png) { free(raw); return 0; }
    size_t z = zlib_deflate(raw, raw_len, stride, adler, png + 41, zcap);
    if (!z && stored_z <= zcap) {
        uint8_t *p = png + 41;
        *p++ = 0x78; *p++ = 0x01;
        for (size_t i = 0; i < raw_len; i += 65535) {
            unsigned n = raw_len - i > 65535 ? 65535u : (unsigned)(raw_len - i);
            *p++ = (uint8_t)(i + n == raw_len);
            *p++ = (uint8_t)n; *p++ = (uint8_t)(n >> 8);
            *p++ = (uint8_t)(~n); *p++ = (uint8_t)(~n >> 8);
            memcpy(p, raw + i, n);
            p += n;
        }
        be32(p, adler);
        z = stored_z;
    }
    free(raw);
    if (!z || 57 + z > max_png) { free(png); return 0; }
    size_t size = 57 + z;
    memcpy(png, "\x89PNG\r\n\x1a\n", 8);
    be32(png + 16, w); be32(png + 20, h);
    png[24] = 8; png[25] = channels == 3 ? 2 : 6;
    memset(png + 26, 0, 3);
    chunk(png + 8, "IHDR", 13);
    chunk(png + 33, "IDAT", (uint32_t)z);
    chunk(png + 45 + z, "IEND", 0);
    size_t used = image_base64(png, size, out, cap);
    free(png);
    return used;
}

bool iso_save_png(const char *path, size_t len, const uint8_t *data, size_t n) {
    if (len < 5 || len >= PATH_MAX || path[0] != '/' || memchr(path, 0, len) ||
        strncasecmp(path+len-4, ".png", 4) || n < 12 || n % 4 || n > 33554432) return false;
    char name[PATH_MAX];
    memcpy(name, path, len);
    name[len] = 0;
    uint8_t *bytes = malloc(n/4*3);
    if (!bytes) return false;
    uint8_t values[256];
    memset(values, 255, sizeof values);
    for (int i = 0; i < 64; ++i) values[(uint8_t)alphabet[i]] = i;
    size_t used = 0;
    uint32_t v = 0, bits = 0;
    for (size_t i = 0; i < n; ++i) {
        if (data[i] == '=' && i >= n-2) break;
        if (values[data[i]] == 255) { free(bytes); return false; }
        v = (v << 6) | values[data[i]];
        bits += 6;
        if (bits >= 8) { bits -= 8; bytes[used++] = v >> bits; }
    }
    if (used < 8 || memcmp(bytes, "\x89PNG\r\n\x1a\n", 8)) { free(bytes); return false; }
    int fd = open(name, O_CREAT | O_EXCL | O_CLOEXEC | O_WRONLY, 0600);
    if (fd < 0) { free(bytes); return false; }
    size_t off = 0;
    while (off < used) {
        ssize_t k = write(fd, bytes + off, used - off);
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) break;
        off += (size_t)k;
    }
    free(bytes);
    bool ok = !close(fd) && off == used;
    if (!ok) unlink(name);
    return ok;
}
