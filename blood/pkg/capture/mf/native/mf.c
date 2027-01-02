#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <mferror.h>
#include <d3d11_4.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"

enum { INVALID = -1, CONFIG = -2, FULL = -3, DISABLED = -4, TICKS = 141120000, DEPTH = 4 };

// Fixed numeric (step << 32) | (uint32_t)hr for the last open/read failure
// (single 64-bit atomic to avoid tearing; no device names or paths).
enum {
    MF_STEP_ACTIVATE = 1, MF_STEP_DXGI = 2, MF_STEP_READER = 3,
    MF_STEP_CONFIGURE = 4, MF_STEP_ALLOC = 5, MF_STEP_READ_REQ = 6,
    MF_STEP_READ_CB = 7, MF_STEP_TYPE_CHANGE = 8, MF_STEP_TRANSFER = 9,
    MF_STEP_EVENT = 10,
};
static volatile LONGLONG g_last_err = 0;
static void note_mf_err(uint32_t step, HRESULT hr) {
    LONGLONG packed = (LONGLONG)(((uint64_t)step << 32) | (uint32_t)hr);
    InterlockedExchange64(&g_last_err, packed);
}
static uint32_t last_mf_step(void) {
    return (uint32_t)((uint64_t)InterlockedCompareExchange64(&g_last_err, 0, 0) >> 32);
}

typedef struct {
    uint32_t width, height, num, den, flags, pixel_code, color_flags, id_len, name_len;
    uint8_t uid[2048], name[512];
} Device;

typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} Sample;

typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline;
} Health;

static int64_t now_ticks(void) {
    LARGE_INTEGER t, f;
    QueryPerformanceCounter(&t);
    QueryPerformanceFrequency(&f);
    return t.QuadPart / f.QuadPart * TICKS + t.QuadPart % f.QuadPart * TICKS / f.QuadPart;
}

// Interface IDs from the Windows SDK. Do not require an MF import or UUID library.
static const GUID media_source_id = {0x279a808d,0xaec7,0x40c8,{0x9c,0x6b,0xa6,0xb4,0x92,0xc7,0x8a,0x66}};
static const GUID callback_id = {0xdeec8d99,0xfa1d,0x4d82,{0x84,0xc2,0x2c,0x89,0x69,0x94,0x48,0x67}};
static const GUID buffer_2d_id = {0x33ae5ea6,0x4316,0x436f,{0x8d,0xdd,0xd7,0x3d,0x22,0xf8,0x29,0xec}};
static const GUID dxgi_buffer_id = {0xe7174cfa,0x1c9e,0x48b1,{0x88,0x66,0x62,0x62,0x26,0xbf,0xc2,0x58}};
static const GUID unknown_id = {0,0,0,{0xc0,0,0,0,0,0,0,0x46}};

static struct {
    HMODULE platform, mf, readwrite;
    HRESULT (WINAPI *startup)(ULONG, DWORD);
    HRESULT (WINAPI *shutdown)(void);
    HRESULT (WINAPI *attributes)(IMFAttributes **, UINT32);
    HRESULT (WINAPI *type)(IMFMediaType **);
    HRESULT (WINAPI *manager)(UINT *, IMFDXGIDeviceManager **);
    HRESULT (WINAPI *enumerate)(IMFAttributes *, IMFActivate ***, UINT32 *);
    HRESULT (WINAPI *reader)(IMFMediaSource *, IMFAttributes *, IMFSourceReader **);
    CO_MTA_USAGE_COOKIE apartment;
    BOOL ready;
} api;

static void stop_platform(void) {
    if (api.ready) api.shutdown();
    if (api.apartment) CoDecrementMTAUsage(api.apartment);
    if (api.readwrite) FreeLibrary(api.readwrite);
    if (api.mf) FreeLibrary(api.mf);
    if (api.platform) FreeLibrary(api.platform);
    api.ready = FALSE;
}

// A single platform lifetime also keeps the implicit MTA alive between calls.
static BOOL CALLBACK load_api(PINIT_ONCE once, PVOID arg, PVOID *context) {
    (void)once;
    (void)arg;
    (void)context;
    api.platform = LoadLibraryExW(L"mfplat.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    api.mf = LoadLibraryExW(L"mf.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    api.readwrite = LoadLibraryExW(L"mfreadwrite.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (api.platform && api.mf && api.readwrite) {
        api.startup = (void *)GetProcAddress(api.platform, "MFStartup");
        api.shutdown = (void *)GetProcAddress(api.platform, "MFShutdown");
        api.attributes = (void *)GetProcAddress(api.platform, "MFCreateAttributes");
        api.type = (void *)GetProcAddress(api.platform, "MFCreateMediaType");
        api.manager = (void *)GetProcAddress(api.platform, "MFCreateDXGIDeviceManager");
        api.enumerate = (void *)GetProcAddress(api.mf, "MFEnumDeviceSources");
        api.reader = (void *)GetProcAddress(api.readwrite, "MFCreateSourceReaderFromMediaSource");
        if (api.startup && api.shutdown && api.attributes && api.type && api.enumerate && api.reader &&
            SUCCEEDED(CoIncrementMTAUsage(&api.apartment)) &&
            SUCCEEDED(api.startup(MF_VERSION, MFSTARTUP_FULL))) {
            api.ready = TRUE;
            if (!atexit(stop_platform)) return TRUE;
        }
    }
    stop_platform();
    return TRUE;
}

static BOOL available(void) {
    static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
    return InitOnceExecuteOnce(&once, load_api, NULL, NULL) && api.ready;
}

typedef struct { IMFActivate **items; UINT count; } Cameras;

static Cameras cameras(void) {
    Cameras list = {0};
    IMFAttributes *a = NULL;
    if (available() && SUCCEEDED(api.attributes(&a, 1))) {
        if (SUCCEEDED(IMFAttributes_SetGUID(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                                            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)))
            api.enumerate(a, &list.items, &list.count);
        IMFAttributes_Release(a);
    }
    return list;
}

static void clear_cameras(Cameras list) {
    for (UINT i = 0; i < list.count; ++i) IMFActivate_Release(list.items[i]);
    CoTaskMemFree(list.items);
}

uint32_t blood_cap_mf_permission_status(void) {
    Cameras list = cameras();
    clear_cameras(list);
    return list.count != 0;
}

static UINT text(IMFActivate *item, const GUID *attr, BYTE *dst, int cap) {
    WCHAR *name = NULL;
    UINT len = 0;
    if (FAILED(IMFActivate_GetAllocatedString(item, attr, &name, &len))) return 0;
    int bytes = len && len <= INT_MAX
        ? WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, name, (int)len, (char *)dst, cap, NULL, NULL)
        : 0;
    CoTaskMemFree(name);
    return (UINT)bytes;
}

