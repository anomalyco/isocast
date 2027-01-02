#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <audiopolicy.h>
#include <tlhelp32.h>
#include <initguid.h>
#include <functiondiscoverykeys_devpkey.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <math.h>
#include <string.h>
#include <wchar.h>
#include "process_clock.h"

static _Atomic bool g_helper_mode = false;
void blood_wasapi_enable_helper(void) {
    atomic_store_explicit(&g_helper_mode, true, memory_order_release);
}

#ifndef AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
#define AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY 0x08000000
#endif

/* COM interfaces declared without C UUID definitions in the SDK. */
static const GUID float_format = {WAVE_FORMAT_IEEE_FLOAT,0,0x0010,{0x80,0,0,0xaa,0,0x38,0x9b,0x71}};
static const GUID enumerator_class = {0xbcde0395,0xe52f,0x467c,{0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const GUID enumerator_iid = {0xa95664d2,0x9614,0x4f35,{0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const GUID client_iid = {0x1cb9ad4c,0xdbfa,0x4c32,{0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const GUID client3_iid = {0x7ed4ee07,0x8e67,0x4cd4,{0x8c,0x1a,0x2b,0x7a,0x59,0x87,0xad,0x42}};
static const GUID capture_iid = {0xc8adbd64,0xe71e,0x48a0,{0xa4,0xde,0x18,0x5c,0x39,0x5c,0xd3,0x17}};
static const GUID render_iid = {0xf294acfc,0x3146,0x4483,{0xa7,0xbf,0xad,0xdc,0xa7,0xc2,0x60,0xe2}};
static const GUID clock_iid = {0xcd63314f,0x3fba,0x4a1b,{0x81,0x2c,0xef,0x96,0x35,0x87,0x28,0xe7}};
static const GUID completion_iid = {0x41d949ab,0x9862,0x444a,{0x80,0xf6,0xc2,0x61,0x33,0x4d,0xa5,0xeb}};
static const GUID session_manager2_iid = {0x77aa99a0,0x1bd6,0x484f,{0x8b,0xc7,0x2c,0x65,0x4c,0x9a,0x9b,0x6f}};
static const GUID session_control2_iid = {0xbfb7ff88,0x7239,0x4fc9,{0x8f,0xa2,0x07,0xc9,0x50,0xbe,0x9c,0x6d}};

enum { Q = 128, SLOTS = 32, TICKS = 141120000, HNS = 10000000, MAX_LIST = 4096, MAX_TEXT = 32768 };
enum { STALE = -1, DEVICE = -2, UNSUPPORTED = -3, INVALID = -4, CAPACITY = -5 };
enum {
    EXCL_OK = 0,
    EXCL_UNSUPPORTED = 1,
    EXCL_INVALID = 2,
    EXCL_NOT_RUNNING = 3,
    EXCL_DENIED = 4,
    EXCL_MULTI_TREE = 5,
    EXCL_SNAPSHOT_ERR = 6,
};
typedef struct {
    uint32_t channels, rate, input, preferred, pid, playing;
    uint8_t uid[2048], name[512], binary[768];
} Row;

static HRESULT enumerator(IMMDeviceEnumerator **out) {
    return CoCreateInstance(&enumerator_class, NULL, CLSCTX_INPROC_SERVER, &enumerator_iid, (void **)out);
}

static bool unavailable(HRESULT hr) {
    return hr == AUDCLNT_E_SERVICE_NOT_RUNNING || hr == E_NOTFOUND ||
           hr == HRESULT_FROM_WIN32(RPC_S_SERVER_UNAVAILABLE) ||
           hr == HRESULT_FROM_WIN32(ERROR_SERVICE_DISABLED) ||
           hr == HRESULT_FROM_WIN32(ERROR_SERVICE_NOT_ACTIVE);
}

static bool utf8(LPCWSTR name, uint8_t *out, int size) {
    return name && WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, name, -1, (LPSTR)out, size, NULL, NULL);
}

static void copy_utf8_trunc(char *dst, size_t cap, const char *src, size_t len) {
    if (!cap) return;
    if (len >= cap) {
        len = cap - 1;
        while (len > 0 && ((unsigned char)src[len] & 0xC0u) == 0x80u) --len;
    }
    memcpy(dst, src, len);
    dst[len] = '\0';
}

/* Query a process's full Win32 executable path, growing from a 512-unit stack
 * buffer up to MAX_TEXT (32768) UTF-16 units on ERROR_INSUFFICIENT_BUFFER. */
static WCHAR *query_image_name_alloc(HANDLE proc) {
    WCHAR stack[512];
    DWORD len = 512;
    if (QueryFullProcessImageNameW(proc, 0, stack, &len)) {
        if (len == 0 || len >= 512) return NULL;
        WCHAR *out = malloc(((size_t)len + 1) * sizeof(WCHAR));
        if (!out) return NULL;
        memcpy(out, stack, (size_t)len * sizeof(WCHAR));
        out[len] = 0;
        return out;
    }
    if (GetLastError() != ERROR_INSUFFICIENT_BUFFER) return NULL;
    WCHAR *heap = malloc((size_t)MAX_TEXT * sizeof(WCHAR));
    if (!heap) return NULL;
    len = MAX_TEXT;
    if (!QueryFullProcessImageNameW(proc, 0, heap, &len) || len == 0 || len >= MAX_TEXT) {
        free(heap);
        return NULL;
    }
    heap[len] = 0;
    return heap;
}

static bool process_path_utf8(DWORD pid, uint8_t *out, int cap) {
    HANDLE proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!proc) return false;
    WCHAR *wbuf = query_image_name_alloc(proc);
    CloseHandle(proc);
    if (!wbuf) return false;
    bool ok = utf8(wbuf, out, cap) && out[0] != 0;
    free(wbuf);
    return ok;
}

static const char *path_basename(const char *path) {
    const char *slash = strrchr(path, '\\');
    const char *fslash = strrchr(path, '/');
    const char *sep = slash && (!fslash || slash > fslash) ? slash : fslash;
    return sep ? sep + 1 : path;
}

static int ascii_lower_byte(int c) {
    return (c >= 'A' && c <= 'Z') ? c + 32 : c;
}

static int ascii_icmp(const char *a, const char *b) {
    for (;;) {
        int ca = ascii_lower_byte((unsigned char)*a++);
        int cb = ascii_lower_byte((unsigned char)*b++);
        if (ca != cb) return ca - cb;
        if (!ca) return 0;
    }
}

static void stem_copy(const char *binary, char *dst, size_t cap) {
    size_t len = strlen(binary);
    if (len > 4 && ascii_icmp(binary + len - 4, ".exe") == 0) len -= 4;
    copy_utf8_trunc(dst, cap, binary, len);
}

static bool is_wspace_ascii(WCHAR c) {
    return c == L' ' || c == L'\t' || c == L'\r' || c == L'\n' || c == L'\v' || c == L'\f';
}

static bool clean_display_name(LPCWSTR raw, char *dst, size_t cap) {
    if (!raw || !cap) return false;
    size_t total = 0;
    while (total < MAX_TEXT && raw[total] != 0) ++total;
    if (total >= MAX_TEXT) return false;
    size_t start = 0, end = total;
    while (start < end && is_wspace_ascii(raw[start])) ++start;
    while (end > start && is_wspace_ascii(raw[end - 1])) --end;
    if (start == end || raw[start] == L'@') return false;
    for (size_t i = start; i < end; ++i) {
        WCHAR c = raw[i];
        /* Reject C0, DEL and Unicode C1 controls (U+0080..=U+009F). */
        if (c < 0x20 || (c >= 0x7f && c <= 0x9f)) return false;
    }
    int wlen = (int)(end - start);
    int need = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, raw + start, wlen, NULL, 0, NULL, NULL);
    if (need <= 0) return false;
    if ((size_t)need < cap) {
        if (!WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, raw + start, wlen, dst, need, NULL, NULL))
            return false;
        dst[need] = '\0';
        return true;
    }
    char *tmp = malloc((size_t)need + 1);
    if (!tmp) return false;
    bool ok = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, raw + start, wlen, tmp, need, NULL, NULL) > 0;
    if (ok) {
        tmp[need] = '\0';
        copy_utf8_trunc(dst, cap, tmp, (size_t)need);
    }
    free(tmp);
    return ok && dst[0] != '\0';
}

typedef struct {
    uint32_t pid, playing;
    bool named;
    char path[2044];
    char name[512];
    char binary[768];
} AppEntry;

static int cmp_app(const void *pa, const void *pb) {
    const AppEntry *a = pa, *b = pb;
    if (a->playing != b->playing) return a->playing ? -1 : 1;
    int c = ascii_icmp(a->name, b->name);
    if (c) return c;
    c = ascii_icmp(a->path, b->path);
    if (c) return c;
    return a->pid < b->pid ? -1 : (a->pid > b->pid ? 1 : 0);
}

static void merge_app(AppEntry **list, size_t *count, size_t *cap,
                      uint32_t pid, const char *path, const char *disp, bool playing) {
    for (size_t i = 0; i < *count; ++i) {
        AppEntry *e = &(*list)[i];
        if (e->pid == pid && strcmp(e->path, path) == 0) {
            e->playing |= playing ? 1u : 0u;
            if (!e->named && disp && disp[0]) {
                copy_utf8_trunc(e->name, sizeof(e->name), disp, strlen(disp));
                e->named = true;
            }
            return;
        }
    }
    if (*count >= MAX_LIST) return;
    if (*count == *cap) {
        size_t ncap = *cap ? *cap * 2 : 32;
        if (ncap > MAX_LIST) ncap = MAX_LIST;
        AppEntry *next = realloc(*list, ncap * sizeof *next);
        if (!next) return;
        *list = next;
        *cap = ncap;
    }
    AppEntry *e = &(*list)[(*count)++];
    memset(e, 0, sizeof *e);
    e->pid = pid;
    e->playing = playing ? 1u : 0u;
    copy_utf8_trunc(e->path, sizeof(e->path), path, strlen(path));
    const char *bin = path_basename(e->path);
    copy_utf8_trunc(e->binary, sizeof(e->binary), bin, strlen(bin));
    if (disp && disp[0]) {
        copy_utf8_trunc(e->name, sizeof(e->name), disp, strlen(disp));
        e->named = true;
    } else {
        stem_copy(e->binary, e->name, sizeof e->name);
    }
}

static void collect_device_apps(IMMDevice *device, DWORD own_pid, size_t *budget,
                                AppEntry **apps, size_t *app_count, size_t *app_cap) {
    IAudioSessionManager2 *mgr = NULL;
    IAudioSessionEnumerator *senum = NULL;
    if (FAILED(IMMDevice_Activate(device, &session_manager2_iid, CLSCTX_ALL, NULL, (void **)&mgr)) || !mgr) return;
    if (FAILED(IAudioSessionManager2_GetSessionEnumerator(mgr, &senum)) || !senum) goto done;
    int scount = 0;
    if (FAILED(IAudioSessionEnumerator_GetCount(senum, &scount)) || scount <= 0) goto done;
    for (int i = 0; i < scount && *budget > 0; ++i) {
        --(*budget);
        IAudioSessionControl *ctrl = NULL;
        IAudioSessionControl2 *ctrl2 = NULL;
        if (FAILED(IAudioSessionEnumerator_GetSession(senum, i, &ctrl)) || !ctrl) continue;
        AudioSessionState state = AudioSessionStateInactive;
        if (FAILED(IAudioSessionControl_GetState(ctrl, &state)) || state == AudioSessionStateExpired) {
            IAudioSessionControl_Release(ctrl);
            continue;
        }
        if (SUCCEEDED(IAudioSessionControl_QueryInterface(ctrl, &session_control2_iid, (void **)&ctrl2)) && ctrl2) {
            if (IAudioSessionControl2_IsSystemSoundsSession(ctrl2) != S_OK) {
                DWORD pid = 0;
                if (SUCCEEDED(IAudioSessionControl2_GetProcessId(ctrl2, &pid)) && pid != 0 && pid != own_pid) {
                    uint8_t path[2044];
                    if (process_path_utf8(pid, path, sizeof path)) {
                        LPWSTR wdisp = NULL;
                        char disp[512] = {0};
                        if (SUCCEEDED(IAudioSessionControl_GetDisplayName(ctrl, &wdisp)) && wdisp) {
                            clean_display_name(wdisp, disp, sizeof disp);
                            CoTaskMemFree(wdisp);
                        }
                        merge_app(apps, app_count, app_cap, pid, (const char *)path,
                                  disp[0] ? disp : NULL, state == AudioSessionStateActive);
                    }
                }
            }
            IAudioSessionControl2_Release(ctrl2);
        }
        IAudioSessionControl_Release(ctrl);
    }
done:
    if (senum) IAudioSessionEnumerator_Release(senum);
    if (mgr) IAudioSessionManager2_Release(mgr);
}

static bool describe(IMMDevice *device, LPCWSTR preferred, bool input, Row *r) {
    LPWSTR id = NULL;
    IAudioClient *client = NULL;
    WAVEFORMATEX *format = NULL;
    bool ok = false;
    if (FAILED(IMMDevice_GetId(device, &id)) || !utf8(id, r->uid, sizeof r->uid)) goto done;
    if (FAILED(IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&client)) ||
        FAILED(IAudioClient_GetMixFormat(client, &format))) goto done;
    r->preferred = preferred && !wcscmp(id, preferred);
    r->input = input;
    r->channels = format->nChannels;
    r->rate = format->nSamplesPerSec;
    IPropertyStore *props;
    if (SUCCEEDED(IMMDevice_OpenPropertyStore(device, STGM_READ, &props))) {
        PROPVARIANT v = {0};
        if (SUCCEEDED(IPropertyStore_GetValue(props, &PKEY_Device_FriendlyName, &v)) && v.vt == VT_LPWSTR)
            utf8(v.pwszVal, r->name, sizeof r->name);
        PropVariantClear(&v);
        IPropertyStore_Release(props);
    }
    if (!r->name[0]) {
        copy_utf8_trunc((char *)r->name, sizeof(r->name), (const char *)r->uid, strlen((const char *)r->uid));
    }
    ok = r->rate && r->channels;
done:
    if (client) IAudioClient_Release(client);
    CoTaskMemFree(format);
    CoTaskMemFree(id);
    return ok;
}

