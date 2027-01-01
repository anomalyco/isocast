// Linux native window, event-loop, IPC, and compositor shim for isocast-projector.
// Supports Wayland (xdg-shell + wl_shm + optional xdg-decoration) and X11 (XCB +
// optional MIT-SHM & RandR) via runtime dlopen, matching pkg/ui/linux's backend
// order (WAYLAND_DISPLAY first, DISPLAY fallback) with zero external build headers.
// Debian 12 compatible (GLIBC <= 2.36; zero scanf/strtol calls).
#define _GNU_SOURCE
#include "projector_linux.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

enum {
    MAX_DISPLAYS = 16,
    WL_SHM_SLOTS = 3,
    STR_TAG_CAP = 64,
    STR_NAME_CAP = 256,
    STR_MSG_CAP = 512,
};

typedef struct {
    uint64_t kind, a, b, c;
} HostEv;

typedef struct {
    int32_t fd;
    bool want_r;
    bool want_w;
} WatchedFd;

typedef struct {
    bool used;
    uint32_t id;
    int32_t x, y;
    uint32_t w, h;
    uint32_t refresh_hz;
    uint32_t scale;
    bool primary;
    char name[64];
    char desc[128];
    void *wl_out; // struct wl_output* on Wayland
    uint32_t xrr_out; // xcb_randr_output_t on X11
} LinuxDisplay;

typedef struct {
    double fx, fy, fw, fh;
    double aspect;
    uint32_t flags;
    uint32_t tally;
    uint32_t last_handle;
    double uv_x, uv_y, uv_w, uv_h;

    // Pixel geometry in framebuffer coordinates (top-left origin).
    int32_t hit_x, hit_y, hit_w, hit_h;
    int32_t pic_x, pic_y, pic_w, pic_h;
    int32_t hdr_x, hdr_y, hdr_w, hdr_h;
    uint32_t pic_px_w, pic_px_h;

    char tag[STR_TAG_CAP];
    char name[STR_NAME_CAP];
    char msg[STR_MSG_CAP];

    // Cached ARGB32 (premultiplied) header & message bitmaps.
    uint32_t *hdr_cache;
    uint32_t hdr_cw, hdr_ch;
    bool hdr_dirty;

    uint32_t *msg_cache;
    uint32_t msg_cw, msg_ch;
    bool msg_dirty;
} TileNode;

typedef enum {
    BACKEND_NONE = 0,
    BACKEND_WAYLAND = 1,
    BACKEND_X11 = 2,
} BackendKind;

// --- Shared global host state ---

static BackendKind g_backend = BACKEND_NONE;
static bool g_inited = false;
static bool g_multiview = false;
static bool g_always_on_top = false;
static bool g_fullscreen = false;
static bool g_minimized = false;
static bool g_last_visible = true;
static uint32_t g_win_w = 960;
static uint32_t g_win_h = 540;
static int32_t g_win_x = 0;
static int32_t g_win_y = 0;
static uint32_t g_scale = 1;
static char g_title[256] = "Isocast Projector";

static TileNode g_tiles[ISOPROJ_MAX_TILES];
static LinuxDisplay g_displays[MAX_DISPLAYS];
static uint32_t g_display_count = 0;
static int32_t g_current_display = -1;

static bool g_tx_open = false;
static bool g_tx_has_surface = false;
static bool g_tx_has_clear = false;
static uint64_t g_tx_seq = 0;
static uint64_t g_committed_seq = 0;

static WatchedFd g_fds[ISOPROJ_MAX_FDS];
static int g_sig_fd = -1;
static HostEv g_evs[ISOPROJ_EV_CAP];
static uint32_t g_ev_head = 0;
static uint32_t g_ev_count = 0;

// Double-click tracking.
static uint64_t g_last_click_ms = 0;
static int32_t g_last_click_x = 0;
static int32_t g_last_click_y = 0;

// Palette (0xAARRGGBB).
static const uint32_t COL_BG = 0xFF0B0B0Cu;
static const uint32_t COL_BLACK = 0xFF000000u;
static const uint32_t COL_PANEL = 0xFF141414u;
static const uint32_t COL_LINE = 0xFF242424u;
static const uint32_t COL_PGM = 0xFFFF4D43u;
static const uint32_t COL_PVW = 0xFF3DCB63u;
static const uint32_t COL_INK = 0xFFF5F5F5u;
static const uint32_t COL_DIM = 0xFFBBBBBBu;
static const uint32_t COL_MUTED = 0xFF8A8A8Fu;

// Forward declarations for backend hooks.
static void relayout_tiles(void);
static bool present_frame(bool flush_now);
static void wl_shutdown(void);
static void x11_shutdown(void);
static void wl_set_title_impl(const char *title);
static void x11_set_title_impl(const char *title);
static bool wl_set_fullscreen_impl(bool on, int32_t disp_idx);
static bool x11_set_fullscreen_impl(bool on, int32_t disp_idx);
static void x11_set_frame_impl(double x, double y, double w, double h);
static bool wl_present_impl(bool flush_now);
static bool x11_present_impl(bool flush_now);
static int wl_display_fd_impl(void);
static int x11_display_fd_impl(void);
static void wl_pump_impl(void);
static void x11_pump_impl(void);
static uint64_t x11_window_id_impl(void);

// --- Monotonic clock & safe ASCII helpers (zero scanf/strtol for GLIBC <= 2.36) ---

uint64_t isoproj_now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000uLL + (uint64_t)ts.tv_nsec;
}

static uint64_t now_ms(void) {
    return isoproj_now_ns() / 1000000uLL;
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

static void copy_cstr(char *dst, size_t cap, const uint8_t *src, size_t len) {
    if (!dst || cap == 0) return;
    if (!src || len == 0) { dst[0] = '\0'; return; }
    size_t n = (len < cap - 1u) ? len : (cap - 1u);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

// --- Event queue ---

static void push_ev(uint64_t kind, uint64_t a, uint64_t b, uint64_t c) {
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
            return;
        }
    }
    if (g_ev_count == ISOPROJ_EV_CAP) {
        if (kind == ISOPROJ_EV_QUIT) {
            uint32_t last = (g_ev_head + g_ev_count - 1u) % ISOPROJ_EV_CAP;
            g_evs[last] = (HostEv){ kind, a, b, c };
        }
        return;
    }
    uint32_t idx = (g_ev_head + g_ev_count) % ISOPROJ_EV_CAP;
    g_evs[idx] = (HostEv){ kind, a, b, c };
    g_ev_count++;
}

static void emit_geometry(uint32_t extra_flags) {
    uint32_t flags = extra_flags;
    if (g_fullscreen) flags |= ISOPROJ_GEOM_FULLSCREEN;
    if (g_minimized) flags |= ISOPROJ_GEOM_MINIMIZED;
    uint64_t sc = (uint64_t)g_scale * 1000uLL;
    push_ev(ISOPROJ_EV_GEOMETRY, (uint64_t)g_win_w, (uint64_t)g_win_h,
            (sc << 32) | (uint64_t)flags);
}

static void emit_visibility(bool visible, bool immediate_away) {
    if (visible != g_last_visible) {
        g_last_visible = visible;
        push_ev(ISOPROJ_EV_VISIBILITY, visible ? 1u : 0u, immediate_away ? 1u : 0u, 0);
    }
}

static void handle_pointer_click(int32_t px, int32_t py) {
    uint64_t t = now_ms();
    int32_t dx = px - g_last_click_x;
    int32_t dy = py - g_last_click_y;
    if (dx < 0) dx = -dx;
    if (dy < 0) dy = -dy;
    uint64_t clicks = (g_last_click_ms > 0 && t - g_last_click_ms <= 400uLL && dx <= 6 && dy <= 6) ? 2u : 1u;
    g_last_click_ms = (clicks == 2u) ? 0 : t;
    g_last_click_x = px;
    g_last_click_y = py;

    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        const TileNode *tn = &g_tiles[i];
        if ((tn->flags & ISOPROJ_TILE_VISIBLE) != 0 &&
            px >= tn->hit_x && px < tn->hit_x + tn->hit_w &&
            py >= tn->hit_y && py < tn->hit_y + tn->hit_h) {
            push_ev(ISOPROJ_EV_CLICK, i, clicks, 0);
            return;
        }
    }
}

static void handle_keysym(uint32_t sym, bool ctrl, bool alt, bool shift, bool super_key, bool repeat) {
    if (repeat) return;
    if ((ctrl || super_key) && !alt && !shift &&
        (sym == 'w' || sym == 'W' || sym == 'q' || sym == 'Q')) {
        push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
        return;
    }
    if (ctrl || alt || super_key) return;
    if (sym == 0xFF1Bu /* XK_Escape */ && !shift) {
        push_ev(ISOPROJ_EV_KEY_FS, 0, 0, 0);
        return;
    }
    if (sym == 'f' || sym == 'F') {
        push_ev(ISOPROJ_EV_KEY_FS, 1, 0, 0);
        return;
    }
    if (sym >= '1' && sym <= '9') {
        push_ev(ISOPROJ_EV_KEY_SCENE, (uint64_t)(sym - '1'), 0, 0);
    }
}

// --- Display lookup matching crates/isocast-rune/src/projectors/window.rs ---

static int32_t primary_display_index(void) {
    int32_t first = -1;
    for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
        if (!g_displays[i].used) continue;
        if (first < 0) first = (int32_t)i;
        if (g_displays[i].primary) return (int32_t)i;
    }
    return first;
}

static int32_t find_display_index(const char *spec, bool strict_id) {
    if (g_display_count == 0) return -1;
    if (!spec || spec[0] == '\0' || ascii_ieq(spec, "main")) {
        return primary_display_index();
    }
    int32_t found = -1;
    for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
        const LinuxDisplay *d = &g_displays[i];
        if (!d->used) continue;
        bool match = (d->name[0] != '\0' && strcmp(d->name, spec) == 0);
        if (!match && !strict_id && d->name[0] != '\0') {
            match = ascii_ieq(d->name, spec);
        }
        if (!match && d->desc[0] != '\0' && strcmp(d->desc, spec) == 0) {
            match = true;
        }
        if (match) {
            if (found >= 0) return -1; // ambiguous
            found = (int32_t)i;
        }
    }
    if (found >= 0 || strict_id) return found;

    // Optional "display-<id>" or numeric index fallback for standalone CLI.
    if (strncmp(spec, "display-", 8) == 0) {
        uint32_t did = 0;
        if (parse_u32_decimal(spec + 8, &did)) {
            for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
                if (g_displays[i].used && g_displays[i].id == did) return (int32_t)i;
            }
        }
    }
    uint32_t idx = 0;
    if (parse_u32_decimal(spec, &idx)) {
        uint32_t seen = 0;
        for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
            if (!g_displays[i].used) continue;
            if (seen == idx) return (int32_t)i;
            seen++;
        }
    }
    return -1;
}

// --- Optional Pango/Cairo dlopen text renderer + 5x7 ASCII bitmap fallback ---

typedef struct _cairo cairo_t;
typedef struct _cairo_surface cairo_surface_t;
typedef struct _PangoLayout PangoLayout;
typedef struct _PangoFontDescription PangoFontDescription;
typedef struct { int x, y, width, height; } PangoRect;

static struct {
    bool tried;
    bool ok;
    cairo_surface_t *(*cairo_image_surface_create_for_data)(unsigned char *, int, int, int, int);
    cairo_t *(*cairo_create)(cairo_surface_t *);
    void (*cairo_destroy)(cairo_t *);
    void (*cairo_surface_flush)(cairo_surface_t *);
    void (*cairo_surface_destroy)(cairo_surface_t *);
    void (*cairo_set_source_rgba)(cairo_t *, double, double, double, double);
    void (*cairo_move_to)(cairo_t *, double, double);
    PangoLayout *(*pango_cairo_create_layout)(cairo_t *);
    void (*pango_cairo_show_layout)(cairo_t *, PangoLayout *);
    PangoFontDescription *(*pango_font_description_from_string)(const char *);
    void (*pango_font_description_free)(PangoFontDescription *);
    void (*pango_layout_set_font_description)(PangoLayout *, const PangoFontDescription *);
    void (*pango_layout_set_text)(PangoLayout *, const char *, int);
    void (*pango_layout_set_width)(PangoLayout *, int);
    void (*pango_layout_set_ellipsize)(PangoLayout *, int);
    void (*pango_layout_set_alignment)(PangoLayout *, int);
    void (*pango_layout_set_wrap)(PangoLayout *, int);
    void (*pango_layout_get_pixel_size)(PangoLayout *, int *, int *);
    void (*g_object_unref)(void *);
} g_text;

