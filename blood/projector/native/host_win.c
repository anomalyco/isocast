// Windows Win32 + D3D11 + overlapped local named-pipe host shim for isocast-projector.
// Runs the Win32 HWND message pump on a dedicated window thread so modal drag,
// resize, and system-menu loops never block Cover, Blackout, frames, or stdin EOF.
// D3D11 rendering and IPC stay exclusively on the Blood coordinator thread.
#include "projector_win.h"

#include <aclapi.h>
#include <bcrypt.h>
#include <d3dcompiler.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#define DROP_COM(p) do { if (p) { IUnknown_Release((IUnknown *)(p)); (p) = NULL; } } while (0)

enum {
    MAX_MONITORS = 16,
    IPC_BUF_CAP = 4096,
    STDIN_RING_CAP = 16384,
    STR_TAG_CAP = 64,
    STR_NAME_CAP = 256,
    STR_MSG_CAP = 512,
};

// Custom messages posted from Blood's thread to the dedicated window thread.
enum {
    WM_APP_SHUTDOWN = WM_APP + 1,
    WM_APP_TITLE = WM_APP + 2,
    WM_APP_FRAME = WM_APP + 3,
    WM_APP_FULLSCREEN = WM_APP + 4,
    WM_APP_HIDE = WM_APP + 5,
};

typedef struct {
    uint64_t kind, a, b, c;
} HostEv;

typedef struct {
    bool used;
    HANDLE pipe;
    HANDLE read_ev;
    HANDLE write_ev;
    OVERLAPPED read_ov;
    OVERLAPPED write_ov;
    uint8_t read_buf[IPC_BUF_CAP];
    uint8_t write_buf[IPC_BUF_CAP];
    DWORD read_len;
    DWORD read_pos;
    bool read_pending;
    bool read_eof;
    bool read_err;
    bool write_pending;
    bool write_err;
    DWORD server_pid;
} WinIpcSlot;

typedef struct {
    int32_t handle; // 1..ISOPROJ_MAX_FDS for IPC, 0 for stdin
    bool want_r;
    bool want_w;
} WatchedSlot;

typedef struct {
    HMONITOR hmon;
    RECT rc_mon;
    RECT rc_work;
    bool primary;
    uint32_t refresh_hz;
    UINT dpi;
    WCHAR sz_device[64];
    char device_utf8[128];
    char dev_id_utf8[256];
    char friendly_utf8[256];
} WinMonitor;

typedef struct {
    ID3D11Texture2D *tex;
    ID3D11ShaderResourceView *srv;
    UINT w, h;
    DXGI_FORMAT fmt;
} GpuTex;

typedef struct {
    RECT hit_rc;
    uint32_t flags;
} TileHit;

typedef struct {
    double fx, fy, fw, fh;
    double aspect;
    uint32_t flags;
    uint32_t tally;
    uint32_t last_handle;
    double uv_x, uv_y, uv_w, uv_h;
    bool video_dirty;
    bool has_video;
    bool video_swap_rb;
    UINT video_src_w, video_src_h;
    GpuTex video_tex;

    RECT hit_rc;
    RECT pic_rc;
    RECT hdr_rc;
    uint32_t pic_px_w, pic_px_h;

    char tag[STR_TAG_CAP];
    char name[STR_NAME_CAP];
    char msg[STR_MSG_CAP];
    bool hdr_dirty;
    bool msg_dirty;
    GpuTex hdr_tex;
    GpuTex msg_tex;
} TileNode;

typedef struct {
    float uv_x, uv_y, uv_w, uv_h;
    float mode; // 0 = direct sample opaque, 1 = swap R/B opaque, 2 = solid white * alpha
    float alpha;
    float pad0, pad1;
} DrawCB;

_Static_assert(sizeof(DrawCB) == 32, "D3D11 constant buffer alignment");

typedef struct {
    WCHAR title[256];
    int x, y, w, h;
    bool always_on_top;
    bool ok;
} WinInitParams;

// --- Synchronization locks ---
// Lock ordering (never invert): g_win_cs -> g_ev_cs; g_hit_cs and g_fb_cs are leaf locks.
static CRITICAL_SECTION g_ev_cs;
static CRITICAL_SECTION g_win_cs;
static CRITICAL_SECTION g_hit_cs;
static CRITICAL_SECTION g_fb_cs;
static bool g_cs_inited = false;

// --- Window thread & shared UI state ---
static bool g_inited = false;
static bool g_multiview = false;
static bool g_always_on_top = false;
static bool g_device_lost = false;
static HANDLE g_win_thread = NULL;
static DWORD g_win_tid = 0;
static HANDLE g_win_ready_ev = NULL;
static HANDLE g_win_ev = NULL;
static HWND g_hwnd = NULL;
static HCURSOR g_cur_arrow = NULL;
static HCURSOR g_cur_hand = NULL;
static WINDOWPLACEMENT g_saved_wp;
static DWORD g_saved_style = 0;
static DWORD g_saved_exstyle = 0;
static volatile LONG g_need_repaint = 0;
static volatile LONG g_retry_swapchain = 0;
static volatile LONG g_shutting_down = 0;

// Guarded by g_win_cs (updated by window thread, read by Blood thread).
static bool g_fullscreen = false;
static bool g_minimized = false;
static bool g_last_visible = true;
static uint32_t g_win_w = 960;
static uint32_t g_win_h = 540;
static UINT g_dpi = 96;
static char g_title[256] = "Isocast Projector";
static WCHAR g_cmd_title[256];
static RECT g_cmd_frame;
static bool g_cmd_fs_on = false;
static RECT g_cmd_fs_rect;

// Guarded by g_hit_cs.
static TileHit g_hits[ISOPROJ_MAX_TILES];
static bool g_hits_multiview = false;

// --- D3D11 state (exclusively owned by Blood's coordinator thread) ---
static ID3D11Device *g_dev = NULL;
static ID3D11Device1 *g_dev1 = NULL;
static ID3D11DeviceContext *g_ctx = NULL;
static ID3D11DeviceContext1 *g_ctx1 = NULL;
static IDXGIFactory2 *g_factory = NULL;
static IDXGISwapChain1 *g_chain = NULL;
static ID3D11RenderTargetView *g_rtv = NULL;
static ID3D11Texture2D *g_fb_rt = NULL;
static ID3D11Texture2D *g_fb_stg = NULL;
static ID3D11VertexShader *g_vs = NULL;
static ID3D11PixelShader *g_ps = NULL;
static ID3D11SamplerState *g_sampler = NULL;
static ID3D11Buffer *g_cb = NULL;
static ID3D11BlendState *g_blend_alpha = NULL;
static GpuTex g_white_tex = { 0 };
static UINT g_swap_w = 0, g_swap_h = 0;

// Guarded by g_fb_cs (written by Blood thread in fallback mode, read by WM_PAINT on window thread).
static uint8_t *g_fb_bits = NULL;
static UINT g_fb_w = 0, g_fb_h = 0;

static TileNode g_tiles[ISOPROJ_MAX_TILES];
static WinMonitor g_monitors[MAX_MONITORS];
static uint32_t g_mon_count = 0;

static WinIpcSlot g_ipc[ISOPROJ_MAX_FDS];
static WatchedSlot g_watched[ISOPROJ_MAX_FDS];

// Stdin reader thread state.
static SRWLOCK g_stdin_lock = SRWLOCK_INIT;
static HANDLE g_stdin_thread = NULL;
static HANDLE g_stdin_ev = NULL;
static uint8_t g_stdin_ring[STDIN_RING_CAP];
static size_t g_stdin_head = 0;
static size_t g_stdin_count = 0;
static bool g_stdin_eof = false;
static bool g_stdin_err = false;
static volatile LONG g_stdin_stop = 0;

static bool g_tx_open = false;
static bool g_tx_has_surface = false;
static bool g_tx_has_clear = false;
static uint64_t g_tx_seq = 0;
static uint64_t g_committed_seq = 0;

// Guarded by g_ev_cs.
static HostEv g_evs[ISOPROJ_EV_CAP];
static uint32_t g_ev_head = 0;
static uint32_t g_ev_count = 0;

static LARGE_INTEGER g_qpc_freq;

static void relayout_tiles(void);
static bool render_and_present(bool flush_now);

// --- Clock & string helpers ---

uint64_t isoproj_now_ns(void) {
    if (g_qpc_freq.QuadPart == 0) QueryPerformanceFrequency(&g_qpc_freq);
    LARGE_INTEGER now;
    QueryPerformanceCounter(&now);
    if (g_qpc_freq.QuadPart <= 0) return 0;
    uint64_t sec = (uint64_t)now.QuadPart / (uint64_t)g_qpc_freq.QuadPart;
    uint64_t rem = (uint64_t)now.QuadPart % (uint64_t)g_qpc_freq.QuadPart;
    return sec * 1000000000uLL + (rem * 1000000000uLL) / (uint64_t)g_qpc_freq.QuadPart;
}

static bool utf8_to_wide(const char *s, size_t n, WCHAR *dst, int cap) {
    if (!dst || cap <= 0) return false;
    if (!s || n == 0) { dst[0] = 0; return true; }
    if (n > 65536u || memchr(s, 0, n) != NULL) return false;
    int k = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s, (int)n, dst, cap - 1);
    if (k <= 0) return false;
    dst[k] = 0;
    return true;
}

static void wide_to_utf8(const WCHAR *ws, char *dst, size_t cap) {
    if (!dst || cap == 0) return;
    if (!ws || !ws[0]) { dst[0] = '\0'; return; }
    int k = WideCharToMultiByte(CP_UTF8, 0, ws, -1, dst, (int)cap, NULL, NULL);
    if (k <= 0) dst[0] = '\0';
}

