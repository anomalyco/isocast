#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/stat.h>
#include <unistd.h>

// Linux system tray icon for isocast-ui using the public StatusNotifierItem
// (org.kde.StatusNotifierItem / org.kde.StatusNotifierWatcher) and DBusMenu
// (com.canonical.dbusmenu) specifications. Loads libdbus-1.so.3 lazily via
// dlopen (zero compile-time header dependency, zero new DT_NEEDED entries).
//
// - Zero idle polling: waits in poll([dbus_fd, wake_fd], -1).
// - Silent no-op when no session bus, libdbus, or tray host exists.
// - Re-registers automatically when org.kde.StatusNotifierWatcher restarts.
// - Avoids scanf/strtol families so no GLIBC_2.38 symbols are imported.

extern bool ish_linux_tray_say(const char *text);

enum {
    TRAY_IDLE = 0,
    TRAY_RECORDING = 1,
    TRAY_PAUSED = 2,
    TRAY_LIVE = 3,
    TRAY_STATE_COUNT = 4,
};

enum {
    TRAY_MAX_ITEMS = 96,
    TRAY_LABEL_MAX = 256,
    TRAY_ACTION_MAX = 48,
    TRAY_TIP_MAX = 192,
    TRAY_SPEC_MAX = 32768,
    TRAY_GROUP_CAP = 256,
    TRAY_EVENT_CAP = 64,
    TRAY_PROP_CAP = 32,
};

// --- libdbus-1 ABI (matches isocastd-linux/native/portal.c) ---

typedef uint32_t dbus_bool_t;
typedef struct DBusConnection DBusConnection;
typedef struct DBusMessage DBusMessage;

typedef struct {
    const char *name;
    const char *message;
    unsigned int dummy1 : 1;
    unsigned int dummy2 : 1;
    unsigned int dummy3 : 1;
    unsigned int dummy4 : 1;
    unsigned int dummy5 : 1;
    void *padding1;
} DBusError;

typedef struct {
    void *dummy1;
    void *dummy2;
    uint32_t dummy3;
    int dummy4;
    int dummy5;
    int dummy6;
    int dummy7;
    int dummy8;
    int dummy9;
    int dummy10;
    int dummy11;
    int pad1;
    void *pad2;
    void *pad3;
} DBusMessageIter;

enum {
    DBUS_BUS_SESSION = 0,
    DBUS_NAME_FLAG_DO_NOT_QUEUE = 0x4,
    DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER = 1,
    DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER = 4,
    DBUS_MESSAGE_TYPE_METHOD_CALL = 1,
    DBUS_MESSAGE_TYPE_METHOD_RETURN = 2,
    DBUS_MESSAGE_TYPE_ERROR = 3,
    DBUS_MESSAGE_TYPE_SIGNAL = 4,
    DBUS_TYPE_INVALID = 0,
    DBUS_TYPE_BYTE = 'y',
    DBUS_TYPE_BOOLEAN = 'b',
    DBUS_TYPE_INT32 = 'i',
    DBUS_TYPE_UINT32 = 'u',
    DBUS_TYPE_STRING = 's',
    DBUS_TYPE_OBJECT_PATH = 'o',
    DBUS_TYPE_ARRAY = 'a',
    DBUS_TYPE_VARIANT = 'v',
    DBUS_TYPE_STRUCT = 'r',
    DBUS_TYPE_DICT_ENTRY = 'e',
};

static struct {
    void *lib;
    bool ok;
    dbus_bool_t (*threads_init_default)(void);
    void (*error_init)(DBusError *);
    void (*error_free)(DBusError *);
    DBusConnection *(*bus_get_private)(int, DBusError *);
    void (*connection_set_exit_on_disconnect)(DBusConnection *, dbus_bool_t);
    void (*connection_close)(DBusConnection *);
    void (*connection_unref)(DBusConnection *);
    dbus_bool_t (*connection_get_is_connected)(DBusConnection *);
    dbus_bool_t (*connection_get_unix_fd)(DBusConnection *, int *);
    dbus_bool_t (*connection_has_messages_to_send)(DBusConnection *);
    int (*bus_request_name)(DBusConnection *, const char *, unsigned int, DBusError *);
    DBusMessage *(*message_new_method_call)(const char *, const char *, const char *, const char *);
    DBusMessage *(*message_new_method_return)(DBusMessage *);
    DBusMessage *(*message_new_error)(DBusMessage *, const char *, const char *);
    DBusMessage *(*message_new_signal)(const char *, const char *, const char *);
    void (*message_unref)(DBusMessage *);
    dbus_bool_t (*connection_send)(DBusConnection *, DBusMessage *, uint32_t *);
    void (*message_set_no_reply)(DBusMessage *, dbus_bool_t);
    dbus_bool_t (*message_get_no_reply)(DBusMessage *);
    const char *(*message_get_sender)(DBusMessage *);
    const char *(*message_get_path)(DBusMessage *);
    const char *(*message_get_interface)(DBusMessage *);
    const char *(*message_get_member)(DBusMessage *);
    uint32_t (*message_get_reply_serial)(DBusMessage *);
    int (*message_get_type)(DBusMessage *);
    dbus_bool_t (*validate_utf8)(const char *, DBusError *);
    dbus_bool_t (*connection_read_write)(DBusConnection *, int);
    DBusMessage *(*connection_pop_message)(DBusConnection *);
    dbus_bool_t (*message_is_signal)(DBusMessage *, const char *, const char *);
    dbus_bool_t (*message_iter_init)(DBusMessage *, DBusMessageIter *);
    void (*message_iter_init_append)(DBusMessage *, DBusMessageIter *);
    dbus_bool_t (*message_iter_open_container)(DBusMessageIter *, int, const char *, DBusMessageIter *);
    dbus_bool_t (*message_iter_close_container)(DBusMessageIter *, DBusMessageIter *);
    dbus_bool_t (*message_iter_append_basic)(DBusMessageIter *, int, const void *);
    dbus_bool_t (*message_iter_append_fixed_array)(DBusMessageIter *, int, const void *, int);
    dbus_bool_t (*message_iter_next)(DBusMessageIter *);
    int (*message_iter_get_arg_type)(DBusMessageIter *);
    void (*message_iter_get_basic)(DBusMessageIter *, void *);
    void (*message_iter_recurse)(DBusMessageIter *, DBusMessageIter *);
} db;

static pthread_once_t g_db_once = PTHREAD_ONCE_INIT;

static void load_dbus(void) {
    db.lib = dlopen("libdbus-1.so.3", RTLD_NOW | RTLD_LOCAL);
    if (!db.lib) return;
#define SYM(field, name) do { \
    if (!(db.field = dlsym(db.lib, name))) { dlclose(db.lib); db.lib = NULL; return; } \
} while (0)
    SYM(threads_init_default, "dbus_threads_init_default");
    SYM(error_init, "dbus_error_init");
    SYM(error_free, "dbus_error_free");
    SYM(bus_get_private, "dbus_bus_get_private");
    SYM(connection_set_exit_on_disconnect, "dbus_connection_set_exit_on_disconnect");
    SYM(connection_close, "dbus_connection_close");
    SYM(connection_unref, "dbus_connection_unref");
    SYM(connection_get_is_connected, "dbus_connection_get_is_connected");
    SYM(connection_get_unix_fd, "dbus_connection_get_unix_fd");
    SYM(connection_has_messages_to_send, "dbus_connection_has_messages_to_send");
    SYM(bus_request_name, "dbus_bus_request_name");
    SYM(message_new_method_call, "dbus_message_new_method_call");
    SYM(message_new_method_return, "dbus_message_new_method_return");
    SYM(message_new_error, "dbus_message_new_error");
    SYM(message_new_signal, "dbus_message_new_signal");
    SYM(message_unref, "dbus_message_unref");
    SYM(connection_send, "dbus_connection_send");
    SYM(message_set_no_reply, "dbus_message_set_no_reply");
    SYM(message_get_no_reply, "dbus_message_get_no_reply");
    SYM(message_get_sender, "dbus_message_get_sender");
    SYM(message_get_path, "dbus_message_get_path");
    SYM(message_get_interface, "dbus_message_get_interface");
    SYM(message_get_member, "dbus_message_get_member");
    SYM(message_get_reply_serial, "dbus_message_get_reply_serial");
    SYM(message_get_type, "dbus_message_get_type");
    SYM(validate_utf8, "dbus_validate_utf8");
    SYM(connection_read_write, "dbus_connection_read_write");
    SYM(connection_pop_message, "dbus_connection_pop_message");
    SYM(message_is_signal, "dbus_message_is_signal");
    SYM(message_iter_init, "dbus_message_iter_init");
    SYM(message_iter_init_append, "dbus_message_iter_init_append");
    SYM(message_iter_open_container, "dbus_message_iter_open_container");
    SYM(message_iter_close_container, "dbus_message_iter_close_container");
    SYM(message_iter_append_basic, "dbus_message_iter_append_basic");
    SYM(message_iter_append_fixed_array, "dbus_message_iter_append_fixed_array");
    SYM(message_iter_next, "dbus_message_iter_next");
    SYM(message_iter_get_arg_type, "dbus_message_iter_get_arg_type");
    SYM(message_iter_get_basic, "dbus_message_iter_get_basic");
    SYM(message_iter_recurse, "dbus_message_iter_recurse");
#undef SYM
    if (!db.threads_init_default()) {
        dlclose(db.lib);
        db.lib = NULL;
        return;
    }
    db.ok = true;
}

static const char DBUS_NAME[] = "org.freedesktop.DBus";
static const char DBUS_PATH[] = "/org/freedesktop/DBus";
static const char PROPS_IFACE[] = "org.freedesktop.DBus.Properties";
static const char INTRO_IFACE[] = "org.freedesktop.DBus.Introspectable";
static const char PEER_IFACE[] = "org.freedesktop.DBus.Peer";
static const char WATCHER_NAME[] = "org.kde.StatusNotifierWatcher";
static const char WATCHER_PATH[] = "/StatusNotifierWatcher";
static const char SNI_IFACE[] = "org.kde.StatusNotifierItem";
static const char SNI_PATH[] = "/StatusNotifierItem";
static const char MENU_IFACE[] = "com.canonical.dbusmenu";
static const char MENU_PATH[] = "/MenuBar";