static void ensure_text_api(void) {
    if (g_text.tried) return;
    g_text.tried = true;
    void *cr = dlopen("libcairo.so.2", RTLD_LAZY | RTLD_LOCAL);
    void *pg = dlopen("libpango-1.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    void *pc = dlopen("libpangocairo-1.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    void *go = dlopen("libgobject-2.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!cr || !pg || !pc || !go) return;
#define LOAD_SYM(lib, name) do { \
    void *p = dlsym((lib), #name); \
    if (!p) return; \
    memcpy(&g_text.name, &p, sizeof(p)); \
} while (0)
    LOAD_SYM(cr, cairo_image_surface_create_for_data);
    LOAD_SYM(cr, cairo_create);
    LOAD_SYM(cr, cairo_destroy);
    LOAD_SYM(cr, cairo_surface_flush);
    LOAD_SYM(cr, cairo_surface_destroy);
    LOAD_SYM(cr, cairo_set_source_rgba);
    LOAD_SYM(cr, cairo_move_to);
    LOAD_SYM(pc, pango_cairo_create_layout);
    LOAD_SYM(pc, pango_cairo_show_layout);
    LOAD_SYM(pg, pango_font_description_from_string);
    LOAD_SYM(pg, pango_font_description_free);
    LOAD_SYM(pg, pango_layout_set_font_description);
    LOAD_SYM(pg, pango_layout_set_text);
    LOAD_SYM(pg, pango_layout_set_width);
    LOAD_SYM(pg, pango_layout_set_ellipsize);
    LOAD_SYM(pg, pango_layout_set_alignment);
    LOAD_SYM(pg, pango_layout_set_wrap);
    LOAD_SYM(pg, pango_layout_get_pixel_size);
    LOAD_SYM(go, g_object_unref);
#undef LOAD_SYM
    g_text.ok = true;
}

static void cairo_set_hex(cairo_t *cr, uint32_t argb) {
    double a = ((argb >> 24) & 0xFFu) / 255.0;
    double r = ((argb >> 16) & 0xFFu) / 255.0;
    double g = ((argb >> 8) & 0xFFu) / 255.0;
    double b = (argb & 0xFFu) / 255.0;
    g_text.cairo_set_source_rgba(cr, r, g, b, a);
}

// Compact 5x7 uppercase/ASCII bitmap glyphs (7 rows x 5 bits each) used only when
// Pango/Cairo are not installed on a minimal system.
static void glyph5x7(char c, uint8_t rows[7]) {
    if (c >= 'a' && c <= 'z') c = (char)(c - 32);
    static const struct { char ch; uint8_t r[7]; } tbl[] = {
        {'0',{0x0e,0x11,0x13,0x15,0x19,0x11,0x0e}}, {'1',{0x04,0x0c,0x04,0x04,0x04,0x04,0x0e}},
        {'2',{0x0e,0x11,0x01,0x06,0x08,0x10,0x1f}}, {'3',{0x1e,0x01,0x01,0x0e,0x01,0x01,0x1e}},
        {'4',{0x02,0x06,0x0a,0x12,0x1f,0x02,0x02}}, {'5',{0x1f,0x10,0x1e,0x01,0x01,0x11,0x0e}},
        {'6',{0x0e,0x10,0x1e,0x11,0x11,0x11,0x0e}}, {'7',{0x1f,0x01,0x02,0x04,0x08,0x08,0x08}},
        {'8',{0x0e,0x11,0x11,0x0e,0x11,0x11,0x0e}}, {'9',{0x0e,0x11,0x11,0x0f,0x01,0x02,0x0c}},
        {'A',{0x0e,0x11,0x11,0x1f,0x11,0x11,0x11}}, {'B',{0x1e,0x11,0x11,0x1e,0x11,0x11,0x1e}},
        {'C',{0x0e,0x11,0x10,0x10,0x10,0x11,0x0e}}, {'D',{0x1c,0x12,0x11,0x11,0x11,0x12,0x1c}},
        {'E',{0x1f,0x10,0x10,0x1e,0x10,0x10,0x1f}}, {'F',{0x1f,0x10,0x10,0x1e,0x10,0x10,0x10}},
        {'G',{0x0e,0x11,0x10,0x17,0x11,0x11,0x0e}}, {'H',{0x11,0x11,0x11,0x1f,0x11,0x11,0x11}},
        {'I',{0x0e,0x04,0x04,0x04,0x04,0x04,0x0e}}, {'J',{0x07,0x02,0x02,0x02,0x12,0x12,0x0c}},
        {'K',{0x11,0x12,0x14,0x18,0x14,0x12,0x11}}, {'L',{0x10,0x10,0x10,0x10,0x10,0x10,0x1f}},
        {'M',{0x11,0x1b,0x15,0x11,0x11,0x11,0x11}}, {'N',{0x11,0x19,0x15,0x13,0x11,0x11,0x11}},
        {'O',{0x0e,0x11,0x11,0x11,0x11,0x11,0x0e}}, {'P',{0x1e,0x11,0x11,0x1e,0x10,0x10,0x10}},
        {'Q',{0x0e,0x11,0x11,0x11,0x15,0x12,0x0d}}, {'R',{0x1e,0x11,0x11,0x1e,0x14,0x12,0x11}},
        {'S',{0x0f,0x10,0x10,0x0e,0x01,0x01,0x1e}}, {'T',{0x1f,0x04,0x04,0x04,0x04,0x04,0x04}},
        {'U',{0x11,0x11,0x11,0x11,0x11,0x11,0x0e}}, {'V',{0x11,0x11,0x11,0x11,0x11,0x0a,0x04}},
        {'W',{0x11,0x11,0x11,0x15,0x15,0x1b,0x11}}, {'X',{0x11,0x11,0x0a,0x04,0x0a,0x11,0x11}},
        {'Y',{0x11,0x11,0x0a,0x04,0x04,0x04,0x04}}, {'Z',{0x1f,0x01,0x02,0x04,0x08,0x10,0x1f}},
        {'-',{0x00,0x00,0x00,0x1f,0x00,0x00,0x00}}, {'.',{0x00,0x00,0x00,0x00,0x00,0x0c,0x0c}},
        {':',{0x00,0x0c,0x0c,0x00,0x0c,0x0c,0x00}}, {'/',{0x01,0x02,0x02,0x04,0x08,0x08,0x10}},
        {'(',{0x02,0x04,0x08,0x08,0x08,0x04,0x02}}, {')',{0x08,0x04,0x02,0x02,0x02,0x04,0x08}},
        {'_',{0x00,0x00,0x00,0x00,0x00,0x00,0x1f}}, {'!',{0x04,0x04,0x04,0x04,0x04,0x00,0x04}},
        {'?',{0x0e,0x11,0x02,0x04,0x04,0x00,0x04}},
    };
    memset(rows, 0, 7);
    if (c == ' ') return;
    for (size_t i = 0; i < sizeof(tbl) / sizeof(tbl[0]); i++) {
        if (tbl[i].ch == c) { memcpy(rows, tbl[i].r, 7); return; }
    }
}

static int32_t draw_bitmap_str(uint32_t *buf, uint32_t bw, uint32_t bh,
                               int32_t x, int32_t y, int32_t max_x,
                               const char *s, uint32_t col, int32_t sc) {
    if (sc < 1) sc = 1;
    int32_t adv = 6 * sc;
    for (const char *p = s; p && *p; p++) {
        if (x + 5 * sc > max_x) break;
        uint8_t rows[7];
        glyph5x7(*p, rows);
        for (int r = 0; r < 7; r++) {
            for (int c = 0; c < 5; c++) {
                if ((rows[r] & (1u << (4 - c))) == 0) continue;
                for (int sy = 0; sy < sc; sy++) {
                    int32_t py = y + r * sc + sy;
                    if (py < 0 || py >= (int32_t)bh) continue;
                    for (int sx = 0; sx < sc; sx++) {
                        int32_t px = x + c * sc + sx;
                        if (px >= 0 && px < (int32_t)bw) buf[(size_t)py * bw + (size_t)px] = col;
                    }
                }
            }
        }
        x += adv;
    }
    return x;
}

static void render_header_cache(TileNode *t) {
    t->hdr_dirty = false;
    uint32_t w = (t->hdr_w > 0) ? (uint32_t)t->hdr_w : 0u;
    uint32_t h = (t->hdr_h > 0) ? (uint32_t)t->hdr_h : 0u;
    if (w == 0 || h == 0 || (t->tag[0] == '\0' && t->name[0] == '\0')) {
        free(t->hdr_cache);
        t->hdr_cache = NULL;
        t->hdr_cw = t->hdr_ch = 0;
        return;
    }
    if (w != t->hdr_cw || h != t->hdr_ch || !t->hdr_cache) {
        free(t->hdr_cache);
        t->hdr_cache = (uint32_t *)calloc((size_t)w * (size_t)h, sizeof(uint32_t));
        if (!t->hdr_cache) { t->hdr_cw = t->hdr_ch = 0; return; }
        t->hdr_cw = w;
        t->hdr_ch = h;
    } else {
        memset(t->hdr_cache, 0, (size_t)w * (size_t)h * sizeof(uint32_t));
    }

    ensure_text_api();
    if (!g_text.ok) {
        int32_t sc = (g_scale > 0) ? (int32_t)g_scale : 1;
        int32_t y0 = ((int32_t)h - 7 * sc) / 2;
        int32_t x = 2 * sc;
        int32_t max_x = (int32_t)w - 2 * sc;
        uint32_t tc = (t->tally == ISOPROJ_TALLY_PROGRAM) ? COL_PGM
                    : (t->tally == ISOPROJ_TALLY_PREVIEW) ? COL_PVW
                    : COL_DIM;
        uint32_t nc = ((t->flags & ISOPROJ_TILE_MUTED_NAME) != 0) ? COL_MUTED : COL_INK;
        if (t->tag[0] != '\0') {
            x = draw_bitmap_str(t->hdr_cache, w, h, x, y0, max_x, t->tag, tc, sc) + 6 * sc;
        }
        if (t->name[0] != '\0' && x < max_x) {
            (void)draw_bitmap_str(t->hdr_cache, w, h, x, y0, max_x, t->name, nc, sc);
        }
        return;
    }

    cairo_surface_t *surf = g_text.cairo_image_surface_create_for_data(
        (unsigned char *)t->hdr_cache, 0 /* CAIRO_FORMAT_ARGB32 */, (int)w, (int)h, (int)(w * 4u));
    if (!surf) return;
    cairo_t *cr = g_text.cairo_create(surf);
    if (!cr) { g_text.cairo_surface_destroy(surf); return; }

    int x0 = (int)(2 * g_scale);
    int avail = (int)w - x0 * 2;
    if (avail < 4) avail = 4;

    uint32_t tag_col = (t->tally == ISOPROJ_TALLY_PROGRAM) ? COL_PGM
                     : (t->tally == ISOPROJ_TALLY_PREVIEW) ? COL_PVW
                     : COL_DIM;
    uint32_t name_col = ((t->flags & ISOPROJ_TILE_MUTED_NAME) != 0) ? COL_MUTED : COL_INK;

    int nx = x0;
    if (t->tag[0] != '\0') {
        char fbuf[64];
        int pt = (int)lround(9.5 * (double)g_scale);
        if (pt < 8) pt = 8;
        snprintf(fbuf, sizeof(fbuf), "%s %dpx",
                 (t->flags & ISOPROJ_TILE_MONO_TAG) ? "Monospace Medium" : "Sans SemiBold", pt);
        PangoLayout *ly = g_text.pango_cairo_create_layout(cr);
        PangoFontDescription *fd = g_text.pango_font_description_from_string(fbuf);
        if (ly && fd) {
            g_text.pango_layout_set_font_description(ly, fd);
            g_text.pango_layout_set_text(ly, t->tag, -1);
            g_text.pango_layout_set_width(ly, avail * 1024);
            g_text.pango_layout_set_ellipsize(ly, 3 /* PANGO_ELLIPSIZE_END */);
            int tw = 0, th = 0;
            g_text.pango_layout_get_pixel_size(ly, &tw, &th);
            double ty = ((double)h - (double)th) * 0.5;
            if (ty < 0.0) ty = 0.0;
            cairo_set_hex(cr, tag_col);
            g_text.cairo_move_to(cr, (double)x0, ty);
            g_text.pango_cairo_show_layout(cr, ly);
            nx = x0 + tw + (int)(7 * g_scale);
        }
        if (fd) g_text.pango_font_description_free(fd);
        if (ly) g_text.g_object_unref(ly);
    }

    int nw = (int)w - x0 - nx;
    if (t->name[0] != '\0' && nw > 4) {
        char fbuf[64];
        int pt = (int)lround(11.0 * (double)g_scale);
        if (pt < 9) pt = 9;
        snprintf(fbuf, sizeof(fbuf), "Sans %dpx", pt);
        PangoLayout *ly = g_text.pango_cairo_create_layout(cr);
        PangoFontDescription *fd = g_text.pango_font_description_from_string(fbuf);
        if (ly && fd) {
            g_text.pango_layout_set_font_description(ly, fd);
            g_text.pango_layout_set_text(ly, t->name, -1);
            g_text.pango_layout_set_width(ly, nw * 1024);
            g_text.pango_layout_set_ellipsize(ly, 3 /* PANGO_ELLIPSIZE_END */);
            int tw = 0, th = 0;
            g_text.pango_layout_get_pixel_size(ly, &tw, &th);
            double ty = ((double)h - (double)th) * 0.5;
            if (ty < 0.0) ty = 0.0;
            cairo_set_hex(cr, name_col);
            g_text.cairo_move_to(cr, (double)nx, ty);
            g_text.pango_cairo_show_layout(cr, ly);
        }
        if (fd) g_text.pango_font_description_free(fd);
        if (ly) g_text.g_object_unref(ly);
    }

    g_text.cairo_surface_flush(surf);
    g_text.cairo_destroy(cr);
    g_text.cairo_surface_destroy(surf);
}

static void render_msg_cache(TileNode *t) {
    t->msg_dirty = false;
    if (t->msg[0] == '\0' || t->pic_w <= 24 || t->pic_h <= 20) {
        free(t->msg_cache);
        t->msg_cache = NULL;
        t->msg_cw = t->msg_ch = 0;
        return;
    }
    uint32_t w = (uint32_t)(t->pic_w - 24);
    uint32_t h = (uint32_t)(t->pic_h - 8);
    if (w > 2048u) w = 2048u;
    if (h > 512u) h = 512u;
    if (w != t->msg_cw || h != t->msg_ch || !t->msg_cache) {
        free(t->msg_cache);
        t->msg_cache = (uint32_t *)calloc((size_t)w * (size_t)h, sizeof(uint32_t));
        if (!t->msg_cache) { t->msg_cw = t->msg_ch = 0; return; }
        t->msg_cw = w;
        t->msg_ch = h;
    } else {
        memset(t->msg_cache, 0, (size_t)w * (size_t)h * sizeof(uint32_t));
    }

    ensure_text_api();
    if (!g_text.ok) {
        int32_t sc = (g_scale > 0) ? (int32_t)g_scale : 1;
        int32_t len = (int32_t)strlen(t->msg);
        int32_t tw = len * 6 * sc;
        int32_t x0 = (tw < (int32_t)w) ? (((int32_t)w - tw) / 2) : 0;
        int32_t y0 = ((int32_t)h - 7 * sc) / 2;
        (void)draw_bitmap_str(t->msg_cache, w, h, x0, y0, (int32_t)w, t->msg, COL_DIM, sc);
        return;
    }

    cairo_surface_t *surf = g_text.cairo_image_surface_create_for_data(
        (unsigned char *)t->msg_cache, 0 /* CAIRO_FORMAT_ARGB32 */, (int)w, (int)h, (int)(w * 4u));
    if (!surf) return;
    cairo_t *cr = g_text.cairo_create(surf);
    if (!cr) { g_text.cairo_surface_destroy(surf); return; }

    char fbuf[64];
    int pt = (int)lround(11.5 * (double)g_scale);
    if (pt < 9) pt = 9;
    snprintf(fbuf, sizeof(fbuf), "Sans %dpx", pt);
    PangoLayout *ly = g_text.pango_cairo_create_layout(cr);
    PangoFontDescription *fd = g_text.pango_font_description_from_string(fbuf);
    if (ly && fd) {
        g_text.pango_layout_set_font_description(ly, fd);
        g_text.pango_layout_set_text(ly, t->msg, -1);
        g_text.pango_layout_set_width(ly, (int)w * 1024);
        g_text.pango_layout_set_wrap(ly, 2 /* PANGO_WRAP_WORD_CHAR */);
        g_text.pango_layout_set_alignment(ly, 1 /* PANGO_ALIGN_CENTER */);
        int tw = 0, th = 0;
        g_text.pango_layout_get_pixel_size(ly, &tw, &th);
        double ty = ((double)h - (double)th) * 0.5;
        if (ty < 0.0) ty = 0.0;
        cairo_set_hex(cr, COL_DIM);
        g_text.cairo_move_to(cr, 0.0, ty);
        g_text.pango_cairo_show_layout(cr, ly);
    }
    if (fd) g_text.pango_font_description_free(fd);
    if (ly) g_text.g_object_unref(ly);

    g_text.cairo_surface_flush(surf);
    g_text.cairo_destroy(cr);
    g_text.cairo_surface_destroy(surf);
}

// --- Software compositor (XRGB8888 little-endian: [B, G, R, X]) ---

static void fill_rect(uint32_t *dst, uint32_t bw, uint32_t bh,
                      int32_t rx, int32_t ry, int32_t rw, int32_t rh, uint32_t col) {
    if (rw <= 0 || rh <= 0) return;
    int32_t x0 = (rx < 0) ? 0 : rx;
    int32_t y0 = (ry < 0) ? 0 : ry;
    int32_t x1 = (rx + rw > (int32_t)bw) ? (int32_t)bw : (rx + rw);
    int32_t y1 = (ry + rh > (int32_t)bh) ? (int32_t)bh : (ry + rh);
    if (x0 >= x1 || y0 >= y1) return;
    for (int32_t y = y0; y < y1; y++) {
        uint32_t *row = dst + (size_t)y * bw + x0;
        for (int32_t x = x0; x < x1; x++) *row++ = col;
    }
}

static void blend_white_hline(uint32_t *dst, uint32_t bw, uint32_t bh,
                              int32_t x0, int32_t x1, int32_t y, uint32_t alpha) {
    if (y < 0 || y >= (int32_t)bh) return;
    if (x0 < 0) x0 = 0;
    if (x1 > (int32_t)bw) x1 = (int32_t)bw;
    uint32_t inv = 255u - alpha;
    uint32_t add = alpha * 255u;
    uint32_t *row = dst + (size_t)y * bw;
    for (int32_t x = x0; x < x1; x++) {
        uint32_t p = row[x];
        uint32_t r = (((p >> 16) & 0xFFu) * inv + add) / 255u;
        uint32_t g = (((p >> 8) & 0xFFu) * inv + add) / 255u;
        uint32_t b = ((p & 0xFFu) * inv + add) / 255u;
        row[x] = 0xFF000000u | (r << 16) | (g << 8) | b;
    }
}

static void blend_white_vline(uint32_t *dst, uint32_t bw, uint32_t bh,
                              int32_t x, int32_t y0, int32_t y1, uint32_t alpha) {
    if (x < 0 || x >= (int32_t)bw) return;
    if (y0 < 0) y0 = 0;
    if (y1 > (int32_t)bh) y1 = (int32_t)bh;
    uint32_t inv = 255u - alpha;
    uint32_t add = alpha * 255u;
    for (int32_t y = y0; y < y1; y++) {
        uint32_t *cell = dst + (size_t)y * bw + x;
        uint32_t p = *cell;
        uint32_t r = (((p >> 16) & 0xFFu) * inv + add) / 255u;
        uint32_t g = (((p >> 8) & 0xFFu) * inv + add) / 255u;
        uint32_t b = ((p & 0xFFu) * inv + add) / 255u;
        *cell = 0xFF000000u | (r << 16) | (g << 8) | b;
    }
}

static void draw_safe_box(uint32_t *dst, uint32_t bw, uint32_t bh,
                          int32_t x, int32_t y, int32_t w, int32_t h, uint32_t alpha) {
    if (w < 4 || h < 4) return;
    blend_white_hline(dst, bw, bh, x, x + w, y, alpha);
    blend_white_hline(dst, bw, bh, x, x + w, y + h - 1, alpha);
    blend_white_vline(dst, bw, bh, x, y + 1, y + h - 1, alpha);
    blend_white_vline(dst, bw, bh, x + w - 1, y + 1, y + h - 1, alpha);
}

static void draw_solid_border(uint32_t *dst, uint32_t bw, uint32_t bh,
                              int32_t x, int32_t y, int32_t w, int32_t h, int32_t thick, uint32_t col) {
    if (w <= 0 || h <= 0 || thick <= 0) return;
    fill_rect(dst, bw, bh, x, y, w, thick, col);
    fill_rect(dst, bw, bh, x, y + h - thick, w, thick, col);
    fill_rect(dst, bw, bh, x, y + thick, thick, h - thick * 2, col);
    fill_rect(dst, bw, bh, x + w - thick, y + thick, thick, h - thick * 2, col);
}

static void blit_premul_argb(uint32_t *dst, uint32_t bw, uint32_t bh,
                             int32_t dx, int32_t dy, const uint32_t *src, uint32_t sw, uint32_t sh) {
    if (!src || sw == 0 || sh == 0) return;
    for (uint32_t sy = 0; sy < sh; sy++) {
        int32_t ty = dy + (int32_t)sy;
        if (ty < 0 || ty >= (int32_t)bh) continue;
        const uint32_t *srow = src + (size_t)sy * sw;
        uint32_t *drow = dst + (size_t)ty * bw;
        for (uint32_t sx = 0; sx < sw; sx++) {
            uint32_t sp = srow[sx];
            uint32_t a = sp >> 24;
            if (a == 0) continue;
            int32_t tx = dx + (int32_t)sx;
            if (tx < 0 || tx >= (int32_t)bw) continue;
            if (a == 255u) {
                drow[tx] = sp | 0xFF000000u;
            } else {
                uint32_t dp = drow[tx];
                uint32_t inv = 255u - a;
                uint32_t sr = (sp >> 16) & 0xFFu;
                uint32_t sg = (sp >> 8) & 0xFFu;
                uint32_t sb = sp & 0xFFu;
                uint32_t dr = sr + (((dp >> 16) & 0xFFu) * inv) / 255u;
                uint32_t dg = sg + (((dp >> 8) & 0xFFu) * inv) / 255u;
                uint32_t db = sb + ((dp & 0xFFu) * inv) / 255u;
                if (dr > 255u) dr = 255u;
                if (dg > 255u) dg = 255u;
                if (db > 255u) db = 255u;
                drow[tx] = 0xFF000000u | (dr << 16) | (dg << 8) | db;
            }
        }
    }
}

static inline uint32_t read_src_xrgb(const uint8_t *p, bool is_bgra) {
    if (is_bgra) {
        return 0xFF000000u | ((uint32_t)p[2] << 16) | ((uint32_t)p[1] << 8) | (uint32_t)p[0];
    }
    return 0xFF000000u | ((uint32_t)p[0] << 16) | ((uint32_t)p[1] << 8) | (uint32_t)p[2];
}

static void blit_surface_into_tile(uint32_t *dst, uint32_t bw, uint32_t bh,
                                   const TileNode *t, const IsoProjLinuxSurface *s) {
    if (!s || !s->pixels || s->width == 0 || s->height == 0 || t->pic_w <= 0 || t->pic_h <= 0) return;

    // Convert CA bottom-left UV rect (ux, uy, uw, uh) to top-down pixel crop.
    double top_y = 1.0 - t->uv_y - t->uv_h;
    if (top_y < 0.0) top_y = 0.0;
    int32_t sx0 = (int32_t)lround(t->uv_x * (double)s->width);
    int32_t sy0 = (int32_t)lround(top_y * (double)s->height);
    int32_t sw = (int32_t)lround(t->uv_w * (double)s->width);
    int32_t sh = (int32_t)lround(t->uv_h * (double)s->height);
    if (sx0 < 0) sx0 = 0;
    if (sy0 < 0) sy0 = 0;
    if (sx0 >= (int32_t)s->width || sy0 >= (int32_t)s->height) return;
    if (sw <= 0 || sx0 + sw > (int32_t)s->width) sw = (int32_t)s->width - sx0;
    if (sh <= 0 || sy0 + sh > (int32_t)s->height) sh = (int32_t)s->height - sy0;
    if (sw <= 0 || sh <= 0) return;

    // Aspect-fit source crop inside t->pic rect (matches kCAGravityResizeAspect).
    double scale_w = (double)t->pic_w / (double)sw;
    double scale_h = (double)t->pic_h / (double)sh;
    double fit = (scale_w < scale_h) ? scale_w : scale_h;
    int32_t dw = (int32_t)lround((double)sw * fit);
    int32_t dh = (int32_t)lround((double)sh * fit);
    if (dw < 1) dw = 1;
    if (dh < 1) dh = 1;
    if (dw > t->pic_w) dw = t->pic_w;
    if (dh > t->pic_h) dh = t->pic_h;
    int32_t dx = t->pic_x + (t->pic_w - dw) / 2;
    int32_t dy = t->pic_y + (t->pic_h - dh) / 2;

    int32_t cy0 = (dy < 0) ? -dy : 0;
    int32_t cy1 = (dy + dh > (int32_t)bh) ? ((int32_t)bh - dy) : dh;
    int32_t cx0 = (dx < 0) ? -dx : 0;
    int32_t cx1 = (dx + dw > (int32_t)bw) ? ((int32_t)bw - dx) : dw;
    if (cx0 >= cx1 || cy0 >= cy1) return;

    const size_t src_stride = (size_t)s->width * 4u;
    if (dw == sw && dh == sh) {
        for (int32_t y = cy0; y < cy1; y++) {
            const uint8_t *sr = s->pixels + (size_t)(sy0 + y) * src_stride + (size_t)(sx0 + cx0) * 4u;
            uint32_t *dr = dst + (size_t)(dy + y) * bw + (dx + cx0);
            int32_t cnt = cx1 - cx0;
            if (s->is_bgra) {
                memcpy(dr, sr, (size_t)cnt * 4u);
                for (int32_t i = 0; i < cnt; i++) dr[i] |= 0xFF000000u;
            } else {
                for (int32_t i = 0; i < cnt; i++) {
                    dr[i] = read_src_xrgb(sr + (size_t)i * 4u, false);
                }
            }
        }
        return;
    }

    // Fast 16.16 fixed-point bilinear scaler.
    const uint64_t step_x = ((uint64_t)sw << 16) / (uint64_t)dw;
    const uint64_t step_y = ((uint64_t)sh << 16) / (uint64_t)dh;
    const int32_t max_sx = sx0 + sw - 1;
    const int32_t max_sy = sy0 + sh - 1;

    for (int32_t y = cy0; y < cy1; y++) {
        uint64_t fy = (uint64_t)y * step_y + (step_y >> 1);
        if (fy > 32768uLL) fy -= 32768uLL; else fy = 0;
        int32_t iy0 = sy0 + (int32_t)(fy >> 16);
        int32_t iy1 = iy0 + 1;
        uint32_t wy1 = (uint32_t)((fy >> 8) & 0xFFu);
        if (iy0 > max_sy) { iy0 = max_sy; wy1 = 0; }
        if (iy1 > max_sy) { iy1 = max_sy; }
        uint32_t wy0 = 256u - wy1;
        const uint8_t *row0 = s->pixels + (size_t)iy0 * src_stride;
        const uint8_t *row1 = s->pixels + (size_t)iy1 * src_stride;
        uint32_t *dr = dst + (size_t)(dy + y) * bw + dx;

        uint64_t fx = (uint64_t)cx0 * step_x + (step_x >> 1);
        if (fx > 32768uLL) fx -= 32768uLL; else fx = 0;
        for (int32_t x = cx0; x < cx1; x++, fx += step_x) {
            int32_t ix0 = sx0 + (int32_t)(fx >> 16);
            int32_t ix1 = ix0 + 1;
            uint32_t wx1 = (uint32_t)((fx >> 8) & 0xFFu);
            if (ix0 > max_sx) { ix0 = max_sx; wx1 = 0; }
            if (ix1 > max_sx) { ix1 = max_sx; }
            uint32_t wx0 = 256u - wx1;

            uint32_t p00 = read_src_xrgb(row0 + (size_t)ix0 * 4u, s->is_bgra);
            uint32_t p10 = read_src_xrgb(row0 + (size_t)ix1 * 4u, s->is_bgra);
            uint32_t p01 = read_src_xrgb(row1 + (size_t)ix0 * 4u, s->is_bgra);
            uint32_t p11 = read_src_xrgb(row1 + (size_t)ix1 * 4u, s->is_bgra);

            uint32_t w00 = (wx0 * wy0) >> 8;
            uint32_t w10 = (wx1 * wy0) >> 8;
            uint32_t w01 = (wx0 * wy1) >> 8;
            uint32_t w11 = (wx1 * wy1) >> 8;

            uint32_t r = (((p00 >> 16) & 0xFFu) * w00 + ((p10 >> 16) & 0xFFu) * w10 +
                          ((p01 >> 16) & 0xFFu) * w01 + ((p11 >> 16) & 0xFFu) * w11) >> 8;
            uint32_t g = (((p00 >> 8) & 0xFFu) * w00 + ((p10 >> 8) & 0xFFu) * w10 +
                          ((p01 >> 8) & 0xFFu) * w01 + ((p11 >> 8) & 0xFFu) * w11) >> 8;
            uint32_t b = ((p00 & 0xFFu) * w00 + (p10 & 0xFFu) * w10 +
                          (p01 & 0xFFu) * w01 + (p11 & 0xFFu) * w11) >> 8;
            dr[x] = 0xFF000000u | (r << 16) | (g << 8) | b;
        }
    }
}

static void composite_framebuffer(uint32_t *buf, uint32_t bw, uint32_t bh) {
    uint32_t bg = g_multiview ? COL_BG : COL_BLACK;
    size_t total = (size_t)bw * (size_t)bh;
    for (size_t i = 0; i < total; i++) buf[i] = bg;

    int32_t scale_i = (g_scale > 0) ? (int32_t)g_scale : 1;
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & ISOPROJ_TILE_VISIBLE) == 0) continue;

        bool is_empty = (t->flags & ISOPROJ_TILE_EMPTY) != 0;
        fill_rect(buf, bw, bh, t->pic_x, t->pic_y, t->pic_w, t->pic_h,
                  is_empty ? COL_PANEL : COL_BLACK);

        if (!is_empty && t->last_handle != 0) {
            IsoProjLinuxSurface surf;
            if (isoproj_surface_borrow(t->last_handle, &surf)) {
                blit_surface_into_tile(buf, bw, bh, t, &surf);
            }
        }

        if ((t->flags & ISOPROJ_TILE_SAFE_GUIDES) != 0 && t->pic_w > 40 && t->pic_h > 40) {
            int32_t m5x = (int32_t)lround((double)t->pic_w * 0.05);
            int32_t m5y = (int32_t)lround((double)t->pic_h * 0.05);
            draw_safe_box(buf, bw, bh, t->pic_x + m5x, t->pic_y + m5y,
                          t->pic_w - m5x * 2, t->pic_h - m5y * 2, 41u);
            int32_t m10x = (int32_t)lround((double)t->pic_w * 0.10);
            int32_t m10y = (int32_t)lround((double)t->pic_h * 0.10);
            draw_safe_box(buf, bw, bh, t->pic_x + m10x, t->pic_y + m10y,
                          t->pic_w - m10x * 2, t->pic_h - m10y * 2, 26u);
        }

        if (t->tally != ISOPROJ_TALLY_NONE) {
            uint32_t bc = (t->tally == ISOPROJ_TALLY_PROGRAM) ? COL_PGM
                        : (t->tally == ISOPROJ_TALLY_PREVIEW) ? COL_PVW
                        : COL_LINE;
            int32_t thick = (t->tally >= ISOPROJ_TALLY_PREVIEW) ? (2 * scale_i) : 1;
            draw_solid_border(buf, bw, bh, t->pic_x, t->pic_y, t->pic_w, t->pic_h, thick, bc);
        }

        if ((t->flags & ISOPROJ_TILE_HEADER) != 0 && t->hdr_w > 0 && t->hdr_h > 0) {
            if (t->hdr_dirty) render_header_cache(t);
            if (t->hdr_cache) {
                blit_premul_argb(buf, bw, bh, t->hdr_x, t->hdr_y,
                                 t->hdr_cache, t->hdr_cw, t->hdr_ch);
            }
        }

        if (t->msg[0] != '\0' && t->pic_w > 24 && t->pic_h > 20) {
            if (t->msg_dirty) render_msg_cache(t);
            if (t->msg_cache) {
                int32_t mx = t->pic_x + (t->pic_w - (int32_t)t->msg_cw) / 2;
                int32_t my = t->pic_y + (t->pic_h - (int32_t)t->msg_ch) / 2;
                blit_premul_argb(buf, bw, bh, mx, my, t->msg_cache, t->msg_cw, t->msg_ch);
            }
        }
    }
}