static void copy_cstr(char *dst, size_t cap, const uint8_t *src, size_t len) {
    if (!dst || cap == 0) return;
    if (!src || len == 0) { dst[0] = '\0'; return; }
    size_t n = (len < cap - 1u) ? len : (cap - 1u);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static bool ascii_ieq(const char *a, const char *b) {
    if (!a || !b) return false;
    while (*a && *b) {
        unsigned char ca = (unsigned char)*a++;
        unsigned char cb = (unsigned char)*b++;
        if (ca >= 'A' && ca <= 'Z') ca = (unsigned char)(ca + 32u);
        if (cb >= 'A' && cb <= 'Z') cb = (unsigned char)(cb + 32u);
        if (ca != cb) return false;
    }
    return *a == '\0' && *b == '\0';
}

static bool parse_u32_decimal(const char *s, uint32_t *out) {
    if (!s || *s < '0' || *s > '9') return false;
    uint64_t v = 0;
    while (*s >= '0' && *s <= '9') {
        v = v * 10u + (uint64_t)(*s - '0');
        if (v > 0xFFFFFFFFuLL) return false;
        s++;
    }
    if (*s != '\0') return false;
    *out = (uint32_t)v;
    return true;
}

static double current_scale(void) {
    EnterCriticalSection(&g_win_cs);
    UINT d = g_dpi;
    LeaveCriticalSection(&g_win_cs);
    return (d >= 48u) ? ((double)d / 96.0) : 1.0;
}

static UINT query_window_dpi(HWND hwnd) {
    typedef UINT (WINAPI *GetDpiForWindowFn)(HWND);
    static GetDpiForWindowFn fn = NULL;
    static bool tried = false;
    if (!tried) {
        tried = true;
        HMODULE u32 = GetModuleHandleW(L"user32.dll");
        if (u32) {
            FARPROC p = GetProcAddress(u32, "GetDpiForWindow");
            if (p) memcpy(&fn, &p, sizeof(fn));
        }
    }
    if (fn && hwnd) {
        UINT d = fn(hwnd);
        if (d >= 48u) return d;
    }
    return 96u;
}

static void enable_dpi_awareness(void) {
    typedef BOOL (WINAPI *SetDpiCtxFn)(HANDLE);
    HMODULE u32 = GetModuleHandleW(L"user32.dll");
    if (!u32) return;
    FARPROC p = GetProcAddress(u32, "SetProcessDpiAwarenessContext");
    if (p) {
        SetDpiCtxFn fn = NULL;
        memcpy(&fn, &p, sizeof(fn));
        if (fn((HANDLE)(intptr_t)-4)) return;
        (void)fn((HANDLE)(intptr_t)-3);
    }
}

// --- Thread-safe event queue ---

static void push_ev(uint64_t kind, uint64_t a, uint64_t b, uint64_t c) {
    EnterCriticalSection(&g_ev_cs);
    if (g_ev_count > 0 && (kind == ISOPROJ_EV_GEOMETRY || kind == ISOPROJ_EV_VISIBILITY)) {
        uint32_t last = (g_ev_head + g_ev_count - 1u) % ISOPROJ_EV_CAP;
        if (g_evs[last].kind == kind) {
            if (kind == ISOPROJ_EV_GEOMETRY) {
                uint32_t old_flags = (uint32_t)(g_evs[last].c & 0xFFFFFFFFu);
                uint32_t new_flags = (uint32_t)(c & 0xFFFFFFFFu);
                uint32_t sticky = old_flags & (ISOPROJ_GEOM_MOVED | ISOPROJ_GEOM_RESIZED | ISOPROJ_GEOM_SCREEN);
                c = (c & ~0xFFFFFFFFuLL) | (uint64_t)(new_flags | sticky);
            }
            g_evs[last] = (HostEv){ kind, a, b, c };
            if (g_win_ev) SetEvent(g_win_ev);
            LeaveCriticalSection(&g_ev_cs);
            return;
        }
    }
    if (g_ev_count == ISOPROJ_EV_CAP) {
        if (kind == ISOPROJ_EV_QUIT) {
            uint32_t last = (g_ev_head + g_ev_count - 1u) % ISOPROJ_EV_CAP;
            g_evs[last] = (HostEv){ kind, a, b, c };
        }
        if (g_win_ev) SetEvent(g_win_ev);
        LeaveCriticalSection(&g_ev_cs);
        return;
    }
    uint32_t idx = (g_ev_head + g_ev_count) % ISOPROJ_EV_CAP;
    g_evs[idx] = (HostEv){ kind, a, b, c };
    g_ev_count++;
    if (g_win_ev) SetEvent(g_win_ev);
    LeaveCriticalSection(&g_ev_cs);
}

static void emit_geometry_locked(uint32_t extra_flags) {
    uint32_t flags = extra_flags;
    if (g_fullscreen) flags |= ISOPROJ_GEOM_FULLSCREEN;
    if (g_minimized) flags |= ISOPROJ_GEOM_MINIMIZED;
    double scale = (g_dpi >= 48u) ? ((double)g_dpi / 96.0) : 1.0;
    uint64_t sc = (uint64_t)llround(scale * 1000.0);
    uint64_t wp = (uint64_t)llround((double)g_win_w / scale);
    uint64_t hp = (uint64_t)llround((double)g_win_h / scale);
    push_ev(ISOPROJ_EV_GEOMETRY, wp, hp, (sc << 32) | (uint64_t)flags);
}

static void emit_visibility_locked(bool visible, bool immediate_away) {
    if (visible != g_last_visible) {
        g_last_visible = visible;
        push_ev(ISOPROJ_EV_VISIBILITY, visible ? 1u : 0u, immediate_away ? 1u : 0u, 0);
    }
}

// --- Windows local named-pipe authentication (matches desktop_win.c / winpipe_shim.c) ---

typedef union {
    TOKEN_USER user;
    BYTE storage[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
} Identity;

static PSID token_user_sid(HANDLE token, Identity *out) {
    DWORD bytes = 0;
    BOOL ok = GetTokenInformation(token, TokenUser, out, sizeof(*out), &bytes);
    CloseHandle(token);
    if (!ok || bytes < sizeof(TOKEN_USER) || bytes > sizeof(*out)) return NULL;
    PSID sid = out->user.User.Sid;
    uintptr_t off = (uintptr_t)sid - (uintptr_t)out;
    if (off < sizeof(TOKEN_USER) || off > bytes - offsetof(SID, SubAuthority) ||
        off % _Alignof(SID) != 0) return NULL;
    size_t len = offsetof(SID, SubAuthority) + ((SID *)sid)->SubAuthorityCount * sizeof(DWORD);
    if (len > bytes - off || !IsValidSid(sid) || GetLengthSid(sid) != len) return NULL;
    return sid;
}

static PSID process_user_sid(HANDLE process, Identity *out) {
    HANDLE token = NULL;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return NULL;
    return token_user_sid(token, out);
}

static BOOL handle_owned_by(HANDLE h, SE_OBJECT_TYPE type, PSID me) {
    PSECURITY_DESCRIPTOR sd = NULL;
    PSID owner = NULL;
    DWORD rc = GetSecurityInfo(h, type, OWNER_SECURITY_INFORMATION, &owner,
                               NULL, NULL, NULL, &sd);
    BOOL ok = (rc == ERROR_SUCCESS && owner && IsValidSid(owner) && EqualSid(me, owner));
    if (sd) LocalFree(sd);
    return ok;
}

bool isoproj_win_pipe_name_valid(const WCHAR *path) {
    if (!path || _wcsnicmp(path, L"\\\\.\\pipe\\", 9) != 0) return false;
    const WCHAR *s = path + 9;
    if (!*s || wcscmp(s, L".") == 0 || wcscmp(s, L"..") == 0) return false;
    for (; *s; ++s) {
        WCHAR c = *s;
        if (s - path >= 255 || !((c >= L'a' && c <= L'z') || (c >= L'A' && c <= L'Z') ||
            (c >= L'0' && c <= L'9') || c == L'_' || c == L'-' || c == L'.')) return false;
    }
    return true;
}

static bool disk_path_w(const WCHAR *path) {
    if (!wcsncmp(path, L"\\\\?\\", 4)) path += 4;
    return ((path[0] >= L'A' && path[0] <= L'Z') || (path[0] >= L'a' && path[0] <= L'z')) &&
           path[1] == L':' && path[2] == L'\\';
}

static bool sha256_hex_w(const uint8_t *data, size_t len, WCHAR out[65]) {
    BCRYPT_ALG_HANDLE alg = NULL;
    BCRYPT_HASH_HANDLE hash = NULL;
    uint8_t dig[32];
    bool ok = false;
    if (BCryptOpenAlgorithmProvider(&alg, BCRYPT_SHA256_ALGORITHM, NULL, 0) >= 0) {
        if (BCryptCreateHash(alg, &hash, NULL, 0, NULL, 0, 0) >= 0) {
            if (BCryptHashData(hash, (PUCHAR)data, (ULONG)len, 0) >= 0 &&
                BCryptFinishHash(hash, dig, sizeof(dig), 0) >= 0) {
                static const WCHAR hex[] = L"0123456789abcdef";
                for (int i = 0; i < 32; i++) {
                    out[i * 2] = hex[dig[i] >> 4];
                    out[i * 2 + 1] = hex[dig[i] & 0x0Fu];
                }
                out[64] = 0;
                ok = true;
            }
            BCryptDestroyHash(hash);
        }
        BCryptCloseAlgorithmProvider(alg, 0);
    }
    return ok;
}

static bool resolve_pipe_endpoint(const uint8_t *src, size_t n, WCHAR out_path[256]) {
    if (!src || n == 0 || n >= 4000) return false;
    WCHAR input[4096];
    if (!utf8_to_wide((const char *)src, n, input, 4096)) return false;
    if (_wcsnicmp(input, L"\\\\.\\pipe\\", 9) == 0) {
        if (!isoproj_win_pipe_name_valid(input)) return false;
        wcscpy(out_path, input);
        return true;
    }

    WCHAR absolute[4096], resolved[8192], *leaf = NULL;
    DWORD count = GetFullPathNameW(input, 4096, absolute, &leaf);
    if (!count || count >= 4096 || !disk_path_w(absolute) || !leaf || !*leaf || wcschr(leaf, L':')) return false;
    WCHAR filename[4096];
    memcpy(filename, leaf, (wcslen(leaf) + 1u) * sizeof(WCHAR));
    *leaf = 0;
    if (leaf - absolute > 3 && leaf[-2] != L':') leaf[-1] = 0;

    HANDLE dir = CreateFileW(absolute, FILE_READ_ATTRIBUTES,
                             FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (dir == INVALID_HANDLE_VALUE) return false;
    count = GetFinalPathNameByHandleW(dir, resolved, 8192, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(dir);
    if (!count || count >= 8192 || !disk_path_w(resolved) ||
        count + 1 + wcslen(filename) >= 8192) return false;
    if (resolved[count - 1] != L'\\') resolved[count++] = L'\\';
    size_t flen = wcslen(filename);
    memcpy(resolved + count, filename, flen * sizeof(WCHAR));

    WCHAR upper[16384];
    int units = LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_UPPERCASE, resolved, (int)(count + flen),
                              upper, 16384, NULL, NULL, 0);
    if (units <= 0) return false;

    Identity self;
    PSID me = process_user_sid(GetCurrentProcess(), &self);
    if (!me) return false;
    uint64_t sid_len = (uint64_t)GetLengthSid(me);
    uint64_t folded_len = (uint64_t)units * 2uLL;

    static const char domain[] = "isocast.local-pipe\0v2";
    size_t total = sizeof(domain) + 8u + (size_t)sid_len + 8u + (size_t)folded_len;
    uint8_t *buf = (uint8_t *)malloc(total);
    if (!buf) return false;
    size_t pos = 0;
    memcpy(buf + pos, domain, sizeof(domain)); pos += sizeof(domain);
    memcpy(buf + pos, &sid_len, 8); pos += 8;
    memcpy(buf + pos, me, (size_t)sid_len); pos += (size_t)sid_len;
    memcpy(buf + pos, &folded_len, 8); pos += 8;
    memcpy(buf + pos, upper, (size_t)folded_len); pos += (size_t)folded_len;

    WCHAR hash[65];
    bool ok = sha256_hex_w(buf, pos, hash) &&
              swprintf(out_path, 256, L"\\\\.\\pipe\\isocast-%ls", hash) > 0;
    free(buf);
    return ok;
}

HANDLE isoproj_win_open_verified_pipe(
    const WCHAR *pipe_path,
    DWORD expected_pid,
    DWORD *out_pid,
    bool overlapped,
    uint32_t timeout_ms)
{
    if (!isoproj_win_pipe_name_valid(pipe_path)) {
        SetLastError(ERROR_INVALID_NAME);
        return NULL;
    }
    DWORD flags = SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION |
                  (overlapped ? FILE_FLAG_OVERLAPPED : 0u);
    ULONGLONG deadline = GetTickCount64() + (ULONGLONG)timeout_ms;
    HANDLE pipe = INVALID_HANDLE_VALUE;
    for (;;) {
        pipe = CreateFileW(pipe_path, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, flags, NULL);
        if (pipe != INVALID_HANDLE_VALUE) break;
        DWORD err = GetLastError();
        if (err != ERROR_PIPE_BUSY || timeout_ms == 0) return NULL;
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) { SetLastError(ERROR_SEM_TIMEOUT); return NULL; }
        DWORD wait = (DWORD)(deadline - now);
        if (wait > 100u) wait = 100u;
        (void)WaitNamedPipeW(pipe_path, wait);
    }

    Identity self;
    PSID me = process_user_sid(GetCurrentProcess(), &self);
    ULONG pid = 0, again = 0;
    HANDLE peer = NULL;
    bool ok = false;
    if (me && handle_owned_by(pipe, SE_FILE_OBJECT, me) && GetNamedPipeServerProcessId(pipe, &pid)) {
        peer = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
        if (peer) {
            Identity them;
            PSID psid = process_user_sid(peer, &them);
            if (psid && EqualSid(me, psid) && WaitForSingleObject(peer, 0) == WAIT_TIMEOUT &&
                GetNamedPipeServerProcessId(pipe, &again) && again == pid &&
                (expected_pid == 0 || expected_pid == pid)) {
                ok = true;
            }
            CloseHandle(peer);
        }
    }
    if (!ok) {
        CloseHandle(pipe);
        SetLastError(ERROR_ACCESS_DENIED);
        return NULL;
    }
    if (out_pid) *out_pid = pid;
    return pipe;
}

// --- Overlapped IPC table ---

static void ipc_arm_read(WinIpcSlot *s) {
    if (!s->used || s->read_pending || s->read_eof || s->read_err || s->read_pos < s->read_len) return;
    ResetEvent(s->read_ev);
    memset(&s->read_ov, 0, sizeof(s->read_ov));
    s->read_ov.hEvent = s->read_ev;
    DWORD got = 0;
    if (ReadFile(s->pipe, s->read_buf, IPC_BUF_CAP, &got, &s->read_ov)) {
        if (got == 0) {
            s->read_eof = true;
        } else {
            s->read_len = got;
            s->read_pos = 0;
        }
        SetEvent(s->read_ev);
    } else {
        DWORD err = GetLastError();
        if (err == ERROR_IO_PENDING) {
            s->read_pending = true;
        } else if (err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED) {
            s->read_eof = true;
            SetEvent(s->read_ev);
        } else {
            s->read_err = true;
            SetEvent(s->read_ev);
        }
    }
}

static void ipc_poll_read(WinIpcSlot *s) {
    if (!s->used || !s->read_pending) return;
    DWORD got = 0;
    if (GetOverlappedResult(s->pipe, &s->read_ov, &got, FALSE)) {
        s->read_pending = false;
        if (got == 0) {
            s->read_eof = true;
        } else {
            s->read_len = got;
            s->read_pos = 0;
        }
    } else {
        DWORD err = GetLastError();
        if (err == ERROR_IO_INCOMPLETE) return;
        s->read_pending = false;
        if (err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED) s->read_eof = true;
        else s->read_err = true;
    }
}

static void ipc_poll_write(WinIpcSlot *s) {
    if (!s->used || !s->write_pending) return;
    DWORD sent = 0;
    if (GetOverlappedResult(s->pipe, &s->write_ov, &sent, FALSE)) {
        s->write_pending = false;
    } else {
        DWORD err = GetLastError();
        if (err == ERROR_IO_INCOMPLETE) return;
        s->write_pending = false;
        s->write_err = true;
    }
}

DWORD isoproj_ipc_server_pid(int32_t handle) {
    if (handle < 1 || handle > ISOPROJ_MAX_FDS) return 0;
    WinIpcSlot *s = &g_ipc[handle - 1];
    return s->used ? s->server_pid : 0;
}

int32_t isoproj_ipc_connect(const uint8_t *sock_path, size_t sock_len) {
    WCHAR pipe_path[256];
    if (!resolve_pipe_endpoint(sock_path, sock_len, pipe_path)) return -1;

    int slot_idx = -1;
    for (int i = 0; i < ISOPROJ_MAX_FDS; i++) {
        if (!g_ipc[i].used) { slot_idx = i; break; }
    }
    if (slot_idx < 0) return -1;

    DWORD pid = 0;
    HANDLE pipe = isoproj_win_open_verified_pipe(pipe_path, 0, &pid, true, 0);
    if (!pipe) return -1;

    HANDLE rev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE wev = CreateEventW(NULL, TRUE, TRUE, NULL);
    if (!rev || !wev) {
        if (rev) CloseHandle(rev);
        if (wev) CloseHandle(wev);
        CloseHandle(pipe);
        return -1;
    }

    WinIpcSlot *s = &g_ipc[slot_idx];
    memset(s, 0, sizeof(*s));
    s->used = true;
    s->pipe = pipe;
    s->read_ev = rev;
    s->write_ev = wev;
    s->server_pid = pid;
    ipc_arm_read(s);
    return slot_idx + 1;
}

void isoproj_ipc_close(int32_t handle) {
    if (handle < 1 || handle > ISOPROJ_MAX_FDS) return;
    WinIpcSlot *s = &g_ipc[handle - 1];
    if (!s->used) return;
    if (s->pipe) {
        if (s->read_pending || s->write_pending) {
            CancelIoEx(s->pipe, NULL);
            DWORD dummy = 0;
            if (s->read_pending) (void)GetOverlappedResult(s->pipe, &s->read_ov, &dummy, TRUE);
            if (s->write_pending) (void)GetOverlappedResult(s->pipe, &s->write_ov, &dummy, TRUE);
        }
        CloseHandle(s->pipe);
    }
    if (s->read_ev) CloseHandle(s->read_ev);
    if (s->write_ev) CloseHandle(s->write_ev);
    memset(s, 0, sizeof(*s));
}

int32_t isoproj_ipc_read(int32_t handle, uint8_t *buf, size_t cap) {
    if (handle < 1 || handle > ISOPROJ_MAX_FDS || !buf || cap == 0) return -2;
    WinIpcSlot *s = &g_ipc[handle - 1];
    if (!s->used) return -2;
    ipc_poll_read(s);
    if (s->read_pos < s->read_len) {
        DWORD avail = s->read_len - s->read_pos;
        DWORD take = ((size_t)avail > cap) ? (DWORD)cap : avail;
        memcpy(buf, s->read_buf + s->read_pos, take);
        s->read_pos += take;
        if (s->read_pos >= s->read_len) {
            s->read_pos = 0;
            s->read_len = 0;
            ipc_arm_read(s);
        }
        return (int32_t)take;
    }
    if (s->read_eof) return 0;
    if (s->read_err) return -2;
    ipc_arm_read(s);
    if (s->read_pos < s->read_len) {
        DWORD take = ((size_t)s->read_len > cap) ? (DWORD)cap : s->read_len;
        memcpy(buf, s->read_buf, take);
        s->read_pos = take;
        if (s->read_pos >= s->read_len) {
            s->read_pos = 0;
            s->read_len = 0;
            ipc_arm_read(s);
        }
        return (int32_t)take;
    }
    if (s->read_eof) return 0;
    if (s->read_err) return -2;
    return -1;
}

int32_t isoproj_ipc_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle < 1 || handle > ISOPROJ_MAX_FDS || !data || len == 0) return -2;
    WinIpcSlot *s = &g_ipc[handle - 1];
    if (!s->used) return -2;
    ipc_poll_write(s);
    if (s->write_err) return -2;
    if (s->write_pending) return -1;

    DWORD take = (len > IPC_BUF_CAP) ? IPC_BUF_CAP : (DWORD)len;
    memcpy(s->write_buf, data, take);
    ResetEvent(s->write_ev);
    memset(&s->write_ov, 0, sizeof(s->write_ov));
    s->write_ov.hEvent = s->write_ev;
    DWORD sent = 0;
    if (WriteFile(s->pipe, s->write_buf, take, &sent, &s->write_ov)) {
        SetEvent(s->write_ev);
        return (sent > 0) ? (int32_t)sent : -1;
    }
    DWORD err = GetLastError();
    if (err == ERROR_IO_PENDING) {
        s->write_pending = true;
        return (int32_t)take;
    }
    s->write_err = true;
    return -2;
}