static const char ERR_UNKNOWN_METHOD[] = "org.freedesktop.DBus.Error.UnknownMethod";
static const char ERR_UNKNOWN_OBJECT[] = "org.freedesktop.DBus.Error.UnknownObject";
static const char ERR_UNKNOWN_IFACE[] = "org.freedesktop.DBus.Error.UnknownInterface";
static const char ERR_UNKNOWN_PROP[] = "org.freedesktop.DBus.Error.UnknownProperty";
static const char ERR_READ_ONLY[] = "org.freedesktop.DBus.Error.PropertyReadOnly";
static const char ERR_INVALID_ARGS[] = "org.freedesktop.DBus.Error.InvalidArgs";

static const char SNI_INTROSPECT_XML[] =
    "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" "
    "\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n"
    "<node name=\"/StatusNotifierItem\">\n"
    "  <interface name=\"org.kde.StatusNotifierItem\">\n"
    "    <property name=\"Category\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"Id\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"Title\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"Status\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"WindowId\" type=\"i\" access=\"read\"/>\n"
    "    <property name=\"IconName\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"IconPixmap\" type=\"a(iiay)\" access=\"read\"/>\n"
    "    <property name=\"OverlayIconName\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"OverlayIconPixmap\" type=\"a(iiay)\" access=\"read\"/>\n"
    "    <property name=\"AttentionIconName\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"AttentionIconPixmap\" type=\"a(iiay)\" access=\"read\"/>\n"
    "    <property name=\"AttentionMovieName\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"ToolTip\" type=\"(sa(iiay)ss)\" access=\"read\"/>\n"
    "    <property name=\"ItemIsMenu\" type=\"b\" access=\"read\"/>\n"
    "    <property name=\"Menu\" type=\"o\" access=\"read\"/>\n"
    "    <property name=\"IconThemePath\" type=\"s\" access=\"read\"/>\n"
    "    <method name=\"ContextMenu\"><arg name=\"x\" type=\"i\" direction=\"in\"/><arg name=\"y\" type=\"i\" direction=\"in\"/></method>\n"
    "    <method name=\"Activate\"><arg name=\"x\" type=\"i\" direction=\"in\"/><arg name=\"y\" type=\"i\" direction=\"in\"/></method>\n"
    "    <method name=\"SecondaryActivate\"><arg name=\"x\" type=\"i\" direction=\"in\"/><arg name=\"y\" type=\"i\" direction=\"in\"/></method>\n"
    "    <method name=\"Scroll\"><arg name=\"delta\" type=\"i\" direction=\"in\"/><arg name=\"orientation\" type=\"s\" direction=\"in\"/></method>\n"
    "    <method name=\"ProvideXdgActivationToken\"><arg name=\"token\" type=\"s\" direction=\"in\"/></method>\n"
    "    <signal name=\"NewTitle\"/>\n"
    "    <signal name=\"NewIcon\"/>\n"
    "    <signal name=\"NewToolTip\"/>\n"
    "    <signal name=\"NewStatus\"><arg name=\"status\" type=\"s\"/></signal>\n"
    "  </interface>\n"
    "  <interface name=\"org.freedesktop.DBus.Properties\">\n"
    "    <method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>\n"
    "    <method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>\n"
    "    <method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method>\n"
    "  </interface>\n"
    "  <interface name=\"org.freedesktop.DBus.Introspectable\">\n"
    "    <method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>\n"
    "  </interface>\n"
    "</node>\n";

static const char MENU_INTROSPECT_XML[] =
    "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" "
    "\"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n"
    "<node name=\"/MenuBar\">\n"
    "  <interface name=\"com.canonical.dbusmenu\">\n"
    "    <property name=\"Version\" type=\"u\" access=\"read\"/>\n"
    "    <property name=\"TextDirection\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"Status\" type=\"s\" access=\"read\"/>\n"
    "    <property name=\"IconThemePath\" type=\"as\" access=\"read\"/>\n"
    "    <method name=\"GetLayout\">\n"
    "      <arg name=\"parentId\" type=\"i\" direction=\"in\"/>\n"
    "      <arg name=\"recursionDepth\" type=\"i\" direction=\"in\"/>\n"
    "      <arg name=\"propertyNames\" type=\"as\" direction=\"in\"/>\n"
    "      <arg name=\"revision\" type=\"u\" direction=\"out\"/>\n"
    "      <arg name=\"layout\" type=\"(ia{sv}av)\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <method name=\"GetGroupProperties\">\n"
    "      <arg name=\"ids\" type=\"ai\" direction=\"in\"/>\n"
    "      <arg name=\"propertyNames\" type=\"as\" direction=\"in\"/>\n"
    "      <arg name=\"properties\" type=\"a(ia{sv})\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <method name=\"GetProperty\">\n"
    "      <arg name=\"id\" type=\"i\" direction=\"in\"/>\n"
    "      <arg name=\"name\" type=\"s\" direction=\"in\"/>\n"
    "      <arg name=\"value\" type=\"v\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <method name=\"Event\">\n"
    "      <arg name=\"id\" type=\"i\" direction=\"in\"/>\n"
    "      <arg name=\"eventId\" type=\"s\" direction=\"in\"/>\n"
    "      <arg name=\"data\" type=\"v\" direction=\"in\"/>\n"
    "      <arg name=\"timestamp\" type=\"u\" direction=\"in\"/>\n"
    "    </method>\n"
    "    <method name=\"EventGroup\">\n"
    "      <arg name=\"events\" type=\"a(isvu)\" direction=\"in\"/>\n"
    "      <arg name=\"idErrors\" type=\"ai\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <method name=\"AboutToShow\">\n"
    "      <arg name=\"id\" type=\"i\" direction=\"in\"/>\n"
    "      <arg name=\"needUpdate\" type=\"b\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <method name=\"AboutToShowGroup\">\n"
    "      <arg name=\"ids\" type=\"ai\" direction=\"in\"/>\n"
    "      <arg name=\"updatesNeeded\" type=\"ai\" direction=\"out\"/>\n"
    "      <arg name=\"idErrors\" type=\"ai\" direction=\"out\"/>\n"
    "    </method>\n"
    "    <signal name=\"ItemsPropertiesUpdated\"><arg name=\"updatedProps\" type=\"a(ia{sv})\"/><arg name=\"removedProps\" type=\"a(ias)\"/></signal>\n"
    "    <signal name=\"LayoutUpdated\"><arg name=\"revision\" type=\"u\"/><arg name=\"parent\" type=\"i\"/></signal>\n"
    "  </interface>\n"
    "  <interface name=\"org.freedesktop.DBus.Properties\">\n"
    "    <method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method>\n"
    "    <method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method>\n"
    "    <method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method>\n"
    "  </interface>\n"
    "  <interface name=\"org.freedesktop.DBus.Introspectable\">\n"
    "    <method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method>\n"
    "  </interface>\n"
    "</node>\n";

// --- Icon rasterizer (based on assets/Isocast.icon, flat, 4x4 supersampled) ---
//
// Original mark in 1024x1024 SVG coordinates:
//   dot.svg:        circle cx=400 cy=512 r=200 (#B4683F)
//   bars-inner.svg: two horizontal capsules (x=332..788, r=32, cy=458 & 566)
//                   clipped inside the circle (#EEEAE2)
//   bars-outer.svg: same two capsules outside the circle (#3E8E7E)
//
// Output format: SNI ARGB32 in network byte order ([A, R, G, B], straight alpha).

static const uint32_t ICON_SIZES[3] = { 16u, 24u, 48u };
enum { ICON_SIZE_COUNT = 3 };
static uint8_t g_icon_16[TRAY_STATE_COUNT][16 * 16 * 4];
static uint8_t g_icon_24[TRAY_STATE_COUNT][24 * 24 * 4];
static uint8_t g_icon_48[TRAY_STATE_COUNT][48 * 48 * 4];
static pthread_once_t g_icons_once = PTHREAD_ONCE_INIT;

static float sd_round_box(float px, float py, float hx, float hy, float r) {
    float qx = fabsf(px) - (hx - r);
    float qy = fabsf(py) - (hy - r);
    float ox = qx > 0.0f ? qx : 0.0f;
    float oy = qy > 0.0f ? qy : 0.0f;
    float in = (qx > qy ? qx : qy);
    if (in > 0.0f) in = 0.0f;
    return sqrtf(ox * ox + oy * oy) + in - r;
}

static bool in_h_capsule(float x, float y, float x0, float x1, float cy, float r) {
    float cx = x < x0 ? x0 : (x > x1 ? x1 : x);
    float dx = x - cx;
    float dy = y - cy;
    return dx * dx + dy * dy <= r * r;
}

static bool in_circle(float x, float y, float cx, float cy, float r) {
    float dx = x - cx;
    float dy = y - cy;
    return dx * dx + dy * dy <= r * r;
}

