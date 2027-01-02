// Windows global hotkeys: thread-owned RegisterHotKey (no keyboard hook).
// A dedicated Win32 message thread wakes on WM_HOTKEY and only polls
// GetAsyncKeyState every 10 ms while a hold binding (PTT/PTM) is down.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <process.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern uint64_t blood_wasapi_now(void);

#ifndef MOD_NOREPEAT
#define MOD_NOREPEAT 0x4000
#endif
#ifndef MAPVK_VSC_TO_VK_EX
#define MAPVK_VSC_TO_VK_EX 3
#endif
#ifndef VK_OEM_NEC_EQUAL
#define VK_OEM_NEC_EQUAL 0x92
#endif
#ifndef ERROR_HOTKEY_ALREADY_REGISTERED
#define ERROR_HOTKEY_ALREADY_REGISTERED 1409L
#endif
#ifndef ERROR_REQUIRES_INTERACTIVE_WINDOWSTATION
#define ERROR_REQUIRES_INTERACTIVE_WINDOWSTATION 1459L
#endif

enum {
    ISO_HK_MAX_KEYS = 256,
    ISO_HK_RING_CAP = 256,
    ISO_HK_WARN_CAP = 32,
};

typedef struct {
    char binding[128];
    char canonical[128];
    char key[64];
    uint32_t modifiers;
    bool hold;
    bool cover;
    bool cover_on;
} IsoWinKey;

typedef struct {
    char binding[128];
    uint64_t generation;
    uint64_t at_ticks;
    bool press;
} IsoWinEdge;

typedef struct {
    IsoWinEdge items[ISO_HK_RING_CAP];
    size_t head;
    size_t count;
} IsoWinRing;

typedef struct {
    uint64_t turn;
    uint64_t generation;
    size_t count;
    IsoWinKey keys[ISO_HK_MAX_KEYS];
} IsoWinReq;

typedef struct {
    IsoWinKey key;
    UINT vk;
    bool down;
    bool just_pressed;
    bool warned_immediate_release;
} IsoWinGrab;

typedef struct {
    char binding[128];
    bool global;
    bool has_warning;
    char warning[384];
} IsoWinReg;

typedef struct {
    char *buf;
    size_t len;
    size_t cap;
    bool overflow;
} JsonBuf;

static void jb_init(JsonBuf *j, char *buf, size_t cap) {
    j->buf = buf;
    j->len = 0;
    j->cap = cap;
    j->overflow = false;
    if (cap > 0) buf[0] = '\0';
}

static void jb_raw(JsonBuf *j, const char *s, size_t n) {
    if (j->overflow || n + 1 > j->cap - j->len) {
        j->overflow = true;
        return;
    }
    memcpy(j->buf + j->len, s, n);
    j->len += n;
    j->buf[j->len] = '\0';
}

static void jb_lit(JsonBuf *j, const char *s) { jb_raw(j, s, strlen(s)); }

static void jb_u64(JsonBuf *j, uint64_t v) {
    char tmp[32];
    int n = snprintf(tmp, sizeof(tmp), "%llu", (unsigned long long)v);
    if (n > 0) jb_raw(j, tmp, (size_t)n);
}

static void jb_str(JsonBuf *j, const char *s) {
    jb_raw(j, "\"", 1);
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        unsigned char c = *p;
        if (c == '"') jb_raw(j, "\\\"", 2);
        else if (c == '\\') jb_raw(j, "\\\\", 2);
        else if (c == '\n') jb_raw(j, "\\n", 2);
        else if (c == '\r') jb_raw(j, "\\r", 2);
        else if (c == '\t') jb_raw(j, "\\t", 2);
        else if (c < 0x20) {
            char esc[8];
            int n = snprintf(esc, sizeof(esc), "\\u%04x", (unsigned)c);
            if (n > 0) jb_raw(j, esc, (size_t)n);
        } else {
            jb_raw(j, (const char *)p, 1);
        }
    }
    jb_raw(j, "\"", 1);
}

static void jb_regs(JsonBuf *j, const IsoWinReg *regs, size_t count) {
    jb_lit(j, "[");
    for (size_t i = 0; i < count; ++i) {
        if (i > 0) jb_lit(j, ",");
        jb_lit(j, "{\"binding\":");
        jb_str(j, regs[i].binding);
        jb_lit(j, ",\"global\":");
        jb_lit(j, regs[i].global ? "true" : "false");
        jb_lit(j, ",\"warning\":");
        if (regs[i].has_warning) jb_str(j, regs[i].warning);
        else jb_lit(j, "null");
        jb_lit(j, "}");
    }
    jb_lit(j, "]");
}