// --- Stdin reader thread (anonymous pipe does not support OVERLAPPED) ---

static DWORD WINAPI stdin_reader_proc(LPVOID unused) {
    (void)unused;
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (!h || h == INVALID_HANDLE_VALUE) {
        AcquireSRWLockExclusive(&g_stdin_lock);
        g_stdin_eof = true;
        if (g_stdin_ev) SetEvent(g_stdin_ev);
        ReleaseSRWLockExclusive(&g_stdin_lock);
        return 0;
    }
    uint8_t tmp[4096];
    while (InterlockedCompareExchange(&g_stdin_stop, 0, 0) == 0) {
        DWORD got = 0;
        BOOL ok = ReadFile(h, tmp, sizeof(tmp), &got, NULL);
        if (!ok || got == 0) {
            DWORD err = ok ? 0u : GetLastError();
            AcquireSRWLockExclusive(&g_stdin_lock);
            if (ok || err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF) g_stdin_eof = true;
            else g_stdin_err = true;
            if (g_stdin_ev) SetEvent(g_stdin_ev);
            ReleaseSRWLockExclusive(&g_stdin_lock);
            break;
        }
        size_t pos = 0;
        while (pos < (size_t)got && InterlockedCompareExchange(&g_stdin_stop, 0, 0) == 0) {
            AcquireSRWLockExclusive(&g_stdin_lock);
            size_t space = STDIN_RING_CAP - g_stdin_count;
            size_t take = ((size_t)got - pos < space) ? ((size_t)got - pos) : space;
            for (size_t i = 0; i < take; i++) {
                size_t tail = (g_stdin_head + g_stdin_count) % STDIN_RING_CAP;
                g_stdin_ring[tail] = tmp[pos + i];
                g_stdin_count++;
            }
            if (g_stdin_ev) SetEvent(g_stdin_ev);
            ReleaseSRWLockExclusive(&g_stdin_lock);
            pos += take;
            if (take == 0) Sleep(5);
        }
    }
    return 0;
}

static void start_stdin_reader(void) {
    if (g_stdin_thread) return;
    InterlockedExchange(&g_stdin_stop, 0);
    g_stdin_head = 0;
    g_stdin_count = 0;
    g_stdin_eof = false;
    g_stdin_err = false;
    if (!g_stdin_ev) g_stdin_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (g_stdin_ev) g_stdin_thread = CreateThread(NULL, 0, stdin_reader_proc, NULL, 0, NULL);
}

static void stop_stdin_reader(void) {
    InterlockedExchange(&g_stdin_stop, 1);
    if (g_stdin_thread) {
        typedef BOOL (WINAPI *CancelSyncIoFn)(HANDLE);
        HMODULE k32 = GetModuleHandleW(L"kernel32.dll");
        if (k32) {
            FARPROC p = GetProcAddress(k32, "CancelSynchronousIo");
            if (p) {
                CancelSyncIoFn fn = NULL;
                memcpy(&fn, &p, sizeof(fn));
                (void)fn(g_stdin_thread);
            }
        }
        (void)WaitForSingleObject(g_stdin_thread, 150);
        CloseHandle(g_stdin_thread);
        g_stdin_thread = NULL;
    }
    if (g_stdin_ev) {
        CloseHandle(g_stdin_ev);
        g_stdin_ev = NULL;
    }
}

int32_t isoproj_stdin_read(uint8_t *buf, size_t cap) {
    if (!buf || cap == 0) return -2;
    int32_t rc = -1;
    AcquireSRWLockExclusive(&g_stdin_lock);
    if (g_stdin_count > 0) {
        size_t take = (g_stdin_count < cap) ? g_stdin_count : cap;
        for (size_t i = 0; i < take; i++) {
            buf[i] = g_stdin_ring[g_stdin_head];
            g_stdin_head = (g_stdin_head + 1u) % STDIN_RING_CAP;
            g_stdin_count--;
        }
        rc = (int32_t)take;
    } else if (g_stdin_eof) {
        rc = 0;
    } else if (g_stdin_err) {
        rc = -2;
    }
    if (g_stdin_count == 0 && !g_stdin_eof && !g_stdin_err && g_stdin_ev) {
        ResetEvent(g_stdin_ev);
    }
    ReleaseSRWLockExclusive(&g_stdin_lock);
    return rc;
}

// --- Monitor inventory matching Blood dxgi capture AND Rust window.rs ---