typedef struct { UINT width, height, num, den, pixel_code, color_flags; GUID subtype; } Mode;

static BOOL classify_subtype(const GUID *sub, UINT *code) {
    if (IsEqualGUID(sub, &MFVideoFormat_NV12)) { *code = 0; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_YUY2)) { *code = 1; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_UYVY)) { *code = 2; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_RGB32)) { *code = 3; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_ARGB32)) { *code = 4; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_RGB24)) { *code = 5; return TRUE; }
    if (IsEqualGUID(sub, &MFVideoFormat_MJPG)) { *code = 6; return TRUE; }
    return FALSE;
}

static BOOL mode(IMFMediaType *type, Mode *m) {
    UINT64 size, rate;
    if (FAILED(IMFMediaType_GetGUID(type, &MF_MT_SUBTYPE, &m->subtype)) ||
        FAILED(IMFMediaType_GetUINT64(type, &MF_MT_FRAME_SIZE, &size)) ||
        FAILED(IMFMediaType_GetUINT64(type, &MF_MT_FRAME_RATE, &rate))) return FALSE;
    m->width = (UINT)(size >> 32);
    m->height = (UINT)size;
    m->num = (UINT)(rate >> 32);
    m->den = (UINT)rate;
    m->pixel_code = 7;
    m->color_flags = 0;
    if (classify_subtype(&m->subtype, &m->pixel_code) && m->pixel_code == 0) {
        UINT32 matrix = 0, range = 0;
        BOOL has_matrix = SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_YUV_MATRIX, &matrix));
        BOOL has_range = SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_VIDEO_NOMINAL_RANGE, &range));
        if ((has_matrix && matrix != MFVideoTransferMatrix_BT709) ||
            (has_range && range == MFNominalRange_0_255)) {
            m->color_flags = 1;
        }
    }
    return m->width && m->height && m->width <= 16384 && m->height <= 16384 &&
           m->num && m->den && (uint64_t)m->den * TICKS >= m->num;
}

static BOOL matches(const Mode *m, UINT w, UINT h, UINT num, UINT den) {
    return m->width == w && m->height == h && (uint64_t)m->num * den == (uint64_t)num * m->den;
}

static BOOL matches_nominal(const Mode *m, UINT w, UINT h, UINT num, UINT den) {
    if (m->width != w || m->height != h || !den || !m->den) return FALSE;
    uint64_t a = ((uint64_t)m->num + m->den / 2) / m->den;
    uint64_t b = ((uint64_t)num + den / 2) / den;
    return a == b && a > 0;
}

// Emit every supported native mode so Blood can select the exact Rust-parity
// format and merge all modes into one inventory Camera entry per device.
static int describe(IMFActivate *item, Device *rows, size_t cap, int count) {
    Device d = {0};
    d.id_len = text(item, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, d.uid, sizeof(d.uid));
    if (!d.id_len) return count;
    d.name_len = text(item, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, d.name, sizeof(d.name));
    BOOL first_cam = (count == 0);
    IMFMediaSource *camera = NULL;
    if (FAILED(IMFActivate_ActivateObject(item, &media_source_id, (void **)&camera))) return count;
    IMFSourceReader *reader = NULL;
    if (SUCCEEDED(api.reader(camera, NULL, &reader))) {
        int start = count;
        for (DWORD i = 0; i < 512; ++i) {
            IMFMediaType *type = NULL;
            if (FAILED(IMFSourceReader_GetNativeMediaType(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                                                          i, &type))) break;
            Mode m;
            BOOL valid = mode(type, &m) && m.pixel_code <= 6;
            IMFMediaType_Release(type);
            if (!valid) continue;
            int j = start;
            while (j < count && !(matches(&m, rows[j].width, rows[j].height, rows[j].num, rows[j].den) &&
                                  rows[j].pixel_code == m.pixel_code &&
                                  rows[j].color_flags == m.color_flags)) ++j;
            if (j < count) continue;
            if ((size_t)count >= cap) { count = FULL; break; }
            d.width = m.width;
            d.height = m.height;
            d.num = m.num;
            d.den = m.den;
            d.pixel_code = m.pixel_code;
            d.color_flags = m.color_flags;
            d.flags = (first_cam ? 1u : 0u) | (((m.width | m.height) & 1) ? 0u : 2u);
            rows[count++] = d;
        }
        IMFSourceReader_Release(reader);
    }
    IMFActivate_ShutdownObject(item);
    IMFMediaSource_Release(camera);
    return count;
}

