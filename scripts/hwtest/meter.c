// A killed process cannot unlink its POSIX audio meter. Windows releases
// the named mapping when the process's last handle closes.
#ifdef __linux__
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#endif
#include <stddef.h>
#include <stdint.h>
#ifndef _WIN32
#include <string.h>
#include <sys/mman.h>
#else
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <dxgi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#endif

void hwprobe_unlink_meter(const char *s, size_t n) {
#ifndef _WIN32
    char name[32];
    if (n >= sizeof name || n < 6 || memcmp(s, "/ihw-", 5)) return;
    memcpy(name, s, n);
    name[n] = 0;
    shm_unlink(name);
#else
    (void)s;
    (void)n;
#endif
}

#ifdef _WIN32
static const char DISPLAY_CLASS[] =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";

static size_t copy_ascii(char *dst, size_t cap, const char *src) {
    size_t j = 0;
    if (!src) { dst[0] = '\0'; return 0; }
    for (size_t i = 0; src[i] && j + 1 < cap; ++i) {
        unsigned char c = (unsigned char)src[i];
        dst[j++] = (c >= 0x20 && c < 0x7f && c != '|') ? (char)c : ' ';
    }
    dst[j] = '\0';
    return j;
}

static void append_line(char *dst, size_t cap, size_t *pos, const char *name, const char *ver) {
    char clean[160], cver[64];
    if (!copy_ascii(clean, sizeof clean, name) || *pos >= cap) return;
    copy_ascii(cver, sizeof cver, ver);
    int wrote = snprintf(dst + *pos, cap - *pos, "%s|%s\n", clean, cver);
    if (wrote > 0 && (size_t)wrote < cap - *pos) *pos += (size_t)wrote;
}

static int reg_driver_version(const char *want, char *out, size_t out_cap) {
    HKEY cls = NULL;
    if (RegOpenKeyExA(HKEY_LOCAL_MACHINE, DISPLAY_CLASS, 0, KEY_READ, &cls) != ERROR_SUCCESS) return 0;
    int found = 0;
    for (unsigned i = 0; i < 64 && !found; ++i) {
        char sub[8], desc[160], ver[64];
        snprintf(sub, sizeof sub, "%04u", i);
        DWORD dlen = sizeof desc, vlen = sizeof ver;
        if (RegGetValueA(cls, sub, "DriverDesc", RRF_RT_REG_SZ, NULL, desc, &dlen) != ERROR_SUCCESS) continue;
        if (_stricmp(desc, want) != 0) continue;
        if (RegGetValueA(cls, sub, "DriverVersion", RRF_RT_REG_SZ, NULL, ver, &vlen) == ERROR_SUCCESS && ver[0]) {
            snprintf(out, out_cap, "%s", ver);
            found = 1;
        }
    }
    RegCloseKey(cls);
    return found;
}

static size_t write_os_version(char *dst, size_t cap) {
    static const char CV[] = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    typedef LONG (WINAPI *RtlGetVersionFn)(OSVERSIONINFOW *);
    DWORD major = 0, minor = 0, build = 0, ubr = 0, sz = sizeof ubr;
    int ok = 0;
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    if (ntdll) {
        FARPROC proc = GetProcAddress(ntdll, "RtlGetVersion");
        if (proc) {
            RtlGetVersionFn fn;
            memcpy(&fn, &proc, sizeof fn);
            OSVERSIONINFOW vi;
            memset(&vi, 0, sizeof vi);
            vi.dwOSVersionInfoSize = sizeof vi;
            if (fn(&vi) == 0) {
                major = vi.dwMajorVersion;
                minor = vi.dwMinorVersion;
                build = vi.dwBuildNumber;
                ok = 1;
            }
        }
    }
    if (!ok) {
        char bstr[16] = {0};
        DWORD msz = sizeof major, nsz = sizeof minor, bsz = sizeof bstr;
        if (RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentMajorVersionNumber", RRF_RT_REG_DWORD, NULL, &major, &msz) == ERROR_SUCCESS &&
            RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentMinorVersionNumber", RRF_RT_REG_DWORD, NULL, &minor, &nsz) == ERROR_SUCCESS &&
            RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentBuildNumber", RRF_RT_REG_SZ, NULL, bstr, &bsz) == ERROR_SUCCESS) {
            build = (DWORD)strtoul(bstr, NULL, 10);
            ok = build > 0;
        }
    }
    if (!ok) {
        if (cap < 2) return 0;
        dst[0] = '\n';
        dst[1] = '\0';
        return 1;
    }
    int has_ubr = RegGetValueA(HKEY_LOCAL_MACHINE, CV, "UBR", RRF_RT_REG_DWORD, NULL, &ubr, &sz) == ERROR_SUCCESS;
    int wrote = has_ubr
        ? snprintf(dst, cap, "%lu.%lu.%lu.%lu\n", (unsigned long)major, (unsigned long)minor, (unsigned long)build, (unsigned long)ubr)
        : snprintf(dst, cap, "%lu.%lu.%lu\n", (unsigned long)major, (unsigned long)minor, (unsigned long)build);
    return (wrote > 0 && (size_t)wrote < cap) ? (size_t)wrote : 0;
}
#endif

