#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/prctl.h>
#include <sys/shm.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <xcb/xcb.h>

/* Minimal immutable X11 extension wire types (loaded via dlopen, zero DT_NEEDED,
 * and no libxcb-shm0-dev / randr / xfixes / composite header dependency). */
typedef uint32_t xcb_shm_seg_t;
typedef struct { unsigned int sequence; } xcb_shm_query_version_cookie_t;
typedef struct {
    uint8_t response_type, shared_pixmaps;
    uint16_t sequence;
    uint32_t length;
    uint16_t major_version, minor_version, uid, gid;
    uint8_t pixmap_format;
    uint8_t pad0[15];
} xcb_shm_query_version_reply_t;
typedef struct { unsigned int sequence; } xcb_shm_get_image_cookie_t;
typedef struct {
    uint8_t response_type, depth;
    uint16_t sequence;
    uint32_t length;
    xcb_visualid_t visual;
    uint32_t size;
} xcb_shm_get_image_reply_t;

typedef struct { uint32_t sequence; } rr_mon_cookie_t;
typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length, timestamp, nMonitors, nOutputs;
    uint8_t pad1[12];
} rr_mon_reply_t;
typedef struct {
    uint32_t name;
    uint8_t primary, automatic;
    uint16_t nOutput;
    int16_t x, y;
    uint16_t width, height;
    uint32_t width_mm, height_mm;
} rr_mon_info_t;
typedef struct { rr_mon_info_t *data; int rem; int index; } rr_mon_iter_t;
typedef struct { uint32_t sequence; } rr_out_cookie_t;
typedef struct {
    uint8_t response_type, status;
    uint16_t sequence;
    uint32_t length, timestamp, crtc, mm_w, mm_h;
    uint8_t connection, subpixel;
    uint16_t n_crtcs, n_modes, n_pref, n_clones, name_len;
} rr_out_reply_t;

typedef struct { uint32_t sequence; } xf_ver_cookie_t;
typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length, major_version, minor_version;
    uint8_t pad1[16];
} xf_ver_reply_t;
typedef struct { uint32_t sequence; } xf_cur_cookie_t;
typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length;
    int16_t x, y;
    uint16_t width, height, xhot, yhot;
    uint32_t cursor_serial;
    uint8_t pad1[8];
} xf_cur_reply_t;

typedef struct { uint32_t sequence; } comp_ver_cookie_t;
typedef struct {
    uint8_t response_type, pad0;
    uint16_t sequence;
    uint32_t length, major_version, minor_version;
    uint8_t pad1[16];
} comp_ver_reply_t;

static struct {
    bool loaded, ok, has_shm, has_randr, has_xfixes, has_comp;
    xcb_connection_t *(*connect)(const char *, int *);
    void (*disconnect)(xcb_connection_t *);
    int (*connection_has_error)(xcb_connection_t *);
    const xcb_setup_t *(*get_setup)(xcb_connection_t *);
    xcb_screen_iterator_t (*setup_roots_iterator)(const xcb_setup_t *);
    void (*screen_next)(xcb_screen_iterator_t *);
    xcb_format_t *(*setup_pixmap_formats)(const xcb_setup_t *);
    int (*setup_pixmap_formats_length)(const xcb_setup_t *);
    xcb_depth_iterator_t (*screen_allowed_depths_iterator)(const xcb_screen_t *);
    void (*depth_next)(xcb_depth_iterator_t *);
    xcb_visualtype_t *(*depth_visuals)(const xcb_depth_t *);
    int (*depth_visuals_length)(const xcb_depth_t *);
    uint32_t (*generate_id)(xcb_connection_t *);
    xcb_intern_atom_cookie_t (*intern_atom)(xcb_connection_t *, uint8_t, uint16_t, const char *);
    xcb_intern_atom_reply_t *(*intern_atom_reply)(xcb_connection_t *, xcb_intern_atom_cookie_t, xcb_generic_error_t **);
    xcb_get_property_cookie_t (*get_property)(xcb_connection_t *, uint8_t, xcb_window_t, xcb_atom_t, xcb_atom_t, uint32_t, uint32_t);
    xcb_get_property_reply_t *(*get_property_reply)(xcb_connection_t *, xcb_get_property_cookie_t, xcb_generic_error_t **);
    void *(*get_property_value)(const xcb_get_property_reply_t *);
    int (*get_property_value_length)(const xcb_get_property_reply_t *);
    xcb_query_tree_cookie_t (*query_tree)(xcb_connection_t *, xcb_window_t);
    xcb_query_tree_reply_t *(*query_tree_reply)(xcb_connection_t *, xcb_query_tree_cookie_t, xcb_generic_error_t **);
    xcb_window_t *(*query_tree_children)(const xcb_query_tree_reply_t *);
    int (*query_tree_children_length)(const xcb_query_tree_reply_t *);
    xcb_get_window_attributes_cookie_t (*get_window_attributes)(xcb_connection_t *, xcb_window_t);
    xcb_get_window_attributes_reply_t *(*get_window_attributes_reply)(xcb_connection_t *, xcb_get_window_attributes_cookie_t, xcb_generic_error_t **);
    xcb_void_cookie_t (*change_window_attributes_checked)(xcb_connection_t *, xcb_window_t, uint32_t, const void *);
    xcb_generic_error_t *(*request_check)(xcb_connection_t *, xcb_void_cookie_t);
    xcb_get_geometry_cookie_t (*get_geometry)(xcb_connection_t *, xcb_drawable_t);
    xcb_get_geometry_reply_t *(*get_geometry_reply)(xcb_connection_t *, xcb_get_geometry_cookie_t, xcb_generic_error_t **);
    xcb_translate_coordinates_cookie_t (*translate_coordinates)(xcb_connection_t *, xcb_window_t, xcb_window_t, int16_t, int16_t);
    xcb_translate_coordinates_reply_t *(*translate_coordinates_reply)(xcb_connection_t *, xcb_translate_coordinates_cookie_t, xcb_generic_error_t **);
    xcb_query_pointer_cookie_t (*query_pointer)(xcb_connection_t *, xcb_window_t);
    xcb_query_pointer_reply_t *(*query_pointer_reply)(xcb_connection_t *, xcb_query_pointer_cookie_t, xcb_generic_error_t **);
    xcb_get_image_cookie_t (*get_image)(xcb_connection_t *, uint8_t, xcb_drawable_t, int16_t, int16_t, uint16_t, uint16_t, uint32_t);
    xcb_get_image_reply_t *(*get_image_reply)(xcb_connection_t *, xcb_get_image_cookie_t, xcb_generic_error_t **);
    uint8_t *(*get_image_data)(const xcb_get_image_reply_t *);
    int (*get_image_data_length)(const xcb_get_image_reply_t *);
    xcb_get_atom_name_cookie_t (*get_atom_name)(xcb_connection_t *, xcb_atom_t);
    xcb_get_atom_name_reply_t *(*get_atom_name_reply)(xcb_connection_t *, xcb_get_atom_name_cookie_t, xcb_generic_error_t **);
    char *(*get_atom_name_name)(const xcb_get_atom_name_reply_t *);
    int (*get_atom_name_name_length)(const xcb_get_atom_name_reply_t *);
    xcb_void_cookie_t (*free_pixmap)(xcb_connection_t *, xcb_pixmap_t);
    xcb_generic_event_t *(*poll_for_event)(xcb_connection_t *);
    int (*flush)(xcb_connection_t *);

    xcb_shm_query_version_cookie_t (*shm_query_version)(xcb_connection_t *);
    xcb_shm_query_version_reply_t *(*shm_query_version_reply)(xcb_connection_t *, xcb_shm_query_version_cookie_t, xcb_generic_error_t **);
    xcb_void_cookie_t (*shm_attach_checked)(xcb_connection_t *, xcb_shm_seg_t, uint32_t, uint8_t);
    xcb_void_cookie_t (*shm_detach)(xcb_connection_t *, xcb_shm_seg_t);
    xcb_shm_get_image_cookie_t (*shm_get_image)(xcb_connection_t *, xcb_drawable_t, int16_t, int16_t, uint16_t, uint16_t, uint32_t, uint8_t, xcb_shm_seg_t, uint32_t);
    xcb_shm_get_image_reply_t *(*shm_get_image_reply)(xcb_connection_t *, xcb_shm_get_image_cookie_t, xcb_generic_error_t **);

    rr_mon_cookie_t (*rr_get_monitors)(xcb_connection_t *, xcb_window_t, uint8_t);
    rr_mon_reply_t *(*rr_get_monitors_reply)(xcb_connection_t *, rr_mon_cookie_t, xcb_generic_error_t **);
    rr_mon_iter_t (*rr_monitors_iter)(const rr_mon_reply_t *);
    void (*rr_monitor_next)(rr_mon_iter_t *);
    uint32_t *(*rr_monitor_outputs)(const rr_mon_info_t *);
    int (*rr_monitor_outputs_len)(const rr_mon_info_t *);
    rr_out_cookie_t (*rr_get_output_info)(xcb_connection_t *, uint32_t, uint32_t);
    rr_out_reply_t *(*rr_get_output_info_reply)(xcb_connection_t *, rr_out_cookie_t, xcb_generic_error_t **);
    uint8_t *(*rr_output_name)(const rr_out_reply_t *);
    int (*rr_output_name_len)(const rr_out_reply_t *);
    xcb_void_cookie_t (*rr_select_input_checked)(xcb_connection_t *, xcb_window_t, uint16_t);

    xf_ver_cookie_t (*xf_query_version)(xcb_connection_t *, uint32_t, uint32_t);
    xf_ver_reply_t *(*xf_query_version_reply)(xcb_connection_t *, xf_ver_cookie_t, xcb_generic_error_t **);
    xcb_void_cookie_t (*xf_select_cursor_checked)(xcb_connection_t *, xcb_window_t, uint32_t);
    xf_cur_cookie_t (*xf_get_cursor_image)(xcb_connection_t *);
    xf_cur_reply_t *(*xf_get_cursor_image_reply)(xcb_connection_t *, xf_cur_cookie_t, xcb_generic_error_t **);
    uint32_t *(*xf_cursor_pixels)(const xf_cur_reply_t *);
    int (*xf_cursor_pixels_len)(const xf_cur_reply_t *);