// Samples one normalized point (x, y) in [0, 1]^2; returns 0xAARRGGBB.
static uint32_t sample_icon(uint32_t state, float x, float y, bool small_px) {
    const float tile_h = 0.455f;
    const float tile_r = 0.20f;
    const float border = small_px ? 0.055f : 0.035f;
    float dt = sd_round_box(x - 0.5f, y - 0.5f, tile_h, tile_h, tile_r);

    // State palette (flat, from assets/Isocast.icon and theme.blood).
    uint32_t bg = 0xff22262au;
    uint32_t edge = 0xff3a4047u;
    uint32_t dot_col = 0xffb4683fu;
    uint32_t bar_in = 0xffeeeae2u;
    uint32_t bar_out = 0xff3e8e7eu;

    if (state == TRAY_RECORDING) {
        dot_col = 0xffef4444u;
        bar_in = 0xfff4f4f5u;
        edge = 0xff5a2828u;
    } else if (state == TRAY_PAUSED) {
        dot_col = 0xffeab308u;
        bar_in = 0xff181b1eu;
        edge = 0xff594918u;
    } else if (state == TRAY_LIVE) {
        // Inverted on-air red tally tile so Live is unmistakable from Recording.
        bg = 0xffdc2626u;
        edge = 0xfff87171u;
        dot_col = 0xfff4f4f5u;
        bar_in = 0xffdc2626u;
        bar_out = 0xffeeeae2u;
    }

    uint32_t col = 0x00000000u;
    if (dt <= 0.0f) {
        col = (dt > -border) ? edge : bg;

        // Isocast mark scaled to fit cleanly inside the tile.
        const float s = 0.76f / 620.0f;
        const float mx = 0.50f;
        const float my = (state == TRAY_RECORDING || state == TRAY_PAUSED) ? 0.45f : 0.50f;
        const float dcx = mx + (400.0f - 510.0f) * s;
        const float dcy = my;
        const float dr = 200.0f * s;
        const float bx0 = mx + (332.0f - 510.0f) * s;
        const float bx1 = mx + (788.0f - 510.0f) * s;
        const float br = small_px ? 0.044f : (32.0f * s);
        const float by_off = small_px ? 0.076f : (54.0f * s);

        bool in_dot = in_circle(x, y, dcx, dcy, dr);
        bool in_bar = in_h_capsule(x, y, bx0, bx1, my - by_off, br) ||
                      in_h_capsule(x, y, bx0, bx1, my + by_off, br);
        if (in_dot) col = dot_col;
        if (in_bar) col = in_dot ? bar_in : bar_out;
    }

    // Distinct bottom-right corner badge (shape + color) for Recording and Paused.
    if (state == TRAY_RECORDING || state == TRAY_PAUSED) {
        const float bcx = 0.74f, bcy = 0.74f;
        const float ring_r = 0.255f;
        const float badge_r = 0.195f;
        if (in_circle(x, y, bcx, bcy, ring_r)) {
            col = 0xff16181bu;
            if (in_circle(x, y, bcx, bcy, badge_r)) {
                if (state == TRAY_RECORDING) {
                    col = 0xffef4444u;
                } else {
                    col = 0xffeab308u;
                    // Two crisp vertical pause bars inside the amber badge.
                    float lx = fabsf(x - bcx);
                    float ly = fabsf(y - bcy);
                    if (lx >= 0.030f && lx <= 0.095f && ly <= 0.098f) {
                        col = 0xff16181bu;
                    }
                }
            }
        }
    }
    return col;
}

// Renders `state` (0..3) at `size` x `size` into `argb_out` (size*size*4 bytes,
// network-byte-order straight ARGB32). Non-static so the C harness can export PNGs.
void ish_linux_tray_render_icon(uint32_t state, uint32_t size, uint8_t *argb_out) {
    if (!argb_out || size == 0 || size > 256u) return;
    if (state >= TRAY_STATE_COUNT) state = TRAY_IDLE;
    const int ss = 4;
    const float inv = 1.0f / (float)(size * (uint32_t)ss);
    const bool small_px = size <= 18u;
    for (uint32_t py = 0; py < size; ++py) {
        for (uint32_t px = 0; px < size; ++px) {
            uint32_t sa = 0, sr = 0, sg = 0, sb = 0;
            for (int sy = 0; sy < ss; ++sy) {
                float y = ((float)(py * (uint32_t)ss + (uint32_t)sy) + 0.5f) * inv;
                for (int sx = 0; sx < ss; ++sx) {
                    float x = ((float)(px * (uint32_t)ss + (uint32_t)sx) + 0.5f) * inv;
                    uint32_t c = sample_icon(state, x, y, small_px);
                    uint32_t a = (c >> 24) & 0xffu;
                    if (a > 0u) {
                        sa += a;
                        sr += ((c >> 16) & 0xffu) * a;
                        sg += ((c >> 8) & 0xffu) * a;
                        sb += (c & 0xffu) * a;
                    }
                }
            }
            uint8_t *dst = argb_out + ((size_t)py * size + px) * 4u;
            uint32_t n = (uint32_t)(ss * ss);
            uint32_t a_out = (sa + n / 2u) / n;
            if (a_out == 0u || sa == 0u) {
                dst[0] = dst[1] = dst[2] = dst[3] = 0u;
            } else {
                dst[0] = (uint8_t)a_out;
                dst[1] = (uint8_t)((sr + sa / 2u) / sa);
                dst[2] = (uint8_t)((sg + sa / 2u) / sa);
                dst[3] = (uint8_t)((sb + sa / 2u) / sa);
            }
        }
    }
}

static void init_icons(void) {
    for (uint32_t st = 0; st < TRAY_STATE_COUNT; ++st) {
        ish_linux_tray_render_icon(st, 16u, g_icon_16[st]);
        ish_linux_tray_render_icon(st, 24u, g_icon_24[st]);
        ish_linux_tray_render_icon(st, 48u, g_icon_48[st]);
    }
}

static const uint8_t *icon_bytes(uint32_t state, uint32_t idx) {
    if (state >= TRAY_STATE_COUNT) state = TRAY_IDLE;
    if (idx == 0u) return g_icon_16[state];
    if (idx == 1u) return g_icon_24[state];
    return g_icon_48[state];
}

// --- Shared tray snapshot (UI thread -> worker thread) ---

typedef struct {
    int32_t id;
    int32_t parent;
    char kind; // 'n' normal, 's' separator, 'm' submenu, 'r' radio
    bool enabled;
    int32_t toggle; // 0 or 1 for 'r'
    char action[TRAY_ACTION_MAX];
    char label[TRAY_LABEL_MAX];
} TrayItem;

typedef struct {
    uint32_t state;
    uint32_t revision;
    char tooltip[TRAY_TIP_MAX];
    size_t n_items;
    TrayItem items[TRAY_MAX_ITEMS];
} TraySnap;

static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static bool g_desk_open = false;
static bool g_started_once = false;
static bool g_running = false;
static bool g_joinable = false;
static pthread_t g_thread;
static atomic_bool g_stop = false;
static int g_wake_fd = -1;
static bool g_has_host = false;
static bool g_dirty_icon = false;
static bool g_dirty_tip = false;
static bool g_dirty_menu = false;
static TraySnap g_snap = { .state = TRAY_IDLE, .revision = 1u, .tooltip = "Isocast - Idle" };

static void signal_wake(int fd) {
    if (fd < 0) return;
    uint64_t one = 1u;
    ssize_t wr;
    do { wr = write(fd, &one, sizeof one); } while (wr < 0 && errno == EINTR);
}

static void drain_wake(int fd) {
    if (fd < 0) return;
    uint64_t v = 0;
    for (;;) {
        ssize_t rd = read(fd, &v, sizeof v);
        if (rd > 0) continue;
        if (rd < 0 && errno == EINTR) continue;
        break;
    }
}

static bool parse_u32_ascii(const char *s, size_t n, uint32_t *out) {
    if (n == 0) return false;
    uint32_t v = 0;
    for (size_t i = 0; i < n; ++i) {
        if (s[i] < '0' || s[i] > '9') return false;
        uint32_t d = (uint32_t)(s[i] - '0');
        if (v > (UINT32_MAX - d) / 10u) return false;
        v = v * 10u + d;
    }
    *out = v;
    return true;
}

// Copies up to cap-1 bytes of UTF-8 without splitting a multi-byte sequence,
// replacing ASCII control bytes with spaces.
static void copy_utf8_clean(char *dst, size_t cap, const char *src, size_t n) {
    if (cap == 0) return;
    size_t j = 0;
    size_t i = 0;
    while (i < n && j + 1u < cap) {
        uint8_t b = (uint8_t)src[i];
        if (b < 0x20u || b == 0x7fu) {
            dst[j++] = ' ';
            i++;
            continue;
        }
        size_t clen = 1u;
        if ((b & 0x80u) == 0u) clen = 1u;
        else if ((b & 0xe0u) == 0xc0u) clen = 2u;
        else if ((b & 0xf0u) == 0xe0u) clen = 3u;
        else if ((b & 0xf8u) == 0xf0u) clen = 4u;
        else { i++; continue; }
        if (i + clen > n || j + clen >= cap) break;
        bool ok = true;
        for (size_t k = 1; k < clen; ++k) {
            if (((uint8_t)src[i + k] & 0xc0u) != 0x80u) { ok = false; break; }
        }
        if (!ok) { i++; continue; }
        memcpy(dst + j, src + i, clen);
        j += clen;
        i += clen;
    }
    dst[j] = '\0';
}