// Writes the Windows version on line 1, then "name|driver" per adapter,
// without launching PowerShell or WMI/CIM. Returns 0 on other platforms.
uint64_t hwprobe_win_info(uint8_t *dst, size_t cap) {
#ifndef _WIN32
    (void)dst;
    (void)cap;
    return 0;
#else
    if (!dst || cap < 2) return 0;
    char *out = (char *)dst;
    size_t pos = write_os_version(out, cap);
    if (!pos) return 0;

    unsigned hw = 0, total = 0;
    char sw_name[160] = {0}, sw_ver[64] = {0};
    IDXGIFactory1 *factory = NULL;
    if (SUCCEEDED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory)) && factory) {
        IDXGIAdapter1 *a = NULL;
        for (UINT i = 0; i < 32 && SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &a)); ++i) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d))) {
                char name[160] = {0}, ver[64] = {0};
                int n = WideCharToMultiByte(CP_UTF8, 0, d.Description, -1, name, (int)sizeof name, NULL, NULL);
                if (n > 1) {
                    LARGE_INTEGER umd;
                    if (SUCCEEDED(IDXGIAdapter1_CheckInterfaceSupport(a, &IID_IDXGIDevice, &umd))) {
                        uint64_t q = (uint64_t)umd.QuadPart;
                        snprintf(ver, sizeof ver, "%u.%u.%u.%u",
                                 (unsigned)(q >> 48), (unsigned)((q >> 32) & 0xffffu),
                                 (unsigned)((q >> 16) & 0xffffu), (unsigned)(q & 0xffffu));
                    } else {
                        reg_driver_version(name, ver, sizeof ver);
                    }
                    int soft = (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) ||
                               (d.VendorId == 0x1414 && d.DeviceId == 0x008c);
                    if (!soft) {
                        append_line(out, cap, &pos, name, ver);
                        ++hw;
                        ++total;
                    } else if (!sw_name[0]) {
                        snprintf(sw_name, sizeof sw_name, "%s", name);
                        snprintf(sw_ver, sizeof sw_ver, "%s", ver);
                    }
                }
            }
            IDXGIAdapter1_Release(a);
        }
        IDXGIFactory1_Release(factory);
    }
    if (!hw && sw_name[0]) {
        append_line(out, cap, &pos, sw_name, sw_ver);
        ++total;
    }
    if (!total) {
        HKEY cls = NULL;
        if (RegOpenKeyExA(HKEY_LOCAL_MACHINE, DISPLAY_CLASS, 0, KEY_READ, &cls) == ERROR_SUCCESS) {
            for (unsigned i = 0; i < 64; ++i) {
                char sub[8], desc[160], ver[64] = {0};
                snprintf(sub, sizeof sub, "%04u", i);
                DWORD dlen = sizeof desc, vlen = sizeof ver;
                if (RegGetValueA(cls, sub, "DriverDesc", RRF_RT_REG_SZ, NULL, desc, &dlen) != ERROR_SUCCESS || !desc[0]) continue;
                (void)RegGetValueA(cls, sub, "DriverVersion", RRF_RT_REG_SZ, NULL, ver, &vlen);
                append_line(out, cap, &pos, desc, ver);
            }
            RegCloseKey(cls);
        }
    }
    return (uint64_t)pos;
#endif
}

