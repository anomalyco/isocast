#include <AudioToolbox/AudioToolbox.h>
#include <math.h>
#include <string.h>

typedef struct {
    AudioConverterRef codec;
    float stereo[1920];
    unsigned used;
    bool handed;
} OpusMix;
static _Thread_local OpusMix state;

void iso_opus_close(void) {
    if (state.codec) AudioConverterDispose(state.codec);
    memset(&state, 0, sizeof state);
}

static OSStatus input(AudioConverterRef ref, UInt32 *packets, AudioBufferList *data,
                      AudioStreamPacketDescription **desc, void *ctx) {
    (void)ref; (void)desc; (void)ctx;
    if (state.handed) { *packets = 0; return 0; }
    state.handed = true;
    *packets = 960;
    data->mNumberBuffers = 1;
    data->mBuffers[0] = (AudioBuffer){2, sizeof state.stereo, state.stereo};
    return 0;
}

// Push one planar graph block. The sender timestamps a packet by its
// first sample, compensating for the codec's lookahead at the receiver.
uint32_t iso_opus(const float *src, size_t n, uint8_t *bytes, size_t cap) {
    if (!src || !bytes || n != 256 || cap < 1276) return 0;
    if (!state.codec) {
        AudioStreamBasicDescription pcm = {48000, kAudioFormatLinearPCM,
            kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked, 8, 1, 8, 2, 32, 0};
        AudioStreamBasicDescription opus = {48000, kAudioFormatOpus, 0, 0, 960, 0, 2, 0, 0};
        if (AudioConverterNew(&pcm, &opus, &state.codec)) return 0;
        UInt32 rate = 96000;
        AudioConverterSetProperty(state.codec, kAudioConverterEncodeBitRate, sizeof rate, &rate);
    }
    uint32_t size = 0;
    UInt32 out_cap = cap > 65536 ? 65536u : (UInt32)cap;
    for (unsigned i = 0; i < 128; ++i) {
        float l = src[i], r = src[128+i];
        state.stereo[state.used++] = isfinite(l) ? l : 0.0f;
        state.stereo[state.used++] = isfinite(r) ? r : 0.0f;
        if (state.used < 1920) continue;
        state.used = 0;
        state.handed = false;
        AudioBufferList out = {1, {{2, out_cap, bytes}}};
        AudioStreamPacketDescription packet = {0};
        UInt32 count = 1;
        if (AudioConverterFillComplexBuffer(state.codec, input, NULL, &count, &out, &packet) == 0 && count)
            size = out.mBuffers[0].mDataByteSize;
    }
    return size;
}