static BOOL CALLBACK enum_monitor_cb(HMONITOR hmon, HDC dc, LPRECT rc, LPARAM param) {
    (void)dc; (void)rc; (void)param;
    if (g_mon_count >= MAX_MONITORS) return FALSE;
    MONITORINFOEXW mi;
    memset(&mi, 0, sizeof(mi));
    mi.cbSize = sizeof(mi);
    if (!GetMonitorInfoW(hmon, (MONITORINFO *)&mi)) return TRUE;

    WinMonitor *m = &g_monitors[g_mon_count++];
    memset(m, 0, sizeof(*m));
    m->hmon = hmon;
    m->rc_mon = mi.rcMonitor;
    m->rc_work = mi.rcWork;
    m->primary = (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
    m->refresh_hz = 60;
    m->dpi = 96;
    wcsncpy(m->sz_device, mi.szDevice, 63);
    wide_to_utf8(m->sz_device, m->device_utf8, sizeof(m->device_utf8));

    DEVMODEW dm;
    memset(&dm, 0, sizeof(dm));
    dm.dmSize = sizeof(dm);
    if (EnumDisplaySettingsW(mi.szDevice, ENUM_CURRENT_SETTINGS, &dm) &&
        dm.dmDisplayFrequency >= 24 && dm.dmDisplayFrequency <= 240) {
        m->refresh_hz = dm.dmDisplayFrequency;
    }

    DISPLAY_DEVICEW dd;
    memset(&dd, 0, sizeof(dd));
    dd.cb = sizeof(dd);
    if (EnumDisplayDevicesW(mi.szDevice, 0, &dd, 0) && dd.DeviceString[0] != 0) {
        wide_to_utf8(dd.DeviceString, m->friendly_utf8, sizeof(m->friendly_utf8));
    }

    int active_hits = 0;
    WCHAR found_id[128] = { 0 };
    for (DWORD idx = 0; idx < 16; idx++) {
        memset(&dd, 0, sizeof(dd));
        dd.cb = sizeof(dd);
        if (!EnumDisplayDevicesW(mi.szDevice, idx, &dd, EDD_GET_DEVICE_INTERFACE_NAME)) break;
        if ((dd.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0) continue;
        active_hits++;
        if (active_hits == 1 && dd.DeviceID[0] != 0) {
            wcsncpy(found_id, dd.DeviceID, 127);
        }
    }
    if (active_hits == 1 && found_id[0] != 0) {
        wide_to_utf8(found_id, m->dev_id_utf8, sizeof(m->dev_id_utf8));
    }
    return TRUE;
}

static void refresh_monitors(void) {
    g_mon_count = 0;
    EnumDisplayMonitors(NULL, NULL, enum_monitor_cb, 0);
}

static int32_t primary_monitor_index(void) {
    for (uint32_t i = 0; i < g_mon_count; i++) {
        if (g_monitors[i].primary) return (int32_t)i;
    }
    return (g_mon_count > 0) ? 0 : -1;
}

static int32_t current_monitor_index(void) {
    if (!g_hwnd || g_mon_count == 0) return primary_monitor_index();
    HMONITOR h = MonitorFromWindow(g_hwnd, MONITOR_DEFAULTTONEAREST);
    for (uint32_t i = 0; i < g_mon_count; i++) {
        if (g_monitors[i].hmon == h) return (int32_t)i;
    }
    return primary_monitor_index();
}

static int32_t find_monitor_index(const char *spec, bool strict_id) {
    refresh_monitors();
    if (g_mon_count == 0) return -1;
    if (!spec || spec[0] == '\0' || ascii_ieq(spec, "main")) {
        return primary_monitor_index();
    }
    int32_t found = -1;
    for (uint32_t i = 0; i < g_mon_count; i++) {
        const WinMonitor *m = &g_monitors[i];
        bool match = (m->dev_id_utf8[0] && ascii_ieq(m->dev_id_utf8, spec)) ||
                     (m->device_utf8[0] && ascii_ieq(m->device_utf8, spec));
        if (match) {
            if (found >= 0) return -1;
            found = (int32_t)i;
        }
    }
    if (found >= 0 || strict_id) return found;
    for (uint32_t i = 0; i < g_mon_count; i++) {
        if (g_monitors[i].friendly_utf8[0] && ascii_ieq(g_monitors[i].friendly_utf8, spec)) {
            return (int32_t)i;
        }
    }
    uint32_t idx = 0;
    if (parse_u32_decimal(spec, &idx) && idx < g_mon_count) {
        return (int32_t)idx;
    }
    return -1;
}

// --- S3: GPU device loss handling ---

static void handle_device_lost(HRESULT hr) {
    if (g_device_lost) return;
    g_device_lost = true;
    HRESULT reason = g_dev ? ID3D11Device_GetDeviceRemovedReason(g_dev) : hr;
    if (reason == S_OK) reason = hr;
    fprintf(stderr, "isocast-projector: GPU device lost (0x%08lx); closing window\n",
            (unsigned long)reason);
    fflush(stderr);
    // Immediately hide the window so no stale pre-Cover picture stays visible.
    if (g_hwnd) PostMessageW(g_hwnd, WM_APP_HIDE, 0, 0);
    push_ev(ISOPROJ_EV_QUIT, 1u, 0, 0);
}

// --- D3D11 textures, shaders, GDI text rendering & presenter (Blood thread only) ---

static void drop_gpu_tex(GpuTex *gt) {
    DROP_COM(gt->srv);
    DROP_COM(gt->tex);
    gt->w = gt->h = 0;
    gt->fmt = DXGI_FORMAT_UNKNOWN;
}

static bool ensure_gpu_tex_fmt(GpuTex *gt, UINT w, UINT h, DXGI_FORMAT fmt) {
    if (!g_dev || w == 0 || h == 0) return false;
    if (gt->srv && gt->w == w && gt->h == h && gt->fmt == fmt) return true;
    drop_gpu_tex(gt);
    D3D11_TEXTURE2D_DESC d;
    memset(&d, 0, sizeof(d));
    d.Width = w;
    d.Height = h;
    d.MipLevels = 1;
    d.ArraySize = 1;
    d.Format = fmt;
    d.SampleDesc.Count = 1;
    d.Usage = D3D11_USAGE_DEFAULT;
    d.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    HRESULT hr = ID3D11Device_CreateTexture2D(g_dev, &d, NULL, &gt->tex);
    if (FAILED(hr)) {
        if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
        drop_gpu_tex(gt);
        return false;
    }
    hr = ID3D11Device_CreateShaderResourceView(g_dev, (ID3D11Resource *)gt->tex, NULL, &gt->srv);
    if (FAILED(hr)) {
        if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
        drop_gpu_tex(gt);
        return false;
    }
    gt->w = w;
    gt->h = h;
    gt->fmt = fmt;
    return true;
}

static bool ensure_gpu_tex(GpuTex *gt, UINT w, UINT h) {
    return ensure_gpu_tex_fmt(gt, w, h, DXGI_FORMAT_B8G8R8A8_UNORM);
}

static void drop_fallback_rt(void) {
    DROP_COM(g_fb_stg);
    DROP_COM(g_fb_rt);
    EnterCriticalSection(&g_fb_cs);
    free(g_fb_bits);
    g_fb_bits = NULL;
    g_fb_w = g_fb_h = 0;
    LeaveCriticalSection(&g_fb_cs);
}

static bool ensure_fallback_rt(UINT w, UINT h) {
    if (g_fb_rt && g_fb_stg && g_rtv && g_fb_w == w && g_fb_h == h) return true;
    ID3D11DeviceContext_OMSetRenderTargets(g_ctx, 0, NULL, NULL);
    DROP_COM(g_rtv);
    drop_fallback_rt();

    D3D11_TEXTURE2D_DESC d;
    memset(&d, 0, sizeof(d));
    d.Width = w;
    d.Height = h;
    d.MipLevels = 1;
    d.ArraySize = 1;
    d.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    d.SampleDesc.Count = 1;
    d.Usage = D3D11_USAGE_DEFAULT;
    d.BindFlags = D3D11_BIND_RENDER_TARGET;

    D3D11_TEXTURE2D_DESC sd = d;
    sd.Usage = D3D11_USAGE_STAGING;
    sd.BindFlags = 0;
    sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ;

    HRESULT hr = ID3D11Device_CreateTexture2D(g_dev, &d, NULL, &g_fb_rt);
    if (SUCCEEDED(hr)) hr = ID3D11Device_CreateTexture2D(g_dev, &sd, NULL, &g_fb_stg);
    if (SUCCEEDED(hr)) hr = ID3D11Device_CreateRenderTargetView(g_dev, (ID3D11Resource *)g_fb_rt, NULL, &g_rtv);
    if (FAILED(hr)) {
        if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
        DROP_COM(g_rtv);
        drop_fallback_rt();
        return false;
    }
    uint8_t *bits = (uint8_t *)calloc((size_t)w * (size_t)h, 4u);
    if (!bits) {
        DROP_COM(g_rtv);
        drop_fallback_rt();
        return false;
    }
    EnterCriticalSection(&g_fb_cs);
    g_fb_bits = bits;
    g_fb_w = w;
    g_fb_h = h;
    LeaveCriticalSection(&g_fb_cs);
    g_swap_w = w;
    g_swap_h = h;
    return true;
}

// Caller must hold g_fb_cs.
static void blit_fallback_to_dc_locked(HDC dc) {
    if (!dc || !g_fb_bits || g_fb_w == 0 || g_fb_h == 0) return;
    BITMAPINFO bi;
    memset(&bi, 0, sizeof(bi));
    bi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bi.bmiHeader.biWidth = (LONG)g_fb_w;
    bi.bmiHeader.biHeight = -(LONG)g_fb_h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;
    SetDIBitsToDevice(dc, 0, 0, g_fb_w, g_fb_h, 0, 0, 0, g_fb_h, g_fb_bits, &bi, DIB_RGB_COLORS);
}

static bool resize_swapchain(UINT w, UINT h) {
    if (!g_dev || !g_ctx || !g_factory || !g_hwnd || g_device_lost) return false;
    if (w < 16u) w = 16u;
    if (h < 16u) h = 16u;
    if (w > 16384u) w = 16384u;
    if (h > 16384u) h = 16384u;
    if (InterlockedExchange(&g_retry_swapchain, 0) != 0 && !g_chain && g_fb_rt) {
        ID3D11DeviceContext_OMSetRenderTargets(g_ctx, 0, NULL, NULL);
        DROP_COM(g_rtv);
        drop_fallback_rt();
    }
    if (g_chain && g_rtv && g_swap_w == w && g_swap_h == h) return true;
    if (!g_chain && g_fb_rt && g_rtv && g_fb_w == w && g_fb_h == h) return true;

    ID3D11DeviceContext_OMSetRenderTargets(g_ctx, 0, NULL, NULL);
    DROP_COM(g_rtv);
    if (g_chain) {
        HRESULT hr = IDXGISwapChain1_ResizeBuffers(g_chain, 0, w, h, DXGI_FORMAT_UNKNOWN, 0);
        if (FAILED(hr)) {
            if (isoproj_win_d3d_is_lost(hr)) { handle_device_lost(hr); return false; }
            DROP_COM(g_chain);
        }
    }
    if (!g_chain) {
        static const DXGI_SWAP_EFFECT effects[3] = {
            DXGI_SWAP_EFFECT_FLIP_DISCARD,
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            DXGI_SWAP_EFFECT_DISCARD,
        };
        for (int i = 0; i < 3 && !g_chain; i++) {
            DXGI_SWAP_CHAIN_DESC1 scd;
            memset(&scd, 0, sizeof(scd));
            scd.Width = w;
            scd.Height = h;
            scd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            scd.SampleDesc.Count = 1;
            scd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
            scd.BufferCount = (effects[i] == DXGI_SWAP_EFFECT_DISCARD) ? 1u : 2u;
            scd.Scaling = (effects[i] == DXGI_SWAP_EFFECT_DISCARD) ? DXGI_SCALING_STRETCH : DXGI_SCALING_NONE;
            scd.SwapEffect = effects[i];
            scd.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
            HRESULT hr = IDXGIFactory2_CreateSwapChainForHwnd(
                g_factory, (IUnknown *)g_dev, g_hwnd, &scd, NULL, NULL, &g_chain);
            if (FAILED(hr) && isoproj_win_d3d_is_lost(hr)) {
                handle_device_lost(hr);
                return false;
            }
        }
        if (!g_chain) {
            return ensure_fallback_rt(w, h);
        }
        drop_fallback_rt();
        (void)IDXGIFactory2_MakeWindowAssociation(
            g_factory, g_hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
    }

    ID3D11Texture2D *bb = NULL;
    HRESULT hr = IDXGISwapChain1_GetBuffer(g_chain, 0, &IID_ID3D11Texture2D, (void **)&bb);
    if (FAILED(hr) || !bb) {
        if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
        return false;
    }
    hr = ID3D11Device_CreateRenderTargetView(g_dev, (ID3D11Resource *)bb, NULL, &g_rtv);
    DROP_COM(bb);
    if (FAILED(hr)) {
        if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
        return false;
    }
    g_swap_w = w;
    g_swap_h = h;
    return true;
}

static bool init_d3d_pipeline(void) {
    if (!isoproj_win_d3d_ensure(&g_dev, &g_dev1, &g_ctx, &g_ctx1, &g_factory, NULL)) {
        return false;
    }
    static const char shader[] =
        "cbuffer Params : register(b0) { float4 uv_rect; float mode; float alpha; float2 pad; };"
        "struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; };"
        "Out vs_main(uint i : SV_VertexID) {"
        "  Out o;"
        "  float2 base = float2((i << 1) & 2, i & 2);"
        "  o.pos = float4(base * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);"
        "  o.uv = uv_rect.xy + base * uv_rect.zw;"
        "  return o;"
        "}"
        "Texture2D img : register(t0);"
        "SamplerState lin : register(s0);"
        "float4 ps_main(Out i) : SV_Target {"
        "  if (mode > 1.5) return float4(1.0, 1.0, 1.0, alpha);"
        "  float4 c = img.Sample(lin, i.uv);"
        "  if (mode > 0.5) return float4(c.b, c.g, c.r, 1.0);"
        "  return float4(c.rgb, 1.0);"
        "}";

    ID3DBlob *vsb = NULL, *psb = NULL;
    D3D11_SAMPLER_DESC sd;
    memset(&sd, 0, sizeof(sd));
    sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sd.AddressU = sd.AddressV = sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    sd.MaxLOD = D3D11_FLOAT32_MAX;
    sd.ComparisonFunc = D3D11_COMPARISON_NEVER;

    D3D11_BUFFER_DESC cbd;
    memset(&cbd, 0, sizeof(cbd));
    cbd.ByteWidth = sizeof(DrawCB);
    cbd.Usage = D3D11_USAGE_DEFAULT;
    cbd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;

    D3D11_BLEND_DESC bd;
    memset(&bd, 0, sizeof(bd));
    bd.RenderTarget[0].BlendEnable = TRUE;
    bd.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    bd.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    bd.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    bd.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    bd.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    bd.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    bd.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;

    bool ok =
        SUCCEEDED(D3DCompile(shader, sizeof(shader) - 1, NULL, NULL, NULL, "vs_main", "vs_4_0", 0, 0, &vsb, NULL)) &&
        SUCCEEDED(D3DCompile(shader, sizeof(shader) - 1, NULL, NULL, NULL, "ps_main", "ps_4_0", 0, 0, &psb, NULL)) &&
        SUCCEEDED(ID3D11Device_CreateVertexShader(g_dev, ID3D10Blob_GetBufferPointer(vsb),
                                                  ID3D10Blob_GetBufferSize(vsb), NULL, &g_vs)) &&
        SUCCEEDED(ID3D11Device_CreatePixelShader(g_dev, ID3D10Blob_GetBufferPointer(psb),
                                                 ID3D10Blob_GetBufferSize(psb), NULL, &g_ps)) &&
        SUCCEEDED(ID3D11Device_CreateSamplerState(g_dev, &sd, &g_sampler)) &&
        SUCCEEDED(ID3D11Device_CreateBuffer(g_dev, &cbd, NULL, &g_cb)) &&
        SUCCEEDED(ID3D11Device_CreateBlendState(g_dev, &bd, &g_blend_alpha)) &&
        ensure_gpu_tex(&g_white_tex, 1, 1);

    DROP_COM(vsb);
    DROP_COM(psb);
    if (ok) {
        const uint32_t white = 0xFFFFFFFFu;
        ID3D11DeviceContext_UpdateSubresource(g_ctx, (ID3D11Resource *)g_white_tex.tex, 0, NULL, &white, 4, 0);
    }
    return ok;
}

static void draw_rect_solid(RECT r, uint32_t rgb) {
    if (r.left >= r.right || r.top >= r.bottom || !g_rtv || !g_ctx1) return;
    float col[4] = {
        ((rgb >> 16) & 0xFFu) / 255.0f,
        ((rgb >> 8) & 0xFFu) / 255.0f,
        (rgb & 0xFFu) / 255.0f,
        1.0f,
    };
    ID3D11DeviceContext1_ClearView(g_ctx1, (ID3D11View *)g_rtv, col, &r, 1);
}

static void draw_border_solid(RECT r, int thick, uint32_t rgb) {
    if (r.left >= r.right || r.top >= r.bottom || thick <= 0) return;
    RECT top = { r.left, r.top, r.right, r.top + thick };
    RECT bot = { r.left, r.bottom - thick, r.right, r.bottom };
    RECT lft = { r.left, r.top + thick, r.left + thick, r.bottom - thick };
    RECT rgt = { r.right - thick, r.top + thick, r.right, r.bottom - thick };
    draw_rect_solid(top, rgb);
    draw_rect_solid(bot, rgb);
    draw_rect_solid(lft, rgb);
    draw_rect_solid(rgt, rgb);
}

static void draw_quad_tex(ID3D11ShaderResourceView *srv, float x, float y, float w, float h,
                          float ux, float uy, float uw, float uh, float mode, float alpha) {
    if (w < 1.0f || h < 1.0f || !srv) return;
    DrawCB cb = { ux, uy, uw, uh, mode, alpha, 0.0f, 0.0f };
    ID3D11DeviceContext_UpdateSubresource(g_ctx, (ID3D11Resource *)g_cb, 0, NULL, &cb, 0, 0);
    D3D11_VIEWPORT vp = { x, y, w, h, 0.0f, 1.0f };
    ID3D11DeviceContext_RSSetViewports(g_ctx, 1, &vp);
    ID3D11DeviceContext_PSSetShaderResources(g_ctx, 0, 1, &srv);
    ID3D11DeviceContext_Draw(g_ctx, 3, 0);
    ID3D11ShaderResourceView *none = NULL;
    ID3D11DeviceContext_PSSetShaderResources(g_ctx, 0, 1, &none);
}

static void draw_safe_box(RECT r, float alpha) {
    if (r.right - r.left < 4 || r.bottom - r.top < 4 || !g_white_tex.srv) return;
    float bf[4] = { 0, 0, 0, 0 };
    ID3D11DeviceContext_OMSetBlendState(g_ctx, g_blend_alpha, bf, 0xFFFFFFFFu);
    float x = (float)r.left, y = (float)r.top;
    float w = (float)(r.right - r.left), h = (float)(r.bottom - r.top);
    draw_quad_tex(g_white_tex.srv, x, y, w, 1.0f, 0, 0, 1, 1, 2.0f, alpha);
    draw_quad_tex(g_white_tex.srv, x, y + h - 1.0f, w, 1.0f, 0, 0, 1, 1, 2.0f, alpha);
    draw_quad_tex(g_white_tex.srv, x, y + 1.0f, 1.0f, h - 2.0f, 0, 0, 1, 1, 2.0f, alpha);
    draw_quad_tex(g_white_tex.srv, x + w - 1.0f, y + 1.0f, 1.0f, h - 2.0f, 0, 0, 1, 1, 2.0f, alpha);
    ID3D11DeviceContext_OMSetBlendState(g_ctx, NULL, bf, 0xFFFFFFFFu);
}

static void update_header_texture(TileNode *t) {
    t->hdr_dirty = false;
    LONG w = t->hdr_rc.right - t->hdr_rc.left;
    LONG h = t->hdr_rc.bottom - t->hdr_rc.top;
    if (w <= 4 || h <= 4 || (t->tag[0] == '\0' && t->name[0] == '\0')) {
        drop_gpu_tex(&t->hdr_tex);
        return;
    }
    if (w > 4096) w = 4096;
    if (h > 128) h = 128;

    BITMAPINFO bi;
    memset(&bi, 0, sizeof(bi));
    bi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;

    void *bits = NULL;
    HDC dc = CreateCompatibleDC(NULL);
    HBITMAP bm = dc ? CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0) : NULL;
    if (dc && bm && bits && ensure_gpu_tex(&t->hdr_tex, (UINT)w, (UINT)h)) {
        HGDIOBJ old_bm = SelectObject(dc, bm);
        RECT full = { 0, 0, w, h };
        SetBkColor(dc, RGB(11, 11, 12));
        ExtTextOutW(dc, 0, 0, ETO_OPAQUE, &full, NULL, 0, NULL);
        SetBkMode(dc, TRANSPARENT);

        double sc = current_scale();
        int pad_x = (int)lround(2.0 * sc);
        int cur_x = pad_x;

        if (t->tag[0] != '\0') {
            WCHAR wtag[STR_TAG_CAP];
            if (utf8_to_wide(t->tag, strlen(t->tag), wtag, STR_TAG_CAP)) {
                int fh = -(int)lround(11.0 * sc);
                HFONT f = CreateFontW(
                    fh, 0, 0, 0,
                    (t->flags & ISOPROJ_TILE_MONO_TAG) ? FW_MEDIUM : FW_SEMIBOLD,
                    FALSE, FALSE, FALSE, DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
                    DEFAULT_PITCH, (t->flags & ISOPROJ_TILE_MONO_TAG) ? L"Consolas" : L"Segoe UI");
                if (f) {
                    HGDIOBJ old_f = SelectObject(dc, f);
                    COLORREF tc = (t->tally == ISOPROJ_TALLY_PROGRAM) ? RGB(255, 77, 67)
                                : (t->tally == ISOPROJ_TALLY_PREVIEW) ? RGB(61, 203, 99)
                                : RGB(187, 187, 187);
                    SetTextColor(dc, tc);
                    RECT tr = { cur_x, 0, w - pad_x, h };
                    RECT mr = tr;
                    DrawTextW(dc, wtag, -1, &mr, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_CALCRECT);
                    DrawTextW(dc, wtag, -1, &tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                    cur_x = mr.right + (int)lround(7.0 * sc);
                    SelectObject(dc, old_f);
                    DeleteObject(f);
                }
            }
        }
        if (t->name[0] != '\0' && cur_x < w - pad_x - 4) {
            WCHAR wname[STR_NAME_CAP];
            if (utf8_to_wide(t->name, strlen(t->name), wname, STR_NAME_CAP)) {
                int fh = -(int)lround(12.5 * sc);
                HFONT f = CreateFontW(
                    fh, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
                    DEFAULT_PITCH, L"Segoe UI");
                if (f) {
                    HGDIOBJ old_f = SelectObject(dc, f);
                    COLORREF nc = (t->flags & ISOPROJ_TILE_MUTED_NAME) ? RGB(138, 138, 143) : RGB(245, 245, 245);
                    SetTextColor(dc, nc);
                    RECT nr = { cur_x, 0, w - pad_x, h };
                    DrawTextW(dc, wname, -1, &nr, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                    SelectObject(dc, old_f);
                    DeleteObject(f);
                }
            }
        }
        GdiFlush();
        ID3D11DeviceContext_UpdateSubresource(g_ctx, (ID3D11Resource *)t->hdr_tex.tex, 0, NULL, bits, (UINT)w * 4u, 0);
        SelectObject(dc, old_bm);
    }
    if (bm) DeleteObject(bm);
    if (dc) DeleteDC(dc);
}

static void update_msg_texture(TileNode *t) {
    t->msg_dirty = false;
    LONG pw = t->pic_rc.right - t->pic_rc.left;
    LONG ph = t->pic_rc.bottom - t->pic_rc.top;
    if (t->msg[0] == '\0' || pw <= 28 || ph <= 24) {
        drop_gpu_tex(&t->msg_tex);
        return;
    }
    LONG w = pw - 24;
    LONG h = ph - 8;
    if (w > 2048) w = 2048;
    if (h > 512) h = 512;

    WCHAR wmsg[STR_MSG_CAP];
    if (!utf8_to_wide(t->msg, strlen(t->msg), wmsg, STR_MSG_CAP)) {
        drop_gpu_tex(&t->msg_tex);
        return;
    }

    BITMAPINFO bi;
    memset(&bi, 0, sizeof(bi));
    bi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;

    void *bits = NULL;
    HDC dc = CreateCompatibleDC(NULL);
    HBITMAP bm = dc ? CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0) : NULL;
    if (dc && bm && bits && ensure_gpu_tex(&t->msg_tex, (UINT)w, (UINT)h)) {
        HGDIOBJ old_bm = SelectObject(dc, bm);
        RECT full = { 0, 0, w, h };
        SetBkColor(dc, RGB(0, 0, 0));
        ExtTextOutW(dc, 0, 0, ETO_OPAQUE, &full, NULL, 0, NULL);
        SetBkMode(dc, TRANSPARENT);
        int fh = -(int)lround(13.0 * current_scale());
        HFONT f = CreateFontW(fh, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
                              OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
                              DEFAULT_PITCH, L"Segoe UI");
        if (f) {
            HGDIOBJ old_f = SelectObject(dc, f);
            SetTextColor(dc, RGB(187, 187, 187));
            RECT mr = { 0, 0, w, h };
            int th = DrawTextW(dc, wmsg, -1, &mr, DT_CENTER | DT_WORDBREAK | DT_CALCRECT);
            int top = (h > th) ? (h - th) / 2 : 0;
            RECT dr = { 0, top, w, h };
            DrawTextW(dc, wmsg, -1, &dr, DT_CENTER | DT_WORDBREAK);
            SelectObject(dc, old_f);
            DeleteObject(f);
        }
        GdiFlush();
        ID3D11DeviceContext_UpdateSubresource(g_ctx, (ID3D11Resource *)t->msg_tex.tex, 0, NULL, bits, (UINT)w * 4u, 0);
        SelectObject(dc, old_bm);
    }
    if (bm) DeleteObject(bm);
    if (dc) DeleteDC(dc);
}

// Returns false if a tile failed to acquire its shared texture (N4 retry or S3 device loss).
static bool sync_tile_video(TileNode *t) {
    if (!t->video_dirty) return true;
    t->video_dirty = false;
    if (t->last_handle == 0 || (t->flags & ISOPROJ_TILE_EMPTY) != 0) {
        t->has_video = false;
        return true;
    }
    IsoProjWinSurface surf;
    if (!isoproj_surface_borrow(t->last_handle, &surf)) {
        t->has_video = false;
        return true;
    }
    if (surf.kind == ISOPROJ_WIN_KIND_SECTION) {
        if (!ensure_gpu_tex_fmt(&t->video_tex, surf.width, surf.height, DXGI_FORMAT_B8G8R8A8_UNORM)) {
            t->video_dirty = true;
            return false;
        }
        ID3D11DeviceContext_UpdateSubresource(
            g_ctx, (ID3D11Resource *)t->video_tex.tex, 0, NULL, surf.section, surf.width * 4u, 0);
        t->has_video = true;
        t->video_swap_rb = !surf.is_bgra;
        t->video_src_w = surf.width;
        t->video_src_h = surf.height;
        return true;
    }
    if (surf.kind == ISOPROJ_WIN_KIND_TEXTURE && surf.tex && surf.key) {
        // N7: Match destination texture format to source DXGI format so CopyResource succeeds for BGRA and RGBA.
        DXGI_FORMAT fmt = surf.is_bgra ? DXGI_FORMAT_B8G8R8A8_UNORM : DXGI_FORMAT_R8G8B8A8_UNORM;
        if (!ensure_gpu_tex_fmt(&t->video_tex, surf.width, surf.height, fmt)) {
            t->video_dirty = true;
            return false;
        }
        HRESULT hr = IDXGIKeyedMutex_AcquireSync(surf.key, 0, 16);
        if (hr == S_OK) {
            ID3D11DeviceContext_CopyResource(
                g_ctx, (ID3D11Resource *)t->video_tex.tex, (ID3D11Resource *)surf.tex);
            HRESULT rhr = IDXGIKeyedMutex_ReleaseSync(surf.key, 0);
            if (FAILED(rhr) && isoproj_win_d3d_is_lost(rhr)) {
                handle_device_lost(rhr);
                return false;
            }
            t->has_video = true;
            t->video_swap_rb = false; // SRV decodes both BGRA8 and RGBA8 to RGB.
            t->video_src_w = surf.width;
            t->video_src_h = surf.height;
            return true;
        }
        if (hr == (HRESULT)WAIT_TIMEOUT) {
            // N4: Keep dirty so the next commit retries without advancing committed_seq.
            t->video_dirty = true;
            return false;
        }
        if (hr == (HRESULT)WAIT_ABANDONED || isoproj_win_d3d_is_lost(hr)) {
            handle_device_lost(hr);
            return false;
        }
        t->video_dirty = true;
        return false;
    }
    return true;
}

// S1/S3/N4: Renders and presents even when minimized (at existing swapchain/window
// size so Cover/blackout always replaces Windows's cached preview and first restored
// frame). Returns true only when all dirty tiles synced and Present/copy succeeded.
static bool render_and_present(bool flush_now) {
    if (!g_hwnd || !g_ctx || !g_dev || g_device_lost) return false;
    if (isoproj_win_d3d_is_lost(S_OK)) {
        handle_device_lost(DXGI_ERROR_DEVICE_REMOVED);
        return false;
    }

    bool iconic = (IsIconic(g_hwnd) != 0);
    RECT cr;
    UINT rw = 0, rh = 0;
    if (!iconic && GetClientRect(g_hwnd, &cr) && cr.right > 0 && cr.bottom > 0) {
        rw = (UINT)cr.right;
        rh = (UINT)cr.bottom;
    } else if (g_swap_w > 0 && g_swap_h > 0) {
        rw = g_swap_w;
        rh = g_swap_h;
    } else {
        EnterCriticalSection(&g_win_cs);
        rw = (g_win_w >= 16u) ? g_win_w : 960u;
        rh = (g_win_h >= 16u) ? g_win_h : 540u;
        LeaveCriticalSection(&g_win_cs);
    }

    if (!resize_swapchain(rw, rh)) return false;

    bool all_synced = true;
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        if (!sync_tile_video(&g_tiles[i])) {
            all_synced = false;
            if (g_device_lost) return false;
        }
    }

    const float bg_mv[4] = { 11.0f / 255.0f, 11.0f / 255.0f, 12.0f / 255.0f, 1.0f };
    const float bg_black[4] = { 0.0f, 0.0f, 0.0f, 1.0f };
    ID3D11DeviceContext_OMSetRenderTargets(g_ctx, 1, &g_rtv, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(g_ctx, g_rtv, g_multiview ? bg_mv : bg_black);

    ID3D11DeviceContext_IASetPrimitiveTopology(g_ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_VSSetShader(g_ctx, g_vs, NULL, 0);
    ID3D11DeviceContext_VSSetConstantBuffers(g_ctx, 0, 1, &g_cb);
    ID3D11DeviceContext_PSSetShader(g_ctx, g_ps, NULL, 0);
    ID3D11DeviceContext_PSSetConstantBuffers(g_ctx, 0, 1, &g_cb);
    ID3D11DeviceContext_PSSetSamplers(g_ctx, 0, 1, &g_sampler);

    int border_thick = (int)lround(2.0 * current_scale());
    if (border_thick < 1) border_thick = 1;

    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & ISOPROJ_TILE_VISIBLE) == 0) continue;
        bool is_empty = (t->flags & ISOPROJ_TILE_EMPTY) != 0;
        draw_rect_solid(t->pic_rc, is_empty ? 0x141414u : 0x000000u);

        LONG pw = t->pic_rc.right - t->pic_rc.left;
        LONG ph = t->pic_rc.bottom - t->pic_rc.top;
        if (!is_empty && t->has_video && t->video_tex.srv && pw > 0 && ph > 0) {
            float top_y = (float)(1.0 - t->uv_y - t->uv_h);
            if (top_y < 0.0f) top_y = 0.0f;
            float sw = (float)(t->uv_w * (double)t->video_src_w);
            float sh = (float)(t->uv_h * (double)t->video_src_h);
            if (sw < 1.0f) sw = (float)t->video_src_w;
            if (sh < 1.0f) sh = (float)t->video_src_h;
            float fit = fminf((float)pw / sw, (float)ph / sh);
            float dw = sw * fit;
            float dh = sh * fit;
            float dx = (float)t->pic_rc.left + ((float)pw - dw) * 0.5f;
            float dy = (float)t->pic_rc.top + ((float)ph - dh) * 0.5f;
            draw_quad_tex(t->video_tex.srv, dx, dy, dw, dh,
                          (float)t->uv_x, top_y, (float)t->uv_w, (float)t->uv_h,
                          t->video_swap_rb ? 1.0f : 0.0f, 1.0f);
        }

        if ((t->flags & ISOPROJ_TILE_SAFE_GUIDES) != 0 && pw > 40 && ph > 40) {
            LONG m5x = (LONG)lround((double)pw * 0.05);
            LONG m5y = (LONG)lround((double)ph * 0.05);
            RECT r5 = { t->pic_rc.left + m5x, t->pic_rc.top + m5y, t->pic_rc.right - m5x, t->pic_rc.bottom - m5y };
            draw_safe_box(r5, 0.16f);
            LONG m10x = (LONG)lround((double)pw * 0.10);
            LONG m10y = (LONG)lround((double)ph * 0.10);
            RECT r10 = { t->pic_rc.left + m10x, t->pic_rc.top + m10y, t->pic_rc.right - m10x, t->pic_rc.bottom - m10y };
            draw_safe_box(r10, 0.10f);
        }

        if (t->tally != ISOPROJ_TALLY_NONE) {
            uint32_t col = (t->tally == ISOPROJ_TALLY_PROGRAM) ? 0xFF4D43u
                         : (t->tally == ISOPROJ_TALLY_PREVIEW) ? 0x3DCB63u
                         : 0x242424u;
            draw_border_solid(t->pic_rc, (t->tally >= ISOPROJ_TALLY_PREVIEW) ? border_thick : 1, col);
        }

        if ((t->flags & ISOPROJ_TILE_HEADER) != 0) {
            if (t->hdr_dirty) update_header_texture(t);
            if (t->hdr_tex.srv) {
                draw_quad_tex(t->hdr_tex.srv,
                              (float)t->hdr_rc.left, (float)t->hdr_rc.top,
                              (float)(t->hdr_rc.right - t->hdr_rc.left),
                              (float)(t->hdr_rc.bottom - t->hdr_rc.top),
                              0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 1.0f);
            }
        }

        if (t->msg[0] != '\0') {
            if (t->msg_dirty) update_msg_texture(t);
            if (t->msg_tex.srv) {
                float mx = (float)t->pic_rc.left + ((float)pw - (float)t->msg_tex.w) * 0.5f;
                float my = (float)t->pic_rc.top + ((float)ph - (float)t->msg_tex.h) * 0.5f;
                draw_quad_tex(t->msg_tex.srv, mx, my, (float)t->msg_tex.w, (float)t->msg_tex.h,
                              0.0f, 0.0f, 1.0f, 1.0f, 0.0f, 1.0f);
            }
        }
    }

    if (g_chain) {
        HRESULT hr = IDXGISwapChain1_Present(g_chain, 0, 0);
        if (FAILED(hr)) {
            if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
            return false;
        }
        if (flush_now) ID3D11DeviceContext_Flush(g_ctx);
        if (isoproj_win_d3d_is_lost(S_OK)) {
            handle_device_lost(DXGI_ERROR_DEVICE_REMOVED);
            return false;
        }
        return all_synced;
    }

    if (g_fb_rt && g_fb_stg) {
        ID3D11DeviceContext_CopyResource(g_ctx, (ID3D11Resource *)g_fb_stg, (ID3D11Resource *)g_fb_rt);
        D3D11_MAPPED_SUBRESOURCE map;
        HRESULT hr = ID3D11DeviceContext_Map(g_ctx, (ID3D11Resource *)g_fb_stg, 0, D3D11_MAP_READ, 0, &map);
        if (FAILED(hr)) {
            if (isoproj_win_d3d_is_lost(hr)) handle_device_lost(hr);
            return false;
        }
        EnterCriticalSection(&g_fb_cs);
        if (g_fb_bits && g_fb_w == rw && g_fb_h == rh) {
            size_t row_bytes = (size_t)g_fb_w * 4u;
            for (UINT y = 0; y < g_fb_h; y++) {
                memcpy(g_fb_bits + (size_t)y * row_bytes,
                       (const uint8_t *)map.pData + (size_t)y * map.RowPitch, row_bytes);
            }
            if (!iconic) {
                HDC dc = GetDC(g_hwnd);
                if (dc) {
                    blit_fallback_to_dc_locked(dc);
                    ReleaseDC(g_hwnd, dc);
                }
            }
        }
        LeaveCriticalSection(&g_fb_cs);
        ID3D11DeviceContext_Unmap(g_ctx, (ID3D11Resource *)g_fb_stg, 0);
        return all_synced;
    }
    return false;
}

static void relayout_tiles(void) {
    EnterCriticalSection(&g_win_cs);
    uint32_t win_w = g_win_w;
    uint32_t win_h = g_win_h;
    bool is_fs = g_fullscreen;
    double scale = (g_dpi >= 48u) ? ((double)g_dpi / 96.0) : 1.0;
    LeaveCriticalSection(&g_win_cs);

    double W = (double)win_w / scale;
    double H = (double)win_h / scale;
    double pad = g_multiview ? 12.0 : 0.0;
    double pad_top = (g_multiview && !is_fs) ? 4.0 : pad;
    double gap = g_multiview ? 6.0 : 0.0;
    double head_max = g_multiview ? (H < 420.0 ? 18.0 : 24.0) : 0.0;
    double grid_w = fmax(0.0, W - 2.0 * pad + gap);
    double grid_h = fmax(0.0, H - pad_top - pad + gap);

    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & ISOPROJ_TILE_VISIBLE) == 0) {
            memset(&t->hit_rc, 0, sizeof(t->hit_rc));
            memset(&t->pic_rc, 0, sizeof(t->pic_rc));
            memset(&t->hdr_rc, 0, sizeof(t->hdr_rc));
            t->pic_px_w = t->pic_px_h = 0;
            continue;
        }
        double bx = pad + t->fx * grid_w;
        double by = pad_top + t->fy * grid_h;
        double cw = fmax(0.0, t->fw * grid_w - gap);
        double ch = fmax(0.0, t->fh * grid_h - gap);

        t->hit_rc.left = (LONG)lround(bx * scale);
        t->hit_rc.top = (LONG)lround(by * scale);
        t->hit_rc.right = (LONG)lround((bx + cw) * scale);
        t->hit_rc.bottom = (LONG)lround((by + ch) * scale);

        double head = ((t->flags & ISOPROJ_TILE_HEADER) != 0) ? head_max : 0.0;
        double room = fmax(0.0, ch - head);
        double aspect = (t->aspect > 0.01 && t->aspect < 100.0) ? t->aspect : (16.0 / 9.0);
        double pw = fmin(cw, room * aspect);
        double ph = (aspect > 0.0) ? (pw / aspect) : 0.0;
        double px = bx + (cw - pw) * 0.5;
        double py = by + head + (room - ph) * 0.5;

        RECT npic = {
            (LONG)lround(px * scale),
            (LONG)lround(py * scale),
            (LONG)lround((px + pw) * scale),
            (LONG)lround((py + ph) * scale),
        };
        RECT nhdr = {
            npic.left,
            (LONG)lround((py - head) * scale),
            npic.right,
            npic.top,
        };
        if ((nhdr.right - nhdr.left) != (t->hdr_rc.right - t->hdr_rc.left) ||
            (nhdr.bottom - nhdr.top) != (t->hdr_rc.bottom - t->hdr_rc.top)) {
            t->hdr_dirty = true;
        }
        if ((npic.right - npic.left) != (t->pic_rc.right - t->pic_rc.left) ||
            (npic.bottom - npic.top) != (t->pic_rc.bottom - t->pic_rc.top)) {
            t->msg_dirty = true;
        }
        t->pic_rc = npic;
        t->hdr_rc = nhdr;
        LONG ppx_w = npic.right - npic.left;
        LONG ppx_h = npic.bottom - npic.top;
        t->pic_px_w = (uint32_t)((ppx_w < 16) ? 16 : ppx_w);
        t->pic_px_h = (uint32_t)((ppx_h < 16) ? 16 : ppx_h);
    }

    EnterCriticalSection(&g_hit_cs);
    g_hits_multiview = g_multiview;
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        g_hits[i].hit_rc = g_tiles[i].hit_rc;
        g_hits[i].flags = g_tiles[i].flags;
    }
    LeaveCriticalSection(&g_hit_cs);
}