int32_t blood_cap_mf_list_devices(Device *rows, size_t cap) {
    if (cap && !rows) return CONFIG;
    Cameras list = cameras();
    int count = 0;
    for (UINT i = 0; i < list.count && count >= 0; ++i) count = describe(list.items[i], rows, cap, count);
    clear_cameras(list);
    return count;
}

/* Activate only the matching camera so open() never disturbs other streaming cameras. */
int32_t blood_cap_mf_list_device_modes(const BYTE *id, size_t len, Device *rows, size_t cap) {
    if (!id || !len || len > 2048 || (cap && !rows)) return CONFIG;
    Cameras list = cameras();
    int count = 0;
    for (UINT i = 0; i < list.count; ++i) {
        BYTE uid[2048];
        UINT bytes = text(list.items[i], &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, uid, sizeof(uid));
        if (bytes != len || memcmp(uid, id, len)) continue;
        count = describe(list.items[i], rows, cap, 0);
        break;
    }
    clear_cameras(list);
    return count;
}

typedef struct { Sample sample; BOOL leased; } Slot;

typedef struct {
    IMFSourceReaderCallback callback;
    LONG refs;
    SRWLOCK lock;
    BOOL closing, paused, skip_pending, discontinuity, notified;
    IMFMediaSource *camera;
    IMFSourceReader *reader;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    UINT width, height, format, capacity;
    LONG stride;
    BOOL yuy2, allocated;
    BYTE *scratch;
    uint16_t bank;
    uint64_t epoch;
    int64_t start, duration;
    Slot slots[DEPTH];
    Health health;
} Source;

// A handle owns a reference. Detach first, then quiesce callbacks before
// closing COM objects. No registry lock is held across driver calls.
static SRWLOCK table = SRWLOCK_INIT;
static Source *sources[BLOOD_DXGI_MAX_BANKS];
static uint32_t generations[BLOOD_DXGI_MAX_BANKS];
static uint32_t serial[BLOOD_DXGI_MAX_BANKS];

static int publish(Source *s, uint64_t *key) {
    int rc = FULL;
    AcquireSRWLockExclusive(&table);
    for (UINT i = 0; i < ARRAYSIZE(sources); ++i) {
        if (!sources[i] && generations[i] != UINT32_MAX) {
            *key = ((uint64_t)++generations[i] << 32) | i;
            sources[i] = s;
            rc = 0;
            break;
        }
    }
    ReleaseSRWLockExclusive(&table);
    return rc;
}

static Source *lookup(uint64_t key) {
    UINT i = (UINT)key;
    return key && i < ARRAYSIZE(sources) && generations[i] == (UINT)(key >> 32) ? sources[i] : NULL;
}

static Source *locked(uint64_t key) {
    AcquireSRWLockShared(&table);
    Source *s = lookup(key);
    if (s) AcquireSRWLockExclusive(&s->lock);
    ReleaseSRWLockShared(&table);
    return s;
}

static void recycle(Slot *slot) {
    blood_dxgi_deactivate(slot->sample.token);
    slot->sample.token = 0;
    slot->leased = FALSE;
}

static void discard_ready(Source *s) {
    for (UINT i = 0; i < s->capacity; ++i) {
        Slot *slot = &s->slots[i];
        if (slot->sample.token && !slot->leased) recycle(slot);
    }
    s->discontinuity = TRUE;
}

static void offline(Source *s) {
    discard_ready(s);
    s->health.offline = 1;
}

static Slot *oldest(Source *s) {
    Slot *first = NULL;
    for (UINT i = 0; i < s->capacity; ++i) {
        Slot *slot = &s->slots[i];
        if (slot->sample.token && !slot->leased && (!first || slot->sample.pts < first->sample.pts))
            first = slot;
    }
    return first;
}

// Prefer fresh input over queued frames; never overwrite a consumer's lease.
static Slot *reserve_slot(Source *s) {
    for (UINT i = 0; i < s->capacity; ++i)
        if (!s->slots[i].sample.token) return &s->slots[i];
    Slot *slot = oldest(s);
    if (slot) recycle(slot);
    ++s->health.dropped;
    s->discontinuity = TRUE;
    return slot;
}

static void enqueue(Source *s, Slot *slot, int64_t pts) {
    Sample *sample = &slot->sample;
    sample->epoch = s->epoch;
    sample->pts = pts > s->health.last ? pts : s->health.last + 1;
    sample->duration = s->duration;
    sample->width = s->width;
    sample->height = s->height;
    s->health.last = sample->pts;
    ++s->health.captured;
}

int32_t blood_cap_mf_poll(uint64_t key, Sample *out) {
    if (!out) return CONFIG;
    Source *s = locked(key);
    if (!s) return INVALID;
    int rc = 0;
    if (s->health.offline && !s->notified) {
        rc = 2;
        s->notified = TRUE;
    } else if (!s->paused && !s->health.offline) {
        Slot *slot = oldest(s);
        if (slot) {
            slot->leased = TRUE;
            *out = slot->sample;
            out->discontinuity = s->discontinuity;
            s->discontinuity = FALSE;
            rc = 1;
        }
    }
    ReleaseSRWLockExclusive(&s->lock);
    return rc;
}