int32_t blood_wasapi_list(Row *rows, size_t cap) {
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(co) && co != RPC_E_CHANGED_MODE) return DEVICE;
    IMMDeviceEnumerator *e = NULL;
    HRESULT hr = enumerator(&e);
    int32_t n = 0;
    AppEntry *apps = NULL;
    size_t app_count = 0, app_cap = 0, budget = MAX_LIST;
    DWORD own_pid = GetCurrentProcessId();
    for (int input = 0; SUCCEEDED(hr) && input <= 1; ++input) {
        EDataFlow flow = input ? eCapture : eRender;
        IMMDeviceCollection *devices = NULL;
        hr = IMMDeviceEnumerator_EnumAudioEndpoints(e, flow, DEVICE_STATE_ACTIVE, &devices);
        if (FAILED(hr)) break;
        IMMDevice *def = NULL;
        LPWSTR id = NULL;
        if (SUCCEEDED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(e, flow, eConsole, &def))) {
            IMMDevice_GetId(def, &id);
            IMMDevice_Release(def);
        }
        UINT count = 0;
        hr = IMMDeviceCollection_GetCount(devices, &count);
        for (UINT j = 0; j < count && n < 65537; ++j) {
            IMMDevice *d = NULL;
            if (FAILED(IMMDeviceCollection_Item(devices, j, &d))) continue;
            if (!input && j < MAX_LIST && budget > 0) {
                collect_device_apps(d, own_pid, &budget, &apps, &app_count, &app_cap);
            }
            Row r = {0};
            if (describe(d, id, input != 0, &r)) {
                if ((size_t)n < cap) rows[n] = r;
                ++n;
            }
            IMMDevice_Release(d);
        }
        CoTaskMemFree(id);
        IMMDeviceCollection_Release(devices);
    }
    if (app_count > 1) qsort(apps, app_count, sizeof *apps, cmp_app);
    for (size_t i = 0; i < app_count && n < 65537; ++i) {
        if ((size_t)n < cap) {
            Row r = {0};
            r.input = 1;
            r.channels = 2;
            r.rate = 48000;
            r.pid = apps[i].pid;
            r.playing = apps[i].playing;
            memcpy(r.uid, "app:", 4);
            size_t plen = strnlen(apps[i].path, sizeof(r.uid) - 5);
            memcpy(r.uid + 4, apps[i].path, plen);
            r.uid[4 + plen] = 0;
            size_t nlen = strnlen(apps[i].name, sizeof(r.name) - 1);
            memcpy(r.name, apps[i].name, nlen);
            r.name[nlen] = 0;
            size_t blen = strnlen(apps[i].binary, sizeof(r.binary) - 1);
            memcpy(r.binary, apps[i].binary, blen);
            r.binary[blen] = 0;
            rows[n] = r;
        }
        ++n;
    }
    free(apps);
    if (e) IMMDeviceEnumerator_Release(e);
    if (SUCCEEDED(co)) CoUninitialize();
    return FAILED(hr) && !unavailable(hr) ? DEVICE : n;
}

typedef HANDLE (WINAPI *Boost)(LPCWSTR, LPDWORD);
typedef BOOL (WINAPI *Revert)(HANDLE);
static Boost boost;
static Revert revert;
static INIT_ONCE avrt_once = INIT_ONCE_STATIC_INIT;
static DWORD avrt_slot = FLS_OUT_OF_INDEXES;

static VOID CALLBACK leave(PVOID handle) {
    if (handle && revert) revert(handle);
}

static BOOL CALLBACK init_avrt(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    HMODULE lib = LoadLibraryExW(L"avrt.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (lib) {
        boost = (Boost)GetProcAddress(lib, "AvSetMmThreadCharacteristicsW");
        revert = (Revert)GetProcAddress(lib, "AvRevertMmThreadCharacteristics");
        if (boost && revert) avrt_slot = FlsAlloc(leave);
    }
    return TRUE;
}

bool blood_wasapi_realtime(uint32_t period, uint32_t computation, uint32_t constraint) {
    if (!computation || computation > constraint || constraint > period) return false;
    InitOnceExecuteOnce(&avrt_once, init_avrt, NULL, NULL);
    if (avrt_slot == FLS_OUT_OF_INDEXES) return false;
    if (FlsGetValue(avrt_slot)) return true;
    DWORD index = 0;
    HANDLE h = boost(L"Pro Audio", &index);
    if (!h) return false;
    if (FlsSetValue(avrt_slot, h)) return true;
    leave(h);
    return false;
}

void blood_wasapi_revert(void) {
    InitOnceExecuteOnce(&avrt_once, init_avrt, NULL, NULL);
    if (avrt_slot == FLS_OUT_OF_INDEXES) return;
    HANDLE h = FlsGetValue(avrt_slot);
    if (h && FlsSetValue(avrt_slot, NULL)) leave(h);
}

static uint64_t ticks(uint64_t count, uint64_t hz) {
    return count / hz * TICKS + count % hz * TICKS / hz;
}

uint64_t blood_wasapi_now(void) {
    LARGE_INTEGER count, hz;
    if (!QueryPerformanceFrequency(&hz) || !QueryPerformanceCounter(&count)) return 0;
    return ticks((uint64_t)count.QuadPart, (uint64_t)hz.QuadPart);
}

bool blood_wasapi_wait(uint64_t deadline) {
    HANDLE timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                           TIMER_MODIFY_STATE | SYNCHRONIZE);
    if (!timer) timer = CreateWaitableTimerW(NULL, FALSE, NULL);
    if (!timer) return false;
    bool ok = true;
    for (;;) {
        uint64_t now = blood_wasapi_now();
        if (!now) { ok = false; break; }
        if (now >= deadline) break;
        uint64_t d = deadline - now;
        LARGE_INTEGER due;
        due.QuadPart = -(LONGLONG)(d / TICKS * HNS + (d % TICKS * HNS + TICKS - 1) / TICKS);
        if (!SetWaitableTimer(timer, &due, 0, NULL, NULL, FALSE) ||
            WaitForSingleObject(timer, INFINITE) != WAIT_OBJECT_0) { ok = false; break; }
    }
    CloseHandle(timer);
    return ok;
}

static bool process_loopback_version(uint32_t *out_major, uint32_t *out_build) {
    if (out_major) *out_major = 0;
    if (out_build) *out_build = 0;
    typedef LONG (WINAPI *RtlGetVersionFn)(PRTL_OSVERSIONINFOW);
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    if (!ntdll) return false;
    RtlGetVersionFn fn = (RtlGetVersionFn)GetProcAddress(ntdll, "RtlGetVersion");
    if (!fn) return false;
    RTL_OSVERSIONINFOW vi = {0};
    vi.dwOSVersionInfoSize = sizeof vi;
    if (fn(&vi) != 0) return false;
    if (out_major) *out_major = (uint32_t)vi.dwMajorVersion;
    if (out_build) *out_build = (uint32_t)vi.dwBuildNumber;
    return vi.dwMajorVersion > 10 || (vi.dwMajorVersion == 10 && vi.dwBuildNumber >= 19041);
}

static bool process_loopback_supported(void) {
    return process_loopback_version(NULL, NULL);
}

static uint64_t ft_to_u64(FILETIME ft) {
    return ((uint64_t)ft.dwHighDateTime << 32) | (uint64_t)ft.dwLowDateTime;
}

static uint64_t query_creation_time(DWORD pid, void *ctx) {
    (void)ctx;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!h) return 0;
    FILETIME created = {0}, exited = {0}, kernel = {0}, user = {0};
    bool ok = GetProcessTimes(h, &created, &exited, &kernel, &user) != 0;
    CloseHandle(h);
    return ok ? ft_to_u64(created) : 0;
}

typedef struct { DWORD pid, parent; } ProcEdge;
typedef struct { DWORD pid; HANDLE handle; } ProcMatch;

/* Keep matches that have no proven matching ancestor. Every traversed edge
 * must prove both endpoints existed before `taken` and parent < child creation
 * time, so recycled PIDs never merge unrelated trees. */
static size_t compute_lineage_roots(const ProcEdge *edges, size_t n_edges,
                                    const DWORD *matches, size_t n_matches,
                                    uint64_t taken,
                                    uint64_t (*created_fn)(DWORD, void *), void *ctx,
                                    DWORD *out_roots, size_t cap) {
    size_t out_n = 0;
    for (size_t i = 0; i < n_matches; ++i) {
        DWORD pid = matches[i];
        DWORD cur = pid;
        uint64_t cur_time = created_fn(pid, ctx);
        bool is_root = true;
        if (cur_time != 0 && cur_time < taken) {
            for (size_t step = 0; step < n_edges; ++step) {
                DWORD parent = 0;
                bool found = false;
                for (size_t j = 0; j < n_edges; ++j) {
                    if (edges[j].pid == cur) { parent = edges[j].parent; found = true; break; }
                }
                if (!found || parent == 0 || parent == cur || parent == pid) break;
                uint64_t ptime = created_fn(parent, ctx);
                if (ptime == 0 || ptime >= taken || ptime >= cur_time) break;
                bool in_matches = false;
                for (size_t m = 0; m < n_matches; ++m) {
                    if (matches[m] == parent) { in_matches = true; break; }
                }
                if (in_matches) { is_root = false; break; }
                cur = parent;
                cur_time = ptime;
            }
        }
        if (is_root && out_n < cap) out_roots[out_n++] = pid;
    }
    return out_n;
}

