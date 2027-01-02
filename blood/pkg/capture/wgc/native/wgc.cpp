#define WIN32_LEAN_AND_MEAN
#ifndef _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#define _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#endif
#include <windows.h>
#include <dwmapi.h>
#include <d3d11_4.h>
#include <roapi.h>
#include <windows.graphics.capture.h>
#include <windows.graphics.capture.interop.h>
#include <windows.graphics.directx.direct3d11.interop.h>
#include <wrl/client.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

// Tagged placement new avoids pulling MSVC's <new> (STL1000 under Clang 20 + MSVC 14.52).
struct BloodWgcPlace {};
inline void *operator new(size_t, BloodWgcPlace, void *p) noexcept { return p; }
inline void operator delete(void *, BloodWgcPlace, void *) noexcept {}
#include "../../../frame/dxgi/include/blood_dxgi.h"

namespace {
using Microsoft::WRL::ComPtr;
using namespace ABI::Windows::Graphics::Capture;
using ABI::Windows::Graphics::SizeInt32;
using ABI::Windows::Graphics::DirectX::DirectXPixelFormat;
using ABI::Windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
using ABI::Windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
using Windows::Graphics::DirectX::Direct3D11::IDirect3DDxgiInterfaceAccess;
using FrameEvent = ABI::Windows::Foundation::ITypedEventHandler<Direct3D11CaptureFramePool *, IInspectable *>;
using ClosedEvent = ABI::Windows::Foundation::ITypedEventHandler<GraphicsCaptureItem *, IInspectable *>;

enum { INVALID = -1, CONFIG = -2, FULL = -3, DISABLED = -4, TICKS = 141120000, DEPTH = 4 };

// Fixed numeric step + HRESULT for the last open failure (no names or paths).
enum {
    WGC_STEP_RESOLVE = 1, WGC_STEP_PIN = 2, WGC_STEP_ITEM_FACTORY = 3,
    WGC_STEP_CREATE_ITEM = 4, WGC_STEP_ITEM_SIZE = 5, WGC_STEP_BRIDGE = 6,
    WGC_STEP_POOL_FACTORY = 7, WGC_STEP_CREATE_POOL = 8, WGC_STEP_CREATE_SESSION = 9,
    WGC_STEP_CURSOR = 10, WGC_STEP_EVENTS = 11, WGC_STEP_START = 12,
};
static volatile LONGLONG g_last_err = 0;
static HRESULT note_err(uint32_t step, HRESULT hr) {
    LONGLONG packed = (LONGLONG)(((uint64_t)step << 32) | (uint32_t)hr);
    InterlockedExchange64(&g_last_err, packed);
    return hr;
}

typedef struct {
    uint32_t width, height, num, den, flags, pid, id_len, name_len, bundle_len, app_len;
    uint8_t uid[512], name[512], bundle[512], app[256];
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

static struct {
    HMODULE combase, d3d, dwm;
    decltype(&RoInitialize) initialize;
    decltype(&RoUninitialize) uninitialize;
    decltype(&RoGetActivationFactory) get_factory;
    decltype(&WindowsCreateStringReference) string_ref;
    decltype(&CreateDirect3D11DeviceFromDXGIDevice) wrap;
    decltype(&DwmGetWindowAttribute) attribute;
    decltype(&CoIncrementMTAUsage) pin;
    decltype(&CoDecrementMTAUsage) unpin;
    bool ready;
} api;

static void unload_api() {
    if (api.dwm) FreeLibrary(api.dwm);
    if (api.d3d) FreeLibrary(api.d3d);
    if (api.combase) FreeLibrary(api.combase);
    api.ready = false;
}

static BOOL CALLBACK load_api(PINIT_ONCE, PVOID, PVOID *) {
    api.combase = LoadLibraryExW(L"combase.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    api.d3d = LoadLibraryExW(L"d3d11.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    api.dwm = LoadLibraryExW(L"dwmapi.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (api.combase && api.d3d) {
#define ENTRY(field, module, name) api.field = reinterpret_cast<decltype(api.field)>(GetProcAddress(api.module, #name))
        ENTRY(initialize, combase, RoInitialize);
        ENTRY(uninitialize, combase, RoUninitialize);
        ENTRY(get_factory, combase, RoGetActivationFactory);
        ENTRY(string_ref, combase, WindowsCreateStringReference);
        ENTRY(pin, combase, CoIncrementMTAUsage);
        ENTRY(unpin, combase, CoDecrementMTAUsage);
        ENTRY(wrap, d3d, CreateDirect3D11DeviceFromDXGIDevice);
        if (api.dwm) ENTRY(attribute, dwm, DwmGetWindowAttribute);
#undef ENTRY
        if (api.initialize && api.uninitialize && api.get_factory && api.string_ref &&
            api.pin && api.unpin && api.wrap && !atexit(unload_api)) {
            api.ready = true;
            return TRUE;
        }
    }
    unload_api();
    return TRUE;
}

struct Apartment {
    HRESULT hr = E_FAIL;
    Apartment() {
        static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
        if (InitOnceExecuteOnce(&once, load_api, nullptr, nullptr) && api.ready)
            hr = api.initialize(RO_INIT_MULTITHREADED);
    }
    ~Apartment() { if (SUCCEEDED(hr)) api.uninitialize(); }
    bool valid() const { return SUCCEEDED(hr) || hr == RPC_E_CHANGED_MODE; }
};

template<class T, size_t N>
static HRESULT factory(const wchar_t (&name)[N], T **out) {
    HSTRING_HEADER header;
    HSTRING value;
    HRESULT hr = api.string_ref(name, N - 1, &header, &value);
    return FAILED(hr) ? hr : api.get_factory(value, __uuidof(T), reinterpret_cast<void **>(out));
}

static bool supported() {
    ComPtr<IGraphicsCaptureSessionStatics> statics;
    boolean enabled = false;
    return SUCCEEDED(factory(L"Windows.Graphics.Capture.GraphicsCaptureSession", statics.GetAddressOf())) &&
           SUCCEEDED(statics->IsSupported(&enabled)) && enabled;
}

static bool interactive() {
    DWORD session = 0;
    return ProcessIdToSessionId(GetCurrentProcessId(), &session) && session != 0;
}

extern "C" uint32_t blood_wgc_permission_status() {
    Apartment apartment;
    return apartment.valid() && supported() && interactive();
}

static void identity(Device &d, uintptr_t id, bool window, const WCHAR *title) {
    const char *prefix = window ? "hwnd:" : "monitor:";
    d.id_len = (UINT)strlen(prefix);
    memcpy(d.uid, prefix, d.id_len);
    unsigned shift = sizeof(id) * 8 - 4;
    while (shift && !(id >> shift)) shift -= 4;
    for (;;) {
        d.uid[d.id_len++] = "0123456789abcdef"[(id >> shift) & 15];
        if (!shift) break;
        shift -= 4;
    }
    int bytes = WideCharToMultiByte(CP_UTF8, 0, title, -1, (char *)d.name, sizeof(d.name), nullptr, nullptr);
    d.name_len = bytes > 1 ? (UINT)bytes - 1 : 0;
    d.den = 1;
}

static uintptr_t parse_id(const BYTE *id, size_t len, bool window) {
    const char *prefix = window ? "hwnd:" : "monitor:";
    size_t start = strlen(prefix);
    if (!id || len <= start || len > start + sizeof(uintptr_t) * 2 || memcmp(id, prefix, start)) return 0;
    uintptr_t value = 0;
    for (size_t i = start; i < len; ++i) {
        unsigned c = id[i];
        if (c >= '0' && c <= '9') c -= '0';
        else if ((c | 32) >= 'a' && (c | 32) <= 'f') c = (c | 32) - 'a' + 10;
        else return 0;
        value = (value << 4) | c;
    }
    return value;
}

static bool has_prefix(const BYTE *id, size_t len, const char *prefix) {
    size_t n = strlen(prefix);
    return id && len >= n && !memcmp(id, prefix, n);
}

static bool ascii_ieq(const char *a, size_t alen, const char *b, size_t blen);

struct MonitorLookup {
    const char *id;
    size_t len;
    HMONITOR found;
};

static BOOL CALLBACK find_monitor_by_name(HMONITOR monitor, HDC, LPRECT, LPARAM arg) {
    MONITORINFOEXW info = {};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return TRUE;
    char name[128];
    int bytes = WideCharToMultiByte(CP_UTF8, 0, info.szDevice, -1, name, sizeof(name), nullptr, nullptr);
    if (bytes <= 1) return TRUE;
    MonitorLookup *q = reinterpret_cast<MonitorLookup *>(arg);
    if (ascii_ieq(name, (size_t)(bytes - 1), q->id, q->len)) {
        q->found = monitor;
        return FALSE;
    }
    return TRUE;
}

static size_t wide_to_utf8(const WCHAR *src, size_t max_wchars, char *dst, size_t cap) {
    size_t wlen = 0;
    while (wlen < max_wchars && src[wlen]) ++wlen;
    if (!wlen || !cap) return 0;
    int n = WideCharToMultiByte(CP_UTF8, 0, src, (int)wlen, dst, (int)cap, nullptr, nullptr);
    return n > 0 && (size_t)n <= cap ? (size_t)n : 0;
}

struct DisplayConfigTable {
    DISPLAYCONFIG_PATH_INFO *paths = nullptr;
    UINT32 path_count = 0;
    ~DisplayConfigTable() { free(paths); }
};

static bool query_display_config(DisplayConfigTable *out) {
    for (int attempt = 0; attempt < 3; ++attempt) {
        UINT32 pc = 0, mc = 0;
        if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &pc, &mc) != ERROR_SUCCESS) return false;
        if (!pc || pc > 4096 || mc > 4096) return false;
        auto *paths = (DISPLAYCONFIG_PATH_INFO *)calloc(pc, sizeof(DISPLAYCONFIG_PATH_INFO));
        auto *modes = (DISPLAYCONFIG_MODE_INFO *)calloc(mc ? mc : 1, sizeof(DISPLAYCONFIG_MODE_INFO));
        if (!paths || !modes) { free(paths); free(modes); return false; }
        LONG rc = QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &pc, paths, &mc, modes, nullptr);
        free(modes);
        if (rc == ERROR_INSUFFICIENT_BUFFER) { free(paths); continue; }
        if (rc != ERROR_SUCCESS) { free(paths); return false; }
        out->paths = paths;
        out->path_count = pc;
        return true;
    }
    return false;
}

