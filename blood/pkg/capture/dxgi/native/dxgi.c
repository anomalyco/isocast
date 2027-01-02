#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"
#include <dxgi1_6.h>
#include <string.h>

enum { INVALID = -1, CONFIG = -2, FULL = -3, UNAVAILABLE = -4, TICKS = 141120000 };
typedef struct {
    uint32_t width, height, num, den, flags, id_len, name_len;
    uint8_t uid[256], name[512];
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

typedef struct {
    DXGI_OUTPUT_DESC desc;
    MONITORINFOEXW info;
    BOOL matched;
} Monitor;

static BOOL CALLBACK match_monitor(HMONITOR monitor, HDC dc, LPRECT rect, LPARAM arg) {
    (void)dc;
    (void)rect;
    Monitor *m = (Monitor *)arg;
    if (monitor != m->desc.Monitor) return TRUE;
    m->info.cbSize = sizeof(m->info);
    m->matched = GetMonitorInfoW(monitor, (MONITORINFO *)&m->info);
    return FALSE;
}

static BOOL describe(IDXGIOutput *out, Device *d) {
    Monitor m = {0};
    if (FAILED(IDXGIOutput_GetDesc(out, &m.desc)) || !m.desc.AttachedToDesktop) return FALSE;
    EnumDisplayMonitors(NULL, NULL, match_monitor, (LPARAM)&m);
    if (!m.matched) return FALSE;
    DEVMODEW mode = {0};
    mode.dmSize = sizeof(mode);
    if (!EnumDisplaySettingsW(m.info.szDevice, ENUM_CURRENT_SETTINGS, &mode)) return FALSE;
    *d = (Device){0};
    int len = WideCharToMultiByte(CP_UTF8, 0, m.desc.DeviceName, -1, (char *)d->uid,
                                  sizeof(d->uid), NULL, NULL);
    if (len <= 1 || !mode.dmPelsWidth || !mode.dmPelsHeight) return FALSE;
    d->id_len = (UINT)len - 1;
    d->width = mode.dmPelsWidth;
    d->height = mode.dmPelsHeight;
    d->num = mode.dmDisplayFrequency > 1 ? mode.dmDisplayFrequency : 60;
    d->den = 1;
    d->flags = (m.info.dwFlags & MONITORINFOF_PRIMARY) ? 1 : 0;
    DISPLAY_DEVICEW monitor = {0};
    monitor.cb = sizeof(monitor);
    if (EnumDisplayDevicesW(m.info.szDevice, 0, &monitor, 0)) {
        len = WideCharToMultiByte(CP_UTF8, 0, monitor.DeviceString, -1, (char *)d->name,
                                  sizeof(d->name), NULL, NULL);
        if (len > 1) d->name_len = (UINT)len - 1;
    }
    IDXGIOutput6 *hdr = NULL;
    if (SUCCEEDED(IDXGIOutput_QueryInterface(out, &IID_IDXGIOutput6, (void **)&hdr))) {
        DXGI_OUTPUT_DESC1 desc;
        if (SUCCEEDED(IDXGIOutput6_GetDesc1(hdr, &desc)) &&
            desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) d->flags |= 2;
        IDXGIOutput6_Release(hdr);
    }
    return TRUE;
}

typedef struct {
    const uint8_t *id;
    size_t len;
    IDXGIOutput *output;
    uint64_t luid;
    Device device;
} Selection;

// Discovery never starts duplication. Virtual adapters and disconnected
// sessions can enumerate adapters with no attached desktop outputs.
static int enumerate(Device *rows, size_t cap, Selection *select) {
    IDXGIFactory1 *factory = NULL;
    if (FAILED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory))) return 0;
    int count = 0;
    IDXGIAdapter1 *adapter;
    for (UINT i = 0; SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &adapter)); ++i) {
        DXGI_ADAPTER_DESC1 a;
        if (SUCCEEDED(IDXGIAdapter1_GetDesc1(adapter, &a)) && !(a.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) {
            IDXGIOutput *output;
            for (UINT j = 0; SUCCEEDED(IDXGIAdapter1_EnumOutputs(adapter, j, &output)); ++j) {
                Device d;
                if (describe(output, &d)) {
                    if (select && d.id_len == select->len && !memcmp(d.uid, select->id, d.id_len)) {
                        select->luid = ((uint64_t)(UINT)a.AdapterLuid.HighPart << 32) | a.AdapterLuid.LowPart;
                        select->output = output;
                        select->device = d;
                        break;
                    }
                    if (!select && (size_t)count < cap) rows[count] = d;
                    ++count;
                }
                IDXGIOutput_Release(output);
            }
        }
        IDXGIAdapter1_Release(adapter);
        if (select && select->output) break;
    }
    IDXGIFactory1_Release(factory);
    return count;
}