    comp_ver_cookie_t (*comp_query_version)(xcb_connection_t *, uint32_t, uint32_t);
    comp_ver_reply_t *(*comp_query_version_reply)(xcb_connection_t *, comp_ver_cookie_t, xcb_generic_error_t **);
    xcb_void_cookie_t (*comp_redirect_checked)(xcb_connection_t *, xcb_window_t, uint8_t);
    xcb_void_cookie_t (*comp_name_pixmap_checked)(xcb_connection_t *, xcb_window_t, xcb_pixmap_t);
} x;

static pthread_once_t x_once = PTHREAD_ONCE_INIT;

static void load_x(void) {
    void *lib = dlopen("libxcb.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define SYM(field, name) do { void *p = dlsym(lib, name); if (!p) return; memcpy(&x.field, &p, sizeof(p)); } while (0)
    SYM(connect, "xcb_connect");
    SYM(disconnect, "xcb_disconnect");
    SYM(connection_has_error, "xcb_connection_has_error");
    SYM(get_setup, "xcb_get_setup");
    SYM(setup_roots_iterator, "xcb_setup_roots_iterator");
    SYM(screen_next, "xcb_screen_next");
    SYM(setup_pixmap_formats, "xcb_setup_pixmap_formats");
    SYM(setup_pixmap_formats_length, "xcb_setup_pixmap_formats_length");
    SYM(screen_allowed_depths_iterator, "xcb_screen_allowed_depths_iterator");
    SYM(depth_next, "xcb_depth_next");
    SYM(depth_visuals, "xcb_depth_visuals");
    SYM(depth_visuals_length, "xcb_depth_visuals_length");
    SYM(generate_id, "xcb_generate_id");
    SYM(intern_atom, "xcb_intern_atom");
    SYM(intern_atom_reply, "xcb_intern_atom_reply");
    SYM(get_property, "xcb_get_property");
    SYM(get_property_reply, "xcb_get_property_reply");
    SYM(get_property_value, "xcb_get_property_value");
    SYM(get_property_value_length, "xcb_get_property_value_length");
    SYM(query_tree, "xcb_query_tree");
    SYM(query_tree_reply, "xcb_query_tree_reply");
    SYM(query_tree_children, "xcb_query_tree_children");
    SYM(query_tree_children_length, "xcb_query_tree_children_length");
    SYM(get_window_attributes, "xcb_get_window_attributes");
    SYM(get_window_attributes_reply, "xcb_get_window_attributes_reply");
    SYM(change_window_attributes_checked, "xcb_change_window_attributes_checked");
    SYM(request_check, "xcb_request_check");
    SYM(get_geometry, "xcb_get_geometry");
    SYM(get_geometry_reply, "xcb_get_geometry_reply");
    SYM(translate_coordinates, "xcb_translate_coordinates");
    SYM(translate_coordinates_reply, "xcb_translate_coordinates_reply");
    SYM(query_pointer, "xcb_query_pointer");
    SYM(query_pointer_reply, "xcb_query_pointer_reply");
    SYM(get_image, "xcb_get_image");
    SYM(get_image_reply, "xcb_get_image_reply");
    SYM(get_image_data, "xcb_get_image_data");
    SYM(get_image_data_length, "xcb_get_image_data_length");
    SYM(get_atom_name, "xcb_get_atom_name");
    SYM(get_atom_name_reply, "xcb_get_atom_name_reply");
    SYM(get_atom_name_name, "xcb_get_atom_name_name");
    SYM(get_atom_name_name_length, "xcb_get_atom_name_name_length");
    SYM(free_pixmap, "xcb_free_pixmap");
    SYM(poll_for_event, "xcb_poll_for_event");
    SYM(flush, "xcb_flush");
#undef SYM
    x.ok = true;

#define OPT(libh, okf, field, name) do { void *p = dlsym(libh, name); if (!p) okf = false; else memcpy(&x.field, &p, sizeof(p)); } while (0)
    void *shm = dlopen("libxcb-shm.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (shm) {
        bool ok = true;
        OPT(shm, ok, shm_query_version, "xcb_shm_query_version");
        OPT(shm, ok, shm_query_version_reply, "xcb_shm_query_version_reply");
        OPT(shm, ok, shm_attach_checked, "xcb_shm_attach_checked");
        OPT(shm, ok, shm_detach, "xcb_shm_detach");
        OPT(shm, ok, shm_get_image, "xcb_shm_get_image");
        OPT(shm, ok, shm_get_image_reply, "xcb_shm_get_image_reply");
        x.has_shm = ok;
    }
    void *rr = dlopen("libxcb-randr.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (rr) {
        bool ok = true;
        OPT(rr, ok, rr_get_monitors, "xcb_randr_get_monitors");
        OPT(rr, ok, rr_get_monitors_reply, "xcb_randr_get_monitors_reply");
        OPT(rr, ok, rr_monitors_iter, "xcb_randr_get_monitors_monitors_iterator");
        OPT(rr, ok, rr_monitor_next, "xcb_randr_monitor_info_next");
        OPT(rr, ok, rr_monitor_outputs, "xcb_randr_monitor_info_outputs");
        OPT(rr, ok, rr_monitor_outputs_len, "xcb_randr_monitor_info_outputs_length");
        OPT(rr, ok, rr_get_output_info, "xcb_randr_get_output_info");
        OPT(rr, ok, rr_get_output_info_reply, "xcb_randr_get_output_info_reply");
        OPT(rr, ok, rr_output_name, "xcb_randr_get_output_info_name");
        OPT(rr, ok, rr_output_name_len, "xcb_randr_get_output_info_name_length");
        OPT(rr, ok, rr_select_input_checked, "xcb_randr_select_input_checked");
        x.has_randr = ok;
    }
    void *xf = dlopen("libxcb-xfixes.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (xf) {
        bool ok = true;
        OPT(xf, ok, xf_query_version, "xcb_xfixes_query_version");
        OPT(xf, ok, xf_query_version_reply, "xcb_xfixes_query_version_reply");
        OPT(xf, ok, xf_select_cursor_checked, "xcb_xfixes_select_cursor_input_checked");
        OPT(xf, ok, xf_get_cursor_image, "xcb_xfixes_get_cursor_image");
        OPT(xf, ok, xf_get_cursor_image_reply, "xcb_xfixes_get_cursor_image_reply");
        OPT(xf, ok, xf_cursor_pixels, "xcb_xfixes_get_cursor_image_cursor_image");
        OPT(xf, ok, xf_cursor_pixels_len, "xcb_xfixes_get_cursor_image_cursor_image_length");
        x.has_xfixes = ok;
    }
    void *cp = dlopen("libxcb-composite.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (cp) {
        bool ok = true;
        OPT(cp, ok, comp_query_version, "xcb_composite_query_version");
        OPT(cp, ok, comp_query_version_reply, "xcb_composite_query_version_reply");
        OPT(cp, ok, comp_redirect_checked, "xcb_composite_redirect_window_checked");
        OPT(cp, ok, comp_name_pixmap_checked, "xcb_composite_name_window_pixmap_checked");
        x.has_comp = ok;
    }
#undef OPT
}

/* Exact match to crates/isocast-platform-linux/src/x11_session.rs */
uint32_t iso_x11_session(void) {
    const char *disp = getenv("DISPLAY");
    if (!disp || !*disp) return 0;
    if (getenv("WAYLAND_SOCKET")) return 0;
    const char *wl = getenv("WAYLAND_DISPLAY");
    if (!wl || !*wl) wl = "wayland-0";
    char path[PATH_MAX];
    if (wl[0] == '/') {
        if (strlen(wl) >= sizeof(path)) return 0;
        strcpy(path, wl);
    } else {
        const char *rt = getenv("XDG_RUNTIME_DIR");
        if (!rt || !*rt) return 1;
        int n = snprintf(path, sizeof(path), "%s/%s", rt, wl);
        if (n <= 0 || (size_t)n >= sizeof(path)) return 0;
    }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    if (strlen(path) >= sizeof(sa.sun_path)) return 0;
    sa.sun_family = AF_UNIX;
    strcpy(sa.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return 0;
    int rc = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
    int err = errno;
    close(fd);
    if (rc == 0) return 0;
    return (err == ENOENT || err == ECONNREFUSED) ? 1u : 0u;
}

static uint32_t even_side(uint32_t v) { return v >= 2u ? (v & ~1u) : 2u; }

static xcb_screen_t *screen_at(xcb_connection_t *c, int num) {
    const xcb_setup_t *setup = x.get_setup(c);
    if (!setup) return NULL;
    xcb_screen_iterator_t it = x.setup_roots_iterator(setup);
    for (int i = 0; i < num && it.rem > 0; ++i) x.screen_next(&it);
    return it.rem > 0 ? it.data : NULL;
}

static bool find_visual(const xcb_screen_t *scr, xcb_visualid_t vid, xcb_visualtype_t *out) {
    xcb_depth_iterator_t dit = x.screen_allowed_depths_iterator(scr);
    for (; dit.rem; x.depth_next(&dit)) {
        xcb_visualtype_t *vs = x.depth_visuals(dit.data);
        int n = x.depth_visuals_length(dit.data);
        for (int i = 0; i < n; ++i) {
            if (vs[i].visual_id == vid) { *out = vs[i]; return true; }
        }
    }
    return false;
}

static uint32_t popcnt32(uint32_t v) {
    uint32_t c = 0;
    while (v) { c += v & 1u; v >>= 1; }
    return c;
}

static uint32_t ctz32(uint32_t v) {
    uint32_t n = 0;
    while (v && !(v & 1u)) { v >>= 1; ++n; }
    return n;
}

static bool check_void(xcb_connection_t *c, xcb_void_cookie_t ck, uint8_t *err_code) {
    xcb_generic_error_t *e = x.request_check(c, ck);
    if (!e) return true;
    if (err_code) *err_code = e->error_code;
    free(e);
    return false;
}

static xcb_atom_t intern(xcb_connection_t *c, const char *name) {
    xcb_intern_atom_reply_t *r = x.intern_atom_reply(c, x.intern_atom(c, 0, (uint16_t)strlen(name), name), NULL);
    xcb_atom_t a = r ? r->atom : 0;
    free(r);
    return a;
}

static bool clamp_to_root(int16_t rx, int16_t ry, uint16_t rw, uint16_t rh,
                          uint16_t root_w, uint16_t root_h,
                          int16_t *ox, int16_t *oy, uint16_t *ow, uint16_t *oh) {
    int32_t x0 = rx > 0 ? rx : 0;
    int32_t y0 = ry > 0 ? ry : 0;
    int32_t x1 = (int32_t)rx + (int32_t)rw;
    int32_t y1 = (int32_t)ry + (int32_t)rh;
    if (x1 > (int32_t)root_w) x1 = root_w;
    if (y1 > (int32_t)root_h) y1 = root_h;
    if (x1 <= x0 || y1 <= y0) return false;
    *ox = (int16_t)x0;
    *oy = (int16_t)y0;
    *ow = (uint16_t)(x1 - x0);
    *oh = (uint16_t)(y1 - y0);
    return true;
}

typedef struct {
    bool is_window;
    uint32_t monitor_atom; /* 0 = root screen */
    xcb_window_t window;
    char label[192];
    uint16_t width, height;
    int16_t x, y;
    bool primary;
} Candidate;

/* Return valid RFC 3629 UTF-8 sequence length (1..4) at s[0..rem), or 0 if invalid. */
static size_t utf8_seq_len(const uint8_t *s, size_t rem) {
    if (!rem) return 0;
    uint8_t b0 = s[0];
    if (b0 < 0x80) return 1;
    if (b0 >= 0xc2 && b0 <= 0xdf) {
        if (rem < 2 || (s[1] & 0xc0) != 0x80) return 0;
        return 2;
    }
    if (b0 >= 0xe0 && b0 <= 0xef) {
        if (rem < 3 || (s[1] & 0xc0) != 0x80 || (s[2] & 0xc0) != 0x80) return 0;
        if (b0 == 0xe0 && s[1] < 0xa0) return 0; /* overlong */
        if (b0 == 0xed && s[1] >= 0xa0) return 0; /* UTF-16 surrogate */
        return 3;
    }
    if (b0 >= 0xf0 && b0 <= 0xf4) {
        if (rem < 4 || (s[1] & 0xc0) != 0x80 || (s[2] & 0xc0) != 0x80 || (s[3] & 0xc0) != 0x80) return 0;
        if (b0 == 0xf0 && s[1] < 0x90) return 0; /* overlong */
        if (b0 == 0xf4 && s[1] >= 0x90) return 0; /* > U+10FFFF */
        return 4;
    }
    return 0;
}

/* Copy printable UTF-8, replacing invalid bytes with U+FFFD and truncating on
 * codepoint boundaries so labels are always valid UTF-8 for strict JSON parsers. */
static size_t sanitize_label(const uint8_t *src, size_t n, char *dst, size_t cap) {
    if (!cap) return 0;
    size_t i = 0, j = 0;
    while (i < n && j + 1 < cap) {
        uint8_t c = src[i];
        if (c < 0x20 || c == 0x7f) { ++i; continue; }
        if (c < 0x80) { dst[j++] = (char)c; ++i; continue; }
        size_t sl = utf8_seq_len(src + i, n - i);
        if (sl > 0) {
            if (j + sl >= cap) break;
            memcpy(dst + j, src + i, sl);
            j += sl;
            i += sl;
        } else {
            if (j + 3 >= cap) break;
            dst[j++] = (char)0xef;
            dst[j++] = (char)0xbf;
            dst[j++] = (char)0xbd;
            ++i;
        }
    }
    while (j && dst[j - 1] == ' ') --j;
    dst[j] = 0;
    return j;
}

static size_t list_candidates(xcb_connection_t *c, xcb_screen_t *scr, bool want_window,
                              Candidate *out, size_t cap) {
    size_t count = 0;
    if (!want_window) {
        if (x.has_randr) {
            rr_mon_reply_t *rep = x.rr_get_monitors_reply(c, x.rr_get_monitors(c, scr->root, 1), NULL);
            if (rep) {
                rr_mon_iter_t it = x.rr_monitors_iter(rep);
                for (; it.rem > 0 && count < cap; x.rr_monitor_next(&it)) {
                    rr_mon_info_t *m = it.data;
                    char name[96] = {0};
                    int nout = x.rr_monitor_outputs_len(m);
                    if (nout > 0) {
                        uint32_t *outs = x.rr_monitor_outputs(m);
                        rr_out_reply_t *or = x.rr_get_output_info_reply(c, x.rr_get_output_info(c, outs[0], 0), NULL);
                        if (or) {
                            int onl = x.rr_output_name_len(or);
                            if (onl > 0) sanitize_label(x.rr_output_name(or), (size_t)onl, name, sizeof(name));
                            free(or);
                        }
                    }
                    if (!name[0]) {
                        xcb_get_atom_name_reply_t *ar = x.get_atom_name_reply(c, x.get_atom_name(c, m->name), NULL);
                        if (ar) {
                            int anl = x.get_atom_name_name_length(ar);
                            if (anl > 0) sanitize_label((const uint8_t *)x.get_atom_name_name(ar),
                                                        (size_t)anl, name, sizeof(name));
                            free(ar);
                        }
                    }
                    if (!name[0]) strcpy(name, "Display");
                    Candidate *cand = &out[count++];
                    *cand = (Candidate){ .is_window = false, .monitor_atom = m->name,
                                         .width = m->width, .height = m->height,
                                         .x = m->x, .y = m->y, .primary = m->primary != 0 };
                    snprintf(cand->label, sizeof(cand->label), "%s (%ux%u%s)",
                             name, (unsigned)m->width, (unsigned)m->height, m->primary ? ", primary" : "");
                }
                free(rep);
            }
        }
        if (count == 0 && cap > 0) {
            Candidate *cand = &out[count++];
            *cand = (Candidate){ .is_window = false, .monitor_atom = 0,
                                 .width = scr->width_in_pixels, .height = scr->height_in_pixels,
                                 .x = 0, .y = 0, .primary = true };
            snprintf(cand->label, sizeof(cand->label), "Display (%ux%u, primary)",
                     (unsigned)scr->width_in_pixels, (unsigned)scr->height_in_pixels);
        }
        return count;
    }
    xcb_atom_t a_client_list = intern(c, "_NET_CLIENT_LIST");
    xcb_atom_t a_wm_name = intern(c, "_NET_WM_NAME");
    xcb_window_t *wins = NULL;
    size_t nwins = 0;
    xcb_get_property_reply_t *cl = a_client_list ? x.get_property_reply(c,
        x.get_property(c, 0, scr->root, a_client_list, XCB_ATOM_WINDOW, 0, 4096), NULL) : NULL;
    xcb_query_tree_reply_t *qt = NULL;
    if (cl && cl->format == 32 && x.get_property_value_length(cl) >= 4) {
        wins = (xcb_window_t *)x.get_property_value(cl);
        nwins = (size_t)x.get_property_value_length(cl) / 4;
    } else {
        qt = x.query_tree_reply(c, x.query_tree(c, scr->root), NULL);
        if (qt) {
            int qlen = x.query_tree_children_length(qt);
            if (qlen > 0) {
                wins = x.query_tree_children(qt);
                nwins = (size_t)qlen;
            }
        }
    }
    for (size_t i = 0; i < nwins && i < 4096 && count < cap; ++i) {
        xcb_window_t w = wins[i];
        xcb_get_window_attributes_reply_t *attr = x.get_window_attributes_reply(c, x.get_window_attributes(c, w), NULL);
        if (!attr) continue;
        bool ok = attr->map_state == XCB_MAP_STATE_VIEWABLE &&
                  attr->_class == XCB_WINDOW_CLASS_INPUT_OUTPUT && !attr->override_redirect;
        free(attr);
        if (!ok) continue;
        xcb_get_geometry_reply_t *geom = x.get_geometry_reply(c, x.get_geometry(c, w), NULL);
        if (!geom || !geom->width || !geom->height) { free(geom); continue; }
        uint16_t gw = geom->width, gh = geom->height;
        free(geom);
        char title[96] = {0}, app[64] = {0};
        xcb_atom_t props[2] = { a_wm_name, XCB_ATOM_WM_NAME };
        for (int p = 0; p < 2 && !title[0]; ++p) {
            if (!props[p]) continue;
            xcb_get_property_reply_t *pr = x.get_property_reply(c,
                x.get_property(c, 0, w, props[p], XCB_ATOM_ANY, 0, 96), NULL);
            if (pr && pr->format == 8 && x.get_property_value_length(pr) > 0) {
                sanitize_label((const uint8_t *)x.get_property_value(pr),
                               (size_t)x.get_property_value_length(pr), title, sizeof(title));
            }
            free(pr);
        }
        xcb_get_property_reply_t *cr = x.get_property_reply(c,
            x.get_property(c, 0, w, XCB_ATOM_WM_CLASS, XCB_ATOM_STRING, 0, 96), NULL);
        if (cr && cr->format == 8 && x.get_property_value_length(cr) > 0) {
            const uint8_t *v = (const uint8_t *)x.get_property_value(cr);
            size_t vl = (size_t)x.get_property_value_length(cr);
            const uint8_t *nul = memchr(v, 0, vl);
            if (nul && (size_t)(nul - v) + 1 < vl) {
                const uint8_t *cls = nul + 1;
                size_t clen = vl - (size_t)(cls - v);
                const uint8_t *nul2 = memchr(cls, 0, clen);
                if (nul2) clen = (size_t)(nul2 - cls);
                sanitize_label(cls, clen, app, sizeof(app));
            }
            if (!app[0]) sanitize_label(v, nul ? (size_t)(nul - v) : vl, app, sizeof(app));
        }
        free(cr);
        Candidate *cand = &out[count++];
        *cand = (Candidate){ .is_window = true, .window = w, .width = gw, .height = gh };
        if (app[0] && title[0]) snprintf(cand->label, sizeof(cand->label), "%s - %s", app, title);
        else if (title[0]) snprintf(cand->label, sizeof(cand->label), "%s", title);
        else if (app[0]) snprintf(cand->label, sizeof(cand->label), "%s", app);
        else snprintf(cand->label, sizeof(cand->label), "Window 0x%x", (unsigned)w);
    }
    free(cl);
    free(qt);
    return count;
}

typedef struct {
    uint32_t width, height, flags, id_len, name_len;
    uint8_t uid[128], name[192];
} X11DisplayRow;

int32_t iso_x11_list_displays(X11DisplayRow *rows, size_t cap) {
    if (!iso_x11_session()) return 0;
    pthread_once(&x_once, load_x);
    if (!x.ok) return 0;
    int screen_num = 0;
    xcb_connection_t *c = x.connect(NULL, &screen_num);
    if (!c || x.connection_has_error(c)) { if (c) x.disconnect(c); return 0; }
    xcb_screen_t *scr = screen_at(c, screen_num);
    if (!scr) { x.disconnect(c); return 0; }
    Candidate cands[32];
    size_t n = list_candidates(c, scr, false, cands, 32);
    x.disconnect(c);
    size_t out_n = n < cap ? n : cap;
    bool any_primary = false;
    for (size_t i = 0; i < out_n; ++i) if (cands[i].primary) any_primary = true;
    if (out_n > 0 && !any_primary) cands[0].primary = true;
    for (size_t i = 0; i < out_n; ++i) {
        X11DisplayRow *r = &rows[i];
        memset(r, 0, sizeof(*r));
        r->width = cands[i].width;
        r->height = cands[i].height;
        r->flags = cands[i].primary ? 1u : 0u;
        int idn = snprintf((char *)r->uid, sizeof(r->uid), "%s", cands[i].primary ? "main" : "display");
        if (!cands[i].primary) idn = snprintf((char *)r->uid, sizeof(r->uid), "x11-%zu", i);
        r->id_len = idn > 0 ? (uint32_t)idn : 0;
        r->name_len = (uint32_t)strnlen(cands[i].label, sizeof(r->name));
        memcpy(r->name, cands[i].label, r->name_len);
    }
    return (int32_t)out_n;
}

typedef struct {
    xcb_connection_t *conn;
    xcb_window_t root;
    bool is_window;
    uint32_t monitor_atom;
    xcb_window_t target_window;
    xcb_drawable_t drawable;
    bool mapped, cursor, randr_events, cursor_events, cursor_dirty, geom_dirty;
    int16_t rx, ry, ox, oy;
    uint16_t rw, rh;
    uint32_t out_w, out_h;
    xcb_visualtype_t visual;
    uint8_t depth;
    size_t bpp, pad;
    bool little_endian;
} X11Share;

static bool share_refresh(X11Share *sh, bool initial, bool *destroyed) {
    if (destroyed) *destroyed = false;
    bool changed = sh->geom_dirty || initial;
    sh->geom_dirty = false;
    xcb_generic_event_t *ev;
    while ((ev = x.poll_for_event(sh->conn))) {
        uint8_t code = ev->response_type & 0x7fu;
        if (sh->is_window) {
            if (code == XCB_DESTROY_NOTIFY) {
                xcb_destroy_notify_event_t *de = (xcb_destroy_notify_event_t *)ev;
                if (de->window == sh->target_window) {
                    if (destroyed) *destroyed = true;
                    free(ev);
                    return false;
                }
            } else if (code == XCB_UNMAP_NOTIFY) {
                xcb_unmap_notify_event_t *ue = (xcb_unmap_notify_event_t *)ev;
                if (ue->window == sh->target_window) sh->mapped = false;
            } else if (code == XCB_MAP_NOTIFY) {
                xcb_map_notify_event_t *me = (xcb_map_notify_event_t *)ev;
                if (me->window == sh->target_window) changed = true;
            } else if (code == XCB_CONFIGURE_NOTIFY) {
                xcb_configure_notify_event_t *ce = (xcb_configure_notify_event_t *)ev;
                if (ce->window == sh->target_window) changed = true;
            }
        } else {
            /* Any RandR or cursor extension event triggers a refresh. */
            if (code >= 64) { changed = true; sh->cursor_dirty = true; }
        }
        if (code >= 64) sh->cursor_dirty = true;
        free(ev);
    }

    if (sh->is_window) {
        xcb_get_window_attributes_reply_t *attr = x.get_window_attributes_reply(sh->conn,
            x.get_window_attributes(sh->conn, sh->target_window), NULL);
        if (!attr) { if (destroyed) *destroyed = true; return false; }
        bool viewable = attr->map_state == XCB_MAP_STATE_VIEWABLE;
        free(attr);
        if (!viewable) { sh->mapped = false; return !initial; }
        if (changed || !sh->mapped) {
            xcb_get_geometry_reply_t *geom = x.get_geometry_reply(sh->conn,
                x.get_geometry(sh->conn, sh->target_window), NULL);
            if (!geom) { if (destroyed) *destroyed = true; return false; }
            uint16_t bw = geom->border_width;
            free(geom);
            xcb_pixmap_t pix = x.generate_id(sh->conn);
            uint8_t ec = 0;
            if (!check_void(sh->conn, x.comp_name_pixmap_checked(sh->conn, sh->target_window, pix), &ec)) {
                if (ec == XCB_MATCH) { sh->mapped = false; return !initial; }
                return false;
            }
            if (sh->drawable != sh->root) x.free_pixmap(sh->conn, sh->drawable);
            sh->drawable = pix;
            sh->mapped = true;
            xcb_get_geometry_reply_t *backing = x.get_geometry_reply(sh->conn, x.get_geometry(sh->conn, pix), NULL);
            if (!backing) return false;
            uint32_t inset = (uint32_t)bw * 2u;
            if (bw > INT16_MAX || (uint32_t)backing->width <= inset || (uint32_t)backing->height <= inset) {
                free(backing);
                sh->mapped = false;
                return !initial;
            }
            sh->rx = (int16_t)bw;
            sh->ry = (int16_t)bw;
            sh->rw = (uint16_t)((uint32_t)backing->width - inset);
            sh->rh = (uint16_t)((uint32_t)backing->height - inset);
            free(backing);
        }
        if (sh->cursor) {
            xcb_translate_coordinates_reply_t *tr = x.translate_coordinates_reply(sh->conn,
                x.translate_coordinates(sh->conn, sh->target_window, sh->root, 0, 0), NULL);
            if (tr) { sh->ox = tr->dst_x; sh->oy = tr->dst_y; free(tr); }
        }
    } else if (changed || !sh->randr_events) {
        xcb_get_geometry_reply_t *rg = x.get_geometry_reply(sh->conn, x.get_geometry(sh->conn, sh->root), NULL);
        if (!rg) return false;
        uint16_t root_w = rg->width, root_h = rg->height;
        free(rg);
        if (sh->monitor_atom && x.has_randr) {
            rr_mon_reply_t *rep = x.rr_get_monitors_reply(sh->conn, x.rr_get_monitors(sh->conn, sh->root, 1), NULL);
            if (!rep) return false;
            bool found = false;
            rr_mon_iter_t it = x.rr_monitors_iter(rep);
            for (; it.rem > 0; x.rr_monitor_next(&it)) {
                if (it.data->name == sh->monitor_atom) {
                    found = true;
                    if (!clamp_to_root(it.data->x, it.data->y, it.data->width, it.data->height,
                                       root_w, root_h, &sh->rx, &sh->ry, &sh->rw, &sh->rh)) {
                        free(rep);
                        if (initial) return false;
                        sh->geom_dirty = true;
                        return true;
                    }
                    sh->ox = sh->rx; sh->oy = sh->ry;
                    break;
                }
            }
            free(rep);
            if (!found) { if (destroyed) *destroyed = true; return false; }
        } else {
            sh->rx = 0; sh->ry = 0; sh->rw = root_w; sh->rh = root_h;
            sh->ox = 0; sh->oy = 0;
        }
    }
    return sh->rw >= 1 && sh->rw <= 8192 && sh->rh >= 1 && sh->rh <= 8192;
}

static void share_close(X11Share *sh) {
    if (!sh) return;
    if (sh->conn) {
        if (sh->drawable && sh->drawable != sh->root) x.free_pixmap(sh->conn, sh->drawable);
        x.disconnect(sh->conn);
    }
    free(sh);
}

static X11Share *share_open(xcb_connection_t *c, xcb_screen_t *scr, bool is_window,
                            uint32_t monitor_atom, xcb_window_t win, bool cursor) {
    X11Share *sh = calloc(1, sizeof(*sh));
    if (!sh) { x.disconnect(c); return NULL; }
    sh->conn = c;
    sh->root = scr->root;
    sh->is_window = is_window;
    sh->monitor_atom = monitor_atom;
    sh->target_window = win;
    sh->drawable = scr->root;
    sh->mapped = true;
    sh->cursor = cursor;
    sh->cursor_dirty = true;
    sh->geom_dirty = true;
    sh->little_endian = x.get_setup(c)->image_byte_order == XCB_IMAGE_ORDER_LSB_FIRST;

    if (cursor && x.has_xfixes) {
        xf_ver_reply_t *vr = x.xf_query_version_reply(c, x.xf_query_version(c, 4, 0), NULL);
        if (vr) {
            free(vr);
            sh->cursor_events = check_void(c, x.xf_select_cursor_checked(c, sh->root, 1u), NULL);
        } else {
            sh->cursor = false;
        }
    } else {
        sh->cursor = false;
    }

    xcb_window_t target_w = sh->root;
    if (is_window) {
        if (!x.has_comp) { share_close(sh); return NULL; }
        comp_ver_reply_t *cr = x.comp_query_version_reply(c, x.comp_query_version(c, 0, 4), NULL);
        if (!cr) { share_close(sh); return NULL; }
        free(cr);
        uint32_t mask = XCB_EVENT_MASK_STRUCTURE_NOTIFY;
        if (!check_void(c, x.change_window_attributes_checked(c, win, XCB_CW_EVENT_MASK, &mask), NULL) ||
            !check_void(c, x.comp_redirect_checked(c, win, 0), NULL)) {
            share_close(sh);
            return NULL;
        }
        target_w = win;
    } else if (x.has_randr) {
        sh->randr_events = check_void(c, x.rr_select_input_checked(c, sh->root, 0x001fu), NULL);
    }

    xcb_get_window_attributes_reply_t *attr = x.get_window_attributes_reply(c, x.get_window_attributes(c, target_w), NULL);
    xcb_get_geometry_reply_t *geom = x.get_geometry_reply(c, x.get_geometry(c, target_w), NULL);
    if (!attr || !geom || !find_visual(scr, attr->visual, &sh->visual) ||
        sh->visual._class != XCB_VISUAL_CLASS_TRUE_COLOR ||
        !sh->visual.red_mask || !sh->visual.green_mask || !sh->visual.blue_mask ||
        popcnt32(sh->visual.red_mask) > 16 || popcnt32(sh->visual.green_mask) > 16 || popcnt32(sh->visual.blue_mask) > 16) {
        free(attr); free(geom); share_close(sh); return NULL;
    }
    sh->depth = geom->depth;
    free(attr); free(geom);

    const xcb_setup_t *setup = x.get_setup(c);
    xcb_format_t *fmts = x.setup_pixmap_formats(setup);
    int nfmts = x.setup_pixmap_formats_length(setup);
    bool found_fmt = false;
    for (int i = 0; i < nfmts; ++i) {
        if (fmts[i].depth == sh->depth) {
            if ((fmts[i].bits_per_pixel == 16 || fmts[i].bits_per_pixel == 24 || fmts[i].bits_per_pixel == 32) &&
                (fmts[i].scanline_pad == 8 || fmts[i].scanline_pad == 16 || fmts[i].scanline_pad == 32)) {
                sh->bpp = fmts[i].bits_per_pixel / 8;
                sh->pad = fmts[i].scanline_pad / 8;
                found_fmt = true;
            }
            break;
        }
    }
    if (!found_fmt || !share_refresh(sh, true, NULL)) { share_close(sh); return NULL; }
    sh->out_w = even_side(sh->rw);
    sh->out_h = even_side(sh->rh);
    return sh;
}

/* Parse a non-negative integer without strtol (avoiding GLIBC_2.38). */
static bool parse_u32_str(const char *s, size_t n, uint32_t *out) {
    while (n && (*s == ' ' || *s == '\t' || *s == '\r' || *s == '\n')) { ++s; --n; }
    while (n && (s[n - 1] == ' ' || s[n - 1] == '\t' || s[n - 1] == '\r' || s[n - 1] == '\n')) --n;
    if (!n || n > 10) return false;
    uint64_t v = 0;
    for (size_t i = 0; i < n; ++i) {
        if (s[i] < '0' || s[i] > '9') return false;
        v = v * 10 + (uint64_t)(s[i] - '0');
        if (v > UINT32_MAX) return false;
    }
    *out = (uint32_t)v;
    return true;
}

static size_t json_esc(const char *src, char *dst, size_t cap) {
    if (!cap) return 0;
    const uint8_t *s = (const uint8_t *)src;
    size_t n = strlen(src), i = 0, j = 0;
    while (i < n && j + 1 < cap) {
        uint8_t c = s[i];
        if (c == '"' || c == '\\') {
            if (j + 2 >= cap) break;
            dst[j++] = '\\';
            dst[j++] = (char)c;
            ++i;
        } else if (c < 0x20 || c == 0x7f) {
            ++i;
        } else if (c < 0x80) {
            dst[j++] = (char)c;
            ++i;
        } else {
            size_t sl = utf8_seq_len(s + i, n - i);
            if (sl > 0) {
                if (j + sl >= cap) break;
                memcpy(dst + j, s + i, sl);
                j += sl;
                i += sl;
            } else {
                if (j + 3 >= cap) break;
                dst[j++] = (char)0xef;
                dst[j++] = (char)0xbf;
                dst[j++] = (char)0xbd;
                ++i;
            }
        }
    }
    dst[j] = 0;
    return j;
}

static bool picker_cancelled(const atomic_bool *cancel) {
    return cancel && atomic_load(cancel);
}

/* Invoke sibling `isocast-ui --x11-pick` matching Rust x11.rs:204-263. */
static bool invoke_picker(const char *heading, const Candidate *cands, size_t count,
                          const atomic_bool *cancel, size_t *chosen, char *err, size_t err_cap) {
    if (picker_cancelled(cancel)) {
        snprintf(err, err_cap, "X11 sharing cancelled");
        return false;
    }
    char exe[PATH_MAX];
    ssize_t elen = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    if (elen <= 0 || (size_t)elen >= sizeof(exe)) {
        snprintf(err, err_cap, "cannot resolve picker executable");
        return false;
    }
    exe[elen] = 0;
    char *slash = strrchr(exe, '/');
    if (!slash || (size_t)(slash - exe) + sizeof("/isocast-ui") >= sizeof(exe)) {
        snprintf(err, err_cap, "picker path too long");
        return false;
    }
    strcpy(slash + 1, "isocast-ui");
    if (access(exe, X_OK) != 0) {
        snprintf(err, err_cap, "X11 picker (isocast-ui) is not installed");
        return false;
    }
    int to_child[2], from_child[2];
    if (pipe2(to_child, O_CLOEXEC) != 0) return false;
    if (pipe2(from_child, O_CLOEXEC) != 0) { close(to_child[0]); close(to_child[1]); return false; }
    pid_t parent = getpid();
    pid_t pid = fork();
    if (pid < 0) {
        close(to_child[0]); close(to_child[1]); close(from_child[0]); close(from_child[1]);
        return false;
    }
    if (pid == 0) {
        if (prctl(PR_SET_PDEATHSIG, SIGTERM) < 0 || getppid() != parent) _exit(127);
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        int in_fd = to_child[0], out_fd = from_child[1];
        if (out_fd == STDIN_FILENO) {
            out_fd = fcntl(out_fd, F_DUPFD_CLOEXEC, 3);
            if (out_fd < 0) _exit(127);
        }
        if (in_fd != STDIN_FILENO) {
            if (dup2(in_fd, STDIN_FILENO) < 0) _exit(127);
            close(in_fd);
        } else {
            (void)fcntl(STDIN_FILENO, F_SETFD, 0);
        }
        if (out_fd != STDOUT_FILENO) {
            if (dup2(out_fd, STDOUT_FILENO) < 0) _exit(127);
            close(out_fd);
        } else {
            (void)fcntl(STDOUT_FILENO, F_SETFD, 0);
        }
        if (to_child[1] != STDIN_FILENO && to_child[1] != STDOUT_FILENO) close(to_child[1]);
        if (from_child[0] != STDIN_FILENO && from_child[0] != STDOUT_FILENO) close(from_child[0]);
        char *argv[] = { exe, "--x11-pick", NULL };
        execv(exe, argv);
        _exit(127);
    }
    close(to_child[0]);
    close(from_child[1]);
    char payload[16384];
    size_t pos = 0, sent_count = 0;
    char esc[384];
    json_esc(heading, esc, sizeof(esc));
    pos += (size_t)snprintf(payload + pos, sizeof(payload) - pos, "[\"%s\",[", esc);
    for (size_t i = 0; i < count; ++i) {
        size_t el = json_esc(cands[i].label, esc, sizeof(esc));
        if (pos + el + 6 >= sizeof(payload)) break;
        pos += (size_t)snprintf(payload + pos, sizeof(payload) - pos, "%s\"%s\"", i ? "," : "", esc);
        ++sent_count;
    }
    pos += (size_t)snprintf(payload + pos, sizeof(payload) - pos, "]]");
    int wflags = fcntl(to_child[1], F_GETFL, 0);
    if (wflags >= 0) (void)fcntl(to_child[1], F_SETFL, wflags | O_NONBLOCK);
    size_t written = 0;
    bool kill_child = false;
    struct timespec start_ts, cur_ts;
    clock_gettime(CLOCK_MONOTONIC, &start_ts);
    while (written < pos) {
        if (picker_cancelled(cancel)) { kill_child = true; break; }
        ssize_t w = write(to_child[1], payload + written, pos - written);
        if (w > 0) { written += (size_t)w; continue; }
        if (w < 0 && errno == EINTR) continue;
        if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd wp = { .fd = to_child[1], .events = POLLOUT };
            int pr = poll(&wp, 1, 100);
            clock_gettime(CLOCK_MONOTONIC, &cur_ts);
            if ((pr < 0 && errno != EINTR) || cur_ts.tv_sec - start_ts.tv_sec >= 10) {
                kill_child = true;
                break;
            }
            continue;
        }
        kill_child = true;
        break;
    }
    close(to_child[1]);

    char reply[64];
    size_t rlen = 0;
    bool eof = false, timed_out = false;
    while (!kill_child) {
        if (picker_cancelled(cancel)) { kill_child = true; break; }
        struct pollfd pfd = { .fd = from_child[0], .events = POLLIN };
        int pr = poll(&pfd, 1, 100);
        if (pr > 0) {
            ssize_t r = read(from_child[0], reply + rlen, sizeof(reply) - 1 - rlen);
            if (r > 0) {
                rlen += (size_t)r;
                if (rlen + 1 >= sizeof(reply)) { kill_child = true; break; }
            } else if (r == 0) {
                eof = true;
                break;
            } else if (errno == EINTR) {
                continue;
            } else {
                kill_child = true;
                break;
            }
        } else if (pr == 0) {
            clock_gettime(CLOCK_MONOTONIC, &cur_ts);
            if (cur_ts.tv_sec - start_ts.tv_sec >= 180) {
                timed_out = true;
                kill_child = true;
                break;
            }
        } else if (errno != EINTR) {
            kill_child = true;
            break;
        }
    }
    close(from_child[0]);
    int status = 0;
    bool reaped = false;
    if (!kill_child && eof) {
        for (int tries = 0; tries < 40; ++tries) {
            pid_t wr = waitpid(pid, &status, WNOHANG);
            if (wr == pid) { reaped = true; break; }
            if (wr < 0 && errno != EINTR) { reaped = true; status = -1; break; }
            if (picker_cancelled(cancel)) break;
            struct timespec nap = { 0, 50000000L };
            nanosleep(&nap, NULL);
        }
    }
    if (!reaped) {
        kill(pid, SIGKILL);
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
        kill_child = true;
    }
    if (picker_cancelled(cancel)) {
        snprintf(err, err_cap, "X11 sharing cancelled");
        return false;
    }
    if (timed_out) {
        snprintf(err, err_cap, "X11 picker timed out");
        return false;
    }
    if (kill_child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        snprintf(err, err_cap, "X11 picker cancelled or failed");
        return false;
    }
    reply[rlen] = 0;
    uint32_t idx = 0;
    if (!parse_u32_str(reply, rlen, &idx) || idx >= sent_count) {
        snprintf(err, err_cap, "X11 sharing cancelled");
        return false;
    }
    *chosen = idx;
    return true;
}

/* Handoff table for picked live X11 shares. */
enum { HANDOFFS = 16, STREAMS = 16, SLOTS = 4, TICKS = 141120000 };
enum { INVALID = -1, BAD = -2, FULL = -3, DISABLED = -4 };

static pthread_mutex_t x11_lock = PTHREAD_MUTEX_INITIALIZER;
static struct { uint64_t id; X11Share *share; } handoffs[HANDOFFS];
static uint64_t next_handoff = 1;

int32_t iso_x11_pick(uint32_t is_window, uint32_t cursor, const atomic_bool *cancel,
                     uint64_t *out_handle, uint32_t *out_w, uint32_t *out_h,
                     char *err, size_t err_cap) {
    if (!out_handle || !out_w || !out_h) return BAD;
    if (!iso_x11_session()) { snprintf(err, err_cap, "not an X11 session"); return DISABLED; }
    if (picker_cancelled(cancel)) { snprintf(err, err_cap, "X11 sharing cancelled"); return INVALID; }
    pthread_once(&x_once, load_x);
    if (!x.ok) { snprintf(err, err_cap, "libxcb.so.1 unavailable"); return DISABLED; }
    int screen_num = 0;
    xcb_connection_t *c = x.connect(NULL, &screen_num);
    if (!c || x.connection_has_error(c)) {
        if (c) x.disconnect(c);
        snprintf(err, err_cap, "cannot connect to X11 display");
        return DISABLED;
    }
    xcb_screen_t *scr = screen_at(c, screen_num);
    if (!scr) { x.disconnect(c); snprintf(err, err_cap, "no X11 screen"); return DISABLED; }
    Candidate cands[64];
    size_t count = list_candidates(c, scr, is_window != 0, cands, 64);
    if (!count) {
        x.disconnect(c);
        snprintf(err, err_cap, is_window ? "no X11 windows available" : "no X11 displays available");
        return INVALID;
    }
    size_t idx = 0;
    if (!invoke_picker(is_window ? "Choose a window to record" : "Choose a screen to record",
                       cands, count, cancel, &idx, err, err_cap)) {
        x.disconnect(c);
        return INVALID;
    }
    if (picker_cancelled(cancel)) {
        x.disconnect(c);
        snprintf(err, err_cap, "X11 sharing cancelled");
        return INVALID;
    }
    X11Share *sh = share_open(c, scr, cands[idx].is_window, cands[idx].monitor_atom,
                              cands[idx].window, cursor != 0);
    if (!sh) {
        snprintf(err, err_cap, "failed to open chosen X11 target");
        return DISABLED;
    }
    pthread_mutex_lock(&x11_lock);
    uint64_t hid = 0;
    for (int i = 0; i < HANDOFFS; ++i) {
        if (!handoffs[i].id) {
            hid = next_handoff++;
            handoffs[i].id = hid;
            handoffs[i].share = sh;
            break;
        }
    }
    pthread_mutex_unlock(&x11_lock);
    if (!hid) { share_close(sh); snprintf(err, err_cap, "too many X11 shares"); return FULL; }
    *out_handle = hid;
    *out_w = sh->out_w;
    *out_h = sh->out_h;
    return 0;
}

void iso_x11_drop_handle(uint64_t handle) {
    if (!handle) return;
    X11Share *sh = NULL;
    pthread_mutex_lock(&x11_lock);
    for (int i = 0; i < HANDOFFS; ++i) {
        if (handoffs[i].id == handle) {
            sh = handoffs[i].share;
            handoffs[i].id = 0;
            handoffs[i].share = NULL;
            break;
        }
    }
    pthread_mutex_unlock(&x11_lock);
    if (sh) share_close(sh);
}

static X11Share *take_handle(uint64_t handle) {
    X11Share *sh = NULL;
    pthread_mutex_lock(&x11_lock);
    for (int i = 0; i < HANDOFFS; ++i) {
        if (handoffs[i].id == handle) {
            sh = handoffs[i].share;
            handoffs[i].id = 0;
            handoffs[i].share = NULL;
            break;
        }
    }
    pthread_mutex_unlock(&x11_lock);
    return sh;
}

typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} X11Sample;
typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline;
} X11Health;
typedef struct {
    X11Sample sample;
    bool borrowed;
} X11Slot;