// --- Dedicated Win32 window thread (S2) ---

static void handle_mouse_click_on_win_thread(int x, int y, uint64_t clicks) {
    POINT pt = { x, y };
    int32_t hit_idx = -1;
    EnterCriticalSection(&g_hit_cs);
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        if ((g_hits[i].flags & ISOPROJ_TILE_VISIBLE) != 0 && PtInRect(&g_hits[i].hit_rc, pt)) {
            hit_idx = (int32_t)i;
            break;
        }
    }
    LeaveCriticalSection(&g_hit_cs);
    if (hit_idx >= 0) push_ev(ISOPROJ_EV_CLICK, (uint64_t)hit_idx, clicks, 0);
}

static LRESULT CALLBACK proj_wndproc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    switch (msg) {
        case WM_APP_SHUTDOWN:
            DestroyWindow(hwnd);
            PostQuitMessage(0);
            return 0;
        case WM_APP_HIDE:
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        case WM_APP_TITLE: {
            WCHAR wt[256];
            EnterCriticalSection(&g_win_cs);
            wcsncpy(wt, g_cmd_title, 255);
            wt[255] = 0;
            LeaveCriticalSection(&g_win_cs);
            SetWindowTextW(hwnd, wt);
            return 0;
        }
        case WM_APP_FRAME: {
            EnterCriticalSection(&g_win_cs);
            bool is_fs = g_fullscreen;
            RECT r = g_cmd_frame;
            LeaveCriticalSection(&g_win_cs);
            if (!is_fs) {
                DWORD style = (DWORD)GetWindowLongPtrW(hwnd, GWL_STYLE);
                DWORD exstyle = (DWORD)GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                AdjustWindowRectEx(&r, style, FALSE, exstyle);
                SetWindowPos(hwnd, NULL, r.left, r.top, r.right - r.left, r.bottom - r.top,
                             SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return 0;
        }
        case WM_APP_FULLSCREEN: {
            EnterCriticalSection(&g_win_cs);
            bool want_on = g_cmd_fs_on;
            RECT mr = g_cmd_fs_rect;
            bool cur_fs = g_fullscreen;
            LeaveCriticalSection(&g_win_cs);

            if (!want_on) {
                if (cur_fs) {
                    EnterCriticalSection(&g_win_cs);
                    g_fullscreen = false;
                    LeaveCriticalSection(&g_win_cs);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, (LONG_PTR)g_saved_style);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (LONG_PTR)g_saved_exstyle);
                    SetWindowPlacement(hwnd, &g_saved_wp);
                    SetWindowPos(hwnd, g_always_on_top ? HWND_TOPMOST : HWND_NOTOPMOST,
                                 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
                }
            } else {
                if (!cur_fs) {
                    g_saved_style = (DWORD)GetWindowLongPtrW(hwnd, GWL_STYLE);
                    g_saved_exstyle = (DWORD)GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    g_saved_wp.length = sizeof(g_saved_wp);
                    GetWindowPlacement(hwnd, &g_saved_wp);
                }
                DWORD fs_style = g_saved_style & ~(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU);
                SetWindowLongPtrW(hwnd, GWL_STYLE, (LONG_PTR)fs_style);
                SetWindowPos(hwnd, g_always_on_top ? HWND_TOPMOST : HWND_TOP,
                             mr.left, mr.top, mr.right - mr.left, mr.bottom - mr.top,
                             SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW);
                EnterCriticalSection(&g_win_cs);
                g_fullscreen = true;
                g_dpi = query_window_dpi(hwnd);
                RECT cr;
                if (GetClientRect(hwnd, &cr) && cr.right > 0 && cr.bottom > 0) {
                    g_win_w = (uint32_t)cr.right;
                    g_win_h = (uint32_t)cr.bottom;
                }
                emit_geometry_locked(ISOPROJ_GEOM_RESIZED | ISOPROJ_GEOM_SCREEN);
                LeaveCriticalSection(&g_win_cs);
            }
            InterlockedExchange(&g_need_repaint, 1);
            if (g_win_ev) SetEvent(g_win_ev);
            return 0;
        }
        case WM_CLOSE:
            push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            return 0;
        case WM_DESTROY:
            if (InterlockedCompareExchange(&g_shutting_down, 0, 0) == 0) {
                push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            }
            PostQuitMessage(0);
            return 0;
        case WM_PAINT: {
            PAINTSTRUCT ps;
            HDC dc = BeginPaint(hwnd, &ps);
            bool blitted = false;
            EnterCriticalSection(&g_fb_cs);
            if (g_fb_bits) {
                blit_fallback_to_dc_locked(dc);
                blitted = true;
            }
            LeaveCriticalSection(&g_fb_cs);
            EndPaint(hwnd, &ps);
            if (!blitted) {
                InterlockedExchange(&g_need_repaint, 1);
                if (g_win_ev) SetEvent(g_win_ev);
            }
            return 0;
        }
        case WM_PRINTCLIENT: {
            EnterCriticalSection(&g_fb_cs);
            bool blitted = false;
            if (g_fb_bits) {
                blit_fallback_to_dc_locked((HDC)wp);
                blitted = true;
            }
            LeaveCriticalSection(&g_fb_cs);
            if (blitted) return 0;
            break;
        }
        case WM_ERASEBKGND:
            return 1;
        case WM_SIZE: {
            EnterCriticalSection(&g_win_cs);
            if (wp == SIZE_MINIMIZED) {
                g_minimized = true;
                emit_visibility_locked(false, true);
                emit_geometry_locked(0);
            } else {
                bool was_min = g_minimized;
                g_minimized = false;
                UINT nw = LOWORD(lp);
                UINT nh = HIWORD(lp);
                if (nw > 0 && nh > 0) {
                    g_win_w = nw;
                    g_win_h = nh;
                    emit_geometry_locked(ISOPROJ_GEOM_RESIZED);
                }
                if (was_min) emit_visibility_locked(true, false);
                InterlockedExchange(&g_need_repaint, 1);
            }
            LeaveCriticalSection(&g_win_cs);
            if (g_win_ev) SetEvent(g_win_ev);
            return 0;
        }
        case WM_MOVE:
            EnterCriticalSection(&g_win_cs);
            if (!g_minimized) emit_geometry_locked(ISOPROJ_GEOM_MOVED);
            LeaveCriticalSection(&g_win_cs);
            return 0;
        case WM_DPICHANGED: {
            UINT ndpi = HIWORD(wp);
            EnterCriticalSection(&g_win_cs);
            if (ndpi >= 48u) g_dpi = ndpi;
            bool is_fs = g_fullscreen;
            LeaveCriticalSection(&g_win_cs);
            const RECT *sug = (const RECT *)lp;
            if (sug && !is_fs) {
                SetWindowPos(hwnd, NULL, sug->left, sug->top,
                             sug->right - sug->left, sug->bottom - sug->top,
                             SWP_NOZORDER | SWP_NOACTIVATE);
            }
            EnterCriticalSection(&g_win_cs);
            emit_geometry_locked(ISOPROJ_GEOM_RESIZED | ISOPROJ_GEOM_SCREEN);
            LeaveCriticalSection(&g_win_cs);
            InterlockedExchange(&g_need_repaint, 1);
            if (g_win_ev) SetEvent(g_win_ev);
            return 0;
        }
        case WM_DISPLAYCHANGE:
            InterlockedExchange(&g_retry_swapchain, 1);
            push_ev(ISOPROJ_EV_DISPLAYS, 0, 0, 0);
            return 0;
        case WM_LBUTTONDOWN:
            handle_mouse_click_on_win_thread((short)LOWORD(lp), (short)HIWORD(lp), 1u);
            return 0;
        case WM_LBUTTONDBLCLK:
            handle_mouse_click_on_win_thread((short)LOWORD(lp), (short)HIWORD(lp), 2u);
            return 0;
        case WM_SETCURSOR:
            if (LOWORD(lp) == HTCLIENT) {
                bool hand = false;
                bool mv = false;
                POINT pt;
                if (GetCursorPos(&pt) && ScreenToClient(hwnd, &pt)) {
                    EnterCriticalSection(&g_hit_cs);
                    mv = g_hits_multiview;
                    if (mv) {
                        for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
                            if ((g_hits[i].flags & (ISOPROJ_TILE_VISIBLE | ISOPROJ_TILE_CLICKABLE)) ==
                                (ISOPROJ_TILE_VISIBLE | ISOPROJ_TILE_CLICKABLE) &&
                                PtInRect(&g_hits[i].hit_rc, pt)) {
                                hand = true;
                                break;
                            }
                        }
                    }
                    LeaveCriticalSection(&g_hit_cs);
                }
                if (mv) {
                    SetCursor(hand ? g_cur_hand : g_cur_arrow);
                    return TRUE;
                }
            }
            break;
        case WM_KEYDOWN: {
            bool repeat = (lp & (1u << 30)) != 0;
            bool ctrl = (GetKeyState(VK_CONTROL) & 0x8000) != 0;
            bool alt = (GetKeyState(VK_MENU) & 0x8000) != 0;
            bool shift = (GetKeyState(VK_SHIFT) & 0x8000) != 0;
            if (repeat) return (wp == VK_ESCAPE) ? 0 : DefWindowProcW(hwnd, msg, wp, lp);
            if (ctrl && !alt && !shift && (wp == 'W' || wp == 'Q')) {
                push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
                return 0;
            }
            if (!ctrl && !alt) {
                if (wp == VK_ESCAPE && !shift) {
                    push_ev(ISOPROJ_EV_KEY_FS, 0, 0, 0);
                    return 0;
                }
                if (wp == 'F') {
                    push_ev(ISOPROJ_EV_KEY_FS, 1, 0, 0);
                    return 0;
                }
                if (wp >= '1' && wp <= '9') {
                    push_ev(ISOPROJ_EV_KEY_SCENE, (uint64_t)(wp - '1'), 0, 0);
                    return 0;
                }
            }
            break;
        }
        default:
            break;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

static DWORD WINAPI win_thread_proc(LPVOID param) {
    WinInitParams *ip = (WinInitParams *)param;
    g_cur_arrow = LoadCursorW(NULL, MAKEINTRESOURCEW(32512));
    g_cur_hand = LoadCursorW(NULL, MAKEINTRESOURCEW(32649));

    HINSTANCE hinst = GetModuleHandleW(NULL);
    WNDCLASSEXW wc;
    memset(&wc, 0, sizeof(wc));
    wc.cbSize = sizeof(wc);
    wc.style = CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS;
    wc.lpfnWndProc = proj_wndproc;
    wc.hInstance = hinst;
    wc.hCursor = g_cur_arrow;
    wc.lpszClassName = L"IsocastProjectorWindow";
    (void)RegisterClassExW(&wc);

    DWORD style = WS_OVERLAPPEDWINDOW;
    DWORD exstyle = WS_EX_APPWINDOW | (ip->always_on_top ? WS_EX_TOPMOST : 0u);
    HWND hwnd = CreateWindowExW(exstyle, L"IsocastProjectorWindow", ip->title, style,
                                ip->x, ip->y, ip->w, ip->h, NULL, NULL, hinst, NULL);
    if (!hwnd) {
        ip->ok = false;
        SetEvent(g_win_ready_ev);
        return 1;
    }

    EnterCriticalSection(&g_win_cs);
    g_hwnd = hwnd;
    g_dpi = query_window_dpi(hwnd);
    RECT cr;
    if (GetClientRect(hwnd, &cr) && cr.right > 0 && cr.bottom > 0) {
        g_win_w = (uint32_t)cr.right;
        g_win_h = (uint32_t)cr.bottom;
    }
    LeaveCriticalSection(&g_win_cs);

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    ip->ok = true;
    SetEvent(g_win_ready_ev);

    MSG m;
    while (GetMessageW(&m, NULL, 0, 0) > 0) {
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }

    EnterCriticalSection(&g_win_cs);
    g_hwnd = NULL;
    LeaveCriticalSection(&g_win_cs);
    return 0;
}

// ============================================================================
// PUBLIC C ABI EXPORTED TO BLOOD (`isoproj_*`)
// ============================================================================

uint32_t isoproj_host_init(
    const uint8_t *title, size_t title_len,
    uint32_t width_pt, uint32_t height_pt,
    uint32_t always_on_top, uint32_t accessory,
    const uint8_t *display, size_t display_len)
{
    (void)accessory;
    if (g_inited) return 1;

    enable_dpi_awareness();
    QueryPerformanceFrequency(&g_qpc_freq);
    if (!g_cs_inited) {
        InitializeCriticalSection(&g_ev_cs);
        InitializeCriticalSection(&g_win_cs);
        InitializeCriticalSection(&g_hit_cs);
        InitializeCriticalSection(&g_fb_cs);
        g_cs_inited = true;
    }

    memset(g_ipc, 0, sizeof(g_ipc));
    for (int i = 0; i < ISOPROJ_MAX_FDS; i++) {
        g_watched[i] = (WatchedSlot){ -1, false, false };
    }
    memset(g_tiles, 0, sizeof(g_tiles));
    memset(g_hits, 0, sizeof(g_hits));
    g_hits_multiview = false;
    g_ev_head = 0;
    g_ev_count = 0;
    g_tx_open = false;
    g_tx_has_surface = false;
    g_tx_has_clear = false;
    g_tx_seq = 0;
    g_committed_seq = 0;
    g_multiview = false;
    g_fullscreen = false;
    g_minimized = false;
    g_last_visible = true;
    g_device_lost = false;
    g_always_on_top = (always_on_top != 0);
    g_win_w = (width_pt >= 160u) ? width_pt : 960u;
    g_win_h = (height_pt >= 90u) ? height_pt : 540u;
    g_dpi = 96;
    InterlockedExchange(&g_need_repaint, 0);
    InterlockedExchange(&g_retry_swapchain, 0);
    InterlockedExchange(&g_shutting_down, 0);

    copy_cstr(g_title, sizeof(g_title), title, title_len);
    if (g_title[0] == '\0') copy_cstr(g_title, sizeof(g_title), (const uint8_t *)"Isocast Projector", 17);

    refresh_monitors();
    char dspec[256];
    copy_cstr(dspec, sizeof(dspec), display, display_len);
    int32_t mi = find_monitor_index(dspec, false);
    if (mi < 0) mi = primary_monitor_index();

    DWORD style = WS_OVERLAPPEDWINDOW;
    DWORD exstyle = WS_EX_APPWINDOW | (g_always_on_top ? WS_EX_TOPMOST : 0u);
    RECT wr = { 0, 0, (LONG)g_win_w, (LONG)g_win_h };
    AdjustWindowRectEx(&wr, style, FALSE, exstyle);
    int ww = wr.right - wr.left;
    int wh = wr.bottom - wr.top;
    int wx = CW_USEDEFAULT, wy = CW_USEDEFAULT;
    if (mi >= 0 && (uint32_t)mi < g_mon_count) {
        RECT work = g_monitors[mi].rc_work;
        if (ww > work.right - work.left) ww = work.right - work.left;
        if (wh > work.bottom - work.top) wh = work.bottom - work.top;
        wx = work.left + ((work.right - work.left) - ww) / 2;
        wy = work.top + ((work.bottom - work.top) - wh) / 2;
    }

    WinInitParams ip;
    memset(&ip, 0, sizeof(ip));
    if (!utf8_to_wide(g_title, strlen(g_title), ip.title, 256)) wcscpy(ip.title, L"Isocast Projector");
    ip.x = wx; ip.y = wy; ip.w = ww; ip.h = wh;
    ip.always_on_top = g_always_on_top;

    g_win_ready_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_win_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!g_win_ready_ev || !g_win_ev) {
        if (g_win_ready_ev) { CloseHandle(g_win_ready_ev); g_win_ready_ev = NULL; }
        if (g_win_ev) { CloseHandle(g_win_ev); g_win_ev = NULL; }
        return 0;
    }

    g_win_tid = 0;
    g_win_thread = CreateThread(NULL, 0, win_thread_proc, &ip, 0, &g_win_tid);
    if (!g_win_thread) {
        CloseHandle(g_win_ready_ev); g_win_ready_ev = NULL;
        CloseHandle(g_win_ev); g_win_ev = NULL;
        return 0;
    }
    (void)WaitForSingleObject(g_win_ready_ev, 5000);
    CloseHandle(g_win_ready_ev);
    g_win_ready_ev = NULL;
    if (!ip.ok || !g_hwnd) {
        isoproj_host_shutdown();
        return 0;
    }

    if (!init_d3d_pipeline()) {
        isoproj_host_shutdown();
        return 0;
    }

    relayout_tiles();
    (void)render_and_present(false);
    g_inited = true;
    EnterCriticalSection(&g_win_cs);
    emit_geometry_locked(ISOPROJ_GEOM_RESIZED);
    LeaveCriticalSection(&g_win_cs);
    return 1;
}