// Minimal strict JSON scanner for hotkeys_replace payload produced by global_keys.blood.
typedef struct {
    const char *s;
    size_t len;
    size_t pos;
} JsonScan;

static void js_ws(JsonScan *p) {
    while (p->pos < p->len) {
        char c = p->s[p->pos];
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n') p->pos++;
        else break;
    }
}

static bool js_eat(JsonScan *p, char ch) {
    js_ws(p);
    if (p->pos < p->len && p->s[p->pos] == ch) {
        p->pos++;
        return true;
    }
    return false;
}

static bool js_str(JsonScan *p, char *out, size_t cap) {
    js_ws(p);
    if (p->pos >= p->len || p->s[p->pos] != '"') return false;
    p->pos++;
    size_t w = 0;
    while (p->pos < p->len) {
        char c = p->s[p->pos++];
        if (c == '"') {
            if (cap > 0) out[w < cap ? w : cap - 1] = '\0';
            return true;
        }
        if (c == '\\') {
            if (p->pos >= p->len) return false;
            char e = p->s[p->pos++];
            switch (e) {
                case '"': c = '"'; break;
                case '\\': c = '\\'; break;
                case '/': c = '/'; break;
                case 'b': c = '\b'; break;
                case 'f': c = '\f'; break;
                case 'n': c = '\n'; break;
                case 'r': c = '\r'; break;
                case 't': c = '\t'; break;
                case 'u': {
                    if (p->pos + 4 > p->len) return false;
                    unsigned cp = 0;
                    for (int k = 0; k < 4; ++k) {
                        char h = p->s[p->pos++];
                        unsigned d = 0;
                        if (h >= '0' && h <= '9') d = (unsigned)(h - '0');
                        else if (h >= 'a' && h <= 'f') d = (unsigned)(h - 'a' + 10);
                        else if (h >= 'A' && h <= 'F') d = (unsigned)(h - 'A' + 10);
                        else return false;
                        cp = (cp << 4) | d;
                    }
                    c = (cp >= 0x20 && cp < 0x7f) ? (char)cp : '?';
                    break;
                }
                default: return false;
            }
        }
        if (w + 1 < cap) out[w++] = c;
    }
    return false;
}

static bool js_u64(JsonScan *p, uint64_t *out) {
    js_ws(p);
    if (p->pos >= p->len || p->s[p->pos] < '0' || p->s[p->pos] > '9') return false;
    uint64_t v = 0;
    while (p->pos < p->len && p->s[p->pos] >= '0' && p->s[p->pos] <= '9') {
        v = v * 10u + (uint64_t)(p->s[p->pos++] - '0');
    }
    *out = v;
    return true;
}

static bool js_bool(JsonScan *p, bool *out) {
    js_ws(p);
    if (p->pos + 4 <= p->len && memcmp(p->s + p->pos, "true", 4) == 0) {
        p->pos += 4;
        *out = true;
        return true;
    }
    if (p->pos + 5 <= p->len && memcmp(p->s + p->pos, "false", 5) == 0) {
        p->pos += 5;
        *out = false;
        return true;
    }
    return false;
}

static bool js_skip(JsonScan *p);
static bool js_skip_container(JsonScan *p, char open, char close) {
    if (!js_eat(p, open)) return false;
    if (js_eat(p, close)) return true;
    for (;;) {
        if (open == '{') {
            char tmp[8];
            if (!js_str(p, tmp, sizeof(tmp)) || !js_eat(p, ':')) return false;
        }
        if (!js_skip(p)) return false;
        if (js_eat(p, ',')) continue;
        return js_eat(p, close);
    }
}

static bool js_skip(JsonScan *p) {
    js_ws(p);
    if (p->pos >= p->len) return false;
    char c = p->s[p->pos];
    if (c == '"') { char tmp[8]; return js_str(p, tmp, sizeof(tmp)); }
    if (c == '{') return js_skip_container(p, '{', '}');
    if (c == '[') return js_skip_container(p, '[', ']');
    if (c == 't' && p->pos + 4 <= p->len && memcmp(p->s + p->pos, "true", 4) == 0) { p->pos += 4; return true; }
    if (c == 'f' && p->pos + 5 <= p->len && memcmp(p->s + p->pos, "false", 5) == 0) { p->pos += 5; return true; }
    if (c == 'n' && p->pos + 4 <= p->len && memcmp(p->s + p->pos, "null", 4) == 0) { p->pos += 4; return true; }
    if (c == '-' || (c >= '0' && c <= '9')) {
        if (c == '-') p->pos++;
        while (p->pos < p->len) {
            char d = p->s[p->pos];
            if ((d >= '0' && d <= '9') || d == '.' || d == 'e' || d == 'E' || d == '+' || d == '-') p->pos++;
            else break;
        }
        return true;
    }
    return false;
}