typedef struct {
    X11Share *share;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    pthread_t worker;
    bool running, closing, paused, gap, allocated, notified;
    uint16_t bank, capacity;
    uint32_t stream_idx;
    uint64_t epoch, cut_gen;
    int64_t duration;
    uint32_t fps_num, fps_den;
    X11Health health;
    X11Slot slots[SLOTS];
    /* SHM state owned solely by worker thread */
    bool shm_ok;
    xcb_shm_seg_t shm_seg;
    uint8_t *shm_addr;
    size_t shm_len;
    uint8_t *bgra;
    xf_cur_reply_t *cursor_cache;
} X11Stream;

static X11Stream *xstreams[STREAMS];
static uint32_t xgens[STREAMS], xserials[STREAMS];

static int64_t now_ticks(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return (int64_t)ts.tv_sec * TICKS + (int64_t)ts.tv_nsec * TICKS / 1000000000LL;
}

static void shm_release(X11Stream *s) {
    if (s->shm_seg) {
        if (x.has_shm && s->share && s->share->conn) x.shm_detach(s->share->conn, s->shm_seg);
        s->shm_seg = 0;
    }
    if (s->shm_addr) { shmdt(s->shm_addr); s->shm_addr = NULL; }
    s->shm_len = 0;
}

static bool shm_ensure(X11Stream *s, size_t len) {
    if (!s->shm_ok || !x.has_shm) return false;
    if (s->shm_addr && s->shm_len >= len) return true;
    shm_release(s);
    int shmid = shmget(IPC_PRIVATE, len, IPC_CREAT | 0600);
    if (shmid < 0) { s->shm_ok = false; return false; }
    void *addr = shmat(shmid, NULL, 0);
    /* Mark for immediate removal on last detach so a crash can never leak SHM. */
    shmctl(shmid, IPC_RMID, NULL);
    if (addr == (void *)-1) { s->shm_ok = false; return false; }
    xcb_shm_seg_t seg = x.generate_id(s->share->conn);
    if (!check_void(s->share->conn, x.shm_attach_checked(s->share->conn, seg, (uint32_t)shmid, 0), NULL)) {
        shmdt(addr);
        s->shm_ok = false;
        return false;
    }
    s->shm_seg = seg;
    s->shm_addr = (uint8_t *)addr;
    s->shm_len = len;
    return true;
}