#ifdef __linux__
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <xcb/xcb.h>

typedef struct {
    void *lib;
    xcb_connection_t *(*connect)(const char *, int *);
    int (*connection_has_error)(xcb_connection_t *);
    void (*disconnect)(xcb_connection_t *);
    const xcb_setup_t *(*get_setup)(xcb_connection_t *);
    xcb_screen_iterator_t (*setup_roots_iterator)(const xcb_setup_t *);
    void (*screen_next)(xcb_screen_iterator_t *);
    uint32_t (*generate_id)(xcb_connection_t *);
    xcb_void_cookie_t (*create_window)(xcb_connection_t *, uint8_t, xcb_window_t, xcb_window_t,
        int16_t, int16_t, uint16_t, uint16_t, uint16_t, uint16_t, xcb_visualid_t,
        uint32_t, const void *);
    xcb_void_cookie_t (*destroy_window)(xcb_connection_t *, xcb_window_t);
    xcb_void_cookie_t (*map_window)(xcb_connection_t *, xcb_window_t);
    xcb_void_cookie_t (*change_property)(xcb_connection_t *, uint8_t, xcb_window_t, xcb_atom_t,
        xcb_atom_t, uint8_t, uint32_t, const void *);
    xcb_intern_atom_cookie_t (*intern_atom)(xcb_connection_t *, uint8_t, uint16_t, const char *);
    xcb_intern_atom_reply_t *(*intern_atom_reply)(xcb_connection_t *, xcb_intern_atom_cookie_t,
        xcb_generic_error_t **);
    xcb_void_cookie_t (*open_font)(xcb_connection_t *, xcb_font_t, uint16_t, const char *);
    xcb_void_cookie_t (*close_font)(xcb_connection_t *, xcb_font_t);
    xcb_void_cookie_t (*create_gc)(xcb_connection_t *, xcb_gcontext_t, xcb_drawable_t,
        uint32_t, const void *);
    xcb_void_cookie_t (*free_gc)(xcb_connection_t *, xcb_gcontext_t);
    xcb_void_cookie_t (*poly_fill_rectangle)(xcb_connection_t *, xcb_drawable_t, xcb_gcontext_t,
        uint32_t, const xcb_rectangle_t *);
    xcb_void_cookie_t (*poly_rectangle)(xcb_connection_t *, xcb_drawable_t, xcb_gcontext_t,
        uint32_t, const xcb_rectangle_t *);
    xcb_void_cookie_t (*image_text_8)(xcb_connection_t *, uint8_t, xcb_drawable_t, xcb_gcontext_t,
        int16_t, int16_t, const char *);
    xcb_get_keyboard_mapping_cookie_t (*get_keyboard_mapping)(xcb_connection_t *, xcb_keycode_t,
        uint8_t);
    xcb_get_keyboard_mapping_reply_t *(*get_keyboard_mapping_reply)(xcb_connection_t *,
        xcb_get_keyboard_mapping_cookie_t, xcb_generic_error_t **);
    xcb_keysym_t *(*get_keyboard_mapping_keysyms)(const xcb_get_keyboard_mapping_reply_t *);
    xcb_get_selection_owner_cookie_t (*get_selection_owner)(xcb_connection_t *, xcb_atom_t);
    xcb_get_selection_owner_reply_t *(*get_selection_owner_reply)(xcb_connection_t *,
        xcb_get_selection_owner_cookie_t, xcb_generic_error_t **);
    xcb_void_cookie_t (*set_input_focus)(xcb_connection_t *, uint8_t, xcb_window_t, xcb_timestamp_t);
    int (*flush)(xcb_connection_t *);
    xcb_generic_event_t *(*wait_for_event)(xcb_connection_t *);
} XcbApi;

static int load_sym(void *lib, const char *name, void *dst) {
    void *sym = dlsym(lib, name);
    if (!sym) return 0;
    memcpy(dst, &sym, sizeof sym);
    return 1;
}

