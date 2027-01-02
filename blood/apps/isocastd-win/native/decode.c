// Synchronous Media Foundation transforms on private publisher threads.
// Only immutable NV12 textures cross from a decoder to the media worker.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <opus/opus.h>
#include <math.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include "../../../pkg/frame/dxgi/include/blood_dxgi.h"

extern uint64_t blood_wasapi_now(void);
typedef struct IsoAacDec IsoAacDec;
typedef void (*IsoPcmSink)(void *, int64_t, const float *, size_t, int64_t, int64_t, uint64_t);
extern bool iso_aac_dec_available(void);
extern IsoAacDec *iso_aac_dec_new(void);
extern void iso_aac_dec_reset(IsoAacDec *);
extern void iso_aac_dec_free(IsoAacDec *);
extern void iso_aac_dec_push(IsoAacDec *, const uint8_t *, size_t, int64_t, int64_t, int64_t, int64_t, uint64_t, IsoPcmSink, void *);

typedef struct {
    bool com, mf;
    IMFActivate *activation;
    IMFTransform *mft;
    DWORD input, output;
    MFT_OUTPUT_STREAM_INFO stream;
    UINT width, rows, pitch, x, y;
    ID3D11Device *device;
    OpusDecoder *opus;
} Backend;

static void close_opus(Backend *b) {
    if (b->opus) {
        opus_decoder_destroy(b->opus);
        b->opus = NULL;
    }
}

static const GUID *subtype(unsigned kind) {
    return kind == 1 ? &MFVideoFormat_H264 : &MFVideoFormat_HEVC;
}

static UINT32 enumerate(unsigned kind, IMFActivate ***items) {
    MFT_REGISTER_TYPE_INFO input = {MFMediaType_Video, *subtype(kind)};
    MFT_REGISTER_TYPE_INFO output = {MFMediaType_Video, MFVideoFormat_NV12};
    UINT32 n = 0;
    *items = NULL;
    if (FAILED(MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                         &input, &output, items, &n))) return 0;
    return n;
}

static void release_list(IMFActivate **items, UINT32 n) {
    for (UINT32 i = 0; i < n; ++i) IMFActivate_Release(items[i]);
    CoTaskMemFree(items);
}

static unsigned open_backend(Backend *b) {
    b->com = SUCCEEDED(CoInitializeEx(NULL, COINIT_MULTITHREADED));
    if (!b->com) return 0;
    b->mf = SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL));
    if (!b->mf) return 0;
    unsigned mask = 0;
    for (unsigned kind = 1; kind <= 2; ++kind) {
        IMFActivate **items;
        UINT32 n = enumerate(kind, &items);
        if (n) mask |= 1u << kind;
        release_list(items, n);
    }
    mask |= 1u << 8; // bundled static libopus
    if (iso_aac_dec_available()) mask |= 1u << 3;
    mask |= 1u << 11; // 48 kHz stereo s16le PCM (e.g. G.711 decoded in Blood)
    return mask;
}

static void close_backend(Backend *b) {
    close_opus(b);
    if (b->device) blood_dxgi_release();
    if (b->mf) MFShutdown();
    if (b->com) CoUninitialize();
}

enum {
    TICKS = 141120000, BANK = 19740, STREAMS = 8, DEPTH = 8, QUEUE = 128,
    SAMPLES = 48000 * 3, MAX_AU = 4194304, MAX_OPUS = 4096, OPUS_MAX_FRAME = 5760, MAX_PCM = 65536,
};

typedef struct { float l, r; int64_t stamp, arrived_lo, arrived_hi; } Pair;

typedef struct {
    uint8_t *data;
    size_t len;
    int64_t pts, arrived, rx_lo, rx_hi;
    unsigned kind;
} Unit;

typedef struct {
    uint32_t w, h;
    int64_t pts;
    ID3D11Texture2D *texture;
} Frame;

typedef struct {
    SRWLOCK lock;
    CONDITION_VARIABLE wake;
    bool enabled, running, pcm_arrived_valid;
    uint64_t generation, received, decoded, decoded_audio;
    int64_t origin, pcm_arrived_lo, pcm_arrived_hi;
    unsigned ready, head, count, cursor;
    size_t bytes;
    Unit queue[QUEUE];
    Frame frames[DEPTH], shown;
    Pair *sound; // guarded by lock, lazily allocated
} Channel;

#define CHANNEL_INIT { .lock = SRWLOCK_INIT, .wake = CONDITION_VARIABLE_INIT }
static Channel channels[STREAMS] = {
    CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT,
    CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT,
};
static void lock(Channel *c) { AcquireSRWLockExclusive(&c->lock); }
static void unlock(Channel *c) { ReleaseSRWLockExclusive(&c->lock); }
static void wait_input(Channel *c) { SleepConditionVariableSRW(&c->wake, &c->lock, INFINITE, 0); }
static void wake(Channel *c) { WakeConditionVariable(&c->wake); }

// Only the serial worker touches the codec, timestamps and parameter sets.
typedef struct { uint8_t *p; size_t n; } Set;
typedef struct {
    Set sets[3];
    int64_t base, source, abase, audio_next, prev_audio_lo, prev_audio_hi;
    uint32_t asource;
    unsigned kind, width, height;
    bool started, has_prev_audio;
    Backend backend;
    IsoAacDec *aac;
} Video;

static bool dimensions(unsigned w, unsigned h) {
    return w >= 16 && h >= 16 && w <= 4096 && h <= 4096 && !((w | h) & 1);
}