static bool valid_action(const char *s, size_t n) {
    if (n == 0 || n >= TRAY_ACTION_MAX) return false;
    for (size_t i = 0; i < n; ++i) {
        char c = s[i];
        bool ok = (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == ':' || c == '-' || c == '_';
        if (!ok) return false;
    }
    return true;
}

static size_t split_tabs(const char *line, size_t len, const char **ptrs, size_t *lens, size_t max_f) {
    size_t nf = 0;
    size_t start = 0;
    for (size_t i = 0; i <= len && nf < max_f; ++i) {
        if (i == len || line[i] == '\t') {
            ptrs[nf] = line + start;
            lens[nf] = i - start;
            nf++;
            start = i + 1u;
        }
    }
    return nf;
}

static bool parse_spec(const uint8_t *data, size_t len, TraySnap *out) {
    memset(out, 0, sizeof *out);
    snprintf(out->tooltip, sizeof out->tooltip, "Isocast");
    bool saw_head = false;
    size_t start = 0;
    for (size_t i = 0; i <= len; ++i) {
        if (i != len && data[i] != '\n') continue;
        size_t llen = i - start;
        const char *line = (const char *)(data + start);
        start = i + 1u;
        if (llen == 0) continue;
        const char *f[8];
        size_t fl[8];
        size_t nf = split_tabs(line, llen, f, fl, 8);
        if (nf >= 3 && fl[0] == 1u && f[0][0] == 'S') {
            uint32_t st = 0;
            if (!parse_u32_ascii(f[1], fl[1], &st) || st >= TRAY_STATE_COUNT) return false;
            out->state = st;
            copy_utf8_clean(out->tooltip, sizeof out->tooltip, f[2], fl[2]);
            saw_head = true;
        } else if (nf == 8 && fl[0] == 1u && f[0][0] == 'I') {
            if (out->n_items >= TRAY_MAX_ITEMS) continue;
            uint32_t id = 0, parent = 0, en = 0, tog = 0;
            if (!parse_u32_ascii(f[1], fl[1], &id) || id == 0u || id > (uint32_t)INT32_MAX) continue;
            if (!parse_u32_ascii(f[2], fl[2], &parent) || parent > (uint32_t)INT32_MAX) continue;
            if (fl[3] != 1u) continue;
            char kind = f[3][0];
            if (kind != 'n' && kind != 's' && kind != 'm' && kind != 'r') continue;
            if (!parse_u32_ascii(f[4], fl[4], &en) || en > 1u) continue;
            if (!parse_u32_ascii(f[5], fl[5], &tog) || tog > 1u) continue;
            if (!valid_action(f[6], fl[6])) continue;
            TrayItem *it = &out->items[out->n_items++];
            it->id = (int32_t)id;
            it->parent = (int32_t)parent;
            it->kind = kind;
            it->enabled = (en == 1u);
            it->toggle = (int32_t)tog;
            memcpy(it->action, f[6], fl[6]);
            it->action[fl[6]] = '\0';
            copy_utf8_clean(it->label, sizeof it->label, f[7], fl[7]);
        }
    }
    return saw_head;
}

static bool menu_equal(const TraySnap *a, const TraySnap *b) {
    if (a->n_items != b->n_items) return false;
    for (size_t i = 0; i < a->n_items; ++i) {
        const TrayItem *x = &a->items[i], *y = &b->items[i];
        if (x->id != y->id || x->parent != y->parent || x->kind != y->kind ||
            x->enabled != y->enabled || x->toggle != y->toggle ||
            strcmp(x->action, y->action) != 0 || strcmp(x->label, y->label) != 0) {
            return false;
        }
    }
    return true;
}

static const TrayItem *find_item(const TraySnap *s, int32_t id) {
    for (size_t i = 0; i < s->n_items; ++i) {
        if (s->items[i].id == id) return &s->items[i];
    }
    return NULL;
}

// --- D-Bus serialization helpers ---

static const char *safe_utf8(const char *s) {
    return (s && db.validate_utf8(s, NULL)) ? s : "";
}

static void send_msg(DBusConnection *conn, DBusMessage *msg) {
    if (!msg) return;
    (void)db.connection_send(conn, msg, NULL);
    db.message_unref(msg);
}

static void send_reply(DBusConnection *conn, DBusMessage *req, DBusMessage *rep) {
    if (!rep) return;
    if (db.message_get_no_reply(req)) { db.message_unref(rep); return; }
    send_msg(conn, rep);
}

static void reply_empty(DBusConnection *conn, DBusMessage *req) {
    if (db.message_get_no_reply(req)) return;
    send_msg(conn, db.message_new_method_return(req));
}

static void reply_error(DBusConnection *conn, DBusMessage *req, const char *err, const char *why) {
    if (db.message_get_no_reply(req)) return;
    send_msg(conn, db.message_new_error(req, err, why));
}

static void append_var_str(DBusMessageIter *it, const char *v) {
    DBusMessageIter var;
    const char *sv = safe_utf8(v);
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "s", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_STRING, &sv);
    db.message_iter_close_container(it, &var);
}

static void append_var_obj(DBusMessageIter *it, const char *v) {
    DBusMessageIter var;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "o", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_OBJECT_PATH, &v);
    db.message_iter_close_container(it, &var);
}

static void append_var_bool(DBusMessageIter *it, bool v) {
    DBusMessageIter var;
    dbus_bool_t bv = v ? 1u : 0u;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "b", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_BOOLEAN, &bv);
    db.message_iter_close_container(it, &var);
}

static void append_var_i32(DBusMessageIter *it, int32_t v) {
    DBusMessageIter var;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "i", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_INT32, &v);
    db.message_iter_close_container(it, &var);
}

static void append_var_u32(DBusMessageIter *it, uint32_t v) {
    DBusMessageIter var;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "u", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v);
    db.message_iter_close_container(it, &var);
}

static void append_pixmap_array(DBusMessageIter *it, uint32_t state, bool empty) {
    DBusMessageIter arr;
    db.message_iter_open_container(it, DBUS_TYPE_ARRAY, "(iiay)", &arr);
    if (!empty) {
        for (uint32_t i = 0; i < ICON_SIZE_COUNT; ++i) {
            int32_t sz = (int32_t)ICON_SIZES[i];
            const uint8_t *px = icon_bytes(state, i);
            int nbytes = sz * sz * 4;
            DBusMessageIter st, ay;
            db.message_iter_open_container(&arr, DBUS_TYPE_STRUCT, NULL, &st);
            db.message_iter_append_basic(&st, DBUS_TYPE_INT32, &sz);
            db.message_iter_append_basic(&st, DBUS_TYPE_INT32, &sz);
            db.message_iter_open_container(&st, DBUS_TYPE_ARRAY, "y", &ay);
            db.message_iter_append_fixed_array(&ay, DBUS_TYPE_BYTE, &px, nbytes);
            db.message_iter_close_container(&st, &ay);
            db.message_iter_close_container(&arr, &st);
        }
    }
    db.message_iter_close_container(it, &arr);
}

static void append_var_pixmaps(DBusMessageIter *it, uint32_t state, bool empty) {
    DBusMessageIter var;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "a(iiay)", &var);
    append_pixmap_array(&var, state, empty);
    db.message_iter_close_container(it, &var);
}

static void append_var_tooltip(DBusMessageIter *it, const char *tip) {
    DBusMessageIter var, st;
    const char *empty = "";
    const char *title = safe_utf8(tip);
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "(sa(iiay)ss)", &var);
    db.message_iter_open_container(&var, DBUS_TYPE_STRUCT, NULL, &st);
    db.message_iter_append_basic(&st, DBUS_TYPE_STRING, &empty);
    append_pixmap_array(&st, 0u, true);
    db.message_iter_append_basic(&st, DBUS_TYPE_STRING, &title);
    db.message_iter_append_basic(&st, DBUS_TYPE_STRING, &empty);
    db.message_iter_close_container(&var, &st);
    db.message_iter_close_container(it, &var);
}

static void append_var_empty_as(DBusMessageIter *it) {
    DBusMessageIter var, arr;
    db.message_iter_open_container(it, DBUS_TYPE_VARIANT, "as", &var);
    db.message_iter_open_container(&var, DBUS_TYPE_ARRAY, "s", &arr);
    db.message_iter_close_container(&var, &arr);
    db.message_iter_close_container(it, &var);
}

static bool append_sni_prop(DBusMessageIter *it, const char *name, const TraySnap *snap) {
    if (strcmp(name, "Category") == 0) { append_var_str(it, "ApplicationStatus"); return true; }
    if (strcmp(name, "Id") == 0) { append_var_str(it, "isocast"); return true; }
    if (strcmp(name, "Title") == 0) { append_var_str(it, "Isocast"); return true; }
    if (strcmp(name, "Status") == 0) { append_var_str(it, "Active"); return true; }
    if (strcmp(name, "WindowId") == 0) { append_var_i32(it, 0); return true; }
    if (strcmp(name, "IconName") == 0) { append_var_str(it, ""); return true; }
    if (strcmp(name, "IconPixmap") == 0) { append_var_pixmaps(it, snap->state, false); return true; }
    if (strcmp(name, "OverlayIconName") == 0) { append_var_str(it, ""); return true; }
    if (strcmp(name, "OverlayIconPixmap") == 0) { append_var_pixmaps(it, 0u, true); return true; }
    if (strcmp(name, "AttentionIconName") == 0) { append_var_str(it, ""); return true; }
    if (strcmp(name, "AttentionIconPixmap") == 0) { append_var_pixmaps(it, 0u, true); return true; }
    if (strcmp(name, "AttentionMovieName") == 0) { append_var_str(it, ""); return true; }
    if (strcmp(name, "ToolTip") == 0) { append_var_tooltip(it, snap->tooltip); return true; }
    if (strcmp(name, "ItemIsMenu") == 0) { append_var_bool(it, false); return true; }
    if (strcmp(name, "Menu") == 0) { append_var_obj(it, MENU_PATH); return true; }
    if (strcmp(name, "IconThemePath") == 0) { append_var_str(it, ""); return true; }
    return false;
}

static const char *const SNI_PROPS[] = {
    "Category", "Id", "Title", "Status", "WindowId",
    "IconName", "IconPixmap", "OverlayIconName", "OverlayIconPixmap",
    "AttentionIconName", "AttentionIconPixmap", "AttentionMovieName",
    "ToolTip", "ItemIsMenu", "Menu", "IconThemePath",
};

static bool append_menu_iface_prop(DBusMessageIter *it, const char *name) {
    if (strcmp(name, "Version") == 0) { append_var_u32(it, 3u); return true; }
    if (strcmp(name, "TextDirection") == 0) { append_var_str(it, "ltr"); return true; }
    if (strcmp(name, "Status") == 0) { append_var_str(it, "normal"); return true; }
    if (strcmp(name, "IconThemePath") == 0) { append_var_empty_as(it); return true; }
    return false;
}

static const char *const MENU_IFACE_PROPS[] = {
    "Version", "TextDirection", "Status", "IconThemePath",
};

static bool want_prop(const char *name, const char **names, size_t n_names) {
    if (n_names == 0) return true;
    for (size_t i = 0; i < n_names; ++i) {
        if (strcmp(names[i], name) == 0) return true;
    }
    return false;
}

static size_t read_str_array(DBusMessageIter *it, const char **out, size_t cap) {
    if (db.message_iter_get_arg_type(it) != DBUS_TYPE_ARRAY) return 0;
    DBusMessageIter arr;
    db.message_iter_recurse(it, &arr);
    size_t n = 0;
    while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_STRING && n < cap) {
        const char *s = NULL;
        db.message_iter_get_basic(&arr, &s);
        if (s) out[n++] = s;
        db.message_iter_next(&arr);
    }
    return n;
}

static void dict_put_str(DBusMessageIter *dict, const char *k, const char *v) {
    DBusMessageIter e;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &e);
    db.message_iter_append_basic(&e, DBUS_TYPE_STRING, &k);
    append_var_str(&e, v);
    db.message_iter_close_container(dict, &e);
}

static void dict_put_bool(DBusMessageIter *dict, const char *k, bool v) {
    DBusMessageIter e;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &e);
    db.message_iter_append_basic(&e, DBUS_TYPE_STRING, &k);
    append_var_bool(&e, v);
    db.message_iter_close_container(dict, &e);
}