static void relayout_tiles(void) {
    double scale = (double)(g_scale > 0 ? g_scale : 1u);
    double W = (double)g_win_w;
    double H = (double)g_win_h;
    double pad = g_multiview ? 12.0 : 0.0;
    double pad_top = (g_multiview && !g_fullscreen) ? 4.0 : pad;
    double gap = g_multiview ? 6.0 : 0.0;
    double head_max = g_multiview ? (H < 420.0 ? 18.0 : 24.0) : 0.0;
    double grid_w = fmax(0.0, W - 2.0 * pad + gap);
    double grid_h = fmax(0.0, H - pad_top - pad + gap);

    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & ISOPROJ_TILE_VISIBLE) == 0) {
            t->hit_x = t->hit_y = t->hit_w = t->hit_h = 0;
            t->pic_x = t->pic_y = t->pic_w = t->pic_h = 0;
            t->hdr_x = t->hdr_y = t->hdr_w = t->hdr_h = 0;
            t->pic_px_w = t->pic_px_h = 0;
            continue;
        }
        double bx = pad + t->fx * grid_w;
        double by = pad_top + t->fy * grid_h;
        double cw = fmax(0.0, t->fw * grid_w - gap);
        double ch = fmax(0.0, t->fh * grid_h - gap);

        t->hit_x = (int32_t)lround(bx * scale);
        t->hit_y = (int32_t)lround(by * scale);
        t->hit_w = (int32_t)lround(cw * scale);
        t->hit_h = (int32_t)lround(ch * scale);

        double head = ((t->flags & ISOPROJ_TILE_HEADER) != 0) ? head_max : 0.0;
        double room = fmax(0.0, ch - head);
        double aspect = (t->aspect > 0.01 && t->aspect < 100.0) ? t->aspect : (16.0 / 9.0);
        double pw = fmin(cw, room * aspect);
        double ph = (aspect > 0.0) ? (pw / aspect) : 0.0;
        double px = bx + (cw - pw) * 0.5;
        double py = by + head + (room - ph) * 0.5;

        int32_t new_pic_w = (int32_t)fmax(0.0, lround(pw * scale));
        int32_t new_pic_h = (int32_t)fmax(0.0, lround(ph * scale));
        int32_t new_hdr_w = new_pic_w;
        int32_t new_hdr_h = (int32_t)fmax(0.0, lround(head * scale));
        if (new_hdr_w != t->hdr_w || new_hdr_h != t->hdr_h) t->hdr_dirty = true;
        if (new_pic_w != t->pic_w || new_pic_h != t->pic_h) t->msg_dirty = true;

        t->pic_x = (int32_t)lround(px * scale);
        t->pic_y = (int32_t)lround(py * scale);
        t->pic_w = new_pic_w;
        t->pic_h = new_pic_h;
        t->hdr_x = t->pic_x;
        t->hdr_y = t->pic_y - new_hdr_h;
        t->hdr_w = new_hdr_w;
        t->hdr_h = new_hdr_h;
        t->pic_px_w = (uint32_t)((new_pic_w < 16) ? 16 : new_pic_w);
        t->pic_px_h = (uint32_t)((new_pic_h < 16) ? 16 : new_pic_h);
    }
}

// ============================================================================
// WAYLAND BACKEND (dlopen libwayland-client.so.0 + inline MIT xdg-shell ABI)
// ============================================================================

typedef struct wl_proxy WlProxy;
typedef struct wl_display WlDisplay;
typedef struct wl_interface WlInterface;
typedef struct wl_message WlMessage;
typedef struct { size_t size; size_t alloc; void *data; } WlArray;
typedef void (*WlListenerFn)(void);

struct wl_message {
    const char *name;
    const char *signature;
    const WlInterface **types;
};
struct wl_interface {
    const char *name;
    int version;
    int method_count;
    const WlMessage *methods;
    int event_count;
    const WlMessage *events;
};

static struct {
    void *lib;
    WlDisplay *(*connect)(const char *);
    void (*disconnect)(WlDisplay *);
    int (*get_fd)(WlDisplay *);
    int (*dispatch_pending)(WlDisplay *);
    int (*prepare_read)(WlDisplay *);
    int (*read_events)(WlDisplay *);
    void (*cancel_read)(WlDisplay *);
    int (*flush)(WlDisplay *);
    int (*roundtrip)(WlDisplay *);
    WlProxy *(*marshal_flags)(WlProxy *, uint32_t, const WlInterface *, uint32_t, uint32_t, ...);
    int (*add_listener)(WlProxy *, WlListenerFn *, void *);
    void (*proxy_destroy)(WlProxy *);
    uint32_t (*proxy_get_version)(WlProxy *);
    const WlInterface *registry_iface, *compositor_iface, *surface_iface, *output_iface;
    const WlInterface *shm_iface, *shm_pool_iface, *buffer_iface;
    const WlInterface *seat_iface, *pointer_iface, *keyboard_iface;
} g_wl_api;

// Minimal wayland-protocols wire interface descriptors (MIT, matching blood/pkg/display/wayland).
static const WlInterface g_xdg_surface_iface, g_xdg_toplevel_iface;
static const WlInterface g_xdg_deco_iface;
static const WlInterface *g_wl_plain[6];
static const WlInterface *g_xdg_get_surf_types[2] = { &g_xdg_surface_iface, NULL };
static const WlInterface *g_xdg_get_top_types[1] = { &g_xdg_toplevel_iface };
static const WlInterface *g_xdg_fs_types[1] = { NULL };
static const WlInterface *g_xdg_deco_get_types[2] = { &g_xdg_deco_iface, &g_xdg_toplevel_iface };

static const WlMessage g_xdg_wm_reqs[] = {
    { "destroy", "", g_wl_plain },
    { "create_positioner", "n", g_wl_plain },
    { "get_xdg_surface", "no", g_xdg_get_surf_types },
    { "pong", "u", g_wl_plain },
};
static const WlMessage g_xdg_wm_evs[] = { { "ping", "u", g_wl_plain } };
static const WlInterface g_xdg_wm_iface = { "xdg_wm_base", 6, 4, g_xdg_wm_reqs, 1, g_xdg_wm_evs };

static const WlMessage g_xdg_surf_reqs[] = {
    { "destroy", "", g_wl_plain },
    { "get_toplevel", "n", g_xdg_get_top_types },
    { "get_popup", "n?oo", g_wl_plain },
    { "set_window_geometry", "iiii", g_wl_plain },
    { "ack_configure", "u", g_wl_plain },
};
static const WlMessage g_xdg_surf_evs[] = { { "configure", "u", g_wl_plain } };
static const WlInterface g_xdg_surface_iface = { "xdg_surface", 6, 5, g_xdg_surf_reqs, 1, g_xdg_surf_evs };

static const WlMessage g_xdg_top_reqs[] = {
    { "destroy", "", g_wl_plain },
    { "set_parent", "?o", g_xdg_get_top_types },
    { "set_title", "s", g_wl_plain },
    { "set_app_id", "s", g_wl_plain },
    { "show_window_menu", "ouii", g_wl_plain },
    { "move", "ou", g_wl_plain },
    { "resize", "ouu", g_wl_plain },
    { "set_max_size", "ii", g_wl_plain },
    { "set_min_size", "ii", g_wl_plain },
    { "set_maximized", "", g_wl_plain },
    { "unset_maximized", "", g_wl_plain },
    { "set_fullscreen", "?o", g_xdg_fs_types },
    { "unset_fullscreen", "", g_wl_plain },
    { "set_minimized", "", g_wl_plain },
};
static const WlMessage g_xdg_top_evs[] = {
    { "configure", "iia", g_wl_plain },
    { "close", "", g_wl_plain },
    { "configure_bounds", "4ii", g_wl_plain },
    { "wm_capabilities", "5a", g_wl_plain },
};
static const WlInterface g_xdg_toplevel_iface = { "xdg_toplevel", 6, 14, g_xdg_top_reqs, 4, g_xdg_top_evs };

static const WlMessage g_xdg_deco_mgr_reqs[] = {
    { "destroy", "", g_wl_plain },
    { "get_toplevel_decoration", "no", g_xdg_deco_get_types },
};
static const WlInterface g_xdg_deco_mgr_iface = { "zxdg_decoration_manager_v1", 1, 2, g_xdg_deco_mgr_reqs, 0, NULL };

static const WlMessage g_xdg_deco_reqs[] = {
    { "destroy", "", g_wl_plain },
    { "set_mode", "u", g_wl_plain },
    { "unset_mode", "", g_wl_plain },
};
static const WlMessage g_xdg_deco_evs[] = { { "configure", "u", g_wl_plain } };
static const WlInterface g_xdg_deco_iface = { "zxdg_toplevel_decoration_v1", 1, 3, g_xdg_deco_reqs, 1, g_xdg_deco_evs };

// Optional libxkbcommon for accurate Wayland keymaps.
typedef struct xkb_context XkbContext;
typedef struct xkb_keymap XkbKeymap;
typedef struct xkb_state XkbState;