// Bound the coded size before opening a decoder. Read only the prefix of
// the SPS needed for an 8-bit 4:2:0 surface; the codec validates the rest.
typedef struct {
    const uint8_t *p, *end;
    unsigned zeros, byte, left;
    bool bad;
} Bits;

static unsigned bits(Bits *b, unsigned n) {
    unsigned v = 0;
    while (n--) {
        if (!b->left) {
            if (b->p < b->end && b->zeros >= 2 && *b->p == 3) {
                ++b->p;
                b->zeros = 0;
            }
            if (b->p == b->end) { b->bad = true; return 0; }
            b->byte = *b->p++;
            b->zeros = b->byte ? 0 : b->zeros + 1;
            b->left = 8;
        }
        v = (v << 1) | ((b->byte >> --b->left) & 1);
    }
    return v;
}

static unsigned ue(Bits *b) {
    unsigned z = 0;
    while (!bits(b, 1)) {
        if (b->bad || ++z > 23) { b->bad = true; return 0; }
    }
    return (1u << z) - 1 + bits(b, z);
}

static bool crop(Bits *b, unsigned w, unsigned h, unsigned fields, Video *v) {
    if (!dimensions(w, h)) return false;
    if (bits(b, 1)) {
        unsigned x = ue(b);
        x += ue(b);
        unsigned y = ue(b);
        y += ue(b);
        if (x * 2 >= w || y * 2 * fields >= h) return false;
        w -= x * 2;
        h -= y * 2 * fields;
    }
    if (b->bad || !dimensions(w, h)) return false;
    v->width = w;
    v->height = h;
    return true;
}

static bool avc_size(Video *v, Set s) {
    Bits b = {.p = s.p + 1, .end = s.p + s.n};
    unsigned profile = bits(&b, 8);
    bits(&b, 16);
    if (ue(&b) > 31) return false;
    if (profile == 100 || profile == 110 || profile == 122 || profile == 244) {
        if (ue(&b) != 1 || ue(&b) || ue(&b)) return false;
        bits(&b, 1);
        if (bits(&b, 1)) for (unsigned i = 0; i < 8; ++i) {
            if (!bits(&b, 1)) continue;
            int scale = 8;
            for (unsigned j = 0; scale && j < (i < 6 ? 16u : 64u); ++j) {
                int code = (int)ue(&b);
                if (code > 256) return false;
                scale = (scale + (code & 1 ? (code + 1) / 2 : -code / 2) + 256) % 256;
            }
        }
    } else if (profile != 66 && profile != 77 && profile != 88) return false;
    if (ue(&b) > 12) return false;
    unsigned poc = ue(&b);
    if (poc == 0) {
        if (ue(&b) > 12) return false;
    } else if (poc == 1) {
        bits(&b, 1);
        ue(&b);
        ue(&b);
        unsigned count = ue(&b);
        if (count > 255) return false;
        while (count--) ue(&b);
    } else if (poc != 2) return false;
    if (ue(&b) > 16) return false;
    bits(&b, 1);
    unsigned w = (ue(&b) + 1) * 16;
    unsigned h = (ue(&b) + 1) * 16;
    unsigned fields = 2 - bits(&b, 1);
    if (fields == 2) bits(&b, 1);
    bits(&b, 1);
    return crop(&b, w, h * fields, fields, v);
}

static bool hevc_size(Video *v, Set s) {
    Bits b = {.p = s.p + 2, .end = s.p + s.n};
    bits(&b, 4);
    unsigned sub = bits(&b, 3);
    if (sub > 6) return false;
    bits(&b, 1);
    bits(&b, 96); // general profile_tier_level
    unsigned flags[6];
    for (unsigned i = 0; i < sub; ++i) flags[i] = bits(&b, 2);
    if (sub) bits(&b, 2 * (8 - sub));
    for (unsigned i = 0; i < sub; ++i) {
        if (flags[i] & 2) bits(&b, 88);
        if (flags[i] & 1) bits(&b, 8);
    }
    if (ue(&b) > 15 || ue(&b) != 1) return false;
    unsigned w = ue(&b);
    unsigned h = ue(&b);
    return crop(&b, w, h, 1, v) && ue(&b) <= 2 && ue(&b) <= 2 && !b.bad;
}

static void release_frame(Frame f) {
    if (f.texture) ID3D11Texture2D_Release(f.texture);
}

static Frame retain_frame(Frame f) {
    if (f.texture) ID3D11Texture2D_AddRef(f.texture);
    return f;
}

static SRWLOCK leases = SRWLOCK_INIT;
static uint64_t bound[STREAMS];
static _Thread_local bool consumer;

static bool bind_frame(Frame f, uint64_t token) {
    AcquireSRWLockExclusive(&leases);
    bool ok = !blood_dxgi_bind_external(token, f.texture);
    if (ok) {
        unsigned slot = (uint16_t)(token >> 32);
        bound[slot] = token;
        consumer = true;
    }
    ReleaseSRWLockExclusive(&leases);
    return ok;
}

// Core unbinds after rendering. Rebuilding its source list restarts token
// generations at 1. Release the bank pin only once all leases have retired.
static void retire_idle_bank(bool wait) {
    if (wait) AcquireSRWLockExclusive(&leases);
    else if (!TryAcquireSRWLockExclusive(&leases)) return;
    bool owned = false;
    for (unsigned i = 0; i < STREAMS; ++i) {
        if (!bound[i]) continue;
        owned = true;
        ID3D11Texture2D *tex = blood_dxgi_copy_texture(bound[i]);
        if (tex) {
            ID3D11Texture2D_Release(tex);
            ReleaseSRWLockExclusive(&leases);
            return;
        }
    }
    if (owned) {
        blood_dxgi_free_bank(BANK);
        memset(bound, 0, sizeof bound);
    }
    ReleaseSRWLockExclusive(&leases);
}