static bool source_is_mirrored(const DisplayConfigTable &cfg, const DISPLAYCONFIG_PATH_SOURCE_INFO &src) {
    UINT32 count = 0;
    for (UINT32 i = 0; i < cfg.path_count; ++i) {
        const auto &s = cfg.paths[i].sourceInfo;
        if (s.adapterId.LowPart == src.adapterId.LowPart &&
            s.adapterId.HighPart == src.adapterId.HighPart &&
            s.id == src.id && ++count > 1) return true;
    }
    return false;
}

static size_t source_gdi_utf8(const DISPLAYCONFIG_PATH_INFO &path, char *dst, size_t cap) {
    DISPLAYCONFIG_SOURCE_DEVICE_NAME req = {};
    req.header.type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    req.header.size = sizeof(req);
    req.header.adapterId = path.sourceInfo.adapterId;
    req.header.id = path.sourceInfo.id;
    if (DisplayConfigGetDeviceInfo(&req.header) != ERROR_SUCCESS) return 0;
    return wide_to_utf8(req.viewGdiDeviceName, ARRAYSIZE(req.viewGdiDeviceName), dst, cap);
}

static bool target_device_info(const DISPLAYCONFIG_PATH_INFO &path, DISPLAYCONFIG_TARGET_DEVICE_NAME *out) {
    *out = {};
    out->header.type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    out->header.size = sizeof(*out);
    out->header.adapterId = path.targetInfo.adapterId;
    out->header.id = path.targetInfo.id;
    return DisplayConfigGetDeviceInfo(&out->header) == ERROR_SUCCESS && out->monitorDevicePath[0] != 0;
}