static bool parse_win_key(JsonScan *p, IsoWinKey *out) {
    memset(out, 0, sizeof(*out));
    if (!js_eat(p, '{')) return false;
    if (js_eat(p, '}')) return true;
    for (;;) {
        char field[32];
        if (!js_str(p, field, sizeof(field)) || !js_eat(p, ':')) return false;
        if (strcmp(field, "binding") == 0) {
            if (!js_str(p, out->binding, sizeof(out->binding))) return false;
        } else if (strcmp(field, "canonical") == 0) {
            if (!js_str(p, out->canonical, sizeof(out->canonical))) return false;
        } else if (strcmp(field, "key") == 0) {
            if (!js_str(p, out->key, sizeof(out->key))) return false;
        } else if (strcmp(field, "modifiers") == 0) {
            uint64_t m = 0;
            if (!js_u64(p, &m)) return false;
            out->modifiers = (uint32_t)m;
        } else if (strcmp(field, "hold") == 0) {
            if (!js_bool(p, &out->hold)) return false;
        } else if (strcmp(field, "cover") == 0) {
            if (!js_bool(p, &out->cover)) return false;
        } else if (strcmp(field, "cover_on") == 0) {
            if (!js_bool(p, &out->cover_on)) return false;
        } else {
            if (!js_skip(p)) return false;
        }
        if (js_eat(p, ',')) continue;
        return js_eat(p, '}');
    }
}

static bool parse_win_req(const uint8_t *json, size_t len, IsoWinReq *req) {
    memset(req, 0, sizeof(*req));
    JsonScan p = { (const char *)json, len, 0 };
    if (!js_eat(&p, '{')) return false;
    if (js_eat(&p, '}')) return true;
    for (;;) {
        char field[32];
        if (!js_str(&p, field, sizeof(field)) || !js_eat(&p, ':')) return false;
        if (strcmp(field, "generation") == 0) {
            if (!js_u64(&p, &req->generation)) return false;
        } else if (strcmp(field, "keys") == 0) {
            if (!js_eat(&p, '[')) return false;
            if (!js_eat(&p, ']')) {
                for (;;) {
                    IsoWinKey k;
                    if (!parse_win_key(&p, &k)) return false;
                    if (req->count < ISO_HK_MAX_KEYS) req->keys[req->count++] = k;
                    if (js_eat(&p, ',')) continue;
                    if (!js_eat(&p, ']')) return false;
                    break;
                }
            }
        } else {
            if (!js_skip(&p)) return false;
        }
        if (js_eat(&p, ',')) continue;
        return js_eat(&p, '}');
    }
}

// Synchronization state.
static INIT_ONCE g_init_once = INIT_ONCE_STATIC_INIT;
static CRITICAL_SECTION g_cs;
static CONDITION_VARIABLE g_cv;
static HANDLE g_wake_event = NULL;
static HANDLE g_worker = NULL;

static bool g_dirty = false;
static bool g_shutdown = false;
static bool g_has_req = false;
static IsoWinReq g_pending_req;
static uint64_t g_turn = 0;
static uint64_t g_current_gen = 0;

static bool g_has_settled = false;
static uint64_t g_settled_gen = 0;
static bool g_settled_retryable = false;
static size_t g_settled_count = 0;
static IsoWinReg g_settled_regs[ISO_HK_MAX_KEYS];

static IsoWinRing g_urgent = {0};
static IsoWinRing g_ordinary = {0};
static bool g_urgent_overflow = false;
static bool g_pending_cover_on = false;
static bool g_overflow = false;
static char g_warnings[ISO_HK_WARN_CAP][512];
static size_t g_warn_count = 0;

static BOOL CALLBACK init_sync_cb(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    InitializeCriticalSection(&g_cs);
    InitializeConditionVariable(&g_cv);
    return TRUE;
}

static void ensure_sync(void) {
    InitOnceExecuteOnce(&g_init_once, init_sync_cb, NULL, NULL);
}

static void wake_waiter_locked(void) {
    g_dirty = true;
    WakeAllConditionVariable(&g_cv);
}