int32_t blood_cap_mf_release(uint64_t key, uint64_t token) {
    Source *s = locked(key);
    if (!s) return INVALID;
    int rc = CONFIG;
    for (UINT i = 0; i < s->capacity; ++i) {
        Slot *slot = &s->slots[i];
        if (slot->leased && slot->sample.token == token) {
            recycle(slot);
            rc = 0;
            break;
        }
    }
    ReleaseSRWLockExclusive(&s->lock);
    return rc;
}

int32_t blood_cap_mf_health(uint64_t key, Health *out) {
    if (!out) return CONFIG;
    Source *s = locked(key);
    if (!s) return INVALID;
    *out = s->health;
    int64_t age = (now_ticks() - (out->last ? out->last : s->start)) / (TICKS / 1000);
    out->stale = age < 0 ? 0 : age > UINT32_MAX ? UINT32_MAX : (UINT)age;
    ReleaseSRWLockExclusive(&s->lock);
    return 0;
}

static int cut(uint64_t key, uint64_t epoch, int pause) {
    Source *s = locked(key);
    if (!s) return INVALID;
    if (epoch > s->epoch || (pause >= 0 && pause != s->paused)) {
        if (pause >= 0) s->paused = pause;
        else s->epoch = epoch;
        discard_ready(s);
        s->skip_pending = TRUE;
    }
    ReleaseSRWLockExclusive(&s->lock);
    return 0;
}

int32_t blood_cap_mf_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
int32_t blood_cap_mf_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

// A packed YUY2 pair is Y0 U Y1 V. Center the chroma between adjacent rows.
static void yuy2_to_nv12(BYTE *dst, const BYTE *top, LONG pitch, UINT w, UINT h) {
    BYTE *uv = dst + (size_t)w * h;
    for (UINT y = 0; y < h; y += 2) {
        const BYTE *a = top + (ptrdiff_t)y * pitch;
        const BYTE *b = a + pitch;
        for (UINT x = 0; x < w; ++x) {
            dst[x] = a[x * 2];
            dst[w + x] = b[x * 2];
            uv[x] = (BYTE)(((UINT)a[x * 2 + 1] + b[x * 2 + 1] + 1) >> 1);
        }
        dst += 2 * w;
        uv += w;
    }
}

static BOOL upload(Source *s, uint64_t token, const BYTE *base, size_t len,
                   const BYTE *top, LONG pitch) {
    UINT w = s->width, h = s->height;
    BOOL rgb = s->format == DXGI_FORMAT_B8G8R8A8_UNORM;
    UINT bytes = rgb ? 4 * w : s->yuy2 ? 2 * w : w;
    size_t step = pitch < 0 ? (size_t)-(int64_t)pitch : (size_t)pitch;
    if (!base || !top || step < bytes || (!rgb && !s->yuy2 && pitch < 0)) return FALSE;
    size_t offset = (uintptr_t)top - (uintptr_t)base;
    size_t rows = !rgb && !s->yuy2 ? h + h / 2 : h;
    size_t span = step * (rows - 1);
    if (offset > len || bytes > len - offset ||
        (pitch < 0 ? span > offset : span > len - offset - bytes)) return FALSE;

    if (rgb) {
        // MF RGB32 is BGRX and may be bottom-up. Expose opaque, top-down BGRA.
        for (UINT y = 0; y < h; ++y) {
            BYTE *dst = s->scratch + (size_t)y * bytes;
            memcpy(dst, top + (ptrdiff_t)y * pitch, bytes);
            for (UINT x = 3; x < bytes; x += 4) dst[x] = 255;
        }
        return !blood_dxgi_write_plane(token, 0, s->scratch, (size_t)bytes * h, bytes);
    }
    if (s->yuy2) {
        yuy2_to_nv12(s->scratch, top, pitch, w, h);
        top = s->scratch;
        step = w;
        len = (size_t)w * h * 3 / 2;
    } else len -= offset;
    size_t luma = step * h;
    return !blood_dxgi_write_plane(token, 0, top, luma, (UINT)step) &&
           !blood_dxgi_write_plane(token, 1, top + luma, len - luma, (UINT)step);
}

static BOOL copy_nv12(Source *s, uint64_t token, IMFMediaBuffer *buffer) {
    IMFDXGIBuffer *gpu = NULL;
    if (FAILED(IMFMediaBuffer_QueryInterface(buffer, &dxgi_buffer_id, (void **)&gpu))) return FALSE;
    BOOL copied = FALSE;
    ID3D11Texture2D *src = NULL;
    UINT index;
    if (SUCCEEDED(IMFDXGIBuffer_GetSubresourceIndex(gpu, &index)) &&
        SUCCEEDED(IMFDXGIBuffer_GetResource(gpu, &IID_ID3D11Texture2D, (void **)&src))) {
        D3D11_TEXTURE2D_DESC d;
        ID3D11Texture2D_GetDesc(src, &d);
        ID3D11Device *owner = NULL;
        ID3D11Texture2D_GetDevice(src, &owner);
        if (owner == s->device && d.Width == s->width && d.Height == s->height &&
            d.Format == DXGI_FORMAT_NV12 && d.MipLevels == 1 && index < d.ArraySize && d.SampleDesc.Count == 1) {
            ID3D11Texture2D *dst = blood_dxgi_copy_texture(token);
            if (dst) {
                blood_dxgi_lock_context();
                ID3D11DeviceContext_CopySubresourceRegion(s->context, (ID3D11Resource *)dst,
                    0, 0, 0, 0, (ID3D11Resource *)src, index, NULL);
                blood_dxgi_unlock_context();
                ID3D11Texture2D_Release(dst);
                copied = TRUE;
            }
        }
        ID3D11Device_Release(owner);
        ID3D11Texture2D_Release(src);
    }
    IMFDXGIBuffer_Release(gpu);
    return copied;
}