static HMONITOR resolve_monitor(const BYTE *id, size_t len) {
    if (ascii_ieq((const char *)id, len, "main", 4)) {
        POINT origin = {0, 0};
        return MonitorFromPoint(origin, MONITOR_DEFAULTTOPRIMARY);
    }
    if (has_prefix(id, len, "monitor:")) {
        HMONITOR mon = (HMONITOR)parse_id(id, len, false);
        MONITORINFO info = {};
        info.cbSize = sizeof(info);
        return mon && GetMonitorInfoW(mon, &info) ? mon : nullptr;
    }
    MonitorLookup q{(const char *)id, len, nullptr};
    EnumDisplayMonitors(nullptr, nullptr, find_monitor_by_name, (LPARAM)&q);
    if (q.found) return q.found;
    // Match Rust 0.0.19 DISPLAYCONFIG monitorDevicePath IDs (case-insensitive, non-mirrored).
    DisplayConfigTable cfg;
    if (!query_display_config(&cfg)) return nullptr;
    for (UINT32 i = 0; i < cfg.path_count; ++i) {
        if (source_is_mirrored(cfg, cfg.paths[i].sourceInfo)) continue;
        DISPLAYCONFIG_TARGET_DEVICE_NAME tgt;
        if (!target_device_info(cfg.paths[i], &tgt)) continue;
        char dev_path[512];
        size_t plen = wide_to_utf8(tgt.monitorDevicePath, ARRAYSIZE(tgt.monitorDevicePath), dev_path, sizeof(dev_path));
        if (!plen || !ascii_ieq(dev_path, plen, (const char *)id, len)) continue;
        char gdi[128];
        size_t glen = source_gdi_utf8(cfg.paths[i], gdi, sizeof(gdi));
        if (!glen) return nullptr;
        MonitorLookup by_gdi{gdi, glen, nullptr};
        EnumDisplayMonitors(nullptr, nullptr, find_monitor_by_name, (LPARAM)&by_gdi);
        return by_gdi.found;
    }
    return nullptr;
}

struct Enumeration {
    Device *rows;
    size_t capacity, count;
    const DisplayConfigTable *cfg;
    BOOL append(const Device &d) {
        if (count < capacity) rows[count] = d;
        return ++count <= capacity;
    }
};