static void push_edge(const char *binding, uint64_t generation, bool press, bool cover, bool cover_on) {
    uint64_t at_ticks = blood_wasapi_now();
    EnterCriticalSection(&g_cs);
    bool is_live_cover_on = press && cover_on && generation == g_current_gen;
    IsoWinRing *ring = cover ? &g_urgent : &g_ordinary;
    if (ring->count >= ISO_HK_RING_CAP) {
        if (cover) {
            if (is_live_cover_on) g_pending_cover_on = true;
            g_urgent_overflow = true;
        } else {
            g_overflow = true;
        }
    } else {
        size_t idx = (ring->head + ring->count) % ISO_HK_RING_CAP;
        IsoWinEdge *slot = &ring->items[idx];
        snprintf(slot->binding, sizeof(slot->binding), "%s", binding);
        slot->generation = generation;
        slot->at_ticks = at_ticks;
        slot->press = press;
        ring->count += 1;
    }
    wake_waiter_locked();
    LeaveCriticalSection(&g_cs);
}

static void push_warning(const char *msg) {
    EnterCriticalSection(&g_cs);
    if (g_warn_count < ISO_HK_WARN_CAP) {
        snprintf(g_warnings[g_warn_count++], sizeof(g_warnings[0]), "%s", msg);
    }
    wake_waiter_locked();
    LeaveCriticalSection(&g_cs);
}

static HKL active_layout(void) {
    HWND fg = GetForegroundWindow();
    DWORD tid = fg ? GetWindowThreadProcessId(fg, NULL) : 0;
    HKL layout = tid ? GetKeyboardLayout(tid) : NULL;
    return layout ? layout : GetKeyboardLayout(0);
}

static UINT win_scan_code(const char *key) {
    if (key[0] != '\0' && key[1] == '\0') {
        static const struct { UINT base; const char *row; } rows[] = {
            { 0x02u, "1234567890" },
            { 0x10u, "qwertyuiop" },
            { 0x1eu, "asdfghjkl" },
            { 0x2cu, "zxcvbnm" },
        };
        for (size_t r = 0; r < 4; ++r) {
            const char *hit = strchr(rows[r].row, key[0]);
            if (hit) return rows[r].base + (UINT)(hit - rows[r].row);
        }
    }
    if (strcmp(key, "minus") == 0) return 0x0cu;
    if (strcmp(key, "equal") == 0) return 0x0du;
    if (strcmp(key, "left_bracket") == 0) return 0x1au;
    if (strcmp(key, "right_bracket") == 0) return 0x1bu;
    if (strcmp(key, "semicolon") == 0) return 0x27u;
    if (strcmp(key, "quote") == 0) return 0x28u;
    if (strcmp(key, "grave") == 0) return 0x29u;
    if (strcmp(key, "backslash") == 0) return 0x2bu;
    if (strcmp(key, "comma") == 0) return 0x33u;
    if (strcmp(key, "period") == 0) return 0x34u;
    if (strcmp(key, "slash") == 0) return 0x35u;
    return 0u;
}

static UINT win_virtual_key(const char *key, HKL layout) {
    UINT sc = win_scan_code(key);
    if (sc != 0u) {
        return MapVirtualKeyExW(sc, MAPVK_VSC_TO_VK_EX, layout);
    }
    if (key[0] == 'f' && key[1] >= '1' && key[1] <= '9') {
        unsigned n = 0;
        const char *q = key + 1;
        bool ok = true;
        while (*q) {
            if (*q < '0' || *q > '9') { ok = false; break; }
            n = n * 10u + (unsigned)(*q++ - '0');
        }
        if (ok && n >= 1u && n <= 20u) return (UINT)(VK_F1 + n - 1u);
    }
    if (strncmp(key, "numpad_", 7) == 0 && key[7] >= '0' && key[7] <= '9' && key[8] == '\0') {
        return (UINT)(VK_NUMPAD0 + (key[7] - '0'));
    }
    if (strcmp(key, "space") == 0) return VK_SPACE;
    if (strcmp(key, "return") == 0) return VK_RETURN;
    if (strcmp(key, "tab") == 0) return VK_TAB;
    if (strcmp(key, "escape") == 0) return VK_ESCAPE;
    if (strcmp(key, "backspace") == 0) return VK_BACK;
    if (strcmp(key, "delete") == 0) return VK_DELETE;
    if (strcmp(key, "left") == 0) return VK_LEFT;
    if (strcmp(key, "right") == 0) return VK_RIGHT;
    if (strcmp(key, "up") == 0) return VK_UP;
    if (strcmp(key, "down") == 0) return VK_DOWN;
    if (strcmp(key, "home") == 0) return VK_HOME;
    if (strcmp(key, "end") == 0) return VK_END;
    if (strcmp(key, "pageup") == 0) return VK_PRIOR;
    if (strcmp(key, "pagedown") == 0) return VK_NEXT;
    if (strcmp(key, "numpad_decimal") == 0) return VK_DECIMAL;
    if (strcmp(key, "numpad_multiply") == 0) return VK_MULTIPLY;
    if (strcmp(key, "numpad_plus") == 0) return VK_ADD;
    if (strcmp(key, "numpad_clear") == 0) return VK_CLEAR;
    if (strcmp(key, "numpad_divide") == 0) return VK_DIVIDE;
    if (strcmp(key, "numpad_minus") == 0) return VK_SUBTRACT;
    if (strcmp(key, "numpad_equal") == 0) return VK_OEM_NEC_EQUAL;
    if (strcmp(key, "media_play_pause") == 0) return VK_MEDIA_PLAY_PAUSE;
    if (strcmp(key, "media_next") == 0) return VK_MEDIA_NEXT_TRACK;
    if (strcmp(key, "media_previous") == 0) return VK_MEDIA_PREV_TRACK;
    if (strcmp(key, "media_volume_up") == 0) return VK_VOLUME_UP;
    if (strcmp(key, "media_volume_down") == 0) return VK_VOLUME_DOWN;
    if (strcmp(key, "media_mute") == 0) return VK_VOLUME_MUTE;
    // RegisterHotKey cannot distinguish extended Return (keypad Enter).
    return 0u;
}