static void publish(Channel *c, uint64_t epoch, Frame frame) {
    lock(c);
    if (c->enabled && c->generation == epoch) {
        unsigned k = c->cursor++ % DEPTH;
        Frame old = c->frames[k];
        c->frames[k] = frame;
        ++c->decoded;
        frame = old;
    }
    unlock(c);
    release_frame(frame);
}

// The frame selected for display can outlive its ring position. Bind only
// a short-lived registry lease. Cover can run concurrently with the bind.
static uint64_t acquire(Channel *c, int64_t due, uint64_t token) {
    if (due <= 0) return 0;
    lock(c);
    uint64_t epoch = c->generation;
    Frame pick = {0}, old = {0};
    if (c->shown.w && c->shown.pts <= due && due - c->shown.pts < TICKS / 2) pick = c->shown;
    for (unsigned i = 0; i < DEPTH; ++i) {
        Frame f = c->frames[i];
        if (f.w && f.pts > pick.pts && f.pts <= due && due - f.pts < TICKS / 2) pick = f;
    }
    if (pick.pts != c->shown.pts) {
        old = c->shown;
        c->shown = retain_frame(pick);
    }
    Frame lease = retain_frame(pick);
    unlock(c);
    release_frame(old);
    if (!lease.w) return 0;
    bool bound = bind_frame(lease, token);
    release_frame(lease);
    if (!bound) return 0;
    lock(c);
    bool current = c->enabled && c->generation == epoch;
    unlock(c);
    if (!current) {
        blood_dxgi_unbind(token);
        retire_idle_bank(true);
        return 0;
    }
    return ((uint64_t)pick.w << 32) | pick.h;
}

static int64_t presentation(Video *v, Unit u, bool is_srt) {
    if (u.pts < 0 || u.pts >= INT64_C(8589934592)) return u.arrived;
    int64_t at = v->base + (u.pts - v->source) * 1568;
    if (is_srt) {
        // SRT keeps one shared A/V anchor while srt_io holds compressed video
        // (up to 500 ms) when a PES batches multiple ADTS frames.
        if (u.kind == 3) {
            if (!v->base || at < u.arrived || at > u.arrived + ((int64_t)TICKS * 3) / 5) {
                v->source = u.pts;
                v->base = at = u.arrived + ((int64_t)TICKS * 2) / 25; // +80 ms
            }
            return at;
        }
        if (!v->base || at < u.arrived - TICKS / 2 || at > u.arrived + TICKS / 6) {
            v->source = u.pts;
            v->base = at = u.arrived + TICKS / 20;
        }
        return at;
    }
    if (!v->base || at < u.arrived - TICKS / 2 || at > u.arrived + TICKS / 12) {
        v->source = u.pts;
        v->base = at = u.arrived + TICKS / 20;
    }
    return at;
}