static bool cursor_hits_target(xcb_connection_t *c, xcb_window_t root, xcb_window_t start,
                               xcb_window_t target, int16_t px, int16_t py) {
    xcb_window_t cur = start;
    for (int depth = 0; depth < 64; ++depth) {
        if (cur == target) return true;
        if (!cur) return false;
        xcb_translate_coordinates_reply_t *tr = x.translate_coordinates_reply(c,
            x.translate_coordinates(c, root, cur, px, py), NULL);
        if (!tr) return false;
        xcb_window_t child = tr->child;
        free(tr);
        if (!child) return false;
        cur = child;
    }
    return cur == target;
}

static void convert_and_letterbox(X11Stream *s, const uint8_t *src, size_t stride,
                                  uint32_t sw, uint32_t sh_h, const xf_cur_reply_t *cur,
                                  const uint32_t *cur_px) {
    X11Share *sh = s->share;
    uint32_t dw = sh->out_w, dh = sh->out_h;
    uint32_t w, h;
    if ((uint64_t)dw * sh_h <= (uint64_t)dh * sw) {
        w = dw;
        h = (uint32_t)((uint64_t)sh_h * dw / sw);
        if (!h) h = 1;
    } else {
        w = (uint32_t)((uint64_t)sw * dh / sh_h);
        if (!w) w = 1;
        h = dh;
    }
    uint32_t left = (dw - w) / 2u, top = (dh - h) / 2u;
    uint32_t bm = sh->visual.blue_mask, gm = sh->visual.green_mask, rm = sh->visual.red_mask;
    uint32_t bs = ctz32(bm), gs = ctz32(gm), rs = ctz32(rm);
    uint32_t bmax = bm >> bs, gmax = gm >> gs, rmax = rm >> rs;
    bool native = sh->little_endian && sh->bpp == 4 && bm == 0xffu && gm == 0xff00u && rm == 0xff0000u;
    bool has_alpha = sh->is_window && sh->depth == 32 && sh->bpp == 4 && (bm | gm | rm) == 0x00ffffffu;

    for (uint32_t y = 0; y < dh; ++y) {
        uint8_t *dst_row = s->bgra + (size_t)y * dw * 4;
        if (y < top || y >= top + h) {
            for (uint32_t px = 0; px < dw; ++px) {
                dst_row[px * 4 + 0] = 0; dst_row[px * 4 + 1] = 0;
                dst_row[px * 4 + 2] = 0; dst_row[px * 4 + 3] = 255;
            }
            continue;
        }
        uint32_t dy = y - top;
        uint32_t sy = (uint32_t)((uint64_t)dy * sh_h / h);
        const uint8_t *srow = src + (size_t)sy * stride;
        for (uint32_t px = 0; px < left; ++px) {
            dst_row[px * 4 + 0] = 0; dst_row[px * 4 + 1] = 0;
            dst_row[px * 4 + 2] = 0; dst_row[px * 4 + 3] = 255;
        }
        for (uint32_t px = left + w; px < dw; ++px) {
            dst_row[px * 4 + 0] = 0; dst_row[px * 4 + 1] = 0;
            dst_row[px * 4 + 2] = 0; dst_row[px * 4 + 3] = 255;
        }
        uint8_t *dest = dst_row + (size_t)left * 4;
        if (native && w == sw) {
            memcpy(dest, srow, (size_t)w * 4);
            if (!has_alpha) {
                for (uint32_t dx = 0; dx < w; ++dx) dest[dx * 4 + 3] = 255;
            }
        } else {
            for (uint32_t dx = 0; dx < w; ++dx) {
                size_t at = (size_t)((uint64_t)dx * sw / w) * sh->bpp;
                uint32_t raw = 0;
                for (size_t bi = 0; bi < sh->bpp; ++bi) {
                    size_t shift = 8 * (sh->little_endian ? bi : sh->bpp - 1 - bi);
                    raw |= (uint32_t)srow[at + bi] << shift;
                }
                dest[dx * 4 + 0] = (uint8_t)(((raw & bm) >> bs) * 255u / bmax);
                dest[dx * 4 + 1] = (uint8_t)(((raw & gm) >> gs) * 255u / gmax);
                dest[dx * 4 + 2] = (uint8_t)(((raw & rm) >> rs) * 255u / rmax);
                dest[dx * 4 + 3] = has_alpha ? (uint8_t)(raw >> 24) : 255u;
            }
        }
        if (cur && cur_px) {
            int32_t cleft = (int32_t)cur->x - (int32_t)cur->xhot - (int32_t)sh->ox;
            int32_t cy = (int32_t)sy - ((int32_t)cur->y - (int32_t)cur->yhot - (int32_t)sh->oy);
            if (cy >= 0 && cy < (int32_t)cur->height) {
                int32_t cend = cleft + (int32_t)cur->width;
                uint32_t dstart = cleft > 0 ? (uint32_t)(((uint64_t)cleft * w + sw - 1) / sw) : 0u;
                uint32_t dend = cend > 0 ? (uint32_t)(((uint64_t)cend * w + sw - 1) / sw) : 0u;
                if (dend > w) dend = w;
                for (uint32_t dx = dstart; dx < dend; ++dx) {
                    int32_t cx = (int32_t)((uint64_t)dx * sw / w) - cleft;
                    if (cx < 0 || cx >= (int32_t)cur->width) continue;
                    uint32_t argb = cur_px[(size_t)cy * cur->width + (size_t)cx];
                    uint32_t ca = argb >> 24, inv = 255u - ca;
                    uint8_t *px = dest + (size_t)dx * 4;
                    for (int ch = 0; ch < 3; ++ch) {
                        uint32_t v = ((argb >> (8 * ch)) & 255u) + ((uint32_t)px[ch] * inv + 127u) / 255u;
                        px[ch] = v > 255u ? 255u : (uint8_t)v;
                    }
                    if (has_alpha) {
                        uint32_t a = ca + ((uint32_t)px[3] * inv + 127u) / 255u;
                        px[3] = a > 255u ? 255u : (uint8_t)a;
                    }
                }
            }
        }
        if (has_alpha) {
            for (uint32_t dx = 0; dx < w; ++dx) {
                uint8_t *px = dest + (size_t)dx * 4;
                uint32_t a = px[3];
                if (a == 0) { px[0] = px[1] = px[2] = 0; }
                else if (a != 255) {
                    for (int ch = 0; ch < 3; ++ch) {
                        uint32_t v = ((uint32_t)px[ch] * 255u + a / 2u) / a;
                        px[ch] = v > 255u ? 255u : (uint8_t)v;
                    }
                }
            }
        }
    }
}