static int load_xcb(XcbApi *x) {
    memset(x, 0, sizeof *x);
    x->lib = dlopen("libxcb.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!x->lib) return 0;
    int ok =
        load_sym(x->lib, "xcb_connect", &x->connect) &&
        load_sym(x->lib, "xcb_connection_has_error", &x->connection_has_error) &&
        load_sym(x->lib, "xcb_disconnect", &x->disconnect) &&
        load_sym(x->lib, "xcb_get_setup", &x->get_setup) &&
        load_sym(x->lib, "xcb_setup_roots_iterator", &x->setup_roots_iterator) &&
        load_sym(x->lib, "xcb_screen_next", &x->screen_next) &&
        load_sym(x->lib, "xcb_generate_id", &x->generate_id) &&
        load_sym(x->lib, "xcb_create_window", &x->create_window) &&
        load_sym(x->lib, "xcb_destroy_window", &x->destroy_window) &&
        load_sym(x->lib, "xcb_map_window", &x->map_window) &&
        load_sym(x->lib, "xcb_change_property", &x->change_property) &&
        load_sym(x->lib, "xcb_intern_atom", &x->intern_atom) &&
        load_sym(x->lib, "xcb_intern_atom_reply", &x->intern_atom_reply) &&
        load_sym(x->lib, "xcb_open_font", &x->open_font) &&
        load_sym(x->lib, "xcb_close_font", &x->close_font) &&
        load_sym(x->lib, "xcb_create_gc", &x->create_gc) &&
        load_sym(x->lib, "xcb_free_gc", &x->free_gc) &&
        load_sym(x->lib, "xcb_poly_fill_rectangle", &x->poly_fill_rectangle) &&
        load_sym(x->lib, "xcb_poly_rectangle", &x->poly_rectangle) &&
        load_sym(x->lib, "xcb_image_text_8", &x->image_text_8) &&
        load_sym(x->lib, "xcb_get_keyboard_mapping", &x->get_keyboard_mapping) &&
        load_sym(x->lib, "xcb_get_keyboard_mapping_reply", &x->get_keyboard_mapping_reply) &&
        load_sym(x->lib, "xcb_get_keyboard_mapping_keysyms", &x->get_keyboard_mapping_keysyms) &&
        load_sym(x->lib, "xcb_get_selection_owner", &x->get_selection_owner) &&
        load_sym(x->lib, "xcb_get_selection_owner_reply", &x->get_selection_owner_reply) &&
        load_sym(x->lib, "xcb_set_input_focus", &x->set_input_focus) &&
        load_sym(x->lib, "xcb_flush", &x->flush) &&
        load_sym(x->lib, "xcb_wait_for_event", &x->wait_for_event);
    if (!ok) { dlclose(x->lib); x->lib = NULL; }
    return ok;
}

static uint64_t mono_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 1;
    uint64_t ms = (uint64_t)ts.tv_sec * 1000u + (uint64_t)(ts.tv_nsec / 1000000L);
    return ms ? ms : 1;
}

static int has_window_manager(const XcbApi *x, xcb_connection_t *c, int screen_num) {
    char name[32];
    int n = snprintf(name, sizeof name, "WM_S%d", screen_num);
    if (n <= 0 || (size_t)n >= sizeof name) return 1;
    xcb_intern_atom_cookie_t ack = x->intern_atom(c, 1, (uint16_t)n, name);
    xcb_intern_atom_reply_t *arp = x->intern_atom_reply(c, ack, NULL);
    xcb_atom_t atom = arp ? arp->atom : XCB_ATOM_NONE;
    free(arp);
    if (atom == XCB_ATOM_NONE) return 0;
    xcb_get_selection_owner_cookie_t ock = x->get_selection_owner(c, atom);
    xcb_get_selection_owner_reply_t *orp = x->get_selection_owner_reply(c, ock, NULL);
    int owned = orp && orp->owner != XCB_WINDOW_NONE;
    free(orp);
    return owned;
}

static xcb_atom_t xcb_atom(const XcbApi *x, xcb_connection_t *c, const char *name) {
    xcb_intern_atom_cookie_t ck = x->intern_atom(c, 0, (uint16_t)strlen(name), name);
    xcb_intern_atom_reply_t *rp = x->intern_atom_reply(c, ck, NULL);
    xcb_atom_t a = rp ? rp->atom : XCB_ATOM_NONE;
    free(rp);
    return a;
}