static BOOL CALLBACK monitor_info(HMONITOR monitor, HDC, LPRECT, LPARAM arg) {
    MONITORINFOEXW info = {};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return TRUE;
    Device d = {};
    const RECT &rect = info.rcMonitor;
    if (rect.right <= rect.left || rect.bottom <= rect.top) return TRUE;
    d.width = rect.right - rect.left;
    d.height = rect.bottom - rect.top;
    d.flags = (info.dwFlags & MONITORINFOF_PRIMARY) ? 1 : 0;
    DEVMODEW mode = {};
    mode.dmSize = sizeof(mode);
    if (EnumDisplaySettingsW(info.szDevice, ENUM_CURRENT_SETTINGS, &mode)) {
        // Use physical mode pixels so sizes match WGC's item size without DPI scaling.
        if (mode.dmPelsWidth && mode.dmPelsHeight) {
            d.width = mode.dmPelsWidth;
            d.height = mode.dmPelsHeight;
        }
        d.num = mode.dmDisplayFrequency > 1 ? mode.dmDisplayFrequency : 60;
    } else {
        d.num = 60;
    }
    d.den = 1;
    Enumeration *e = reinterpret_cast<Enumeration *>(arg);
    char gdi[128];
    size_t gdi_len = wide_to_utf8(info.szDevice, ARRAYSIZE(info.szDevice), gdi, sizeof(gdi));
    // Prefer Rust 0.0.19's stable DISPLAYCONFIG monitorDevicePath (non-mirrored),
    // falling back to the GDI device name (e.g. \\.\DISPLAY1) for RDP/mirrored displays.
    if (gdi_len && e->cfg) {
        for (UINT32 i = 0; i < e->cfg->path_count; ++i) {
            if (source_is_mirrored(*e->cfg, e->cfg->paths[i].sourceInfo)) continue;
            char src_gdi[128];
            size_t slen = source_gdi_utf8(e->cfg->paths[i], src_gdi, sizeof(src_gdi));
            if (!slen || !ascii_ieq(src_gdi, slen, gdi, gdi_len)) continue;
            DISPLAYCONFIG_TARGET_DEVICE_NAME tgt;
            if (target_device_info(e->cfg->paths[i], &tgt)) {
                size_t plen = wide_to_utf8(tgt.monitorDevicePath, ARRAYSIZE(tgt.monitorDevicePath),
                                           (char *)d.uid, sizeof(d.uid));
                if (plen) d.id_len = (UINT)plen;
                size_t flen = wide_to_utf8(tgt.monitorFriendlyDeviceName,
                                           ARRAYSIZE(tgt.monitorFriendlyDeviceName),
                                           (char *)d.name, sizeof(d.name));
                if (flen) d.name_len = (UINT)flen;
            }
            break;
        }
    }
    if (!d.name_len) {
        DISPLAY_DEVICEW disp = {};
        disp.cb = sizeof(disp);
        if (EnumDisplayDevicesW(info.szDevice, 0, &disp, 0) && disp.DeviceString[0]) {
            d.name_len = (UINT)wide_to_utf8(disp.DeviceString, ARRAYSIZE(disp.DeviceString),
                                            (char *)d.name, sizeof(d.name));
        } else if (gdi_len && gdi_len <= sizeof(d.name)) {
            memcpy(d.name, gdi, gdi_len);
            d.name_len = (UINT)gdi_len;
        }
    }
    if (!d.id_len) {
        if (gdi_len && gdi_len <= sizeof(d.uid)) {
            memcpy(d.uid, gdi, gdi_len);
            d.id_len = (UINT)gdi_len;
        } else {
            identity(d, (uintptr_t)monitor, false, info.szDevice);
        }
    }
    return e->append(d);
}

static bool capturable(HWND window, RECT *rect) {
    DWORD cloaked = 0, affinity = 0;
    if (!IsWindowVisible(window) || IsIconic(window) || GetAncestor(window, GA_ROOT) != window ||
        (GetWindowLongPtrW(window, GWL_EXSTYLE) & WS_EX_TOOLWINDOW) ||
        (GetWindowDisplayAffinity(window, &affinity) && affinity != WDA_NONE)) return false;
    if (api.attribute && SUCCEEDED(api.attribute(window, DWMWA_CLOAKED, &cloaked, sizeof(cloaked))) &&
        cloaked) return false;
    if ((!api.attribute || FAILED(api.attribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, rect, sizeof(*rect)))) &&
        !GetWindowRect(window, rect)) return false;
    return rect->right > rect->left && rect->bottom > rect->top;
}

static unsigned char ascii_lower_byte(unsigned char c) {
    return (c >= 'A' && c <= 'Z') ? (unsigned char)(c + ('a' - 'A')) : c;
}

static bool ascii_ieq(const char *a, size_t alen, const char *b, size_t blen) {
    if (alen != blen) return false;
    for (size_t i = 0; i < alen; ++i) {
        if (ascii_lower_byte((unsigned char)a[i]) != ascii_lower_byte((unsigned char)b[i])) return false;
    }
    return true;
}

static bool path_ieq(const char *a, size_t alen, const char *b, size_t blen) {
    if (alen != blen) return false;
    for (size_t i = 0; i < alen; ++i) {
        unsigned char ca = ascii_lower_byte((unsigned char)a[i]);
        unsigned char cb = ascii_lower_byte((unsigned char)b[i]);
        if (ca == '\\') ca = '/';
        if (cb == '\\') cb = '/';
        if (ca != cb) return false;
    }
    return true;
}

static bool bundle_belongs_bytes(const char *hidden, size_t hlen, const char *cand, size_t clen) {
    if (!hlen || clen < hlen) return false;
    for (size_t i = 0; i < hlen; ++i) {
        if (ascii_lower_byte((unsigned char)cand[i]) != ascii_lower_byte((unsigned char)hidden[i])) return false;
    }
    return clen == hlen || cand[hlen] == '.';
}

static void path_file_name(const char *path, size_t len, const char **out, size_t *out_len) {
    size_t start = 0;
    for (size_t i = len; i > 0; --i) {
        if (path[i - 1] == '\\' || path[i - 1] == '/') { start = i; break; }
    }
    *out = path + start;
    *out_len = len - start;
}