static void close_codec(Video *v) {
    Backend *b = &v->backend;
    if (b->mft) {
        IMFTransform_ProcessMessage(b->mft, MFT_MESSAGE_COMMAND_FLUSH, 0);
        IMFTransform_ProcessMessage(b->mft, MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        IMFTransform_Release(b->mft);
        b->mft = NULL;
        IMFActivate_ShutdownObject(b->activation);
        IMFActivate_Release(b->activation);
        b->activation = NULL;
    }
    v->started = false;
}

static bool output_type(Backend *b, IMFMediaType *mt) {
    GUID format;
    UINT64 size;
    if (FAILED(IMFMediaType_GetGUID(mt, &MF_MT_SUBTYPE, &format)) ||
        !IsEqualGUID(&format, &MFVideoFormat_NV12) ||
        FAILED(IMFMediaType_GetUINT64(mt, &MF_MT_FRAME_SIZE, &size))) return false;
    UINT w = (UINT)(size >> 32), h = (UINT)size;
    if (!dimensions(w, h)) return false;
    UINT32 pitch = w;
    if (FAILED(IMFMediaType_GetUINT32(mt, &MF_MT_DEFAULT_STRIDE, &pitch))) pitch = w;
    if (pitch < w || pitch > 16384) return false;
    UINT x = 0, y = 0;
    MFVideoArea area;
    UINT32 len;
    if (SUCCEEDED(IMFMediaType_GetBlob(mt, &MF_MT_MINIMUM_DISPLAY_APERTURE, (BYTE *)&area, sizeof area, &len)) ||
        SUCCEEDED(IMFMediaType_GetBlob(mt, &MF_MT_GEOMETRIC_APERTURE, (BYTE *)&area, sizeof area, &len))) {
        if (len != sizeof area || area.OffsetX.value < 0 || area.OffsetY.value < 0 ||
            area.OffsetX.fract || area.OffsetY.fract || !dimensions(area.Area.cx, area.Area.cy)) return false;
        x = (UINT)area.OffsetX.value;
        y = (UINT)area.OffsetY.value;
        if (((x | y) & 1) || x + area.Area.cx > w || y + area.Area.cy > h) return false;
    }
    if (FAILED(IMFTransform_SetOutputType(b->mft, b->output, mt, 0)) ||
        FAILED(IMFTransform_GetOutputStreamInfo(b->mft, b->output, &b->stream))) return false;
    b->width = w;
    b->rows = h;
    b->pitch = pitch;
    b->x = x;
    b->y = y;
    return true;
}

static bool select_output(Backend *b) {
    for (unsigned i = 0; i < 64; ++i) {
        IMFMediaType *mt = NULL;
        if (FAILED(IMFTransform_GetOutputAvailableType(b->mft, b->output, i, &mt))) break;
        bool ok = output_type(b, mt);
        IMFMediaType_Release(mt);
        if (ok) return true;
    }
    return false;
}

static bool configure(Video *v, IMFActivate *a) {
    Backend *b = &v->backend;
    if (FAILED(IMFActivate_ActivateObject(a, &IID_IMFTransform, (void **)&b->mft))) return false;
    IMFActivate_AddRef(a);
    b->activation = a;
    // The default software decoder can buffer more than our half-second
    // freshness window. Request low latency before negotiating media types.
    IMFAttributes *attrs = NULL;
    if (SUCCEEDED(IMFTransform_GetAttributes(b->mft, &attrs))) {
        IMFAttributes_SetUINT32(attrs, &MF_LOW_LATENCY, TRUE);
        IMFAttributes_Release(attrs);
    }
    b->input = b->output = 0;
    HRESULT ids = IMFTransform_GetStreamIDs(b->mft, 1, &b->input, 1, &b->output);
    if (FAILED(ids) && ids != E_NOTIMPL) return false;
    IMFMediaType *mt = NULL;
    if (FAILED(MFCreateMediaType(&mt))) return false;
    bool ok = SUCCEEDED(IMFMediaType_SetGUID(mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)) &&
              SUCCEEDED(IMFMediaType_SetGUID(mt, &MF_MT_SUBTYPE, subtype(v->kind))) &&
              SUCCEEDED(IMFMediaType_SetUINT64(mt, &MF_MT_FRAME_SIZE, ((UINT64)v->width << 32) | v->height)) &&
              SUCCEEDED(IMFTransform_SetInputType(b->mft, b->input, mt, 0));
    IMFMediaType_Release(mt);
    return ok && select_output(b) &&
           SUCCEEDED(IMFTransform_ProcessMessage(b->mft, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)) &&
           SUCCEEDED(IMFTransform_ProcessMessage(b->mft, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0));
}

static bool open_codec(Video *v) {
    IMFActivate **list;
    UINT32 n = enumerate(v->kind, &list);
    for (UINT32 i = 0; i < n; ++i) {
        if (configure(v, list[i])) break;
        close_codec(v);
    }
    release_list(list, n);
    return v->backend.mft != NULL;
}

// All transforms here produce system-memory NV12. The chroma plane starts
// after the coded rows, even when the visible picture is cropped to 1080.
static bool upload(Channel *c, Video *v, IMFSample *sample, int64_t at, uint64_t epoch) {
    Backend *b = &v->backend;
    UINT w = v->width, h = v->height;
    if (w + b->x > b->width || h + b->y > b->rows) return false;
    if (!b->device) {
        ID3D11DeviceContext *context;
        if (blood_dxgi_acquire(0, &b->device, &context)) return false;
    }
    IMFMediaBuffer *buf = NULL;
    if (FAILED(IMFSample_ConvertToContiguousBuffer(sample, &buf))) return false;
    BYTE *data = NULL;
    DWORD len;
    BYTE *pixels = NULL;
    if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &data, NULL, &len))) {
        UINT pitch = b->pitch;
        if (len == b->width * b->rows * 3 / 2) pitch = b->width;
        if (data && len >= pitch * b->rows * 3 / 2) pixels = malloc((size_t)w * h * 3 / 2);
        if (pixels) {
            for (UINT y = 0; y < h; ++y)
                memcpy(pixels + y*w, data + (y+b->y)*pitch + b->x, w);
            for (UINT y = 0; y < h/2; ++y)
                memcpy(pixels + (h+y)*w, data + (b->rows + y + b->y/2)*pitch + b->x, w);
        }
        IMFMediaBuffer_Unlock(buf);
    }
    IMFMediaBuffer_Release(buf);
    if (!pixels) return false;
    D3D11_TEXTURE2D_DESC desc = {w, h, 1, 1, DXGI_FORMAT_NV12, {1, 0},
        D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET, 0, 0};
    D3D11_SUBRESOURCE_DATA init = {pixels, w, 0};
    ID3D11Texture2D *texture = NULL;
    HRESULT hr = ID3D11Device_CreateTexture2D(b->device, &desc, &init, &texture);
    free(pixels);
    if (FAILED(hr) || !texture) return false;
    LONGLONG time;
    if (SUCCEEDED(IMFSample_GetSampleTime(sample, &time)) && time > 0 &&
        time / 10000000 < INT64_MAX / TICKS - 1)
        at = time / 10000000 * TICKS + (time % 10000000 * TICKS + 5000000) / 10000000;
    publish(c, epoch, (Frame){w, h, at, texture});
    return true;
}

static IMFSample *memory_sample(DWORD len, DWORD align, const BYTE *data) {
    if (!len || len > 67108864 || align > 65536) return NULL;
    IMFSample *sample = NULL;
    IMFMediaBuffer *buffer = NULL;
    if (FAILED(MFCreateSample(&sample))) return NULL;
    HRESULT hr = align > 1 ? MFCreateAlignedMemoryBuffer(len, align - 1, &buffer)
                           : MFCreateMemoryBuffer(len, &buffer);
    if (SUCCEEDED(hr)) {
        if (data) {
            BYTE *dst;
            hr = IMFMediaBuffer_Lock(buffer, &dst, NULL, NULL);
            if (SUCCEEDED(hr)) {
                memcpy(dst, data, len);
                IMFMediaBuffer_Unlock(buffer);
                hr = IMFMediaBuffer_SetCurrentLength(buffer, len);
            }
        }
        if (SUCCEEDED(hr)) hr = IMFSample_AddBuffer(sample, buffer);
        IMFMediaBuffer_Release(buffer);
    }
    if (FAILED(hr)) { IMFSample_Release(sample); return NULL; }
    return sample;
}