static uint8_t sanitize_ascii(char *dst, size_t cap, const uint8_t *src, size_t n) {
    size_t j = 0;
    for (size_t i = 0; i < n && j + 1 < cap && j < 250; ++i) {
        uint8_t b = src[i];
        dst[j++] = (b >= 0x20 && b < 0x7f) ? (char)b : '?';
    }
    dst[j] = '\0';
    return (uint8_t)j;
}

static void draw_picker(const XcbApi *x, xcb_connection_t *c, xcb_window_t win,
    uint16_t w, uint16_t h, xcb_gcontext_t gc_bg, xcb_gcontext_t gc_text,
    xcb_gcontext_t gc_sel_bg, xcb_gcontext_t gc_sel_text, xcb_gcontext_t gc_btn_bg,
    xcb_gcontext_t gc_btn_text, xcb_gcontext_t gc_border,
    const char *head, uint8_t head_len, const uint8_t *const *items, const size_t *lens,
    size_t count, size_t shown, size_t scroll, size_t sel) {
    const int16_t list_y = 42, row_h = 28;
    xcb_rectangle_t full = { 0, 0, w, h };
    x->poly_fill_rectangle(c, win, gc_bg, 1, &full);
    x->image_text_8(c, head_len, win, gc_text, 16, 26, head);
    for (size_t i = 0; i < shown && scroll + i < count; ++i) {
        size_t idx = scroll + i;
        int16_t ry = (int16_t)(list_y + (int16_t)i * row_h);
        xcb_rectangle_t r = { 16, ry, (uint16_t)(w - 32), (uint16_t)(row_h - 2) };
        int active = (idx == sel);
        x->poly_fill_rectangle(c, win, active ? gc_sel_bg : gc_btn_bg, 1, &r);
        x->poly_rectangle(c, win, gc_border, 1, &r);
        char line[72], label[64];
        sanitize_ascii(label, sizeof label, items[idx], lens[idx]);
        int n = snprintf(line, sizeof line, "%u. %s", (unsigned)(idx + 1), label);
        if (n < 0) n = 0;
        if ((size_t)n >= sizeof line) n = (int)(sizeof line - 1);
        x->image_text_8(c, (uint8_t)n, win, active ? gc_sel_text : gc_btn_text,
            24, (int16_t)(ry + 17), line);
    }
    const char *hint = "Up/Down, Enter to share, Esc to cancel";
    x->image_text_8(c, (uint8_t)strlen(hint), win, gc_text, 16, (int16_t)(h - 23), hint);
    xcb_rectangle_t cancel_r = { (int16_t)(w - 188), (int16_t)(h - 40), 80, 26 };
    xcb_rectangle_t share_r = { (int16_t)(w - 96), (int16_t)(h - 40), 80, 26 };
    x->poly_fill_rectangle(c, win, gc_btn_bg, 1, &cancel_r);
    x->poly_rectangle(c, win, gc_border, 1, &cancel_r);
    x->image_text_8(c, 6, win, gc_btn_text, (int16_t)(cancel_r.x + 22), (int16_t)(cancel_r.y + 17), "Cancel");
    x->poly_fill_rectangle(c, win, gc_sel_bg, 1, &share_r);
    x->poly_rectangle(c, win, gc_border, 1, &share_r);
    x->image_text_8(c, 5, win, gc_sel_text, (int16_t)(share_r.x + 25), (int16_t)(share_r.y + 17), "Share");
    x->flush(c);
}
#endif