static bool wcs_eq_ordinal_icase(const WCHAR *a, const WCHAR *b) {
    return CompareStringOrdinal(a, -1, b, -1, TRUE) == CSTR_EQUAL;
}

static bool is_unc_path(const WCHAR *p) {
    if (!p || (p[0] != L'\\' && p[0] != L'/') || (p[1] != L'\\' && p[1] != L'/')) return false;
    if (p[2] == L'?' && (p[3] == L'\\' || p[3] == L'/')) {
        return (p[4] == L'U' || p[4] == L'u') &&
               (p[5] == L'N' || p[5] == L'n') &&
               (p[6] == L'C' || p[6] == L'c') &&
               (p[7] == L'\\' || p[7] == L'/');
    }
    return true;
}

/* Verify that a direct exclude:<pid> target is either this process or a
 * pinned, creation-time-proven ancestor of this process (N3). */
static int verify_exclude_pid(DWORD pid, HANDLE *out_proc) {
    *out_proc = NULL;
    if (!process_loopback_supported()) return UNSUPPORTED;
    DWORD own = GetCurrentProcessId();
    if (pid == own) return 0;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
    if (!h) return UNSUPPORTED;
    if (WaitForSingleObject(h, 0) != WAIT_TIMEOUT) { CloseHandle(h); return UNSUPPORTED; }
    FILETIME ft_now = {0};
    GetSystemTimePreciseAsFileTime(&ft_now);
    uint64_t taken = ft_to_u64(ft_now);
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snap == INVALID_HANDLE_VALUE) { CloseHandle(h); return UNSUPPORTED; }
    ProcEdge *edges = calloc(MAX_LIST, sizeof *edges);
    if (!edges) { CloseHandle(snap); CloseHandle(h); return CAPACITY; }
    size_t n_edges = 0;
    bool ok = true;
    PROCESSENTRY32W pe = {0};
    pe.dwSize = sizeof pe;
    BOOL has = Process32FirstW(snap, &pe);
    while (has) {
        if (n_edges >= MAX_LIST) { ok = false; break; }
        edges[n_edges++] = (ProcEdge){pe.th32ProcessID, pe.th32ParentProcessID};
        has = Process32NextW(snap, &pe);
    }
    if (ok && GetLastError() != ERROR_NO_MORE_FILES) ok = false;
    CloseHandle(snap);
    if (ok) {
        DWORD pair[2] = {pid, own};
        DWORD roots[2] = {0};
        size_t n_roots = compute_lineage_roots(edges, n_edges, pair, 2, taken,
                                               query_creation_time, NULL, roots, 2);
        ok = (n_roots == 1 && roots[0] == pid && WaitForSingleObject(h, 0) == WAIT_TIMEOUT);
    }
    free(edges);
    if (!ok) { CloseHandle(h); return UNSUPPORTED; }
    *out_proc = h;
    return 0;
}

static int resolve_tree_ex(const WCHAR *identity, bool exclude_mode, DWORD *out_pid,
                           HANDLE *out_proc, int *out_reason) {
    *out_pid = 0;
    *out_proc = NULL;
    int reason = EXCL_SNAPSHOT_ERR;
    if (!process_loopback_supported()) {
        if (out_reason) *out_reason = EXCL_UNSUPPORTED;
        return UNSUPPORTED;
    }
    const WCHAR *bs = wcsrchr(identity, L'\\');
    const WCHAR *fs = wcsrchr(identity, L'/');
    const WCHAR *sep = bs && (!fs || bs > fs) ? bs : fs;
    const WCHAR *binary = sep ? sep + 1 : identity;
    if (!binary[0]) {
        if (out_reason) *out_reason = EXCL_INVALID;
        return INVALID;
    }

    FILETIME ft_now = {0};
    GetSystemTimePreciseAsFileTime(&ft_now);
    uint64_t taken = ft_to_u64(ft_now);

    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snap == INVALID_HANDLE_VALUE) {
        if (out_reason) *out_reason = EXCL_SNAPSHOT_ERR;
        return exclude_mode ? UNSUPPORTED : DEVICE;
    }

    ProcEdge *edges = calloc(MAX_LIST, sizeof *edges);
    ProcMatch *matches = calloc(MAX_LIST, sizeof *matches);
    DWORD *match_pids = calloc(MAX_LIST, sizeof *match_pids);
    DWORD *roots = calloc(MAX_LIST, sizeof *roots);
    if (!edges || !matches || !match_pids || !roots) {
        CloseHandle(snap);
        free(edges); free(matches); free(match_pids); free(roots);
        if (out_reason) *out_reason = EXCL_SNAPSHOT_ERR;
        return CAPACITY;
    }

    size_t n_edges = 0, n_matches = 0;
    bool denied = false;
    int rc = 0;
    PROCESSENTRY32W pe = {0};
    pe.dwSize = sizeof pe;
    BOOL has = Process32FirstW(snap, &pe);
    while (has) {
        if (n_edges >= MAX_LIST) { rc = exclude_mode ? UNSUPPORTED : CAPACITY; break; }
        edges[n_edges++] = (ProcEdge){pe.th32ProcessID, pe.th32ParentProcessID};
        if (wcs_eq_ordinal_icase(pe.szExeFile, binary)) {
            HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pe.th32ProcessID);
            if (!h) {
                DWORD err = GetLastError();
                if (err == ERROR_ACCESS_DENIED) denied = true;
                else if (exclude_mode) { rc = UNSUPPORTED; break; }
            } else if (WaitForSingleObject(h, 0) != WAIT_TIMEOUT) {
                CloseHandle(h);
            } else {
                WCHAR *actual = query_image_name_alloc(h);
                if (!actual) {
                    CloseHandle(h);
                    if (exclude_mode) { rc = UNSUPPORTED; break; }
                } else {
                    bool same = wcs_eq_ordinal_icase(actual, identity);
                    free(actual);
                    if (same && WaitForSingleObject(h, 0) == WAIT_TIMEOUT) {
                        if (n_matches >= MAX_LIST - 1) { CloseHandle(h); rc = exclude_mode ? UNSUPPORTED : CAPACITY; break; }
                        matches[n_matches++] = (ProcMatch){pe.th32ProcessID, h};
                    } else {
                        CloseHandle(h);
                    }
                }
            }
        }
        has = Process32NextW(snap, &pe);
    }
    if (!rc && GetLastError() != ERROR_NO_MORE_FILES) rc = exclude_mode ? UNSUPPORTED : DEVICE;
    CloseHandle(snap);

    if (!rc && exclude_mode && denied) { rc = UNSUPPORTED; reason = EXCL_DENIED; }
    if (!rc && n_matches == 0) {
        if (exclude_mode || denied) {
            rc = UNSUPPORTED;
            reason = denied ? EXCL_DENIED : EXCL_NOT_RUNNING;
        } else if (is_unc_path(identity)) {
            /* Avoid blocking the engine thread on an unreachable SMB share. */
            rc = DEVICE;
        } else {
            DWORD attr = GetFileAttributesW(identity);
            rc = (attr != INVALID_FILE_ATTRIBUTES && !(attr & FILE_ATTRIBUTE_DIRECTORY)) ? DEVICE : INVALID;
        }
    }
    if (!rc && exclude_mode) {
        DWORD own = GetCurrentProcessId();
        bool has_own = false;
        for (size_t i = 0; i < n_matches; ++i) {
            if (matches[i].pid == own) { has_own = true; break; }
        }
        if (!has_own) matches[n_matches++] = (ProcMatch){own, NULL};
    }
    if (!rc) {
        for (size_t i = 0; i < n_matches; ++i) match_pids[i] = matches[i].pid;
        size_t n_roots = compute_lineage_roots(edges, n_edges, match_pids, n_matches,
                                               taken, query_creation_time, NULL, roots, MAX_LIST);
        if (n_roots == 1) {
            *out_pid = roots[0];
            reason = EXCL_OK;
            for (size_t i = 0; i < n_matches; ++i) {
                if (matches[i].pid == roots[0] && !*out_proc) {
                    *out_proc = matches[i].handle;
                    matches[i].handle = NULL;
                }
            }
        } else {
            rc = exclude_mode ? UNSUPPORTED : INVALID;
            reason = EXCL_MULTI_TREE;
        }
    }
    for (size_t i = 0; i < n_matches; ++i) {
        if (matches[i].handle) CloseHandle(matches[i].handle);
    }
    free(edges); free(matches); free(match_pids); free(roots);
    if (out_reason) *out_reason = reason;
    return rc;
}

static int resolve_tree(const WCHAR *identity, bool exclude_mode, DWORD *out_pid, HANDLE *out_proc) {
    return resolve_tree_ex(identity, exclude_mode, out_pid, out_proc, NULL);
}

/* Read-only process-tree preflight for a single system_audio.exclude[0] target.
 * Performs no COM, no audio stream open, and no filesystem/UNC lookup.
 * Empty path (len == 0) checks OS process-loopback support only. */
int32_t blood_wasapi_check_exclude(const uint8_t *path, size_t len,
                                   uint32_t *out_pid, uint32_t *out_major, uint32_t *out_build) {
    if (out_pid) *out_pid = 0;
    uint32_t major = 0, build = 0;
    bool ok = process_loopback_version(&major, &build);
    if (out_major) *out_major = major;
    if (out_build) *out_build = build;
    if (!ok) return EXCL_UNSUPPORTED;
    if (len == 0) {
        if (out_pid) *out_pid = (uint32_t)GetCurrentProcessId();
        return EXCL_OK;
    }
    if (!path || len > MAX_TEXT || memchr(path, 0, len)) return EXCL_INVALID;
    int wlen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)path, (int)len, NULL, 0);
    if (wlen <= 0 || wlen >= MAX_TEXT) return EXCL_INVALID;
    WCHAR *wpath = malloc(((size_t)wlen + 1) * sizeof(WCHAR));
    if (!wpath) return EXCL_SNAPSHOT_ERR;
    if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)path, (int)len, wpath, wlen)) {
        free(wpath);
        return EXCL_INVALID;
    }
    wpath[wlen] = 0;
    DWORD pid = 0;
    HANDLE proc = NULL;
    int reason = EXCL_SNAPSHOT_ERR;
    (void)resolve_tree_ex(wpath, true, &pid, &proc, &reason);
    if (proc) CloseHandle(proc);
    free(wpath);
    if (reason == EXCL_OK && out_pid) *out_pid = (uint32_t)pid;
    return (int32_t)reason;
}

/* Heap-owned completion, including activation data. The call can time out
 * before the OS completes it. No callback references the opening stack. */
typedef struct {
    IActivateAudioInterfaceCompletionHandler handler;
    LONG refs;
    HANDLE done;
    HRESULT result;
    IAudioClient *client;
    AUDIOCLIENT_ACTIVATION_PARAMS params;
    PROPVARIANT prop;
} Activation;
typedef IActivateAudioInterfaceCompletionHandler Completion;