uint32_t blood_cap_dxgi_permission_status(void) {
    HDESK desk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
    if (!desk) return 0;
    CloseDesktop(desk);
    return enumerate(NULL, 0, NULL) > 0;
}

int32_t blood_cap_dxgi_list_devices(Device *rows, size_t cap) {
    if (cap && !rows) return CONFIG;
    int n = enumerate(rows, cap, NULL);
    return (size_t)n > cap ? FULL : n;
}

typedef struct {
    IDXGIOutputDuplication *dup;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    uint16_t bank, slots;
    DXGI_FORMAT format;
    UINT width, height;
    uint64_t key, epoch, leased[BLOOD_DXGI_MAX_SLOTS];
    int64_t frequency, start, cut, next, period, duration;
    BOOL paused, discontinuity;
    Health health;
} Source;

static SRWLOCK lock = SRWLOCK_INIT;
static Source sources[BLOOD_DXGI_MAX_BANKS];
static uint32_t generations[BLOOD_DXGI_MAX_BANKS];
static uint32_t serial[BLOOD_DXGI_MAX_BANKS];

static Source *lookup(uint64_t key) {
    uint32_t i = (uint32_t)key;
    return key && i < ARRAYSIZE(sources) && sources[i].key == key ? sources + i : NULL;
}

static int64_t counter(void) {
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return t.QuadPart;
}

static int64_t ticks(int64_t q, int64_t frequency) {
    return (q / frequency) * TICKS + (q % frequency) * TICKS / frequency;
}

static HRESULT duplicate(IDXGIOutput *output, Source *s) {
    IDXGIOutput5 *five = NULL;
    HRESULT hr = IDXGIOutput_QueryInterface(output, &IID_IDXGIOutput5, (void **)&five);
    if (SUCCEEDED(hr)) {
        // The lease has one negotiated format. Never tag SDR BGRA as scRGB.
        DXGI_FORMAT supported[] = {s->format, DXGI_FORMAT_B8G8R8A8_UNORM};
        UINT count = s->format == DXGI_FORMAT_R16G16B16A16_FLOAT ? 2 : 1;
        hr = IDXGIOutput5_DuplicateOutput1(five, (IUnknown *)s->device, 0, count, supported, &s->dup);
        IDXGIOutput5_Release(five);
        if (SUCCEEDED(hr) || hr == E_ACCESSDENIED || hr == DXGI_ERROR_SESSION_DISCONNECTED) return hr;
    }
    if (s->format != DXGI_FORMAT_B8G8R8A8_UNORM) return hr;
    IDXGIOutput1 *one = NULL;
    hr = IDXGIOutput_QueryInterface(output, &IID_IDXGIOutput1, (void **)&one);
    if (SUCCEEDED(hr)) {
        hr = IDXGIOutput1_DuplicateOutput(one, (IUnknown *)s->device, &s->dup);
        IDXGIOutput1_Release(one);
    }
    return hr;
}

static void dispose(Source *s) {
    if (s->dup) IDXGIOutputDuplication_Release(s->dup);
    if (s->slots) blood_dxgi_free_bank(s->bank);
    if (s->device) blood_dxgi_release();
    *s = (Source){0};
}