static UINT win_modifiers(uint32_t bits) {
    UINT mods = 0u;
    if (bits & 1u) mods |= MOD_CONTROL;
    if (bits & 2u) mods |= MOD_ALT;
    if (bits & 4u) mods |= MOD_SHIFT;
    if (bits & 8u) mods |= MOD_WIN;
    return mods;
}

static bool key_down(int vk) {
    return (GetAsyncKeyState(vk) < 0);
}

static bool win_held(UINT vk, uint32_t bits) {
    if (!key_down((int)vk)) return false;
    if ((bits & 1u) && !key_down(VK_CONTROL)) return false;
    if ((bits & 2u) && !key_down(VK_MENU)) return false;
    if ((bits & 4u) && !key_down(VK_SHIFT)) return false;
    if ((bits & 8u) && !key_down(VK_LWIN) && !key_down(VK_RWIN)) return false;
    return true;
}

static void unregister_all(IsoWinGrab *grabs, size_t *grab_count, uint64_t generation) {
    for (size_t i = 0; i < *grab_count; ++i) {
        if (grabs[i].down) {
            push_edge(grabs[i].key.binding, generation, false, grabs[i].key.cover, grabs[i].key.cover_on);
        }
        (void)UnregisterHotKey(NULL, (int)(i + 1));
    }
    *grab_count = 0;
    MSG msg;
    while (PeekMessageW(&msg, NULL, WM_HOTKEY, WM_HOTKEY, PM_REMOVE)) {
        // Drop any stale queued WM_HOTKEY messages from the old profile.
    }
}

