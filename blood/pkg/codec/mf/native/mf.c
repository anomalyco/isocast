#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <strmif.h>
#include <d3d11_4.h>
#include <codecapi.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"

/* All MFT calls are on control/encode threads. The allocator callback only
 * publishes a completion flag; it has no pointer into Blood or a session. */
enum { BAD = -1, STALE = -2, BUSY = -3, FAULT = -4, DISABLED = -5, EPOCH = -6, OVERFLOW = -7 };
enum { AAC, AVC, HEVC, AV1, SESSIONS = 32, DEPTH = 128, PACKETS = 2048, PCM = 128 };
#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x00000002
#endif
enum { MF_BANK = 0x4d46, PCM_BANK = 0x4d50, TICKS = 141120000, MAX_BYTES = 67108864 };
enum { FIRST_CREDIT_MS = 5000, FIRST_OUTPUT_MS = 4000, STALL_GAP_MS = 1500, STALL_DEEP_SENT = 16, CREDIT_WAIT_MS = 2, CREDIT_STEP_US = 500, MAX_STALLED_HW = 16 };
typedef struct {
    uint32_t codec, rate, channels, width, height, num, den, profile, level, keyint;
    uint32_t mode, kbps, peak, quality, speed, low_latency, bit_depth;
} Settings;
typedef struct {
    uint64_t token, length;
    int64_t pts, dts, duration;
    uint64_t epoch;
    uint32_t kind, track, codec, bit_depth;
} Output;
typedef struct { int64_t pts, duration; uint64_t epoch; uint32_t track; } Stamp;
typedef struct { uint32_t gen; BYTE *data; Output out; bool leased; } Packet;
typedef struct { uint32_t gen, frames, channels; bool used; float data[2048]; } Block;
typedef struct {
    IMFAsyncCallback callback;
    LONG refs, done;
    uint64_t token;
} Ticket;
typedef struct {
    Settings cfg;
    IMFActivate *activation;
    IMFTransform *mft;
    ICodecAPI *api;
    IMFMediaEventGenerator *events;
    IMFDXGIDeviceManager *manager;
    MFT_OUTPUT_STREAM_INFO stream;
    DWORD input, output;
    bool pinned, hw, force, header, started, drained, drain_seen, fault, draining, streaming, need_bitrate;
    bool has_clsid, ever_live_output;
    GUID clsid;
    uint64_t first_send_us, last_send_us, stall_since_us, last_stall_check_us;
    unsigned live_sent;
    HRESULT last_hr;
    uint32_t credits, have_output, samples, track;
    uint64_t epoch, units;
    int64_t start, next;
    BYTE asc[2];
    int16_t tail[2048];
    Stamp stamps[DEPTH];
    unsigned sent, received, since_key, head, count, tickets;
    Packet *queue[DEPTH];
    Ticket *pending[DEPTH];
    const char *fail_stage;
    HRESULT fail_hr;
    char hw_reject[256];
} Session;

static char last_hw_reject[256];

/* Process-lifetime list of hardware video MFTs that accepted input and
 * produced no output before FIRST_OUTPUT_MS (or drained empty). Guarded by
 * stall_lock so drain_discard() can call pump() without holding guard. */
typedef struct {
    uint32_t codec;
    uint32_t bit_depth;
    bool has_clsid;
    GUID clsid;
} StalledHw;
static SRWLOCK stall_lock = SRWLOCK_INIT;
static StalledHw stalled_hw[MAX_STALLED_HW];
static unsigned stalled_hw_count;
static LONG test_stall_cfg; /* (mode << 24) | (param & 0xffffff), 0 = off */

static bool is_hw_stalled(uint32_t codec, uint32_t bit_depth, bool has_clsid, const GUID *clsid) {
    bool hit = false;
    AcquireSRWLockShared(&stall_lock);
    for (unsigned i = 0; i < stalled_hw_count; ++i) {
        if (stalled_hw[i].codec != codec || stalled_hw[i].bit_depth != bit_depth) continue;
        if (stalled_hw[i].has_clsid != has_clsid) continue;
        if (!has_clsid || IsEqualGUID(&stalled_hw[i].clsid, clsid)) { hit = true; break; }
    }
    ReleaseSRWLockShared(&stall_lock);
    return hit;
}

static void mark_hw_stalled(uint32_t codec, uint32_t bit_depth, bool has_clsid, const GUID *clsid) {
    AcquireSRWLockExclusive(&stall_lock);
    for (unsigned i = 0; i < stalled_hw_count; ++i) {
        if (stalled_hw[i].codec == codec && stalled_hw[i].bit_depth == bit_depth &&
            stalled_hw[i].has_clsid == has_clsid &&
            (!has_clsid || IsEqualGUID(&stalled_hw[i].clsid, clsid))) {
            ReleaseSRWLockExclusive(&stall_lock);
            return;
        }
    }
    if (stalled_hw_count < MAX_STALLED_HW) {
        stalled_hw[stalled_hw_count].codec = codec;
        stalled_hw[stalled_hw_count].bit_depth = bit_depth;
        stalled_hw[stalled_hw_count].has_clsid = has_clsid;
        if (has_clsid) stalled_hw[stalled_hw_count].clsid = *clsid;
        else memset(&stalled_hw[stalled_hw_count].clsid, 0, sizeof(GUID));
        ++stalled_hw_count;
    }
    ReleaseSRWLockExclusive(&stall_lock);
}

static SRWLOCK guard = SRWLOCK_INIT;
static SRWLOCK packet_lock = SRWLOCK_INIT;
static SRWLOCK probe_lock = SRWLOCK_INIT;
static Session *sessions[SESSIONS];
static uint32_t generations[SESSIONS];
static Packet packets[PACKETS];
static Block blocks[PCM];
static CO_MTA_USAGE_COOKIE apartment;
static HMODULE platform, foundation;
static bool initialized;
static LONG mf_ready, probe_ready;
static uint32_t probe_mask;
static HRESULT (WINAPI *api_MFStartup)(ULONG, DWORD);
static HRESULT (WINAPI *api_MFShutdown)(void);
static HRESULT (WINAPI *api_MFTEnumEx)(GUID, UINT32, const MFT_REGISTER_TYPE_INFO *,
                                       const MFT_REGISTER_TYPE_INFO *, IMFActivate ***, UINT32 *);
static HRESULT (WINAPI *api_MFTEnum2)(GUID, UINT32, const MFT_REGISTER_TYPE_INFO *,
                                      const MFT_REGISTER_TYPE_INFO *, IMFAttributes *,
                                      IMFActivate ***, UINT32 *);
static HRESULT (WINAPI *api_MFCreateAttributes)(IMFAttributes **, UINT32);
static HRESULT (WINAPI *api_MFCreateMediaType)(IMFMediaType **);
static HRESULT (WINAPI *api_MFCreateSample)(IMFSample **);
static HRESULT (WINAPI *api_MFCreateMemoryBuffer)(DWORD, IMFMediaBuffer **);
static HRESULT (WINAPI *api_MFCreateAlignedMemoryBuffer)(DWORD, DWORD, IMFMediaBuffer **);
static HRESULT (WINAPI *api_MFCreateDXGIDeviceManager)(UINT *, IMFDXGIDeviceManager **);
static HRESULT (WINAPI *api_MFCreateDXGISurfaceBuffer)(REFIID, IUnknown *, UINT, BOOL, IMFMediaBuffer **);
static HRESULT (WINAPI *api_MFCreateTrackedSample)(IMFTrackedSample **);

static bool load(void) {
    if (!platform) platform = LoadLibraryExW(L"mfplat.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!foundation) foundation = LoadLibraryExW(L"mf.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!platform || !foundation) return false;
#define LOAD(name) api_##name = (void *)GetProcAddress(platform, #name)
    LOAD(MFStartup);
    LOAD(MFShutdown);
    LOAD(MFTEnumEx);
    LOAD(MFTEnum2);
    LOAD(MFCreateAttributes);
    LOAD(MFCreateMediaType);
    LOAD(MFCreateSample);
    LOAD(MFCreateMemoryBuffer);
    LOAD(MFCreateAlignedMemoryBuffer);
    LOAD(MFCreateDXGIDeviceManager);
    LOAD(MFCreateDXGISurfaceBuffer);
    LOAD(MFCreateTrackedSample);
#undef LOAD
    if (!api_MFCreateTrackedSample)
        api_MFCreateTrackedSample = (void *)GetProcAddress(foundation, "MFCreateTrackedSample");
    return api_MFStartup && api_MFShutdown && api_MFTEnumEx && api_MFCreateMediaType &&
           api_MFCreateSample && api_MFCreateMemoryBuffer && api_MFCreateAlignedMemoryBuffer;
}

/* Keep one balanced platform startup across probes and all encoder sessions.
 * The inbox MFT registry creates new worker handles on every startup if
 * cycled with each encoder. Shut the platform down once at process teardown. */
static void shutdown_platform(void) {
    if (!initialized) return;
    api_MFShutdown();
    CoDecrementMTAUsage(apartment);
    FreeLibrary(foundation);
    FreeLibrary(platform);
    initialized = false;
    InterlockedExchange(&mf_ready, 0);
}

static bool start(void) {
    if (!initialized) {
        if (!load() || FAILED(CoIncrementMTAUsage(&apartment))) return false;
        if (FAILED(api_MFStartup(MF_VERSION, MFSTARTUP_FULL))) {
            CoDecrementMTAUsage(apartment);
            return false;
        }
        initialized = true;
        if (atexit(shutdown_platform)) {
            shutdown_platform();
            platform = foundation = NULL;
            return false;
        }
        InterlockedExchange(&mf_ready, 1);
    }
    return true;
}