static bool drain(Channel *c, Video *v, int64_t at, uint64_t epoch) {
    Backend *b = &v->backend;
    for (unsigned i = 0; i < 32; ++i) {
        IMFSample *owned = NULL;
        if (!(b->stream.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
            owned = memory_sample(b->stream.cbSize, b->stream.cbAlignment, NULL);
            if (!owned) return false;
        }
        MFT_OUTPUT_DATA_BUFFER out = {0};
        out.dwStreamID = b->output;
        out.pSample = owned;
        DWORD status = 0;
        HRESULT hr = IMFTransform_ProcessOutput(b->mft, 0, 1, &out, &status);
        if (out.pEvents) IMFCollection_Release(out.pEvents);
        bool ok = SUCCEEDED(hr) && out.pSample && upload(c, v, out.pSample, at, epoch);
        if (out.pSample && out.pSample != owned) IMFSample_Release(out.pSample);
        if (owned) IMFSample_Release(owned);
        if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return true;
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) ok = select_output(b);
        if (!ok) return false;
    }
    return false;
}

static bool submit(Channel *c, Video *v, const uint8_t *data, size_t n,
                   int64_t at, uint64_t epoch, bool key) {
    Backend *b = &v->backend;
    if (!b->mft && (!key || !open_codec(v))) return false;
    IMFSample *sample = memory_sample((DWORD)n, 16, data);
    if (!sample) return false;
    int64_t time = at / TICKS * 10000000 + (at % TICKS * 10000000 + TICKS / 2) / TICKS;
    HRESULT hr = IMFSample_SetSampleTime(sample, time);
    if (SUCCEEDED(hr) && key) hr = IMFSample_SetUINT32(sample, &MFSampleExtension_CleanPoint, TRUE);
    if (SUCCEEDED(hr)) {
        hr = IMFTransform_ProcessInput(b->mft, b->input, sample, 0);
        if (hr == MF_E_NOTACCEPTING && drain(c, v, at, epoch))
            hr = IMFTransform_ProcessInput(b->mft, b->input, sample, 0);
    }
    IMFSample_Release(sample);
    return SUCCEEDED(hr) && drain(c, v, at, epoch);
}

static void reset_video(Video *v) {
    close_codec(v);
    for (unsigned i = 0; i < 3; ++i) {
        free(v->sets[i].p);
        v->sets[i] = (Set){0};
    }
    v->kind = 0;
}

static size_t prefix(const uint8_t *p, size_t n, size_t i) {
    for (; i + 3 <= n; ++i) if (!p[i] && !p[i+1] && p[i+2] == 1) return i;
    return n;
}

// Compact only slices into the AU copy. A parameter change closes the
// reference chain; start the new decoder with one complete Annex-B key AU.
static float clean_sample(float x) {
    return (x == x && x >= -16.0f && x <= 16.0f) ? x : 0.0f;
}

// Opus RTP uses an independent 48 kHz 32-bit clock (2940 media ticks/sample).
static void decode_opus(Channel *c, Video *v, Unit u, uint64_t epoch) {
    Backend *b = &v->backend;
    if (u.len > MAX_OPUS) return;
    if (!b->opus) {
        int err = OPUS_OK;
        b->opus = opus_decoder_create(48000, 2, &err);
        if (!b->opus || err != OPUS_OK) {
            if (b->opus) { opus_decoder_destroy(b->opus); b->opus = NULL; }
            return;
        }
    }
    float pcm[OPUS_MAX_FRAME * 2];
    int frames = opus_decode_float(b->opus, u.data, (int)u.len, pcm, OPUS_MAX_FRAME, 0);
    if (frames <= 0 || frames > OPUS_MAX_FRAME) return;
    int64_t at = u.arrived + TICKS / 20;
    if (u.pts >= 0 && u.pts <= INT64_C(0xffffffff)) {
        uint32_t ts = (uint32_t)u.pts;
        int32_t delta = (int32_t)(ts - v->asource);
        int64_t cand = v->abase + (int64_t)delta * 2940;
        if (!v->abase || cand < u.arrived - TICKS / 2 || cand > u.arrived + TICKS / 12) {
            v->asource = ts;
            v->abase = cand = u.arrived + TICKS / 20;
        }
        at = cand;
    }
    int64_t a_lo, a_hi;
    if (u.rx_lo <= 0 || u.rx_hi < u.rx_lo ||
        (v->has_prev_audio && (v->prev_audio_lo <= 0 || v->prev_audio_hi < v->prev_audio_lo))) {
        a_lo = -1;
        a_hi = -1;
    } else {
        a_lo = v->has_prev_audio && v->prev_audio_lo < u.rx_lo ? v->prev_audio_lo : u.rx_lo;
        a_hi = v->has_prev_audio && v->prev_audio_hi > u.rx_hi ? v->prev_audio_hi : u.rx_hi;
    }
    v->prev_audio_lo = u.rx_lo;
    v->prev_audio_hi = u.rx_hi;
    v->has_prev_audio = true;
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t pos = (at - c->origin) / 2940;
            for (int j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    c->sound[pos % SAMPLES] = (Pair){
                        clean_sample(pcm[2 * j]),
                        clean_sample(pcm[2 * j + 1]),
                        pos + 1, a_lo, a_hi
                    };
                }
            }
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

