// Windows ADTS AAC ingress decoder using the synchronous Media Foundation AAC
// Decoder MFT. Runs exclusively on the per-stream decoder worker thread (which
// already holds a multithreaded COM apartment and MFStartup).
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum {
    ISO_AAC_TICKS = 141120000,
    ISO_AAC_MAX_OUT_FRAMES = 8192,
    ISO_AAC_PROV_CAP = 64,
};

static const unsigned ISO_AAC_RATES[13] = {
    96000, 88200, 64000, 48000, 44100, 32000, 24000,
    22050, 16000, 12000, 11025, 8000, 7350,
};

typedef void (*IsoPcmSink)(void *ctx, int64_t sample_at, const float *lr,
                           size_t frames, int64_t rx_lo, int64_t rx_hi, uint64_t epoch);

typedef struct {
    uint64_t synth_hns, dur_hns;
    int64_t at, rx_lo, rx_hi;
} IsoAacProv;

typedef struct IsoAacDec {
    IMFActivate *activation;
    IMFTransform *mft;
    DWORD in_id, out_id;
    MFT_OUTPUT_STREAM_INFO out_info;
    unsigned in_rate, in_ch;
    unsigned out_rate, out_ch;
    bool out_float, adts_mode, failed;
    float last_l, last_r;
    int64_t last_rx_lo, last_rx_hi;
    bool has_last, has_prev;
    int64_t prev_rx_lo, prev_rx_hi;
    uint64_t synth_ticks;
    unsigned prov_head, prov_count;
    IsoAacProv prov[ISO_AAC_PROV_CAP];
    float *scratch;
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

static void reset_aac_history(IsoAacDec *a) {
    a->last_l = a->last_r = 0.0f;
    a->last_rx_lo = a->last_rx_hi = 0;
    a->has_last = false;
    a->has_prev = false;
    a->prev_rx_lo = a->prev_rx_hi = 0;
    a->prov_head = a->prov_count = 0;
    a->synth_ticks = 0;
}

static uint64_t synth_ticks_to_hns(uint64_t ticks) {
    uint64_t sec = ticks / (uint64_t)ISO_AAC_TICKS;
    uint64_t rem = ticks % (uint64_t)ISO_AAC_TICKS;
    return UINT64_C(10000000) + sec * UINT64_C(10000000) +
           (rem * UINT64_C(10000000)) / (uint64_t)ISO_AAC_TICKS;
}

static void prov_push(IsoAacDec *a, uint64_t synth_hns, uint64_t dur_hns,
                      int64_t at, int64_t rx_lo, int64_t rx_hi) {
    if (a->prov_count == ISO_AAC_PROV_CAP) {
        IsoAacProv *first = &a->prov[a->prov_head];
        unsigned next_i = (a->prov_head + 1u) % ISO_AAC_PROV_CAP;
        IsoAacProv *second = &a->prov[next_i];
        bool have = true;
        prov_merge(&have, &second->rx_lo, &second->rx_hi, first->rx_lo, first->rx_hi);
        a->prov_head = next_i;
        --a->prov_count;
    }
    unsigned idx = (a->prov_head + a->prov_count) % ISO_AAC_PROV_CAP;
    a->prov[idx] = (IsoAacProv){ synth_hns, dur_hns, at, rx_lo, rx_hi };
    ++a->prov_count;
}

static void prov_take(IsoAacDec *a, bool has_time, uint64_t out_hns, size_t count,
                      int64_t fallback_at, int64_t *out_at, int64_t *out_lo, int64_t *out_hi) {
    *out_at = fallback_at;
    *out_lo = -1;
    *out_hi = -1;
    // Require a matching sample timestamp; untimed or unmatched output gets
    // invalid provenance for that output only without consuming pending entries.
    if (!has_time || a->prov_count == 0 || count == 0) return;
    unsigned match = a->prov_count;
    for (unsigned k = 0; k < a->prov_count; ++k) {
        IsoAacProv e = a->prov[(a->prov_head + k) % ISO_AAC_PROV_CAP];
        uint64_t tol = e.dur_hns / 4u;
        uint64_t diff = out_hns >= e.synth_hns ? out_hns - e.synth_hns : e.synth_hns - out_hns;
        if (diff <= tol) { match = k; break; }
    }
    if (match == a->prov_count) return;
    unsigned take_n = match + 1u;
    bool have = false;
    int64_t lo = -1, hi = -1;
    if (a->has_prev) prov_merge(&have, &lo, &hi, a->prev_rx_lo, a->prev_rx_hi);
    IsoAacProv chosen = a->prov[a->prov_head];
    for (unsigned k = 0; k < take_n; ++k) {
        IsoAacProv e = a->prov[a->prov_head];
        prov_merge(&have, &lo, &hi, e.rx_lo, e.rx_hi);
        chosen = e;
        a->prev_rx_lo = e.rx_lo;
        a->prev_rx_hi = e.rx_hi;
        a->has_prev = true;
        a->prov_head = (a->prov_head + 1u) % ISO_AAC_PROV_CAP;
        --a->prov_count;
    }
    if (a->out_rate > 0 && count > 1024u) {
        uint64_t out_dur = ((uint64_t)count * UINT64_C(10000000)) / (uint64_t)a->out_rate;
        uint64_t out_end = out_hns <= UINT64_MAX - out_dur ? out_hns + out_dur : UINT64_MAX;
        for (unsigned k = 0; k < a->prov_count; ++k) {
            IsoAacProv e = a->prov[(a->prov_head + k) % ISO_AAC_PROV_CAP];
            if (e.synth_hns >= out_end) break;
            prov_merge(&have, &lo, &hi, e.rx_lo, e.rx_hi);
        }
    }
    *out_at = chosen.at;
    if (have) { *out_lo = lo; *out_hi = hi; }
}

static UINT32 enum_aac(IMFActivate ***items) {
    MFT_REGISTER_TYPE_INFO in_info = { MFMediaType_Audio, MFAudioFormat_AAC };
    UINT32 n = 0;
    *items = NULL;
    if (FAILED(MFTEnumEx(MFT_CATEGORY_AUDIO_DECODER,
                         MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                         &in_info, NULL, items, &n))) {
        return 0;
    }
    return n;
}

static void release_items(IMFActivate **items, UINT32 n) {
    for (UINT32 i = 0; i < n; ++i) {
        if (items[i]) IMFActivate_Release(items[i]);
    }
    CoTaskMemFree(items);
}

bool iso_aac_dec_available(void) {
    IMFActivate **items = NULL;
    UINT32 n = enum_aac(&items);
    release_items(items, n);
    return n > 0;
}

static void close_mft(IsoAacDec *a) {
    if (a->mft) {
        (void)IMFTransform_ProcessMessage(a->mft, MFT_MESSAGE_COMMAND_FLUSH, 0);
        (void)IMFTransform_ProcessMessage(a->mft, MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        IMFTransform_Release(a->mft);
        a->mft = NULL;
    }
    if (a->activation) {
        (void)IMFActivate_ShutdownObject(a->activation);
        IMFActivate_Release(a->activation);
        a->activation = NULL;
    }
    a->in_rate = a->in_ch = a->out_rate = a->out_ch = 0;
    a->out_float = false;
    a->adts_mode = false;
    reset_aac_history(a);
    memset(&a->out_info, 0, sizeof a->out_info);
}

IsoAacDec *iso_aac_dec_new(void) {
    return calloc(1, sizeof(IsoAacDec));
}

void iso_aac_dec_reset(IsoAacDec *a) {
    if (!a) return;
    close_mft(a);
    a->failed = false;
}

void iso_aac_dec_free(IsoAacDec *a) {
    if (!a) return;
    close_mft(a);
    free(a->scratch);
    free(a);
}

static bool set_input_type(IsoAacDec *a, unsigned ridx, unsigned rate, unsigned ch, bool adts) {
    IMFMediaType *mt = NULL;
    if (FAILED(MFCreateMediaType(&mt)) || !mt) return false;
    // HEAACWAVEINFO fields following WAVEFORMATEX (12 bytes) + 2-byte ASC.
    uint8_t user[14];
    memset(user, 0, sizeof user);
    user[0] = adts ? 1u : 0u; // wPayloadType: 0 = raw_data_block, 1 = ADTS
    user[12] = (uint8_t)(0x10u | (ridx >> 1));
    user[13] = (uint8_t)(((ridx & 1u) << 7) | (ch << 3));
    bool ok =
        SUCCEEDED(IMFMediaType_SetGUID(mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Audio)) &&
        SUCCEEDED(IMFMediaType_SetGUID(mt, &MF_MT_SUBTYPE, &MFAudioFormat_AAC)) &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AAC_PAYLOAD_TYPE, adts ? 1u : 0u)) &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29u)) &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)) &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AUDIO_NUM_CHANNELS, ch)) &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16u)) &&
        SUCCEEDED(IMFMediaType_SetBlob(mt, &MF_MT_USER_DATA, user, sizeof user)) &&
        SUCCEEDED(IMFTransform_SetInputType(a->mft, a->in_id, mt, 0));
    IMFMediaType_Release(mt);
    return ok;
}