static bool capture_one(X11Stream *s, uint64_t snap_gen, uint64_t snap_epoch) {
    X11Share *sh = s->share;
    bool destroyed = false;
    if (!share_refresh(sh, false, &destroyed)) {
        if (destroyed) {
            pthread_mutex_lock(&s->mu);
            s->health.offline = 1;
            pthread_mutex_unlock(&s->mu);
        }
        return false;
    }
    if (!sh->mapped || sh->geom_dirty) return false;
    uint16_t cw = (sh->rw & ~1u) ? (uint16_t)(sh->rw & ~1u) : 1u;
    uint16_t ch = (sh->rh & ~1u) ? (uint16_t)(sh->rh & ~1u) : 1u;
    size_t row_bytes = (size_t)cw * sh->bpp;
    size_t stride = ((row_bytes + sh->pad - 1) / sh->pad) * sh->pad;
    size_t len = stride * (size_t)ch;

    const uint8_t *raw = NULL;
    xcb_get_image_reply_t *gir = NULL;
    if (shm_ensure(s, len)) {
        xcb_generic_error_t *err = NULL;
        xcb_shm_get_image_reply_t *sr = x.shm_get_image_reply(sh->conn,
            x.shm_get_image(sh->conn, sh->drawable, sh->rx, sh->ry, cw, ch, 0xffffffffu,
                            XCB_IMAGE_FORMAT_Z_PIXMAP, s->shm_seg, 0), &err);
        if (sr && !err && sr->depth == sh->depth && sr->size == (uint32_t)len) {
            raw = s->shm_addr;
        } else {
            if (err && err->error_code == XCB_MATCH) {
                sh->geom_dirty = true;
                free(sr); free(err);
                return false;
            }
            shm_release(s);
            s->shm_ok = false;
        }
        free(sr);
        free(err);
    }
    if (!raw) {
        xcb_generic_error_t *err = NULL;
        gir = x.get_image_reply(sh->conn,
            x.get_image(sh->conn, XCB_IMAGE_FORMAT_Z_PIXMAP, sh->drawable,
                        sh->rx, sh->ry, cw, ch, 0xffffffffu), &err);
        int dlen = gir ? x.get_image_data_length(gir) : -1;
        if (!gir || err || gir->depth != sh->depth || dlen < 0 || (size_t)dlen < len ||
            (uint64_t)gir->length * 4u < (uint64_t)len) {
            if (err && err->error_code == XCB_MATCH) sh->geom_dirty = true;
            free(gir); free(err);
            return false;
        }
        raw = x.get_image_data(gir);
    }

    const xf_cur_reply_t *draw_cur = NULL;
    const uint32_t *draw_px = NULL;
    if (sh->cursor && x.has_xfixes) {
        xcb_window_t first_child = 0;
        bool show = false;
        if (!sh->cursor_events || sh->cursor_dirty || !s->cursor_cache) {
            xf_cur_reply_t *cr = x.xf_get_cursor_image_reply(sh->conn, x.xf_get_cursor_image(sh->conn), NULL);
            if (cr) {
                free(s->cursor_cache);
                s->cursor_cache = cr;
                sh->cursor_dirty = false;
                show = true;
            }
        } else {
            xcb_query_pointer_reply_t *pr = x.query_pointer_reply(sh->conn, x.query_pointer(sh->conn, sh->root), NULL);
            if (pr && pr->same_screen) {
                s->cursor_cache->x = pr->root_x;
                s->cursor_cache->y = pr->root_y;
                first_child = pr->child;
                show = true;
            }
            free(pr);
        }
        if (show && s->cursor_cache) {
            int32_t cl = (int32_t)s->cursor_cache->x - s->cursor_cache->xhot - sh->ox;
            int32_t ct = (int32_t)s->cursor_cache->y - s->cursor_cache->yhot - sh->oy;
            bool overlaps = cl < (int32_t)cw && cl + (int32_t)s->cursor_cache->width > 0 &&
                            ct < (int32_t)ch && ct + (int32_t)s->cursor_cache->height > 0;
            if (overlaps) {
                bool vis = !sh->is_window ||
                           cursor_hits_target(sh->conn, sh->root, first_child ? first_child : sh->root,
                                              sh->target_window, s->cursor_cache->x, s->cursor_cache->y);
                int plen = x.xf_cursor_pixels_len(s->cursor_cache);
                uint64_t need = (uint64_t)s->cursor_cache->width * (uint64_t)s->cursor_cache->height;
                if (vis && need > 0 && plen >= 0 && (uint64_t)plen >= need &&
                    (uint64_t)s->cursor_cache->length >= need) {
                    draw_cur = s->cursor_cache;
                    draw_px = x.xf_cursor_pixels(s->cursor_cache);
                }
            }
        }
    }

    convert_and_letterbox(s, raw, stride, cw, ch, draw_cur, draw_px);
    free(gir);

    int64_t pts = now_ticks();
    pthread_mutex_lock(&s->mu);
    if (!s->closing && !s->paused && !s->health.offline &&
        s->cut_gen == snap_gen && s->epoch == snap_epoch) {
        unsigned idx = s->capacity, oldest = s->capacity;
        for (unsigned i = 0; i < s->capacity; ++i) {
            if (!s->slots[i].sample.token) { idx = i; break; }
            if (!s->slots[i].borrowed && (oldest == s->capacity || s->slots[i].sample.pts < s->slots[oldest].sample.pts))
                oldest = i;
        }
        if (idx == s->capacity && oldest < s->capacity) {
            blood_dmabuf_deactivate(s->slots[oldest].sample.token);
            s->slots[oldest] = (X11Slot){0};
            ++s->health.dropped;
            s->gap = true;
            idx = oldest;
        }
        if (idx < s->capacity && xserials[s->stream_idx] != UINT32_MAX) {
            if (!s->allocated) {
                if (!blood_dmabuf_alloc_bank(s->bank, s->capacity, sh->out_w, sh->out_h, BLOOD_DRM_AR24))
                    s->allocated = true;
            }
            if (s->allocated) {
                uint64_t token = ((uint64_t)s->bank << 48) | ((uint64_t)idx << 32) | ++xserials[s->stream_idx];
                if (!blood_dmabuf_activate(token)) {
                    size_t bytes = (size_t)sh->out_w * sh->out_h * 4;
                    if (!blood_dmabuf_write_plane(token, 0, s->bgra, bytes, sh->out_w * 4)) {
                        if (pts <= s->health.last) { pts = s->health.last + 1; s->gap = true; }
                        s->slots[idx].sample = (X11Sample){ token, s->epoch, pts, s->duration,
                                                            sh->out_w, sh->out_h, s->gap ? 1u : 0u };
                        s->slots[idx].borrowed = false;
                        s->health.last = pts;
                        ++s->health.captured;
                        s->gap = false;
                    } else {
                        blood_dmabuf_deactivate(token);
                        ++s->health.dropped;
                        s->gap = true;
                    }
                }
            }
        }
    }
    pthread_mutex_unlock(&s->mu);
    return true;
}