static uint64_t load_u64_be(const uint8_t *p) {
    uint64_t v = 0;
    for (unsigned k = 0; k < 8; ++k) v = (v << 8) | (uint64_t)p[k];
    return v;
}

static void audio_arrival_span(Video *v, int64_t rx_lo, int64_t rx_hi, int64_t *lo, int64_t *hi) {
    if (rx_lo <= 0 || rx_hi < rx_lo ||
        (v->has_prev_audio && (v->prev_audio_lo <= 0 || v->prev_audio_hi < v->prev_audio_lo))) {
        *lo = -1;
        *hi = -1;
    } else {
        *lo = v->has_prev_audio && v->prev_audio_lo < rx_lo ? v->prev_audio_lo : rx_lo;
        *hi = v->has_prev_audio && v->prev_audio_hi > rx_hi ? v->prev_audio_hi : rx_hi;
    }
    v->prev_audio_lo = rx_lo;
    v->prev_audio_hi = rx_hi;
    v->has_prev_audio = true;
}

typedef struct { Channel *c; int64_t *next_pos; } PcmCtx;

static void publish_pcm_f32(void *raw_ctx, int64_t sample_at, const float *lr,
                            size_t frames, int64_t a_lo, int64_t a_hi, uint64_t epoch) {
    if (!frames) return;
    PcmCtx *ctx = raw_ctx;
    Channel *c = ctx->c;
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t target = (sample_at - c->origin) / 2940;
            // Absorb <= 5 ms timestamp quantization (e.g. RTMP 1 ms FLV ticks).
            int64_t pos = (*ctx->next_pos >= 0 && llabs(target - *ctx->next_pos) <= 240) ? *ctx->next_pos : target;
            for (size_t j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    float l = lr[2u * j], r = lr[2u * j + 1u];
                    c->sound[pos % SAMPLES] = (Pair){isfinite(l) ? l : 0.0f, isfinite(r) ? r : 0.0f, pos + 1, a_lo, a_hi};
                }
            }
            *ctx->next_pos = pos;
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

static void publish_pcm_s16(Channel *c, int64_t *next_pos, int64_t at,
                            const uint8_t *data, size_t n, int64_t a_lo, int64_t a_hi, uint64_t epoch) {
    if (n < 4u || n > MAX_PCM || (n & 3u) != 0u) return;
    size_t frames = n / 4u;
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t target = (at - c->origin) / 2940;
            int64_t pos = (*next_pos >= 0 && llabs(target - *next_pos) <= 240) ? *next_pos : target;
            for (size_t j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    int16_t sl = (int16_t)((uint16_t)data[4u * j] | ((uint16_t)data[4u * j + 1u] << 8));
                    int16_t sr = (int16_t)((uint16_t)data[4u * j + 2u] | ((uint16_t)data[4u * j + 3u] << 8));
                    c->sound[pos % SAMPLES] = (Pair){(float)sl / 32768.0f, (float)sr / 32768.0f, pos + 1, a_lo, a_hi};
                }
            }
            *next_pos = pos;
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

void iso_decode_pcm(uint32_t stream, int64_t pos, float *dst, size_t n) {
    if (stream >= STREAMS || n != 256 || !dst) return;
    Channel *c = &channels[stream];
    lock(c);
    bool valid = false, missing = false;
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    if (c->enabled && c->sound) {
        for (int j = 0; j < 128; ++j, ++pos) {
            if (pos >= 0) {
                Pair f = c->sound[pos % SAMPLES];
                if (f.stamp == pos + 1) {
                    dst[j] = f.l; dst[j + 128] = f.r;
                    if (f.arrived_lo <= 0 || f.arrived_hi < f.arrived_lo) {
                        missing = true;
                    } else {
                        if (f.arrived_lo < lo) lo = f.arrived_lo;
                        if (f.arrived_hi > hi) hi = f.arrived_hi;
                    }
                    valid = true;
                }
            }
        }
    }
    bool ok = valid && !missing;
    c->pcm_arrived_valid = ok;
    c->pcm_arrived_lo = ok ? lo : 0;
    c->pcm_arrived_hi = ok ? hi : 0;
    unlock(c);
}

int64_t iso_decode_pcm_arrived(uint32_t stream, uint8_t *out, size_t n) {
    if (stream >= STREAMS || !out || n < 16) return -1;
    Channel *c = &channels[stream];
    lock(c);
    bool valid = c->enabled && c->pcm_arrived_valid;
    uint64_t lo = (uint64_t)c->pcm_arrived_lo, hi = (uint64_t)c->pcm_arrived_hi;
    unlock(c);
    if (!valid) return 0;
    for (unsigned k = 0; k < 8; ++k) {
        out[7 - k] = (uint8_t)(lo >> (k * 8));
        out[15 - k] = (uint8_t)(hi >> (k * 8));
    }
    return 1;
}