static ULONG STDMETHODCALLTYPE add_ref(Completion *cb) {
    return (ULONG)InterlockedIncrement(&((Activation *)cb)->refs);
}
static ULONG STDMETHODCALLTYPE drop_ref(Completion *cb) {
    Activation *a = (Activation *)cb;
    LONG refs = InterlockedDecrement(&a->refs);
    if (!refs) {
        if (a->client) IAudioClient_Release(a->client);
        if (a->done) CloseHandle(a->done);
        free(a);
    }
    return (ULONG)refs;
}
static HRESULT STDMETHODCALLTYPE query(Completion *cb, REFIID iid, void **out) {
    if (!out) return E_POINTER;
    *out = NULL;
    if (!IsEqualIID(iid, &IID_IUnknown) && !IsEqualIID(iid, &IID_IAgileObject) &&
        !IsEqualIID(iid, &completion_iid)) return E_NOINTERFACE;
    *out = cb;
    add_ref(cb);
    return S_OK;
}
static HRESULT STDMETHODCALLTYPE activated(Completion *cb, IActivateAudioInterfaceAsyncOperation *operation) {
    Activation *a = (Activation *)cb;
    IUnknown *obj = NULL;
    HRESULT result = E_FAIL;
    HRESULT hr = IActivateAudioInterfaceAsyncOperation_GetActivateResult(operation, &result, &obj);
    if (SUCCEEDED(hr)) hr = result;
    if (SUCCEEDED(hr)) hr = obj ? IUnknown_QueryInterface(obj, &client_iid, (void **)&a->client) : E_FAIL;
    if (obj) IUnknown_Release(obj);
    a->result = hr;
    SetEvent(a->done);
    return S_OK;
}
static IActivateAudioInterfaceCompletionHandlerVtbl completion_vtable = {query, add_ref, drop_ref, activated};

static HRESULT process_client(DWORD pid, bool exclude, IAudioClient **out) {
    if (!process_loopback_supported()) return E_NOTIMPL;
    HMODULE lib = LoadLibraryExW(L"mmdevapi.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!lib) return E_NOTIMPL;
    typedef HRESULT (WINAPI *Activate)(LPCWSTR, REFIID, PROPVARIANT *, Completion *,
                                       IActivateAudioInterfaceAsyncOperation **);
    Activate activate = (Activate)GetProcAddress(lib, "ActivateAudioInterfaceAsync");
    HRESULT hr = E_NOTIMPL;
    if (activate) {
        Activation *a = calloc(1, sizeof *a);
        if (!a) { FreeLibrary(lib); return E_OUTOFMEMORY; }
        a->handler.lpVtbl = &completion_vtable;
        a->refs = 1;
        a->done = CreateEventW(NULL, FALSE, FALSE, NULL);
        a->params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        a->params.ProcessLoopbackParams.TargetProcessId = pid;
        a->params.ProcessLoopbackParams.ProcessLoopbackMode = exclude ?
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE : PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
        a->prop.vt = VT_BLOB;
        a->prop.blob.cbSize = sizeof a->params;
        a->prop.blob.pBlobData = (BYTE *)&a->params;
        IActivateAudioInterfaceAsyncOperation *op = NULL;
        hr = a->done ? activate(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &client_iid, &a->prop,
                                &a->handler, &op) : E_OUTOFMEMORY;
        if (SUCCEEDED(hr)) {
            hr = WaitForSingleObject(a->done, 5000) == WAIT_OBJECT_0 ? a->result : E_NOTIMPL;
            if (SUCCEEDED(hr)) { *out = a->client; a->client = NULL; }
        }
        if (op) IActivateAudioInterfaceAsyncOperation_Release(op);
        drop_ref(&a->handler);
    }
    FreeLibrary(lib);
    return hr;
}

HRESULT wasapi_process_client(DWORD pid, bool exclude, IAudioClient **out) {
    return process_client(pid, exclude, out);
}
int wasapi_verify_exclude_pid(DWORD pid, HANDLE *out_proc) {
    return verify_exclude_pid(pid, out_proc);
}
bool wasapi_unavailable(HRESULT hr) {
    return unavailable(hr);
}
WCHAR *wasapi_self_exe_alloc(void) {
    return query_image_name_alloc(GetCurrentProcess());
}
WCHAR *wasapi_process_image_alloc(DWORD pid) {
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!h) return NULL;
    WCHAR *out = query_image_name_alloc(h);
    CloseHandle(h);
    return out;
}
uint64_t wasapi_query_creation_time(DWORD pid) {
    return query_creation_time(pid, NULL);
}
uint64_t wasapi_ticks(uint64_t count, uint64_t hz) {
    return ticks(count, hz);
}

typedef struct { float pcm[2 * Q]; int64_t pts; } Block;
typedef struct {
    _Alignas(64) _Atomic unsigned write;
    _Alignas(64) _Atomic unsigned read;
    unsigned cap; /* power of two, fixed before IAudioClient_Start */
    Block *slots;
} Ring;

static unsigned ring_cap_for_rate(unsigned rate) {
    if (rate > 384000) return 1024;
    if (rate > 192000) return 512;
    if (rate > 96000) return 256;
    return 64;
}

static bool push(Ring *r, const Block *b) {
    unsigned w = atomic_load_explicit(&r->write, memory_order_relaxed);
    if (w - atomic_load_explicit(&r->read, memory_order_acquire) >= r->cap) return false;
    r->slots[w & (r->cap - 1)] = *b;
    atomic_store_explicit(&r->write, w + 1, memory_order_release);
    return true;
}

static bool pop(Ring *r, Block *b) {
    unsigned i = atomic_load_explicit(&r->read, memory_order_relaxed);
    if (i == atomic_load_explicit(&r->write, memory_order_acquire)) return false;
    *b = r->slots[i & (r->cap - 1)];
    atomic_store_explicit(&r->read, i + 1, memory_order_release);
    return true;
}

#include "packet_clock.h"

enum {
    MODE_OUTPUT = 0, MODE_INPUT = 1, MODE_LOOPBACK = 2,
    MODE_INCLUDE_PID = 3, MODE_EXCLUDE_PID = 4,
    MODE_INCLUDE_APP = 5, MODE_EXCLUDE_APP = 6
};
typedef struct {
    Ring ring;
    Block partial;
    unsigned offset;
    _Atomic uint64_t xruns, frames;
    _Atomic int error;
    WCHAR *uid;
    unsigned mode, first, second, channels, rate, size;
    bool stereo;
    DWORD pid;
    HANDLE thread, stop, ready, event, target_proc;
    IAudioClient *client;
    IAudioCaptureClient *capture;
    IAudioRenderClient *render;
    IAudioClock *clock;
    WpcClock pkt_clock;
} Stream;

static float clamp(float x) {
    return x >= -1 && x <= 1 ? x : x > 1 ? 1 : x < -1 ? -1 : 0;
}

static void capture_pcm(Stream *s, const float *src, unsigned n, uint64_t pts) {
    for (unsigned i = 0; i < n; ++i) {
        unsigned j = s->offset;
        if (!j) s->partial.pts = (int64_t)(pts + ticks(i, s->rate));
        size_t base = (size_t)i * s->channels;
        float left = src ? clamp(src[base + s->first]) : 0;
        s->partial.pcm[j] = left;
        s->partial.pcm[Q + j] = s->stereo ? (src ? clamp(src[base + s->second]) : 0) : left;
        if (++s->offset == Q) {
            if (!push(&s->ring, &s->partial)) atomic_fetch_add(&s->xruns, 1);
            s->offset = 0;
        }
    }
    atomic_fetch_add(&s->frames, n);
}

static void render_pcm(Stream *s, float *dst, unsigned n) {
    memset(dst, 0, (size_t)n * s->channels * sizeof(float));
    for (unsigned i = 0; i < n; ++i) {
        if (!s->offset && !pop(&s->ring, &s->partial)) {
            atomic_fetch_add(&s->xruns, 1);
            break;
        }
        size_t base = (size_t)i * s->channels;
        if (s->stereo) {
            dst[base + s->first] = s->partial.pcm[s->offset];
            dst[base + s->second] = s->partial.pcm[Q + s->offset];
        } else if (s->channels == 1) {
            dst[base + s->first] = 0.5f * (s->partial.pcm[s->offset] + s->partial.pcm[Q + s->offset]);
        } else {
            dst[base + s->first] = s->partial.pcm[s->offset];
        }
        s->offset = (s->offset + 1) % Q;
    }
    atomic_fetch_add(&s->frames, n);
}

static void flush_partial(Stream *s) {
    if (!s->offset) return;
    for (unsigned j = s->offset; j < Q; ++j) {
        s->partial.pcm[j] = 0.0f;
        s->partial.pcm[Q + j] = 0.0f;
    }
    if (!push(&s->ring, &s->partial)) atomic_fetch_add(&s->xruns, 1);
    s->offset = 0;
}

static bool partial_fits_before(const Stream *s, uint64_t next_pts) {
    if (!s->offset || s->partial.pts < 0) return false;
    uint64_t span = ticks(Q, s->rate);
    uint64_t start = (uint64_t)s->partial.pts;
    return start <= UINT64_MAX - span && start + span <= next_pts;
}

static uint64_t arrival_pts(Stream *s, UINT32 n) {
    /* Both clock APIs report QPC in 100 ns units. A virtual endpoint may have
     * no audio clock or report wrapped values near 2^64; validate before use. */
    UINT64 pos = 0, when = 0;
    int64_t when_ticks = 0;
    uint64_t now = (s->clock &&
                    SUCCEEDED(IAudioClock_GetPosition(s->clock, &pos, &when)) &&
                    wpc_qpc_to_ticks(when, &when_ticks))
        ? (uint64_t)when_ticks
        : blood_wasapi_now();
    /* Back-date by all unread frames in the capture buffer so a multi-packet
     * wakeup burst spaces backward from now instead of colliding at now - n. */
    UINT32 queued = n;
    if (!s->client || FAILED(IAudioClient_GetCurrentPadding(s->client, &queued)) || queued < n) {
        queued = n;
    }
    uint64_t span = ticks(queued, s->rate);
    return now > span ? now - span : 0;
}

static HRESULT read_events(Stream *s) {
    for (;;) {
        UINT32 n;
        HRESULT hr = IAudioCaptureClient_GetNextPacketSize(s->capture, &n);
        if (FAILED(hr) || !n) return hr;
        BYTE *data = NULL;
        DWORD flags;
        UINT64 position = 0, qpc = 0;
        hr = IAudioCaptureClient_GetBuffer(s->capture, &data, &n, &flags, &position, &qpc);
        if (FAILED(hr) || hr == AUDCLNT_S_BUFFER_EMPTY) return hr;
        bool disc = (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) != 0;
        uint64_t pts = 0;
        bool emit = true;
        if (s->mode < MODE_INCLUDE_PID) {
            uint64_t gap = 0;
            bool reanchored = false;
            if (qpc && !(flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR) && !wpc_qpc_to_ticks(qpc, NULL)) {
                uint64_t approx_hns = 0;
                if (wpc_mul_div_u64(arrival_pts(s, n), WPC_HNS, WPC_TICKS, false, &approx_hns)) {
                    qpc = wpc_rebase_qpc(&s->pkt_clock, qpc, flags, approx_hns);
                }
            }
            WpcStatus st = wpc_step(&s->pkt_clock, n, position, qpc, flags, &pts, &gap, &reanchored);
            (void)reanchored;
            if (st == WPC_ERR) {
                IAudioCaptureClient_ReleaseBuffer(s->capture, n);
                return E_FAIL;
            }
            if (st == WPC_SKIP) {
                if (disc) atomic_fetch_add(&s->xruns, 1);
                emit = false;
            } else {
                if (st == WPC_FALLBACK) {
                    pts = arrival_pts(s, n);
                    gap = 0;
                }
                /* Never discard already-captured frames in s->partial on a
                 * re-anchor or sub-2-ms jitter (e.g. virtual drivers reporting
                 * position == 0). On a real discontinuity, zero-pad and flush
                 * s->partial only when it fits before the post-gap block. */
                bool real_gap = gap > (uint64_t)(s->rate / 500u);
                if (disc || real_gap) {
                    atomic_fetch_add(&s->xruns, 1);
                    if (s->offset > 0 &&
                        (gap >= (uint64_t)(Q - s->offset) || partial_fits_before(s, pts))) {
                        flush_partial(s);
                    }
                }
            }
        } else {
            if (disc) {
                s->offset = 0;
                atomic_fetch_add(&s->xruns, 1);
            }
            pts = (qpc && !(flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR))
                ? ticks(qpc, HNS)
                : arrival_pts(s, n);
        }
        if (emit) capture_pcm(s, (flags & AUDCLNT_BUFFERFLAGS_SILENT) ? NULL : (const float *)data, n, pts);
        hr = IAudioCaptureClient_ReleaseBuffer(s->capture, n);
        if (FAILED(hr) || WaitForSingleObject(s->stop, 0) == WAIT_OBJECT_0) return hr;
    }
}