static unsigned __stdcall win_hotkey_thread(void *arg) {
    (void)arg;
    IsoWinGrab *grabs = (IsoWinGrab *)calloc(ISO_HK_MAX_KEYS, sizeof(IsoWinGrab));
    IsoWinReg *regs = (IsoWinReg *)calloc(ISO_HK_MAX_KEYS, sizeof(IsoWinReg));
    IsoWinReq *req = (IsoWinReq *)calloc(1, sizeof(IsoWinReq));
    if (!grabs || !regs || !req) {
        free(grabs); free(regs); free(req);
        return 0;
    }
    size_t grab_count = 0;
    uint64_t active_gen = 0;

    for (;;) {
        bool have_req = false;
        bool stop = false;
        EnterCriticalSection(&g_cs);
        ResetEvent(g_wake_event);
        stop = g_shutdown;
        if (!stop && g_has_req) {
            *req = g_pending_req;
            g_has_req = false;
            have_req = true;
        }
        LeaveCriticalSection(&g_cs);

        if (stop) break;

        if (have_req) {
            unregister_all(grabs, &grab_count, active_gen);
            active_gen = req->generation;
            HKL layout = active_layout();
            for (size_t i = 0; i < req->count; ++i) {
                IsoWinReg *r = &regs[i];
                memset(r, 0, sizeof(*r));
                snprintf(r->binding, sizeof(r->binding), "%s", req->keys[i].binding);
                UINT vk = win_virtual_key(req->keys[i].key, layout);
                if (vk != 0u) {
                    int id = (int)(grab_count + 1);
                    if (RegisterHotKey(NULL, id, win_modifiers(req->keys[i].modifiers) | MOD_NOREPEAT, vk)) {
                        r->global = true;
                        IsoWinGrab *g = &grabs[grab_count++];
                        memset(g, 0, sizeof(*g));
                        g->key = req->keys[i];
                        g->vk = vk;
                    } else {
                        DWORD err = GetLastError();
                        const char *why = "choose another key or use focused input";
                        if (err == (DWORD)ERROR_HOTKEY_ALREADY_REGISTERED) {
                            why = "the system or another app owns this chord. Choose another key or use focused input";
                        } else if (err == (DWORD)ERROR_REQUIRES_INTERACTIVE_WINDOWSTATION) {
                            why = "run the daemon in the signed-in desktop session or use focused input";
                        }
                        r->has_warning = true;
                        snprintf(r->warning, sizeof(r->warning),
                            "%s: RegisterHotKey failed (error %lu); %s",
                            req->keys[i].canonical, (unsigned long)err, why);
                    }
                } else {
                    r->has_warning = true;
                    snprintf(r->warning, sizeof(r->warning),
                        "%s: no distinct Windows virtual key for this chord; use focused input",
                        req->keys[i].canonical);
                }
            }
            EnterCriticalSection(&g_cs);
            if (g_turn == req->turn) {
                g_has_settled = true;
                g_settled_gen = req->generation;
                g_settled_retryable = false;
                g_settled_count = req->count;
                memcpy(g_settled_regs, regs, req->count * sizeof(IsoWinReg));
                wake_waiter_locked();
            }
            LeaveCriticalSection(&g_cs);
        }

        DWORD timeout = INFINITE;
        for (size_t i = 0; i < grab_count; ++i) {
            if (grabs[i].down) { timeout = 10u; break; }
        }
        DWORD wake = MsgWaitForMultipleObjectsEx(1, &g_wake_event, timeout, QS_HOTKEY, MWMO_INPUTAVAILABLE);
        if (wake == WAIT_OBJECT_0) continue;
        if (wake == WAIT_FAILED) {
            DWORD werr = GetLastError();
            char warn[256];
            snprintf(warn, sizeof(warn),
                "Windows global hotkey wait failed (error %lu); unregistering hotkeys",
                (unsigned long)werr);
            push_warning(warn);
            // Flip active registrations to global=false, retryable=true so the app
            // restores focused input and a subsequent submit can retry.
            for (size_t i = 0; i < req->count; ++i) {
                memset(&regs[i], 0, sizeof(regs[i]));
                snprintf(regs[i].binding, sizeof(regs[i].binding), "%s", req->keys[i].binding);
                regs[i].global = false;
                regs[i].has_warning = true;
                snprintf(regs[i].warning, sizeof(regs[i].warning),
                    "Windows global hotkey wait failed (error %lu); focused input still works until hotkeys are re-registered",
                    (unsigned long)werr);
            }
            EnterCriticalSection(&g_cs);
            if (g_turn == req->turn && !g_shutdown) {
                g_has_settled = true;
                g_settled_gen = active_gen;
                g_settled_retryable = true;
                g_settled_count = req->count;
                if (req->count > 0) memcpy(g_settled_regs, regs, req->count * sizeof(IsoWinReg));
                wake_waiter_locked();
            }
            LeaveCriticalSection(&g_cs);
            unregister_all(grabs, &grab_count, active_gen);
            // Wait until the next replace or shutdown.
            WaitForSingleObject(g_wake_event, INFINITE);
            continue;
        }

        MSG msg;
        while (PeekMessageW(&msg, NULL, WM_HOTKEY, WM_HOTKEY, PM_REMOVE)) {
            if (msg.wParam == 0 || (size_t)(msg.wParam - 1) >= grab_count) continue;
            IsoWinGrab *g = &grabs[(size_t)(msg.wParam - 1)];
            // MOD_NOREPEAT means a second pulse proves a release happened.
            if (g->down) {
                push_edge(g->key.binding, active_gen, false, g->key.cover, g->key.cover_on);
            }
            push_edge(g->key.binding, active_gen, true, g->key.cover, g->key.cover_on);
            g->down = g->key.hold;
            g->just_pressed = g->key.hold;
            if (!g->down) {
                push_edge(g->key.binding, active_gen, false, g->key.cover, g->key.cover_on);
            }
        }

        for (size_t i = 0; i < grab_count; ++i) {
            IsoWinGrab *g = &grabs[i];
            if (!g->down) continue;
            bool just_pressed = g->just_pressed;
            g->just_pressed = false;
            if (!win_held(g->vk, g->key.modifiers)) {
                if (just_pressed && !g->warned_immediate_release) {
                    g->warned_immediate_release = true;
                    char warn[512];
                    snprintf(warn, sizeof(warn),
                        "Windows hold hotkey %.120s (%.120s) read as released immediately on WM_HOTKEY; an elevated foreground window (UIPI) blocks GetAsyncKeyState, or the key was tapped briefly",
                        g->key.binding, g->key.canonical);
                    push_warning(warn);
                }
                g->down = false;
                push_edge(g->key.binding, active_gen, false, g->key.cover, g->key.cover_on);
            }
        }
    }

    unregister_all(grabs, &grab_count, active_gen);
    free(grabs); free(regs); free(req);
    return 0;
}

