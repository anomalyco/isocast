#ifndef ISOCAST_STILL_H
#define ISOCAST_STILL_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

enum { STILL_MAX_BYTES = 32 * 1024 * 1024 };

static inline unsigned still_be16(const uint8_t *p) {
    return ((unsigned)p[0] << 8) | p[1];
}

// Gate the actual bytes before invoking a decoder. Require the decoder's
// first frame to agree with these dimensions before copying any pixels.
static bool still_dimensions(const uint8_t *p, size_t n, bool png, uint32_t *w, uint32_t *h) {
    if (n < 24 || n > STILL_MAX_BYTES) return false;
    if (png) {
        // Some decoders return partial pixels for a truncated file.
        if (memcmp(p, "\x89PNG\r\n\x1a\n\0\0\0\rIHDR", 16) ||
            memcmp(p + n - 12, "\0\0\0\0IEND\xae\x42\x60\x82", 12)) return false;
        *w = (still_be16(p + 16) << 16) | still_be16(p + 18);
        *h = (still_be16(p + 20) << 16) | still_be16(p + 22);
    } else {
        // Skip length-delimited JPEG segments to the first frame header.
        if (still_be16(p) != 0xffd8 || still_be16(p + n - 2) != 0xffd9) return false;
        size_t i = 2;
        for (;;) {
            if (i >= n || p[i++] != 0xff) return false;
            while (i < n && p[i] == 0xff) ++i;
            if (n - i < 3) return false;
            unsigned tag = p[i++];
            size_t len = still_be16(p + i);
            if (len < 2 || len > n - i) return false;
            if (tag == 0xc0 || tag == 0xc1 || tag == 0xc2) {
                if (len < 8 || p[i + 2] != 8) return false;
                *h = still_be16(p + i + 3);
                *w = still_be16(p + i + 5);
                break;
            }
            if (tag != 0xc4 && tag != 0xdb && tag != 0xdd && tag != 0xfe &&
                !(tag >= 0xe0 && tag <= 0xef)) return false;
            i += len;
        }
    }
    return *w && *h && *w <= 8192 && *h <= 8192 && (uint64_t)(*w) * (*h) <= 33554432;
}

// CoreGraphics and Cairo draw premultiplied BGRA. Layer shaders filter
// straight color, then apply alpha and opacity exactly once.
static inline void still_straight(uint8_t *row, uint32_t width) {
    for (uint32_t x = 0; x < width; ++x, row += 4) {
        unsigned a = row[3];
        if (a == 255) continue;
        for (unsigned j = 0; j < 3; ++j) {
            unsigned v = a ? (row[j] * 255u + a / 2) / a : 0;
            row[j] = (uint8_t)(v > 255 ? 255 : v);
        }
    }
}
#endif
