#include <opus/opus.h>
#include <limits.h>
#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef struct {
    OpusEncoder *codec;
    float pcm[1920];
    unsigned used;
    bool failed;
} OpusMix;

static _Thread_local OpusMix state;

void iso_opus_close(void) {
    if (state.codec) opus_encoder_destroy(state.codec);
    memset(&state, 0, sizeof state);
}

// Push one 128-frame planar stereo graph block (256 floats). Emits one 20 ms
// (960-frame) Opus packet at 48 kHz stereo whenever 960 stereo frames gather.
uint32_t iso_opus(const float *src, size_t n, uint8_t *dst, size_t cap) {
    if (!src || !dst || n != 256 || cap < 1276 || cap > INT_MAX) return 0;
    if (!state.codec && !state.failed) {
        int err = OPUS_OK;
        state.codec = opus_encoder_create(48000, 2, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &err);
        if (!state.codec || err != OPUS_OK) {
            if (state.codec) {
                opus_encoder_destroy(state.codec);
                state.codec = NULL;
            }
            state.failed = true;
            return 0;
        }
        (void)opus_encoder_ctl(state.codec, OPUS_SET_BITRATE(128000));
    }
    if (!state.codec) return 0;
    int size = 0;
    for (unsigned i = 0; i < 128; ++i) {
        float l = src[i];
        float r = src[128 + i];
        state.pcm[state.used++] = isfinite(l) ? l : 0.0f;
        state.pcm[state.used++] = isfinite(r) ? r : 0.0f;
        if (state.used == 1920) {
            size = opus_encode_float(state.codec, state.pcm, 960, dst, (int)cap);
            state.used = 0;
        }
    }
    return size > 0 ? (uint32_t)size : 0;
}