static const GUID *subtype(unsigned codec) {
    static const GUID *const types[] = {
        &MFAudioFormat_AAC, &MFVideoFormat_H264, &MFVideoFormat_HEVC, &MFVideoFormat_AV1
    };
    return types[codec];
}

static void free_list(IMFActivate **items, UINT32 n) {
    for (UINT32 j = 0; j < n; ++j) IMFActivate_Release(items[j]);
    CoTaskMemFree(items);
}

static void pin_once(bool *pinned) {
    if (!pinned || *pinned) return;
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    if (blood_dxgi_acquire(0, &dev, &ctx) == 0) *pinned = true;
}

static UINT32 enumerate(unsigned codec, bool hw, IMFActivate ***items, bool *pinned) {
    MFT_REGISTER_TYPE_INFO filter = {codec ? MFMediaType_Video : MFMediaType_Audio, *subtype(codec)};
    UINT32 n = 0;
    *items = NULL;
    UINT32 flags = hw ? MFT_ENUM_FLAG_HARDWARE
        : (codec ? (MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_LOCALMFT)
                 : MFT_ENUM_FLAG_SYNCMFT);
    GUID category = codec ? MFT_CATEGORY_VIDEO_ENCODER : MFT_CATEGORY_AUDIO_ENCODER;
    if (FAILED(api_MFTEnumEx(category, flags | MFT_ENUM_FLAG_SORTANDFILTER, NULL, &filter, items, &n))) return 0;
    /* Scope hardware video MFTs to the shared D3D11 adapter on multi-GPU hosts.
     * Only pin/query the adapter LUID when at least one hardware MFT exists so
     * GPU-less probes avoid creating a throwaway WARP device. */
    if (n && hw && codec && api_MFTEnum2 && api_MFCreateAttributes) {
        static const GUID adapter_luid_key = {0x1d39518c,0xe220,0x4da8,{0xa0,0x7f,0xba,0x17,0x25,0x52,0xd6,0xb1}};
        pin_once(pinned);
        uint64_t luid = blood_dxgi_adapter_luid();
        if (luid) {
            IMFAttributes *attrs = NULL;
            UINT8 raw[8];
            for (unsigned k = 0; k < 8; ++k) raw[k] = (UINT8)(luid >> (k * 8));
            if (SUCCEEDED(api_MFCreateAttributes(&attrs, 1))) {
                IMFActivate **filtered = NULL;
                UINT32 fn = 0;
                if (SUCCEEDED(IMFAttributes_SetBlob(attrs, &adapter_luid_key, raw, sizeof raw))) {
                    HRESULT hr = api_MFTEnum2(category, flags | MFT_ENUM_FLAG_SORTANDFILTER,
                                              NULL, &filter, attrs, &filtered, &fn);
                    if (SUCCEEDED(hr)) {
                        free_list(*items, n);
                        *items = filtered;
                        n = fn;
                    } else if (hr != E_NOTIMPL) {
                        /* Never fall back to another adapter's hardware MFT
                         * (MFTEnum2 returns DXGI_ERROR_NOT_FOUND for an absent LUID). */
                        free_list(*items, n);
                        *items = NULL;
                        n = 0;
                    }
                }
                IMFAttributes_Release(attrs);
            }
        }
    }
    return n;
}

static bool hevc10_candidate(IMFActivate *a, bool hw);

/* Cached once per process outside the session guard so repeated status and
 * start checks never stall behind active encodes/drains or recreate D3D11. */
uint32_t blood_mf_probe(void) {
    if (InterlockedCompareExchange(&probe_ready, 0, 0)) return probe_mask;
    AcquireSRWLockExclusive(&probe_lock);
    if (InterlockedCompareExchange(&probe_ready, 0, 0)) {
        uint32_t cached = probe_mask;
        ReleaseSRWLockExclusive(&probe_lock);
        return cached;
    }
    bool ok = InterlockedCompareExchange(&mf_ready, 0, 0) != 0;
    if (!ok) {
        AcquireSRWLockExclusive(&guard);
        ok = start();
        ReleaseSRWLockExclusive(&guard);
    }
    uint32_t mask = 0;
    if (ok) {
        bool healthy = !blood_dxgi_removed_reason() && !blood_dxgi_is_retiring();
        bool pinned = false;
        for (unsigned codec = AAC; codec <= AV1; ++codec) {
            for (int hw = codec != AAC; hw >= 0; --hw) {
                IMFActivate **items;
                UINT32 n = enumerate(codec, hw != 0, &items, &pinned);
                if (n) {
                    mask |= (1u << codec) << (hw * 8);
                    if (codec == HEVC) {
                        if (hw) pin_once(&pinned);
                        if (!hw || blood_dxgi_native_format(DXGI_FORMAT_P010)) {
                            for (UINT32 j = 0; j < n; ++j) {
                                if (hevc10_candidate(items[j], hw != 0)) {
                                    mask |= (1u << 4) << (hw * 8);
                                    break;
                                }
                            }
                        }
                    }
                }
                free_list(items, n);
            }
        }
        if (pinned) blood_dxgi_release();
        if (healthy && !blood_dxgi_removed_reason() && !blood_dxgi_is_retiring()) {
            probe_mask = mask;
            InterlockedExchange(&probe_ready, 1);
        }
    }
    ReleaseSRWLockExclusive(&probe_lock);
    return mask;
}

static Session *session(uint64_t id) {
    unsigned i = (unsigned)id;
    return i < SESSIONS && generations[i] == (id >> 32) ? sessions[i] : NULL;
}

static uint64_t token(unsigned bank, unsigned i, uint32_t gen) {
    return ((uint64_t)bank << 48) | ((uint64_t)i << 32) | gen;
}

static Block *block(uint64_t bits) {
    unsigned i = (bits >> 32) & 65535;
    if (i >= PCM || !blocks[i].used || bits != token(PCM_BANK, i, blocks[i].gen)) return NULL;
    return &blocks[i];
}

uint64_t blood_mf_acquire(void) {
    AcquireSRWLockExclusive(&guard);
    uint64_t bits = 0;
    for (unsigned i = 0; i < PCM; ++i) {
        Block *b = &blocks[i];
        if (b->used || b->gen == UINT32_MAX) continue;
        b->used = true;
        b->frames = 0;
        bits = token(PCM_BANK, i, ++b->gen);
        break;
    }
    ReleaseSRWLockExclusive(&guard);
    return bits;
}