static void *x11_worker(void *arg) {
    X11Stream *s = (X11Stream *)arg;
    uint64_t period_ns = (uint64_t)s->fps_den * 1000000000ULL / (uint64_t)s->fps_num;
    if (period_ns < 4000000ULL) period_ns = 4000000ULL;
    struct timespec next_ts;
    clock_gettime(CLOCK_MONOTONIC, &next_ts);
    for (;;) {
        pthread_mutex_lock(&s->mu);
        bool stop = s->closing || s->health.offline;
        bool paused = s->paused;
        uint64_t snap_gen = s->cut_gen;
        uint64_t snap_epoch = s->epoch;
        pthread_mutex_unlock(&s->mu);
        if (stop) break;
        if (!paused) {
            if (x.connection_has_error(s->share->conn)) {
                pthread_mutex_lock(&s->mu);
                s->health.offline = 1;
                pthread_mutex_unlock(&s->mu);
                break;
            }
            capture_one(s, snap_gen, snap_epoch);
        }
        uint64_t nsec = (uint64_t)next_ts.tv_nsec + period_ns;
        next_ts.tv_sec += (time_t)(nsec / 1000000000ULL);
        next_ts.tv_nsec = (long)(nsec % 1000000000ULL);
        struct timespec now_ts;
        clock_gettime(CLOCK_MONOTONIC, &now_ts);
        if (now_ts.tv_sec > next_ts.tv_sec ||
            (now_ts.tv_sec == next_ts.tv_sec && now_ts.tv_nsec > next_ts.tv_nsec)) {
            next_ts = now_ts;
        } else {
            pthread_mutex_lock(&s->mu);
            while (!s->closing && !s->health.offline && !(paused && !s->paused)) {
                if (pthread_cond_clockwait(&s->cv, &s->mu, CLOCK_MONOTONIC, &next_ts) == ETIMEDOUT) break;
            }
            pthread_mutex_unlock(&s->mu);
        }
    }
    shm_release(s);
    free(s->cursor_cache);
    s->cursor_cache = NULL;
    return NULL;
}