static struct {
    bool tried;
    bool ok;
    XkbContext *(*xkb_context_new)(int);
    void (*xkb_context_unref)(XkbContext *);
    XkbKeymap *(*xkb_keymap_new_from_string)(XkbContext *, const char *, int, int);
    void (*xkb_keymap_unref)(XkbKeymap *);
    XkbState *(*xkb_state_new)(XkbKeymap *);
    void (*xkb_state_unref)(XkbState *);
    uint32_t (*xkb_state_key_get_one_sym)(XkbState *, uint32_t);
    int (*xkb_state_update_mask)(XkbState *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
    int (*xkb_state_mod_name_is_active)(XkbState *, const char *, int);
} g_xkb;

static void ensure_xkb_api(void) {
    if (g_xkb.tried) return;
    g_xkb.tried = true;
    void *lib = dlopen("libxkbcommon.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define LOAD_XKB(name) do { \
    void *p = dlsym(lib, #name); \
    if (!p) return; \
    memcpy(&g_xkb.name, &p, sizeof(p)); \
} while (0)
    LOAD_XKB(xkb_context_new);
    LOAD_XKB(xkb_context_unref);
    LOAD_XKB(xkb_keymap_new_from_string);
    LOAD_XKB(xkb_keymap_unref);
    LOAD_XKB(xkb_state_new);
    LOAD_XKB(xkb_state_unref);
    LOAD_XKB(xkb_state_key_get_one_sym);
    LOAD_XKB(xkb_state_update_mask);
    LOAD_XKB(xkb_state_mod_name_is_active);
#undef LOAD_XKB
    g_xkb.ok = true;
}

typedef struct {
    WlProxy *buffer;
    uint32_t *pixels;
    size_t bytes;
    uint32_t w, h;
    bool busy;
} WlShmSlot;

static struct {
    WlDisplay *dpy;
    WlProxy *registry;
    WlProxy *compositor;
    WlProxy *shm;
    WlProxy *wm_base;
    WlProxy *deco_mgr;
    WlProxy *seat;
    WlProxy *pointer;
    WlProxy *keyboard;
    WlProxy *surface;
    WlProxy *xdg_surf;
    WlProxy *xdg_top;
    WlProxy *xdg_deco;
    uint32_t comp_ver;
    bool configured;
    bool pending_fs;
    bool pending_suspended;
    int32_t pending_w;
    int32_t pending_h;
    int32_t ptr_x;
    int32_t ptr_y;
    uint32_t mod_depressed;
    XkbContext *xkb_ctx;
    XkbKeymap *xkb_map;
    XkbState *xkb_state;
    WlShmSlot shm_slots[WL_SHM_SLOTS];
} g_wl;

static bool load_wayland_api(void) {
    if (g_wl_api.lib) return true;
    void *lib = dlopen("libwayland-client.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return false;
#define WL_GET(field, sym) do { \
    void *p = dlsym(lib, "wl_" #sym); \
    if (!p) { dlclose(lib); return false; } \
    memcpy(&g_wl_api.field, &p, sizeof(p)); \
} while (0)
    WL_GET(connect, display_connect);
    WL_GET(disconnect, display_disconnect);
    WL_GET(get_fd, display_get_fd);
    WL_GET(dispatch_pending, display_dispatch_pending);
    WL_GET(prepare_read, display_prepare_read);
    WL_GET(read_events, display_read_events);
    WL_GET(cancel_read, display_cancel_read);
    WL_GET(flush, display_flush);
    WL_GET(roundtrip, display_roundtrip);
    WL_GET(marshal_flags, proxy_marshal_flags);
    WL_GET(add_listener, proxy_add_listener);
    WL_GET(proxy_destroy, proxy_destroy);
    WL_GET(proxy_get_version, proxy_get_version);
    WL_GET(registry_iface, registry_interface);
    WL_GET(compositor_iface, compositor_interface);
    WL_GET(surface_iface, surface_interface);
    WL_GET(output_iface, output_interface);
    WL_GET(shm_iface, shm_interface);
    WL_GET(shm_pool_iface, shm_pool_interface);
    WL_GET(buffer_iface, buffer_interface);
    WL_GET(seat_iface, seat_interface);
    WL_GET(pointer_iface, pointer_interface);
    WL_GET(keyboard_iface, keyboard_interface);
#undef WL_GET
    g_xdg_get_surf_types[1] = g_wl_api.surface_iface;
    g_xdg_fs_types[0] = g_wl_api.output_iface;
    g_wl_api.lib = lib;
    return true;
}

static void wl_shm_destroy_slot(WlShmSlot *s) {
    if (s->buffer) {
        g_wl_api.marshal_flags(s->buffer, 0 /* wl_buffer.destroy */, NULL,
                               g_wl_api.proxy_get_version(s->buffer), 1u /* WL_MARSHAL_FLAG_DESTROY */);
        s->buffer = NULL;
    }
    if (s->pixels) {
        munmap(s->pixels, s->bytes);
        s->pixels = NULL;
    }
    s->bytes = 0;
    s->w = s->h = 0;
    s->busy = false;
}

static void wl_buf_release_cb(void *data, WlProxy *buf) {
    (void)buf;
    WlShmSlot *slot = (WlShmSlot *)data;
    if (slot) slot->busy = false;
}

static WlListenerFn g_wl_buf_listener[] = { (WlListenerFn)wl_buf_release_cb };

static WlShmSlot *wl_acquire_shm_slot(uint32_t w, uint32_t h) {
    if (!g_wl.shm || w == 0 || h == 0 || w > ISOPROJ_MAX_SIDE || h > ISOPROJ_MAX_SIDE) return NULL;
    WlShmSlot *pick = NULL;
    for (int i = 0; i < WL_SHM_SLOTS; i++) {
        if (!g_wl.shm_slots[i].busy) { pick = &g_wl.shm_slots[i]; break; }
    }
    if (!pick) return NULL;
    if (pick->buffer && pick->w == w && pick->h == h) return pick;

    wl_shm_destroy_slot(pick);
    size_t stride = (size_t)w * 4u;
    size_t bytes = stride * (size_t)h;
    int fd = memfd_create("isoproj-wl-shm", MFD_CLOEXEC);
    if (fd < 0) return NULL;
    int rc;
    do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    if (rc < 0) { close(fd); return NULL; }
    void *m = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) { close(fd); return NULL; }

    WlProxy *pool = g_wl_api.marshal_flags(
        g_wl.shm, 0 /* create_pool */, g_wl_api.shm_pool_iface,
        g_wl_api.proxy_get_version(g_wl.shm), 0u, NULL, fd, (int32_t)bytes);
    close(fd);
    if (!pool) { munmap(m, bytes); return NULL; }

    WlProxy *buf = g_wl_api.marshal_flags(
        pool, 0 /* create_buffer */, g_wl_api.buffer_iface,
        g_wl_api.proxy_get_version(pool), 0u, NULL, (int32_t)0,
        (int32_t)w, (int32_t)h, (int32_t)stride, (uint32_t)1u /* WL_SHM_FORMAT_XRGB8888 */);
    g_wl_api.marshal_flags(pool, 1 /* pool.destroy */, NULL,
                           g_wl_api.proxy_get_version(pool), 1u);
    if (!buf) { munmap(m, bytes); return NULL; }

    pick->buffer = buf;
    pick->pixels = (uint32_t *)m;
    pick->bytes = bytes;
    pick->w = w;
    pick->h = h;
    pick->busy = false;
    g_wl_api.add_listener(buf, g_wl_buf_listener, pick);
    return pick;
}

static void wl_output_geometry(void *data, WlProxy *p, int32_t x, int32_t y,
                               int32_t pw, int32_t ph, int32_t sub,
                               const char *make, const char *model, int32_t tr) {
    (void)p; (void)pw; (void)ph; (void)sub; (void)tr;
    LinuxDisplay *d = (LinuxDisplay *)data;
    if (!d) return;
    d->x = x;
    d->y = y;
    if (d->desc[0] == '\0' && (make || model)) {
        snprintf(d->desc, sizeof(d->desc), "%s%s%s",
                 make ? make : "", (make && *make && model && *model) ? " " : "", model ? model : "");
    }
}

static void wl_output_mode(void *data, WlProxy *p, uint32_t flags, int32_t w, int32_t h, int32_t refresh_mhz) {
    (void)p;
    LinuxDisplay *d = (LinuxDisplay *)data;
    if (!d || (flags & 1u /* WL_OUTPUT_MODE_CURRENT */) == 0) return;
    if (w > 0 && h > 0) { d->w = (uint32_t)w; d->h = (uint32_t)h; }
    if (refresh_mhz > 1000) d->refresh_hz = (uint32_t)((refresh_mhz + 500) / 1000);
}

static void wl_output_done(void *data, WlProxy *p) { (void)data; (void)p; }

static void wl_output_scale(void *data, WlProxy *p, int32_t factor) {
    (void)p;
    LinuxDisplay *d = (LinuxDisplay *)data;
    if (d && factor >= 1 && factor <= 4) d->scale = (uint32_t)factor;
}

static void wl_output_name(void *data, WlProxy *p, const char *name) {
    (void)p;
    LinuxDisplay *d = (LinuxDisplay *)data;
    if (d && name) copy_cstr(d->name, sizeof(d->name), (const uint8_t *)name, strlen(name));
}

static void wl_output_desc(void *data, WlProxy *p, const char *desc) {
    (void)p;
    LinuxDisplay *d = (LinuxDisplay *)data;
    if (d && desc) copy_cstr(d->desc, sizeof(d->desc), (const uint8_t *)desc, strlen(desc));
}

static WlListenerFn g_wl_output_listener[] = {
    (WlListenerFn)wl_output_geometry,
    (WlListenerFn)wl_output_mode,
    (WlListenerFn)wl_output_done,
    (WlListenerFn)wl_output_scale,
    (WlListenerFn)wl_output_name,
    (WlListenerFn)wl_output_desc,
};

static void wl_surface_enter(void *data, WlProxy *s, WlProxy *output) {
    (void)data; (void)s;
    for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
        if (g_displays[i].used && g_displays[i].wl_out == output) {
            g_current_display = (int32_t)i;
            uint32_t ns = (g_displays[i].scale >= 1 && g_displays[i].scale <= 4) ? g_displays[i].scale : 1u;
            bool sc_changed = (ns != g_scale);
            g_scale = ns;
            if (sc_changed) {
                relayout_tiles();
                if (g_inited) present_frame(false);
            }
            if (g_inited) emit_geometry(ISOPROJ_GEOM_SCREEN);
            break;
        }
    }
}

static void wl_surface_leave(void *data, WlProxy *s, WlProxy *output) {
    (void)data; (void)s; (void)output;
}

static WlListenerFn g_wl_surface_listener[] = {
    (WlListenerFn)wl_surface_enter,
    (WlListenerFn)wl_surface_leave,
};

static void wl_ptr_enter(void *data, WlProxy *p, uint32_t ser, WlProxy *s, int32_t sx, int32_t sy) {
    (void)data; (void)p; (void)ser; (void)s;
    g_wl.ptr_x = (int32_t)lround(((double)sx / 256.0) * (double)g_scale);
    g_wl.ptr_y = (int32_t)lround(((double)sy / 256.0) * (double)g_scale);
}

static void wl_ptr_leave(void *data, WlProxy *p, uint32_t ser, WlProxy *s) {
    (void)data; (void)p; (void)ser; (void)s;
}

static void wl_ptr_motion(void *data, WlProxy *p, uint32_t time, int32_t sx, int32_t sy) {
    (void)data; (void)p; (void)time;
    g_wl.ptr_x = (int32_t)lround(((double)sx / 256.0) * (double)g_scale);
    g_wl.ptr_y = (int32_t)lround(((double)sy / 256.0) * (double)g_scale);
}

static void wl_ptr_button(void *data, WlProxy *p, uint32_t ser, uint32_t time, uint32_t button, uint32_t state) {
    (void)data; (void)p; (void)ser; (void)time;
    if (button == 0x110u /* BTN_LEFT */ && state == 1u) {
        handle_pointer_click(g_wl.ptr_x, g_wl.ptr_y);
    }
}

static void wl_ptr_axis(void *data, WlProxy *p, uint32_t time, uint32_t axis, int32_t val) {
    (void)data; (void)p; (void)time; (void)axis; (void)val;
}

static WlListenerFn g_wl_ptr_listener[] = {
    (WlListenerFn)wl_ptr_enter,
    (WlListenerFn)wl_ptr_leave,
    (WlListenerFn)wl_ptr_motion,
    (WlListenerFn)wl_ptr_button,
    (WlListenerFn)wl_ptr_axis,
};

static uint32_t evdev_to_sym(uint32_t key) {
    switch (key) {
        case 1: return 0xFF1Bu; // KEY_ESC
        case 2: return '1';
        case 3: return '2';
        case 4: return '3';
        case 5: return '4';
        case 6: return '5';
        case 7: return '6';
        case 8: return '7';
        case 9: return '8';
        case 10: return '9';
        case 16: return 'q';
        case 17: return 'w';
        case 33: return 'f';
        default: return 0;
    }
}

static void wl_kbd_keymap(void *data, WlProxy *k, uint32_t fmt, int32_t fd, uint32_t size) {
    (void)data; (void)k;
    if (fd < 0) return;
    ensure_xkb_api();
    if (g_xkb.ok && fmt == 1u /* WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1 */ && size > 0 && size <= 1048576u) {
        char *m = (char *)mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
        if (m != MAP_FAILED) {
            if (!g_wl.xkb_ctx) g_wl.xkb_ctx = g_xkb.xkb_context_new(0);
            if (g_wl.xkb_ctx) {
                char *copy = (char *)malloc((size_t)size + 1u);
                if (copy) {
                    memcpy(copy, m, size);
                    copy[size] = '\0';
                    XkbKeymap *km = g_xkb.xkb_keymap_new_from_string(g_wl.xkb_ctx, copy, 1, 0);
                    free(copy);
                    if (km) {
                        if (g_wl.xkb_state) g_xkb.xkb_state_unref(g_wl.xkb_state);
                        if (g_wl.xkb_map) g_xkb.xkb_keymap_unref(g_wl.xkb_map);
                        g_wl.xkb_map = km;
                        g_wl.xkb_state = g_xkb.xkb_state_new(km);
                    }
                }
            }
            munmap(m, size);
        }
    }
    close(fd);
}

static void wl_kbd_enter(void *data, WlProxy *k, uint32_t ser, WlProxy *s, WlArray *keys) {
    (void)data; (void)k; (void)ser; (void)s; (void)keys;
}

static void wl_kbd_leave(void *data, WlProxy *k, uint32_t ser, WlProxy *s) {
    (void)data; (void)k; (void)ser; (void)s;
}

static void wl_kbd_key(void *data, WlProxy *k, uint32_t ser, uint32_t time, uint32_t key, uint32_t state) {
    (void)data; (void)k; (void)ser; (void)time;
    if (state != 1u) return;
    uint32_t sym = 0;
    bool ctrl = false, alt = false, shift = false, super_key = false;
    if (g_xkb.ok && g_wl.xkb_state) {
        sym = g_xkb.xkb_state_key_get_one_sym(g_wl.xkb_state, key + 8u);
        ctrl = g_xkb.xkb_state_mod_name_is_active(g_wl.xkb_state, "Control", 3) > 0;
        alt = g_xkb.xkb_state_mod_name_is_active(g_wl.xkb_state, "Mod1", 3) > 0;
        shift = g_xkb.xkb_state_mod_name_is_active(g_wl.xkb_state, "Shift", 3) > 0;
        super_key = g_xkb.xkb_state_mod_name_is_active(g_wl.xkb_state, "Mod4", 3) > 0;
    } else {
        sym = evdev_to_sym(key);
        shift = (g_wl.mod_depressed & 1u) != 0;
        ctrl = (g_wl.mod_depressed & 4u) != 0;
        alt = (g_wl.mod_depressed & 8u) != 0;
        super_key = (g_wl.mod_depressed & 64u) != 0;
    }
    if (sym != 0) handle_keysym(sym, ctrl, alt, shift, super_key, false);
}

static void wl_kbd_mods(void *data, WlProxy *k, uint32_t ser, uint32_t dep, uint32_t lat, uint32_t lck, uint32_t grp) {
    (void)data; (void)k; (void)ser;
    g_wl.mod_depressed = dep;
    if (g_xkb.ok && g_wl.xkb_state) {
        g_xkb.xkb_state_update_mask(g_wl.xkb_state, dep, lat, lck, 0, 0, grp);
    }
}

static void wl_kbd_repeat(void *data, WlProxy *k, int32_t rate, int32_t delay) {
    (void)data; (void)k; (void)rate; (void)delay;
}

static WlListenerFn g_wl_kbd_listener[] = {
    (WlListenerFn)wl_kbd_keymap,
    (WlListenerFn)wl_kbd_enter,
    (WlListenerFn)wl_kbd_leave,
    (WlListenerFn)wl_kbd_key,
    (WlListenerFn)wl_kbd_mods,
    (WlListenerFn)wl_kbd_repeat,
};

static void wl_seat_caps(void *data, WlProxy *seat, uint32_t caps) {
    (void)data;
    if ((caps & 1u) != 0 && !g_wl.pointer) {
        g_wl.pointer = g_wl_api.marshal_flags(
            seat, 0 /* get_pointer */, g_wl_api.pointer_iface,
            g_wl_api.proxy_get_version(seat), 0u, NULL);
        if (g_wl.pointer) g_wl_api.add_listener(g_wl.pointer, g_wl_ptr_listener, NULL);
    } else if ((caps & 1u) == 0 && g_wl.pointer) {
        g_wl_api.proxy_destroy(g_wl.pointer);
        g_wl.pointer = NULL;
    }
    if ((caps & 2u) != 0 && !g_wl.keyboard) {
        g_wl.keyboard = g_wl_api.marshal_flags(
            seat, 1 /* get_keyboard */, g_wl_api.keyboard_iface,
            g_wl_api.proxy_get_version(seat), 0u, NULL);
        if (g_wl.keyboard) g_wl_api.add_listener(g_wl.keyboard, g_wl_kbd_listener, NULL);
    } else if ((caps & 2u) == 0 && g_wl.keyboard) {
        g_wl_api.proxy_destroy(g_wl.keyboard);
        g_wl.keyboard = NULL;
    }
}

static void wl_seat_name(void *data, WlProxy *seat, const char *name) {
    (void)data; (void)seat; (void)name;
}

static WlListenerFn g_wl_seat_listener[] = {
    (WlListenerFn)wl_seat_caps,
    (WlListenerFn)wl_seat_name,
};

static void xdg_wm_ping(void *data, WlProxy *wm, uint32_t serial) {
    (void)data;
    g_wl_api.marshal_flags(wm, 3 /* pong */, NULL, g_wl_api.proxy_get_version(wm), 0u, serial);
}

static WlListenerFn g_xdg_wm_listener[] = { (WlListenerFn)xdg_wm_ping };

static void xdg_top_configure(void *data, WlProxy *top, int32_t w, int32_t h, WlArray *states) {
    (void)data; (void)top;
    g_wl.pending_w = w;
    g_wl.pending_h = h;
    bool fs = false;
    bool susp = false;
    if (states && states->data) {
        const uint32_t *st = (const uint32_t *)states->data;
        size_t n = states->size / sizeof(uint32_t);
        for (size_t i = 0; i < n; i++) {
            if (st[i] == 2u /* XDG_TOPLEVEL_STATE_FULLSCREEN */) fs = true;
            if (st[i] == 9u /* XDG_TOPLEVEL_STATE_SUSPENDED */) susp = true;
        }
    }
    g_wl.pending_fs = fs;
    g_wl.pending_suspended = susp;
}

static void xdg_top_close(void *data, WlProxy *top) {
    (void)data; (void)top;
    push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
}

static void xdg_top_configure_bounds(void *data, WlProxy *top, int32_t w, int32_t h) {
    (void)data; (void)top; (void)w; (void)h;
}

static void xdg_top_wm_capabilities(void *data, WlProxy *top, WlArray *caps) {
    (void)data; (void)top; (void)caps;
}

static WlListenerFn g_xdg_top_listener[] = {
    (WlListenerFn)xdg_top_configure,
    (WlListenerFn)xdg_top_close,
    (WlListenerFn)xdg_top_configure_bounds,
    (WlListenerFn)xdg_top_wm_capabilities,
};

static void xdg_surf_configure(void *data, WlProxy *xs, uint32_t serial) {
    (void)data;
    g_wl_api.marshal_flags(xs, 4 /* ack_configure */, NULL, g_wl_api.proxy_get_version(xs), 0u, serial);
    bool was_cfg = g_wl.configured;
    g_wl.configured = true;

    bool resized = false;
    if (g_wl.pending_w > 0 && g_wl.pending_h > 0) {
        uint32_t nw = (uint32_t)g_wl.pending_w;
        uint32_t nh = (uint32_t)g_wl.pending_h;
        if (nw != g_win_w || nh != g_win_h) {
            g_win_w = nw;
            g_win_h = nh;
            resized = true;
        }
    }
    bool fs_changed = (g_wl.pending_fs != g_fullscreen);
    g_fullscreen = g_wl.pending_fs;
    emit_visibility(!g_wl.pending_suspended, false);

    if (!was_cfg || resized || fs_changed) {
        relayout_tiles();
        wl_present_impl(false);
        if (g_inited) emit_geometry(ISOPROJ_GEOM_RESIZED);
    }
}

static WlListenerFn g_xdg_surf_listener[] = { (WlListenerFn)xdg_surf_configure };

static void xdg_deco_configure(void *data, WlProxy *d, uint32_t mode) {
    (void)data; (void)d; (void)mode;
}

static WlListenerFn g_xdg_deco_listener[] = { (WlListenerFn)xdg_deco_configure };

static void wl_reg_global(void *data, WlProxy *reg, uint32_t name, const char *iface, uint32_t ver) {
    (void)data;
    if (strcmp(iface, "wl_compositor") == 0 && !g_wl.compositor) {
        uint32_t v = (ver < 4u) ? ver : 4u;
        g_wl.compositor = g_wl_api.marshal_flags(reg, 0, g_wl_api.compositor_iface, v, 0u, name, iface, v, NULL);
        g_wl.comp_ver = v;
    } else if (strcmp(iface, "wl_shm") == 0 && !g_wl.shm) {
        g_wl.shm = g_wl_api.marshal_flags(reg, 0, g_wl_api.shm_iface, 1u, 0u, name, iface, 1u, NULL);
    } else if (strcmp(iface, "xdg_wm_base") == 0 && !g_wl.wm_base) {
        uint32_t v = (ver < 6u) ? ver : 6u;
        g_wl.wm_base = g_wl_api.marshal_flags(reg, 0, &g_xdg_wm_iface, v, 0u, name, iface, v, NULL);
        if (g_wl.wm_base) g_wl_api.add_listener(g_wl.wm_base, g_xdg_wm_listener, NULL);
    } else if (strcmp(iface, "zxdg_decoration_manager_v1") == 0 && !g_wl.deco_mgr) {
        g_wl.deco_mgr = g_wl_api.marshal_flags(reg, 0, &g_xdg_deco_mgr_iface, 1u, 0u, name, iface, 1u, NULL);
    } else if (strcmp(iface, "wl_seat") == 0 && !g_wl.seat) {
        uint32_t v = (ver < 4u) ? ver : 4u;
        g_wl.seat = g_wl_api.marshal_flags(reg, 0, g_wl_api.seat_iface, v, 0u, name, iface, v, NULL);
        if (g_wl.seat) g_wl_api.add_listener(g_wl.seat, g_wl_seat_listener, NULL);
    } else if (strcmp(iface, "wl_output") == 0) {
        int32_t slot = -1;
        for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
            if (!g_displays[i].used) { slot = (int32_t)i; break; }
        }
        if (slot < 0) return;
        uint32_t v = (ver < 4u) ? ver : 4u;
        WlProxy *out = g_wl_api.marshal_flags(reg, 0, g_wl_api.output_iface, v, 0u, name, iface, v, NULL);
        if (out) {
            LinuxDisplay *d = &g_displays[slot];
            memset(d, 0, sizeof(*d));
            d->used = true;
            d->id = name;
            d->refresh_hz = 60;
            d->scale = 1;
            d->primary = (g_display_count == 0);
            d->wl_out = out;
            g_display_count++;
            g_wl_api.add_listener(out, g_wl_output_listener, d);
            if (g_inited) push_ev(ISOPROJ_EV_DISPLAYS, 0, 0, 0);
        }
    }
}