int32_t blood_mf_write(uint64_t bits, const float *data, size_t len, uint32_t n, uint32_t ch) {
    AcquireSRWLockExclusive(&guard);
    Block *b = block(bits);
    int rc = STALE;
    if (b && !b->frames) {
        rc = BAD;
        if (n && n <= 1024 && ch && ch <= 2 && len == n * ch) {
            memcpy(b->data, data, len * sizeof(float));
            b->frames = n;
            b->channels = ch;
            rc = 0;
        }
    }
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

void blood_mf_cancel(uint64_t bits) {
    AcquireSRWLockExclusive(&guard);
    Block *b = block(bits);
    if (b) b->used = false;
    ReleaseSRWLockExclusive(&guard);
}

static Packet *lease(uint64_t bits) {
    unsigned i = (bits >> 32) & 65535;
    if (i >= PACKETS || !packets[i].leased || bits != packets[i].out.token) return NULL;
    return &packets[i];
}

static void discard(Packet *p) {
    free(p->data);
    p->data = NULL;
    p->leased = false;
}

static void clear_queue(Session *s) {
    AcquireSRWLockExclusive(&packet_lock);
    while (s->count) discard(s->queue[(s->head + --s->count) % DEPTH]);
    ReleaseSRWLockExclusive(&packet_lock);
}

static bool enqueue(Session *s, const BYTE *ptr, size_t n, Stamp m, uint32_t kind) {
    if (!n || n > MAX_BYTES || s->count >= DEPTH) return false;
    BYTE *copy = malloc(n);
    if (!copy) return false;
    memcpy(copy, ptr, n);
    AcquireSRWLockExclusive(&packet_lock);
    for (unsigned i = 0; i < PACKETS; ++i) {
        Packet *p = &packets[i];
        if (p->data || p->gen == UINT32_MAX) continue;
        p->data = copy;
        p->out = (Output){token(MF_BANK, i, ++p->gen), n, m.pts, m.pts,
                          kind == 3 ? 0 : m.duration, m.epoch, kind, m.track, s->cfg.codec, s->cfg.bit_depth};
        s->queue[(s->head + s->count++) % DEPTH] = p;
        ReleaseSRWLockExclusive(&packet_lock);
        return true;
    }
    ReleaseSRWLockExclusive(&packet_lock);
    free(copy);
    return false;
}

uint64_t blood_mf_read(uint64_t bits, BYTE *dst, size_t cap) {
    AcquireSRWLockShared(&packet_lock);
    Packet *p = lease(bits);
    size_t n = p ? p->out.length : 0;
    if (n && cap >= n) memcpy(dst, p->data, n);
    ReleaseSRWLockShared(&packet_lock);
    return cap && cap < n ? 0 : n;
}

/* Only used while converting a private, just-polled Annex B packet. */
bool blood_mf_replace(uint64_t bits, const BYTE *src, size_t n) {
    if (!n || n > MAX_BYTES) return false;
    AcquireSRWLockExclusive(&packet_lock);
    Packet *p = lease(bits);
    BYTE *data = p ? realloc(p->data, n) : NULL;
    if (data) {
        p->data = data;
        p->out.length = n;
        memcpy(data, src, n);
    }
    ReleaseSRWLockExclusive(&packet_lock);
    return data != NULL;
}

void blood_mf_release(uint64_t bits) {
    AcquireSRWLockExclusive(&packet_lock);
    Packet *p = lease(bits);
    if (p) discard(p);
    ReleaseSRWLockExclusive(&packet_lock);
}

static ULONG STDMETHODCALLTYPE ticket_add(IMFAsyncCallback *cb) {
    return (ULONG)InterlockedIncrement(&((Ticket *)cb)->refs);
}
static ULONG STDMETHODCALLTYPE ticket_drop(IMFAsyncCallback *cb) {
    LONG left = InterlockedDecrement(&((Ticket *)cb)->refs);
    if (!left) free(cb);
    return (ULONG)left;
}
static HRESULT STDMETHODCALLTYPE ticket_query(IMFAsyncCallback *cb, REFIID id, void **out) {
    if (!out) return E_POINTER;
    *out = NULL;
    if (!IsEqualIID(id, &IID_IUnknown) && !IsEqualIID(id, &IID_IMFAsyncCallback)) return E_NOINTERFACE;
    *out = cb;
    ticket_add(cb);
    return S_OK;
}
static HRESULT STDMETHODCALLTYPE ticket_params(IMFAsyncCallback *cb, DWORD *flags, DWORD *queue) {
    (void)cb; (void)flags; (void)queue;
    return E_NOTIMPL;
}
static HRESULT STDMETHODCALLTYPE ticket_done(IMFAsyncCallback *cb, IMFAsyncResult *result) {
    (void)result;
    InterlockedExchange(&((Ticket *)cb)->done, 1);
    return S_OK;
}
static IMFAsyncCallbackVtbl ticket_vtable = {
    ticket_query, ticket_add, ticket_drop, ticket_params, ticket_done
};

uint64_t blood_mf_completed(uint64_t id) {
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    uint64_t bits = 0;
    if (s) for (unsigned i = 0; i < s->tickets; ++i) {
        Ticket *t = s->pending[i];
        if (!InterlockedCompareExchange(&t->done, 0, 0)) continue;
        bits = t->token;
        s->pending[i] = s->pending[--s->tickets];
        ticket_drop(&t->callback);
        break;
    }
    ReleaseSRWLockExclusive(&guard);
    return bits;
}

static bool set_value(Session *s, const GUID *key, uint32_t value, bool boolean) {
    if (!s->api) return false;
    VARIANT v = {0};
    v.vt = boolean ? VT_BOOL : VT_UI4;
    if (boolean) v.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
    else v.ulVal = value;
    HRESULT hr = ICodecAPI_SetValue(s->api, key, &v);
    if (FAILED(hr)) s->fail_hr = hr;
    return SUCCEEDED(hr);
}

static bool controls(Session *s) {
    Settings c = s->cfg;
    HRESULT qhr = IMFTransform_QueryInterface(s->mft, &IID_ICodecAPI, (void **)&s->api);
    if (FAILED(qhr)) { s->fail_hr = qhr; return false; }
    if (!set_value(s, &CODECAPI_AVEncCommonRateControlMode, c.mode, false)) return false;
    bool mean_ok = true;
    if (c.mode != eAVEncCommonRateControlMode_Quality)
        mean_ok = set_value(s, &CODECAPI_AVEncCommonMeanBitRate, c.kbps * 1000, false);
    if (c.mode == eAVEncCommonRateControlMode_PeakConstrainedVBR) {
        if (!set_value(s, &CODECAPI_AVEncCommonMaxBitRate, c.peak * 1000, false)) return false;
        if (!mean_ok) set_value(s, &CODECAPI_AVEncCommonMeanBitRate, c.kbps * 1000, false);
    }
    if (c.mode == eAVEncCommonRateControlMode_Quality &&
        !set_value(s, &CODECAPI_AVEncCommonQuality, c.quality, false)) return false;
    set_value(s, &CODECAPI_AVEncMPVGOPSize, c.keyint, false);
    set_value(s, &CODECAPI_AVEncMPVDefaultBPictureCount, 0, false);
    if (c.codec == AVC && ICodecAPI_IsSupported(s->api, &CODECAPI_AVEncH264CABACEnable) == S_OK) {
        bool baseline = c.profile == eAVEncH264VProfile_Base ||
                        c.profile == eAVEncH264VProfile_ConstrainedBase;
        set_value(s, &CODECAPI_AVEncH264CABACEnable, baseline ? 0 : 1, true);
    }
    set_value(s, &CODECAPI_AVEncCommonQualityVsSpeed, c.speed, false);
    /* Match Rust mf.rs: set CODECAPI_AVLowLatencyMode only. Setting
     * CODECAPI_AVEncCommonLowLatency as well clamps some AMD MFTs to 1
     * input credit, preventing pipelining at 60 fps. */
    if (c.low_latency) set_value(s, &CODECAPI_AVLowLatencyMode, 1, true);
    return true;
}

static bool configure_type(Session *s, bool output, bool force_bitrate) {
    IMFMediaType *mt = NULL;
    if (FAILED(api_MFCreateMediaType(&mt))) return false;
    Settings c = s->cfg;
    bool ok = false;
#define ATTR(k,v) if (FAILED(IMFMediaType_SetUINT32(mt, &MF_MT_##k, (v)))) goto done
#define PAIR(k,x,y) if (FAILED(IMFMediaType_SetUINT64(mt, &MF_MT_##k, ((UINT64)(x) << 32) | (y)))) goto done
    bool ten = c.codec == HEVC && c.bit_depth == 10;
    const GUID *major = c.codec ? &MFMediaType_Video : &MFMediaType_Audio;
    const GUID *format = output ? subtype(c.codec)
        : (c.codec ? (ten ? &MFVideoFormat_P010 : &MFVideoFormat_NV12) : &MFAudioFormat_PCM);
    if (FAILED(IMFMediaType_SetGUID(mt, &MF_MT_MAJOR_TYPE, major)) ||
        FAILED(IMFMediaType_SetGUID(mt, &MF_MT_SUBTYPE, format))) goto done;
    bool omit_bitrate = false;
    if (c.codec == AAC) {
        ATTR(AUDIO_NUM_CHANNELS, c.channels);
        ATTR(AUDIO_SAMPLES_PER_SECOND, c.rate);
        ATTR(AUDIO_BITS_PER_SAMPLE, 16);
        ATTR(AUDIO_AVG_BYTES_PER_SECOND, output ? c.kbps * 125 : c.rate * c.channels * 2);
        if (output) {
            ATTR(AAC_PAYLOAD_TYPE, 0);
        } else {
            ATTR(AUDIO_BLOCK_ALIGNMENT, c.channels * 2);
            ATTR(ALL_SAMPLES_INDEPENDENT, TRUE);
        }
    } else {
        PAIR(FRAME_SIZE, c.width, c.height);
        PAIR(FRAME_RATE, c.num, c.den);
        PAIR(PIXEL_ASPECT_RATIO, 1, 1);
        ATTR(INTERLACE_MODE, MFVideoInterlace_Progressive);
        ATTR(VIDEO_PRIMARIES, MFVideoPrimaries_BT709);
        ATTR(TRANSFER_FUNCTION, MFVideoTransFunc_709);
        ATTR(YUV_MATRIX, MFVideoTransferMatrix_BT709);
        ATTR(VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
        if (output) {
            /* MF_MT_VIDEO_PROFILE is an alias of MF_MT_MPEG2_PROFILE. */
            uint32_t profile = c.profile;
            if (c.codec == HEVC && !profile)
                profile = ten ? eAVEncH265VProfile_Main_420_10 : eAVEncH265VProfile_Main_420_8;
            omit_bitrate = !force_bitrate && (c.codec == AVC || c.codec == HEVC) &&
                           c.mode == eAVEncCommonRateControlMode_Quality;
            if (!omit_bitrate) { ATTR(AVG_BITRATE, c.kbps * 1000); }
            if (profile) { ATTR(MPEG2_PROFILE, profile); }
            if (c.level) { ATTR(MPEG2_LEVEL, c.level); }
        } else {
            uint64_t bpp = ten ? 2u : 1u;
            uint64_t stride = (uint64_t)c.width * bpp;
            uint64_t sample_size = (uint64_t)c.width * (uint64_t)c.height * 3u * bpp / 2u;
            if (stride > UINT32_MAX || sample_size > UINT32_MAX) goto done;
            ATTR(DEFAULT_STRIDE, (UINT32)stride);
            ATTR(SAMPLE_SIZE, (UINT32)sample_size);
            ATTR(FIXED_SIZE_SAMPLES, TRUE);
            ATTR(ALL_SAMPLES_INDEPENDENT, TRUE);
        }
    }
    HRESULT thr = output ? IMFTransform_SetOutputType(s->mft, s->output, mt, 0)
                         : IMFTransform_SetInputType(s->mft, s->input, mt, 0);
    ok = SUCCEEDED(thr);
    if (!ok && output && omit_bitrate &&
        SUCCEEDED(IMFMediaType_SetUINT32(mt, &MF_MT_AVG_BITRATE, c.kbps * 1000))) {
        thr = IMFTransform_SetOutputType(s->mft, s->output, mt, 0);
        ok = SUCCEEDED(thr);
        if (ok) s->need_bitrate = true;
    }
    if (!ok) s->fail_hr = thr;
done:
    IMFMediaType_Release(mt);
    return ok;
#undef ATTR
#undef PAIR
}

static bool read_asc(Session *s) {
    IMFMediaType *mt = NULL;
    if (FAILED(IMFTransform_GetOutputCurrentType(s->mft, s->output, &mt))) return false;
    BYTE *data = NULL;
    UINT32 n = 0;
    HRESULT hr = IMFMediaType_GetAllocatedBlob(mt, &MF_MT_USER_DATA, &data, &n);
    IMFMediaType_Release(mt);
    /* HEAACWAVEINFO after WAVEFORMATEX: six WORDs before AudioSpecificConfig. */
    if (SUCCEEDED(hr) && n >= 14) memcpy(s->asc, data + 12, 2);
    CoTaskMemFree(data);
    return s->asc[0] != 0;
}

static void bind_device(Session *s) {
    if (!api_MFCreateDXGIDeviceManager || !api_MFCreateDXGISurfaceBuffer || !api_MFCreateTrackedSample) return;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    if (blood_dxgi_acquire(0, &device, &context) != 0) return;
    s->pinned = true;
    /* MF can submit on private work queues. Protect the shared immediate
     * context before handing the device to the manager. */
    static const GUID multithread_iid = {0x9b7e4e00,0x342c,0x4106,{0xa1,0x9f,0x4f,0x27,0x04,0xf6,0x89,0xf0}};
    ID3D11Multithread *mt = NULL;
    if (FAILED(ID3D11DeviceContext_QueryInterface(context, &multithread_iid, (void **)&mt))) return;
    blood_dxgi_lock_context();
    ID3D11Multithread_SetMultithreadProtected(mt, TRUE);
    blood_dxgi_unlock_context();
    ID3D11Multithread_Release(mt);
    UINT reset;
    IMFDXGIDeviceManager *mgr = NULL;
    HRESULT bhr = api_MFCreateDXGIDeviceManager(&reset, &mgr);
    if (FAILED(bhr)) { s->fail_hr = bhr; return; }
    bhr = IMFDXGIDeviceManager_ResetDevice(mgr, (IUnknown *)device, reset);
    if (SUCCEEDED(bhr)) bhr = IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_SET_D3D_MANAGER, (ULONG_PTR)mgr);
    if (SUCCEEDED(bhr)) s->manager = mgr;
    else { s->fail_hr = bhr; IMFDXGIDeviceManager_Release(mgr); }
}

static void detach(Session *s) {
    if (s->mft) {
        if (s->streaming) {
            IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_COMMAND_FLUSH, 0);
            IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            s->streaming = false;
        }
        if (s->manager) IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_SET_D3D_MANAGER, 0);
    }
    if (s->api) { ICodecAPI_Release(s->api); s->api = NULL; }
    if (s->events) { IMFMediaEventGenerator_Release(s->events); s->events = NULL; }
    if (s->activation) {
        IMFActivate_ShutdownObject(s->activation);
        IMFActivate_Release(s->activation);
        s->activation = NULL;
    }
    if (s->mft) { IMFTransform_Release(s->mft); s->mft = NULL; }
    if (s->manager) { IMFDXGIDeviceManager_Release(s->manager); s->manager = NULL; }
    if (s->pinned) { blood_dxgi_release(); s->pinned = false; }
    s->credits = s->have_output = 0;
    s->drain_seen = s->fault = false;
}