static int32_t start_stream(X11Share *sh, uint32_t fps_num, uint32_t fps_den, uint16_t capacity,
                            uint64_t epoch, uint64_t *out_key) {
    if (!sh || !out_key || !fps_num || !fps_den || !capacity || capacity > SLOTS) {
        share_close(sh);
        return BAD;
    }
    X11Stream *s = calloc(1, sizeof(*s));
    if (!s) { share_close(sh); return FULL; }
    s->bgra = malloc((size_t)sh->out_w * sh->out_h * 4);
    if (!s->bgra) { free(s); share_close(sh); return FULL; }
    pthread_mutex_init(&s->mu, NULL);
    pthread_cond_init(&s->cv, NULL);
    s->share = sh;
    s->capacity = capacity;
    s->epoch = epoch;
    s->fps_num = fps_num;
    s->fps_den = fps_den;
    s->duration = ((int64_t)TICKS * fps_den + fps_num / 2) / fps_num;
    if (!s->duration) s->duration = 1;
    s->gap = true;
    if (x.has_shm) {
        xcb_shm_query_version_reply_t *vr = x.shm_query_version_reply(sh->conn, x.shm_query_version(sh->conn), NULL);
        s->shm_ok = vr != NULL;
        free(vr);
    }

    pthread_mutex_lock(&x11_lock);
    unsigned idx = 0;
    while (idx < STREAMS && (xstreams[idx] || xgens[idx] == UINT32_MAX || xserials[idx] == UINT32_MAX)) ++idx;
    if (idx == STREAMS) {
        pthread_mutex_unlock(&x11_lock);
        pthread_cond_destroy(&s->cv);
        pthread_mutex_destroy(&s->mu);
        free(s->bgra); free(s); share_close(sh);
        return FULL;
    }
    s->stream_idx = idx;
    s->bank = (uint16_t)(0xd600u + idx);
    if (pthread_create(&s->worker, NULL, x11_worker, s) != 0) {
        pthread_mutex_unlock(&x11_lock);
        pthread_cond_destroy(&s->cv);
        pthread_mutex_destroy(&s->mu);
        free(s->bgra); free(s); share_close(sh);
        return DISABLED;
    }
    s->running = true;
    xstreams[idx] = s;
    *out_key = ((uint64_t)++xgens[idx] << 32) | idx;
    pthread_mutex_unlock(&x11_lock);
    return 0;
}