static void dict_put_i32(DBusMessageIter *dict, const char *k, int32_t v) {
    DBusMessageIter e;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &e);
    db.message_iter_append_basic(&e, DBUS_TYPE_STRING, &k);
    append_var_i32(&e, v);
    db.message_iter_close_container(dict, &e);
}

static void append_item_props(DBusMessageIter *parent_it, const TrayItem *item,
                              const char **names, size_t n_names) {
    DBusMessageIter dict;
    db.message_iter_open_container(parent_it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    if (!item) {
        // Root (id == 0).
        if (want_prop("children-display", names, n_names)) dict_put_str(&dict, "children-display", "submenu");
    } else if (item->kind == 's') {
        if (want_prop("type", names, n_names)) dict_put_str(&dict, "type", "separator");
        if (want_prop("visible", names, n_names)) dict_put_bool(&dict, "visible", true);
    } else {
        if (want_prop("type", names, n_names)) dict_put_str(&dict, "type", "standard");
        if (want_prop("label", names, n_names)) dict_put_str(&dict, "label", item->label);
        if (want_prop("enabled", names, n_names)) dict_put_bool(&dict, "enabled", item->enabled);
        if (want_prop("visible", names, n_names)) dict_put_bool(&dict, "visible", true);
        if (item->kind == 'm' && want_prop("children-display", names, n_names)) {
            dict_put_str(&dict, "children-display", "submenu");
        }
        if (item->kind == 'r') {
            if (want_prop("toggle-type", names, n_names)) dict_put_str(&dict, "toggle-type", "radio");
            if (want_prop("toggle-state", names, n_names)) dict_put_i32(&dict, "toggle-state", item->toggle);
        }
    }
    db.message_iter_close_container(parent_it, &dict);
}

static bool append_single_item_prop(DBusMessageIter *it, const TrayItem *item, const char *name) {
    if (!item) {
        if (strcmp(name, "children-display") == 0) { append_var_str(it, "submenu"); return true; }
        return false;
    }
    if (strcmp(name, "type") == 0) { append_var_str(it, item->kind == 's' ? "separator" : "standard"); return true; }
    if (strcmp(name, "visible") == 0) { append_var_bool(it, true); return true; }
    if (item->kind == 's') return false;
    if (strcmp(name, "label") == 0) { append_var_str(it, item->label); return true; }
    if (strcmp(name, "enabled") == 0) { append_var_bool(it, item->enabled); return true; }
    if (item->kind == 'm' && strcmp(name, "children-display") == 0) { append_var_str(it, "submenu"); return true; }
    if (item->kind == 'r' && strcmp(name, "toggle-type") == 0) { append_var_str(it, "radio"); return true; }
    if (item->kind == 'r' && strcmp(name, "toggle-state") == 0) { append_var_i32(it, item->toggle); return true; }
    return false;
}

static void append_layout_node(DBusMessageIter *out, const TraySnap *snap, int32_t id,
                               const TrayItem *item, int32_t depth, int level,
                               const char **names, size_t n_names) {
    DBusMessageIter st, children;
    db.message_iter_open_container(out, DBUS_TYPE_STRUCT, NULL, &st);
    db.message_iter_append_basic(&st, DBUS_TYPE_INT32, &id);
    append_item_props(&st, item, names, n_names);
    db.message_iter_open_container(&st, DBUS_TYPE_ARRAY, "v", &children);
    // Bound recursion to 4 levels (our menu is at most 2: root -> Scenes -> scene).
    if (depth != 0 && level < 4 && (id == 0 || (item && item->kind == 'm'))) {
        int32_t next_depth = depth < 0 ? -1 : depth - 1;
        for (size_t i = 0; i < snap->n_items; ++i) {
            if (snap->items[i].parent == id) {
                DBusMessageIter var;
                db.message_iter_open_container(&children, DBUS_TYPE_VARIANT, "(ia{sv}av)", &var);
                append_layout_node(&var, snap, snap->items[i].id, &snap->items[i],
                                   next_depth, level + 1, names, n_names);
                db.message_iter_close_container(&children, &var);
            }
        }
    }
    db.message_iter_close_container(&st, &children);
    db.message_iter_close_container(out, &st);
}

static void fire_item_click(const TraySnap *snap, int32_t id) {
    const TrayItem *it = find_item(snap, id);
    if (!it || !it->enabled || it->kind == 's' || it->kind == 'm') return;
    if (!it->action[0] || strcmp(it->action, "-") == 0) return;
    char line[80];
    snprintf(line, sizeof line, "tray act %s", it->action);
    ish_linux_tray_say(line);
}

// --- Incoming method call dispatch ---

static void handle_sni_call(DBusConnection *conn, DBusMessage *req, const TraySnap *snap) {
    const char *iface = db.message_get_interface(req);
    const char *member = db.message_get_member(req);
    if (!member) { reply_error(conn, req, ERR_UNKNOWN_METHOD, "missing member"); return; }

    if (iface && strcmp(iface, PEER_IFACE) == 0 && strcmp(member, "Ping") == 0) {
        reply_empty(conn, req);
        return;
    }
    if (iface && strcmp(iface, INTRO_IFACE) == 0 && strcmp(member, "Introspect") == 0) {
        DBusMessage *rep = db.message_new_method_return(req);
        if (rep) {
            DBusMessageIter it;
            const char *xml = SNI_INTROSPECT_XML;
            db.message_iter_init_append(rep, &it);
            db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &xml);
            send_reply(conn, req, rep);
        }
        return;
    }
    if (iface && strcmp(iface, PROPS_IFACE) == 0) {
        if (strcmp(member, "Get") == 0) {
            DBusMessageIter it;
            const char *pi = NULL, *pn = NULL;
            if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) {
                reply_error(conn, req, ERR_INVALID_ARGS, "expected interface");
                return;
            }
            db.message_iter_get_basic(&it, &pi);
            if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) {
                reply_error(conn, req, ERR_INVALID_ARGS, "expected property");
                return;
            }
            db.message_iter_get_basic(&it, &pn);
            if (pi && pi[0] && strcmp(pi, SNI_IFACE) != 0) {
                reply_error(conn, req, ERR_UNKNOWN_IFACE, "unknown interface");
                return;
            }
            DBusMessage *rep = db.message_new_method_return(req);
            if (!rep) return;
            DBusMessageIter rit;
            db.message_iter_init_append(rep, &rit);
            if (!pn || !append_sni_prop(&rit, pn, snap)) {
                db.message_unref(rep);
                reply_error(conn, req, ERR_UNKNOWN_PROP, "unknown property");
                return;
            }
            send_reply(conn, req, rep);
            return;
        }
        if (strcmp(member, "GetAll") == 0) {
            DBusMessageIter it;
            const char *pi = "";
            if (db.message_iter_init(req, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                db.message_iter_get_basic(&it, &pi);
            }
            if (pi && pi[0] && strcmp(pi, SNI_IFACE) != 0) {
                reply_error(conn, req, ERR_UNKNOWN_IFACE, "unknown interface");
                return;
            }
            DBusMessage *rep = db.message_new_method_return(req);
            if (!rep) return;
            DBusMessageIter rit, dict;
            db.message_iter_init_append(rep, &rit);
            db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "{sv}", &dict);
            for (size_t i = 0; i < sizeof SNI_PROPS / sizeof *SNI_PROPS; ++i) {
                DBusMessageIter e;
                const char *k = SNI_PROPS[i];
                db.message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &e);
                db.message_iter_append_basic(&e, DBUS_TYPE_STRING, &k);
                (void)append_sni_prop(&e, k, snap);
                db.message_iter_close_container(&dict, &e);
            }
            db.message_iter_close_container(&rit, &dict);
            send_reply(conn, req, rep);
            return;
        }
        if (strcmp(member, "Set") == 0) {
            reply_error(conn, req, ERR_READ_ONLY, "properties are read-only");
            return;
        }
        reply_error(conn, req, ERR_UNKNOWN_METHOD, "unknown method");
        return;
    }
    if (!iface || strcmp(iface, SNI_IFACE) == 0) {
        if (strcmp(member, "Activate") == 0) {
            ish_linux_tray_say("tray act open");
            reply_empty(conn, req);
            return;
        }
        if (strcmp(member, "SecondaryActivate") == 0 ||
            strcmp(member, "ContextMenu") == 0 ||
            strcmp(member, "Scroll") == 0 ||
            strcmp(member, "ProvideXdgActivationToken") == 0) {
            reply_empty(conn, req);
            return;
        }
    }
    reply_error(conn, req, ERR_UNKNOWN_METHOD, "unknown method");
}

typedef struct {
    uint32_t root_rev;
    uint32_t scenes_rev;
} ServedRev;

enum { SCENES_MENU_ID = 7 };