static int pump(Session *s);

static uint64_t now_us(void) {
    LARGE_INTEGER freq, counter;
    if (!QueryPerformanceFrequency(&freq) || !freq.QuadPart || !QueryPerformanceCounter(&counter))
        return GetTickCount64() * 1000ULL;
    uint64_t q = (uint64_t)counter.QuadPart, f = (uint64_t)freq.QuadPart;
    return (q / f) * 1000000ULL + (q % f) * 1000000ULL / f;
}

static void wait_step(HANDLE *timer, uint32_t us) {
    if (!*timer) {
        *timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                        TIMER_MODIFY_STATE | SYNCHRONIZE);
    }
    if (*timer) {
        LARGE_INTEGER due;
        due.QuadPart = -(LONGLONG)us * 10;
        if (SetWaitableTimer(*timer, &due, 0, NULL, NULL, FALSE)) {
            WaitForSingleObject(*timer, (us + 999) / 1000 + 2);
            return;
        }
    }
    Sleep(1);
}

/* Pump an async MFT until an input credit arrives or timeout_ms elapses.
 * Every caller holds guard exclusively; release it across each sleep so
 * packet readers do not stall (including while blood_mf_open waits on an
 * unpublished session with id == 0), then re-verify published sessions. */
static bool gpu_lost(Session *s) {
    if (!s->pinned) return false;
    int32_t hr = blood_dxgi_removed_reason();
    if (!hr) return false;
    s->last_hr = (HRESULT)hr;
    s->fault = true;
    return true;
}

static int wait_credit(Session *s, uint64_t id, uint32_t timeout_ms) {
    if (!s->events) return 0;
    if (gpu_lost(s)) return FAULT;
    if (pump(s)) return FAULT;
    if (s->credits) return 0;
    if (!timeout_ms) return BUSY;
    uint64_t deadline = now_us() + (uint64_t)timeout_ms * 1000ULL;
    HANDLE timer = NULL;
    int rc = BUSY;
    while (!s->credits) {
        if (gpu_lost(s)) { rc = FAULT; break; }
        uint64_t now = now_us();
        if (now >= deadline) break;
        uint64_t left = deadline - now;
        uint32_t step = left < CREDIT_STEP_US ? (uint32_t)left : CREDIT_STEP_US;
        ReleaseSRWLockExclusive(&guard);
        wait_step(&timer, step ? step : 1);
        AcquireSRWLockExclusive(&guard);
        if (id && session(id) != s) { rc = STALE; break; }
        if (gpu_lost(s) || pump(s)) { rc = FAULT; break; }
        if (s->credits) { rc = 0; break; }
    }
    if (timer) CloseHandle(timer);
    return rc;
}

static int note_cfg_fail(Session *s, const char *stage, HRESULT hr) {
    s->fail_stage = stage;
    s->fail_hr = hr;
    return FAULT;
}

static void append_hw_reject(Session *s, UINT32 idx, const char *stage, HRESULT hr) {
    if (idx >= 4 || !stage) return;
    static const char hex[] = "0123456789ABCDEF";
    char item[64];
    size_t p = 0;
    size_t sl = strlen(stage);
    if (sl > 40) sl = 40;
    memcpy(item + p, stage, sl);
    p += sl;
    if (FAILED(hr)) {
        uint32_t u = (uint32_t)hr;
        memcpy(item + p, " (0x", 4); p += 4;
        for (int k = 7; k >= 0; --k) item[p++] = hex[(u >> (k * 4)) & 0xfu];
        item[p++] = ')';
    }
    item[p] = '\0';
    size_t cur = strlen(s->hw_reject);
    size_t sep = cur ? 2u : 0u;
    if (cur + sep + p + 1u > sizeof s->hw_reject) return;
    if (sep) { s->hw_reject[cur++] = ';'; s->hw_reject[cur++] = ' '; }
    memcpy(s->hw_reject + cur, item, p + 1u);
}

static int configure(Session *s, IMFActivate *a, bool hw, bool begin_stream,
                     bool force_bitrate, uint32_t credit_ms, uint64_t id) {
    s->fail_stage = NULL;
    s->fail_hr = S_OK;
    bool ten = s->cfg.codec == HEVC && s->cfg.bit_depth == 10;
    /* Hardware 10-bit HEVC requires native (non-split) D3D11 P010 surfaces;
     * never silently fall back to a CPU download on a hardware transform. */
    if (hw && ten && !blood_dxgi_native_format(DXGI_FORMAT_P010)) return note_cfg_fail(s, "P010 unsupported", S_OK);
    HRESULT hr = IMFActivate_ActivateObject(a, &IID_IMFTransform, (void **)&s->mft);
    if (FAILED(hr)) return note_cfg_fail(s, "ActivateObject", hr);
    IMFActivate_AddRef(a);
    s->activation = a;
    s->hw = hw;
    s->has_clsid = hw && SUCCEEDED(IMFActivate_GetGUID(a, &MFT_TRANSFORM_CLSID_Attribute, &s->clsid));
    UINT32 async = 0, aware = 0;
    IMFAttributes *attr = NULL;
    if (SUCCEEDED(IMFTransform_GetAttributes(s->mft, &attr))) {
        IMFAttributes_GetUINT32(attr, &MF_TRANSFORM_ASYNC, &async);
        IMFAttributes_GetUINT32(attr, &MF_SA_D3D11_AWARE, &aware);
        hr = async ? IMFAttributes_SetUINT32(attr, &MF_TRANSFORM_ASYNC_UNLOCK, 1) : S_OK;
        IMFAttributes_Release(attr);
        if (FAILED(hr)) return note_cfg_fail(s, "MF_TRANSFORM_ASYNC_UNLOCK", hr);
        if (async) {
            hr = IMFTransform_QueryInterface(s->mft, &IID_IMFMediaEventGenerator, (void **)&s->events);
            if (FAILED(hr)) return note_cfg_fail(s, "IMFMediaEventGenerator", hr);
        }
        if (hw && aware) bind_device(s);
    }
    /* Require async D3D11 binding on hardware MFTs so a transform belonging to
     * another adapter (or lacking zero-copy input) falls through cleanly. */
    if (hw && (!async || !aware || !s->manager)) return note_cfg_fail(s, "D3D11 bind", s->fail_hr);
    s->input = s->output = 0;
    HRESULT ids = IMFTransform_GetStreamIDs(s->mft, 1, &s->input, 1, &s->output);
    if (FAILED(ids) && ids != E_NOTIMPL) return note_cfg_fail(s, "GetStreamIDs", ids);
    if (begin_stream && s->cfg.codec && !controls(s)) return note_cfg_fail(s, "ICodecAPI", s->fail_hr);
    if (!configure_type(s, true, force_bitrate)) return note_cfg_fail(s, "SetOutputType", s->fail_hr);
    if (!configure_type(s, false, false)) return note_cfg_fail(s, "SetInputType", s->fail_hr);
    if (!begin_stream) return 0;
    if (!s->cfg.codec && !read_asc(s)) return note_cfg_fail(s, "read_asc", S_OK);
    hr = IMFTransform_GetOutputStreamInfo(s->mft, s->output, &s->stream);
    if (FAILED(hr)) return note_cfg_fail(s, "GetOutputStreamInfo", hr);
    hr = IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    if (FAILED(hr)) return note_cfg_fail(s, "BEGIN_STREAMING", hr);
    s->streaming = true;
    hr = IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    if (FAILED(hr)) return note_cfg_fail(s, "START_OF_STREAM", hr);
    if (!s->events) return 0;
    int wrc = wait_credit(s, id, credit_ms);
    if (wrc == BUSY) (void)note_cfg_fail(s, "wait_credit", HRESULT_FROM_WIN32(ERROR_TIMEOUT));
    else if (wrc != 0 && wrc != STALE) (void)note_cfg_fail(s, "wait_credit", s->last_hr);
    return wrc;
}