static HRESULT write_event(Stream *s) {
    UINT32 padding;
    HRESULT hr = IAudioClient_GetCurrentPadding(s->client, &padding);
    if (FAILED(hr) || padding >= s->size) return hr;
    UINT32 n = s->size - padding;
    BYTE *data;
    hr = IAudioRenderClient_GetBuffer(s->render, n, &data);
    if (FAILED(hr)) return hr;
    render_pcm(s, (float *)data, n);
    return IAudioRenderClient_ReleaseBuffer(s->render, n, 0);
}

static HRESULT initialize(Stream *s, IMMDevice *device, WAVEFORMATEX *f, DWORD flags) {
    if (device && !(flags & AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM)) {
        IAudioClient3 *low = NULL;
        if (SUCCEEDED(IAudioClient_QueryInterface(s->client, &client3_iid, (void **)&low))) {
            UINT32 normal, fundamental, minimum, maximum;
            HRESULT hr = IAudioClient3_GetSharedModeEnginePeriod(low, f, &normal, &fundamental, &minimum, &maximum);
            if (SUCCEEDED(hr) && minimum) {
                hr = IAudioClient3_InitializeSharedAudioStream(low, flags, minimum, f, NULL);
                IAudioClient3_Release(low);
                if (SUCCEEDED(hr)) return hr;
                /* A failed Initialize can leave the instance unusable. */
                IAudioClient_Release(s->client);
                s->client = NULL;
                hr = IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&s->client);
                if (FAILED(hr)) return hr;
            } else IAudioClient3_Release(low);
        }
    }
    return IAudioClient_Initialize(s->client, AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, f, NULL);
}

static unsigned popcount32(uint32_t x) {
    unsigned c = 0;
    while (x) { x &= x - 1; ++c; }
    return c;
}

static void fill_float_ext(WAVEFORMATEXTENSIBLE *dst, WORD channels, DWORD rate, DWORD mask) {
    memset(dst, 0, sizeof *dst);
    dst->Format = (WAVEFORMATEX){WAVE_FORMAT_EXTENSIBLE, channels, rate,
        4u * channels * rate, (WORD)(4 * channels), 32, 22};
    dst->Samples.wValidBitsPerSample = 32;
    dst->dwChannelMask = popcount32(mask) == channels ? mask : 0;
    dst->SubFormat = float_format;
}

static int setup(Stream *s) {
    IMMDeviceEnumerator *e = NULL;
    IMMDevice *device = NULL;
    WAVEFORMATEX *mix = NULL;
    WAVEFORMATEXTENSIBLE converted = {0};
    WAVEFORMATEX *f = &converted.Format;
    DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    if (s->mode >= MODE_LOOPBACK) flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    int rc = DEVICE;
    if (s->mode >= MODE_INCLUDE_PID) {
        bool excl = s->mode == MODE_EXCLUDE_PID || s->mode == MODE_EXCLUDE_APP;
        if (s->mode >= MODE_INCLUDE_APP) {
            rc = resolve_tree(s->uid, excl, &s->pid, &s->target_proc);
            if (rc) return rc;
        } else if (excl) {
            rc = verify_exclude_pid(s->pid, &s->target_proc);
            if (rc) return rc;
        } else {
            s->target_proc = OpenProcess(SYNCHRONIZE, FALSE, s->pid);
        }
        rc = excl ? UNSUPPORTED : DEVICE;
        HRESULT hr = process_client(s->pid, excl, &s->client);
        if (FAILED(hr)) return unavailable(hr) ? (excl ? UNSUPPORTED : DEVICE) : UNSUPPORTED;
        /* Process loopback has no physical device mix format. */
        *f = (WAVEFORMATEX){WAVE_FORMAT_IEEE_FLOAT, 2, 48000, 384000, 8, 32, 0};
        flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        s->channels = f->nChannels;
        s->rate = f->nSamplesPerSec;
        if (s->first >= s->channels || (s->stereo && (s->second >= s->channels || s->second == s->first))) {
            rc = INVALID; goto done;
        }
        if (FAILED(initialize(s, NULL, f, flags))) { rc = UNSUPPORTED; goto done; }
    } else {
        if (FAILED(enumerator(&e))) goto done;
        EDataFlow direction = s->mode == MODE_INPUT ? eCapture : eRender;
        if (s->uid && *s->uid) {
            if (FAILED(IMMDeviceEnumerator_GetDevice(e, s->uid, &device))) goto done;
            IMMEndpoint *ep;
            EDataFlow flow;
            static const GUID endpoint_iid = {0x1be09788,0x6894,0x4089,{0x85,0x86,0x9a,0x2a,0x6c,0x26,0x5a,0xc5}};
            if (FAILED(IMMDevice_QueryInterface(device, &endpoint_iid, (void **)&ep))) goto done;
            HRESULT hr = IMMEndpoint_GetDataFlow(ep, &flow);
            IMMEndpoint_Release(ep);
            if (FAILED(hr) || flow != direction) goto done;
        } else if (FAILED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(e, direction, eConsole, &device))) goto done;
        if (FAILED(IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&s->client)) ||
            FAILED(IAudioClient_GetMixFormat(s->client, &mix))) goto done;
        if (!mix->nChannels || mix->nChannels > 64 || mix->nSamplesPerSec > 768000 || !mix->nSamplesPerSec) goto done;
        bool ext = mix->wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix->cbSize >= 22;
        bool is_float = mix->wBitsPerSample == 32 && mix->nBlockAlign == 4 * mix->nChannels &&
            (mix->wFormatTag == WAVE_FORMAT_IEEE_FLOAT ||
             (ext && IsEqualGUID(&((WAVEFORMATEXTENSIBLE *)mix)->SubFormat, &float_format)));
        DWORD mask = ext ? ((WAVEFORMATEXTENSIBLE *)mix)->dwChannelMask : (mix->nChannels == 1 ? 4u : (mix->nChannels == 2 ? 3u : 0u));
        s->channels = mix->nChannels;
        if (s->first >= s->channels || (s->stereo && (s->second >= s->channels || s->second == s->first))) {
            rc = INVALID; goto done;
        }
        HRESULT ihr = E_FAIL;
        if (mix->nSamplesPerSec == 48000 && is_float) {
            f = mix;
            s->rate = 48000;
            ihr = initialize(s, device, f, flags);
        } else {
            /* Request 48 kHz float32 with WASAPI's built-in resampler so any
             * endpoint rate (e.g. 16/24 kHz Bluetooth, 88.2/192/384 kHz DAC)
             * converts cleanly. Fall back to native float rate if refused. */
            fill_float_ext(&converted, mix->nChannels, 48000, mask);
            f = &converted.Format;
            s->rate = 48000;
            ihr = initialize(s, device, f, flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY);
            if (FAILED(ihr) && mix->nSamplesPerSec >= 8000 && mix->nSamplesPerSec <= 768000) {
                IAudioClient_Release(s->client);
                s->client = NULL;
                if (SUCCEEDED(IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&s->client))) {
                    s->rate = mix->nSamplesPerSec;
                    if (is_float) {
                        ihr = initialize(s, device, mix, flags);
                    } else {
                        fill_float_ext(&converted, mix->nChannels, mix->nSamplesPerSec, mask);
                        ihr = initialize(s, device, &converted.Format, flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM);
                    }
                }
            }
        }
        if (FAILED(ihr)) goto done;
    }
    if (FAILED(IAudioClient_SetEventHandle(s->client, s->event))) goto done;
    if (s->mode == MODE_OUTPUT) {
        if (FAILED(IAudioClient_GetBufferSize(s->client, &s->size)) ||
            FAILED(IAudioClient_GetService(s->client, &render_iid, (void **)&s->render))) goto done;
        BYTE *data;
        if (FAILED(IAudioRenderClient_GetBuffer(s->render, s->size, &data)) ||
            FAILED(IAudioRenderClient_ReleaseBuffer(s->render, s->size, AUDCLNT_BUFFERFLAGS_SILENT))) goto done;
    } else {
        if (FAILED(IAudioClient_GetService(s->client, &capture_iid, (void **)&s->capture))) goto done;
        if (s->mode < MODE_INCLUDE_PID) {
            UINT32 buf_frames = 0;
            if (FAILED(IAudioClient_GetBufferSize(s->client, &buf_frames))) buf_frames = 0;
            uint32_t native_rate = mix ? mix->nSamplesPerSec : s->rate;
            wpc_init(&s->pkt_clock, native_rate, s->rate, buf_frames, s->mode == MODE_INPUT);
        }
    }
    IAudioClient_GetService(s->client, &clock_iid, (void **)&s->clock);
    s->ring.cap = ring_cap_for_rate(s->rate);
    s->ring.slots = calloc(s->ring.cap, sizeof(Block));
    if (!s->ring.slots) { rc = CAPACITY; goto done; }
    rc = 0;
done:
    CoTaskMemFree(mix);
    if (device) IMMDevice_Release(device);
    if (e) IMMDeviceEnumerator_Release(e);
    return rc;
}

static void capture_pcm_units(Stream *s, const float *src, unsigned n, int64_t pts, uint64_t frame_units) {
    for (unsigned i = 0; i < n; ++i) {
        unsigned j = s->offset;
        if (!j) {
            pc_i128 off = pc_units_to_ticks((pc_i128)i * (pc_i128)frame_units);
            pc_i128 p = (pc_i128)pts + off;
            s->partial.pts = p > (pc_i128)INT64_MAX ? INT64_MAX : (p < (pc_i128)INT64_MIN ? INT64_MIN : (int64_t)p);
        }
        size_t base = (size_t)i * s->channels;
        float left = src ? clamp(src[base + s->first]) : 0;
        s->partial.pcm[j] = left;
        s->partial.pcm[Q + j] = s->stereo ? (src ? clamp(src[base + s->second]) : 0) : left;
        if (++s->offset == Q) {
            if (!push(&s->ring, &s->partial)) atomic_fetch_add(&s->xruns, 1);
            s->offset = 0;
        }
    }
    atomic_fetch_add(&s->frames, n);
}

static int inproc_next_packet(IAudioCaptureClient *cap, LbPacket *pkt, float *dst, bool excl) {
    UINT32 next = 0;
    HRESULT hr = IAudioCaptureClient_GetNextPacketSize(cap, &next);
    if (FAILED(hr)) return excl ? UNSUPPORTED : DEVICE;
    if (next == 0) return 0;
    if (next > PC_MAX_FRAMES) return excl ? UNSUPPORTED : DEVICE;
    BYTE *data = NULL;
    UINT32 frames = 0;
    DWORD flags = 0;
    UINT64 pos = 0, qpc = 0;
    hr = IAudioCaptureClient_GetBuffer(cap, &data, &frames, &flags, &pos, &qpc);
    if (FAILED(hr)) return excl ? UNSUPPORTED : DEVICE;
    if (hr == AUDCLNT_S_BUFFER_EMPTY || frames == 0) return 0;
    if (frames > PC_MAX_FRAMES) {
        (void)IAudioCaptureClient_ReleaseBuffer(cap, frames);
        return excl ? UNSUPPORTED : DEVICE;
    }
    size_t nfloats = (size_t)frames * 2u;
    uint64_t nf = 0;
    if ((flags & AUDCLNT_BUFFERFLAGS_SILENT) || !data) {
        memset(dst, 0, nfloats * sizeof(float));
        flags |= AUDCLNT_BUFFERFLAGS_SILENT;
    } else {
        for (size_t i = 0; i < nfloats; ++i) {
            float v;
            memcpy(&v, data + i * 4u, 4u);
            if (isfinite(v)) dst[i] = v; else { dst[i] = 0.0f; ++nf; }
        }
    }
    if (FAILED(IAudioCaptureClient_ReleaseBuffer(cap, frames))) return excl ? UNSUPPORTED : DEVICE;
    *pkt = (LbPacket){ frames, flags, qpc, nf };
    return 1;
}