static BOOL transfer(Source *s, uint64_t token, IMFSample *sample) {
    IMFMediaBuffer *buffer = NULL;
    DWORD bufs = 0;
    HRESULT bhr = (SUCCEEDED(IMFSample_GetBufferCount(sample, &bufs)) && bufs == 1)
        ? IMFSample_GetBufferByIndex(sample, 0, &buffer)
        : IMFSample_ConvertToContiguousBuffer(sample, &buffer);
    if (FAILED(bhr) || !buffer) { note_mf_err(MF_STEP_TRANSFER, bhr); return FALSE; }
    BOOL copied = !s->yuy2 && s->format == DXGI_FORMAT_NV12 && copy_nv12(s, token, buffer);
    IMF2DBuffer2 *two = NULL;
    BYTE *top, *base;
    LONG pitch;
    DWORD len;
    if (!copied && SUCCEEDED(IMFMediaBuffer_QueryInterface(buffer, &buffer_2d_id, (void **)&two))) {
        if (SUCCEEDED(IMF2DBuffer2_Lock2DSize(two, MF2DBuffer_LockFlags_Read, &top, &pitch, &base, &len))) {
            copied = upload(s, token, base, len, top, pitch);
            IMF2DBuffer2_Unlock2D(two);
        }
        IMF2DBuffer2_Release(two);
    }
    if (!copied && SUCCEEDED(IMFMediaBuffer_Lock(buffer, &base, NULL, &len))) {
        pitch = s->stride;
        size_t offset = pitch < 0 ? (size_t)-(int64_t)pitch * (s->height - 1) : 0;
        if (offset < len) copied = upload(s, token, base, len, base + offset, pitch);
        IMFMediaBuffer_Unlock(buffer);
    }
    IMFMediaBuffer_Release(buffer);
    return copied && SUCCEEDED(ID3D11Device_GetDeviceRemovedReason(s->device));
}

static void receive(Source *s, IMFSample *sample) {
    int64_t pts = now_ticks();
    Slot *slot = reserve_slot(s);
    if (!slot) return;
    if (serial[s->bank] == UINT32_MAX) { offline(s); return; }
    uint64_t token = ((uint64_t)s->bank << 48) | ((uint64_t)(slot - s->slots) << 32) | ++serial[s->bank];
    if (blood_dxgi_activate(token)) { offline(s); return; }
    if (!transfer(s, token, sample)) {
        blood_dxgi_deactivate(token);
        ++s->health.dropped;
        HRESULT removed = ID3D11Device_GetDeviceRemovedReason(s->device);
        if (FAILED(removed)) note_mf_err(MF_STEP_TRANSFER, removed);
        else if (last_mf_step() != MF_STEP_TRANSFER) note_mf_err(MF_STEP_TRANSFER, E_FAIL);
        offline(s);
        return;
    }
    slot->sample.token = token;
    enqueue(s, slot, pts);
}

static ULONG STDMETHODCALLTYPE retain(IMFSourceReaderCallback *self) {
    return (ULONG)InterlockedIncrement(&((Source *)self)->refs);
}

static ULONG STDMETHODCALLTYPE drop(IMFSourceReaderCallback *self) {
    ULONG n = (ULONG)InterlockedDecrement(&((Source *)self)->refs);
    if (!n) free(self);
    return n;
}

static HRESULT STDMETHODCALLTYPE query(IMFSourceReaderCallback *self, REFIID iid, void **result) {
    if (!result) return E_POINTER;
    *result = NULL;
    if (!IsEqualIID(iid, &unknown_id) && !IsEqualIID(iid, &callback_id)) return E_NOINTERFACE;
    *result = self;
    retain(self);
    return S_OK;
}

static HRESULT request(Source *s) {
    return IMFSourceReader_ReadSample(s->reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, 0,
                                      NULL, NULL, NULL, NULL);
}