void isoproj_host_shutdown(void) {
    InterlockedExchange(&g_shutting_down, 1);
    stop_stdin_reader();
    for (int i = 0; i < ISOPROJ_MAX_FDS; i++) {
        if (g_ipc[i].used) isoproj_ipc_close(i + 1);
    }
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        drop_gpu_tex(&g_tiles[i].video_tex);
        drop_gpu_tex(&g_tiles[i].hdr_tex);
        drop_gpu_tex(&g_tiles[i].msg_tex);
        memset(&g_tiles[i], 0, sizeof(g_tiles[i]));
    }
    drop_gpu_tex(&g_white_tex);
    if (g_ctx) ID3D11DeviceContext_ClearState(g_ctx);
    DROP_COM(g_blend_alpha);
    DROP_COM(g_cb);
    DROP_COM(g_sampler);
    DROP_COM(g_ps);
    DROP_COM(g_vs);
    DROP_COM(g_rtv);
    DROP_COM(g_chain);
    drop_fallback_rt();
    g_dev = NULL; g_dev1 = NULL; g_ctx = NULL; g_ctx1 = NULL; g_factory = NULL;
    g_swap_w = g_swap_h = 0;
    isoproj_win_d3d_shutdown();

    if (g_win_thread) {
        EnterCriticalSection(&g_win_cs);
        HWND hw = g_hwnd;
        LeaveCriticalSection(&g_win_cs);
        if (hw) {
            // Cancel any open system menu or modal drag/resize loop before closing.
            PostMessageW(hw, WM_CANCELMODE, 0, 0);
            PostMessageW(hw, WM_APP_SHUTDOWN, 0, 0);
        } else if (g_win_tid != 0) {
            PostThreadMessageW(g_win_tid, WM_QUIT, 0, 0);
        }
        (void)WaitForSingleObject(g_win_thread, 2000);
        CloseHandle(g_win_thread);
        g_win_thread = NULL;
        g_win_tid = 0;
    }
    if (g_win_ev) {
        CloseHandle(g_win_ev);
        g_win_ev = NULL;
    }
    g_hwnd = NULL;
    g_inited = false;
}