// Minimal X11 screen chooser for the standalone Linux kit (no isocast-ui).
// labels is NUL-separated. Returns the chosen index, -1 on cancel, -2 on error.
int32_t hwprobe_x11_pick(const uint8_t *heading, size_t hlen, const uint8_t *labels, size_t llen) {
#ifndef __linux__
    (void)heading; (void)hlen; (void)labels; (void)llen;
    return -2;
#else
    enum { MAX_ITEMS = 64 };
    const uint8_t *items[MAX_ITEMS];
    size_t lens[MAX_ITEMS];
    size_t count = 0, start = 0;
    for (size_t i = 0; i <= llen && count < MAX_ITEMS; ++i) {
        if (i == llen || labels[i] == 0) {
            if (i > start) {
                items[count] = labels + start;
                lens[count] = i - start;
                ++count;
            }
            start = i + 1;
        }
    }
    if (!count) return -2;

    XcbApi x;
    if (!load_xcb(&x)) return -2;
    int screen_num = 0;
    xcb_connection_t *c = x.connect(NULL, &screen_num);
    if (!c || x.connection_has_error(c)) {
        if (c) x.disconnect(c);
        dlclose(x.lib);
        return -2;
    }
    const xcb_setup_t *setup = x.get_setup(c);
    xcb_screen_iterator_t it = x.setup_roots_iterator(setup);
    for (int i = 0; i < screen_num && it.rem; ++i) x.screen_next(&it);
    xcb_screen_t *scr = it.rem ? it.data : NULL;
    if (!scr) { x.disconnect(c); dlclose(x.lib); return -2; }

    size_t shown = count < 8 ? count : 8;
    const uint16_t w = 460;
    const uint16_t h = (uint16_t)(42 + shown * 28 + 64);
    int rgb = scr->root_depth >= 24;
    uint32_t bg = rgb ? 0xf4f4f5u : scr->white_pixel;
    uint32_t fg = rgb ? 0x18181bu : scr->black_pixel;
    uint32_t sel_bg = rgb ? 0x2563ebu : scr->black_pixel;
    uint32_t sel_fg = rgb ? 0xffffffu : scr->white_pixel;
    uint32_t btn_bg = rgb ? 0xe4e4e7u : scr->white_pixel;
    uint32_t border = rgb ? 0xa1a1aau : scr->black_pixel;

    xcb_window_t win = x.generate_id(c);
    uint32_t wvals[2] = { bg, XCB_EVENT_MASK_EXPOSURE | XCB_EVENT_MASK_BUTTON_PRESS |
        XCB_EVENT_MASK_KEY_PRESS | XCB_EVENT_MASK_STRUCTURE_NOTIFY };
    x.create_window(c, XCB_COPY_FROM_PARENT, win, scr->root, 80, 80, w, h, 1,
        XCB_WINDOW_CLASS_INPUT_OUTPUT, scr->root_visual,
        XCB_CW_BACK_PIXEL | XCB_CW_EVENT_MASK, wvals);

    char head[72], title[96];
    uint8_t head_len = sanitize_ascii(head, sizeof head, heading, hlen);
    int tlen = snprintf(title, sizeof title, "Isocast - %s", head);
    if (tlen < 0) tlen = 0;
    if ((size_t)tlen >= sizeof title) tlen = (int)(sizeof title - 1);
    x.change_property(c, XCB_PROP_MODE_REPLACE, win, XCB_ATOM_WM_NAME, XCB_ATOM_STRING,
        8, (uint32_t)tlen, title);
    xcb_atom_t wm_protocols = xcb_atom(&x, c, "WM_PROTOCOLS");
    xcb_atom_t wm_delete = xcb_atom(&x, c, "WM_DELETE_WINDOW");
    if (wm_protocols && wm_delete) {
        x.change_property(c, XCB_PROP_MODE_REPLACE, win, wm_protocols, XCB_ATOM_ATOM, 32, 1, &wm_delete);
    }
    xcb_atom_t net_type = xcb_atom(&x, c, "_NET_WM_WINDOW_TYPE");
    xcb_atom_t net_dialog = xcb_atom(&x, c, "_NET_WM_WINDOW_TYPE_DIALOG");
    if (net_type && net_dialog) {
        x.change_property(c, XCB_PROP_MODE_REPLACE, win, net_type, XCB_ATOM_ATOM, 32, 1, &net_dialog);
    }

    xcb_font_t font = x.generate_id(c);
    x.open_font(c, font, 5, "fixed");
    xcb_gcontext_t gc_bg = x.generate_id(c), gc_text = x.generate_id(c);
    xcb_gcontext_t gc_sel_bg = x.generate_id(c), gc_sel_text = x.generate_id(c);
    xcb_gcontext_t gc_btn_bg = x.generate_id(c), gc_btn_text = x.generate_id(c);
    xcb_gcontext_t gc_border = x.generate_id(c);
    uint32_t v_bg[1] = { bg }, v_sel[1] = { sel_bg }, v_btn[1] = { btn_bg }, v_bd[1] = { border };
    uint32_t v_txt[3] = { fg, bg, font }, v_stxt[3] = { sel_fg, sel_bg, font }, v_btxt[3] = { fg, btn_bg, font };
    uint32_t tmask = XCB_GC_FOREGROUND | XCB_GC_BACKGROUND | XCB_GC_FONT;
    x.create_gc(c, gc_bg, win, XCB_GC_FOREGROUND, v_bg);
    x.create_gc(c, gc_sel_bg, win, XCB_GC_FOREGROUND, v_sel);
    x.create_gc(c, gc_btn_bg, win, XCB_GC_FOREGROUND, v_btn);
    x.create_gc(c, gc_border, win, XCB_GC_FOREGROUND, v_bd);
    x.create_gc(c, gc_text, win, tmask, v_txt);
    x.create_gc(c, gc_sel_text, win, tmask, v_stxt);
    x.create_gc(c, gc_btn_text, win, tmask, v_btxt);

    xcb_keycode_t min_kc = setup->min_keycode;
    unsigned kc_span = setup->max_keycode >= min_kc ? (unsigned)(setup->max_keycode - min_kc) + 1u : 0u;
    uint8_t kc_count = (uint8_t)(kc_span > 255u ? 255u : kc_span);
    xcb_get_keyboard_mapping_reply_t *kmap = NULL;
    if (kc_count) {
        kmap = x.get_keyboard_mapping_reply(c, x.get_keyboard_mapping(c, min_kc, kc_count), NULL);
    }
    int wm_present = has_window_manager(&x, c, screen_num);

    x.map_window(c, win);
    x.flush(c);

    enum { APPROVE_GRACE_MS = 500 };
    uint64_t mapped_ms = 0;
    size_t sel = 0, scroll = 0;
    int32_t answer = -2;
    int done = 0, destroyed = 0;
    while (!done) {
        xcb_generic_event_t *ev = x.wait_for_event(c);
        if (!ev) break;
        int synthetic = (ev->response_type & 0x80u) != 0;
        uint8_t kind = ev->response_type & 0x7fu;
        int redraw = 0;
        if (kind == XCB_MAP_NOTIFY) {
            if (mapped_ms == 0) {
                mapped_ms = mono_ms();
                // Let a running WM manage focus so we never steal keystrokes;
                // only focus directly on a bare server such as Xvfb.
                if (!wm_present) {
                    x.set_input_focus(c, XCB_INPUT_FOCUS_POINTER_ROOT, win, XCB_CURRENT_TIME);
                }
            }
            redraw = 1;
        } else if (kind == XCB_DESTROY_NOTIFY) {
            const xcb_destroy_notify_event_t *dn = (const xcb_destroy_notify_event_t *)ev;
            if (dn->window == win) { answer = -1; done = 1; destroyed = 1; }
        } else if (kind == XCB_EXPOSE) {
            redraw = 1;
        } else if (kind == XCB_CLIENT_MESSAGE) {
            const xcb_client_message_event_t *cm = (const xcb_client_message_event_t *)ev;
            if (wm_protocols && wm_delete && cm->type == wm_protocols && cm->format == 32 &&
                cm->data.data32[0] == wm_delete) { answer = -1; done = 1; }
        } else if (kind == XCB_BUTTON_PRESS && !synthetic) {
            const xcb_button_press_event_t *bp = (const xcb_button_press_event_t *)ev;
            int can_approve = mapped_ms != 0 && mono_ms() - mapped_ms >= APPROVE_GRACE_MS;
            if (bp->detail == 4 && scroll > 0) { --scroll; redraw = 1; }
            else if (bp->detail == 5 && scroll + shown < count) { ++scroll; redraw = 1; }
            else if (bp->detail == 1) {
                int16_t bx = bp->event_x, by = bp->event_y;
                if (by >= (int16_t)(h - 40) && by < (int16_t)(h - 14)) {
                    if (bx >= (int16_t)(w - 96) && bx < (int16_t)(w - 16)) {
                        if (can_approve) { answer = (int32_t)sel; done = 1; }
                    } else if (bx >= (int16_t)(w - 188) && bx < (int16_t)(w - 108)) { answer = -1; done = 1; }
                } else if (bx >= 16 && bx < (int16_t)(w - 16) && by >= 42 && by < (int16_t)(42 + shown * 28)) {
                    size_t hit = scroll + (size_t)((by - 42) / 28);
                    if (hit < count) { sel = hit; redraw = 1; }
                }
            }
        } else if (kind == XCB_KEY_PRESS && !synthetic && kmap && kmap->keysyms_per_keycode > 0) {
            const xcb_key_press_event_t *kp = (const xcb_key_press_event_t *)ev;
            if (kp->detail >= min_kc && (size_t)(kp->detail - min_kc) < kc_count) {
                size_t kidx = (size_t)(kp->detail - min_kc) * (size_t)kmap->keysyms_per_keycode;
                if (kidx < (size_t)kmap->length) {
                    const xcb_keysym_t *syms = x.get_keyboard_mapping_keysyms(kmap);
                    xcb_keysym_t sym = syms[kidx];
                    int can_approve = mapped_ms != 0 && mono_ms() - mapped_ms >= APPROVE_GRACE_MS;
                    if (sym == 0xff0du || sym == 0xff8du) {
                        if (can_approve) { answer = (int32_t)sel; done = 1; }
                    } else if (sym == 0xff1bu) { answer = -1; done = 1; }
                    else if (sym == 0xff52u && sel > 0) { --sel; redraw = 1; }
                    else if (sym == 0xff54u && sel + 1 < count) { ++sel; redraw = 1; }
                    else if (sym == 0xff50u) { sel = 0; redraw = 1; }
                    else if (sym == 0xff57u) { sel = count - 1; redraw = 1; }
                    if (sel < scroll) scroll = sel;
                    if (sel >= scroll + shown) scroll = sel - shown + 1;
                }
            }
        }
        free(ev);
        if (!done && redraw) {
            draw_picker(&x, c, win, w, h, gc_bg, gc_text, gc_sel_bg, gc_sel_text,
                gc_btn_bg, gc_btn_text, gc_border, head, head_len, items, lens,
                count, shown, scroll, sel);
        }
    }

    free(kmap);
    x.free_gc(c, gc_bg); x.free_gc(c, gc_text);
    x.free_gc(c, gc_sel_bg); x.free_gc(c, gc_sel_text);
    x.free_gc(c, gc_btn_bg); x.free_gc(c, gc_btn_text);
    x.free_gc(c, gc_border);
    x.close_font(c, font);
    if (!destroyed) x.destroy_window(c, win);
    x.flush(c);
    x.disconnect(c);
    dlclose(x.lib);
    return answer;
#endif
}