static size_t write_settled_fallback(const IsoWinReq *req, const char *why, uint8_t *dst, size_t cap) {
    IsoWinReg *regs = (IsoWinReg *)calloc(req->count > 0 ? req->count : 1, sizeof(IsoWinReg));
    if (!regs) return 0;
    for (size_t i = 0; i < req->count; ++i) {
        snprintf(regs[i].binding, sizeof(regs[i].binding), "%s", req->keys[i].binding);
        regs[i].global = false;
        regs[i].has_warning = true;
        snprintf(regs[i].warning, sizeof(regs[i].warning),
            "%s: global hotkey thread unavailable: %s", req->keys[i].canonical, why);
    }
    JsonBuf jb;
    jb_init(&jb, (char *)dst, cap);
    jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
    jb_u64(&jb, req->generation);
    jb_lit(&jb, ",\"retryable\":false,\"registrations\":");
    jb_regs(&jb, regs, req->count);
    jb_lit(&jb, "}");
    free(regs);
    return jb.overflow ? 0 : jb.len;
}

static size_t handle_replace(const uint8_t *json, size_t len, uint8_t *dst, size_t cap) {
    ensure_sync();
    IsoWinReq *req = (IsoWinReq *)calloc(1, sizeof(IsoWinReq));
    if (!req) return 0;
    if (!parse_win_req(json, len, req)) {
        free(req);
        return 0;
    }

    EnterCriticalSection(&g_cs);
    g_shutdown = false;
    g_turn += 1;
    req->turn = g_turn;
    g_current_gen = req->generation;
    if (req->count == 0 && !g_worker) {
        LeaveCriticalSection(&g_cs);
        JsonBuf jb;
        jb_init(&jb, (char *)dst, cap);
        jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
        jb_u64(&jb, req->generation);
        jb_lit(&jb, ",\"retryable\":false,\"registrations\":[]}");
        free(req);
        return jb.overflow ? 0 : jb.len;
    }
    if (!g_wake_event) {
        g_wake_event = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (!g_wake_event) {
            DWORD err = GetLastError();
            LeaveCriticalSection(&g_cs);
            char why[64];
            snprintf(why, sizeof(why), "CreateEventW failed (%lu)", (unsigned long)err);
            size_t n = write_settled_fallback(req, why, dst, cap);
            free(req);
            return n;
        }
    }
    g_pending_req = *req;
    g_has_req = true;
    SetEvent(g_wake_event);
    if (!g_worker) {
        uintptr_t h = _beginthreadex(NULL, 0, win_hotkey_thread, NULL, 0, NULL);
        if (h == 0) {
            g_has_req = false;
            LeaveCriticalSection(&g_cs);
            size_t n = write_settled_fallback(req, "_beginthreadex failed", dst, cap);
            free(req);
            return n;
        }
        g_worker = (HANDLE)h;
    }
    LeaveCriticalSection(&g_cs);

    JsonBuf jb;
    jb_init(&jb, (char *)dst, cap);
    jb_lit(&jb, "{\"state\":\"waiting\",\"generation\":");
    jb_u64(&jb, req->generation);
    jb_lit(&jb, ",\"pending_block\":true,\"registrations\":[]}");
    free(req);
    return jb.overflow ? 0 : jb.len;
}

static size_t handle_wait(uint8_t *dst, size_t cap) {
    ensure_sync();
    EnterCriticalSection(&g_cs);
    while (!g_dirty && !g_shutdown) {
        SleepConditionVariableCS(&g_cv, &g_cs, INFINITE);
    }
    bool stop = g_shutdown && !g_dirty;
    if (g_dirty) g_dirty = false;
    LeaveCriticalSection(&g_cs);
    const char *msg = stop ? "stop" : "ready";
    size_t n = strlen(msg);
    if (n > cap) return 0;
    memcpy(dst, msg, n);
    return n;
}

static void jb_ring(JsonBuf *jb, const IsoWinRing *ring) {
    jb_lit(jb, "[");
    for (size_t i = 0; i < ring->count; ++i) {
        if (i > 0) jb_lit(jb, ",");
        size_t idx = (ring->head + i) % ISO_HK_RING_CAP;
        const IsoWinEdge *e = &ring->items[idx];
        jb_lit(jb, "{\"binding\":");
        jb_str(jb, e->binding);
        jb_lit(jb, ",\"generation\":");
        jb_u64(jb, e->generation);
        jb_lit(jb, ",\"phase\":");
        jb_lit(jb, e->press ? "\"press\"" : "\"release\"");
        jb_lit(jb, ",\"at_ticks\":");
        jb_u64(jb, e->at_ticks);
        jb_lit(jb, "}");
    }
    jb_lit(jb, "]");
}