static bool choose_output_type(IsoAacDec *a) {
    IMFMediaType *best = NULL;
    int best_score = -1;
    unsigned best_rate = 0, best_ch = 0;
    bool best_float = false;
    for (DWORD idx = 0; idx < 64; ++idx) {
        IMFMediaType *mt = NULL;
        HRESULT hr = IMFTransform_GetOutputAvailableType(a->mft, a->out_id, idx, &mt);
        if (hr == MF_E_NO_MORE_TYPES || FAILED(hr) || !mt) break;
        GUID sub;
        UINT32 rate = 0, ch = 0, bps = 0;
        if (SUCCEEDED(IMFMediaType_GetGUID(mt, &MF_MT_SUBTYPE, &sub)) &&
            SUCCEEDED(IMFMediaType_GetUINT32(mt, &MF_MT_AUDIO_SAMPLES_PER_SECOND, &rate)) &&
            SUCCEEDED(IMFMediaType_GetUINT32(mt, &MF_MT_AUDIO_NUM_CHANNELS, &ch)) &&
            SUCCEEDED(IMFMediaType_GetUINT32(mt, &MF_MT_AUDIO_BITS_PER_SAMPLE, &bps))) {
            bool is_f = IsEqualGUID(&sub, &MFAudioFormat_Float) && bps == 32;
            bool is_p = IsEqualGUID(&sub, &MFAudioFormat_PCM) && bps == 16;
            if ((is_f || is_p) && rate >= 7350 && rate <= 96000 && (ch == 1 || ch == 2)) {
                int score = (is_f ? 4 : 2) + (rate == a->in_rate ? 2 : 0) + (ch == a->in_ch ? 1 : 0);
                if (score > best_score) {
                    if (best) IMFMediaType_Release(best);
                    best = mt;
                    mt = NULL;
                    best_score = score;
                    best_rate = rate;
                    best_ch = ch;
                    best_float = is_f;
                }
            }
        }
        if (mt) IMFMediaType_Release(mt);
    }
    if (!best) return false;
    bool ok = SUCCEEDED(IMFTransform_SetOutputType(a->mft, a->out_id, best, 0)) &&
              SUCCEEDED(IMFTransform_GetOutputStreamInfo(a->mft, a->out_id, &a->out_info));
    IMFMediaType_Release(best);
    if (ok) {
        a->out_rate = best_rate;
        a->out_ch = best_ch;
        a->out_float = best_float;
    }
    return ok;
}