static void handle_menu_call(DBusConnection *conn, DBusMessage *req, const TraySnap *snap, ServedRev *served) {
    const char *iface = db.message_get_interface(req);
    const char *member = db.message_get_member(req);
    if (!member) { reply_error(conn, req, ERR_UNKNOWN_METHOD, "missing member"); return; }

    if (iface && strcmp(iface, PEER_IFACE) == 0 && strcmp(member, "Ping") == 0) {
        reply_empty(conn, req);
        return;
    }
    if (iface && strcmp(iface, INTRO_IFACE) == 0 && strcmp(member, "Introspect") == 0) {
        DBusMessage *rep = db.message_new_method_return(req);
        if (rep) {
            DBusMessageIter it;
            const char *xml = MENU_INTROSPECT_XML;
            db.message_iter_init_append(rep, &it);
            db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &xml);
            send_reply(conn, req, rep);
        }
        return;
    }
    if (iface && strcmp(iface, PROPS_IFACE) == 0) {
        if (strcmp(member, "Get") == 0) {
            DBusMessageIter it;
            const char *pi = NULL, *pn = NULL;
            if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) {
                reply_error(conn, req, ERR_INVALID_ARGS, "expected interface");
                return;
            }
            db.message_iter_get_basic(&it, &pi);
            if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) {
                reply_error(conn, req, ERR_INVALID_ARGS, "expected property");
                return;
            }
            db.message_iter_get_basic(&it, &pn);
            if (pi && pi[0] && strcmp(pi, MENU_IFACE) != 0) {
                reply_error(conn, req, ERR_UNKNOWN_IFACE, "unknown interface");
                return;
            }
            DBusMessage *rep = db.message_new_method_return(req);
            if (!rep) return;
            DBusMessageIter rit;
            db.message_iter_init_append(rep, &rit);
            if (!pn || !append_menu_iface_prop(&rit, pn)) {
                db.message_unref(rep);
                reply_error(conn, req, ERR_UNKNOWN_PROP, "unknown property");
                return;
            }
            send_reply(conn, req, rep);
            return;
        }
        if (strcmp(member, "GetAll") == 0) {
            DBusMessageIter it;
            const char *pi = "";
            if (db.message_iter_init(req, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                db.message_iter_get_basic(&it, &pi);
            }
            if (pi && pi[0] && strcmp(pi, MENU_IFACE) != 0) {
                reply_error(conn, req, ERR_UNKNOWN_IFACE, "unknown interface");
                return;
            }
            DBusMessage *rep = db.message_new_method_return(req);
            if (!rep) return;
            DBusMessageIter rit, dict;
            db.message_iter_init_append(rep, &rit);
            db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "{sv}", &dict);
            for (size_t i = 0; i < sizeof MENU_IFACE_PROPS / sizeof *MENU_IFACE_PROPS; ++i) {
                DBusMessageIter e;
                const char *k = MENU_IFACE_PROPS[i];
                db.message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &e);
                db.message_iter_append_basic(&e, DBUS_TYPE_STRING, &k);
                (void)append_menu_iface_prop(&e, k);
                db.message_iter_close_container(&dict, &e);
            }
            db.message_iter_close_container(&rit, &dict);
            send_reply(conn, req, rep);
            return;
        }
        if (strcmp(member, "Set") == 0) {
            reply_error(conn, req, ERR_READ_ONLY, "properties are read-only");
            return;
        }
        reply_error(conn, req, ERR_UNKNOWN_METHOD, "unknown method");
        return;
    }
    if (iface && strcmp(iface, MENU_IFACE) != 0) {
        reply_error(conn, req, ERR_UNKNOWN_IFACE, "unknown interface");
        return;
    }

    if (strcmp(member, "GetLayout") == 0) {
        DBusMessageIter it;
        int32_t parent_id = 0, depth = -1;
        const char *names[TRAY_PROP_CAP];
        size_t n_names = 0;
        if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_INT32) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected parentId");
            return;
        }
        db.message_iter_get_basic(&it, &parent_id);
        if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_INT32) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected recursionDepth");
            return;
        }
        db.message_iter_get_basic(&it, &depth);
        if (db.message_iter_next(&it)) n_names = read_str_array(&it, names, TRAY_PROP_CAP);
        const TrayItem *root_item = NULL;
        if (parent_id != 0) {
            root_item = find_item(snap, parent_id);
            if (!root_item) { reply_error(conn, req, ERR_INVALID_ARGS, "unknown menu id"); return; }
        }
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit;
        uint32_t rev = snap->revision;
        db.message_iter_init_append(rep, &rit);
        db.message_iter_append_basic(&rit, DBUS_TYPE_UINT32, &rev);
        append_layout_node(&rit, snap, parent_id, root_item, depth, 0, names, n_names);
        if (parent_id == 0) {
            served->root_rev = rev;
            if (depth < 0 || depth >= 2) served->scenes_rev = rev;
        } else if (parent_id == SCENES_MENU_ID) {
            served->scenes_rev = rev;
        }
        send_reply(conn, req, rep);
        return;
    }
    if (strcmp(member, "GetGroupProperties") == 0) {
        DBusMessageIter it, ids_it;
        if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected ids");
            return;
        }
        db.message_iter_recurse(&it, &ids_it);
        const char *names[TRAY_PROP_CAP];
        size_t n_names = 0;
        if (db.message_iter_next(&it)) n_names = read_str_array(&it, names, TRAY_PROP_CAP);
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit, arr;
        db.message_iter_init_append(rep, &rit);
        db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "(ia{sv})", &arr);
        size_t seen = 0;
        while (db.message_iter_get_arg_type(&ids_it) == DBUS_TYPE_INT32 && seen < TRAY_GROUP_CAP) {
            int32_t id = 0;
            db.message_iter_get_basic(&ids_it, &id);
            const TrayItem *item = (id == 0) ? NULL : find_item(snap, id);
            if (id == 0 || item) {
                DBusMessageIter st;
                db.message_iter_open_container(&arr, DBUS_TYPE_STRUCT, NULL, &st);
                db.message_iter_append_basic(&st, DBUS_TYPE_INT32, &id);
                append_item_props(&st, item, names, n_names);
                db.message_iter_close_container(&arr, &st);
            }
            seen++;
            db.message_iter_next(&ids_it);
        }
        db.message_iter_close_container(&rit, &arr);
        send_reply(conn, req, rep);
        return;
    }
    if (strcmp(member, "GetProperty") == 0) {
        DBusMessageIter it;
        int32_t id = 0;
        const char *pn = NULL;
        if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_INT32) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected id");
            return;
        }
        db.message_iter_get_basic(&it, &id);
        if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected name");
            return;
        }
        db.message_iter_get_basic(&it, &pn);
        const TrayItem *item = (id == 0) ? NULL : find_item(snap, id);
        if ((id != 0 && !item) || !pn) {
            reply_error(conn, req, ERR_INVALID_ARGS, "unknown item or property");
            return;
        }
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit;
        db.message_iter_init_append(rep, &rit);
        if (!append_single_item_prop(&rit, item, pn)) {
            db.message_unref(rep);
            reply_error(conn, req, ERR_INVALID_ARGS, "unknown property");
            return;
        }
        send_reply(conn, req, rep);
        return;
    }
    if (strcmp(member, "Event") == 0) {
        DBusMessageIter it;
        int32_t id = 0;
        const char *ev = NULL;
        if (db.message_iter_init(req, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_INT32) {
            db.message_iter_get_basic(&it, &id);
            if (db.message_iter_next(&it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                db.message_iter_get_basic(&it, &ev);
                if (ev && strcmp(ev, "clicked") == 0) fire_item_click(snap, id);
            }
        }
        reply_empty(conn, req);
        return;
    }
    if (strcmp(member, "EventGroup") == 0) {
        DBusMessageIter it, arr;
        if (!db.message_iter_init(req, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) {
            reply_error(conn, req, ERR_INVALID_ARGS, "expected events");
            return;
        }
        db.message_iter_recurse(&it, &arr);
        int32_t errs[TRAY_EVENT_CAP];
        size_t n_errs = 0, seen = 0;
        while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_STRUCT && seen < TRAY_EVENT_CAP) {
            DBusMessageIter st;
            db.message_iter_recurse(&arr, &st);
            if (db.message_iter_get_arg_type(&st) == DBUS_TYPE_INT32) {
                int32_t id = 0;
                db.message_iter_get_basic(&st, &id);
                if (id != 0 && !find_item(snap, id)) {
                    errs[n_errs++] = id;
                } else if (db.message_iter_next(&st) && db.message_iter_get_arg_type(&st) == DBUS_TYPE_STRING) {
                    const char *ev = NULL;
                    db.message_iter_get_basic(&st, &ev);
                    if (ev && strcmp(ev, "clicked") == 0) fire_item_click(snap, id);
                }
            }
            seen++;
            db.message_iter_next(&arr);
        }
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit, earr;
        db.message_iter_init_append(rep, &rit);
        db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "i", &earr);
        for (size_t i = 0; i < n_errs; ++i) db.message_iter_append_basic(&earr, DBUS_TYPE_INT32, &errs[i]);
        db.message_iter_close_container(&rit, &earr);
        send_reply(conn, req, rep);
        return;
    }
    if (strcmp(member, "AboutToShow") == 0) {
        DBusMessageIter it;
        int32_t id = 0;
        if (db.message_iter_init(req, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_INT32) {
            db.message_iter_get_basic(&it, &id);
        }
        bool stale = (id == 0 && served->root_rev != snap->revision) ||
                     (id == SCENES_MENU_ID && served->scenes_rev != snap->revision);
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit;
        dbus_bool_t need = stale ? 1u : 0u;
        db.message_iter_init_append(rep, &rit);
        db.message_iter_append_basic(&rit, DBUS_TYPE_BOOLEAN, &need);
        send_reply(conn, req, rep);
        return;
    }
    if (strcmp(member, "AboutToShowGroup") == 0) {
        DBusMessageIter it, arr;
        int32_t upds[TRAY_GROUP_CAP], errs[TRAY_GROUP_CAP];
        size_t n_upds = 0, n_errs = 0, seen = 0;
        if (db.message_iter_init(req, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
            db.message_iter_recurse(&it, &arr);
            while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_INT32 && seen < TRAY_GROUP_CAP) {
                int32_t id = 0;
                db.message_iter_get_basic(&arr, &id);
                if (id != 0 && !find_item(snap, id)) {
                    errs[n_errs++] = id;
                } else if ((id == 0 && served->root_rev != snap->revision) ||
                           (id == SCENES_MENU_ID && served->scenes_rev != snap->revision)) {
                    upds[n_upds++] = id;
                }
                seen++;
                db.message_iter_next(&arr);
            }
        }
        DBusMessage *rep = db.message_new_method_return(req);
        if (!rep) return;
        DBusMessageIter rit, uarr, earr;
        db.message_iter_init_append(rep, &rit);
        db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "i", &uarr);
        for (size_t i = 0; i < n_upds; ++i) db.message_iter_append_basic(&uarr, DBUS_TYPE_INT32, &upds[i]);
        db.message_iter_close_container(&rit, &uarr);
        db.message_iter_open_container(&rit, DBUS_TYPE_ARRAY, "i", &earr);
        for (size_t i = 0; i < n_errs; ++i) db.message_iter_append_basic(&earr, DBUS_TYPE_INT32, &errs[i]);
        db.message_iter_close_container(&rit, &earr);
        send_reply(conn, req, rep);
        return;
    }
    reply_error(conn, req, ERR_UNKNOWN_METHOD, "unknown method");
}

// --- Watcher tracking & worker loop ---