static bool hevc10_candidate(IMFActivate *a, bool hw) {
    Session probe = {0};
    probe.cfg = (Settings){
        .codec = HEVC, .width = 1280, .height = 720, .num = 30, .den = 1,
        .profile = eAVEncH265VProfile_Main_420_10, .keyint = 60,
        .mode = eAVEncCommonRateControlMode_CBR, .kbps = 6000, .bit_depth = 10,
    };
    bool ok = configure(&probe, a, hw, false, false, 0, 0) == 0;
    detach(&probe);
    return ok;
}

/* only_hw: -1 tries hardware then software (open); 0 or 1 stays on the
 * session's existing tier across drain/Cover restarts. */
static int attach(Session *s, uint64_t id, int only_hw) {
    int rc = DISABLED;
    bool pinned = false;
    if (only_hw < 0) s->hw_reject[0] = '\0';
    int hi = only_hw >= 0 ? only_hw : (s->cfg.codec != AAC ? 1 : 0);
    int lo = only_hw >= 0 ? only_hw : 0;
    for (int hw = hi; hw >= lo; --hw) {
        IMFActivate **items;
        UINT32 n = enumerate(s->cfg.codec, hw != 0, &items, &pinned);
        for (UINT32 j = 0; j < n; ++j) {
            if (hw != 0 && !s->ever_live_output) {
                GUID clsid = {0};
                bool has_clsid = SUCCEEDED(IMFActivate_GetGUID(items[j], &MFT_TRANSFORM_CLSID_Attribute, &clsid));
                if (is_hw_stalled(s->cfg.codec, s->cfg.bit_depth, has_clsid, &clsid)) {
                    append_hw_reject(s, j, "stalled with no output", HRESULT_FROM_WIN32(WAIT_TIMEOUT));
                    continue;
                }
            }
            bool prev_br = s->need_bitrate;
            bool retry_br = !prev_br && (s->cfg.codec == AVC || s->cfg.codec == HEVC) &&
                            s->cfg.mode == eAVEncCommonRateControlMode_Quality;
            uint32_t first_ms = retry_br ? FIRST_CREDIT_MS / 2 : FIRST_CREDIT_MS;
            int crc = configure(s, items[j], hw != 0, true, prev_br, first_ms, id);
            if (crc == BUSY && retry_br && !s->need_bitrate) {
                /* Some MFTs accept Quality output without MF_MT_AVG_BITRATE
                 * yet never post a first input credit; retry once with it. */
                detach(s);
                crc = configure(s, items[j], hw != 0, true, true, FIRST_CREDIT_MS - first_ms, id);
                if (!crc) s->need_bitrate = true;
            }
            if (crc == STALE) {
                free_list(items, n);
                if (pinned) blood_dxgi_release();
                return STALE;
            }
            if (!crc) {
                free_list(items, n);
                if (pinned) blood_dxgi_release();
                return 0;
            }
            if (hw != 0) append_hw_reject(s, j, s->fail_stage, s->fail_hr);
            s->need_bitrate = prev_br;
            if (s->cfg.bit_depth != 10) rc = BAD;
            detach(s);
        }
        free_list(items, n);
    }
    if (pinned) blood_dxgi_release();
    return rc;
}

int32_t blood_mf_open(const Settings *cfg, uint64_t *id) {
    *id = 0;
    if (cfg->codec > AV1) return DISABLED;
    if (!cfg->kbps || cfg->kbps > UINT32_MAX / 1000 || cfg->peak > UINT32_MAX / 1000) return BAD;
    Settings resolved = *cfg;
    if (!cfg->codec) {
        if (cfg->bit_depth || (cfg->rate != 44100 && cfg->rate != 48000) || !cfg->channels || cfg->channels > 2 ||
            (cfg->kbps != 96 && cfg->kbps != 128 && cfg->kbps != 160 && cfg->kbps != 192)) return BAD;
    } else {
        if (!cfg->width || !cfg->height || cfg->width > 8192 || cfg->height > 8192 ||
            ((cfg->width | cfg->height) & 1) || !cfg->num || !cfg->den || !cfg->keyint) return BAD;
        if (!resolved.bit_depth) resolved.bit_depth = 8;
        if (resolved.bit_depth != 8 && !(resolved.codec == HEVC && resolved.bit_depth == 10)) return BAD;
        if (resolved.codec == HEVC) {
            uint32_t want = resolved.bit_depth == 10 ? eAVEncH265VProfile_Main_420_10
                                                     : eAVEncH265VProfile_Main_420_8;
            if (resolved.profile && resolved.profile != want) return BAD;
            resolved.profile = want;
        }
    }
    AcquireSRWLockExclusive(&guard);
    if (resolved.codec) last_hw_reject[0] = '\0';
    int rc = BUSY;
    bool room = false;
    for (unsigned i = 0; i < SESSIONS; ++i) {
        if (!sessions[i] && generations[i] != UINT32_MAX) { room = true; break; }
    }
    if (room) {
        if (!start()) {
            rc = DISABLED;
        } else {
            Session *s = calloc(1, sizeof *s);
            if (s) {
                s->cfg = resolved;
                rc = attach(s, 0, -1);
                if (resolved.codec && (rc || !s->hw)) {
                    memcpy(last_hw_reject, s->hw_reject, sizeof last_hw_reject);
                }
                if (!rc) {
                    /* attach() may release guard while waiting for the first
                     * input credit; pick a free slot only after it returns. */
                    rc = BUSY;
                    for (unsigned i = 0; i < SESSIONS; ++i) {
                        if (sessions[i] || generations[i] == UINT32_MAX) continue;
                        sessions[i] = s;
                        *id = ((uint64_t)++generations[i] << 32) | i;
                        rc = 0;
                        break;
                    }
                    if (rc) {
                        detach(s);
                        clear_queue(s);
                        free(s);
                    }
                } else {
                    free(s);
                }
            }
        }
    }
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

/* Drain a started, healthy, undrained async MFT while discarding its output
 * before teardown, so an in-flight RTWorkQ callback (e.g. nvEncMFTH264x.dll)
 * does not race COMMAND_FLUSH / ShutdownObject. Caller holds guard or owns
 * the unpublished session exclusively (packets[] uses packet_lock). */
static void drain_discard(Session *s) {
    if (!s->mft || !s->events || !s->streaming || !s->started || s->drained || s->fault || gpu_lost(s)) return;
    clear_queue(s);
    if (!s->draining) {
        if (FAILED(IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_NOTIFY_END_OF_STREAM, s->input)) ||
            FAILED(IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_COMMAND_DRAIN, 0))) {
            return;
        }
        s->draining = true;
        s->drain_seen = false;
        s->credits = 0;
    }
    ULONGLONG end = GetTickCount64() + 2000;
    while (!s->drained) {
        clear_queue(s);
        if (gpu_lost(s) || pump(s) || s->drained || GetTickCount64() > end) break;
        Sleep(1);
    }
    clear_queue(s);
}

void blood_mf_close(uint64_t id) {
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    if (s) sessions[(unsigned)id] = NULL;
    ReleaseSRWLockExclusive(&guard);
    if (s) {
        drain_discard(s);
        clear_queue(s);
        detach(s);
        while (s->tickets) ticket_drop(&s->pending[--s->tickets]->callback);
        free(s);
    }
}

static IMFSample *memory_sample(DWORD size, DWORD alignment) {
    /* 8192x8192 P010 is 192 MiB (MAX_BYTES * 3). */
    if (!size || size > MAX_BYTES * 3u) return NULL;
    IMFSample *sample = NULL;
    IMFMediaBuffer *buffer = NULL;
    if (FAILED(api_MFCreateSample(&sample))) return NULL;
    HRESULT hr = (alignment > 1 && (alignment & (alignment - 1)) == 0)
        ? api_MFCreateAlignedMemoryBuffer(size, alignment - 1, &buffer)
        : api_MFCreateMemoryBuffer(size, &buffer);
    if (SUCCEEDED(hr)) {
        hr = IMFSample_AddBuffer(sample, buffer);
        IMFMediaBuffer_Release(buffer);
    }
    if (FAILED(hr)) { IMFSample_Release(sample); return NULL; }
    return sample;
}