int32_t blood_cap_dxgi_open(const uint8_t *id, size_t len, UINT w, UINT h, UINT num, UINT den,
                            UINT format, uint16_t capacity, uint64_t epoch, uint64_t *key) {
    BOOL native_size = (w == 0 && h == 0);
    if (!key || !id || !len || len >= 256 || (!native_size && (!w || !h)) || w > 16384 || h > 16384 ||
        !num || !den || (uint64_t)den * TICKS < num || !capacity || capacity > BLOOD_DXGI_MAX_SLOTS ||
        (format != DXGI_FORMAT_B8G8R8A8_UNORM && format != DXGI_FORMAT_R16G16B16A16_FLOAT)) return CONFIG;
    Selection selected = {.id = id, .len = len};
    int outputs = enumerate(NULL, 0, &selected);
    if (!selected.output) return outputs ? CONFIG : UNAVAILABLE;
    int rc = UNAVAILABLE;
    if (native_size) {
        w = selected.device.width;
        h = selected.device.height;
    }
    Source s = {.width = w, .height = h, .format = (DXGI_FORMAT)format, .epoch = epoch};
    if (!w || !h || w > 16384 || h > 16384 || selected.device.width != w || selected.device.height != h) { rc = CONFIG; goto done; }
    if (blood_dxgi_acquire(selected.luid, &s.device, &s.context)) goto done;
    if (FAILED(duplicate(selected.output, &s))) goto done;
    DXGI_OUTDUPL_DESC desc;
    IDXGIOutputDuplication_GetDesc(s.dup, &desc);
    if (desc.ModeDesc.Width != w || desc.ModeDesc.Height != h || desc.ModeDesc.Format != s.format ||
        desc.Rotation > DXGI_MODE_ROTATION_IDENTITY) goto done;
    LARGE_INTEGER freq;
    QueryPerformanceFrequency(&freq);
    s.frequency = freq.QuadPart;
    s.duration = (int64_t)den * TICKS / num;
    s.period = (int64_t)((double)s.frequency * den / num + 0.5);
    s.start = counter();
    s.discontinuity = TRUE;
    AcquireSRWLockExclusive(&lock);
    rc = FULL;
    for (UINT i = 0; i < ARRAYSIZE(sources); ++i) {
        if (sources[i].key || generations[i] == UINT32_MAX) continue;
        // Claim a free registry bank atomically, leaving lower banks to
        // application pools. A bank stays pinned until all readers quiesce.
        for (int bank = BLOOD_DXGI_MAX_BANKS - 1; bank >= 0; --bank) {
            if (serial[bank] == UINT32_MAX) continue;
            int result = blood_dxgi_alloc_bank((uint16_t)bank, capacity, w, h, format, 0, selected.luid);
            if (result == BLOOD_DXGI_IN_USE) continue;
            if (result) { rc = UNAVAILABLE; break; }
            s.bank = (uint16_t)bank;
            s.slots = capacity;
            s.key = ((uint64_t)++generations[i] << 32) | i;
            *key = s.key;
            sources[i] = s;
            rc = 0;
            break;
        }
        break;
    }
    ReleaseSRWLockExclusive(&lock);
done:
    IDXGIOutput_Release(selected.output);
    if (rc) dispose(&s);
    return rc;
}

static int disconnect(Source *s) {
    // A disconnected desktop requires a new output/device selection. Keep
    // outstanding leases readable and report the transition exactly once.
    s->health.offline = 1;
    IDXGIOutputDuplication_Release(s->dup);
    s->dup = NULL;
    return 2;
}