#ifdef __APPLE__
#include <dlfcn.h>
#include <limits.h>
#include <spawn.h>
#include <unistd.h>
extern char **environ;
#endif

// On macOS, replace this process with `prog` (plus optional single `arg`)
// while disclaiming the launching terminal's TCC responsibility, so camera,
// microphone and screen prompts attach to the bundled app's own bundle ID and
// Info.plist usage descriptions. Returns 127 on failure or other platforms.
int32_t hwprobe_exec_disclaimed(const char *prog, size_t n, const char *arg, size_t an) {
#ifdef __APPLE__
    char pbuf[PATH_MAX], abuf[256];
    if (!prog || n == 0 || n >= sizeof pbuf || an >= sizeof abuf) return 127;
    memcpy(pbuf, prog, n);
    pbuf[n] = '\0';
    if (an > 0 && arg) {
        memcpy(abuf, arg, an);
        abuf[an] = '\0';
    }
    char *argv[3] = { pbuf, (an > 0 && arg) ? abuf : NULL, NULL };
    typedef int (*disclaim_fn)(posix_spawnattr_t *, int);
    disclaim_fn setdisclaim = (disclaim_fn)dlsym(RTLD_DEFAULT, "responsibility_spawnattrs_setdisclaim");
    if (setdisclaim) {
        posix_spawnattr_t attr;
        if (posix_spawnattr_init(&attr) == 0) {
            short flags = POSIX_SPAWN_SETEXEC;
            if (posix_spawnattr_setflags(&attr, flags) == 0 && setdisclaim(&attr, 1) == 0) {
                pid_t pid = 0;
                (void)posix_spawn(&pid, pbuf, NULL, &attr, argv, environ);
            }
            posix_spawnattr_destroy(&attr);
        }
    }
    execve(pbuf, argv, environ);
    return 127;
#else
    (void)prog; (void)n; (void)arg; (void)an;
    return 127;
#endif
}