// Exactly one outstanding read. A pause or epoch cut invalidates the request
// already in the driver as well as every queued, unleased frame.
static HRESULT STDMETHODCALLTYPE on_read(IMFSourceReaderCallback *self, HRESULT status, DWORD stream,
                                         DWORD flags, LONGLONG time, IMFSample *sample) {
    (void)stream;
    (void)time;
    Source *s = (Source *)self;
    AcquireSRWLockExclusive(&s->lock);
    if (!s->closing && !s->health.offline) {
        // All failed reads are terminal, including MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED
        // and MF_E_HW_MFT_FAILED_START_STREAMING. Old leases survive disconnection.
        BOOL type_bad = FALSE;
        if (SUCCEEDED(status) && (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED)) {
            /* Decoder MFTs (such as MJPG) may emit CURRENTMEDIATYPECHANGED on the
             * first frame with identical size/subtype and an updated stride. */
            IMFMediaType *cur = NULL;
            GUID sub = {0};
            UINT64 sz = 0;
            BOOL rgb = s->format == DXGI_FORMAT_B8G8R8A8_UNORM;
            const GUID *expect = s->yuy2 ? &MFVideoFormat_YUY2 : (rgb ? &MFVideoFormat_RGB32 : &MFVideoFormat_NV12);
            if (!s->reader || FAILED(IMFSourceReader_GetCurrentMediaType(s->reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, &cur))) {
                type_bad = TRUE;
            } else {
                if (FAILED(IMFMediaType_GetGUID(cur, &MF_MT_SUBTYPE, &sub)) ||
                    FAILED(IMFMediaType_GetUINT64(cur, &MF_MT_FRAME_SIZE, &sz)) ||
                    !IsEqualGUID(&sub, expect) ||
                    (UINT)(sz >> 32) != s->width || (UINT)sz != s->height) {
                    type_bad = TRUE;
                } else {
                    UINT stride = 0;
                    if (SUCCEEDED(IMFMediaType_GetUINT32(cur, &MF_MT_DEFAULT_STRIDE, &stride)) && stride != 0)
                        s->stride = (LONG)stride;
                }
                IMFMediaType_Release(cur);
            }
        }
        if (FAILED(status) || type_bad || (flags & (MF_SOURCE_READERF_ERROR | MF_SOURCE_READERF_ENDOFSTREAM))) {
            if (type_bad) note_mf_err(MF_STEP_TYPE_CHANGE, MF_E_INVALIDMEDIATYPE);
            else note_mf_err(MF_STEP_READ_CB, FAILED(status) ? status : (HRESULT)flags);
            offline(s);
        } else {
            UINT gap = 0;
            if (sample) IMFSample_GetUINT32(sample, &MFSampleExtension_Discontinuity, &gap);
            if (gap || (flags & MF_SOURCE_READERF_STREAMTICK)) s->discontinuity = TRUE;
            if (!s->paused && !s->skip_pending && sample) receive(s, sample);
            s->skip_pending = FALSE;
            if (!s->health.offline) {
                HRESULT rhr = request(s);
                if (FAILED(rhr)) { note_mf_err(MF_STEP_READ_REQ, rhr); offline(s); }
            }
        }
    }
    ReleaseSRWLockExclusive(&s->lock);
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE on_flush(IMFSourceReaderCallback *self, DWORD stream) {
    (void)self;
    (void)stream;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE on_event(IMFSourceReaderCallback *self, DWORD stream, IMFMediaEvent *event) {
    (void)stream;
    Source *s = (Source *)self;
    if (!event) return S_OK;
    MediaEventType type = MEUnknown;
    HRESULT status = S_OK;
    IMFMediaEvent_GetType(event, &type);
    IMFMediaEvent_GetStatus(event, &status);
    if (FAILED(status) || type == MEError || type == MEVideoCaptureDeviceRemoved ||
        type == MEVideoCaptureDevicePreempted) {
        AcquireSRWLockExclusive(&s->lock);
        if (!s->closing) {
            note_mf_err(MF_STEP_EVENT, FAILED(status) ? status : (HRESULT)type);
            offline(s);
        }
        ReleaseSRWLockExclusive(&s->lock);
    }
    return S_OK;
}

static IMFSourceReaderCallbackVtbl callbacks = {query, retain, drop, on_read, on_flush, on_event};

static BOOL bind_device(Source *s, IMFAttributes *a) {
    UINT reset;
    IMFDXGIDeviceManager *manager = NULL;
    if (!api.manager || FAILED(api.manager(&reset, &manager))) return FALSE;
    ID3D11Multithread *guard = NULL;
    BOOL ok = FALSE;
    if (SUCCEEDED(ID3D11DeviceContext_QueryInterface(s->context, &IID_ID3D11Multithread, (void **)&guard))) {
        // The transform submits work outside our immediate-context lock.
        blood_dxgi_lock_context();
        ID3D11Multithread_SetMultithreadProtected(guard, TRUE);
        blood_dxgi_unlock_context();
        ID3D11Multithread_Release(guard);
        ok = SUCCEEDED(IMFDXGIDeviceManager_ResetDevice(manager, (IUnknown *)s->device, reset)) &&
             SUCCEEDED(IMFAttributes_SetUnknown(a, &MF_SOURCE_READER_D3D_MANAGER, (IUnknown *)manager));
    }
    IMFDXGIDeviceManager_Release(manager);
    return ok;
}

static BOOL create_reader(Source *s, BOOL hardware) {
    IMFAttributes *a = NULL;
    if (FAILED(api.attributes(&a, 5))) return FALSE;
    BOOL ok = SUCCEEDED(IMFAttributes_SetUnknown(a, &MF_SOURCE_READER_ASYNC_CALLBACK, (IUnknown *)&s->callback)) &&
        SUCCEEDED(IMFAttributes_SetUINT32(a, &MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN, TRUE)) &&
        SUCCEEDED(IMFAttributes_SetUINT32(a, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hardware)) &&
        SUCCEEDED(IMFAttributes_SetUINT32(a, &MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, TRUE)) &&
        (!hardware || bind_device(s, a)) && SUCCEEDED(api.reader(s->camera, a, &s->reader));
    IMFAttributes_Release(a);
    return ok;
}

static BOOL output_type(Source *s, const GUID *subtype, UINT num, UINT den) {
    IMFMediaType *type = NULL;
    if (FAILED(api.type(&type))) return FALSE;
    BOOL setup_ok = SUCCEEDED(IMFMediaType_SetGUID(type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)) &&
        SUCCEEDED(IMFMediaType_SetGUID(type, &MF_MT_SUBTYPE, subtype)) &&
        SUCCEEDED(IMFMediaType_SetUINT64(type, &MF_MT_FRAME_SIZE, ((UINT64)s->width << 32) | s->height)) &&
        SUCCEEDED(IMFMediaType_SetUINT64(type, &MF_MT_FRAME_RATE, ((UINT64)num << 32) | den));
    HRESULT hr = setup_ok
        ? IMFSourceReader_SetCurrentMediaType(s->reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, NULL, type)
        : E_FAIL;
    IMFMediaType_Release(type);
    if (FAILED(hr)) { note_mf_err(MF_STEP_CONFIGURE, hr); return FALSE; }
    return TRUE;
}

static BOOL configure(Source *s, UINT num, UINT den) {
    IMFSourceReader *r = s->reader;
    DWORD stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM;
    if (FAILED(IMFSourceReader_SetStreamSelection(r, MF_SOURCE_READER_ALL_STREAMS, FALSE)) ||
        FAILED(IMFSourceReader_SetStreamSelection(r, stream, TRUE))) return FALSE;
    BOOL rgb = s->format == DXGI_FORMAT_B8G8R8A8_UNORM;
    const GUID *want = rgb ? &MFVideoFormat_RGB32 : &MFVideoFormat_NV12;
    IMFMediaType *best = NULL;
    UINT best_score = 0;
    Mode best_mode = {0};
    for (DWORD i = 0; i < 512; ++i) {
        IMFMediaType *type = NULL;
        if (FAILED(IMFSourceReader_GetNativeMediaType(r, stream, i, &type))) break;
        Mode m;
        if (mode(type, &m) && m.pixel_code <= 6) {
            BOOL exact_rate = matches(&m, s->width, s->height, num, den);
            BOOL nom_rate = exact_rate || matches_nominal(&m, s->width, s->height, num, den);
            if (nom_rate) {
                UINT fmt_prio = IsEqualGUID(&m.subtype, want) ? 8u : (7u - m.pixel_code);
                UINT color_ok = (m.color_flags & 1u) ? 0u : 1u;
                UINT score = (exact_rate ? 32u : 0u) + fmt_prio * 2u + color_ok;
                if (score > best_score) {
                    if (best) IMFMediaType_Release(best);
                    best = type;
                    best_score = score;
                    best_mode = m;
                    continue;
                }
            }
        }
        IMFMediaType_Release(type);
    }
    if (!best) return FALSE;
    HRESULT hr = IMFSourceReader_SetCurrentMediaType(r, stream, NULL, best);
    IMFMediaType_Release(best);
    if (FAILED(hr)) { note_mf_err(MF_STEP_CONFIGURE, hr); return FALSE; }
    s->yuy2 = FALSE;
    BOOL direct_want = IsEqualGUID(&best_mode.subtype, want);
    BOOL direct_yuy2 = IsEqualGUID(&best_mode.subtype, &MFVideoFormat_YUY2);
    // A native YUY2 media type is still selected if the NV12 transform
    // was refused. Avoid renegotiating an incomplete replacement for it.
    if (!direct_want && !output_type(s, want, best_mode.num, best_mode.den)) {
        if (rgb || (!direct_yuy2 && !output_type(s, &MFVideoFormat_YUY2, best_mode.num, best_mode.den))) return FALSE;
        s->yuy2 = TRUE;
    }
    IMFMediaType *actual = NULL;
    if (FAILED(IMFSourceReader_GetCurrentMediaType(r, stream, &actual))) return FALSE;
    GUID actual_sub = {0};
    UINT64 actual_sz = 0, actual_rate = 0;
    UINT stride = 0;
    BOOL ok = SUCCEEDED(IMFMediaType_GetGUID(actual, &MF_MT_SUBTYPE, &actual_sub)) &&
              SUCCEEDED(IMFMediaType_GetUINT64(actual, &MF_MT_FRAME_SIZE, &actual_sz)) &&
              (UINT)(actual_sz >> 32) == s->width && (UINT)actual_sz == s->height &&
              IsEqualGUID(&actual_sub, s->yuy2 ? &MFVideoFormat_YUY2 : want);
    UINT rnum = best_mode.num, rden = best_mode.den;
    if (ok && SUCCEEDED(IMFMediaType_GetUINT64(actual, &MF_MT_FRAME_RATE, &actual_rate))) {
        Mode m = { .width = s->width, .height = s->height,
                   .num = (UINT)(actual_rate >> 32), .den = (UINT)actual_rate };
        if (m.num && m.den && matches_nominal(&m, s->width, s->height, best_mode.num, best_mode.den)) {
            rnum = m.num;
            rden = m.den;
        } else {
            ok = FALSE;
        }
    }
    if (ok && rnum && rden) s->duration = (int64_t)rden * TICKS / rnum;
    if (FAILED(IMFMediaType_GetUINT32(actual, &MF_MT_DEFAULT_STRIDE, &stride)) || stride == 0)
        s->stride = rgb ? -(LONG)(s->width * 4) : (LONG)(s->width * (s->yuy2 ? 2 : 1));
    else s->stride = (LONG)stride;
    IMFMediaType_Release(actual);
    return ok;
}

static void dispose(Source *s) {
    AcquireSRWLockExclusive(&s->lock);
    s->closing = TRUE;
    ReleaseSRWLockExclusive(&s->lock);
    if (s->reader) {
        if (!s->health.offline) IMFSourceReader_Flush(s->reader, MF_SOURCE_READER_ALL_STREAMS);
        IMFSourceReader_Release(s->reader);
    }
    if (s->camera) {
        IMFMediaSource_Shutdown(s->camera);
        IMFMediaSource_Release(s->camera);
    }
    if (s->allocated) blood_dxgi_free_bank(s->bank);
    if (s->device) blood_dxgi_release();
    free(s->scratch);
    drop(&s->callback);
}

static int prepare(Source *s, UINT num, UINT den) {
    if (blood_dxgi_acquire(0, &s->device, &s->context)) { note_mf_err(MF_STEP_DXGI, E_FAIL); return DISABLED; }
    if (!create_reader(s, TRUE) || !configure(s, num, den)) {
        if (s->reader) {
            IMFSourceReader_Release(s->reader);
            s->reader = NULL;
        }
        note_mf_err(0, 0);
        if (!create_reader(s, FALSE)) { note_mf_err(MF_STEP_READER, E_FAIL); return DISABLED; }
        if (!configure(s, num, den)) {
            if (!last_mf_step()) note_mf_err(MF_STEP_CONFIGURE, MF_E_INVALIDMEDIATYPE);
            return CONFIG;
        }
    }
    if (s->yuy2 || s->format == DXGI_FORMAT_B8G8R8A8_UNORM) {
        size_t pixels = (size_t)s->width * s->height;
        s->scratch = malloc(s->yuy2 ? pixels + pixels / 2 : pixels * 4);
        if (!s->scratch) { note_mf_err(MF_STEP_ALLOC, E_OUTOFMEMORY); return FULL; }
    }
    for (int bank = BLOOD_DXGI_MAX_BANKS - 1; bank >= 0; --bank) {
        int rc = blood_dxgi_alloc_bank((uint16_t)bank, (uint16_t)s->capacity, s->width, s->height, s->format, 0, 0);
        if (rc == BLOOD_DXGI_IN_USE) continue;
        if (rc) { note_mf_err(MF_STEP_ALLOC, (HRESULT)rc); return DISABLED; }
        s->allocated = TRUE;
        s->bank = (uint16_t)bank;
        return 0;
    }
    note_mf_err(MF_STEP_ALLOC, E_OUTOFMEMORY);
    return FULL;
}

int32_t blood_cap_mf_open(const BYTE *id, size_t len, UINT w, UINT h, UINT num, UINT den,
                          UINT format, uint16_t capacity, uint64_t epoch, uint64_t *key) {
    note_mf_err(0, 0);
    if (!id || !len || len > 2048 || !key || !w || !h || w > 16384 || h > 16384 ||
        !num || !den || (uint64_t)den * TICKS < num || !capacity || capacity > DEPTH ||
        (format != DXGI_FORMAT_B8G8R8A8_UNORM && format != DXGI_FORMAT_NV12) ||
        (format == DXGI_FORMAT_NV12 && ((w | h) & 1))) return CONFIG;
    Cameras list = cameras();
    IMFMediaSource *camera = NULL;
    int rc = list.count ? CONFIG : DISABLED;
    for (UINT i = 0; i < list.count; ++i) {
        BYTE uid[2048];
        UINT bytes = text(list.items[i], &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, uid, sizeof(uid));
        if (bytes != len || memcmp(uid, id, len)) continue;
        HRESULT ahr = IMFActivate_ActivateObject(list.items[i], &media_source_id, (void **)&camera);
        if (FAILED(ahr)) { note_mf_err(MF_STEP_ACTIVATE, ahr); rc = DISABLED; } else rc = 0;
        break;
    }
    clear_cameras(list);
    if (rc) return rc;
    Source *s = calloc(1, sizeof(*s));
    if (!s) {
        IMFMediaSource_Shutdown(camera);
        IMFMediaSource_Release(camera);
        return FULL;
    }
    s->callback.lpVtbl = &callbacks;
    s->refs = 1;
    s->camera = camera;
    s->width = w;
    s->height = h;
    s->format = format;
    s->capacity = capacity;
    s->epoch = epoch;
    s->duration = (int64_t)den * TICKS / num;
    s->discontinuity = TRUE;
    rc = prepare(s, num, den);
    if (!rc) {
        note_mf_err(0, 0);
        s->start = now_ticks();
        AcquireSRWLockExclusive(&s->lock);
        HRESULT rhr = request(s);
        if (FAILED(rhr)) { note_mf_err(MF_STEP_READ_REQ, rhr); rc = DISABLED; }
        ReleaseSRWLockExclusive(&s->lock);
    }
    if (!rc) rc = publish(s, key);
    if (rc) dispose(s);
    return rc;
}

uint64_t blood_cap_mf_last_error(void) {
    return (uint64_t)InterlockedExchange64(&g_last_err, 0);
}

void blood_cap_mf_close(uint64_t key) {
    AcquireSRWLockExclusive(&table);
    Source *s = lookup(key);
    if (s) sources[(UINT)key] = NULL;
    ReleaseSRWLockExclusive(&table);
    if (s) dispose(s);
}