static bool header(Session *s, Stamp m, const BYTE *first, DWORD len) {
    if (!s->cfg.codec) return enqueue(s, s->asc, 2, m, 3);
    IMFMediaType *mt = NULL;
    BYTE *blob = NULL;
    UINT32 size = 0;
    if (SUCCEEDED(IMFTransform_GetOutputCurrentType(s->mft, s->output, &mt))) {
        IMFMediaType_GetAllocatedBlob(mt, &MF_MT_MPEG_SEQUENCE_HEADER, &blob, &size);
        IMFMediaType_Release(mt);
    }
    /* Some hardware MFTs emit the parameter sets in the first IDR only. */
    bool ok = size ? enqueue(s, blob, size, m, 3) : enqueue(s, first, len, m, 3);
    CoTaskMemFree(blob);
    return ok;
}

static bool collect(Session *s, IMFSample *sample) {
    IMFMediaBuffer *buf = NULL;
    if (FAILED(IMFSample_ConvertToContiguousBuffer(sample, &buf))) return false;
    BYTE *ptr;
    DWORD size;
    bool ok = false;
    if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &ptr, NULL, &size))) {
        Stamp m;
        if (s->cfg.codec) {
            if (s->sent == s->received) goto unlock;
            m = s->stamps[s->received % DEPTH];
        } else {
            int64_t unit = 1024 * (TICKS / s->cfg.rate);
            if (s->units > (uint64_t)(INT64_MAX / unit)) goto unlock;
            int64_t delta = ((int64_t)s->units - 1) * unit;
            if (delta > 0 && s->start > INT64_MAX - delta) goto unlock;
            m = (Stamp){s->start + delta, unit, s->epoch, s->track};
        }
        UINT32 key = 0;
        IMFSample_GetUINT32(sample, &MFSampleExtension_CleanPoint, &key);
        if (!s->header && !header(s, m, ptr, size)) goto unlock;
        s->header = true;
        ok = enqueue(s, ptr, size, m, key || !s->cfg.codec ? 0 : 1);
        if (ok) {
            ++s->units;
            ++s->received;
            s->stall_since_us = s->last_stall_check_us = 0;
            if (s->cfg.codec && m.track != 0) s->ever_live_output = true;
        }
unlock:
        IMFMediaBuffer_Unlock(buf);
    }
    IMFMediaBuffer_Release(buf);
    return ok;
}

static int output_one(Session *s) {
    MFT_OUTPUT_DATA_BUFFER out = {0};
    out.dwStreamID = s->output;
    DWORD status = 0;
    IMFSample *owned = NULL;
    if (!(s->stream.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
        owned = memory_sample(s->stream.cbSize, s->stream.cbAlignment);
        if (!owned) { s->last_hr = E_OUTOFMEMORY; return FAULT; }
        out.pSample = owned;
    }
    HRESULT hr = IMFTransform_ProcessOutput(s->mft, 0, 1, &out, &status);
    if (out.pEvents) IMFCollection_Release(out.pEvents);
    int rc = FAULT;
    if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) rc = 0;
    else if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
        IMFMediaType *mt = NULL;
        if (SUCCEEDED(IMFTransform_GetOutputAvailableType(s->mft, s->output, 0, &mt))) {
            GUID type;
            UINT32 profile = 0;
            bool profile_ok = !(s->cfg.codec == HEVC && s->cfg.bit_depth == 10) ||
                FAILED(IMFMediaType_GetUINT32(mt, &MF_MT_MPEG2_PROFILE, &profile)) ||
                profile == eAVEncH265VProfile_Main_420_10;
            if (profile_ok &&
                SUCCEEDED(IMFMediaType_GetGUID(mt, &MF_MT_SUBTYPE, &type)) &&
                IsEqualGUID(&type, subtype(s->cfg.codec)) &&
                SUCCEEDED(IMFTransform_SetOutputType(s->mft, s->output, mt, 0)) &&
                SUCCEEDED(IMFTransform_GetOutputStreamInfo(s->mft, s->output, &s->stream))) {
                s->header = false;
                s->stall_since_us = s->last_stall_check_us = 0;
                rc = 1;
            }
            IMFMediaType_Release(mt);
        }
    } else if (SUCCEEDED(hr)) {
        if (!out.pSample) rc = s->events ? 0 : 1;
        else if (collect(s, out.pSample)) rc = 1;
    }
    if (rc < 0) s->last_hr = FAILED(hr) ? hr : E_FAIL;
    if (out.pSample && out.pSample != owned) IMFSample_Release(out.pSample);
    if (owned) IMFSample_Release(owned);
    return rc;
}

/* Isolated test hook (enabled only when ISOCAST_SOCKET is set by the host).
 * Modes: 1=hw:N, 2=live:N, 3=slow:MS, 4=mid:K, 5=empty_drain. */
static bool test_stall_holding(Session *s, bool *drop_credits, bool *fake_empty_drain) {
    *drop_credits = false;
    *fake_empty_drain = false;
    uint32_t cfg = (uint32_t)InterlockedCompareExchange(&test_stall_cfg, 0, 0);
    if (!cfg || !s->hw || !s->cfg.codec || !s->started) return false;
    uint32_t mode = cfg >> 24;
    uint32_t param = cfg & 0xffffffu;
    if (mode == 1) {
        uint32_t limit = param ? param : 1u;
        if (s->sent >= limit) *drop_credits = true;
        return true;
    }
    if (mode == 2) {
        if (!s->live_sent) return false;
        uint32_t limit = param ? param : 1u;
        if (s->live_sent >= limit) *drop_credits = true;
        return true;
    }
    if (mode == 3) {
        if (s->received > 0 || !s->first_send_us) return false;
        return now_us() - s->first_send_us < (uint64_t)param * 1000ULL;
    }
    if (mode == 4) {
        uint32_t after = param ? param : 1u;
        if (!s->ever_live_output || s->received < after) return false;
        *drop_credits = true;
        return true;
    }
    if (mode == 5) {
        if (s->draining) *fake_empty_drain = true;
        return true;
    }
    return false;
}

/* Detect a hardware video MFT that accepted input and never produced a first
 * output packet. Never triggers on software MFTs, after any live output has
 * been produced, or on D3D11 device removal. */
static bool check_first_output_stall(Session *s, bool draining_now) {
    if (!s->hw || !s->cfg.codec || !s->started || s->received > 0 || s->ever_live_output || s->fault)
        return false;
    if (gpu_lost(s)) return true;
    if (is_hw_stalled(s->cfg.codec, s->cfg.bit_depth, s->has_clsid, &s->clsid)) {
        s->fault = true;
        s->last_hr = HRESULT_FROM_WIN32(WAIT_TIMEOUT);
        return true;
    }
    uint64_t now = now_us();
    uint64_t stamp = now ? now : 1;
    uint64_t gap_us = (uint64_t)STALL_GAP_MS * 1000ULL;
    /* Do not penalise a non-draining async MFT that is still requesting input
     * (credits > 0) while buffering a few frames at low fps or while paused. */
    bool deep_active = s->sent >= STALL_DEEP_SENT && s->last_send_us &&
                       stamp >= s->last_send_us && stamp - s->last_send_us <= gap_us;
    bool waiting = draining_now || s->draining || (s->events && !s->credits) || deep_active;
    if (!waiting) {
        s->stall_since_us = s->last_stall_check_us = 0;
        return false;
    }
    /* Ignore a long gap between pump() calls (e.g. a sibling drain or brief
     * OS/thread pause), matching BP_STALL_GAP_US with headroom for 1 fps. */
    if (!s->stall_since_us || (s->last_stall_check_us && stamp > s->last_stall_check_us &&
                               stamp - s->last_stall_check_us > gap_us)) {
        s->stall_since_us = s->last_stall_check_us = stamp;
        return false;
    }
    s->last_stall_check_us = stamp;
    if (stamp - s->stall_since_us < (uint64_t)FIRST_OUTPUT_MS * 1000ULL) return false;
    mark_hw_stalled(s->cfg.codec, s->cfg.bit_depth, s->has_clsid, &s->clsid);
    s->fault = true;
    s->last_hr = HRESULT_FROM_WIN32(WAIT_TIMEOUT);
    return true;
}

static int pump(Session *s) {
    if (s->fault) return FAULT;
    if (s->drained) return 0;
    unsigned steps = 0;
    while (steps < 4 * DEPTH) {
        if (s->events) {
            bool progress = false;
            while (steps < 4 * DEPTH) {
                IMFMediaEvent *event = NULL;
                HRESULT hr = IMFMediaEventGenerator_GetEvent(s->events, MF_EVENT_FLAG_NO_WAIT, &event);
                if (hr == MF_E_NO_EVENTS_AVAILABLE) break;
                if (FAILED(hr)) { s->last_hr = hr; goto broken; }
                ++steps;
                progress = true;
                MediaEventType type = MEUnknown;
                HRESULT status = E_FAIL;
                IMFMediaEvent_GetType(event, &type);
                IMFMediaEvent_GetStatus(event, &status);
                IMFMediaEvent_Release(event);
                if (FAILED(status) || type == MEError) { s->last_hr = FAILED(status) ? status : E_FAIL; goto broken; }
                if (type == METransformNeedInput && !s->draining && s->credits < UINT32_MAX) ++s->credits;
                if (type == METransformHaveOutput) {
                    if (s->have_output == UINT32_MAX) goto broken;
                    ++s->have_output;
                }
                if (type == METransformDrainComplete) s->drain_seen = true;
            }
            bool drop_credits = false, fake_empty_drain = false;
            bool holding = test_stall_holding(s, &drop_credits, &fake_empty_drain);
            if (drop_credits) s->credits = 0;
            if (fake_empty_drain) { s->drained = true; return 0; }
            if (!holding) {
                while (s->have_output && s->count + 2 <= DEPTH && steps < 4 * DEPTH) {
                    --s->have_output;
                    ++steps;
                    progress = true;
                    if (output_one(s) < 0) goto broken;
                }
                if (s->drain_seen && !s->have_output) { s->drained = true; return 0; }
            }
            if (!progress) break;
        } else {
            if (s->count + 2 > DEPTH) break;
            ++steps;
            int rc = output_one(s);
            if (rc < 0) goto broken;
            if (!rc) {
                if (s->draining) s->drained = true;
                return 0;
            }
        }
    }
    if (check_first_output_stall(s, false)) return FAULT;
    return 0;
broken:
    if (SUCCEEDED(s->last_hr)) s->last_hr = E_FAIL;
    s->fault = true;
    return FAULT;
}