static bool session_bus_present(void) {
    const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (addr && addr[0]) return true;
    const char *rt = getenv("XDG_RUNTIME_DIR");
    if (rt && rt[0] == '/') {
        char p[PATH_MAX];
        int w = snprintf(p, sizeof p, "%s/bus", rt);
        struct stat st;
        if (w > 0 && (size_t)w < sizeof p && stat(p, &st) == 0 &&
            S_ISSOCK(st.st_mode) && st.st_uid == geteuid()) {
            return true;
        }
    }
    return false;
}

static bool valid_unique_name(const char *p) {
    if (!p || p[0] != ':') return false;
    size_t n = strlen(p);
    if (n < 3u || n >= 64u) return false;
    bool dot = false;
    for (size_t i = 1; i < n; ++i) {
        char c = p[i];
        if (c == '.') {
            if (i == 1u || p[i - 1] == '.' || i + 1u == n) return false;
            dot = true;
        } else if (!((c >= '0' && c <= '9') || (c >= 'A' && c <= 'Z') ||
                     (c >= 'a' && c <= 'z') || c == '_' || c == '-')) {
            return false;
        }
    }
    return dot;
}

static void add_match_noreply(DBusConnection *conn, const char *rule) {
    DBusMessage *m = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "AddMatch");
    if (!m) return;
    DBusMessageIter it;
    db.message_iter_init_append(m, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &rule);
    db.message_set_no_reply(m, 1u);
    send_msg(conn, m);
}

typedef struct {
    DBusConnection *conn;
    char service[96];
    char owner[64];
    bool registered;
    bool host_reg;
    bool reported_host;
    bool pending_host_notify;
    uint32_t owner_serial;
    uint32_t reg_serial;
    uint32_t host_serial;
} WatcherState;

static void flush_host_notify(WatcherState *ws) {
    if (!ws->pending_host_notify || atomic_load(&g_stop)) return;
    if (ish_linux_tray_say(ws->reported_host ? "tray host 1" : "tray host 0")) {
        ws->pending_host_notify = false;
    }
}

static void update_host_flag(WatcherState *ws) {
    bool now = ws->owner[0] != '\0' && ws->registered && ws->host_reg;
    if (now == ws->reported_host) return;
    ws->reported_host = now;
    // Keep any pending g_dirty_* flags on false -> true: a host may have called
    // GetAll/GetLayout before the IsStatusNotifierHostRegistered reply arrived.
    pthread_mutex_lock(&g_mu);
    g_has_host = now;
    pthread_mutex_unlock(&g_mu);
    ws->pending_host_notify = true;
    flush_host_notify(ws);
}

static void query_host_registered(WatcherState *ws) {
    if (!ws->owner[0]) return;
    DBusMessage *m = db.message_new_method_call(ws->owner, WATCHER_PATH, PROPS_IFACE, "Get");
    if (!m) return;
    DBusMessageIter it;
    const char *iface = WATCHER_NAME;
    const char *prop = "IsStatusNotifierHostRegistered";
    db.message_iter_init_append(m, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &iface);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &prop);
    uint32_t ser = 0;
    if (db.connection_send(ws->conn, m, &ser)) ws->host_serial = ser;
    db.message_unref(m);
}

static void begin_register(WatcherState *ws, const char *new_owner) {
    if (!valid_unique_name(new_owner)) {
        ws->owner[0] = '\0';
        ws->registered = false;
        ws->host_reg = false;
        ws->reg_serial = 0;
        ws->host_serial = 0;
        update_host_flag(ws);
        return;
    }
    snprintf(ws->owner, sizeof ws->owner, "%s", new_owner);
    ws->registered = false;
    ws->host_reg = false;
    ws->reg_serial = 0;
    ws->host_serial = 0;
    update_host_flag(ws);

    DBusMessage *m = db.message_new_method_call(ws->owner, WATCHER_PATH, WATCHER_NAME, "RegisterStatusNotifierItem");
    if (m) {
        DBusMessageIter it;
        const char *svc = ws->service;
        db.message_iter_init_append(m, &it);
        db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &svc);
        uint32_t ser = 0;
        if (db.connection_send(ws->conn, m, &ser)) ws->reg_serial = ser;
        db.message_unref(m);
    }
    query_host_registered(ws);
}

static bool item_props_equal(const TrayItem *a, const TrayItem *b) {
    return a->kind == b->kind && a->enabled == b->enabled &&
           a->toggle == b->toggle && strcmp(a->label, b->label) == 0;
}

static bool children_equal(const TraySnap *a, const TraySnap *b, int32_t parent) {
    size_t ia = 0, ib = 0;
    for (;;) {
        while (ia < a->n_items && a->items[ia].parent != parent) ia++;
        while (ib < b->n_items && b->items[ib].parent != parent) ib++;
        if (ia == a->n_items && ib == b->n_items) return true;
        if (ia == a->n_items || ib == b->n_items) return false;
        if (a->items[ia].id != b->items[ib].id || !item_props_equal(&a->items[ia], &b->items[ib])) return false;
        ia++;
        ib++;
    }
}

static void emit_layout_updated(DBusConnection *conn, uint32_t rev, int32_t parent) {
    DBusMessage *sig = db.message_new_signal(MENU_PATH, MENU_IFACE, "LayoutUpdated");
    if (!sig) return;
    DBusMessageIter it;
    db.message_iter_init_append(sig, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_UINT32, &rev);
    db.message_iter_append_basic(&it, DBUS_TYPE_INT32, &parent);
    send_msg(conn, sig);
}

static void emit_props_updated(DBusConnection *conn, const TraySnap *prev, const TraySnap *cur) {
    bool any = false;
    for (size_t i = 0; i < cur->n_items; ++i) {
        const TrayItem *old = find_item(prev, cur->items[i].id);
        if (old && !item_props_equal(old, &cur->items[i])) { any = true; break; }
    }
    if (!any) return;
    DBusMessage *sig = db.message_new_signal(MENU_PATH, MENU_IFACE, "ItemsPropertiesUpdated");
    if (!sig) return;
    DBusMessageIter it, uarr, rarr;
    db.message_iter_init_append(sig, &it);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "(ia{sv})", &uarr);
    for (size_t i = 0; i < cur->n_items; ++i) {
        const TrayItem *old = find_item(prev, cur->items[i].id);
        if (!old || item_props_equal(old, &cur->items[i])) continue;
        DBusMessageIter st;
        int32_t id = cur->items[i].id;
        db.message_iter_open_container(&uarr, DBUS_TYPE_STRUCT, NULL, &st);
        db.message_iter_append_basic(&st, DBUS_TYPE_INT32, &id);
        append_item_props(&st, &cur->items[i], NULL, 0);
        db.message_iter_close_container(&uarr, &st);
    }
    db.message_iter_close_container(&it, &uarr);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "(ias)", &rarr);
    db.message_iter_close_container(&it, &rarr);
    send_msg(conn, sig);
}

static void emit_dirty_signals(DBusConnection *conn, TraySnap *local, TraySnap *prev) {
    bool di = false, dt = false, dm = false;
    pthread_mutex_lock(&g_mu);
    if (g_has_host && g_dirty_menu) *prev = *local;
    *local = g_snap;
    if (g_has_host) {
        di = g_dirty_icon;
        dt = g_dirty_tip;
        dm = g_dirty_menu;
        g_dirty_icon = false;
        g_dirty_tip = false;
        g_dirty_menu = false;
    }
    pthread_mutex_unlock(&g_mu);

    if (di) send_msg(conn, db.message_new_signal(SNI_PATH, SNI_IFACE, "NewIcon"));
    if (dt) send_msg(conn, db.message_new_signal(SNI_PATH, SNI_IFACE, "NewToolTip"));
    if (dm) {
        emit_props_updated(conn, prev, local);
        emit_layout_updated(conn, local->revision, 0);
        if (!children_equal(prev, local, SCENES_MENU_ID) && find_item(local, SCENES_MENU_ID)) {
            emit_layout_updated(conn, local->revision, SCENES_MENU_ID);
        }
    }
}

static void handle_watcher_reply(WatcherState *ws, DBusMessage *msg) {
    uint32_t rser = db.message_get_reply_serial(msg);
    if (rser == 0) return;
    int mtype = db.message_get_type(msg);
    const char *from = db.message_get_sender(msg);
    if (!from) return;

    if (rser == ws->owner_serial) {
        if (strcmp(from, DBUS_NAME) != 0) return;
        ws->owner_serial = 0;
        if (mtype == DBUS_MESSAGE_TYPE_METHOD_RETURN) {
            DBusMessageIter it;
            const char *owner = NULL;
            if (db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                db.message_iter_get_basic(&it, &owner);
            }
            if (valid_unique_name(owner) && strcmp(owner, ws->owner) != 0) {
                begin_register(ws, owner);
            }
        }
        return;
    }

    bool from_owner = ws->owner[0] && strcmp(from, ws->owner) == 0;
    bool from_bus_err = (mtype == DBUS_MESSAGE_TYPE_ERROR) && strcmp(from, DBUS_NAME) == 0;
    if (!from_owner && !from_bus_err) return;

    if (rser == ws->reg_serial) {
        ws->reg_serial = 0;
        ws->registered = (mtype == DBUS_MESSAGE_TYPE_METHOD_RETURN);
        update_host_flag(ws);
    } else if (rser == ws->host_serial) {
        ws->host_serial = 0;
        if (mtype == DBUS_MESSAGE_TYPE_METHOD_RETURN) {
            DBusMessageIter it, var;
            dbus_bool_t bv = 0u;
            if (db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_VARIANT) {
                db.message_iter_recurse(&it, &var);
                if (db.message_iter_get_arg_type(&var) == DBUS_TYPE_BOOLEAN) {
                    db.message_iter_get_basic(&var, &bv);
                    ws->host_reg = (bv != 0u);
                }
            }
        } else {
            ws->host_reg = false;
        }
        update_host_flag(ws);
    }
}