uint32_t isoproj_host_watch_fd(uint32_t tag, int32_t fd, uint32_t want_read, uint32_t want_write) {
    if (tag >= ISOPROJ_MAX_FDS) return 0;
    if (tag == ISOPROJ_TAG_STDIN) {
        if (want_read) start_stdin_reader();
        g_watched[tag] = (WatchedSlot){ 0, want_read != 0, false };
        return 1;
    }
    if (fd < 1 || fd > ISOPROJ_MAX_FDS || !g_ipc[fd - 1].used) return 0;
    g_watched[tag] = (WatchedSlot){ fd, want_read != 0, want_write != 0 };
    return 1;
}

void isoproj_host_unwatch_fd(uint32_t tag) {
    if (tag >= ISOPROJ_MAX_FDS) return;
    if (tag == ISOPROJ_TAG_STDIN) stop_stdin_reader();
    g_watched[tag] = (WatchedSlot){ -1, false, false };
}

uint32_t isoproj_screen_refresh_hz(void) {
    refresh_monitors();
    int32_t mi = current_monitor_index();
    if (mi >= 0 && (uint32_t)mi < g_mon_count) {
        uint32_t hz = g_monitors[mi].refresh_hz;
        if (hz >= 24u && hz <= 240u) return hz;
    }
    return 60u;
}