static void file_name_stem(const char *name, size_t len, const char **out, size_t *out_len) {
    *out = name;
    if (len > 4 && ascii_ieq(name + len - 4, 4, ".exe", 4)) *out_len = len - 4;
    else *out_len = len;
}

static bool query_process_path(DWORD pid, char *out, size_t cap, size_t *out_len) {
    if (!pid || !out || !cap) return false;
    HANDLE proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!proc) return false;
    WCHAR wbuf[1024];
    DWORD wlen = ARRAYSIZE(wbuf);
    BOOL ok = QueryFullProcessImageNameW(proc, 0, wbuf, &wlen);
    CloseHandle(proc);
    if (!ok || !wlen) return false;
    int bytes = WideCharToMultiByte(CP_UTF8, 0, wbuf, (int)wlen, out, (int)cap, nullptr, nullptr);
    if (bytes <= 0 || (size_t)bytes > cap) return false;
    *out_len = (size_t)bytes;
    return true;
}

static bool owner_matches_entry(const char *path, size_t path_len, const char *entry, size_t entry_len) {
    while (entry_len && (entry[0] == ' ' || entry[0] == '\t' || entry[0] == '\r')) { ++entry; --entry_len; }
    while (entry_len && (entry[entry_len - 1] == ' ' || entry[entry_len - 1] == '\t' || entry[entry_len - 1] == '\r')) { --entry_len; }
    if (!entry_len) return false;
    const char *fname = nullptr, *stem = nullptr;
    size_t flen = 0, slen = 0;
    path_file_name(path, path_len, &fname, &flen);
    file_name_stem(fname, flen, &stem, &slen);
    return path_ieq(path, path_len, entry, entry_len) ||
           ascii_ieq(fname, flen, entry, entry_len) ||
           ascii_ieq(stem, slen, entry, entry_len) ||
           bundle_belongs_bytes(entry, entry_len, path, path_len) ||
           bundle_belongs_bytes(entry, entry_len, stem, slen);
}

static bool owner_matches_excluded(const char *path, size_t path_len, const BYTE *excluded, size_t excluded_len) {
    size_t pos = 0;
    while (pos < excluded_len) {
        size_t end = pos;
        while (end < excluded_len && excluded[end] != '\n') ++end;
        if (end > pos && owner_matches_entry(path, path_len, (const char *)(excluded + pos), end - pos))
            return true;
        pos = end + 1;
    }
    return false;
}

static BOOL CALLBACK window_info(HWND window, LPARAM arg) {
    RECT rect;
    if (!capturable(window, &rect)) return TRUE;
    DWORD pid = 0;
    GetWindowThreadProcessId(window, &pid);
    if (!pid) return TRUE;
    Device d = {};
    size_t blen = 0;
    if (!query_process_path(pid, (char *)d.bundle, sizeof(d.bundle), &blen)) return TRUE;
    const char *fname = nullptr, *stem = nullptr;
    size_t flen = 0, slen = 0;
    path_file_name((const char *)d.bundle, blen, &fname, &flen);
    file_name_stem(fname, flen, &stem, &slen);
    if (slen > sizeof(d.app)) slen = sizeof(d.app);
    if (slen) memcpy(d.app, stem, slen);
    WCHAR title[256] = {};
    GetWindowTextW(window, title, ARRAYSIZE(title));
    d.width = rect.right - rect.left;
    d.height = rect.bottom - rect.top;
    d.num = 60;
    d.flags = 2;
    d.pid = (uint32_t)pid;
    d.bundle_len = (uint32_t)blen;
    d.app_len = (uint32_t)slen;
    identity(d, (uintptr_t)window, true, title);
    return reinterpret_cast<Enumeration *>(arg)->append(d);
}

extern "C" int32_t blood_wgc_list_devices(Device *rows, size_t cap) {
    if (cap && !rows) return CONFIG;
    if (!blood_wgc_permission_status()) return 0;
    DisplayConfigTable cfg;
    bool has_cfg = query_display_config(&cfg);
    Enumeration e{rows, cap, 0, has_cfg ? &cfg : nullptr};
    EnumDisplayMonitors(nullptr, nullptr, monitor_info, (LPARAM)&e);
    if (e.count <= cap) EnumWindows(window_info, (LPARAM)&e);
    return e.count > cap ? FULL : (int)e.count;
}

struct Slot {
    Sample sample;
    BOOL leased;
    uint16_t bank;
    UINT width, height;
};

// Both event registrations retain this object. COM owns any late invocations,
// which see closing under the same lock as frame delivery.
struct Source final : FrameEvent, ClosedEvent {
    LONG refs = 1;
    SRWLOCK lock = SRWLOCK_INIT;
    BOOL closing = FALSE, paused = FALSE, discontinuity = TRUE, notified = FALSE;
    bool frame_added = false, closed_added = false;
    EventRegistrationToken arrived{}, closed{};
    CO_MTA_USAGE_COOKIE apartment = nullptr;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    ComPtr<IDirect3DDevice> bridge;
    ComPtr<IGraphicsCaptureItem> item;
    ComPtr<IDirect3D11CaptureFramePool> pool;
    ComPtr<IGraphicsCaptureSession> session;
    UINT width = 0, height = 0, capacity = 0;
    DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
    uint64_t epoch = 0;
    int64_t start = 0, duration = 0, cutoff = 0, next = 0;
    Slot slots[DEPTH]{};
    Health health{};