static size_t handle_peek(uint8_t *dst, size_t cap) {
    ensure_sync();
    EnterCriticalSection(&g_cs);
    bool anything = g_has_settled || g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    LeaveCriticalSection(&g_cs);
    if (!anything || cap < 1) return 0;
    dst[0] = '1';
    return 1;
}

static size_t handle_poll(uint8_t *dst, size_t cap) {
    ensure_sync();
    EnterCriticalSection(&g_cs);
    bool anything = g_has_settled || g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    if (!anything) {
        LeaveCriticalSection(&g_cs);
        return 0;
    }
    JsonBuf jb;
    jb_init(&jb, (char *)dst, cap);
    jb_lit(&jb, "{\"settled\":");
    if (g_has_settled) {
        jb_lit(&jb, "{\"generation\":");
        jb_u64(&jb, g_settled_gen);
        jb_lit(&jb, ",\"retryable\":");
        jb_lit(&jb, g_settled_retryable ? "true" : "false");
        jb_lit(&jb, ",\"registrations\":");
        jb_regs(&jb, g_settled_regs, g_settled_count);
        jb_lit(&jb, "}");
        g_has_settled = false;
        g_settled_count = 0;
    } else {
        jb_lit(&jb, "null");
    }
    jb_lit(&jb, ",\"urgent_overflow\":");
    jb_lit(&jb, g_urgent_overflow ? "true" : "false");
    jb_lit(&jb, ",\"pending_cover_on\":");
    jb_lit(&jb, g_pending_cover_on ? "true" : "false");
    jb_lit(&jb, ",\"urgent_edges\":");
    jb_ring(&jb, &g_urgent);
    jb_lit(&jb, ",\"overflow\":");
    jb_lit(&jb, g_overflow ? "true" : "false");
    jb_lit(&jb, ",\"edges\":");
    jb_ring(&jb, &g_ordinary);
    jb_lit(&jb, ",\"warnings\":[");
    for (size_t i = 0; i < g_warn_count; ++i) {
        if (i > 0) jb_lit(&jb, ",");
        jb_str(&jb, g_warnings[i]);
    }
    jb_lit(&jb, "]}");

    g_urgent.head = 0; g_urgent.count = 0;
    g_ordinary.head = 0; g_ordinary.count = 0;
    g_urgent_overflow = false;
    g_pending_cover_on = false;
    g_overflow = false;
    g_warn_count = 0;
    LeaveCriticalSection(&g_cs);
    return jb.overflow ? 0 : jb.len;
}

static size_t handle_shutdown(void) {
    ensure_sync();
    HANDLE worker = NULL;
    EnterCriticalSection(&g_cs);
    g_turn += 1;
    g_has_req = false;
    g_shutdown = true;
    if (g_wake_event) SetEvent(g_wake_event);
    worker = g_worker;
    g_worker = NULL;
    WakeAllConditionVariable(&g_cv);
    LeaveCriticalSection(&g_cs);
    bool joined = true;
    if (worker) {
        DWORD wr = WaitForSingleObject(worker, 5000);
        joined = (wr == WAIT_OBJECT_0);
        CloseHandle(worker);
    }
    if (joined) {
        EnterCriticalSection(&g_cs);
        if (g_wake_event) {
            CloseHandle(g_wake_event);
            g_wake_event = NULL;
        }
        LeaveCriticalSection(&g_cs);
    }
    return 0;
}

uint64_t iso_hotkeys_rpc(const uint8_t *name, size_t n, const uint8_t *json, size_t len, uint8_t *dst, size_t capacity) {
    if (n == 15 && memcmp(name, "hotkeys_replace", 15) == 0) {
        return handle_replace(json, len, dst, capacity);
    }
    if (n == 12 && memcmp(name, "hotkeys_wait", 12) == 0) {
        return handle_wait(dst, capacity);
    }
    if (n == 12 && memcmp(name, "hotkeys_peek", 12) == 0) {
        return handle_peek(dst, capacity);
    }
    if (n == 12 && memcmp(name, "hotkeys_poll", 12) == 0) {
        return handle_poll(dst, capacity);
    }
    if (n == 16 && memcmp(name, "hotkeys_shutdown", 16) == 0) {
        return handle_shutdown();
    }
    return 0;
}