static DWORD process_worker(Stream *s) {
    bool excl = s->mode == MODE_EXCLUDE_PID || s->mode == MODE_EXCLUDE_APP;
    bool use_helper = atomic_load_explicit(&g_helper_mode, memory_order_acquire);
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    int rc = SUCCEEDED(co) ? 0 : (excl ? UNSUPPORTED : DEVICE);
    HANDLE data_wake = NULL;
    PcMonitor *mon = NULL;
    LbHelper *active = NULL;
    LbHelper *standby = NULL;
    PcSpliceBuffer sb = {0};
    bool sb_ok = false;
    float *act_pcm = NULL, *sb_pcm = NULL, *extra_pcm = NULL;

    if (!rc) {
        if (s->mode >= MODE_INCLUDE_APP) {
            rc = resolve_tree(s->uid, excl, &s->pid, &s->target_proc);
        } else if (excl) {
            rc = verify_exclude_pid(s->pid, &s->target_proc);
        } else {
            s->target_proc = OpenProcess(SYNCHRONIZE, FALSE, s->pid);
        }
    }
    if (!rc) {
        s->channels = 2;
        s->rate = PC_SAMPLE_RATE;
        if (s->first >= s->channels || (s->stereo && (s->second >= s->channels || s->second == s->first))) {
            rc = INVALID;
        }
    }
    if (!rc && s->target_proc && WaitForSingleObject(s->target_proc, 0) != WAIT_TIMEOUT) {
        rc = excl ? UNSUPPORTED : DEVICE;
    }
    if (!rc) {
        /* 128 Q128 blocks (~341 ms) gives headroom for leading-standby splice bursts. */
        s->ring.cap = 128;
        s->ring.slots = calloc(s->ring.cap, sizeof(Block));
        data_wake = CreateEventW(NULL, FALSE, FALSE, NULL);
        act_pcm = malloc((size_t)PC_MAX_FRAMES * 2u * sizeof(float));
        if (use_helper) {
            sb_pcm = malloc((size_t)PC_MAX_FRAMES * 2u * sizeof(float));
            extra_pcm = malloc((size_t)PC_NEW_BUF_CAP_FRAMES * 2u * sizeof(float));
            sb_ok = pc_splice_init(&sb);
        }
        if (!s->ring.slots || !data_wake || !act_pcm || (use_helper && (!sb_pcm || !extra_pcm || !sb_ok))) {
            rc = CAPACITY;
        }
    }
    if (!rc) {
        /* Always pass strict_start=false so dual-output apps degrade to the
         * default render endpoint's clock instead of refusing capture (B3). */
        const WCHAR *ident = (s->mode >= MODE_INCLUDE_APP) ? s->uid : NULL;
        rc = pc_monitor_start(s->pid, ident, excl, use_helper, false, s->stop, data_wake, &mon);
    }
    if (!rc) {
        if (use_helper) {
            /* Never silently fall back to in-process when helper mode is enabled. */
            rc = lb_helper_spawn(s->pid, excl, s->stop, NULL, &active);
        } else {
            HRESULT hr = process_client(s->pid, excl, &s->client);
            if (FAILED(hr)) {
                rc = unavailable(hr) ? (excl ? UNSUPPORTED : DEVICE) : UNSUPPORTED;
            } else {
                WAVEFORMATEX fmt = { WAVE_FORMAT_IEEE_FLOAT, 2, PC_SAMPLE_RATE, PC_SAMPLE_RATE * 8, 8, 32, 0 };
                DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_LOOPBACK |
                              AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
                if (FAILED(initialize(s, NULL, &fmt, flags)) ||
                    FAILED(IAudioClient_SetEventHandle(s->client, s->event)) ||
                    FAILED(IAudioClient_GetService(s->client, &capture_iid, (void **)&s->capture))) {
                    rc = UNSUPPORTED;
                } else if (FAILED(IAudioClient_Start(s->client))) {
                    rc = excl ? UNSUPPORTED : DEVICE;
                }
            }
        }
    }
    if (!rc && s->target_proc && WaitForSingleObject(s->target_proc, 0) != WAIT_TIMEOUT) {
        rc = excl ? UNSUPPORTED : DEVICE;
    }
    if (!rc) blood_wasapi_realtime(2666667, 1333333, 2666667);
    atomic_store(&s->error, rc);
    SetEvent(s->ready);

    if (!rc) {
        PcPacketClock act_clk = {0}, sb_clk = {0};
        PcTimeline tl;
        pc_timeline_init(&tl);
        bool has_last_pts = false, has_act_end = false, has_sb_end = false, force_disc = false;
        int64_t last_pts = 0;
        uint64_t act_end_qpc = 0, sb_end_qpc = 0;

        for (;;) {
            if (WaitForSingleObject(s->stop, 0) == WAIT_OBJECT_0) break;
            if (use_helper && !standby) {
                LbHelper *opened = NULL;
                if (pc_monitor_poll_standby(mon, &opened)) {
                    if (opened) {
                        pc_splice_reset_standby(&sb);
                        memset(&sb_clk, 0, sizeof sb_clk);
                        has_sb_end = false;
                        standby = opened;
                    } else {
                        /* Restart cooldown on failure so timed-out spawns do not spin. */
                        pc_timeline_mark_attempt(&tl);
                    }
                }
            }
            HANDLE waits[5];
            DWORD nw = 0;
            DWORD proc_idx = UINT32_MAX;
            waits[nw++] = s->stop;
            /* In exclude mode, check target_proc ahead of data events (N2). */
            if (excl && s->target_proc) { proc_idx = nw; waits[nw++] = s->target_proc; }
            waits[nw++] = data_wake;
            waits[nw++] = use_helper ? lb_helper_event(active) : s->event;
            if (standby) waits[nw++] = lb_helper_event(standby);
            if (!excl && s->target_proc) { proc_idx = nw; waits[nw++] = s->target_proc; }

            DWORD w = WaitForMultipleObjects(nw, waits, FALSE, INFINITE);
            if (w == WAIT_OBJECT_0) break;
            if (w == WAIT_FAILED || w < WAIT_OBJECT_0 || (w - WAIT_OBJECT_0) >= nw) {
                atomic_store(&s->error, excl ? UNSUPPORTED : DEVICE);
                break;
            }
            bool exited = (w - WAIT_OBJECT_0) == proc_idx;
            if (exited && excl) {
                atomic_store(&s->error, UNSUPPORTED);
                break;
            }

            bool stop_loop = false;
            for (;;) {
                if (WaitForSingleObject(s->stop, 0) == WAIT_OBJECT_0) { stop_loop = true; break; }
                LbPacket pkt = {0};
                int pr;
                int pop_rc = excl ? UNSUPPORTED : DEVICE;
                if (use_helper) {
                    uint64_t dropped = 0;
                    pr = lb_helper_pop(active, &pkt, act_pcm, &dropped, &pop_rc);
                    if (dropped) atomic_fetch_add(&s->xruns, dropped);
                } else {
                    pr = inproc_next_packet(s->capture, &pkt, act_pcm, excl);
                    if (pr < 0) { pop_rc = pr; pr = -1; }
                }
                if (pr == 0) {
                    if (exited) { atomic_store(&s->error, excl ? UNSUPPORTED : DEVICE); stop_loop = true; }
                    break;
                }
                if (pr < 0) { atomic_store(&s->error, pop_rc); stop_loop = true; break; }

                uint64_t eff_qpc = 0, gap = 0;
                bool reanchored = false;
                int cs = pc_packet_clock_step(&act_clk, pkt.frames, pkt.qpc_100ns, pkt.flags,
                                              &eff_qpc, &gap, &reanchored);
                if (cs == 0) continue;
                if (cs < 0) { atomic_store(&s->error, excl ? UNSUPPORTED : DEVICE); stop_loop = true; break; }

                uint64_t net_gap = use_helper ? pc_splice_absorb_gap(&sb, gap) : gap;
                if (use_helper && (net_gap > 0 || reanchored)) {
                    pc_splice_clear_rings_on_gap(&sb);
                    has_sb_end = false;
                }
                size_t drop_n = use_helper ? pc_splice_accept_active(&sb, act_pcm, pkt.frames) : 0;
                size_t keep = (size_t)pkt.frames - drop_n;
                if (keep > 0) {
                    uint64_t span_hns = ((uint64_t)pkt.frames * PC_HNS_PER_SEC + PC_SAMPLE_RATE / 2) / PC_SAMPLE_RATE;
                    act_end_qpc = eff_qpc + span_hns;
                    has_act_end = true;
                    uint64_t fu = pc_monitor_frame_units(mon);
                    int64_t raw_ticks = (int64_t)ticks(eff_qpc, HNS);
                    int64_t pts = pc_timeline_packet_time(&tl, raw_ticks, (uint32_t)keep, net_gap, fu);
                    last_pts = pts;
                    has_last_pts = true;
                    if (pc_timeline_check_unspliced_limit(&tl)) {
                        atomic_fetch_add(&s->xruns, 1);
                    }
                    bool disc = net_gap > 0 || reanchored || force_disc;
                    force_disc = false;
                    if (disc) {
                        s->offset = 0;
                        atomic_fetch_add(&s->xruns, 1);
                    }
                    const float *src = (pkt.flags & AUDCLNT_BUFFERFLAGS_SILENT) ? NULL : (act_pcm + drop_n * 2u);
                    capture_pcm_units(s, src, (unsigned)keep, pts, fu);
                }
                if (use_helper && !standby && pc_timeline_should_request_splice(&tl) &&
                    pc_monitor_request_standby(mon)) {
                    pc_timeline_mark_attempt(&tl);
                }
            }
            if (stop_loop) break;

            if (use_helper && standby) {
                bool sb_failed = false, sb_advanced = false;
                for (;;) {
                    LbPacket sp = {0};
                    uint64_t dropped = 0;
                    int src_rc = 0;
                    int pr = lb_helper_pop(standby, &sp, sb_pcm, &dropped, &src_rc);
                    if (pr == 0) break;
                    if (pr < 0) { sb_failed = true; break; }
                    uint64_t sqpc = 0, sgap = 0;
                    bool srea = false;
                    int cs = pc_packet_clock_step(&sb_clk, sp.frames, sp.qpc_100ns, sp.flags,
                                                  &sqpc, &sgap, &srea);
                    if (cs == 0) continue;
                    if (cs < 0) { sb_failed = true; break; }
                    if (sgap > 0 || srea) pc_splice_clear_standby_ring(&sb);
                    if (!pc_splice_push_standby(&sb, sb_pcm, sp.frames)) { sb_failed = true; break; }
                    uint64_t span_hns = ((uint64_t)sp.frames * PC_HNS_PER_SEC + PC_SAMPLE_RATE / 2) / PC_SAMPLE_RATE;
                    sb_end_qpc = sqpc + span_hns;
                    has_sb_end = true;
                    sb_advanced = true;
                }
                if (sb_failed) {
                    pc_splice_reset_standby(&sb);
                    has_sb_end = false;
                    pc_timeline_mark_attempt(&tl);
                    pc_monitor_retire(mon, standby);
                    standby = NULL;
                } else if (sb_advanced) {
                    int64_t qpc_diff = pc_qpc_tail_diff_frames(has_act_end, act_end_qpc, has_sb_end, sb_end_qpc);
                    int64_t exp_drift = (int64_t)llround(tl.drift_frames);
                    PcSpliceDecision dec = pc_splice_try_align(&sb, exp_drift, qpc_diff);
                    if (dec.kind == PC_SPLICE_MATCHED) {
                        LbHelper *old = active;
                        active = standby;
                        standby = NULL;
                        act_clk = sb_clk;
                        pc_timeline_reset_drift(&tl);
                        pc_monitor_retire(mon, old);
                        size_t ex = pc_splice_commit_matched(&sb, dec.next_new_frame, extra_pcm);
                        if (ex > 0) { act_end_qpc = sb_end_qpc; has_act_end = has_sb_end; }
                        has_sb_end = false;
                        size_t at = 0;
                        while (at < ex && WaitForSingleObject(s->stop, 0) != WAIT_OBJECT_0) {
                            size_t chunk = (ex - at) > 480u ? 480u : (ex - at);
                            uint64_t fu = pc_monitor_frame_units(mon);
                            int64_t raw_now = has_last_pts ? last_pts : (int64_t)blood_wasapi_now();
                            int64_t pts = pc_timeline_packet_time(&tl, raw_now, (uint32_t)chunk, 0, fu);
                            last_pts = pts;
                            has_last_pts = true;
                            capture_pcm_units(s, extra_pcm + at * 2u, (unsigned)chunk, pts, fu);
                            at += chunk;
                        }
                    } else if (dec.kind == PC_SPLICE_FAILED) {
                        LbHelper *old = active;
                        active = standby;
                        standby = NULL;
                        act_clk = sb_clk;
                        pc_i128 est_lag = (pc_i128)exp_drift - (pc_i128)qpc_diff;
                        pc_timeline_reset_drift(&tl);
                        has_act_end = false;
                        has_sb_end = false;
                        atomic_fetch_add(&s->xruns, 1);
                        pc_monitor_retire(mon, old);
                        if (est_lag > 0) {
                            size_t sk = est_lag > (pc_i128)SIZE_MAX ? SIZE_MAX : (size_t)est_lag;
                            pc_splice_commit_failed(&sb, sk);
                        } else {
                            pc_splice_commit_failed(&sb, 0);
                            uint64_t gf = (-est_lag) > (pc_i128)UINT64_MAX ? UINT64_MAX : (uint64_t)(-est_lag);
                            int64_t nt = 0;
                            if (gf > 0 && pc_timeline_advance_gap(&tl, gf, pc_monitor_frame_units(mon), &nt)) {
                                last_pts = nt;
                                has_last_pts = true;
                            }
                        }
                        force_disc = true;
                    }
                }
            }
        }
        if (s->client) IAudioClient_Stop(s->client);
    }

    blood_wasapi_revert();
    pc_monitor_stop(mon);
    if (standby) lb_helper_close(standby, false);
    if (active) lb_helper_close(active, true);
    if (s->capture) { IAudioCaptureClient_Release(s->capture); s->capture = NULL; }
    if (s->client) { IAudioClient_Release(s->client); s->client = NULL; }
    pc_splice_free(&sb);
    free(extra_pcm);
    free(sb_pcm);
    free(act_pcm);
    if (data_wake) CloseHandle(data_wake);
    if (SUCCEEDED(co)) CoUninitialize();
    return 0;
}