static void handle_signal(WatcherState *ws, DBusMessage *msg) {
    const char *from = db.message_get_sender(msg);
    if (!from) return;
    if (strcmp(from, DBUS_NAME) == 0 && db.message_is_signal(msg, DBUS_NAME, "NameOwnerChanged")) {
        DBusMessageIter it;
        const char *name = NULL, *old_o = NULL, *new_o = NULL;
        if (!db.message_iter_init(msg, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return;
        db.message_iter_get_basic(&it, &name);
        if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return;
        db.message_iter_get_basic(&it, &old_o);
        if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return;
        db.message_iter_get_basic(&it, &new_o);
        if (name && strcmp(name, WATCHER_NAME) == 0) {
            if (new_o && new_o[0]) begin_register(ws, new_o);
            else if (!old_o || !ws->owner[0] || strcmp(old_o, ws->owner) == 0) begin_register(ws, "");
        }
        return;
    }
    if (!ws->owner[0] || strcmp(from, ws->owner) != 0) return;
    const char *path = db.message_get_path(msg);
    if (!path || strcmp(path, WATCHER_PATH) != 0) return;
    if (db.message_is_signal(msg, WATCHER_NAME, "StatusNotifierHostRegistered") ||
        db.message_is_signal(msg, WATCHER_NAME, "StatusNotifierHostUnregistered") ||
        db.message_is_signal(msg, PROPS_IFACE, "PropertiesChanged")) {
        query_host_registered(ws);
    }
}

static void *tray_worker(void *arg) {
    int wake_fd = *(int *)arg;
    free(arg);

    if (!session_bus_present()) goto done;
    pthread_once(&g_db_once, load_dbus);
    if (!db.ok) goto done;
    pthread_once(&g_icons_once, init_icons);

    DBusError err;
    db.error_init(&err);
    DBusConnection *conn = db.bus_get_private(DBUS_BUS_SESSION, &err);
    db.error_free(&err);
    if (!conn) goto done;
    db.connection_set_exit_on_disconnect(conn, 0u);

    WatcherState ws;
    memset(&ws, 0, sizeof ws);
    ws.conn = conn;

    // Request canonical SNI bus name; fall back to object-path registration on conflict.
    char req_name[96];
    snprintf(req_name, sizeof req_name, "org.kde.StatusNotifierItem-%ld-1", (long)getpid());
    db.error_init(&err);
    int rnr = db.bus_request_name(conn, req_name, DBUS_NAME_FLAG_DO_NOT_QUEUE, &err);
    db.error_free(&err);
    if (rnr == DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER || rnr == DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER) {
        snprintf(ws.service, sizeof ws.service, "%s", req_name);
    } else {
        snprintf(ws.service, sizeof ws.service, "%s", SNI_PATH);
    }

    // Subscribe before GetNameOwner so watcher starts/restarts cannot be missed.
    add_match_noreply(conn, "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.kde.StatusNotifierWatcher'");
    add_match_noreply(conn, "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierHostRegistered',path='/StatusNotifierWatcher'");
    add_match_noreply(conn, "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierHostUnregistered',path='/StatusNotifierWatcher'");
    add_match_noreply(conn, "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/StatusNotifierWatcher'");

    DBusMessage *go = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "GetNameOwner");
    if (go) {
        DBusMessageIter it;
        const char *wn = WATCHER_NAME;
        db.message_iter_init_append(go, &it);
        db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &wn);
        uint32_t ser = 0;
        if (db.connection_send(conn, go, &ser)) ws.owner_serial = ser;
        db.message_unref(go);
    }

    TraySnap *local = calloc(1u, sizeof *local);
    TraySnap *prev = calloc(1u, sizeof *prev);
    if (!local || !prev) {
        free(local);
        free(prev);
        db.connection_close(conn);
        db.connection_unref(conn);
        goto done;
    }
    ServedRev served = { 0u, 0u };
    int init_fd = -1;
    bool had_unix_fd = db.connection_get_unix_fd(conn, &init_fd) && init_fd >= 0;
    bool disconnected = false;

    while (!atomic_load(&g_stop) && !disconnected) {
        flush_host_notify(&ws);
        emit_dirty_signals(conn, local, prev);
        if (!db.connection_read_write(conn, 0)) break;

        bool was_host = ws.reported_host;
        DBusMessage *msg = NULL;
        while (!atomic_load(&g_stop) && (msg = db.connection_pop_message(conn)) != NULL) {
            if (db.message_is_signal(msg, "org.freedesktop.DBus.Local", "Disconnected")) {
                db.message_unref(msg);
                disconnected = true;
                break;
            }
            int mtype = db.message_get_type(msg);
            if (mtype == DBUS_MESSAGE_TYPE_METHOD_CALL) {
                const char *path = db.message_get_path(msg);
                if (path && strcmp(path, SNI_PATH) == 0) handle_sni_call(conn, msg, local);
                else if (path && strcmp(path, MENU_PATH) == 0) handle_menu_call(conn, msg, local, &served);
                else reply_error(conn, msg, ERR_UNKNOWN_OBJECT, "unknown object");
            } else if (mtype == DBUS_MESSAGE_TYPE_METHOD_RETURN || mtype == DBUS_MESSAGE_TYPE_ERROR) {
                handle_watcher_reply(&ws, msg);
            } else if (mtype == DBUS_MESSAGE_TYPE_SIGNAL) {
                handle_signal(&ws, msg);
            }
            db.message_unref(msg);
        }
        if (atomic_load(&g_stop) || disconnected) break;

        // Emit any signals that became dirty before a false -> true host transition.
        if (!was_host && ws.reported_host) {
            emit_dirty_signals(conn, local, prev);
        }

        // Flush any replies/signals queued above, then re-check if anything arrived.
        if (db.connection_has_messages_to_send(conn)) {
            if (!db.connection_read_write(conn, 0)) break;
            if (!db.connection_has_messages_to_send(conn)) continue;
        }

        if (!db.connection_get_is_connected(conn)) break;
        int dfd = -1;
        if (!db.connection_get_unix_fd(conn, &dfd) || dfd < 0) {
            if (had_unix_fd) break;
            if (!db.connection_read_write(conn, 100)) break;
            continue;
        }
        struct pollfd pfds[2];
        pfds[0].fd = dfd;
        pfds[0].events = POLLIN | (db.connection_has_messages_to_send(conn) ? POLLOUT : 0);
        pfds[0].revents = 0;
        pfds[1].fd = wake_fd;
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;
        int timeout_ms = ws.pending_host_notify ? 50 : -1;
        int rc = poll(pfds, 2, timeout_ms);
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pfds[0].revents & POLLNVAL) break;
        if (pfds[1].revents & POLLIN) drain_wake(wake_fd);
    }

    if ((ws.reported_host || ws.pending_host_notify) && !atomic_load(&g_stop)) {
        (void)ish_linux_tray_say("tray host 0");
    }
    free(local);
    free(prev);
    db.connection_close(conn);
    db.connection_unref(conn);

done:
    pthread_mutex_lock(&g_mu);
    g_has_host = false;
    g_running = false;
    if (g_wake_fd >= 0) { close(g_wake_fd); g_wake_fd = -1; }
    pthread_mutex_unlock(&g_mu);
    return NULL;
}

// --- Internal lifecycle hooks called by desktop_linux.c ---

// Starts the worker lazily on the first ish_linux_tray_sync so g_snap is
// already populated before registering on D-Bus, and callers of
// ish_desktop_open that never sync a tray (e.g. unit tests) stay off the bus.
static void start_worker_locked(bool *join_old, pthread_t *old_t) {
    if (!g_desk_open || g_running || g_started_once) return;
    g_started_once = true;
    if (g_joinable) {
        *join_old = true;
        *old_t = g_thread;
        g_joinable = false;
    }
    if (!session_bus_present()) return;
    int wfd = eventfd(0u, EFD_NONBLOCK | EFD_CLOEXEC);
    if (wfd < 0) return;
    int *arg = malloc(sizeof *arg);
    if (!arg) { close(wfd); return; }
    *arg = wfd;
    atomic_store(&g_stop, false);
    g_wake_fd = wfd;
    g_has_host = false;
    g_running = true;
    pthread_t nt;
    if (pthread_create(&nt, NULL, tray_worker, arg) != 0) {
        g_running = false;
        g_wake_fd = -1;
        close(wfd);
        free(arg);
        return;
    }
    g_thread = nt;
    g_joinable = true;
}

void ish_linux_tray_open(void) {
    pthread_mutex_lock(&g_mu);
    g_desk_open = true;
    g_started_once = false;
    pthread_mutex_unlock(&g_mu);
}

void ish_linux_tray_shutdown(void) {
    bool join = false;
    pthread_t t;
    memset(&t, 0, sizeof t);
    pthread_mutex_lock(&g_mu);
    g_desk_open = false;
    g_started_once = false;
    atomic_store(&g_stop, true);
    if (g_running && g_wake_fd >= 0) signal_wake(g_wake_fd);
    if (g_joinable) {
        join = true;
        t = g_thread;
        g_joinable = false;
    }
    pthread_mutex_unlock(&g_mu);
    if (join) pthread_join(t, NULL);
    pthread_mutex_lock(&g_mu);
    if (!g_running) {
        g_has_host = false;
        g_dirty_icon = false;
        g_dirty_tip = false;
        g_dirty_menu = false;
    }
    pthread_mutex_unlock(&g_mu);
}

// --- Export for isocast_ui.MacDesktop (Linux only) ---

void ish_linux_tray_sync(const uint8_t *data, size_t len) {
    if (!data || len == 0 || len > TRAY_SPEC_MAX || memchr(data, 0, len)) return;
    TraySnap *next = malloc(sizeof *next);
    if (!next) return;
    if (!parse_spec(data, len, next)) { free(next); return; }

    bool join_old = false;
    pthread_t old_t;
    memset(&old_t, 0, sizeof old_t);
    pthread_mutex_lock(&g_mu);
    bool ci = (next->state != g_snap.state);
    bool ct = (strcmp(next->tooltip, g_snap.tooltip) != 0);
    bool cm = !menu_equal(next, &g_snap);
    if (ci || ct || cm) {
        uint32_t rev = g_snap.revision;
        if (cm) { rev++; if (rev == 0u) rev = 1u; }
        next->revision = rev;
        g_snap = *next;
        if (ci) g_dirty_icon = true;
        if (ct) g_dirty_tip = true;
        if (cm) g_dirty_menu = true;
        if (g_running && g_has_host && g_wake_fd >= 0) signal_wake(g_wake_fd);
    }
    start_worker_locked(&join_old, &old_t);
    pthread_mutex_unlock(&g_mu);
    if (join_old) pthread_join(old_t, NULL);
    free(next);
}