static int poll_source(Source *s, Sample *sample) {
    if (s->paused || s->health.offline) return 0;
    UINT i = 0;
    while (i < s->slots && s->leased[i]) ++i;
    if (i == s->slots) return 0;
    if (serial[s->bank] == UINT32_MAX) return disconnect(s);
    // Leave the most recent desktop update with DXGI until the next
    // deadline. Acquiring and dropping an early update would lose it
    // permanently if the desktop then stayed still.
    int64_t now = counter();
    if (now < s->next) return 0;
    DXGI_OUTDUPL_FRAME_INFO info;
    IDXGIResource *resource = NULL;
    HRESULT hr = IDXGIOutputDuplication_AcquireNextFrame(s->dup, 0, &info, &resource);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) return 0;
    // Access lost and session disconnected require the same reconnect as
    // device removal. Only a timeout is a healthy, empty poll.
    if (hr == DXGI_ERROR_ACCESS_LOST || hr == DXGI_ERROR_SESSION_DISCONNECTED) return disconnect(s);
    if (FAILED(hr)) return disconnect(s);

    // Exactly one ReleaseFrame for every successful acquisition, even for
    // cursor-only updates, old epochs, bad resources and device loss.
    int64_t time = info.LastPresentTime.QuadPart;
    int64_t pts = ticks(time, s->frequency);
    uint64_t token = 0;
    ID3D11Texture2D *src = NULL, *dst = NULL;
    BOOL copied = FALSE;
    if (info.AccumulatedFrames > 1) s->health.dropped += info.AccumulatedFrames - 1;
    if (time && time >= s->cut) {
        hr = IDXGIResource_QueryInterface(resource, &IID_ID3D11Texture2D, (void **)&src);
        if (SUCCEEDED(hr)) {
            D3D11_TEXTURE2D_DESC desc;
            ID3D11Texture2D_GetDesc(src, &desc);
            if (desc.Width != s->width || desc.Height != s->height || desc.Format != s->format)
                hr = DXGI_ERROR_ACCESS_LOST;
        }
        if (SUCCEEDED(hr)) {
            token = ((uint64_t)s->bank << 48) | ((uint64_t)i << 32) | ++serial[s->bank];
            if (blood_dxgi_activate(token)) { token = 0; hr = E_FAIL; }
            else if (!(dst = blood_dxgi_copy_texture(token))) hr = E_FAIL;
        }
        if (SUCCEEDED(hr)) {
            blood_dxgi_lock_context();
            ID3D11DeviceContext_CopyResource(s->context, (ID3D11Resource *)dst, (ID3D11Resource *)src);
            blood_dxgi_unlock_context();
            copied = TRUE;
        }
    }
    if (dst) ID3D11Texture2D_Release(dst);
    if (src) ID3D11Texture2D_Release(src);
    IDXGIResource_Release(resource);
    HRESULT released = IDXGIOutputDuplication_ReleaseFrame(s->dup);
    if (FAILED(hr) || FAILED(released) || FAILED(ID3D11Device_GetDeviceRemovedReason(s->device))) {
        if (token) blood_dxgi_deactivate(token);
        return disconnect(s);
    }
    if (!copied) return 0;
    s->leased[i] = token;
    *sample = (Sample){token, s->epoch, pts, s->duration, s->width, s->height, s->discontinuity};
    s->discontinuity = FALSE;
    s->health.last = pts;
    s->next = (s->next && now - s->next < s->period ? s->next : now) + s->period;
    ++s->health.captured;
    return 1;
}

int32_t blood_cap_dxgi_poll(uint64_t key, Sample *sample) {
    AcquireSRWLockExclusive(&lock);
    Source *s = lookup(key);
    int rc = s && sample ? poll_source(s, sample) : INVALID;
    ReleaseSRWLockExclusive(&lock);
    return rc;
}

int32_t blood_cap_dxgi_release(uint64_t key, uint64_t token) {
    AcquireSRWLockExclusive(&lock);
    Source *s = lookup(key);
    UINT i = (uint16_t)(token >> 32);
    int rc = s ? CONFIG : INVALID;
    if (s && i < s->slots && token && s->leased[i] == token && !blood_dxgi_deactivate(token)) {
        s->leased[i] = 0;
        rc = 0;
    }
    ReleaseSRWLockExclusive(&lock);
    return rc;
}

int32_t blood_cap_dxgi_health(uint64_t key, Health *out) {
    AcquireSRWLockShared(&lock);
    Source *s = lookup(key);
    int rc = INVALID;
    if (s && out) {
        *out = s->health;
        int64_t last = out->last ? out->last : ticks(s->start, s->frequency);
        int64_t age = (ticks(counter(), s->frequency) - last) / (TICKS / 1000);
        out->stale = age > UINT32_MAX ? UINT32_MAX : age < 0 ? 0 : (UINT)age;
        rc = 0;
    }
    ReleaseSRWLockShared(&lock);
    return rc;
}

static int cut(uint64_t key, uint64_t epoch, int pause) {
    AcquireSRWLockExclusive(&lock);
    Source *s = lookup(key);
    if (s && (epoch > s->epoch || (pause >= 0 && pause != s->paused))) {
        if (pause >= 0) s->paused = pause;
        else s->epoch = epoch;
        s->next = 0;
        s->cut = counter();
        s->discontinuity = TRUE;
    }
    ReleaseSRWLockExclusive(&lock);
    return s ? 0 : INVALID;
}

int32_t blood_cap_dxgi_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
int32_t blood_cap_dxgi_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

void blood_cap_dxgi_close(uint64_t key) {
    AcquireSRWLockExclusive(&lock);
    Source *s = lookup(key);
    if (s) dispose(s);
    ReleaseSRWLockExclusive(&lock);
}