static DWORD WINAPI worker(void *arg) {
    Stream *s = arg;
    if (s->mode >= MODE_INCLUDE_PID) return process_worker(s);
    bool excl = s->mode == MODE_EXCLUDE_PID || s->mode == MODE_EXCLUDE_APP;
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    int rc = SUCCEEDED(co) ? setup(s) : (excl ? UNSUPPORTED : DEVICE);
    if (!rc && s->target_proc && WaitForSingleObject(s->target_proc, 0) != WAIT_TIMEOUT) {
        rc = excl ? UNSUPPORTED : DEVICE;
    }
    if (!rc) {
        blood_wasapi_realtime(2666667, 1333333, 2666667);
        if (FAILED(IAudioClient_Start(s->client))) rc = excl ? UNSUPPORTED : DEVICE;
    }
    atomic_store(&s->error, rc);
    SetEvent(s->ready);
    if (!rc) {
        /* In exclude mode check target_proc ahead of event so root exit stops
         * capture before reading another packet when both are signaled (N2). */
        HANDLE waits[3] = {s->stop, s->event, s->target_proc};
        DWORD nwaits = s->target_proc ? 3 : 2;
        DWORD event_wait = WAIT_OBJECT_0 + 1;
        DWORD proc_wait = WAIT_OBJECT_0 + 2;
        if (excl && s->target_proc) {
            waits[1] = s->target_proc;
            waits[2] = s->event;
            proc_wait = WAIT_OBJECT_0 + 1;
            event_wait = WAIT_OBJECT_0 + 2;
        }
        for (;;) {
            DWORD which = WaitForMultipleObjects(nwaits, waits, FALSE, s->mode >= MODE_INCLUDE_PID ? INFINITE : 1000);
            if (which == WAIT_OBJECT_0) break;
            if (s->target_proc && which == proc_wait) {
                atomic_store(&s->error, excl ? UNSUPPORTED : DEVICE);
                break;
            }
            HRESULT hr;
            if (which == WAIT_TIMEOUT) {
                /* An unplug can also stop event delivery. Check liveness
                 * without advancing a silent loopback endpoint. */
                UINT32 padding;
                hr = IAudioClient_GetCurrentPadding(s->client, &padding);
            } else hr = which == event_wait ? (s->capture ? read_events(s) : write_event(s)) : E_FAIL;
            if (FAILED(hr)) {
                /* Invalidated endpoints must be reopened; never synthesize
                 * WouldBlock forever after hot-unplug or a service restart. */
                if (hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_RESOURCES_INVALIDATED)
                    atomic_fetch_add(&s->xruns, 1);
                atomic_store(&s->error, excl ? UNSUPPORTED : DEVICE);
                break;
            }
        }
        IAudioClient_Stop(s->client);
    }
    blood_wasapi_revert();
    if (s->clock) IAudioClock_Release(s->clock);
    if (s->capture) IAudioCaptureClient_Release(s->capture);
    if (s->render) IAudioRenderClient_Release(s->render);
    if (s->client) IAudioClient_Release(s->client);
    if (SUCCEEDED(co)) CoUninitialize();
    return 0;
}

typedef struct { _Atomic uint64_t tag; Stream *stream; } Slot;
static Slot slots[SLOTS];
static _Atomic uint64_t serial;
#define BUSY_BIT (UINT64_C(1) << 63)

static Slot *claim(uint64_t h) {
    if (!h || (h & BUSY_BIT)) return NULL;
    Slot *slot = &slots[h % SLOTS];
    uint64_t expected = h;
    return atomic_compare_exchange_strong(&slot->tag, &expected, h | BUSY_BIT) ? slot : NULL;
}

static void destroy(Stream *s) {
    if (s->thread) {
        SetEvent(s->stop);
        WaitForSingleObject(s->thread, INFINITE);
        CloseHandle(s->thread);
    }
    if (s->target_proc) CloseHandle(s->target_proc);
    if (s->event) CloseHandle(s->event);
    if (s->ready) CloseHandle(s->ready);
    if (s->stop) CloseHandle(s->stop);
    free(s->ring.slots);
    free(s->uid);
    _aligned_free(s);
}

int32_t blood_wasapi_open(const uint8_t *uid, size_t len, uint32_t first, uint32_t second,
                          bool stereo, uint32_t mode, uint32_t pid, uint64_t *handle) {
    *handle = 0;
    if (len > MAX_TEXT || mode > MODE_EXCLUDE_APP) return INVALID;
    if ((mode == MODE_INCLUDE_PID || mode == MODE_EXCLUDE_PID) && (!pid || len)) return INVALID;
    if ((mode == MODE_INCLUDE_APP || mode == MODE_EXCLUDE_APP) && (!len || pid)) return INVALID;
    Stream *s = _aligned_malloc(sizeof *s, 64);
    if (!s) return CAPACITY;
    memset(s, 0, sizeof *s);
    if (len) {
        if (memchr(uid, 0, len)) { destroy(s); return INVALID; }
        int wlen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)uid, (int)len, NULL, 0);
        if (wlen <= 0 || wlen >= MAX_TEXT) { destroy(s); return INVALID; }
        s->uid = malloc(((size_t)wlen + 1) * sizeof(WCHAR));
        if (!s->uid) { destroy(s); return CAPACITY; }
        if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)uid, (int)len, s->uid, wlen)) {
            destroy(s);
            return INVALID;
        }
        s->uid[wlen] = 0;
    }
    s->first = first;
    s->second = stereo ? second : first;
    s->stereo = stereo;
    s->mode = mode;
    s->pid = pid;
    s->stop = CreateEventW(NULL, TRUE, FALSE, NULL);
    s->event = CreateEventW(NULL, FALSE, FALSE, NULL);
    s->ready = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!s->stop || !s->event || !s->ready) { destroy(s); return CAPACITY; }
    for (unsigned i = 0; i < SLOTS; ++i) {
        Slot *slot = &slots[i];
        uint64_t expected = 0;
        if (!atomic_compare_exchange_strong(&slot->tag, &expected, BUSY_BIT)) continue;
        s->thread = CreateThread(NULL, 0, worker, s, 0, NULL);
        int rc = s->thread && WaitForSingleObject(s->ready, INFINITE) == WAIT_OBJECT_0 ?
                 atomic_load(&s->error) : DEVICE;
        if (rc) {
            destroy(s);
            atomic_store(&slot->tag, 0);
            return rc;
        }
        *handle = (atomic_fetch_add(&serial, 1) + 1) * SLOTS + i;
        slot->stream = s;
        atomic_store(&slot->tag, *handle);
        return 0;
    }
    destroy(s);
    return CAPACITY;
}

void blood_wasapi_close(uint64_t h) {
    if (!h || (h & BUSY_BIT)) return;
    Slot *slot = &slots[h % SLOTS];
    for (;;) {
        uint64_t expected = h;
        if (atomic_compare_exchange_strong(&slot->tag, &expected, BUSY_BIT)) break;
        if (expected != (h | BUSY_BIT)) return;
        SwitchToThread();
    }
    destroy(slot->stream);
    slot->stream = NULL;
    atomic_store(&slot->tag, 0);
}

int32_t blood_wasapi_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2 * Q) return INVALID;
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    int rc = s->mode == MODE_OUTPUT ? STALE : atomic_load(&s->error);
    Block b = {0};
    if (!rc) rc = pop(&s->ring, &b);
    memcpy(dst, b.pcm, sizeof b.pcm);
    *pts = b.pts;
    atomic_store(&slot->tag, h);
    return rc;
}

int32_t blood_wasapi_write(uint64_t h, const float *src, size_t n) {
    if (n != 2 * Q) return INVALID;
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    int rc = s->mode != MODE_OUTPUT ? STALE : atomic_load(&s->error);
    if (!rc) {
        Block b = {0};
        for (unsigned i = 0; i < 2 * Q; ++i) b.pcm[i] = clamp(src[i]);
        rc = push(&s->ring, &b);
    }
    atomic_store(&slot->tag, h);
    return rc;
}

int32_t blood_wasapi_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate) {
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    *xruns = atomic_load(&s->xruns);
    *frames = atomic_load(&s->frames);
    *rate = s->rate;
    int rc = atomic_load(&s->error);
    atomic_store(&slot->tag, h);
    return rc;
}