static void wl_reg_remove(void *data, WlProxy *reg, uint32_t name) {
    (void)data; (void)reg;
    for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
        if (g_displays[i].used && g_displays[i].id == name) {
            if (g_displays[i].wl_out) g_wl_api.proxy_destroy((WlProxy *)g_displays[i].wl_out);
            memset(&g_displays[i], 0, sizeof(g_displays[i]));
            if (g_display_count > 0) g_display_count--;
            if (g_current_display == (int32_t)i) g_current_display = primary_display_index();
            if (g_inited) push_ev(ISOPROJ_EV_DISPLAYS, 0, 0, 0);
            break;
        }
    }
}

static WlListenerFn g_wl_reg_listener[] = {
    (WlListenerFn)wl_reg_global,
    (WlListenerFn)wl_reg_remove,
};

static bool open_wayland(void) {
    const char *wd = getenv("WAYLAND_DISPLAY");
    if (!wd || wd[0] == '\0') return false;
    if (!load_wayland_api()) return false;

    memset(&g_wl, 0, sizeof(g_wl));
    g_display_count = 0;
    g_current_display = -1;

    g_wl.dpy = g_wl_api.connect(NULL);
    if (!g_wl.dpy) return false;

    g_wl.registry = g_wl_api.marshal_flags(
        (WlProxy *)g_wl.dpy, 1 /* get_registry */, g_wl_api.registry_iface, 1u, 0u, NULL);
    if (!g_wl.registry) { wl_shutdown(); return false; }
    g_wl_api.add_listener(g_wl.registry, g_wl_reg_listener, NULL);
    g_wl_api.roundtrip(g_wl.dpy);
    g_wl_api.roundtrip(g_wl.dpy); // receive wl_output geometry/mode/name events

    if (!g_wl.compositor || !g_wl.shm || !g_wl.wm_base) {
        wl_shutdown();
        return false;
    }

    g_wl.surface = g_wl_api.marshal_flags(
        g_wl.compositor, 0 /* create_surface */, g_wl_api.surface_iface,
        g_wl_api.proxy_get_version(g_wl.compositor), 0u, NULL);
    if (!g_wl.surface) { wl_shutdown(); return false; }
    g_wl_api.add_listener(g_wl.surface, g_wl_surface_listener, NULL);

    g_wl.xdg_surf = g_wl_api.marshal_flags(
        g_wl.wm_base, 2 /* get_xdg_surface */, &g_xdg_surface_iface,
        g_wl_api.proxy_get_version(g_wl.wm_base), 0u, NULL, g_wl.surface);
    if (!g_wl.xdg_surf) { wl_shutdown(); return false; }
    g_wl_api.add_listener(g_wl.xdg_surf, g_xdg_surf_listener, NULL);

    g_wl.xdg_top = g_wl_api.marshal_flags(
        g_wl.xdg_surf, 1 /* get_toplevel */, &g_xdg_toplevel_iface,
        g_wl_api.proxy_get_version(g_wl.xdg_surf), 0u, NULL);
    if (!g_wl.xdg_top) { wl_shutdown(); return false; }
    g_wl_api.add_listener(g_wl.xdg_top, g_xdg_top_listener, NULL);

    g_wl_api.marshal_flags(g_wl.xdg_top, 2 /* set_title */, NULL,
                           g_wl_api.proxy_get_version(g_wl.xdg_top), 0u, g_title);
    g_wl_api.marshal_flags(g_wl.xdg_top, 3 /* set_app_id */, NULL,
                           g_wl_api.proxy_get_version(g_wl.xdg_top), 0u, "dev.isocast.Isocast");
    g_wl_api.marshal_flags(g_wl.xdg_top, 8 /* set_min_size */, NULL,
                           g_wl_api.proxy_get_version(g_wl.xdg_top), 0u, (int32_t)320, (int32_t)180);

    if (g_wl.deco_mgr) {
        g_wl.xdg_deco = g_wl_api.marshal_flags(
            g_wl.deco_mgr, 1 /* get_toplevel_decoration */, &g_xdg_deco_iface, 1u, 0u, NULL, g_wl.xdg_top);
        if (g_wl.xdg_deco) {
            g_wl_api.add_listener(g_wl.xdg_deco, g_xdg_deco_listener, NULL);
            g_wl_api.marshal_flags(g_wl.xdg_deco, 1 /* set_mode */, NULL, 1u, 0u, (uint32_t)2u /* SERVER_SIDE */);
        }
    }

    // Commit empty surface to trigger initial xdg_surface.configure.
    g_wl_api.marshal_flags(g_wl.surface, 6 /* commit */, NULL,
                           g_wl_api.proxy_get_version(g_wl.surface), 0u);
    g_wl_api.flush(g_wl.dpy);

    // Wait briefly for initial configure so we can present our first frame immediately.
    uint64_t deadline = now_ms() + 1500uLL;
    while (!g_wl.configured && now_ms() < deadline) {
        if (g_wl_api.roundtrip(g_wl.dpy) < 0) break;
    }
    if (!g_wl.configured) {
        g_wl.configured = true;
        relayout_tiles();
        wl_present_impl(false);
    }
    g_backend = BACKEND_WAYLAND;
    return true;
}

static void wl_set_title_impl(const char *title) {
    if (!g_wl.xdg_top) return;
    g_wl_api.marshal_flags(g_wl.xdg_top, 2 /* set_title */, NULL,
                           g_wl_api.proxy_get_version(g_wl.xdg_top), 0u, title);
    g_wl_api.flush(g_wl.dpy);
}

static bool wl_set_fullscreen_impl(bool on, int32_t disp_idx) {
    if (!g_wl.xdg_top) return false;
    if (on) {
        WlProxy *out = (disp_idx >= 0 && (uint32_t)disp_idx < MAX_DISPLAYS && g_displays[disp_idx].used)
                       ? (WlProxy *)g_displays[disp_idx].wl_out : NULL;
        g_wl_api.marshal_flags(g_wl.xdg_top, 11 /* set_fullscreen */, NULL,
                               g_wl_api.proxy_get_version(g_wl.xdg_top), 0u, out);
    } else {
        g_wl_api.marshal_flags(g_wl.xdg_top, 12 /* unset_fullscreen */, NULL,
                               g_wl_api.proxy_get_version(g_wl.xdg_top), 0u);
    }
    g_wl_api.flush(g_wl.dpy);
    return true;
}

static bool wl_present_impl(bool flush_now) {
    if (!g_wl.surface || !g_wl.configured) return false;
    uint32_t px_w = g_win_w * g_scale;
    uint32_t px_h = g_win_h * g_scale;
    if (px_w < 16u) px_w = 16u;
    if (px_h < 16u) px_h = 16u;
    if (px_w > ISOPROJ_MAX_SIDE || px_h > ISOPROJ_MAX_SIDE) return false;

    WlShmSlot *slot = wl_acquire_shm_slot(px_w, px_h);
    if (!slot || !slot->pixels) return false;
    composite_framebuffer(slot->pixels, px_w, px_h);
    slot->busy = true;

    uint32_t sv = g_wl_api.proxy_get_version(g_wl.surface);
    if (sv >= 3u) {
        g_wl_api.marshal_flags(g_wl.surface, 8 /* set_buffer_scale */, NULL, sv, 0u, (int32_t)g_scale);
    }
    g_wl_api.marshal_flags(g_wl.surface, 1 /* attach */, NULL, sv, 0u, slot->buffer, (int32_t)0, (int32_t)0);
    if (sv >= 4u) {
        g_wl_api.marshal_flags(g_wl.surface, 9 /* damage_buffer */, NULL, sv, 0u,
                               (int32_t)0, (int32_t)0, (int32_t)px_w, (int32_t)px_h);
    } else {
        g_wl_api.marshal_flags(g_wl.surface, 2 /* damage */, NULL, sv, 0u,
                               (int32_t)0, (int32_t)0, (int32_t)g_win_w, (int32_t)g_win_h);
    }
    g_wl_api.marshal_flags(g_wl.surface, 6 /* commit */, NULL, sv, 0u);
    // Drain the Wayland send buffer without reentrant event dispatch.
    for (int tries = 0; tries < 8; tries++) {
        if (g_wl_api.flush(g_wl.dpy) >= 0) break;
        if (!flush_now || errno != EAGAIN) break;
        struct pollfd p = { .fd = g_wl_api.get_fd(g_wl.dpy), .events = POLLOUT, .revents = 0 };
        if (poll(&p, 1, 25) <= 0) break;
    }
    return true;
}

static int wl_display_fd_impl(void) {
    return g_wl.dpy ? g_wl_api.get_fd(g_wl.dpy) : -1;
}

static void wl_pump_impl(void) {
    if (!g_wl.dpy) return;
    if (g_wl_api.dispatch_pending(g_wl.dpy) < 0) {
        push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
        return;
    }
    g_wl_api.flush(g_wl.dpy);
}

static void wl_shutdown(void) {
    for (int i = 0; i < WL_SHM_SLOTS; i++) wl_shm_destroy_slot(&g_wl.shm_slots[i]);
    for (uint32_t i = 0; i < MAX_DISPLAYS; i++) {
        if (g_displays[i].used && g_displays[i].wl_out) {
            g_wl_api.proxy_destroy((WlProxy *)g_displays[i].wl_out);
        }
        memset(&g_displays[i], 0, sizeof(g_displays[i]));
    }
    g_display_count = 0;
    if (g_wl.xkb_state) { g_xkb.xkb_state_unref(g_wl.xkb_state); g_wl.xkb_state = NULL; }
    if (g_wl.xkb_map) { g_xkb.xkb_keymap_unref(g_wl.xkb_map); g_wl.xkb_map = NULL; }
    if (g_wl.xkb_ctx) { g_xkb.xkb_context_unref(g_wl.xkb_ctx); g_wl.xkb_ctx = NULL; }
    if (g_wl.xdg_deco) { g_wl_api.marshal_flags(g_wl.xdg_deco, 0, NULL, 1u, 1u); g_wl.xdg_deco = NULL; }
    if (g_wl.xdg_top) { g_wl_api.marshal_flags(g_wl.xdg_top, 0, NULL, g_wl_api.proxy_get_version(g_wl.xdg_top), 1u); g_wl.xdg_top = NULL; }
    if (g_wl.xdg_surf) { g_wl_api.marshal_flags(g_wl.xdg_surf, 0, NULL, g_wl_api.proxy_get_version(g_wl.xdg_surf), 1u); g_wl.xdg_surf = NULL; }
    if (g_wl.surface) { g_wl_api.marshal_flags(g_wl.surface, 0, NULL, g_wl_api.proxy_get_version(g_wl.surface), 1u); g_wl.surface = NULL; }
    if (g_wl.pointer) { g_wl_api.proxy_destroy(g_wl.pointer); g_wl.pointer = NULL; }
    if (g_wl.keyboard) { g_wl_api.proxy_destroy(g_wl.keyboard); g_wl.keyboard = NULL; }
    if (g_wl.seat) { g_wl_api.proxy_destroy(g_wl.seat); g_wl.seat = NULL; }
    if (g_wl.deco_mgr) { g_wl_api.proxy_destroy(g_wl.deco_mgr); g_wl.deco_mgr = NULL; }
    if (g_wl.wm_base) { g_wl_api.proxy_destroy(g_wl.wm_base); g_wl.wm_base = NULL; }
    if (g_wl.shm) { g_wl_api.proxy_destroy(g_wl.shm); g_wl.shm = NULL; }
    if (g_wl.compositor) { g_wl_api.proxy_destroy(g_wl.compositor); g_wl.compositor = NULL; }
    if (g_wl.registry) { g_wl_api.proxy_destroy(g_wl.registry); g_wl.registry = NULL; }
    if (g_wl.dpy) { g_wl_api.disconnect(g_wl.dpy); g_wl.dpy = NULL; }
}

// ============================================================================
// X11 / XCB BACKEND (dlopen libxcb.so.1 + optional libxcb-shm & libxcb-randr)
// ============================================================================

typedef struct xcb_connection_t XcbConn;
typedef struct { uint32_t sequence; } XcbCookie;

typedef struct {
    uint32_t root;
    uint32_t default_colormap;
    uint32_t white_pixel;
    uint32_t black_pixel;
    uint32_t current_input_masks;
    uint16_t width_in_pixels;
    uint16_t height_in_pixels;
    uint16_t width_in_millimeters;
    uint16_t height_in_millimeters;
    uint16_t min_installed_maps;
    uint16_t max_installed_maps;
    uint32_t root_visual;
    uint8_t backing_stores;
    uint8_t save_unders;
    uint8_t root_depth;
    uint8_t allowed_depths_len;
} XcbScreen;

typedef struct { XcbScreen *data; int rem; int index; } XcbScreenIter;

typedef struct {
    uint8_t response_type;
    uint8_t pad0;
    uint16_t sequence;
    uint32_t pad[7];
    uint32_t full_sequence;
} XcbEv;

typedef struct {
    uint8_t response_type;
    uint8_t detail;
    uint16_t sequence;
    uint32_t time;
    uint32_t root, event, child;
    int16_t root_x, root_y, event_x, event_y;
    uint16_t state;
    uint8_t same_screen, pad0;
} XcbInputEv;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t event, window, above_sibling;
    int16_t x, y;
    uint16_t width, height, border_width;
    uint8_t override_redirect, pad1;
} XcbConfigEv;

typedef struct {
    uint8_t response_type, format;
    uint16_t sequence;
    uint32_t window, type;
    uint32_t data32[5];
} XcbClientMsgEv;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t window;
    uint8_t state;
    uint8_t pad1[3];
} XcbVisEv;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t window, atom, time;
    uint8_t state, pad1[3];
} XcbPropEv;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length;
    uint32_t atom;
} XcbAtomReply;

typedef struct {
    uint8_t response_type, depth;
    uint16_t sequence;
    uint32_t length;
    uint32_t root;
    int16_t x, y;
    uint16_t width, height, border_width;
} XcbGeomReply;

typedef struct {
    uint8_t response_type, same_screen;
    uint16_t sequence;
    uint32_t length;
    uint32_t child;
    int16_t dst_x, dst_y;
} XcbTransReply;

typedef struct {
    uint8_t response_type, keysyms_per_keycode;
    uint16_t sequence;
    uint32_t length;
    uint8_t pad0[24];
} XcbKbdReply;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length;
    uint8_t present;
    uint8_t major_opcode;
    uint8_t first_event;
    uint8_t first_error;
} XcbQueryExtReply;

typedef struct {
    uint8_t response_type, shared_pixmaps;
    uint16_t sequence;
    uint32_t length;
    uint16_t major_version, minor_version;
} XcbShmVerReply;

typedef struct {
    uint32_t id;
    uint16_t width, height;
    uint32_t dot_clock;
    uint16_t hsync_start, hsync_end, htotal, hskew;
    uint16_t vsync_start, vsync_end, vtotal, name_len;
    uint32_t mode_flags;
} XcbRModeInfo;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length;
    uint32_t timestamp, config_timestamp;
    uint16_t num_crtcs, num_outputs, num_modes, names_len;
} XcbRResReply;

typedef struct {
    uint8_t response_type, status;
    uint16_t sequence;
    uint32_t length;
    uint32_t timestamp, crtc, mm_w, mm_h;
    uint8_t connection, subpixel;
    uint16_t num_crtcs, num_modes, num_preferred, num_clones, name_len;
} XcbROutReply;

typedef struct {
    uint8_t response_type, status;
    uint16_t sequence;
    uint32_t length;
    uint32_t timestamp;
    int16_t x, y;
    uint16_t width, height;
    uint32_t mode;
} XcbRCrtcReply;

typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length;
    uint32_t output;
} XcbRPrimReply;