int32_t iso_x11_open_handle(uint64_t handle, uint32_t fps_num, uint32_t fps_den, uint16_t capacity,
                            uint64_t epoch, uint64_t *out_key) {
    pthread_once(&x_once, load_x);
    if (!x.ok || !iso_x11_session()) { iso_x11_drop_handle(handle); return DISABLED; }
    X11Share *sh = take_handle(handle);
    if (!sh) return INVALID;
    return start_stream(sh, fps_num, fps_den, capacity, epoch, out_key);
}

/* Test-only direct open (used solely by the opt-in BLOOD_REQUIRE_X11_CAP test in
 * x11.blood). Production capture starts strictly from iso_x11_open_handle after
 * an interactive screen_pick choice. */
int32_t iso_x11_open_target(uint32_t is_window, uint32_t target_id, uint32_t cursor,
                            uint32_t fps_num, uint32_t fps_den, uint16_t capacity,
                            uint64_t epoch, uint64_t *out_key) {
    if (!iso_x11_session()) return DISABLED;
    pthread_once(&x_once, load_x);
    if (!x.ok) return DISABLED;
    int screen_num = 0;
    xcb_connection_t *c = x.connect(NULL, &screen_num);
    if (!c || x.connection_has_error(c)) { if (c) x.disconnect(c); return DISABLED; }
    xcb_screen_t *scr = screen_at(c, screen_num);
    if (!scr) { x.disconnect(c); return DISABLED; }
    X11Share *sh = NULL;
    if (is_window) {
        sh = share_open(c, scr, true, 0, (xcb_window_t)target_id, cursor != 0);
    } else {
        uint32_t mon_atom = 0;
        if (target_id == 0 || (target_id & 0x80000000u) != 0) {
            Candidate cands[32];
            size_t n = list_candidates(c, scr, false, cands, 32);
            if ((target_id & 0x80000000u) != 0) {
                size_t idx = (size_t)(target_id & 0x7fffffffu);
                if (idx >= n) { x.disconnect(c); return INVALID; }
                mon_atom = cands[idx].monitor_atom;
            } else if (n > 0) {
                mon_atom = cands[0].monitor_atom;
                for (size_t i = 0; i < n; ++i) if (cands[i].primary) { mon_atom = cands[i].monitor_atom; break; }
            }
        } else {
            mon_atom = target_id;
        }
        sh = share_open(c, scr, false, mon_atom, 0, cursor != 0);
    }
    if (!sh) return INVALID;
    return start_stream(sh, fps_num, fps_den, capacity, epoch, out_key);
}

static X11Stream *acquire_stream(uint64_t key) {
    uint32_t i = (uint32_t)key;
    pthread_mutex_lock(&x11_lock);
    X11Stream *s = i < STREAMS && xgens[i] == (uint32_t)(key >> 32) ? xstreams[i] : NULL;
    if (s) {
        pthread_mutex_lock(&s->mu);
        if (s->closing) { pthread_mutex_unlock(&s->mu); s = NULL; }
    }
    pthread_mutex_unlock(&x11_lock);
    return s;
}

int32_t iso_x11_poll(uint64_t key, X11Sample *out) {
    X11Stream *s = acquire_stream(key);
    if (!s || !out) { if (s) pthread_mutex_unlock(&s->mu); return INVALID; }
    int rc = 0;
    if (s->health.offline && !s->notified) { s->notified = true; rc = 2; }
    else if (!s->paused && !s->health.offline) {
        X11Slot *best = NULL;
        for (unsigned i = 0; i < s->capacity; ++i) {
            /* FIFO: deliver oldest queued frame first so callers draining multiple
             * frames keep the newest one with monotonic PTS. */
            if (s->slots[i].sample.token && !s->slots[i].borrowed &&
                (!best || s->slots[i].sample.pts < best->sample.pts)) best = &s->slots[i];
        }
        if (best) { *out = best->sample; best->borrowed = true; rc = 1; }
    }
    pthread_mutex_unlock(&s->mu);
    return rc;
}

int32_t iso_x11_release(uint64_t key, uint64_t token) {
    X11Stream *s = acquire_stream(key);
    if (!s) return INVALID;
    unsigned i = (uint16_t)(token >> 32);
    int rc = BAD;
    if (i < s->capacity && s->slots[i].borrowed && s->slots[i].sample.token == token) {
        blood_dmabuf_deactivate(token);
        s->slots[i] = (X11Slot){0};
        rc = 0;
    }
    pthread_mutex_unlock(&s->mu);
    return rc;
}

int32_t iso_x11_health(uint64_t key, X11Health *out) {
    X11Stream *s = acquire_stream(key);
    if (!s || !out) { if (s) pthread_mutex_unlock(&s->mu); return INVALID; }
    *out = s->health;
    if (out->last && !s->paused) {
        int64_t ms = (now_ticks() - out->last) / (TICKS / 1000);
        out->stale = ms > UINT32_MAX ? UINT32_MAX : ms > 0 ? (uint32_t)ms : 0;
    }
    pthread_mutex_unlock(&s->mu);
    return 0;
}

static void discard_unborrowed(X11Stream *s) {
    for (unsigned i = 0; i < s->capacity; ++i) {
        if (s->slots[i].sample.token && !s->slots[i].borrowed) {
            blood_dmabuf_deactivate(s->slots[i].sample.token);
            s->slots[i] = (X11Slot){0};
            ++s->health.dropped;
        }
    }
    s->gap = true;
}

int32_t iso_x11_set_epoch(uint64_t key, uint64_t epoch) {
    X11Stream *s = acquire_stream(key);
    if (!s) return INVALID;
    if (s->epoch != epoch) { discard_unborrowed(s); s->epoch = epoch; ++s->cut_gen; }
    pthread_mutex_unlock(&s->mu);
    return 0;
}

int32_t iso_x11_set_paused(uint64_t key, uint32_t paused) {
    X11Stream *s = acquire_stream(key);
    if (!s) return INVALID;
    if (s->paused != (paused != 0)) {
        discard_unborrowed(s);
        s->paused = paused != 0;
        ++s->cut_gen;
        pthread_cond_signal(&s->cv);
    }
    pthread_mutex_unlock(&s->mu);
    return 0;
}

void iso_x11_close(uint64_t key) {
    uint32_t i = (uint32_t)key;
    pthread_mutex_lock(&x11_lock);
    X11Stream *s = (i < STREAMS && xgens[i] == (uint32_t)(key >> 32)) ? xstreams[i] : NULL;
    if (s) {
        pthread_mutex_lock(&s->mu);
        if (s->closing) {
            pthread_mutex_unlock(&s->mu);
            s = NULL;
        } else {
            s->closing = true;
            pthread_cond_signal(&s->cv);
            pthread_mutex_unlock(&s->mu);
        }
    }
    pthread_mutex_unlock(&x11_lock);
    if (!s) return;
    if (s->running) pthread_join(s->worker, NULL);
    for (unsigned k = 0; k < s->capacity; ++k) {
        if (s->slots[k].sample.token) blood_dmabuf_deactivate(s->slots[k].sample.token);
    }
    if (s->allocated) blood_dmabuf_free_bank(s->bank);
    /* Release the slot only after joining the worker and freeing its bank so a
     * concurrent start_stream cannot race on xserials[i] or bank 0xd600 + i. */
    pthread_mutex_lock(&x11_lock);
    if (xstreams[i] == s) xstreams[i] = NULL;
    pthread_mutex_unlock(&x11_lock);
    share_close(s->share);
    free(s->bgra);
    pthread_cond_destroy(&s->cv);
    pthread_mutex_destroy(&s->mu);
    free(s);
}
