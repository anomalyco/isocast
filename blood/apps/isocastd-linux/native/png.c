#define _GNU_SOURCE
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
    p[0] = x >> 24; p[1] = x >> 16; p[2] = x >> 8; p[3] = x;
}

static void chunk(uint8_t *p, const char tag[4], uint32_t n) {
    be32(p, n);
    memcpy(p + 4, tag, 4);
    uint32_t crc = UINT32_MAX;
    for (size_t i = 4; i < n + 8; ++i) {
        crc ^= p[i];
        for (int j = 0; j < 8; ++j) crc = (crc >> 1) ^ ((crc & 1) ? 0xedb88320u : 0);
    }
    be32(p + 8 + n, ~crc);
}

// PNG with one zlib stream of stored DEFLATE blocks. The RPC expects
// base64. Check the reply budget before allocating the temporary image.
uint64_t iso_png(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                 bool jpeg, uint8_t *out, size_t cap) {
    if (jpeg || !w || !h || (uint64_t)w*h > 16777216 || count != (size_t)w*h*4) return 0;
    unsigned channels = 3;
    for (size_t i = 3; i < count; i += 4) if (src[i] != 255) { channels = 4; break; }
    size_t stride = 1 + channels*w, raw = stride*h;
    size_t z = 6 + raw + 5*((raw+65534)/65535), size = 57 + z;
    if ((size+2)/3*4 > cap) return 0;
    uint8_t *png = malloc(size);
    if (!png) return 0;
    memcpy(png, "\x89PNG\r\n\x1a\n", 8);
    be32(png+16, w); be32(png+20, h);
    png[24] = 8; png[25] = channels == 3 ? 2 : 6;
    memset(png+26, 0, 3);
    chunk(png+8, "IHDR", 13);
    uint8_t *p = png + 41;
    *p++ = 0x78; *p++ = 1;
    uint32_t a = 1, b = 0;
    for (size_t i = 0; i < raw; ++i) {
        if (i % 65535 == 0) {
            unsigned n = raw-i > 65535 ? 65535 : (unsigned)(raw-i);
            *p++ = i+n == raw;
            *p++ = n; *p++ = n >> 8; *p++ = ~n; *p++ = ~n >> 8;
        }
        unsigned col = i % stride;
        unsigned byte = 0;
        if (col) {
            unsigned c = (col-1) % channels;
            byte = src[c == 3 ? 3 : 2-c];
            if (c < 3 && src[3] && src[3] < 255) {
                byte = (byte*255 + src[3]/2) / src[3];
                if (byte > 255) byte = 255;
            }
            if (c+1 == channels) src += 4;
        }
        *p++ = byte;
        a = (a + byte) % 65521; b = (b + a) % 65521;
    }
    be32(p, b << 16 | a);
    chunk(png+33, "IDAT", z);
    chunk(png+45+z, "IEND", 0);
    size_t used = 0;
    for (size_t i = 0; i < size; i += 3) {
        uint32_t x = png[i] << 16;
        if (i+1 < size) x |= png[i+1] << 8;
        if (i+2 < size) x |= png[i+2];
        out[used++] = alphabet[x >> 18];
        out[used++] = alphabet[x >> 12 & 63];
        out[used++] = i+1 < size ? alphabet[x >> 6 & 63] : '=';
        out[used++] = i+2 < size ? alphabet[x & 63] : '=';
    }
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