static struct {
    void *lib;
    XcbConn *(*connect)(const char *, int *);
    int (*connection_has_error)(XcbConn *);
    void (*disconnect)(XcbConn *);
    int (*get_file_descriptor)(XcbConn *);
    const uint8_t *(*get_setup)(XcbConn *);
    XcbScreenIter (*setup_roots_iterator)(const uint8_t *);
    void (*screen_next)(XcbScreenIter *);
    uint32_t (*generate_id)(XcbConn *);
    XcbCookie (*create_window)(XcbConn *, uint8_t, uint32_t, uint32_t, int16_t, int16_t,
                               uint16_t, uint16_t, uint16_t, uint16_t, uint32_t, uint32_t, const void *);
    XcbCookie (*destroy_window)(XcbConn *, uint32_t);
    XcbCookie (*create_gc)(XcbConn *, uint32_t, uint32_t, uint32_t, const void *);
    XcbCookie (*free_gc)(XcbConn *, uint32_t);
    XcbCookie (*map_window)(XcbConn *, uint32_t);
    XcbCookie (*configure_window)(XcbConn *, uint32_t, uint16_t, const void *);
    XcbCookie (*change_property)(XcbConn *, uint8_t, uint32_t, uint32_t, uint32_t, uint8_t, uint32_t, const void *);
    XcbCookie (*get_property)(XcbConn *, uint8_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
    void *(*get_property_reply)(XcbConn *, XcbCookie, void **);
    void *(*get_property_value)(const void *);
    int (*get_property_value_length)(const void *);
    XcbCookie (*intern_atom)(XcbConn *, uint8_t, uint16_t, const char *);
    XcbAtomReply *(*intern_atom_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*send_event)(XcbConn *, uint8_t, uint32_t, uint32_t, const char *);
    XcbCookie (*put_image)(XcbConn *, uint8_t, uint32_t, uint32_t, uint16_t, uint16_t,
                           int16_t, int16_t, uint8_t, uint8_t, uint32_t, const uint8_t *);
    XcbCookie (*get_geometry)(XcbConn *, uint32_t);
    XcbGeomReply *(*get_geometry_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*translate_coordinates)(XcbConn *, uint32_t, uint32_t, int16_t, int16_t);
    XcbTransReply *(*translate_coordinates_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*get_keyboard_mapping)(XcbConn *, uint8_t, uint8_t);
    XcbKbdReply *(*get_keyboard_mapping_reply)(XcbConn *, XcbCookie, void **);
    uint32_t *(*get_keyboard_mapping_keysyms)(const XcbKbdReply *);
    XcbCookie (*get_input_focus)(XcbConn *);
    void *(*get_input_focus_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*query_extension)(XcbConn *, uint16_t, const char *);
    XcbQueryExtReply *(*query_extension_reply)(XcbConn *, XcbCookie, void **);
    void *(*request_check)(XcbConn *, XcbCookie);
    XcbEv *(*poll_for_event)(XcbConn *);
    int (*flush)(XcbConn *);

    // Optional MIT-SHM
    bool has_shm;
    XcbCookie (*shm_query_version)(XcbConn *);
    XcbShmVerReply *(*shm_query_version_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*shm_attach_fd_checked)(XcbConn *, uint32_t, int32_t, uint8_t);
    XcbCookie (*shm_detach)(XcbConn *, uint32_t);
    XcbCookie (*shm_put_image)(XcbConn *, uint32_t, uint32_t, uint16_t, uint16_t,
                               uint16_t, uint16_t, uint16_t, uint16_t, int16_t, int16_t,
                               uint8_t, uint8_t, uint8_t, uint32_t, uint32_t);

    // Optional RandR
    bool has_randr;
    XcbCookie (*rr_get_res)(XcbConn *, uint32_t);
    XcbRResReply *(*rr_get_res_reply)(XcbConn *, XcbCookie, void **);
    uint32_t *(*rr_res_outputs)(const XcbRResReply *);
    int (*rr_res_outputs_len)(const XcbRResReply *);
    XcbRModeInfo *(*rr_res_modes)(const XcbRResReply *);
    int (*rr_res_modes_len)(const XcbRResReply *);
    XcbCookie (*rr_get_out)(XcbConn *, uint32_t, uint32_t);
    XcbROutReply *(*rr_get_out_reply)(XcbConn *, XcbCookie, void **);
    uint8_t *(*rr_out_name)(const XcbROutReply *);
    int (*rr_out_name_len)(const XcbROutReply *);
    XcbCookie (*rr_get_crtc)(XcbConn *, uint32_t, uint32_t);
    XcbRCrtcReply *(*rr_get_crtc_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*rr_get_prim)(XcbConn *, uint32_t);
    XcbRPrimReply *(*rr_get_prim_reply)(XcbConn *, XcbCookie, void **);
    XcbCookie (*rr_select_input)(XcbConn *, uint32_t, uint16_t);
} g_xcb;

static struct {
    XcbConn *c;
    uint32_t root;
    uint32_t win;
    uint32_t gc;
    uint8_t depth;
    uint16_t scr_w, scr_h;
    uint32_t atom_wm_protocols;
    uint32_t atom_wm_delete;
    uint32_t atom_utf8;
    uint32_t atom_net_wm_name;
    uint32_t atom_net_wm_pid;
    uint32_t atom_net_wm_state;
    uint32_t atom_net_wm_fs;
    uint32_t atom_net_wm_above;
    uint32_t atom_net_wm_hidden;
    uint32_t atom_net_supporting_wm;

    // Keyboard table
    uint8_t min_kc, max_kc, kpk;
    uint32_t *keysyms;
    bool has_rel;
    uint8_t last_rel_kc;
    uint32_t last_rel_time;

    // Extension availability verified against the connected X server (N1).
    bool server_has_randr;
    uint8_t randr_first_event;
    bool need_redraw;