static DWORD WINAPI producer(void *arg) {
    Stream *s = arg;
    float samples[Q * 4];
    for (unsigned i = 0; i < 10000; ++i) {
        float v = (float)(i + 1) / 10000;
        for (unsigned j = 0; j < Q; ++j) {
            samples[4 * j] = 0.75f;
            samples[4 * j + 1] = -v;
            samples[4 * j + 2] = -0.75f;
            samples[4 * j + 3] = v;
        }
        while (atomic_load(&s->ring.write) - atomic_load(&s->ring.read) >= s->ring.cap) SwitchToThread();
        capture_pcm(s, i & 1 ? NULL : samples, 57, i + 1);
        capture_pcm(s, i & 1 ? NULL : samples + 57 * 4, Q - 57, i + 2);
    }
    return 0;
}

uint32_t blood_wasapi_ring_test(void) {
    if (!wpc_self_test()) return 0;
    if (ring_cap_for_rate(48000) != 64 || ring_cap_for_rate(96000) != 64 ||
        ring_cap_for_rate(192000) != 256 || ring_cap_for_rate(384000) != 512 ||
        ring_cap_for_rate(768000) != 1024) return 0;
    Stream *s = _aligned_malloc(sizeof *s, 64);
    if (!s) return 0;
    memset(s, 0, sizeof *s);
    const unsigned cap = 64;
    s->ring.cap = cap;
    s->ring.slots = calloc(cap, sizeof(Block));
    if (!s->ring.slots) { _aligned_free(s); return 0; }
    s->rate = 48000;
    s->channels = 2;
    s->first = 0;
    s->second = 1;
    s->stereo = true;
    Block b = {0};
    bool ok = !pop(&s->ring, &b);
    for (unsigned i = 0; i < cap; ++i) ok &= push(&s->ring, &b);
    capture_pcm(s, NULL, Q, 1);
    ok &= atomic_load(&s->xruns) == 1;
    for (unsigned i = 0; i < cap; ++i) ok &= pop(&s->ring, &b);
    float dst[2 * Q];
    for (unsigned i = 0; i < Q; ++i) b.pcm[i] = 0.5f;
    ok &= push(&s->ring, &b);
    render_pcm(s, dst, Q - 1);
    render_pcm(s, dst, 2);
    ok &= dst[0] == 0.5f && dst[1] == 0 && dst[2] == 0 && atomic_load(&s->xruns) == 2;
    // Exercise non-consecutive reversed channels [4, 2] (first=3, second=1) on 4ch input.
    s->channels = 4;
    s->first = 3;
    s->second = 1;
    s->stereo = true;
    /* Verify flush_partial preserves captured prefix and zero-pads the tail. */
    s->channels = 2; s->first = 0; s->second = 1; s->offset = 0;
    float psrc[6] = { 0.25f, -0.25f, 0.5f, -0.5f, 0.75f, -0.75f };
    capture_pcm(s, psrc, 3, 1000);
    ok &= s->offset == 3 && !partial_fits_before(s, 1000 + ticks(Q, 48000) - 1) &&
          partial_fits_before(s, 1000 + ticks(Q, 48000));
    flush_partial(s);
    ok &= s->offset == 0 && pop(&s->ring, &b) && b.pts == 1000 &&
          b.pcm[0] == 0.25f && b.pcm[2] == 0.75f && b.pcm[3] == 0.0f &&
          b.pcm[Q] == -0.25f && b.pcm[Q + 2] == -0.75f && b.pcm[Q + 3] == 0.0f;
    s->channels = 4; s->first = 3; s->second = 1; s->offset = 0;
    HANDLE thread = CreateThread(NULL, 0, producer, s, 0, NULL);
    if (!thread) { free(s->ring.slots); _aligned_free(s); return 0; }
    for (unsigned i = 0; i < 10000; ++i) {
        while (!pop(&s->ring, &b)) SwitchToThread();
        float v = i & 1 ? 0 : (float)(i + 1) / 10000;
        ok &= b.pts == i + 1;
        for (unsigned j = 0; j < Q; ++j) ok &= b.pcm[j] == v && b.pcm[Q + j] == -v;
    }
    WaitForSingleObject(thread, INFINITE);
    CloseHandle(thread);
    free(s->ring.slots);
    _aligned_free(s);
    return ok ? 10000 : 0;
}

typedef struct { DWORD pid; uint64_t time; } TestTime;
typedef struct { const TestTime *items; size_t count; } TestTimes;
static uint64_t lookup_test_time(DWORD pid, void *ctx) {
    const TestTimes *tt = ctx;
    for (size_t i = 0; i < tt->count; ++i) {
        if (tt->items[i].pid == pid) return tt->items[i].time;
    }
    return 0;
}

uint32_t blood_wasapi_tree_test(void) {
    const ProcEdge edges[] = {{1, 0}, {10, 1}, {15, 10}, {11, 15}, {30, 1}};
    DWORD roots[8];
    const DWORD pair[] = {10, 11};
    // Proven parent chain 10 -> 15 -> 11 collapses to 1 root (10).
    const TestTime good[] = {{1, 100}, {10, 200}, {15, 300}, {11, 400}, {30, 250}};
    TestTimes tt = {good, 5};
    if (compute_lineage_roots(edges, 5, pair, 2, 1000, lookup_test_time, &tt, roots, 8) != 1 || roots[0] != 10) return 0;
    // Reused parent PID (newer than child) refuses collapse -> 2 roots.
    const TestTime reused[] = {{1, 100}, {10, 500}, {15, 300}, {11, 400}};
    tt = (TestTimes){reused, 4};
    if (compute_lineage_roots(edges, 5, pair, 2, 1000, lookup_test_time, &tt, roots, 8) != 2) return 0;
    // Tie timestamp refuses collapse -> 2 roots.
    const TestTime tie[] = {{1, 100}, {10, 200}, {15, 400}, {11, 400}};
    tt = (TestTimes){tie, 4};
    if (compute_lineage_roots(edges, 5, pair, 2, 1000, lookup_test_time, &tt, roots, 8) != 2) return 0;
    // Unreadable intermediate refuses collapse -> 2 roots.
    const TestTime missing[] = {{1, 100}, {10, 200}, {11, 400}};
    tt = (TestTimes){missing, 3};
    if (compute_lineage_roots(edges, 5, pair, 2, 1000, lookup_test_time, &tt, roots, 8) != 2) return 0;
    // Post-snapshot creation time refuses collapse -> 2 roots.
    const TestTime late[] = {{1, 100}, {10, 200}, {15, 300}, {11, 1000}};
    tt = (TestTimes){late, 4};
    if (compute_lineage_roots(edges, 5, pair, 2, 1000, lookup_test_time, &tt, roots, 8) != 2) return 0;
    // Independent sibling trees (10 and 30) stay 2 roots (never merge via common launcher 1).
    const DWORD sib[] = {10, 30};
    tt = (TestTimes){good, 5};
    if (compute_lineage_roots(edges, 5, sib, 2, 1000, lookup_test_time, &tt, roots, 8) != 2) return 0;
    // N1: path_basename handles backslash-only, slash-only, mixed and bare names.
    if (strcmp(path_basename("C:\\a\\b.exe"), "b.exe") != 0 ||
        strcmp(path_basename("C:/a/c.exe"), "c.exe") != 0 ||
        strcmp(path_basename("C:\\a/d.exe"), "d.exe") != 0 ||
        strcmp(path_basename("C:/a\\e.exe"), "e.exe") != 0 ||
        strcmp(path_basename("f.exe"), "f.exe") != 0) return 0;
    // N5: locale-independent ordinal Unicode case-insensitive match.
    if (!wcs_eq_ordinal_icase(L"\x00dc" L"ber.exe", L"\x00fc" L"ber.exe")) return 0;
    // N6: clean_display_name rejects @-resources, C0 and C1 controls, and truncates on UTF-8 boundary.
    char disp[16];
    if (!clean_display_name(L"  Spotify  ", disp, sizeof disp) || strcmp(disp, "Spotify") != 0) return 0;
    if (clean_display_name(L"@%SystemRoot%\\AudioSrv.dll,-202", disp, sizeof disp)) return 0;
    if (clean_display_name(L"a\x0007" L"b", disp, sizeof disp)) return 0;
    if (clean_display_name(L"a\x0085" L"b", disp, sizeof disp)) return 0;
    if (clean_display_name(L"a\x009f" L"b", disp, sizeof disp)) return 0;
    if (!clean_display_name(L"a\x30df", disp, 3) || strcmp(disp, "a") != 0) return 0;
    // N9: UNC detection avoids blocking GetFileAttributesW on network shares.
    if (!is_unc_path(L"\\\\server\\share\\app.exe") ||
        !is_unc_path(L"\\\\?\\UNC\\server\\share\\app.exe") ||
        is_unc_path(L"\\\\?\\C:\\app.exe") ||
        is_unc_path(L"C:\\app.exe")) return 0;
    // N3: verify_exclude_pid accepts self and refuses System PID 4.
    HANDLE vproc = NULL;
    int vrc = verify_exclude_pid(GetCurrentProcessId(), &vproc);
    if (vproc) CloseHandle(vproc);
    if (vrc != 0 && vrc != UNSUPPORTED) return 0;
    if (verify_exclude_pid(4, &vproc) != UNSUPPORTED || vproc != NULL) return 0;
    // Verify self-executable query and fail-closed absent-executable refusal.
    WCHAR *self_path = query_image_name_alloc(GetCurrentProcess());
    if (!self_path) return 0;
    DWORD pid = 0;
    HANDLE proc = NULL;
    int rc = resolve_tree(self_path, false, &pid, &proc);
    free(self_path);
    if (proc) CloseHandle(proc);
    if (rc == 0 && pid == 0) return 0;
    if (rc != 0 && rc != INVALID && rc != UNSUPPORTED) return 0;
    if (resolve_tree(L"C:\\no-such-dir-p67\\absent.exe", true, &pid, &proc) != UNSUPPORTED) return 0;
    // Read-only exclude preflight reason codes.
    uint32_t epid = 0, emaj = 0, ebld = 0;
    int32_t erc = blood_wasapi_check_exclude(NULL, 0, &epid, &emaj, &ebld);
    if (erc == EXCL_OK) {
        if (epid != (uint32_t)GetCurrentProcessId() || emaj < 10) return 0;
        const char *absent = "C:\\no-such-dir-p153\\absent.exe";
        if (blood_wasapi_check_exclude((const uint8_t *)absent, strlen(absent), &epid, &emaj, &ebld) != EXCL_NOT_RUNNING || epid != 0) return 0;
        const char *trail = "C:\\no-such-dir-p153\\";
        if (blood_wasapi_check_exclude((const uint8_t *)trail, strlen(trail), &epid, &emaj, &ebld) != EXCL_INVALID) return 0;
        const uint8_t nul_path[5] = {'a', 0, 'b', '.', 'e'};
        if (blood_wasapi_check_exclude(nul_path, sizeof nul_path, &epid, &emaj, &ebld) != EXCL_INVALID) return 0;
        const char *unc = "\\\\127.0.0.1\\no-such-share-p153\\absent.exe";
        if (blood_wasapi_check_exclude((const uint8_t *)unc, strlen(unc), &epid, &emaj, &ebld) != EXCL_NOT_RUNNING) return 0;
    } else if (erc != EXCL_UNSUPPORTED) {
        return 0;
    }
    return 1;
}

uint32_t blood_wasapi_pid(void) { return GetCurrentProcessId(); }

uint32_t blood_wasapi_self_exe(uint8_t *dst, size_t cap) {
    if (!cap) return 0;
    WCHAR *wbuf = query_image_name_alloc(GetCurrentProcess());
    if (!wbuf) return 0;
    bool ok = utf8(wbuf, dst, (int)cap);
    free(wbuf);
    return ok ? (uint32_t)strnlen((const char *)dst, cap) : 0;
}