uint32_t isoproj_host_wait(
    int64_t timeout_us,
    uint32_t hold_feeds,
    uint64_t *out_masks, size_t out_masks_len,
    uint64_t *out_events, size_t out_events_len)
{
    if (!g_device_lost && g_dev && isoproj_win_d3d_is_lost(S_OK)) {
        handle_device_lost(DXGI_ERROR_DEVICE_REMOVED);
    }
    if (InterlockedExchange(&g_need_repaint, 0) != 0) {
        relayout_tiles();
        g_tx_open = true;
    }
    if (g_tx_open) (void)isoproj_tx_commit(0);

    bool held = (hold_feeds != 0 && timeout_us != 0);
    HANDLE wait_handles[ISOPROJ_MAX_FDS * 2 + 2];
    DWORD nh = 0;

    uint64_t rmask = 0;
    uint64_t wmask = 0;

    EnterCriticalSection(&g_ev_cs);
    bool has_evs = (g_ev_count > 0);
    if (!has_evs && g_win_ev) ResetEvent(g_win_ev);
    LeaveCriticalSection(&g_ev_cs);
    if (!has_evs && g_win_ev) wait_handles[nh++] = g_win_ev;

    for (uint32_t tag = 0; tag < ISOPROJ_MAX_FDS; tag++) {
        WatchedSlot ws = g_watched[tag];
        if (ws.handle < 0) continue;
        if (tag == ISOPROJ_TAG_STDIN) {
            if (ws.want_r && g_stdin_ev) {
                if (WaitForSingleObject(g_stdin_ev, 0) == WAIT_OBJECT_0) {
                    rmask |= (1uLL << tag);
                } else if (nh < ARRAYSIZE(wait_handles)) {
                    wait_handles[nh++] = g_stdin_ev;
                }
            }
            continue;
        }
        WinIpcSlot *s = &g_ipc[ws.handle - 1];
        if (!s->used) continue;
        if (ws.want_r && !(held && tag < ISOPROJ_MAX_TILES)) {
            ipc_poll_read(s);
            if (s->read_pos < s->read_len || s->read_eof || s->read_err) {
                rmask |= (1uLL << tag);
            } else {
                ipc_arm_read(s);
                if (s->read_pos < s->read_len || s->read_eof || s->read_err) {
                    rmask |= (1uLL << tag);
                } else if (s->read_ev && nh < ARRAYSIZE(wait_handles)) {
                    wait_handles[nh++] = s->read_ev;
                }
            }
        }
        if (ws.want_w) {
            ipc_poll_write(s);
            if (!s->write_pending || s->write_err) {
                wmask |= (1uLL << tag);
            } else if (s->write_ev && nh < ARRAYSIZE(wait_handles)) {
                wait_handles[nh++] = s->write_ev;
            }
        }
    }

    if (rmask == 0 && wmask == 0 && !has_evs && timeout_us != 0 &&
        InterlockedCompareExchange(&g_need_repaint, 0, 0) == 0) {
        DWORD ms = INFINITE;
        if (timeout_us > 0) {
            int64_t m = (timeout_us + 999) / 1000;
            ms = (m > 60000) ? 60000u : (DWORD)m;
        }
        // N4: If a previous draw had to wait on AcquireSync, bound sleep to 4 ms for retry.
        if (g_tx_open && (ms == INFINITE || ms > 4u)) ms = 4u;
        if (nh > 0) {
            (void)WaitForMultipleObjectsEx(nh, wait_handles, FALSE, ms, FALSE);
        } else if (ms != INFINITE) {
            Sleep(ms);
        }
    }

    if (InterlockedExchange(&g_need_repaint, 0) != 0) {
        relayout_tiles();
        g_tx_open = true;
    }

    for (uint32_t tag = 0; tag < ISOPROJ_MAX_FDS; tag++) {
        WatchedSlot ws = g_watched[tag];
        if (ws.handle < 0) continue;
        if (tag == ISOPROJ_TAG_STDIN) {
            if (ws.want_r && g_stdin_ev && WaitForSingleObject(g_stdin_ev, 0) == WAIT_OBJECT_0) {
                rmask |= (1uLL << tag);
            }
            continue;
        }
        WinIpcSlot *s = &g_ipc[ws.handle - 1];
        if (!s->used) continue;
        if (ws.want_r) {
            ipc_poll_read(s);
            if (s->read_pos < s->read_len || s->read_eof || s->read_err) {
                rmask |= (1uLL << tag);
            }
        }
        if (ws.want_w) {
            ipc_poll_write(s);
            if (!s->write_pending || s->write_err) {
                wmask |= (1uLL << tag);
            }
        }
    }

    if (out_masks && out_masks_len >= 4) {
        out_masks[0] = rmask;
        out_masks[1] = wmask;
        out_masks[2] = g_committed_seq;
        out_masks[3] = isoproj_now_ns();
    }

    EnterCriticalSection(&g_ev_cs);
    uint32_t cap = out_events ? (uint32_t)(out_events_len / 4u) : 0u;
    uint32_t n = (g_ev_count < cap) ? g_ev_count : cap;
    for (uint32_t i = 0; i < n; i++) {
        HostEv ev = g_evs[g_ev_head];
        g_ev_head = (g_ev_head + 1u) % ISOPROJ_EV_CAP;
        g_ev_count--;
        out_events[i * 4u + 0u] = ev.kind;
        out_events[i * 4u + 1u] = ev.a;
        out_events[i * 4u + 2u] = ev.b;
        out_events[i * 4u + 3u] = ev.c;
    }
    if (g_ev_count == 0 && g_win_ev) ResetEvent(g_win_ev);
    LeaveCriticalSection(&g_ev_cs);
    return n;
}

uint64_t isoproj_window_id(void) {
    return (uint64_t)(uintptr_t)g_hwnd;
}

void isoproj_window_set_title(const uint8_t *title, size_t len) {
    if (!g_hwnd) return;
    char next[256];
    copy_cstr(next, sizeof(next), title, len);
    EnterCriticalSection(&g_win_cs);
    bool same = (strcmp(next, g_title) == 0);
    if (!same) {
        memcpy(g_title, next, sizeof(g_title));
        if (!utf8_to_wide(g_title, strlen(g_title), g_cmd_title, 256)) g_cmd_title[0] = 0;
    }
    LeaveCriticalSection(&g_win_cs);
    if (!same) PostMessageW(g_hwnd, WM_APP_TITLE, 0, 0);
}

void isoproj_window_set_frame(double x, double y, double w, double h) {
    if (!g_hwnd || w < 16.0 || h < 16.0) return;
    double scale = current_scale();
    RECT r = {
        (LONG)lround(x * scale),
        (LONG)lround(y * scale),
        (LONG)lround((x + w) * scale),
        (LONG)lround((y + h) * scale),
    };
    EnterCriticalSection(&g_win_cs);
    bool is_fs = g_fullscreen;
    if (!is_fs) g_cmd_frame = r;
    LeaveCriticalSection(&g_win_cs);
    if (!is_fs) PostMessageW(g_hwnd, WM_APP_FRAME, 0, 0);
}

uint32_t isoproj_window_set_fullscreen(uint32_t on, const uint8_t *display, size_t display_len, uint32_t strict_id) {
    if (!g_hwnd) return 0;
    if (!on) {
        EnterCriticalSection(&g_win_cs);
        g_cmd_fs_on = false;
        LeaveCriticalSection(&g_win_cs);
        PostMessageW(g_hwnd, WM_APP_FULLSCREEN, 0, 0);
        return 1;
    }

    int32_t mi = -1;
    if (display && display_len > 0) {
        char spec[256];
        copy_cstr(spec, sizeof(spec), display, display_len);
        mi = find_monitor_index(spec, strict_id != 0);
        if (mi < 0) return 0;
    } else {
        refresh_monitors();
        mi = current_monitor_index();
        if (mi < 0) return 0;
    }

    EnterCriticalSection(&g_win_cs);
    g_cmd_fs_on = true;
    g_cmd_fs_rect = g_monitors[mi].rc_mon;
    LeaveCriticalSection(&g_win_cs);
    PostMessageW(g_hwnd, WM_APP_FULLSCREEN, 0, 0);
    return 1;
}

uint32_t isoproj_window_has_display(const uint8_t *display, size_t display_len, uint32_t strict_id) {
    char spec[256];
    copy_cstr(spec, sizeof(spec), display, display_len);
    return (find_monitor_index(spec, strict_id != 0) >= 0) ? 1u : 0u;
}

uint32_t isoproj_window_match_display(const uint8_t *display, size_t display_len) {
    if (!g_hwnd || !display || display_len == 0) return 0;
    refresh_monitors();
    int32_t mi = current_monitor_index();
    if (mi < 0 || (uint32_t)mi >= g_mon_count) return 0;
    char spec[256];
    copy_cstr(spec, sizeof(spec), display, display_len);
    const WinMonitor *m = &g_monitors[mi];
    if (ascii_ieq(spec, "main")) return m->primary ? 1u : 0u;
    if (m->dev_id_utf8[0] && ascii_ieq(m->dev_id_utf8, spec)) return 1u;
    if (m->device_utf8[0] && ascii_ieq(m->device_utf8, spec)) return 1u;
    return 0u;
}

uint64_t isoproj_window_pixel_size(void) {
    EnterCriticalSection(&g_win_cs);
    uint32_t pw = (g_win_w < 16u) ? 16u : g_win_w;
    uint32_t ph = (g_win_h < 16u) ? 16u : g_win_h;
    LeaveCriticalSection(&g_win_cs);
    return ((uint64_t)pw << 32) | (uint64_t)ph;
}

uint32_t isoproj_window_get_placement(double *out_rect, size_t rect_len, uint8_t *out_disp, size_t disp_len) {
    if (!g_hwnd || !out_rect || rect_len < 6) return 0;
    RECT cr;
    POINT org = { 0, 0 };
    if (!GetClientRect(g_hwnd, &cr)) return 0;
    ClientToScreen(g_hwnd, &org);
    EnterCriticalSection(&g_win_cs);
    double scale = (g_dpi >= 48u) ? ((double)g_dpi / 96.0) : 1.0;
    bool is_fs = g_fullscreen;
    LeaveCriticalSection(&g_win_cs);
    out_rect[0] = (double)org.x / scale;
    out_rect[1] = (double)org.y / scale;
    out_rect[2] = (double)cr.right / scale;
    out_rect[3] = (double)cr.bottom / scale;
    out_rect[4] = is_fs ? 1.0 : 0.0;
    out_rect[5] = IsIconic(g_hwnd) ? 1.0 : 0.0;

    if (!out_disp || disp_len == 0) return 0;
    refresh_monitors();
    int32_t mi = current_monitor_index();
    if (mi < 0 || (uint32_t)mi >= g_mon_count) return 0;
    const char *id = g_monitors[mi].dev_id_utf8[0] ? g_monitors[mi].dev_id_utf8 : g_monitors[mi].device_utf8;
    size_t n = strlen(id);
    // S6: Never return a truncated display id.
    if (n > disp_len) return 0;
    memcpy(out_disp, id, n);
    return (uint32_t)n;
}

void isoproj_set_multiview(uint32_t on) {
    bool want = (on != 0);
    if (want != g_multiview) {
        g_multiview = want;
        g_tx_open = true;
    }
}

void isoproj_tile_config(
    uint32_t idx,
    double fx, double fy, double fw, double fh,
    double aspect,
    uint32_t flags,
    uint32_t tally,
    const uint8_t *tag, size_t tag_len,
    const uint8_t *name, size_t name_len)
{
    if (idx >= ISOPROJ_MAX_TILES) return;
    TileNode *t = &g_tiles[idx];
    t->fx = fx; t->fy = fy; t->fw = fw; t->fh = fh;
    t->aspect = aspect;

    char next_tag[STR_TAG_CAP];
    char next_name[STR_NAME_CAP];
    copy_cstr(next_tag, sizeof(next_tag), tag, tag_len);
    copy_cstr(next_name, sizeof(next_name), name, name_len);

    if (t->flags != flags || t->tally != tally ||
        strcmp(t->tag, next_tag) != 0 || strcmp(t->name, next_name) != 0) {
        t->hdr_dirty = true;
    }
    t->flags = flags;
    t->tally = tally;
    memcpy(t->tag, next_tag, sizeof(t->tag));
    memcpy(t->name, next_name, sizeof(t->name));

    bool vis = (flags & ISOPROJ_TILE_VISIBLE) != 0;
    bool empty = (flags & ISOPROJ_TILE_EMPTY) != 0;
    if ((!vis || empty) && (t->last_handle != 0 || t->has_video)) {
        t->last_handle = 0;
        t->has_video = false;
        t->video_dirty = true;
        g_tx_has_surface = true;
        g_tx_has_clear = true;
    }
    g_tx_open = true;
}

void isoproj_tile_set_aspect(uint32_t idx, double aspect) {
    if (idx >= ISOPROJ_MAX_TILES || !(aspect > 0.01 && aspect < 100.0)) return;
    TileNode *t = &g_tiles[idx];
    if (fabs(t->aspect - aspect) < 0.0005) return;
    t->aspect = aspect;
    relayout_tiles();
    g_tx_open = true;
}

void isoproj_tile_set_message(uint32_t idx, const uint8_t *msg, size_t msg_len) {
    if (idx >= ISOPROJ_MAX_TILES) return;
    TileNode *t = &g_tiles[idx];
    char next[STR_MSG_CAP];
    copy_cstr(next, sizeof(next), msg, msg_len);
    if (strcmp(t->msg, next) == 0) return;
    memcpy(t->msg, next, sizeof(t->msg));
    t->msg_dirty = true;
    g_tx_open = true;
}

void isoproj_tile_set_surface_rect(uint32_t idx, uint32_t handle,
                                   double ux, double uy, double uw, double uh) {
    if (idx >= ISOPROJ_MAX_TILES) return;
    TileNode *t = &g_tiles[idx];
    if (handle == 0) {
        if (t->last_handle != 0 || t->has_video) {
            t->last_handle = 0;
            t->has_video = false;
            t->video_dirty = true;
            t->uv_x = 0.0; t->uv_y = 0.0; t->uv_w = 1.0; t->uv_h = 1.0;
            g_tx_open = true;
            g_tx_has_surface = true;
            g_tx_has_clear = true;
        }
        return;
    }
    IsoProjWinSurface check;
    if (!isoproj_surface_borrow(handle, &check)) return;
    t->last_handle = handle;
    t->uv_x = ux; t->uv_y = uy; t->uv_w = uw; t->uv_h = uh;
    t->video_dirty = true;
    g_tx_open = true;
    g_tx_has_surface = true;
}

void isoproj_tile_set_surface(uint32_t idx, uint32_t handle) {
    isoproj_tile_set_surface_rect(idx, handle, 0.0, 0.0, 1.0, 1.0);
}

void isoproj_relayout(void) {
    relayout_tiles();
    g_tx_open = true;
}

uint64_t isoproj_tile_pixel_size(uint32_t idx) {
    if (idx >= ISOPROJ_MAX_TILES) return 0;
    return ((uint64_t)g_tiles[idx].pic_px_w << 32) | (uint64_t)g_tiles[idx].pic_px_h;
}

uint32_t isoproj_tx_pending(void) {
    return g_tx_open ? (g_tx_has_clear ? 2u : 1u) : 0u;
}

uint64_t isoproj_tx_commit(uint32_t flush_now) {
    if (!g_tx_open && !flush_now) return g_tx_seq;
    bool had_surface = g_tx_has_surface;
    bool had_clear = g_tx_has_clear;
    g_tx_open = false;
    g_tx_has_surface = false;
    g_tx_has_clear = false;

    if (!render_and_present(flush_now != 0 || had_clear)) {
        // S1/S3/N4: Never advance committed_seq if nothing was presented or a tile missed sync.
        if (!g_device_lost) {
            g_tx_open = true;
            g_tx_has_surface = had_surface;
            g_tx_has_clear = had_clear;
        }
        return g_tx_seq;
    }
    if (had_surface) {
        g_tx_seq++;
        g_committed_seq = g_tx_seq;
    }
    return g_tx_seq;
}

uint64_t isoproj_committed_seq(void) {
    return g_committed_seq;
}