    // Double-buffered framebuffer (XCB SHM memfd or heap buffer for xcb_put_image, N6).
    bool use_shm;
    uint32_t shm_seg[2];
    int shm_fd[2];
    uint32_t *fb[2];
    bool fb_in_flight[2];
    uint32_t fb_cur;
    size_t fb_bytes;
    uint32_t fb_w, fb_h;
    bool has_rendered;
    // Saved normal window bounds for non-WM fullscreen restore.
    int32_t saved_x, saved_y;
    uint32_t saved_w, saved_h;
} g_x11;

static bool load_xcb_api(void) {
    if (g_xcb.lib) return true;
    void *lib = dlopen("libxcb.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return false;
#define XCB_GET(field, sym) do { \
    void *p = dlsym(lib, "xcb_" #sym); \
    if (!p) { dlclose(lib); return false; } \
    memcpy(&g_xcb.field, &p, sizeof(p)); \
} while (0)
    XCB_GET(connect, connect);
    XCB_GET(connection_has_error, connection_has_error);
    XCB_GET(disconnect, disconnect);
    XCB_GET(get_file_descriptor, get_file_descriptor);
    XCB_GET(get_setup, get_setup);
    XCB_GET(setup_roots_iterator, setup_roots_iterator);
    XCB_GET(screen_next, screen_next);
    XCB_GET(generate_id, generate_id);
    XCB_GET(create_window, create_window);
    XCB_GET(destroy_window, destroy_window);
    XCB_GET(create_gc, create_gc);
    XCB_GET(free_gc, free_gc);
    XCB_GET(map_window, map_window);
    XCB_GET(configure_window, configure_window);
    XCB_GET(change_property, change_property);
    XCB_GET(get_property, get_property);
    XCB_GET(get_property_reply, get_property_reply);
    XCB_GET(get_property_value, get_property_value);
    XCB_GET(get_property_value_length, get_property_value_length);
    XCB_GET(intern_atom, intern_atom);
    XCB_GET(intern_atom_reply, intern_atom_reply);
    XCB_GET(send_event, send_event);
    XCB_GET(put_image, put_image);
    XCB_GET(get_geometry, get_geometry);
    XCB_GET(get_geometry_reply, get_geometry_reply);
    XCB_GET(translate_coordinates, translate_coordinates);
    XCB_GET(translate_coordinates_reply, translate_coordinates_reply);
    XCB_GET(get_keyboard_mapping, get_keyboard_mapping);
    XCB_GET(get_keyboard_mapping_reply, get_keyboard_mapping_reply);
    XCB_GET(get_keyboard_mapping_keysyms, get_keyboard_mapping_keysyms);
    XCB_GET(get_input_focus, get_input_focus);
    XCB_GET(get_input_focus_reply, get_input_focus_reply);
    XCB_GET(query_extension, query_extension);
    XCB_GET(query_extension_reply, query_extension_reply);
    XCB_GET(request_check, request_check);
    XCB_GET(poll_for_event, poll_for_event);
    XCB_GET(flush, flush);
#undef XCB_GET
    g_xcb.lib = lib;

    void *shm = dlopen("libxcb-shm.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (shm) {
        void *p1 = dlsym(shm, "xcb_shm_query_version");
        void *p2 = dlsym(shm, "xcb_shm_query_version_reply");
        void *p3 = dlsym(shm, "xcb_shm_attach_fd_checked");
        void *p4 = dlsym(shm, "xcb_shm_detach");
        void *p5 = dlsym(shm, "xcb_shm_put_image");
        if (p1 && p2 && p3 && p4 && p5) {
            memcpy(&g_xcb.shm_query_version, &p1, sizeof(p1));
            memcpy(&g_xcb.shm_query_version_reply, &p2, sizeof(p2));
            memcpy(&g_xcb.shm_attach_fd_checked, &p3, sizeof(p3));
            memcpy(&g_xcb.shm_detach, &p4, sizeof(p4));
            memcpy(&g_xcb.shm_put_image, &p5, sizeof(p5));
            g_xcb.has_shm = true;
        }
    }

    void *rr = dlopen("libxcb-randr.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (rr) {
        bool ok = true;
#define RR_GET(field, sym) do { \
    void *p = dlsym(rr, "xcb_randr_" #sym); \
    if (!p) ok = false; \
    else memcpy(&g_xcb.field, &p, sizeof(p)); \
} while (0)
        RR_GET(rr_get_res, get_screen_resources_current);
        RR_GET(rr_get_res_reply, get_screen_resources_current_reply);
        RR_GET(rr_res_outputs, get_screen_resources_current_outputs);
        RR_GET(rr_res_outputs_len, get_screen_resources_current_outputs_length);
        RR_GET(rr_res_modes, get_screen_resources_current_modes);
        RR_GET(rr_res_modes_len, get_screen_resources_current_modes_length);
        RR_GET(rr_get_out, get_output_info);
        RR_GET(rr_get_out_reply, get_output_info_reply);
        RR_GET(rr_out_name, get_output_info_name);
        RR_GET(rr_out_name_len, get_output_info_name_length);
        RR_GET(rr_get_crtc, get_crtc_info);
        RR_GET(rr_get_crtc_reply, get_crtc_info_reply);
        RR_GET(rr_get_prim, get_output_primary);
        RR_GET(rr_get_prim_reply, get_output_primary_reply);
        RR_GET(rr_select_input, select_input);
#undef RR_GET
        g_xcb.has_randr = ok;
    }
    return true;
}

static uint32_t x11_intern(const char *name) {
    XcbAtomReply *r = g_xcb.intern_atom_reply(
        g_x11.c, g_xcb.intern_atom(g_x11.c, 0, (uint16_t)strlen(name), name), NULL);
    uint32_t a = r ? r->atom : 0u;
    free(r);
    return a;
}

static void x11_sync(void) {
    if (!g_x11.c) return;
    g_xcb.flush(g_x11.c);
    void *r = g_xcb.get_input_focus_reply(g_x11.c, g_xcb.get_input_focus(g_x11.c), NULL);
    free(r);
}

static void x11_refresh_displays(void) {
    memset(g_displays, 0, sizeof(g_displays));
    g_display_count = 0;
    if (!g_x11.c) return;

    if (g_xcb.has_randr && g_x11.server_has_randr) {
        XcbRResReply *sr = g_xcb.rr_get_res_reply(g_x11.c, g_xcb.rr_get_res(g_x11.c, g_x11.root), NULL);
        if (sr) {
            uint32_t prim_out = 0;
            XcbRPrimReply *pr = g_xcb.rr_get_prim_reply(g_x11.c, g_xcb.rr_get_prim(g_x11.c, g_x11.root), NULL);
            if (pr) { prim_out = pr->output; free(pr); }

            uint32_t *outs = g_xcb.rr_res_outputs(sr);
            int nout = g_xcb.rr_res_outputs_len(sr);
            XcbRModeInfo *modes = g_xcb.rr_res_modes(sr);
            int nmodes = g_xcb.rr_res_modes_len(sr);

            for (int i = 0; i < nout && g_display_count < MAX_DISPLAYS; i++) {
                XcbROutReply *oi = g_xcb.rr_get_out_reply(
                    g_x11.c, g_xcb.rr_get_out(g_x11.c, outs[i], sr->config_timestamp), NULL);
                if (!oi) continue;
                if (oi->connection == 0 && oi->crtc != 0) {
                    XcbRCrtcReply *ci = g_xcb.rr_get_crtc_reply(
                        g_x11.c, g_xcb.rr_get_crtc(g_x11.c, oi->crtc, sr->config_timestamp), NULL);
                    if (ci && ci->width > 0 && ci->height > 0) {
                        LinuxDisplay *d = &g_displays[g_display_count++];
                        memset(d, 0, sizeof(*d));
                        d->used = true;
                        d->id = outs[i];
                        d->xrr_out = outs[i];
                        d->x = ci->x;
                        d->y = ci->y;
                        d->w = ci->width;
                        d->h = ci->height;
                        d->scale = 1;
                        d->refresh_hz = 60;
                        d->primary = (prim_out != 0) ? (outs[i] == prim_out) : (g_display_count == 1);
                        const uint8_t *nm = g_xcb.rr_out_name(oi);
                        int nml = g_xcb.rr_out_name_len(oi);
                        if (nm && nml > 0) copy_cstr(d->name, sizeof(d->name), nm, (size_t)nml);
                        for (int m = 0; m < nmodes; m++) {
                            if (modes[m].id == ci->mode && modes[m].htotal > 0 && modes[m].vtotal > 0) {
                                uint64_t denom = (uint64_t)modes[m].htotal * (uint64_t)modes[m].vtotal;
                                if (denom > 0) {
                                    uint64_t hz = (modes[m].dot_clock + denom / 2u) / denom;
                                    if (hz >= 24 && hz <= 240) d->refresh_hz = (uint32_t)hz;
                                }
                                break;
                            }
                        }
                    }
                    free(ci);
                }
                free(oi);
            }
            free(sr);
        }
    }

    if (g_display_count == 0) {
        LinuxDisplay *d = &g_displays[g_display_count++];
        memset(d, 0, sizeof(*d));
        d->used = true;
        d->id = 1;
        d->x = 0;
        d->y = 0;
        d->w = g_x11.scr_w ? g_x11.scr_w : 1920u;
        d->h = g_x11.scr_h ? g_x11.scr_h : 1080u;
        d->refresh_hz = 60;
        d->scale = 1;
        d->primary = true;
        copy_cstr(d->name, sizeof(d->name), (const uint8_t *)"screen", 6);
    }
    if (g_current_display < 0 || (uint32_t)g_current_display >= g_display_count) {
        g_current_display = primary_display_index();
    }
}

static void x11_update_current_display(void) {
    int32_t cx = g_win_x + (int32_t)(g_win_w / 2u);
    int32_t cy = g_win_y + (int32_t)(g_win_h / 2u);
    for (uint32_t i = 0; i < g_display_count; i++) {
        const LinuxDisplay *d = &g_displays[i];
        if (cx >= d->x && cx < d->x + (int32_t)d->w &&
            cy >= d->y && cy < d->y + (int32_t)d->h) {
            g_current_display = (int32_t)i;
            return;
        }
    }
}

static void x11_free_fb(void) {
    bool had_shm = false;
    for (int i = 0; i < 2; i++) {
        if (g_x11.shm_seg[i] != 0 && g_x11.c) {
            if (g_x11.fb_in_flight[i]) { x11_sync(); g_x11.fb_in_flight[0] = g_x11.fb_in_flight[1] = false; }
            g_xcb.shm_detach(g_x11.c, g_x11.shm_seg[i]);
            g_x11.shm_seg[i] = 0;
            had_shm = true;
        }
        if (g_x11.fb[i]) {
            if (g_x11.shm_fd[i] >= 0) munmap(g_x11.fb[i], g_x11.fb_bytes);
            else free(g_x11.fb[i]);
            g_x11.fb[i] = NULL;
        }
        if (g_x11.shm_fd[i] >= 0) {
            close(g_x11.shm_fd[i]);
            g_x11.shm_fd[i] = -1;
        }
        g_x11.fb_in_flight[i] = false;
    }
    if (had_shm && g_x11.c) g_xcb.flush(g_x11.c);
    g_x11.fb_cur = 0;
    g_x11.fb_bytes = 0;
    g_x11.fb_w = g_x11.fb_h = 0;
}

static bool x11_ensure_fb(uint32_t w, uint32_t h) {
    if (w == 0 || h == 0 || w > ISOPROJ_MAX_SIDE || h > ISOPROJ_MAX_SIDE) return false;
    if (g_x11.fb[0] && g_x11.fb_w == w && g_x11.fb_h == h) return true;
    x11_free_fb();
    size_t bytes = (size_t)w * (size_t)h * 4u;
    if (g_x11.use_shm) {
        bool ok = true;
        for (int i = 0; i < 2; i++) {
            int fd = memfd_create("isoproj-x11-shm", MFD_CLOEXEC);
            if (fd < 0) { ok = false; break; }
            int rc;
            do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
            if (rc != 0) { close(fd); ok = false; break; }
            void *m = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
            if (m == MAP_FAILED) { close(fd); ok = false; break; }
            int dupfd = fcntl(fd, F_DUPFD_CLOEXEC, 0);
            if (dupfd < 0) { munmap(m, bytes); close(fd); ok = false; break; }
            uint32_t seg = g_xcb.generate_id(g_x11.c);
            XcbCookie ck = g_xcb.shm_attach_fd_checked(g_x11.c, seg, dupfd, 1 /* read_only */);
            void *err = g_xcb.request_check(g_x11.c, ck);
            if (err != NULL || g_xcb.connection_has_error(g_x11.c)) {
                free(err);
                munmap(m, bytes);
                close(fd);
                ok = false;
                break;
            }
            g_x11.shm_seg[i] = seg;
            g_x11.shm_fd[i] = fd;
            g_x11.fb[i] = (uint32_t *)m;
        }
        if (ok) {
            g_x11.fb_bytes = bytes;
            g_x11.fb_w = w;
            g_x11.fb_h = h;
            return true;
        }
        // Clean fallback to xcb_put_image if MIT-SHM fd attach is rejected (e.g. forwarded X11).
        g_x11.fb_bytes = bytes;
        x11_free_fb();
        g_x11.use_shm = false;
        if (g_xcb.connection_has_error(g_x11.c)) return false;
    }
    g_x11.fb[0] = (uint32_t *)calloc((size_t)w * (size_t)h, sizeof(uint32_t));
    if (!g_x11.fb[0]) return false;
    g_x11.fb_bytes = bytes;
    g_x11.fb_w = w;
    g_x11.fb_h = h;
    return true;
}

static bool x11_has_ewmh_wm(void) {
    if (!g_x11.c || !g_x11.atom_net_supporting_wm) return false;
    void *r = g_xcb.get_property_reply(
        g_x11.c,
        g_xcb.get_property(g_x11.c, 0, g_x11.root, g_x11.atom_net_supporting_wm, 33 /* WINDOW */, 0, 1),
        NULL);
    bool ok = (r != NULL && g_xcb.get_property_value_length(r) >= 4);
    free(r);
    return ok;
}

static bool open_x11(const char *display_spec) {
    const char *disp = getenv("DISPLAY");
    if (!disp || disp[0] == '\0') return false;
    if (!load_xcb_api()) return false;

    memset(&g_x11, 0, sizeof(g_x11));
    g_x11.shm_fd[0] = -1;
    g_x11.shm_fd[1] = -1;
    g_display_count = 0;
    g_current_display = -1;

    int scr_num = 0;
    g_x11.c = g_xcb.connect(NULL, &scr_num);
    if (!g_x11.c || g_xcb.connection_has_error(g_x11.c)) {
        x11_shutdown();
        return false;
    }
    const uint8_t *setup = g_xcb.get_setup(g_x11.c);
    XcbScreenIter iter = g_xcb.setup_roots_iterator(setup);
    for (int i = 0; i < scr_num && iter.rem > 1; i++) g_xcb.screen_next(&iter);
    if (!iter.data) { x11_shutdown(); return false; }

    g_x11.root = iter.data->root;
    g_x11.depth = iter.data->root_depth;
    g_x11.scr_w = iter.data->width_in_pixels;
    g_x11.scr_h = iter.data->height_in_pixels;
    uint32_t visual = iter.data->root_visual;

    // Fetch core keyboard mapping once.
    g_x11.min_kc = setup[34];
    g_x11.max_kc = setup[35];
    if (g_x11.max_kc >= g_x11.min_kc) {
        uint8_t cnt = (uint8_t)(g_x11.max_kc - g_x11.min_kc + 1u);
        XcbKbdReply *kr = g_xcb.get_keyboard_mapping_reply(
            g_x11.c, g_xcb.get_keyboard_mapping(g_x11.c, g_x11.min_kc, cnt), NULL);
        if (kr && kr->keysyms_per_keycode > 0) {
            size_t nsyms = (size_t)cnt * (size_t)kr->keysyms_per_keycode;
            g_x11.keysyms = (uint32_t *)malloc(nsyms * sizeof(uint32_t));
            if (g_x11.keysyms) {
                memcpy(g_x11.keysyms, g_xcb.get_keyboard_mapping_keysyms(kr), nsyms * sizeof(uint32_t));
                g_x11.kpk = kr->keysyms_per_keycode;
            }
        }
        free(kr);
    }

    if (g_xcb.has_shm) {
        XcbQueryExtReply *qr = g_xcb.query_extension_reply(
            g_x11.c, g_xcb.query_extension(g_x11.c, 7, "MIT-SHM"), NULL);
        bool present = (qr != NULL && qr->present != 0);
        free(qr);
        if (present) {
            XcbShmVerReply *vr = g_xcb.shm_query_version_reply(
                g_x11.c, g_xcb.shm_query_version(g_x11.c), NULL);
            if (vr && (vr->major_version > 1u || (vr->major_version == 1u && vr->minor_version >= 2u))) {
                g_x11.use_shm = true;
            }
            free(vr);
        }
    }

    if (g_xcb.has_randr) {
        XcbQueryExtReply *qr = g_xcb.query_extension_reply(
            g_x11.c, g_xcb.query_extension(g_x11.c, 5, "RANDR"), NULL);
        if (qr && qr->present != 0) {
            g_x11.server_has_randr = true;
            g_x11.randr_first_event = qr->first_event;
        }
        free(qr);
    }

    x11_refresh_displays();
    if (g_xcb.has_randr && g_x11.server_has_randr) {
        g_xcb.rr_select_input(g_x11.c, g_x11.root, 1u /* RRScreenChangeNotifyMask */);
    }

    int32_t di = find_display_index(display_spec, false);
    if (di < 0) di = primary_display_index();
    int32_t init_x = 0, init_y = 0;
    if (di >= 0 && (uint32_t)di < g_display_count) {
        g_current_display = di;
        const LinuxDisplay *d = &g_displays[di];
        if (g_win_w > d->w && d->w >= 160u) g_win_w = d->w;
        if (g_win_h > d->h && d->h >= 90u) g_win_h = d->h;
        init_x = d->x + (int32_t)(d->w - g_win_w) / 2;
        init_y = d->y + (int32_t)(d->h - g_win_h) / 2;
    }
    g_win_x = init_x;
    g_win_y = init_y;
    g_x11.saved_x = init_x;
    g_x11.saved_y = init_y;
    g_x11.saved_w = g_win_w;
    g_x11.saved_h = g_win_h;

    g_x11.win = g_xcb.generate_id(g_x11.c);
    uint32_t ev_mask =
        (1u << 0)  /* KeyPress */ |
        (1u << 1)  /* KeyRelease */ |
        (1u << 2)  /* ButtonPress */ |
        (1u << 15) /* Exposure */ |
        (1u << 16) /* VisibilityChange */ |
        (1u << 17) /* StructureNotify */ |
        (1u << 22) /* PropertyChange */;
    uint32_t vals[2] = { 0u /* black pixel */, ev_mask };
    g_xcb.create_window(g_x11.c, g_x11.depth, g_x11.win, g_x11.root,
                        (int16_t)init_x, (int16_t)init_y,
                        (uint16_t)g_win_w, (uint16_t)g_win_h,
                        0, 1 /* INPUT_OUTPUT */, visual,
                        (1u << 1) /* CW_BACK_PIXEL */ | (1u << 11) /* CW_EVENT_MASK */, vals);

    g_x11.gc = g_xcb.generate_id(g_x11.c);
    uint32_t gc_vals[1] = { 0u /* graphics_exposures = False */ };
    g_xcb.create_gc(g_x11.c, g_x11.gc, g_x11.win, (1u << 16) /* GC_GRAPHICS_EXPOSURES */, gc_vals);

    g_x11.atom_wm_protocols = x11_intern("WM_PROTOCOLS");
    g_x11.atom_wm_delete = x11_intern("WM_DELETE_WINDOW");
    g_x11.atom_utf8 = x11_intern("UTF8_STRING");
    g_x11.atom_net_wm_name = x11_intern("_NET_WM_NAME");
    g_x11.atom_net_wm_pid = x11_intern("_NET_WM_PID");
    g_x11.atom_net_wm_state = x11_intern("_NET_WM_STATE");
    g_x11.atom_net_wm_fs = x11_intern("_NET_WM_STATE_FULLSCREEN");
    g_x11.atom_net_wm_above = x11_intern("_NET_WM_STATE_ABOVE");
    g_x11.atom_net_wm_hidden = x11_intern("_NET_WM_STATE_HIDDEN");
    g_x11.atom_net_supporting_wm = x11_intern("_NET_SUPPORTING_WM_CHECK");

    if (g_x11.atom_wm_protocols && g_x11.atom_wm_delete) {
        g_xcb.change_property(g_x11.c, 0 /* REPLACE */, g_x11.win,
                              g_x11.atom_wm_protocols, 4 /* ATOM */, 32, 1, &g_x11.atom_wm_delete);
    }
    static const char wm_class[] = "isocast-projector\0Isocast";
    g_xcb.change_property(g_x11.c, 0, g_x11.win, 67 /* WM_CLASS */, 31 /* STRING */, 8,
                          (uint32_t)sizeof(wm_class), wm_class);
    uint32_t pid = (uint32_t)getpid();
    if (g_x11.atom_net_wm_pid) {
        g_xcb.change_property(g_x11.c, 0, g_x11.win, g_x11.atom_net_wm_pid, 6 /* CARDINAL */, 32, 1, &pid);
    }
    if (g_always_on_top && g_x11.atom_net_wm_state && g_x11.atom_net_wm_above) {
        g_xcb.change_property(g_x11.c, 0, g_x11.win, g_x11.atom_net_wm_state, 4 /* ATOM */, 32, 1,
                              &g_x11.atom_net_wm_above);
    }
    x11_set_title_impl(g_title);
    g_xcb.map_window(g_x11.c, g_x11.win);
    g_xcb.flush(g_x11.c);

    g_backend = BACKEND_X11;
    return true;
}

static void x11_set_title_impl(const char *title) {
    if (!g_x11.c || !g_x11.win) return;
    uint32_t len = (uint32_t)strlen(title);
    g_xcb.change_property(g_x11.c, 0, g_x11.win, 39 /* WM_NAME */, 31 /* STRING */, 8, len, title);
    if (g_x11.atom_net_wm_name && g_x11.atom_utf8) {
        g_xcb.change_property(g_x11.c, 0, g_x11.win, g_x11.atom_net_wm_name, g_x11.atom_utf8, 8, len, title);
    }
    g_xcb.flush(g_x11.c);
}

static void x11_set_frame_impl(double x, double y, double w, double h) {
    if (!g_x11.c || !g_x11.win || g_fullscreen || w < 16.0 || h < 16.0) return;
    int32_t ix = (int32_t)lround(x);
    int32_t iy = (int32_t)lround(y);
    uint32_t iw = (uint32_t)lround(w);
    uint32_t ih = (uint32_t)lround(h);
    int32_t vals[4] = { ix, iy, (int32_t)iw, (int32_t)ih };
    g_xcb.configure_window(g_x11.c, g_x11.win, 1u | 2u | 4u | 8u, vals);
    g_xcb.flush(g_x11.c);
    g_win_x = ix;
    g_win_y = iy;
    g_win_w = iw;
    g_win_h = ih;
    g_x11.saved_x = ix;
    g_x11.saved_y = iy;
    g_x11.saved_w = iw;
    g_x11.saved_h = ih;
    x11_update_current_display();
    relayout_tiles();
}

static bool x11_set_fullscreen_impl(bool on, int32_t disp_idx) {
    if (!g_x11.c || !g_x11.win) return false;
    if (on && disp_idx >= 0 && (uint32_t)disp_idx < g_display_count) {
        const LinuxDisplay *d = &g_displays[disp_idx];
        if (!g_fullscreen) {
            g_x11.saved_x = g_win_x;
            g_x11.saved_y = g_win_y;
            g_x11.saved_w = g_win_w;
            g_x11.saved_h = g_win_h;
        }
        int32_t mv[2] = { d->x + (int32_t)d->w / 4, d->y + (int32_t)d->h / 4 };
        g_xcb.configure_window(g_x11.c, g_x11.win, 1u | 2u, mv);
        g_current_display = disp_idx;
    }

    if (x11_has_ewmh_wm() && g_x11.atom_net_wm_state && g_x11.atom_net_wm_fs) {
        XcbClientMsgEv ev;
        memset(&ev, 0, sizeof(ev));
        ev.response_type = 33; // ClientMessage
        ev.format = 32;
        ev.window = g_x11.win;
        ev.type = g_x11.atom_net_wm_state;
        ev.data32[0] = on ? 1u : 0u; // _NET_WM_STATE_ADD / REMOVE
        ev.data32[1] = g_x11.atom_net_wm_fs;
        ev.data32[2] = 0;
        ev.data32[3] = 1u; // normal application source
        g_xcb.send_event(g_x11.c, 0, g_x11.root, (1u << 19) | (1u << 20), (const char *)&ev);
        g_xcb.flush(g_x11.c);
    } else {
        // Bare X server without an EWMH WM (e.g. Xvfb): resize directly to display bounds.
        if (on) {
            if (!g_fullscreen) {
                g_x11.saved_x = g_win_x;
                g_x11.saved_y = g_win_y;
                g_x11.saved_w = g_win_w;
                g_x11.saved_h = g_win_h;
            }
            int32_t di = (disp_idx >= 0) ? disp_idx : ((g_current_display >= 0) ? g_current_display : 0);
            int32_t dx = 0, dy = 0;
            uint32_t dw = g_x11.scr_w ? g_x11.scr_w : g_win_w;
            uint32_t dh = g_x11.scr_h ? g_x11.scr_h : g_win_h;
            if ((uint32_t)di < g_display_count) {
                dx = g_displays[di].x;
                dy = g_displays[di].y;
                dw = g_displays[di].w;
                dh = g_displays[di].h;
            }
            int32_t vals[4] = { dx, dy, (int32_t)dw, (int32_t)dh };
            g_xcb.configure_window(g_x11.c, g_x11.win, 1u | 2u | 4u | 8u, vals);
            g_win_x = dx; g_win_y = dy; g_win_w = dw; g_win_h = dh;
            g_fullscreen = true;
            relayout_tiles();
            x11_present_impl(false);
            emit_geometry(ISOPROJ_GEOM_RESIZED);
        } else if (g_fullscreen) {
            int32_t vals[4] = { g_x11.saved_x, g_x11.saved_y, (int32_t)g_x11.saved_w, (int32_t)g_x11.saved_h };
            g_xcb.configure_window(g_x11.c, g_x11.win, 1u | 2u | 4u | 8u, vals);
            g_win_x = g_x11.saved_x; g_win_y = g_x11.saved_y;
            g_win_w = g_x11.saved_w; g_win_h = g_x11.saved_h;
            g_fullscreen = false;
            relayout_tiles();
            x11_present_impl(false);
            emit_geometry(ISOPROJ_GEOM_RESIZED);
        }
    }
    return true;
}

static bool x11_blit_fb(uint32_t slot, bool flush_now) {
    if (!g_x11.c || !g_x11.win || slot >= 2u || !g_x11.fb[slot] || g_x11.fb_w == 0 || g_x11.fb_h == 0) {
        return false;
    }
    if (g_xcb.connection_has_error(g_x11.c)) return false;
    if (g_x11.use_shm && g_x11.shm_seg[slot] != 0) {
        g_xcb.shm_put_image(g_x11.c, g_x11.win, g_x11.gc,
                            (uint16_t)g_x11.fb_w, (uint16_t)g_x11.fb_h,
                            0, 0, (uint16_t)g_x11.fb_w, (uint16_t)g_x11.fb_h,
                            0, 0, g_x11.depth, 2 /* Z_PIXMAP */, 0, g_x11.shm_seg[slot], 0);
        g_x11.fb_in_flight[slot] = true;
    } else {
        // Strip-chunked xcb_put_image stays well below X11 max request size at any resolution.
        const uint32_t strip_h = 64u;
        for (uint32_t y = 0; y < g_x11.fb_h; y += strip_h) {
            uint32_t h = (y + strip_h <= g_x11.fb_h) ? strip_h : (g_x11.fb_h - y);
            const uint8_t *src = (const uint8_t *)(g_x11.fb[slot] + (size_t)y * g_x11.fb_w);
            g_xcb.put_image(g_x11.c, 2 /* Z_PIXMAP */, g_x11.win, g_x11.gc,
                            (uint16_t)g_x11.fb_w, (uint16_t)h,
                            0, (int16_t)y, 0, g_x11.depth,
                            (uint32_t)((size_t)g_x11.fb_w * (size_t)h * 4u), src);
        }
    }
    if (flush_now) {
        x11_sync();
        g_x11.fb_in_flight[0] = false;
        g_x11.fb_in_flight[1] = false;
    } else {
        g_xcb.flush(g_x11.c);
    }
    return !g_xcb.connection_has_error(g_x11.c);
}

static bool x11_present_impl(bool flush_now) {
    if (!g_x11.c || !g_x11.win) return false;
    uint32_t w = (g_win_w < 16u) ? 16u : g_win_w;
    uint32_t h = (g_win_h < 16u) ? 16u : g_win_h;
    if (w > ISOPROJ_MAX_SIDE || h > ISOPROJ_MAX_SIDE) return false;
    if (!x11_ensure_fb(w, h)) return false;
    uint32_t slot = (g_x11.use_shm && g_x11.fb[1] != NULL) ? (g_x11.fb_cur ^ 1u) : 0u;
    if (g_x11.use_shm && g_x11.fb_in_flight[slot]) {
        x11_sync();
        g_x11.fb_in_flight[0] = false;
        g_x11.fb_in_flight[1] = false;
    }
    composite_framebuffer(g_x11.fb[slot], w, h);
    g_x11.fb_cur = slot;
    g_x11.has_rendered = true;
    return x11_blit_fb(slot, flush_now);
}

static int x11_display_fd_impl(void) {
    return g_x11.c ? g_xcb.get_file_descriptor(g_x11.c) : -1;
}

static void x11_check_wm_state(void) {
    if (!g_x11.c || !g_x11.atom_net_wm_state) return;
    void *r = g_xcb.get_property_reply(
        g_x11.c,
        g_xcb.get_property(g_x11.c, 0, g_x11.win, g_x11.atom_net_wm_state, 4 /* ATOM */, 0, 32),
        NULL);
    if (!r) return;
    bool fs = false, hidden = false;
    const uint32_t *atoms = (const uint32_t *)g_xcb.get_property_value(r);
    int len = g_xcb.get_property_value_length(r) / 4;
    for (int i = 0; i < len; i++) {
        if (atoms[i] == g_x11.atom_net_wm_fs) fs = true;
        if (atoms[i] == g_x11.atom_net_wm_hidden) hidden = true;
    }
    free(r);
    bool was_hidden = g_minimized;
    bool changed = (fs != g_fullscreen || hidden != g_minimized);
    g_fullscreen = fs;
    g_minimized = hidden;
    if (hidden) {
        emit_visibility(false, true);
    } else if (was_hidden) {
        emit_visibility(true, false);
        g_x11.need_redraw = true;
    }
    if (changed) emit_geometry(ISOPROJ_GEOM_RESIZED);
}

static uint32_t x11_lookup_sym(uint8_t kc, uint16_t state) {
    if (!g_x11.keysyms || g_x11.kpk == 0 || kc < g_x11.min_kc || kc > g_x11.max_kc) return 0;
    size_t row = (size_t)(kc - g_x11.min_kc) * (size_t)g_x11.kpk;
    bool shift = (state & 1u) != 0;
    uint32_t s = (shift && g_x11.kpk > 1 && g_x11.keysyms[row + 1u] != 0)
                 ? g_x11.keysyms[row + 1u] : g_x11.keysyms[row];
    return s;
}

static void x11_pump_impl(void) {
    if (!g_x11.c) return;
    if (g_xcb.connection_has_error(g_x11.c)) {
        push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
        return;
    }
    bool need_redraw = false;
    XcbEv *ev = NULL;
    while ((ev = g_xcb.poll_for_event(g_x11.c)) != NULL) {
        uint8_t rt = ev->response_type & 0x7Fu;
        if (rt == 12 /* Expose */) {
            need_redraw = true;
        } else if (rt == 22 /* ConfigureNotify */) {
            const XcbConfigEv *ce = (const XcbConfigEv *)ev;
            if (ce->window == g_x11.win) {
                bool resized = (ce->width != g_win_w || ce->height != g_win_h);
                int32_t old_disp = g_current_display;
                g_win_w = ce->width;
                g_win_h = ce->height;
                XcbTransReply *tr = g_xcb.translate_coordinates_reply(
                    g_x11.c, g_xcb.translate_coordinates(g_x11.c, g_x11.win, g_x11.root, 0, 0), NULL);
                if (tr) {
                    g_win_x = tr->dst_x;
                    g_win_y = tr->dst_y;
                    free(tr);
                } else {
                    g_win_x = ce->x;
                    g_win_y = ce->y;
                }
                x11_update_current_display();
                uint32_t fl = ISOPROJ_GEOM_MOVED;
                if (resized) { fl |= ISOPROJ_GEOM_RESIZED; relayout_tiles(); need_redraw = true; }
                if (g_current_display != old_disp) fl |= ISOPROJ_GEOM_SCREEN;
                emit_geometry(fl);
            }
        } else if (rt == 33 /* ClientMessage */) {
            const XcbClientMsgEv *cm = (const XcbClientMsgEv *)ev;
            if (cm->type == g_x11.atom_wm_protocols && cm->data32[0] == g_x11.atom_wm_delete) {
                push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            }
        } else if (rt == 18 /* UnmapNotify */) {
            g_minimized = true;
            emit_visibility(false, true);
        } else if (rt == 19 /* MapNotify */) {
            g_minimized = false;
            emit_visibility(true, false);
            need_redraw = true;
        } else if (rt == 15 /* VisibilityNotify */) {
            const XcbVisEv *ve = (const XcbVisEv *)ev;
            if (!g_minimized) {
                emit_visibility(ve->state != 2u /* VisibilityFullyObscured */, false);
            }
        } else if (rt == 28 /* PropertyNotify */) {
            const XcbPropEv *pe = (const XcbPropEv *)ev;
            if (pe->atom == g_x11.atom_net_wm_state) x11_check_wm_state();
        } else if (rt == 4 /* ButtonPress */) {
            const XcbInputEv *be = (const XcbInputEv *)ev;
            if (be->detail == 1u) handle_pointer_click(be->event_x, be->event_y);
        } else if (rt == 3 /* KeyRelease */) {
            const XcbInputEv *ke = (const XcbInputEv *)ev;
            g_x11.has_rel = true;
            g_x11.last_rel_kc = ke->detail;
            g_x11.last_rel_time = ke->time;
        } else if (rt == 2 /* KeyPress */) {
            const XcbInputEv *ke = (const XcbInputEv *)ev;
            bool rep = (g_x11.has_rel && g_x11.last_rel_kc == ke->detail && g_x11.last_rel_time == ke->time);
            g_x11.has_rel = false;
            uint32_t sym = x11_lookup_sym(ke->detail, ke->state);
            if (sym != 0) {
                handle_keysym(sym,
                              (ke->state & (1u << 2)) != 0 /* Control */,
                              (ke->state & (1u << 3)) != 0 /* Mod1/Alt */,
                              (ke->state & (1u << 0)) != 0 /* Shift */,
                              (ke->state & (1u << 6)) != 0 /* Mod4/Super */,
                              rep);
            }
        } else if (g_x11.server_has_randr && g_x11.randr_first_event > 0 && rt == g_x11.randr_first_event) {
            // RandR ScreenChangeNotify (extension event).
            x11_refresh_displays();
            push_ev(ISOPROJ_EV_DISPLAYS, 0, 0, 0);
        }
        free(ev);
    }
    if (g_x11.need_redraw) {
        need_redraw = true;
        g_x11.need_redraw = false;
    }
    if (need_redraw) {
        if (!g_x11.has_rendered || g_x11.fb_w != g_win_w || g_x11.fb_h != g_win_h) {
            (void)x11_present_impl(false);
        } else {
            (void)x11_blit_fb(g_x11.fb_cur, false);
        }
    }
}

static uint64_t x11_window_id_impl(void) {
    return (uint64_t)g_x11.win;
}

static void x11_shutdown(void) {
    x11_free_fb();
    free(g_x11.keysyms);
    g_x11.keysyms = NULL;
    if (g_x11.c) {
        if (g_x11.gc) { g_xcb.free_gc(g_x11.c, g_x11.gc); g_x11.gc = 0; }
        if (g_x11.win) { g_xcb.destroy_window(g_x11.c, g_x11.win); g_x11.win = 0; }
        g_xcb.flush(g_x11.c);
        g_xcb.disconnect(g_x11.c);
        g_x11.c = NULL;
    }
    g_display_count = 0;
}

static bool present_frame(bool flush_now) {
    if (g_backend == BACKEND_WAYLAND) return wl_present_impl(flush_now);
    if (g_backend == BACKEND_X11) return x11_present_impl(flush_now);
    return false;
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

    signal(SIGPIPE, SIG_IGN);
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    sigaddset(&mask, SIGINT);
    sigaddset(&mask, SIGTERM);
    (void)sigprocmask(SIG_BLOCK, &mask, NULL);
    g_sig_fd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);

    for (int i = 0; i < ISOPROJ_MAX_FDS; i++) {
        g_fds[i] = (WatchedFd){ -1, false, false };
    }
    memset(g_tiles, 0, sizeof(g_tiles));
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
    g_always_on_top = (always_on_top != 0);
    g_scale = 1;
    g_win_w = (width_pt >= 160u) ? width_pt : 960u;
    g_win_h = (height_pt >= 90u) ? height_pt : 540u;
    copy_cstr(g_title, sizeof(g_title), title, title_len);
    if (g_title[0] == '\0') copy_cstr(g_title, sizeof(g_title), (const uint8_t *)"Isocast Projector", 17);

    char dspec[128];
    copy_cstr(dspec, sizeof(dspec), display, display_len);

    // Match Blood app (pkg/ui/linux/shell_linux.c): Wayland first when WAYLAND_DISPLAY
    // is set, falling back to X11 when DISPLAY is set.
    if (!open_wayland() && !open_x11(dspec)) {
        if (g_sig_fd >= 0) { close(g_sig_fd); g_sig_fd = -1; }
        return 0;
    }

    relayout_tiles();
    present_frame(false);
    g_inited = true;
    emit_geometry(ISOPROJ_GEOM_RESIZED);
    return 1;
}

void isoproj_host_shutdown(void) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        free(g_tiles[i].hdr_cache);
        free(g_tiles[i].msg_cache);
        memset(&g_tiles[i], 0, sizeof(g_tiles[i]));
    }
    if (g_backend == BACKEND_WAYLAND) wl_shutdown();
    else if (g_backend == BACKEND_X11) x11_shutdown();
    g_backend = BACKEND_NONE;
    if (g_sig_fd >= 0) { close(g_sig_fd); g_sig_fd = -1; }
    isoproj_surface_shutdown();
    g_inited = false;
}