    ULONG STDMETHODCALLTYPE AddRef() override { return (ULONG)InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = (ULONG)InterlockedDecrement(&refs);
        if (!n) {
            this->~Source();
            free(this);
        }
        return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(IAgileObject) || iid == __uuidof(FrameEvent))
            *out = static_cast<FrameEvent *>(this);
        else if (iid == __uuidof(ClosedEvent)) *out = static_cast<ClosedEvent *>(this);
        else return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Invoke(IDirect3D11CaptureFramePool *, IInspectable *) override;
    HRESULT STDMETHODCALLTYPE Invoke(IGraphicsCaptureItem *, IInspectable *) override;
};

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

extern "C" int32_t blood_wgc_poll(uint64_t key, Sample *out) {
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

extern "C" int32_t blood_wgc_release(uint64_t key, uint64_t token) {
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

extern "C" int32_t blood_wgc_health(uint64_t key, Health *out) {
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
        s->cutoff = now_ticks();
        s->next = 0;
    }
    ReleaseSRWLockExclusive(&s->lock);
    return 0;
}

extern "C" int32_t blood_wgc_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
extern "C" int32_t blood_wgc_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

// One single-slot bank per in-flight image. Resizes replace only idle storage;
// an outstanding frame remains readable at its original dimensions.
static bool resize_slot(Slot *slot, const Source *s) {
    if (slot->width == s->width && slot->height == s->height) return true;
    if (slot->width) {
        blood_dxgi_free_bank(slot->bank);
        slot->width = slot->height = 0;
    }
    for (int bank = BLOOD_DXGI_MAX_BANKS - 1; bank >= 0; --bank) {
        int rc = blood_dxgi_alloc_bank((uint16_t)bank, 1, s->width, s->height, s->format, 0, 0);
        if (rc == BLOOD_DXGI_IN_USE) continue;
        if (rc) return false;
        slot->bank = (uint16_t)bank;
        slot->width = s->width;
        slot->height = s->height;
        return true;
    }
    return false;
}

static HRESULT copy_texture(Source *s, ID3D11Texture2D *src, int64_t pts) {
    D3D11_TEXTURE2D_DESC desc;
    src->GetDesc(&desc);
    ComPtr<ID3D11Device> owner;
    src->GetDevice(&owner);
    if (owner.Get() != s->device || desc.Width != s->width || desc.Height != s->height ||
        desc.Format != s->format || desc.SampleDesc.Count != 1) return E_INVALIDARG;
    Slot *slot = reserve_slot(s);
    if (!slot) return S_FALSE;
    if (!resize_slot(slot, s) || serial[slot->bank] == UINT32_MAX) return E_OUTOFMEMORY;
    uint64_t token = ((uint64_t)slot->bank << 48) | ++serial[slot->bank];
    if (blood_dxgi_activate(token)) return E_FAIL;
    ComPtr<ID3D11Texture2D> dst;
    dst.Attach(blood_dxgi_copy_texture(token));
    if (dst) {
        blood_dxgi_lock_context();
        s->context->CopySubresourceRegion(dst.Get(), 0, 0, 0, 0, src, 0, nullptr);
        blood_dxgi_unlock_context();
    }
    if (!dst || FAILED(s->device->GetDeviceRemovedReason())) {
        blood_dxgi_deactivate(token);
        return E_FAIL;
    }
    slot->sample.token = token;
    enqueue(s, slot, pts);
    s->next = (s->next && pts - s->next < s->duration ? s->next : pts) + s->duration;
    return S_OK;
}

static HRESULT copy_frame(Source *s, IDirect3D11CaptureFrame *frame) {
    ABI::Windows::Foundation::TimeSpan stamp{};
    HRESULT hr = frame->get_SystemRelativeTime(&stamp);
    if (FAILED(hr)) return hr;
    if (stamp.Duration <= 0) return S_FALSE;
    int64_t pts = stamp.Duration / 10000000 * TICKS + stamp.Duration % 10000000 * TICKS / 10000000;
    if (s->paused || pts < s->cutoff || pts < s->next) return S_FALSE;
    ComPtr<IDirect3DSurface> surface;
    ComPtr<IDirect3DDxgiInterfaceAccess> access;
    ComPtr<ID3D11Texture2D> src;
    hr = frame->get_Surface(&surface);
    if (SUCCEEDED(hr)) hr = surface.As(&access);
    if (SUCCEEDED(hr)) hr = access->GetInterface(IID_PPV_ARGS(&src));
    return FAILED(hr) ? hr : copy_texture(s, src.Get(), pts);
}

static HRESULT close_object(IUnknown *object) {
    if (!object) return S_OK;
    ComPtr<ABI::Windows::Foundation::IClosable> closable;
    HRESULT hr = object->QueryInterface(IID_PPV_ARGS(&closable));
    return FAILED(hr) ? hr : closable->Close();
}

static HRESULT receive(Source *s, IDirect3D11CaptureFramePool *pool) {
    ComPtr<IDirect3D11CaptureFrame> frame;
    HRESULT hr = pool->TryGetNextFrame(&frame);
    if (FAILED(hr) || !frame) return hr;
    SizeInt32 size{};
    hr = frame->get_ContentSize(&size);
    bool visible = size.Width > 0 && size.Height > 0;
    bool resize = visible && ((UINT)size.Width != s->width || (UINT)size.Height != s->height);
    if (SUCCEEDED(hr) && visible && !resize) hr = copy_frame(s, frame.Get());
    HRESULT closed = close_object(frame.Get());
    frame.Reset();
    if (FAILED(hr)) return hr;
    if (FAILED(closed)) return closed;
    if (!resize) return S_OK;
    if (size.Width > 16384 || size.Height > 16384) return E_INVALIDARG;
    // The resize notification may carry clipped/undefined pixels. Return
    // the frame before recreating the pool and wait for the new extent.
    discard_ready(s);
    s->next = 0;
    hr = pool->Recreate(s->bridge.Get(), (DirectXPixelFormat)s->format, DEPTH, size);
    if (SUCCEEDED(hr)) {
        s->width = (UINT)size.Width;
        s->height = (UINT)size.Height;
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE Source::Invoke(IDirect3D11CaptureFramePool *sender, IInspectable *) {
    AcquireSRWLockExclusive(&lock);
    if (!closing && !health.offline && FAILED(receive(this, sender))) offline(this);
    ReleaseSRWLockExclusive(&lock);
    return S_OK;
}

HRESULT STDMETHODCALLTYPE Source::Invoke(IGraphicsCaptureItem *, IInspectable *) {
    AcquireSRWLockExclusive(&lock);
    if (!closing) offline(this);
    ReleaseSRWLockExclusive(&lock);
    return S_OK;
}

static HRESULT create_bridge(Source *s) {
    if (blood_dxgi_acquire(0, &s->device, &s->context)) return E_FAIL;
    ComPtr<ID3D11Multithread> guard;
    if (SUCCEEDED(s->context->QueryInterface(IID_PPV_ARGS(&guard)))) {
        // WinRT can submit to the device from its own worker thread.
        blood_dxgi_lock_context();
        guard->SetMultithreadProtected(TRUE);
        blood_dxgi_unlock_context();
    }
    ComPtr<IDXGIDevice> dxgi;
    ComPtr<IInspectable> wrapper;
    HRESULT hr = s->device->QueryInterface(IID_PPV_ARGS(&dxgi));
    if (SUCCEEDED(hr)) hr = api.wrap(dxgi.Get(), &wrapper);
    if (SUCCEEDED(hr)) hr = wrapper.As(&s->bridge);
    return hr;
}

static HRESULT start(Source *s, uintptr_t id, bool window, bool cursor) {
    HRESULT hr = api.pin(&s->apartment);
    if (FAILED(hr)) return note_err(WGC_STEP_PIN, hr);
    ComPtr<IGraphicsCaptureItemInterop> interop;
    hr = factory(L"Windows.Graphics.Capture.GraphicsCaptureItem", interop.GetAddressOf());
    if (FAILED(hr)) return note_err(WGC_STEP_ITEM_FACTORY, hr);
    hr = window ? interop->CreateForWindow((HWND)id, IID_PPV_ARGS(&s->item))
                : interop->CreateForMonitor((HMONITOR)id, IID_PPV_ARGS(&s->item));
    if (FAILED(hr)) return note_err(WGC_STEP_CREATE_ITEM, hr);
    SizeInt32 size{};
    hr = s->item->get_Size(&size);
    if (FAILED(hr)) return note_err(WGC_STEP_ITEM_SIZE, hr);
    if (size.Width <= 0 || size.Height <= 0 || size.Width > 16384 || size.Height > 16384)
        return note_err(WGC_STEP_ITEM_SIZE, E_INVALIDARG);
    s->width = (UINT)size.Width;
    s->height = (UINT)size.Height;
    hr = create_bridge(s);
    if (FAILED(hr)) return note_err(WGC_STEP_BRIDGE, hr);
    ComPtr<IDirect3D11CaptureFramePoolStatics2> pools;
    hr = factory(L"Windows.Graphics.Capture.Direct3D11CaptureFramePool", pools.GetAddressOf());
    if (FAILED(hr)) return note_err(WGC_STEP_POOL_FACTORY, hr);
    hr = pools->CreateFreeThreaded(s->bridge.Get(), (DirectXPixelFormat)s->format,
                                   DEPTH, size, &s->pool);
    if (FAILED(hr)) return note_err(WGC_STEP_CREATE_POOL, hr);
    hr = s->pool->CreateCaptureSession(s->item.Get(), &s->session);
    if (FAILED(hr)) return note_err(WGC_STEP_CREATE_SESSION, hr);

    ComPtr<IGraphicsCaptureSession2> options;
    if (SUCCEEDED(s->session.As(&options))) {
        hr = options->put_IsCursorCaptureEnabled(cursor ? TRUE : FALSE);
        if (FAILED(hr)) return note_err(WGC_STEP_CURSOR, hr);
    } else if (!cursor) return note_err(WGC_STEP_CURSOR, E_NOINTERFACE); // Older sessions always draw the pointer.
    ComPtr<IGraphicsCaptureSession3> border;
    if (SUCCEEDED(s->session.As(&border))) border->put_IsBorderRequired(false);

    s->start = now_ticks();
    hr = s->item->add_Closed(s, &s->closed);
    if (FAILED(hr)) return note_err(WGC_STEP_EVENTS, hr);
    s->closed_added = true;
    hr = s->pool->add_FrameArrived(s, &s->arrived);
    if (FAILED(hr)) return note_err(WGC_STEP_EVENTS, hr);
    s->frame_added = true;
    hr = s->session->StartCapture();
    return FAILED(hr) ? note_err(WGC_STEP_START, hr) : hr;
}

static void dispose(Source *s) {
    AcquireSRWLockExclusive(&s->lock);
    s->closing = TRUE;
    ReleaseSRWLockExclusive(&s->lock);
    if (s->frame_added) s->pool->remove_FrameArrived(s->arrived);
    if (s->closed_added) s->item->remove_Closed(s->closed);
    close_object(s->session.Get());
    close_object(s->pool.Get());
    s->session.Reset();
    s->pool.Reset();
    s->item.Reset();
    close_object(s->bridge.Get());
    s->bridge.Reset();
    for (Slot &slot : s->slots) if (slot.width) blood_dxgi_free_bank(slot.bank);
    if (s->device) blood_dxgi_release();
    if (s->apartment) api.unpin(s->apartment);
    s->Release();
}

extern "C" int32_t blood_wgc_open(const BYTE *id, size_t len, UINT w, UINT h, UINT num, UINT den,
                                   UINT format, uint16_t capacity, uint64_t epoch, UINT window,
                                   UINT cursor, const BYTE *excluded, size_t excluded_len,
                                   const BYTE *expected_owner, size_t expected_owner_len,
                                   UINT expected_pid, uint64_t *key) {
    note_err(0, 0);
    if (!key || !w || !h || w > 16384 || h > 16384 || !num || !den || (uint64_t)den * TICKS < num ||
        !capacity || capacity > DEPTH || window > 1 || cursor > 1 ||
        (!window && excluded_len) || (excluded_len && !excluded) || (expected_owner_len && !expected_owner) ||
        (format != DXGI_FORMAT_B8G8R8A8_UNORM && format != DXGI_FORMAT_R16G16B16A16_FLOAT)) return CONFIG;
    if (!id || !len || len > 512 || memchr(id, 0, len)) return CONFIG;
    uintptr_t target = 0;
    if (window) {
        target = parse_id(id, len, true);
        if (!target) return CONFIG;
    } else if (has_prefix(id, len, "monitor:")) {
        if (!parse_id(id, len, false)) return CONFIG;
    }
    Apartment apartment;
    if (!apartment.valid() || !supported() || !interactive()) return DISABLED;
    if (!window) {
        target = (uintptr_t)resolve_monitor(id, len);
        if (!target) {
            note_err(WGC_STEP_RESOLVE, HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND));
            return ascii_ieq((const char *)id, len, "main", 4) ? DISABLED : CONFIG;
        }
    }
    RECT rect;
    DWORD pid = 0;
    char owner_path[512] = {};
    size_t owner_len = 0;
    if (window) {
        if (!capturable((HWND)target, &rect)) return DISABLED;
        GetWindowThreadProcessId((HWND)target, &pid);
        if (!pid) return INVALID;
        if (expected_pid && pid != expected_pid) return INVALID;
        if (!query_process_path(pid, owner_path, sizeof(owner_path), &owner_len)) return INVALID;
        if (expected_owner_len && !path_ieq(owner_path, owner_len, (const char *)expected_owner, expected_owner_len))
            return INVALID;
        if (excluded_len && owner_matches_excluded(owner_path, owner_len, excluded, excluded_len))
            return INVALID;
    }
    void *memory = malloc(sizeof(Source));
    if (!memory) return FULL;
    Source *s = new (BloodWgcPlace{}, memory) Source{};
    s->format = (DXGI_FORMAT)format;
    s->capacity = capacity;
    s->epoch = epoch;
    s->duration = (int64_t)den * TICKS / num;
    int rc = DISABLED;
    if (SUCCEEDED(start(s, target, window != 0, cursor != 0))) {
        bool bound_ok = true;
        if (window) {
            DWORD pid_after = 0;
            char after_path[512] = {};
            size_t after_len = 0;
            GetWindowThreadProcessId((HWND)target, &pid_after);
            bound_ok = IsWindow((HWND)target) && pid_after == pid &&
                       query_process_path(pid_after, after_path, sizeof(after_path), &after_len) &&
                       path_ieq(owner_path, owner_len, after_path, after_len);
        }
        rc = bound_ok ? publish(s, key) : INVALID;
    }
    if (rc) dispose(s);
    return rc;
}

extern "C" uint64_t blood_wgc_last_error() {
    return (uint64_t)InterlockedExchange64(&g_last_err, 0);
}

extern "C" void blood_wgc_close(uint64_t key) {
    AcquireSRWLockExclusive(&table);
    Source *s = lookup(key);
    if (s) sources[(UINT)key] = NULL;
    ReleaseSRWLockExclusive(&table);
    if (s) {
        Apartment apartment;
        dispose(s);
    }
}

} // namespace