static bool open_mft(IsoAacDec *a, unsigned ridx, unsigned rate, unsigned ch) {
    close_mft(a);
    if (!a->scratch) {
        a->scratch = malloc(ISO_AAC_MAX_OUT_FRAMES * 2u * sizeof(float));
        if (!a->scratch) return false;
    }
    IMFActivate **items = NULL;
    UINT32 n = enum_aac(&items);
    if (!n) { release_items(items, n); return false; }
    for (UINT32 i = 0; i < n; ++i) {
        IMFTransform *mft = NULL;
        if (FAILED(IMFActivate_ActivateObject(items[i], &IID_IMFTransform, (void **)&mft)) || !mft) {
            continue;
        }
        a->mft = mft;
        a->activation = items[i];
        items[i] = NULL;
        DWORD in_id = 0, out_id = 0;
        if (FAILED(IMFTransform_GetStreamIDs(mft, 1, &in_id, 1, &out_id))) {
            in_id = 0;
            out_id = 0;
        }
        a->in_id = in_id;
        a->out_id = out_id;
        a->in_rate = rate;
        a->in_ch = ch;
        bool in_ok = set_input_type(a, ridx, rate, ch, false);
        a->adts_mode = false;
        if (!in_ok) {
            in_ok = set_input_type(a, ridx, rate, ch, true);
            a->adts_mode = in_ok;
        }
        if (in_ok && choose_output_type(a) &&
            SUCCEEDED(IMFTransform_ProcessMessage(mft, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)) &&
            SUCCEEDED(IMFTransform_ProcessMessage(mft, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) {
            release_items(items, n);
            return true;
        }
        close_mft(a);
    }
    release_items(items, n);
    return false;
}

static void emit_pcm(IsoAacDec *a, const uint8_t *raw, size_t bytes,
                     int64_t at, int64_t rx_lo, int64_t rx_hi,
                     uint64_t epoch, IsoPcmSink sink, void *ctx) {
    size_t bps = a->out_float ? 4u : 2u;
    size_t frame_bytes = bps * a->out_ch;
    if (!frame_bytes || bytes < frame_bytes) return;
    size_t count = bytes / frame_bytes;
    if (count > 4096u) count = 4096u;
    if (a->out_rate == 48000u) {
        for (size_t j = 0; j < count; ++j) {
            float l = 0.0f, r = 0.0f;
            if (a->out_float) {
                memcpy(&l, raw + j * frame_bytes, 4u);
                if (a->out_ch == 2) memcpy(&r, raw + j * frame_bytes + 4u, 4u);
                else r = l;
            } else {
                int16_t sl = 0, sr = 0;
                memcpy(&sl, raw + j * frame_bytes, 2u);
                if (a->out_ch == 2) memcpy(&sr, raw + j * frame_bytes + 2u, 2u);
                else sr = sl;
                l = (float)sl / 32768.0f;
                r = (float)sr / 32768.0f;
            }
            a->scratch[2u * j] = isfinite(l) ? l : 0.0f;
            a->scratch[2u * j + 1u] = isfinite(r) ? r : 0.0f;
        }
        a->last_l = a->last_r = 0.0f;
        a->last_rx_lo = a->last_rx_hi = 0;
        a->has_last = false;
        sink(ctx, at, a->scratch, count, rx_lo, rx_hi, epoch);
        return;
    }
    int64_t dur = (int64_t)count * ISO_AAC_TICKS / (int64_t)a->out_rate;
    int64_t out_n = (at + dur) / 2940 - at / 2940;
    if (out_n < 1) out_n = 1;
    if (out_n > ISO_AAC_MAX_OUT_FRAMES) out_n = ISO_AAC_MAX_OUT_FRAMES;
    float first_l = 0.0f, first_r = 0.0f;
    if (a->out_float) {
        memcpy(&first_l, raw, 4u);
        if (a->out_ch == 2) memcpy(&first_r, raw + 4u, 4u); else first_r = first_l;
    } else {
        int16_t sl = 0, sr = 0;
        memcpy(&sl, raw, 2u);
        if (a->out_ch == 2) memcpy(&sr, raw + 2u, 2u); else sr = sl;
        first_l = (float)sl / 32768.0f;
        first_r = (float)sr / 32768.0f;
    }
    float prev_l = a->has_last ? a->last_l : (isfinite(first_l) ? first_l : 0.0f);
    float prev_r = a->has_last ? a->last_r : (isfinite(first_r) ? first_r : 0.0f);
    for (int64_t j = 0; j < out_n; ++j) {
        double u = ((double)(j + 1) * (double)count) / (double)out_n;
        int idx = (int)u;
        double frac = u - (double)idx;
        float l0 = prev_l, r0 = prev_r;
        if (idx > 0) {
            size_t i0 = (size_t)(idx - 1);
            if (i0 >= count) i0 = count - 1u;
            if (a->out_float) {
                memcpy(&l0, raw + i0 * frame_bytes, 4u);
                if (a->out_ch == 2) memcpy(&r0, raw + i0 * frame_bytes + 4u, 4u); else r0 = l0;
            } else {
                int16_t sl = 0, sr = 0;
                memcpy(&sl, raw + i0 * frame_bytes, 2u);
                if (a->out_ch == 2) memcpy(&sr, raw + i0 * frame_bytes + 2u, 2u); else sr = sl;
                l0 = (float)sl / 32768.0f;
                r0 = (float)sr / 32768.0f;
            }
        }
        size_t i1 = (size_t)idx < count ? (size_t)idx : (count - 1u);
        float l1 = 0.0f, r1 = 0.0f;
        if (a->out_float) {
            memcpy(&l1, raw + i1 * frame_bytes, 4u);
            if (a->out_ch == 2) memcpy(&r1, raw + i1 * frame_bytes + 4u, 4u); else r1 = l1;
        } else {
            int16_t sl = 0, sr = 0;
            memcpy(&sl, raw + i1 * frame_bytes, 2u);
            if (a->out_ch == 2) memcpy(&sr, raw + i1 * frame_bytes + 2u, 2u); else sr = sl;
            l1 = (float)sl / 32768.0f;
            r1 = (float)sr / 32768.0f;
        }
        float l = (float)(l0 + (l1 - l0) * frac);
        float r = (float)(r0 + (r1 - r0) * frac);
        a->scratch[2u * (size_t)j] = isfinite(l) ? l : 0.0f;
        a->scratch[2u * (size_t)j + 1u] = isfinite(r) ? r : 0.0f;
    }
    size_t last = count - 1u;
    float end_l = 0.0f, end_r = 0.0f;
    if (a->out_float) {
        memcpy(&end_l, raw + last * frame_bytes, 4u);
        if (a->out_ch == 2) memcpy(&end_r, raw + last * frame_bytes + 4u, 4u); else end_r = end_l;
    } else {
        int16_t sl = 0, sr = 0;
        memcpy(&sl, raw + last * frame_bytes, 2u);
        if (a->out_ch == 2) memcpy(&sr, raw + last * frame_bytes + 2u, 2u); else sr = sl;
        end_l = (float)sl / 32768.0f;
        end_r = (float)sr / 32768.0f;
    }
    bool have = false;
    int64_t emit_lo = -1, emit_hi = -1;
    prov_merge(&have, &emit_lo, &emit_hi, rx_lo, rx_hi);
    if (a->has_last) prov_merge(&have, &emit_lo, &emit_hi, a->last_rx_lo, a->last_rx_hi);
    a->last_l = isfinite(end_l) ? end_l : 0.0f;
    a->last_r = isfinite(end_r) ? end_r : 0.0f;
    a->last_rx_lo = rx_lo;
    a->last_rx_hi = rx_hi;
    a->has_last = true;
    sink(ctx, at, a->scratch, (size_t)out_n, emit_lo, emit_hi, epoch);
}

static void drain_output(IsoAacDec *a, int64_t at, uint64_t epoch, IsoPcmSink sink, void *ctx) {
    bool provides = (a->out_info.dwFlags &
        (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
    for (unsigned step = 0; step < 8; ++step) {
        IMFSample *sample = NULL;
        IMFMediaBuffer *buf = NULL;
        if (!provides) {
            DWORD cap = a->out_info.cbSize > 16384u ? a->out_info.cbSize : 16384u;
            if (cap > 262144u) cap = 262144u;
            if (FAILED(MFCreateSample(&sample)) || !sample) return;
            if (FAILED(MFCreateMemoryBuffer(cap, &buf)) || !buf ||
                FAILED(IMFSample_AddBuffer(sample, buf))) {
                if (buf) IMFMediaBuffer_Release(buf);
                IMFSample_Release(sample);
                return;
            }
            IMFMediaBuffer_Release(buf);
            buf = NULL;
        }
        MFT_OUTPUT_DATA_BUFFER odb = { .dwStreamID = a->out_id, .pSample = sample };
        DWORD status = 0;
        HRESULT hr = IMFTransform_ProcessOutput(a->mft, 0, 1, &odb, &status);
        if (odb.pEvents) IMFCollection_Release(odb.pEvents);
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
            if (odb.pSample) IMFSample_Release(odb.pSample);
            a->last_l = a->last_r = 0.0f;
            a->last_rx_lo = a->last_rx_hi = 0;
            a->has_last = false;
            if (!choose_output_type(a)) { close_mft(a); return; }
            provides = (a->out_info.dwFlags &
                (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
            continue;
        }
        if (FAILED(hr)) {
            if (odb.pSample) IMFSample_Release(odb.pSample);
            if (hr != MF_E_TRANSFORM_NEED_MORE_INPUT) {
                (void)IMFTransform_ProcessMessage(a->mft, MFT_MESSAGE_COMMAND_FLUSH, 0);
                reset_aac_history(a);
            }
            return;
        }
        if (odb.pSample) {
            LONGLONG sample_hns = 0;
            bool has_time = SUCCEEDED(IMFSample_GetSampleTime(odb.pSample, &sample_hns)) && sample_hns >= 0;
            IMFMediaBuffer *cb = NULL;
            if (SUCCEEDED(IMFSample_ConvertToContiguousBuffer(odb.pSample, &cb)) && cb) {
                BYTE *ptr = NULL;
                DWORD len = 0;
                if (SUCCEEDED(IMFMediaBuffer_Lock(cb, &ptr, NULL, &len))) {
                    if (ptr && len > 0) {
                        size_t fb = (a->out_float ? 4u : 2u) * a->out_ch;
                        size_t count = fb ? (size_t)len / fb : 0u;
                        int64_t out_at = at, out_lo = -1, out_hi = -1;
                        prov_take(a, has_time, (uint64_t)sample_hns, count, at, &out_at, &out_lo, &out_hi);
                        emit_pcm(a, ptr, (size_t)len, out_at, out_lo, out_hi, epoch, sink, ctx);
                        if (fb && a->out_rate) {
                            at = out_at + (int64_t)count * ISO_AAC_TICKS / (int64_t)a->out_rate;
                        }
                    }
                    (void)IMFMediaBuffer_Unlock(cb);
                }
                IMFMediaBuffer_Release(cb);
            }
            IMFSample_Release(odb.pSample);
        }
    }
}

void iso_aac_dec_push(IsoAacDec *a, const uint8_t *data, size_t n,
                      int64_t at, int64_t now, int64_t rx_lo, int64_t rx_hi,
                      uint64_t epoch, IsoPcmSink sink, void *ctx) {
    (void)now;
    if (!a || a->failed || !data || n < 7u || n > 65536u) return;
    const uint8_t *p = data;
    while (n >= 7u) {
        unsigned h = (p[1] & 1u) ? 7u : 9u;
        unsigned ridx = (p[2] >> 2) & 15u;
        unsigned ch = (p[2] & 1u) * 4u + (p[3] >> 6);
        unsigned len = ((p[3] & 3u) << 11) | ((unsigned)p[4] << 3) | (p[5] >> 5);
        if (p[0] != 255u || (p[1] & 246u) != 240u || (p[2] >> 6) != 1u ||
            ridx > 12u || (ch != 1u && ch != 2u) || (p[6] & 3u) || len <= h || len > n) {
            return;
        }
        unsigned rate = ISO_AAC_RATES[ridx];
        if (!a->mft || a->in_rate != rate || a->in_ch != ch) {
            if (!open_mft(a, ridx, rate, ch)) {
                a->failed = true;
                return;
            }
        }
        const uint8_t *src = a->adts_mode ? p : (p + h);
        DWORD slen = (DWORD)(a->adts_mode ? len : (len - h));
        IMFSample *sample = NULL;
        IMFMediaBuffer *buf = NULL;
        if (SUCCEEDED(MFCreateSample(&sample)) && sample &&
            SUCCEEDED(MFCreateMemoryBuffer(slen, &buf)) && buf) {
            BYTE *dst = NULL;
            if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &dst, NULL, NULL)) && dst) {
                memcpy(dst, src, slen);
                (void)IMFMediaBuffer_Unlock(buf);
                (void)IMFMediaBuffer_SetCurrentLength(buf, slen);
                if (SUCCEEDED(IMFSample_AddBuffer(sample, buf))) {
                    uint64_t frame_ticks = ((uint64_t)1024 * (uint64_t)ISO_AAC_TICKS) / (uint64_t)rate;
                    uint64_t dur_hns = ((uint64_t)1024 * UINT64_C(10000000)) / (uint64_t)rate;
                    uint64_t tag_hns = synth_ticks_to_hns(a->synth_ticks);
                    (void)IMFSample_SetSampleTime(sample, (LONGLONG)tag_hns);
                    HRESULT hr = IMFTransform_ProcessInput(a->mft, a->in_id, sample, 0);
                    if (hr == MF_E_NOTACCEPTING) {
                        // Drain earlier accepted inputs before recording this one.
                        drain_output(a, at, epoch, sink, ctx);
                        if (a->mft) {
                            tag_hns = synth_ticks_to_hns(a->synth_ticks);
                            (void)IMFSample_SetSampleTime(sample, (LONGLONG)tag_hns);
                            hr = IMFTransform_ProcessInput(a->mft, a->in_id, sample, 0);
                        }
                    }
                    if (SUCCEEDED(hr) && a->mft) {
                        prov_push(a, tag_hns, dur_hns, at, rx_lo, rx_hi);
                        a->synth_ticks += frame_ticks;
                        drain_output(a, at, epoch, sink, ctx);
                    }
                }
            }
        }
        if (buf) IMFMediaBuffer_Release(buf);
        if (sample) IMFSample_Release(sample);
        at += (int64_t)1024 * ISO_AAC_TICKS / (int64_t)rate;
        p += len;
        n -= len;
    }
}