/* Recreate the encoder at a privacy cut. Flushing alone need not discard
 * references or previously signalled asynchronous output events. */
static int ready(Session *s, uint64_t id, uint64_t epoch) {
    if (epoch < s->epoch) return EPOCH;
    if ((s->draining && !s->drained) || s->fault || gpu_lost(s)) return FAULT;
    /* Warm-up and split are fences, not the end of the session. A drained
     * MFT cannot take another sample until it has been restarted. Keep
     * queued output unless a privacy cut invalidates the old epoch. */
    if (s->drained || (s->started && epoch > s->epoch)) {
        int tier = s->hw ? 1 : 0;
        if (epoch > s->epoch) { drain_discard(s); clear_queue(s); s->epoch = epoch; }
        s->draining = s->drained = false;
        detach(s);
        s->sent = s->received = s->since_key = s->samples = 0;
        s->live_sent = 0;
        s->first_send_us = s->last_send_us = s->stall_since_us = s->last_stall_check_us = 0;
        s->units = 0;
        s->started = s->header = false;
        int arc = attach(s, id, tier);
        if (arc == STALE) return STALE;
        if (arc) { s->last_hr = E_FAIL; s->fault = true; return FAULT; }
        s->last_hr = S_OK;
    } else if (epoch > s->epoch) {
        clear_queue(s);
        s->epoch = epoch;
    }
    if (s->started || s->events) {
        if (pump(s)) return FAULT;
    }
    if (s->count + 3 > DEPTH || (s->cfg.codec && s->sent - s->received >= DEPTH)) return BUSY;
    if (s->events && !s->credits) {
        int wrc = wait_credit(s, id, s->started ? CREDIT_WAIT_MS : FIRST_CREDIT_MS);
        if (wrc == STALE || wrc == FAULT) return wrc;
        if (wrc == BUSY && !s->started) { s->fault = true; return FAULT; }
        if (s->count + 3 > DEPTH || (s->cfg.codec && s->sent - s->received >= DEPTH) ||
            !s->credits) return BUSY;
    }
    return 0;
}

static int64_t hundred_ns(int64_t ticks) {
    return (ticks / TICKS) * 10000000 + (ticks % TICKS) * 10000000 / TICKS;
}

static int send_sample(Session *s, IMFSample *sample, Stamp m) {
    if (m.duration <= 0 || m.pts > INT64_MAX - m.duration) return OVERFLOW;
    int64_t start_time = hundred_ns(m.pts);
    HRESULT thr = IMFSample_SetSampleTime(sample, start_time);
    if (SUCCEEDED(thr)) thr = IMFSample_SetSampleDuration(sample, hundred_ns(m.pts + m.duration) - start_time);
    if (FAILED(thr)) { s->last_hr = thr; return FAULT; }
    HRESULT hr = IMFTransform_ProcessInput(s->mft, s->input, sample, 0);
    if (hr == MF_E_NOTACCEPTING) return BUSY;
    if (FAILED(hr)) { s->last_hr = hr; return FAULT; }
    if (s->events) --s->credits;
    if (s->cfg.codec) {
        uint64_t now = now_us();
        uint64_t stamp = now ? now : 1;
        if (!s->sent) s->first_send_us = stamp;
        s->last_send_us = stamp;
        if (m.track != 0) ++s->live_sent;
    }
    s->stamps[s->sent++ % DEPTH] = m;
    s->started = true;
    s->epoch = m.epoch;
    return 0;
}

static int audio_unit(Session *s, const int16_t *pcm, Stamp m) {
    DWORD size = 2048 * s->cfg.channels;
    IMFSample *sample = memory_sample(size, 0);
    if (!sample) return FAULT;
    IMFMediaBuffer *buf;
    int rc = FAULT;
    if (SUCCEEDED(IMFSample_GetBufferByIndex(sample, 0, &buf))) {
        BYTE *dst;
        if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &dst, NULL, NULL))) {
            memcpy(dst, pcm, size);
            IMFMediaBuffer_Unlock(buf);
            if (SUCCEEDED(IMFMediaBuffer_SetCurrentLength(buf, size))) rc = send_sample(s, sample, m);
        }
        IMFMediaBuffer_Release(buf);
    }
    IMFSample_Release(sample);
    return rc;
}

static int16_t quantize(float f) {
    if (f != f) return 0;
    if (f >= 32767.0f / 32768.0f) return 32767;
    if (f <= -1) return -32768;
    return (int16_t)(f * 32768.0f);
}

static int submit_audio(Session *s, uint64_t id, const float *data, unsigned n, int64_t pts, uint64_t epoch, unsigned track) {
    int64_t step = TICKS / s->cfg.rate;
    if (pts < INT64_MIN + step * 1024 || pts > INT64_MAX - step * 2048) return OVERFLOW;
    if (s->started && epoch == s->epoch && (pts != s->next || track != s->track)) return BAD;
    int rc = ready(s, id, epoch);
    if (rc) return rc;
    unsigned ch = s->cfg.channels;
    int16_t pcm[4096];
    memcpy(pcm, s->tail, s->samples * ch * sizeof *pcm);
    for (unsigned i = 0; i < n; ++i)
        for (unsigned j = 0; j < ch; ++j) pcm[(s->samples + i) * ch + j] = quantize(data[j * n + i]);
    unsigned total = n + s->samples;
    if (!s->started) {
        /* The in-box AAC MFT attenuates the initial half-window and returns
         * exactly one AU per input unit. Prime it explicitly, so the edit
         * removes silence rather than the caller's first transient. */
        s->start = s->next = pts;
        s->track = track;
        int16_t silence[2048] = {0};
        Stamp first = {pts - 1024 * step, 1024 * step, epoch, track};
        rc = audio_unit(s, silence, first);
        if (rc) return rc;
        if (pump(s)) return FAULT;
    }
    if (total >= 1024) {
        Stamp m = {pts - s->samples * step, 1024 * step, epoch, track};
        rc = audio_unit(s, pcm, m);
        if (rc) return rc;
    }
    s->samples = total % 1024;
    memcpy(s->tail, pcm + (total - s->samples) * ch, s->samples * ch * sizeof *pcm);
    s->next = pts + n * step;
    s->epoch = epoch;
    s->started = true;
    return 0;
}

int32_t blood_mf_audio(uint64_t id, uint64_t bits, const float *data, size_t len, uint32_t n,
                       uint32_t ch, uint32_t rate, int64_t pts, uint64_t epoch, uint32_t track) {
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    int rc = STALE;
    if (s && !s->cfg.codec) {
        Block *b = bits ? block(bits) : NULL;
        if (bits && (!b || b->frames != n || b->channels != ch)) goto done;
        rc = BAD;
        if (n && n <= 1024 && ch == s->cfg.channels && (!rate || rate == s->cfg.rate) &&
            (b || len == n * ch)) {
            rc = submit_audio(s, id, b ? b->data : data, n, pts, epoch, track);
            if (!rc && b) b->used = false;
        }
    }
done:
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

static IMFSample *staging(Session *s, uint64_t bits) {
    unsigned w = s->cfg.width, h = s->cfg.height;
    uint64_t bpp = s->cfg.bit_depth == 10 ? 2u : 1u;
    uint64_t row = (uint64_t)w * bpp;
    uint64_t y_bytes = row * h;
    uint64_t uv_bytes = row * (h / 2);
    uint64_t total = y_bytes + uv_bytes;
    if (total > MAX_BYTES * 3u) return NULL;
    DWORD size = (DWORD)total;
    IMFSample *sample = memory_sample(size, 0);
    if (!sample) return NULL;
    IMFMediaBuffer *buf;
    bool ok = false;
    if (SUCCEEDED(IMFSample_GetBufferByIndex(sample, 0, &buf))) {
        BYTE *dst;
        if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &dst, NULL, NULL))) {
            uint32_t pitch, height;
            ok = !blood_dxgi_read_plane(bits, 0, dst, (size_t)y_bytes, &pitch, &height) &&
                 pitch == row && height == h &&
                 !blood_dxgi_read_plane(bits, 1, dst + y_bytes, (size_t)uv_bytes, &pitch, &height) &&
                 pitch == row && height == h / 2;
            IMFMediaBuffer_Unlock(buf);
            if (ok) ok = SUCCEEDED(IMFMediaBuffer_SetCurrentLength(buf, size));
        }
        IMFMediaBuffer_Release(buf);
    }
    if (!ok) { IMFSample_Release(sample); return NULL; }
    return sample;
}