// --- POSIX Unix-socket IPC ---

int32_t isoproj_ipc_connect(const uint8_t *sock_path, size_t sock_len) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    if (!sock_path || sock_len == 0 || sock_len >= sizeof(addr.sun_path) ||
        memchr(sock_path, 0, sock_len) != NULL) {
        return -1;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return -1;
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, sock_path, sock_len);
    addr.sun_path[sock_len] = '\0';
    int rc;
    do {
        rc = connect(fd, (const struct sockaddr *)&addr, (socklen_t)sizeof(addr));
    } while (rc < 0 && errno == EINTR);
    if (rc != 0) {
        close(fd);
        return -1;
    }
    struct ucred cred;
    socklen_t clen = sizeof(cred);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &clen) != 0 ||
        clen < sizeof(cred) || cred.uid != geteuid()) {
        close(fd);
        return -1;
    }
    return fd;
}

void isoproj_ipc_close(int32_t handle) {
    if (handle >= 0) close(handle);
}

int32_t isoproj_ipc_read(int32_t handle, uint8_t *buf, size_t cap) {
    if (handle < 0 || !buf || cap == 0) return -2;
    size_t want = (cap > 65536u) ? 65536u : cap;
    for (int tries = 0; tries < 4; tries++) {
        ssize_t n = recv(handle, buf, want, MSG_DONTWAIT);
        if (n >= 0) return (int32_t)n;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    return -1;
}

int32_t isoproj_stdin_read(uint8_t *buf, size_t cap) {
    if (!buf || cap == 0) return -2;
    struct pollfd p = { .fd = 0, .events = POLLIN, .revents = 0 };
    int pr = poll(&p, 1, 0);
    if (pr == 0) return -1;
    if (pr < 0) return (errno == EINTR) ? -1 : -2;
    if ((p.revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) == 0) return -1;
    size_t want = (cap > 65536u) ? 65536u : cap;
    for (int tries = 0; tries < 4; tries++) {
        ssize_t n = read(0, buf, want);
        if (n >= 0) return (int32_t)n;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    return -1;
}

int32_t isoproj_ipc_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle < 0 || !data || len == 0) return -2;
    size_t want = (len > 65536u) ? 65536u : len;
    for (int tries = 0; tries < 4; tries++) {
        ssize_t n = send(handle, data, want, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) return (int32_t)n;
        if (n == 0) return -1;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    return -1;
}

uint32_t isoproj_host_watch_fd(uint32_t tag, int32_t fd, uint32_t want_read, uint32_t want_write) {
    if (tag >= ISOPROJ_MAX_FDS || fd < 0) return 0;
    g_fds[tag].fd = fd;
    g_fds[tag].want_r = (want_read != 0);
    g_fds[tag].want_w = (want_write != 0);
    return 1;
}

void isoproj_host_unwatch_fd(uint32_t tag) {
    if (tag >= ISOPROJ_MAX_FDS) return;
    g_fds[tag] = (WatchedFd){ -1, false, false };
}

uint32_t isoproj_screen_refresh_hz(void) {
    if (g_current_display >= 0 && (uint32_t)g_current_display < MAX_DISPLAYS &&
        g_displays[g_current_display].used) {
        uint32_t hz = g_displays[g_current_display].refresh_hz;
        if (hz >= 24u && hz <= 240u) return hz;
    }
    return 60u;
}

static void drain_signals(void) {
    if (g_sig_fd < 0) return;
    struct signalfd_siginfo si;
    while (read(g_sig_fd, &si, sizeof(si)) == (ssize_t)sizeof(si)) {
        if (si.ssi_signo == SIGUSR1) push_ev(ISOPROJ_EV_STATS_SIG, 0, 0, 0);
        else if (si.ssi_signo == SIGINT || si.ssi_signo == SIGTERM) push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
    }
}

uint32_t isoproj_host_wait(
    int64_t timeout_us,
    uint32_t hold_feeds,
    uint64_t *out_masks, size_t out_masks_len,
    uint64_t *out_events, size_t out_events_len)
{
    if (g_tx_open) (void)isoproj_tx_commit(0);

    bool held = (hold_feeds != 0 && timeout_us != 0);
    if (g_backend == BACKEND_WAYLAND) wl_pump_impl();
    else if (g_backend == BACKEND_X11) x11_pump_impl();
    drain_signals();

    bool wl_prepared = false;
    if (g_backend == BACKEND_WAYLAND && g_wl.dpy) {
        while (g_wl_api.prepare_read(g_wl.dpy) != 0) {
            if (g_wl_api.dispatch_pending(g_wl.dpy) < 0) {
                push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
                break;
            }
        }
        if (g_ev_count == 0) {
            wl_prepared = true;
            g_wl_api.flush(g_wl.dpy);
        } else {
            g_wl_api.cancel_read(g_wl.dpy);
        }
    }

    struct pollfd pfds[ISOPROJ_MAX_FDS + 2];
    int32_t ptags[ISOPROJ_MAX_FDS + 2]; // >=0 watched tag, -1 signal fd, -2 display fd
    nfds_t nf = 0;

    if (g_sig_fd >= 0) {
        pfds[nf] = (struct pollfd){ .fd = g_sig_fd, .events = POLLIN, .revents = 0 };
        ptags[nf++] = -1;
    }
    int dfd = (g_backend == BACKEND_WAYLAND) ? wl_display_fd_impl()
            : (g_backend == BACKEND_X11) ? x11_display_fd_impl() : -1;
    if (dfd >= 0) {
        pfds[nf] = (struct pollfd){ .fd = dfd, .events = POLLIN, .revents = 0 };
        ptags[nf++] = -2;
    }
    for (uint32_t tag = 0; tag < ISOPROJ_MAX_FDS; tag++) {
        if (g_fds[tag].fd < 0) continue;
        short evs = 0;
        if (g_fds[tag].want_r && !(held && tag < ISOPROJ_MAX_TILES)) evs |= POLLIN;
        if (g_fds[tag].want_w) evs |= POLLOUT;
        if (evs == 0) continue;
        pfds[nf] = (struct pollfd){ .fd = g_fds[tag].fd, .events = evs, .revents = 0 };
        ptags[nf++] = (int32_t)tag;
    }

    int timeout_ms = 0;
    if (g_ev_count > 0) {
        timeout_ms = 0;
    } else if (timeout_us < 0) {
        timeout_ms = -1;
    } else if (timeout_us == 0) {
        timeout_ms = 0;
    } else {
        int64_t ms = (timeout_us + 999) / 1000;
        timeout_ms = (ms > 60000) ? 60000 : (int)ms;
    }

    int pr = poll(pfds, nf, timeout_ms);
    if (pr < 0 && errno != EINTR) pr = 0;

    uint64_t rmask = 0;
    uint64_t wmask = 0;
    bool dpy_ready = false;

    if (pr > 0) {
        for (nfds_t i = 0; i < nf; i++) {
            short re = pfds[i].revents;
            if (re == 0) continue;
            if (ptags[i] == -1) {
                drain_signals();
            } else if (ptags[i] == -2) {
                if ((re & (POLLIN | POLLHUP | POLLERR)) != 0) dpy_ready = true;
            } else {
                uint32_t tag = (uint32_t)ptags[i];
                if ((re & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) != 0) rmask |= (1uLL << tag);
                if ((re & POLLOUT) != 0) wmask |= (1uLL << tag);
            }
        }
    }

    if (g_backend == BACKEND_WAYLAND && g_wl.dpy) {
        if (wl_prepared) {
            if (dpy_ready) {
                if (g_wl_api.read_events(g_wl.dpy) < 0) push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            } else {
                g_wl_api.cancel_read(g_wl.dpy);
            }
        }
        wl_pump_impl();
    } else if (g_backend == BACKEND_X11 && dpy_ready) {
        x11_pump_impl();
    }

    // When feed reads were suppressed during coalesce, re-poll them non-blockingly if waking.
    if (held) {
        struct pollfd fp[ISOPROJ_MAX_TILES];
        uint32_t ft[ISOPROJ_MAX_TILES];
        nfds_t fn = 0;
        for (uint32_t tag = 0; tag < ISOPROJ_MAX_TILES; tag++) {
            if (g_fds[tag].fd >= 0 && g_fds[tag].want_r) {
                fp[fn] = (struct pollfd){ .fd = g_fds[tag].fd, .events = POLLIN, .revents = 0 };
                ft[fn++] = tag;
            }
        }
        if (fn > 0 && poll(fp, fn, 0) > 0) {
            for (nfds_t i = 0; i < fn; i++) {
                if ((fp[i].revents & (POLLIN | POLLHUP | POLLERR)) != 0) rmask |= (1uLL << ft[i]);
            }
        }
    }

    if (out_masks && out_masks_len >= 4) {
        out_masks[0] = rmask;
        out_masks[1] = wmask;
        out_masks[2] = g_committed_seq;
        out_masks[3] = isoproj_now_ns();
    }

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
    return n;
}

uint64_t isoproj_window_id(void) {
    if (g_backend == BACKEND_X11) return x11_window_id_impl();
    return (g_backend == BACKEND_WAYLAND && g_wl.surface) ? (uint64_t)(uintptr_t)g_wl.surface : 0uLL;
}

void isoproj_window_set_title(const uint8_t *title, size_t len) {
    char next[256];
    copy_cstr(next, sizeof(next), title, len);
    if (strcmp(next, g_title) == 0) return;
    memcpy(g_title, next, sizeof(g_title));
    if (g_backend == BACKEND_WAYLAND) wl_set_title_impl(g_title);
    else if (g_backend == BACKEND_X11) x11_set_title_impl(g_title);
}

void isoproj_window_set_frame(double x, double y, double w, double h) {
    if (g_backend == BACKEND_X11) {
        x11_set_frame_impl(x, y, w, h);
    } else if (g_backend == BACKEND_WAYLAND && !g_fullscreen && w >= 16.0 && h >= 16.0) {
        // Wayland toplevels cannot set absolute coordinates, only logical size.
        g_win_w = (uint32_t)lround(w);
        g_win_h = (uint32_t)lround(h);
        relayout_tiles();
        wl_present_impl(false);
    }
}

uint32_t isoproj_window_set_fullscreen(uint32_t on, const uint8_t *display, size_t display_len, uint32_t strict_id) {
    if (g_backend == BACKEND_NONE) return 0;
    if (!on) {
        bool ok = (g_backend == BACKEND_WAYLAND) ? wl_set_fullscreen_impl(false, -1)
                                                 : x11_set_fullscreen_impl(false, -1);
        return ok ? 1u : 0u;
    }
    int32_t di = -1;
    if (display && display_len > 0) {
        char spec[128];
        copy_cstr(spec, sizeof(spec), display, display_len);
        di = find_display_index(spec, strict_id != 0);
        if (di < 0) return 0;
    }
    bool ok = (g_backend == BACKEND_WAYLAND) ? wl_set_fullscreen_impl(true, di)
                                             : x11_set_fullscreen_impl(true, di);
    return ok ? 1u : 0u;
}

uint32_t isoproj_window_has_display(const uint8_t *display, size_t display_len, uint32_t strict_id) {
    char spec[128];
    copy_cstr(spec, sizeof(spec), display, display_len);
    return (find_display_index(spec, strict_id != 0) >= 0) ? 1u : 0u;
}

uint32_t isoproj_window_match_display(const uint8_t *display, size_t display_len) {
    if (!display || display_len == 0 || g_display_count == 0) return 0;
    char spec[128];
    copy_cstr(spec, sizeof(spec), display, display_len);
    int32_t cur = (g_current_display >= 0 && (uint32_t)g_current_display < MAX_DISPLAYS && g_displays[g_current_display].used)
                  ? g_current_display : primary_display_index();
    if (cur < 0) return 0;
    const LinuxDisplay *d = &g_displays[cur];
    if (ascii_ieq(spec, "main")) {
        return (d->primary || g_display_count == 1u) ? 1u : 0u;
    }
    if (d->name[0] != '\0' && strcmp(d->name, spec) == 0) return 1u;
    if (d->desc[0] != '\0' && strcmp(d->desc, spec) == 0) return 1u;
    return 0u;
}

uint64_t isoproj_window_pixel_size(void) {
    uint32_t pw = g_win_w * g_scale;
    uint32_t ph = g_win_h * g_scale;
    if (pw < 16u) pw = 16u;
    if (ph < 16u) ph = 16u;
    return ((uint64_t)pw << 32) | (uint64_t)ph;
}

uint32_t isoproj_window_get_placement(double *out_rect, size_t rect_len, uint8_t *out_disp, size_t disp_len) {
    if (!out_rect || rect_len < 6) return 0;
    out_rect[0] = (double)g_win_x;
    out_rect[1] = (double)g_win_y;
    out_rect[2] = (double)g_win_w;
    out_rect[3] = (double)g_win_h;
    out_rect[4] = g_fullscreen ? 1.0 : 0.0;
    out_rect[5] = g_minimized ? 1.0 : 0.0;
    if (!out_disp || disp_len == 0 || g_display_count == 0) return 0;
    int32_t cur = (g_current_display >= 0 && (uint32_t)g_current_display < MAX_DISPLAYS && g_displays[g_current_display].used)
                  ? g_current_display : primary_display_index();
    if (cur < 0) return 0;
    const char *nm = g_displays[cur].name[0] ? g_displays[cur].name : "main";
    size_t n = strlen(nm);
    if (n > disp_len) return 0;
    memcpy(out_disp, nm, n);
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
    if ((!vis || empty) && t->last_handle != 0) {
        t->last_handle = 0;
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
        if (t->last_handle != 0) {
            t->last_handle = 0;
            t->uv_x = 0.0; t->uv_y = 0.0; t->uv_w = 1.0; t->uv_h = 1.0;
            g_tx_open = true;
            g_tx_has_surface = true;
            g_tx_has_clear = true;
        }
        return;
    }
    IsoProjLinuxSurface check;
    if (!isoproj_surface_borrow(handle, &check)) return;
    t->last_handle = handle;
    t->uv_x = ux; t->uv_y = uy; t->uv_w = uw; t->uv_h = uh;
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

    if (!present_frame(flush_now != 0 || had_clear)) {
        // Draw was skipped (busy buffers, unconfigured surface, or OOM/bounds);
        // keep transaction pending and never advance committed_seq early.
        g_tx_open = true;
        g_tx_has_surface = had_surface;
        g_tx_has_clear = had_clear;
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