static void decode_unit(Channel *c, Video *v, Unit u, uint64_t epoch) {
    if (u.kind == 8) { decode_opus(c, v, u, epoch); return; }
    int64_t at = presentation(v, u, c == &channels[0]);
    if (u.kind == 3) {
        PcmCtx pctx = { c, &v->audio_next };
        if (!v->aac) v->aac = iso_aac_dec_new();
        iso_aac_dec_push(v->aac, u.data, u.len, at, u.arrived, u.rx_lo, u.rx_hi, epoch, publish_pcm_f32, &pctx);
        return;
    }
    if (u.kind == 11) {
        int64_t a_lo, a_hi;
        audio_arrival_span(v, u.rx_lo, u.rx_hi, &a_lo, &a_hi);
        publish_pcm_s16(c, &v->audio_next, at, u.data, u.len, a_lo, a_hi, epoch);
        return;
    }
    if (v->kind != u.kind) {
        reset_video(v);
        v->kind = u.kind;
    }
    bool hevc = u.kind == 2;
    unsigned count = hevc ? 3 : 2;
    uint8_t *p = u.data;
    size_t used = 0;
    bool key = false;
    for (size_t start = prefix(p, u.len, 0); start < u.len;) {
        size_t pos = start + 3;
        start = prefix(p, u.len, pos);
        size_t end = start;
        while (end > pos && !p[end-1]) --end;
        if (end == pos) continue;
        size_t size = end - pos;
        if (p[pos] & 128) return;
        if (size <= (hevc ? 2u : 1u)) continue;
        if (hevc && !(p[pos+1] & 7)) return;
        unsigned type = hevc ? (p[pos] >> 1) & 63 : p[pos] & 31;
        unsigned set = type - (hevc ? 32 : 7);
        if (set < count) {
            if (used || size > 65535) return;
            Set *s = &v->sets[set];
            if (s->n == size && !memcmp(s->p, p + pos, size)) continue;
            close_codec(v);
            free(s->p);
            *s = (Set){0};
            s->p = malloc(size);
            if (!s->p) return;
            memcpy(s->p, p + pos, size);
            s->n = size;
            continue;
        }
        if (hevc ? type >= 32 : !type || type > 5) continue;
        bool intra = hevc ? type >= 16 && type <= 21 : type == 5;
        if (used && key != intra) return;
        key = intra;
        memmove(p + used, p + pos - 3, size + 3);
        used += size + 3;
    }
    if (!used || (!v->started && !key)) return;
    uint8_t *first = NULL;
    if (!v->started) {
        size_t total = used;
        for (unsigned i = 0; i < count; ++i) {
            if (!v->sets[i].n) return;
            total += 4 + v->sets[i].n;
        }
        if (!(hevc ? hevc_size(v, v->sets[1]) : avc_size(v, v->sets[0]))) return;
        first = malloc(total);
        if (!first) return;
        uint8_t *q = first;
        for (unsigned i = 0; i < count; ++i) {
            memcpy(q, "\0\0\0\1", 4);
            memcpy(q + 4, v->sets[i].p, v->sets[i].n);
            q += 4 + v->sets[i].n;
        }
        memcpy(q, p, used);
        p = first;
        used = total;
    }
    if (submit(c, v, p, used, at, epoch, key)) v->started = true;
    else close_codec(v);
    free(first);
}

// Only a worker opens/probes codecs. A disarm wakes an idle worker to
// destroy its resources. A simultaneous rearm reuses that worker.
static DWORD WINAPI worker(void *arg) {
    Channel *c = arg;
    for (;;) {
        Video v = { .audio_next = -1 };
        uint64_t active = 0;
        unsigned ready = open_backend(&v.backend);
        lock(c);
        c->ready = ready;
        while (c->enabled) {
            if (active != c->generation) {
                active = c->generation;
                unlock(c);
                reset_video(&v);
                close_opus(&v.backend);
                iso_aac_dec_reset(v.aac);
                v.audio_next = -1;
                v.base = 0;
                v.abase = 0;
                v.asource = 0;
                v.prev_audio_lo = 0;
                v.prev_audio_hi = 0;
                v.has_prev_audio = false;
                retire_idle_bank(true);
                lock(c);
                continue;
            }
            if (!c->count) { wait_input(c); continue; }
            Unit u = c->queue[c->head];
            c->head = (c->head + 1) % QUEUE;
            --c->count;
            c->bytes -= u.len;
            unlock(c);
            decode_unit(c, &v, u, active);
            free(u.data);
            lock(c);
        }
        c->ready = 0;
        unlock(c);
        reset_video(&v);
        iso_aac_dec_free(v.aac);
        v.aac = NULL;
        retire_idle_bank(true);
        close_backend(&v.backend);
        lock(c);
        if (!c->enabled) {
            c->running = false;
            unlock(c);
            return 0;
        }
        unlock(c);
    }
}

static bool launch(Channel *c) {
    HANDLE thread = CreateThread(NULL, 0, worker, c, 0, NULL);
    if (!thread) return false;
    CloseHandle(thread);
    return true;
}

static void fence(Channel *c, unsigned op, int64_t stamp, uint64_t token) {
    Frame retired[DEPTH + 1];
    uint8_t *pending[QUEUE];
    lock(c);
    if (op != 0) {
        if (!token || token < c->received) { unlock(c); return; }
        c->received = token;
    }
    ++c->generation;
    if (op == 7) { c->origin = stamp; c->enabled = true; }
    if (op == 5) c->enabled = false;
    unsigned n = c->count;
    for (unsigned i = 0; i < n; ++i) pending[i] = c->queue[(c->head + i) % QUEUE].data;
    c->count = c->head = c->bytes = 0;
    memcpy(retired, c->frames, sizeof c->frames);
    retired[DEPTH] = c->shown;
    c->shown = (Frame){0};
    memset(c->frames, 0, sizeof c->frames);
    if (c->sound) memset(c->sound, 0, SAMPLES * sizeof(Pair));
    c->cursor = 0;
    c->decoded = 0;
    c->decoded_audio = 0;
    if (c->sound) memset(c->sound, 0, (size_t)SAMPLES * sizeof(Pair));
    c->pcm_arrived_valid = false;
    c->pcm_arrived_lo = 0;
    c->pcm_arrived_hi = 0;
    if (c->enabled && !c->running) c->running = launch(c);
    wake(c);
    unlock(c);
    for (unsigned i = 0; i < n; ++i) free(pending[i]);
    for (unsigned i = 0; i <= DEPTH; ++i) release_frame(retired[i]);
}