static IMFSample *shared_sample(ID3D11Texture2D *texture, Ticket *t) {
    IMFTrackedSample *tracker = NULL;
    IMFMediaBuffer *buf = NULL;
    IMFSample *sample = NULL;
    if (FAILED(api_MFCreateTrackedSample(&tracker))) return NULL;
    if (SUCCEEDED(api_MFCreateDXGISurfaceBuffer(&IID_ID3D11Texture2D, (IUnknown *)texture, 0, FALSE, &buf))) {
        IMF2DBuffer *image = NULL;
        DWORD size = 0;
        if (SUCCEEDED(IMFMediaBuffer_QueryInterface(buf, &IID_IMF2DBuffer, (void **)&image))) {
            IMF2DBuffer_GetContiguousLength(image, &size);
            IMF2DBuffer_Release(image);
        }
        if (size && SUCCEEDED(IMFMediaBuffer_SetCurrentLength(buf, size)) &&
            SUCCEEDED(IMFTrackedSample_QueryInterface(tracker, &IID_IMFSample, (void **)&sample))) {
            if (FAILED(IMFSample_AddBuffer(sample, buf)) ||
                FAILED(IMFTrackedSample_SetAllocator(tracker, &t->callback, NULL))) {
                IMFSample_Release(sample);
                sample = NULL;
            }
        }
        IMFMediaBuffer_Release(buf);
    }
    IMFTrackedSample_Release(tracker);
    return sample;
}

static int submit_video(Session *s, uint64_t id, uint64_t bits, Stamp m, bool force) {
    if (s->tickets >= DEPTH) return BUSY;
    BloodDxgiSurface surface = {0};
    if (blood_dxgi_copy_surface(bits, &surface)) return BAD;
    int rc = BAD;
    DXGI_FORMAT want = s->cfg.bit_depth == 10 ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
    if (surface.width != s->cfg.width || surface.height != s->cfg.height ||
        surface.format != want) goto done;
    rc = ready(s, id, m.epoch);
    if (rc) goto done;
    Ticket *t = calloc(1, sizeof *t);
    if (!t) { rc = BUSY; goto done; }
    t->callback.lpVtbl = &ticket_vtable;
    t->refs = 1;
    t->token = bits;
    IMFSample *sample = NULL;
    if (s->manager && !surface.texture[1]) sample = shared_sample(surface.texture[0], t);
    if (!sample && !(s->hw && s->cfg.bit_depth == 10)) {
        sample = staging(s, bits);
        t->done = 1;
    }
    rc = FAULT;
    bool explicit_key = force || s->force;
    bool request = explicit_key || (s->sent && s->since_key >= s->cfg.keyint);
    if (sample) {
        bool key_ok = true;
        if (request && !set_value(s, &CODECAPI_AVEncVideoForceKeyFrame, 1, false)) {
            bool supported = s->api &&
                ICodecAPI_IsSupported(s->api, &CODECAPI_AVEncVideoForceKeyFrame) == S_OK;
            key_ok = !supported && (!s->sent || !explicit_key);
        }
        if (key_ok) {
            rc = send_sample(s, sample, m);
            if (rc == BUSY) {
                unsigned before = s->count;
                if (pump(s)) rc = FAULT;
                else if (s->count > before && (!s->events || s->credits))
                    rc = send_sample(s, sample, m);
            }
        }
        IMFSample_Release(sample);
    }
    if (rc == FAULT && SUCCEEDED(s->last_hr)) s->last_hr = E_FAIL;
    if (!rc) {
        s->since_key = request ? 1 : s->since_key + 1;
        s->pending[s->tickets++] = t;
        s->force = false;
    } else {
        if (rc == BUSY && explicit_key) s->force = true;
        ticket_drop(&t->callback);
    }
done:
    if (surface.texture[1]) ID3D11Texture2D_Release(surface.texture[1]);
    if (surface.texture[0]) ID3D11Texture2D_Release(surface.texture[0]);
    return rc;
}

int32_t blood_mf_video(uint64_t id, uint64_t bits, int64_t pts, int64_t duration,
                       uint64_t epoch, uint32_t track, bool force) {
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    int rc = s && s->cfg.codec ? submit_video(s, id, bits, (Stamp){pts, duration, epoch, track}, force) : STALE;
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

static int drain(Session *s) {
    if (s->fault || gpu_lost(s)) return FAULT;
    if (s->drained) return 0;
    if (!s->started) { s->drained = s->draining = true; return 0; }
    if (!s->draining) {
        if (pump(s)) return FAULT;
        if (s->count + 3 > DEPTH) return BUSY;
        if (!s->cfg.codec && s->samples) {
            unsigned ch = s->cfg.channels;
            int64_t step = TICKS / s->cfg.rate;
            memset(s->tail + s->samples * ch, 0, (1024 - s->samples) * ch * sizeof(int16_t));
            Stamp m = {s->next - s->samples * step, 1024 * step, s->epoch, s->track};
            int rc = audio_unit(s, s->tail, m);
            if (rc) return rc;
            s->samples = 0;
        }
        HRESULT dhr = IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_NOTIFY_END_OF_STREAM, s->input);
        if (SUCCEEDED(dhr)) dhr = IMFTransform_ProcessMessage(s->mft, MFT_MESSAGE_COMMAND_DRAIN, 0);
        if (FAILED(dhr)) { s->last_hr = dhr; return FAULT; }
        bool had_credits = !s->events || s->credits > 0;
        s->draining = true;
        s->drain_seen = false;
        s->credits = 0;
        if (had_credits) s->stall_since_us = s->last_stall_check_us = 0;
    }
    /* Share now_us() with check_first_output_stall() and latch end_us after
     * the first poll so GetTickCount64() granularity cannot pre-empt it. */
    uint64_t end_us = 0;
    while (!s->drained) {
        if (gpu_lost(s) || pump(s)) return FAULT;
        if (s->drained) break;
        if (s->count + 2 > DEPTH) return BUSY;
        if (check_first_output_stall(s, true)) return FAULT;
        uint64_t now = now_us();
        if (!end_us) {
            end_us = now + 5000ULL * 1000ULL;
        } else if (now > end_us) {
            if (check_first_output_stall(s, true)) return FAULT;
            s->last_hr = HRESULT_FROM_WIN32(WAIT_TIMEOUT);
            s->fault = true;
            return FAULT;
        }
        Sleep(1);
    }
    if (s->hw && s->cfg.codec && s->sent > 0 && s->received == 0 && !s->ever_live_output && !gpu_lost(s)) {
        mark_hw_stalled(s->cfg.codec, s->cfg.bit_depth, s->has_clsid, &s->clsid);
        s->last_hr = HRESULT_FROM_WIN32(WAIT_TIMEOUT);
        s->fault = true;
        return FAULT;
    }
    return 0;
}

int32_t blood_mf_control(uint64_t id, uint32_t op, uint32_t value) {
    if (id == 0 && op == 5) {
        InterlockedExchange(&test_stall_cfg, (LONG)value);
        return 0;
    }
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    int rc = STALE;
    if (s) {
        rc = BAD;
        if (op == 3) rc = drain(s);
        else if (s->draining || s->fault) rc = FAULT;
        else if (op == 0 && s->cfg.codec) { s->force = true; rc = 0; }
        else if (op == 1 && value && value <= UINT32_MAX / 1000) {
            if (s->cfg.kbps == value) rc = 0;
            else if (s->cfg.codec && s->cfg.mode != eAVEncCommonRateControlMode_Quality &&
                     (!s->cfg.peak || value <= s->cfg.peak) &&
                     set_value(s, &CODECAPI_AVEncCommonMeanBitRate, value * 1000, false)) {
                s->cfg.kbps = value;
                rc = 0;
            } else rc = DISABLED;
        } else if (op == 2 && s->cfg.codec) {
            uint32_t speed = value ? 0 : s->cfg.speed;
            rc = set_value(s, &CODECAPI_AVEncCommonQualityVsSpeed, speed, false) ? 0 : DISABLED;
        }
    }
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

uint32_t blood_mf_info(uint64_t id, BYTE *out, size_t len) {
    if (id == 0 && out && len > 0) {
        AcquireSRWLockExclusive(&guard);
        size_t n = strlen(last_hw_reject);
        if (n >= len) n = len - 1u;
        if (n) memcpy(out, last_hw_reject, n);
        out[n] = '\0';
        last_hw_reject[0] = '\0';
        ReleaseSRWLockExclusive(&guard);
        return (uint32_t)n;
    }
    AcquireSRWLockShared(&guard);
    Session *s = session(id);
    uint32_t result = 0;
    if (s && !s->cfg.codec) {
        if (len >= 2) memcpy(out, s->asc, 2);
        result = 1024; /* One AAC-LC overlap window precedes the first input. */
    } else if (s) result = (s->hw ? 1u : 0u) | (s->manager ? 2u : 0u) | (s->cfg.bit_depth == 10 ? 4u : 0u);
    ReleaseSRWLockShared(&guard);
    return result;
}

int32_t blood_mf_poll(uint64_t id, Output *out) {
    AcquireSRWLockExclusive(&guard);
    Session *s = session(id);
    int rc = STALE;
    if (s) {
        rc = 0;
        if (!s->count && (s->started || s->events)) rc = pump(s);
        if (s->count) {
            Packet *p = s->queue[s->head];
            s->head = (s->head + 1) % DEPTH;
            --s->count;
            AcquireSRWLockExclusive(&packet_lock);
            p->leased = true;
            *out = p->out;
            ReleaseSRWLockExclusive(&packet_lock);
            rc = 1;
        }
    }
    ReleaseSRWLockExclusive(&guard);
    return rc;
}

int32_t blood_mf_status(uint64_t id) {
    AcquireSRWLockShared(&guard);
    Session *s = session(id);
    int32_t hr = s ? (int32_t)s->last_hr : 0;
    ReleaseSRWLockShared(&guard);
    return hr;
}
