#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>

static void put32(uint8_t *at, uint32_t x) {
    at[0] = (uint8_t)(x >> 24); at[1] = (uint8_t)(x >> 16);
    at[2] = (uint8_t)(x >> 8); at[3] = (uint8_t)x;
}

static uint8_t *chunk(uint8_t *out, const char *tag, uint32_t size) {
    put32(out, size);
    memcpy(out + 4, tag, 4);
    uint32_t crc = UINT32_MAX;
    for (uint32_t i = 4; i < size + 8; ++i) {
        crc ^= out[i];
        for (int j = 0; j < 8; ++j) crc = (crc >> 1) ^ (0xedb88320u & (0u - (crc & 1)));
    }
    put32(out + 8 + size, ~crc);
    return out + 12 + size;
}

// Top-down premultiplied BGRA to straight RGBA, one stored DEFLATE block
// per row. The caller owns the entire buffer (including the IDAT payload).
uint64_t iso_png(const uint8_t *src, size_t count, uint32_t w, uint32_t h, uint8_t *out, size_t cap) {
    if (!w || w > 8192 || !h || h > 8192 || (uint64_t)w * h * 4 != count) return 0;
    uint32_t row = 1 + 4 * w, data_size = 6 + h * (5 + row);
    if (cap < 57u + data_size) return 0;
    memcpy(out, "\x89PNG\r\n\x1a\n", 8);
    put32(out + 16, w);
    put32(out + 20, h);
    memcpy(out + 24, "\x08\x06\0\0\0", 5);
    uint8_t *idat = chunk(out + 8, "IHDR", 13);
    uint8_t *p = idat + 8;
    *p++ = 0x78; *p++ = 0x01;
    uint32_t a = 1, b = 0;
    for (uint32_t y = 0; y < h; ++y) {
        *p++ = y + 1 == h;
        *p++ = (uint8_t)row; *p++ = (uint8_t)(row >> 8);
        *p++ = (uint8_t)~row; *p++ = (uint8_t)(~row >> 8);
        uint8_t *begin = p;
        *p++ = 0; // No row filter.
        for (uint32_t x = 0; x < w; ++x, src += 4) {
            unsigned alpha = src[3];
            for (int c = 2; c >= 0; --c) {
                unsigned v = alpha ? (src[c] * 255u + alpha / 2) / alpha : 0;
                *p++ = (uint8_t)(v < 255 ? v : 255);
            }
            *p++ = (uint8_t)alpha;
        }
        for (; begin != p; ++begin) {
            a = (a + *begin) % 65521;
            b = (b + a) % 65521;
        }
    }
    put32(p, (b << 16) | a);
    return (uint64_t)(chunk(chunk(idat, "IDAT", data_size), "IEND", 0) - out);
}