// Reset, AVC, HEVC, AAC, acquire, disarm, count, arm, Opus, audio count, ready.
// The receive token fences both sides of the copy. Only acquire takes a surface token.
static BOOL CALLBACK probe_aac_once(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)ctx;
    bool *out = (bool *)param;
    HRESULT chr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    bool com = SUCCEEDED(chr);
    if ((com || chr == RPC_E_CHANGED_MODE) && SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL))) {
        *out = iso_aac_dec_available();
        MFShutdown();
    }
    if (com) CoUninitialize();
    return TRUE;
}

void iso_decode_release_idle(void) {
    for (unsigned i = 0; i < STREAMS; ++i) {
        Channel *c = &channels[i];
        Frame retired[DEPTH + 1];
        uint8_t *pending[QUEUE];
        lock(c);
        c->enabled = false;
        ++c->generation;
        unsigned n = c->count;
        for (unsigned k = 0; k < n; ++k) pending[k] = c->queue[(c->head + k) % QUEUE].data;
        c->count = c->head = c->bytes = 0;
        memcpy(retired, c->frames, sizeof c->frames);
        retired[DEPTH] = c->shown;
        c->shown = (Frame){0};
        memset(c->frames, 0, sizeof c->frames);
        wake(c);
        unlock(c);
        for (unsigned k = 0; k < n; ++k) free(pending[k]);
        for (unsigned k = 0; k <= DEPTH; ++k) release_frame(retired[k]);
    }
    AcquireSRWLockExclusive(&leases);
    (void)blood_dxgi_free_bank(BANK);
    memset(bound, 0, sizeof bound);
    ReleaseSRWLockExclusive(&leases);
}

uint64_t iso_decode(uint32_t op, uint32_t stream, int64_t stamp, const uint8_t *data,
                    size_t n, uint64_t token) {
    bool has_rx = (op & 0x100u) != 0u;
    if (has_rx) op &= ~0x100u;
    if (stream >= STREAMS || op > 11) return 0;
    if (has_rx && op != 3 && op != 8 && op != 11) return 0;
    Channel *c = &channels[stream];
    if (op == 0 || op == 5 || op == 7) {
        fence(c, op, stamp, token);
        // A reactor fence can finish before the media worker unbinds its
        // last texture. Only that consumer retries retiring the bank here,
        // even if close_ingress passed a now-obsolete receive token.
        if (op == 5 && consumer) retire_idle_bank(false);
        return 0;
    }
    if (op == 6 || op == 9 || op == 10) {
        lock(c);
        uint64_t count = op == 6 ? c->decoded : (op == 9 ? c->decoded_audio : (uint64_t)c->ready);
        unlock(c);
        if (op == 10 && !count) {
            static INIT_ONCE aac_once = INIT_ONCE_STATIC_INIT;
            static bool aac_ok = false;
            InitOnceExecuteOnce(&aac_once, probe_aac_once, &aac_ok, NULL);
            count = (aac_ok ? (1u << 3) : 0u) | (1u << 8) | (1u << 11);
        }
        return count;
    }
    if (op == 4) {
        if (token >> 48 != BANK || (uint16_t)(token >> 32) != stream || !(uint32_t)token) return 0;
        return acquire(c, stamp, token);
    }
    int64_t rx_lo = 0, rx_hi = 0;
    if (has_rx) {
        if (!data || n < 16u) return 0;
        uint64_t raw_lo = load_u64_be(data);
        uint64_t raw_hi = load_u64_be(data + 8u);
        data += 16u;
        n -= 16u;
        if (raw_lo > 0 && raw_hi >= raw_lo && raw_hi <= (uint64_t)(INT64_MAX / 2)) {
            rx_lo = (int64_t)raw_lo;
            rx_hi = (int64_t)raw_hi;
        } else {
            rx_lo = -1;
            rx_hi = -1;
        }
    }
    bool is_aac = op == 3 && (stream == 0 || stream >= 4);
    bool is_opus = op == 8 && n <= MAX_OPUS;
    bool is_pcm = op == 11 && stream >= 4 && n <= MAX_PCM && (n & 3u) == 0u;
    if ((op != 1 && op != 2 && !is_aac && !is_opus && !is_pcm) || !data || !n || n > MAX_AU) return 0;
    lock(c);
    uint64_t epoch = c->enabled && c->received == token && (c->ready & (1u << op)) &&
        c->count < QUEUE && n <= MAX_AU - c->bytes ? c->generation : 0;
    unlock(c);
    if (!epoch) return 0;
    uint64_t now = blood_wasapi_now();
    if (!now || now > INT64_MAX / 2) return 0;
    if (!has_rx) { rx_lo = (int64_t)now; rx_hi = (int64_t)now; }
    uint8_t *copy = malloc(n);
    if (!copy) return 0;
    memcpy(copy, data, n);
    lock(c);
    if (!c->enabled || c->generation != epoch || c->count == QUEUE || n > MAX_AU - c->bytes) {
        unlock(c);
        free(copy);
        return 0;
    }
    c->queue[(c->head + c->count) % QUEUE] = (Unit){copy, n, stamp, (int64_t)now, rx_lo, rx_hi, op};
    ++c->count;
    c->bytes += n;
    wake(c);
    unlock(c);
    return 1;
}
