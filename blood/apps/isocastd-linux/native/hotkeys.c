// Linux global hotkeys via org.freedesktop.portal.GlobalShortcuts.
// Loads libdbus-1.so.3 lazily at runtime via dlopen (zero DT_NEEDED entries,
// GLIBC_2.34-compatible). Runs all D-Bus I/O and unlimited dialog waits on a
// dedicated background worker thread so the control and media loops never block.

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

extern void iso_random(uint8_t *, size_t);
extern uint64_t blood_pw_now(void);

// libdbus-1 ABI (matches native/portal.c; zero compile-time header dependency).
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
    DBUS_MESSAGE_TYPE_METHOD_RETURN = 2,
    DBUS_MESSAGE_TYPE_ERROR = 3,
    DBUS_MESSAGE_TYPE_SIGNAL = 4,
    DBUS_TYPE_INVALID = 0,
    DBUS_TYPE_UINT32 = 'u',
    DBUS_TYPE_UINT64 = 't',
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
    void (*error_init)(DBusError *);
    void (*error_free)(DBusError *);
    dbus_bool_t (*error_is_set)(const DBusError *);
    DBusConnection *(*bus_get_private)(int, DBusError *);
    void (*connection_set_exit_on_disconnect)(DBusConnection *, dbus_bool_t);
    dbus_bool_t (*connection_get_is_connected)(DBusConnection *);
    dbus_bool_t (*connection_get_unix_fd)(DBusConnection *, int *);
    void (*connection_close)(DBusConnection *);
    void (*connection_unref)(DBusConnection *);
    void (*connection_flush)(DBusConnection *);
    const char *(*bus_get_unique_name)(DBusConnection *);
    DBusMessage *(*message_new_method_call)(const char *, const char *, const char *, const char *);
    void (*message_unref)(DBusMessage *);
    dbus_bool_t (*connection_send)(DBusConnection *, DBusMessage *, uint32_t *);
    const char *(*message_get_sender)(DBusMessage *);
    uint32_t (*message_get_reply_serial)(DBusMessage *);
    int (*message_get_type)(DBusMessage *);
    const char *(*message_get_interface)(DBusMessage *);
    const char *(*message_get_member)(DBusMessage *);
    const char *(*message_get_path)(DBusMessage *);
    const char *(*message_get_error_name)(DBusMessage *);
    dbus_bool_t (*connection_read_write)(DBusConnection *, int);
    DBusMessage *(*connection_pop_message)(DBusConnection *);
    dbus_bool_t (*message_iter_init)(DBusMessage *, DBusMessageIter *);
    void (*message_iter_init_append)(DBusMessage *, DBusMessageIter *);
    dbus_bool_t (*message_iter_open_container)(DBusMessageIter *, int, const char *, DBusMessageIter *);
    dbus_bool_t (*message_iter_close_container)(DBusMessageIter *, DBusMessageIter *);
    dbus_bool_t (*message_iter_append_basic)(DBusMessageIter *, int, const void *);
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
    void *sym_ = dlsym(db.lib, name); \
    if (!sym_) { dlclose(db.lib); db.lib = NULL; return; } \
    memcpy(&db.field, &sym_, sizeof(sym_)); \
} while (0)
    SYM(error_init, "dbus_error_init");
    SYM(error_free, "dbus_error_free");
    SYM(error_is_set, "dbus_error_is_set");
    SYM(bus_get_private, "dbus_bus_get_private");
    SYM(connection_set_exit_on_disconnect, "dbus_connection_set_exit_on_disconnect");
    SYM(connection_get_is_connected, "dbus_connection_get_is_connected");
    SYM(connection_get_unix_fd, "dbus_connection_get_unix_fd");
    SYM(connection_close, "dbus_connection_close");
    SYM(connection_unref, "dbus_connection_unref");
    SYM(connection_flush, "dbus_connection_flush");
    SYM(bus_get_unique_name, "dbus_bus_get_unique_name");
    SYM(message_new_method_call, "dbus_message_new_method_call");
    SYM(message_unref, "dbus_message_unref");
    SYM(connection_send, "dbus_connection_send");
    SYM(message_get_sender, "dbus_message_get_sender");
    SYM(message_get_reply_serial, "dbus_message_get_reply_serial");
    SYM(message_get_type, "dbus_message_get_type");
    SYM(message_get_interface, "dbus_message_get_interface");
    SYM(message_get_member, "dbus_message_get_member");
    SYM(message_get_path, "dbus_message_get_path");
    SYM(message_get_error_name, "dbus_message_get_error_name");
    SYM(connection_read_write, "dbus_connection_read_write");
    SYM(connection_pop_message, "dbus_connection_pop_message");
    SYM(message_iter_init, "dbus_message_iter_init");
    SYM(message_iter_init_append, "dbus_message_iter_init_append");
    SYM(message_iter_open_container, "dbus_message_iter_open_container");
    SYM(message_iter_close_container, "dbus_message_iter_close_container");
    SYM(message_iter_append_basic, "dbus_message_iter_append_basic");
    SYM(message_iter_next, "dbus_message_iter_next");
    SYM(message_iter_get_arg_type, "dbus_message_iter_get_arg_type");
    SYM(message_iter_get_basic, "dbus_message_iter_get_basic");
    SYM(message_iter_recurse, "dbus_message_iter_recurse");
#undef SYM
    db.ok = true;
}

static const char APP_ID[] = "dev.isocast.Isocast";
static const char *portal_app_id(void) {
    const char *hw = getenv("ISOCAST_HWTEST");
    return (hw && *hw) ? "dev.isocast.hwtest" : APP_ID;
}
static const char DBUS_NAME[] = "org.freedesktop.DBus";
static const char DBUS_PATH[] = "/org/freedesktop/DBus";
static const char PORTAL_NAME[] = "org.freedesktop.portal.Desktop";
static const char PORTAL_PATH[] = "/org/freedesktop/portal/desktop";
static const char REGISTRY_IFACE[] = "org.freedesktop.host.portal.Registry";
static const char SHORTCUTS_IFACE[] = "org.freedesktop.portal.GlobalShortcuts";
static const char REQUEST_IFACE[] = "org.freedesktop.portal.Request";
static const char SESSION_IFACE[] = "org.freedesktop.portal.Session";

static const char WAITING_MSG[] =
    "waiting for the desktop's GlobalShortcuts portal; focused input works meanwhile";
static const char DECLINED_MSG[] =
    "you declined the desktop's shortcut dialog; change a hotkey or restart Isocast to be asked again, or use focused input";
static const char ENDED_MSG[] =
    "the desktop's shortcut dialog ended without binding them (GNOME's Cancel ends it this way, as does a desktop error); change a hotkey or restart Isocast to be asked again, or use focused input";

enum {
    ISO_HK_MAX_KEYS = 256,
    ISO_HK_RING_CAP = 256,
    ISO_HK_WARN_CAP = 32,
    ANSWER_MS = 5000,
    CLOSE_MS = 2000,
};

typedef struct {
    char binding[128];
    char canonical[128];
    char trigger[128];
    bool hold;
    bool cover;
    bool cover_on;
} IsoLinuxKey;

typedef struct {
    char binding[128];
    uint64_t generation;
    uint64_t at_ticks;
    bool press;
} IsoLinuxEdge;

typedef struct {
    IsoLinuxEdge items[ISO_HK_RING_CAP];
    size_t head;
    size_t count;
} IsoLinuxRing;

typedef struct {
    uint64_t turn;
    uint64_t generation;
    size_t count;
    IsoLinuxKey keys[ISO_HK_MAX_KEYS];
} IsoLinuxReq;

typedef struct {
    char binding[128];
    bool global;
    bool has_warning;
    char warning[512];
} IsoLinuxReg;

typedef struct {
    char id[128];
    char trigger_desc[128];
} AssignedShortcut;

// JSON builder & scanner.
typedef struct {
    char *buf;
    size_t len;
    size_t cap;
    bool overflow;
} JsonBuf;

static void jb_init(JsonBuf *j, char *buf, size_t cap) {
    j->buf = buf; j->len = 0; j->cap = cap; j->overflow = false;
    if (cap > 0) buf[0] = '\0';
}

static void jb_raw(JsonBuf *j, const char *s, size_t n) {
    if (j->overflow || n + 1 > j->cap - j->len) { j->overflow = true; return; }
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

static void jb_regs(JsonBuf *j, const IsoLinuxReg *regs, size_t count) {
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

typedef struct { const char *s; size_t len; size_t pos; } JsonScan;

static void js_ws(JsonScan *p) {
    while (p->pos < p->len) {
        char c = p->s[p->pos];
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n') p->pos++;
        else break;
    }
}

static bool js_eat(JsonScan *p, char ch) {
    js_ws(p);
    if (p->pos < p->len && p->s[p->pos] == ch) { p->pos++; return true; }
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
    if (p->pos + 4 <= p->len && memcmp(p->s + p->pos, "true", 4) == 0) { p->pos += 4; *out = true; return true; }
    if (p->pos + 5 <= p->len && memcmp(p->s + p->pos, "false", 5) == 0) { p->pos += 5; *out = false; return true; }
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

static bool parse_linux_key(JsonScan *p, IsoLinuxKey *out) {
    memset(out, 0, sizeof(*out));
    if (!js_eat(p, '{')) return false;
    if (js_eat(p, '}')) return true;
    for (;;) {
        char field[32];
        if (!js_str(p, field, sizeof(field)) || !js_eat(p, ':')) return false;
        if (strcmp(field, "binding") == 0) { if (!js_str(p, out->binding, sizeof(out->binding))) return false; }
        else if (strcmp(field, "canonical") == 0) { if (!js_str(p, out->canonical, sizeof(out->canonical))) return false; }
        else if (strcmp(field, "trigger") == 0) { if (!js_str(p, out->trigger, sizeof(out->trigger))) return false; }
        else if (strcmp(field, "hold") == 0) { if (!js_bool(p, &out->hold)) return false; }
        else if (strcmp(field, "cover") == 0) { if (!js_bool(p, &out->cover)) return false; }
        else if (strcmp(field, "cover_on") == 0) { if (!js_bool(p, &out->cover_on)) return false; }
        else { if (!js_skip(p)) return false; }
        if (js_eat(p, ',')) continue;
        return js_eat(p, '}');
    }
}

static bool parse_linux_req(const uint8_t *json, size_t len, IsoLinuxReq *req) {
    memset(req, 0, sizeof(*req));
    JsonScan p = { (const char *)json, len, 0 };
    if (!js_eat(&p, '{')) return false;
    if (js_eat(&p, '}')) return true;
    for (;;) {
        char field[32];
        if (!js_str(&p, field, sizeof(field)) || !js_eat(&p, ':')) return false;
        if (strcmp(field, "generation") == 0) { if (!js_u64(&p, &req->generation)) return false; }
        else if (strcmp(field, "keys") == 0) {
            if (!js_eat(&p, '[')) return false;
            if (!js_eat(&p, ']')) {
                for (;;) {
                    IsoLinuxKey k;
                    if (!parse_linux_key(&p, &k)) return false;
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
static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_cv = PTHREAD_COND_INITIALIZER;
static pthread_cond_t g_exit_cv = PTHREAD_COND_INITIALIZER;
static int g_wake_pipe[2] = { -1, -1 };
static bool g_worker_started = false;
static bool g_worker_exited = false;
static pthread_t g_worker;

static bool g_dirty = false;
static bool g_shutdown = false;
static bool g_has_req = false;
static IsoLinuxReq g_pending_req;
static uint64_t g_turn = 0;
static uint64_t g_current_gen = 0;

static bool g_has_settled = false;
static uint64_t g_settled_gen = 0;
static bool g_settled_retryable = false;
static size_t g_settled_count = 0;
static IsoLinuxReg g_settled_regs[ISO_HK_MAX_KEYS];

static IsoLinuxRing g_urgent = {0};
static IsoLinuxRing g_ordinary = {0};
static bool g_urgent_overflow = false;
static bool g_pending_cover_on = false;
static bool g_overflow = false;
static char g_warnings[ISO_HK_WARN_CAP][384];
static size_t g_warn_count = 0;

static uint64_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static bool open_wake_pipe_locked(void) {
    if (g_wake_pipe[0] >= 0) return true;
    int fds[2];
    if (pipe(fds) != 0) return false;
    for (int i = 0; i < 2; ++i) {
        int fl = fcntl(fds[i], F_GETFL, 0);
        if (fl >= 0) (void)fcntl(fds[i], F_SETFL, fl | O_NONBLOCK);
        int fdfl = fcntl(fds[i], F_GETFD, 0);
        if (fdfl >= 0) (void)fcntl(fds[i], F_SETFD, fdfl | FD_CLOEXEC);
    }
    g_wake_pipe[0] = fds[0];
    g_wake_pipe[1] = fds[1];
    return true;
}

static void poke_worker_locked(void) {
    if (g_wake_pipe[1] >= 0) {
        uint8_t b = 1;
        ssize_t r = write(g_wake_pipe[1], &b, 1);
        (void)r;
    }
}

static void drain_wake_pipe(void) {
    if (g_wake_pipe[0] < 0) return;
    uint8_t buf[64];
    while (read(g_wake_pipe[0], buf, sizeof(buf)) > 0) {}
}

static bool turn_cancelled(uint64_t turn) {
    pthread_mutex_lock(&g_mu);
    bool c = g_shutdown || g_turn != turn;
    pthread_mutex_unlock(&g_mu);
    return c;
}

static void wake_waiter_locked(void) {
    g_dirty = true;
    pthread_cond_broadcast(&g_cv);
}

static void push_edge(const char *binding, uint64_t generation, bool press, bool cover, bool cover_on) {
    uint64_t at_ticks = blood_pw_now();
    pthread_mutex_lock(&g_mu);
    bool is_live_cover_on = press && cover_on && generation == g_current_gen;
    IsoLinuxRing *ring = cover ? &g_urgent : &g_ordinary;
    if (ring->count >= ISO_HK_RING_CAP) {
        if (cover) {
            if (is_live_cover_on) g_pending_cover_on = true;
            g_urgent_overflow = true;
        } else {
            g_overflow = true;
        }
    } else {
        size_t idx = (ring->head + ring->count) % ISO_HK_RING_CAP;
        IsoLinuxEdge *slot = &ring->items[idx];
        snprintf(slot->binding, sizeof(slot->binding), "%s", binding);
        slot->generation = generation;
        slot->at_ticks = at_ticks;
        slot->press = press;
        ring->count += 1;
    }
    wake_waiter_locked();
    pthread_mutex_unlock(&g_mu);
}

static void push_warning(const char *msg) {
    pthread_mutex_lock(&g_mu);
    if (g_warn_count < ISO_HK_WARN_CAP) {
        snprintf(g_warnings[g_warn_count++], sizeof(g_warnings[0]), "%s", msg);
    }
    wake_waiter_locked();
    pthread_mutex_unlock(&g_mu);
}

static void publish_settled(uint64_t turn, uint64_t generation, bool retryable, const IsoLinuxReg *regs, size_t count) {
    pthread_mutex_lock(&g_mu);
    if (g_turn == turn && !g_shutdown) {
        g_has_settled = true;
        g_settled_gen = generation;
        g_settled_retryable = retryable;
        g_settled_count = count;
        if (count > 0) memcpy(g_settled_regs, regs, count * sizeof(IsoLinuxReg));
        wake_waiter_locked();
    }
    pthread_mutex_unlock(&g_mu);
}

static void make_token(char *out, size_t cap, const char *prefix) {
    uint8_t rnd[8];
    iso_random(rnd, sizeof(rnd));
    static const char hex[] = "0123456789abcdef";
    char tail[17];
    for (int i = 0; i < 8; ++i) {
        tail[i * 2] = hex[(rnd[i] >> 4) & 0xf];
        tail[i * 2 + 1] = hex[rnd[i] & 0xf];
    }
    tail[16] = '\0';
    snprintf(out, cap, "%s_%s", prefix, tail);
}

static bool append_dict_str(DBusMessageIter *dict, const char *k, const char *v) {
    DBusMessageIter ent, var;
    if (!db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &ent)) return false;
    if (!db.message_iter_append_basic(&ent, DBUS_TYPE_STRING, &k)) return false;
    if (!db.message_iter_open_container(&ent, DBUS_TYPE_VARIANT, "s", &var)) return false;
    if (!db.message_iter_append_basic(&var, DBUS_TYPE_STRING, &v)) return false;
    if (!db.message_iter_close_container(&ent, &var)) return false;
    return db.message_iter_close_container(dict, &ent) != 0;
}

// Pop next D-Bus message with optional deadline (deadline_ms == 0 means no timeout).
// Returns: 1 = got message (*out_msg set), 0 = timeout, -1 = cancelled, -2 = disconnected.
static int next_dbus_msg(DBusConnection *conn, uint64_t turn, uint64_t deadline_ms, DBusMessage **out_msg) {
    *out_msg = NULL;
    for (;;) {
        if (turn_cancelled(turn)) return -1;
        DBusMessage *m = db.connection_pop_message(conn);
        if (m) { *out_msg = m; return 1; }
        (void)db.connection_read_write(conn, 0);
        m = db.connection_pop_message(conn);
        if (m) { *out_msg = m; return 1; }
        if (!db.connection_get_is_connected(conn)) return -2;

        int wait_ms = -1;
        if (deadline_ms != 0) {
            uint64_t now = now_ms();
            if (now >= deadline_ms) return 0;
            uint64_t rem = deadline_ms - now;
            wait_ms = rem > 60000u ? 60000 : (int)rem;
        }
        int fd = -1;
        if (!db.connection_get_unix_fd(conn, &fd) || fd < 0) return -2;
        struct pollfd fds[2];
        fds[0].fd = fd; fds[0].events = POLLIN; fds[0].revents = 0;
        fds[1].fd = g_wake_pipe[0]; fds[1].events = POLLIN; fds[1].revents = 0;
        int rc = poll(fds, g_wake_pipe[0] >= 0 ? 2 : 1, wait_ms);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return -2;
        }
        if (rc == 0) return 0;
        if (fds[1].revents & POLLIN) {
            drain_wake_pipe();
            if (turn_cancelled(turn)) return -1;
        }
    }
}

static bool extract_dbus_error(DBusMessage *reply, char *err_name, size_t ncap, char *err_msg, size_t mcap) {
    const char *en = db.message_get_error_name(reply);
    snprintf(err_name, ncap, "%s", en ? en : "org.freedesktop.DBus.Error.Failed");
    err_msg[0] = '\0';
    DBusMessageIter it;
    if (db.message_iter_init(reply, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
        const char *s = NULL;
        db.message_iter_get_basic(&it, &s);
        if (s) snprintf(err_msg, mcap, "%s", s);
    }
    return true;
}

// Send a method call and wait for its METHOD_RETURN or ERROR reply, buffering
// no other signals (only used before signals matter, or discards unrelated ones).
// Returns: 1 = METHOD_RETURN (*out_reply set), 2 = ERROR (*out_reply set),
//          0 = timeout, -1 = cancelled, -2 = transport error.
static int call_dbus_sync(
    DBusConnection *conn, uint64_t turn, DBusMessage *call, uint64_t timeout_ms,
    DBusMessage **out_reply, const char *watch_owner, const char *watch_session,
    bool *saw_closed, bool *saw_owner_lost,
    char *early_resp_path, bool *got_early_resp, DBusMessage **early_resp_msg
) {
    *out_reply = NULL;
    uint32_t serial = 0;
    if (!db.connection_send(conn, call, &serial) || serial == 0) return -2;
    db.connection_flush(conn);
    uint64_t deadline = now_ms() + timeout_ms;
    for (;;) {
        DBusMessage *m = NULL;
        int rc = next_dbus_msg(conn, turn, deadline, &m);
        if (rc <= 0) return rc;
        int t = db.message_get_type(m);
        if ((t == DBUS_MESSAGE_TYPE_METHOD_RETURN || t == DBUS_MESSAGE_TYPE_ERROR) &&
            db.message_get_reply_serial(m) == serial) {
            *out_reply = m;
            return t == DBUS_MESSAGE_TYPE_METHOD_RETURN ? 1 : 2;
        }
        if (t == DBUS_MESSAGE_TYPE_SIGNAL) {
            const char *iface = db.message_get_interface(m);
            const char *member = db.message_get_member(m);
            const char *path = db.message_get_path(m);
            const char *sender = db.message_get_sender(m);
            if (early_resp_path && early_resp_path[0] && got_early_resp && early_resp_msg &&
                !*got_early_resp && iface && member && path &&
                strcmp(iface, REQUEST_IFACE) == 0 && strcmp(member, "Response") == 0 &&
                strcmp(path, early_resp_path) == 0 &&
                (!watch_owner || !watch_owner[0] || (sender && strcmp(sender, watch_owner) == 0))) {
                *got_early_resp = true;
                *early_resp_msg = m;
                continue;
            }
            if (watch_session && watch_session[0] && saw_closed && iface && member && path &&
                strcmp(iface, SESSION_IFACE) == 0 && strcmp(member, "Closed") == 0 &&
                strcmp(path, watch_session) == 0 &&
                (!watch_owner || !watch_owner[0] || (sender && strcmp(sender, watch_owner) == 0))) {
                *saw_closed = true;
            }
            if (watch_owner && watch_owner[0] && saw_owner_lost && iface && member &&
                strcmp(iface, DBUS_NAME) == 0 && strcmp(member, "NameOwnerChanged") == 0) {
                DBusMessageIter it;
                if (db.message_iter_init(m, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                    const char *name = NULL, *old_own = NULL;
                    db.message_iter_get_basic(&it, &name);
                    if (name && strcmp(name, PORTAL_NAME) == 0 && db.message_iter_next(&it) &&
                        db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
                        db.message_iter_get_basic(&it, &old_own);
                        if (old_own && strcmp(old_own, watch_owner) == 0) *saw_owner_lost = true;
                    }
                }
            }
        }
        db.message_unref(m);
    }
}

static int add_match_rule(DBusConnection *conn, uint64_t turn, const char *rule) {
    DBusMessage *call = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "AddMatch");
    if (!call) return -2;
    DBusMessageIter it;
    db.message_iter_init_append(call, &it);
    if (!db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &rule)) {
        db.message_unref(call);
        return -2;
    }
    DBusMessage *reply = NULL;
    int rc = call_dbus_sync(conn, turn, call, ANSWER_MS, &reply, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
    db.message_unref(call);
    if (reply) db.message_unref(reply);
    return rc;
}

static void close_portal_session(DBusConnection *conn, const char *owner, const char *session_path) {
    if (!conn || !session_path || !session_path[0]) return;
    const char *dest = (owner && owner[0]) ? owner : PORTAL_NAME;
    DBusMessage *call = db.message_new_method_call(dest, session_path, SESSION_IFACE, "Close");
    if (!call) return;
    uint32_t serial = 0;
    if (db.connection_send(conn, call, &serial) && serial != 0) {
        db.connection_flush(conn);
        uint64_t deadline = now_ms() + CLOSE_MS;
        while (now_ms() < deadline) {
            DBusMessage *m = db.connection_pop_message(conn);
            if (!m) {
                (void)db.connection_read_write(conn, 50);
                m = db.connection_pop_message(conn);
            }
            if (!m) {
                if (!db.connection_get_is_connected(conn)) break;
                continue;
            }
            int t = db.message_get_type(m);
            bool done = (t == DBUS_MESSAGE_TYPE_METHOD_RETURN || t == DBUS_MESSAGE_TYPE_ERROR) &&
                db.message_get_reply_serial(m) == serial;
            db.message_unref(m);
            if (done) break;
        }
    }
    db.message_unref(call);
}

static bool parse_create_session_response(DBusMessage *msg, uint32_t *out_code, char *sess_path, size_t cap) {
    DBusMessageIter it;
    if (!db.message_iter_init(msg, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_UINT32) return false;
    db.message_iter_get_basic(&it, out_code);
    sess_path[0] = '\0';
    if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) return true;
    DBusMessageIter dict;
    db.message_iter_recurse(&it, &dict);
    while (db.message_iter_get_arg_type(&dict) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter ent, var;
        db.message_iter_recurse(&dict, &ent);
        if (db.message_iter_get_arg_type(&ent) == DBUS_TYPE_STRING) {
            const char *k = NULL;
            db.message_iter_get_basic(&ent, &k);
            if (k && strcmp(k, "session_handle") == 0 && db.message_iter_next(&ent) &&
                db.message_iter_get_arg_type(&ent) == DBUS_TYPE_VARIANT) {
                db.message_iter_recurse(&ent, &var);
                int vt = db.message_iter_get_arg_type(&var);
                if (vt == DBUS_TYPE_STRING || vt == DBUS_TYPE_OBJECT_PATH) {
                    const char *v = NULL;
                    db.message_iter_get_basic(&var, &v);
                    if (v) snprintf(sess_path, cap, "%s", v);
                }
            }
        }
        db.message_iter_next(&dict);
    }
    return true;
}

static bool parse_bind_response(DBusMessage *msg, uint32_t *out_code, AssignedShortcut *assigned, size_t *out_count) {
    *out_count = 0;
    DBusMessageIter it;
    if (!db.message_iter_init(msg, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_UINT32) return false;
    db.message_iter_get_basic(&it, out_code);
    if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) return true;
    DBusMessageIter dict;
    db.message_iter_recurse(&it, &dict);
    while (db.message_iter_get_arg_type(&dict) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter ent, var;
        db.message_iter_recurse(&dict, &ent);
        if (db.message_iter_get_arg_type(&ent) == DBUS_TYPE_STRING) {
            const char *k = NULL;
            db.message_iter_get_basic(&ent, &k);
            if (k && strcmp(k, "shortcuts") == 0 && db.message_iter_next(&ent) &&
                db.message_iter_get_arg_type(&ent) == DBUS_TYPE_VARIANT) {
                db.message_iter_recurse(&ent, &var);
                if (db.message_iter_get_arg_type(&var) == DBUS_TYPE_ARRAY) {
                    DBusMessageIter arr;
                    db.message_iter_recurse(&var, &arr);
                    while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_STRUCT && *out_count < ISO_HK_MAX_KEYS) {
                        DBusMessageIter st;
                        db.message_iter_recurse(&arr, &st);
                        if (db.message_iter_get_arg_type(&st) == DBUS_TYPE_STRING) {
                            const char *sid = NULL;
                            db.message_iter_get_basic(&st, &sid);
                            AssignedShortcut *as = &assigned[*out_count];
                            memset(as, 0, sizeof(*as));
                            snprintf(as->id, sizeof(as->id), "%s", sid ? sid : "");
                            if (db.message_iter_next(&st) && db.message_iter_get_arg_type(&st) == DBUS_TYPE_ARRAY) {
                                DBusMessageIter props;
                                db.message_iter_recurse(&st, &props);
                                while (db.message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY) {
                                    DBusMessageIter pe, pv;
                                    db.message_iter_recurse(&props, &pe);
                                    if (db.message_iter_get_arg_type(&pe) == DBUS_TYPE_STRING) {
                                        const char *pk = NULL;
                                        db.message_iter_get_basic(&pe, &pk);
                                        if (pk && strcmp(pk, "trigger_description") == 0 && db.message_iter_next(&pe) &&
                                            db.message_iter_get_arg_type(&pe) == DBUS_TYPE_VARIANT) {
                                            db.message_iter_recurse(&pe, &pv);
                                            if (db.message_iter_get_arg_type(&pv) == DBUS_TYPE_STRING) {
                                                const char *td = NULL;
                                                db.message_iter_get_basic(&pv, &td);
                                                if (td) snprintf(as->trigger_desc, sizeof(as->trigger_desc), "%s", td);
                                            }
                                        }
                                    }
                                    db.message_iter_next(&props);
                                }
                            }
                            *out_count += 1;
                        }
                        db.message_iter_next(&arr);
                    }
                }
            }
        }
        db.message_iter_next(&dict);
    }
    return true;
}

static void fill_focused_regs(const IsoLinuxReq *req, IsoLinuxReg *regs, const char *warning) {
    for (size_t i = 0; i < req->count; ++i) {
        memset(&regs[i], 0, sizeof(regs[i]));
        snprintf(regs[i].binding, sizeof(regs[i].binding), "%s", req->keys[i].binding);
        regs[i].global = false;
        regs[i].has_warning = true;
        snprintf(regs[i].warning, sizeof(regs[i].warning), "%s", warning);
    }
}

static void fill_unavailable_regs(const IsoLinuxReq *req, IsoLinuxReg *regs, const char *detail, bool unregistered_note) {
    char msg[512];
    if (unregistered_note) {
        snprintf(msg, sizeof(msg),
            "the desktop's GlobalShortcuts portal is unavailable (this xdg-desktop-portal has no %s (added in 1.19), so it couldn't register app id %s: %.240s); use focused input",
            REGISTRY_IFACE, portal_app_id(), detail);
    } else {
        snprintf(msg, sizeof(msg),
            "the desktop's GlobalShortcuts portal is unavailable (%.380s); use focused input",
            detail);
    }
    fill_focused_regs(req, regs, msg);
}

static const IsoLinuxKey *find_req_key(const IsoLinuxReq *req, const char *binding) {
    for (size_t i = 0; i < req->count; ++i) {
        if (strcmp(req->keys[i].binding, binding) == 0) return &req->keys[i];
    }
    return NULL;
}

static void run_portal_session(const IsoLinuxReq *req) {
    IsoLinuxReg *regs = (IsoLinuxReg *)calloc(ISO_HK_MAX_KEYS, sizeof(IsoLinuxReg));
    AssignedShortcut *assigned = (AssignedShortcut *)calloc(ISO_HK_MAX_KEYS, sizeof(AssignedShortcut));
    if (!regs || !assigned) { free(regs); free(assigned); return; }

    pthread_once(&g_db_once, load_dbus);
    if (!db.ok) {
        fill_unavailable_regs(req, regs, "libdbus-1.so.3 unavailable", false);
        publish_settled(req->turn, req->generation, true, regs, req->count);
        free(regs); free(assigned);
        return;
    }

    DBusError err;
    db.error_init(&err);
    DBusConnection *conn = db.bus_get_private(DBUS_BUS_SESSION, &err);
    if (!conn || db.error_is_set(&err)) {
        char detail[256];
        snprintf(detail, sizeof(detail), "%s: %s",
            err.name ? err.name : "session bus",
            err.message ? err.message : "cannot connect");
        db.error_free(&err);
        if (conn) { db.connection_close(conn); db.connection_unref(conn); }
        fill_unavailable_regs(req, regs, detail, false);
        publish_settled(req->turn, req->generation, true, regs, req->count);
        free(regs); free(assigned);
        return;
    }
    db.error_free(&err);
    db.connection_set_exit_on_disconnect(conn, 0);

    bool registered = false;
    bool sandboxed = (access("/.flatpak-info", F_OK) == 0) || (getenv("SNAP") && getenv("SNAP")[0]);
    if (sandboxed) {
        registered = true;
    } else {
        DBusMessage *call = db.message_new_method_call(PORTAL_NAME, PORTAL_PATH, REGISTRY_IFACE, "Register");
        if (!call) goto transport_fail;
        DBusMessageIter it, opts;
        const char *appid = portal_app_id();
        db.message_iter_init_append(call, &it);
        if (!db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &appid) ||
            !db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opts) ||
            !db.message_iter_close_container(&it, &opts)) {
            db.message_unref(call);
            goto transport_fail;
        }
        DBusMessage *reply = NULL;
        int rc = call_dbus_sync(conn, req->turn, call, ANSWER_MS, &reply, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
        db.message_unref(call);
        if (rc == -1) { if (reply) db.message_unref(reply); goto cancelled; }
        if (rc == 0) {
            fill_unavailable_regs(req, regs, "it did not answer within 5 s", false);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        if (rc == -2) goto transport_fail;
        if (rc == 1) {
            registered = true;
            db.message_unref(reply);
        } else {
            char en[128], em[256];
            extract_dbus_error(reply, en, sizeof(en), em, sizeof(em));
            db.message_unref(reply);
            if (strcmp(en, "org.freedesktop.DBus.Error.UnknownMethod") == 0 ||
                strcmp(en, "org.freedesktop.DBus.Error.UnknownInterface") == 0) {
                registered = false;
            } else if (strcmp(en, "org.freedesktop.DBus.Error.ServiceUnknown") == 0 ||
                       strcmp(en, "org.freedesktop.DBus.Error.NameHasNoOwner") == 0) {
                char detail[400];
                snprintf(detail, sizeof(detail), "%.120s: %.240s", en, em);
                fill_unavailable_regs(req, regs, detail, false);
                publish_settled(req->turn, req->generation, true, regs, req->count);
                goto done;
            } else {
                char detail[512];
                snprintf(detail, sizeof(detail),
                    "register app id %s: install its desktop entry with packaging/linux/install.sh, or scripts/linux-dev-install.sh for a development build (%.100s: %.160s)",
                    portal_app_id(), en, em);
                fill_unavailable_regs(req, regs, detail, false);
                publish_settled(req->turn, req->generation, true, regs, req->count);
                goto done;
            }
        }
    }

    // Subscribe to NameOwnerChanged and Request.Response before CreateSession.
    {
        char rule[384];
        snprintf(rule, sizeof(rule),
            "type='signal',sender='%s',interface='%s',path='%s',member='NameOwnerChanged',arg0='%s'",
            DBUS_NAME, DBUS_NAME, DBUS_PATH, PORTAL_NAME);
        int rc = add_match_rule(conn, req->turn, rule);
        if (rc == -1) goto cancelled;
        if (rc != 1) goto transport_fail;

        snprintf(rule, sizeof(rule),
            "type='signal',interface='%s',member='Response'", REQUEST_IFACE);
        rc = add_match_rule(conn, req->turn, rule);
        if (rc == -1) goto cancelled;
        if (rc != 1) goto transport_fail;
    }

    // GetNameOwner for org.freedesktop.portal.Desktop.
    char portal_owner[128] = {0};
    {
        DBusMessage *call = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "GetNameOwner");
        if (!call) goto transport_fail;
        DBusMessageIter it;
        const char *pname = PORTAL_NAME;
        db.message_iter_init_append(call, &it);
        db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &pname);
        DBusMessage *reply = NULL;
        int rc = call_dbus_sync(conn, req->turn, call, ANSWER_MS, &reply, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
        db.message_unref(call);
        if (rc == -1) { if (reply) db.message_unref(reply); goto cancelled; }
        if (rc == 0) {
            fill_unavailable_regs(req, regs, "it did not answer within 5 s", !registered);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        if (rc != 1) {
            char en[128] = "portal", em[256] = "unavailable";
            if (reply) { extract_dbus_error(reply, en, sizeof(en), em, sizeof(em)); db.message_unref(reply); }
            char detail[400];
            snprintf(detail, sizeof(detail), "%.120s: %.240s", en, em);
            bool no_portal = strcmp(en, "org.freedesktop.DBus.Error.NameHasNoOwner") == 0;
            fill_unavailable_regs(req, regs, detail, !registered && !no_portal);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        DBusMessageIter ri;
        if (db.message_iter_init(reply, &ri) && db.message_iter_get_arg_type(&ri) == DBUS_TYPE_STRING) {
            const char *own = NULL;
            db.message_iter_get_basic(&ri, &own);
            if (own) snprintf(portal_owner, sizeof(portal_owner), "%s", own);
        }
        db.message_unref(reply);
        if (!portal_owner[0]) goto transport_fail;
    }

    // Build expected request path prefix from unique name.
    char sender_clean[128] = {0};
    {
        const char *u = db.bus_get_unique_name(conn);
        if (!u) goto transport_fail;
        if (*u == ':') u++;
        size_t w = 0;
        for (; *u && w + 1 < sizeof(sender_clean); ++u) {
            sender_clean[w++] = (*u == '.') ? '_' : *u;
        }
        sender_clean[w] = '\0';
    }

    // CreateSession.
    char session_path[256] = {0};
    {
        char req_tok[64], sess_tok[64], expected_req[320];
        make_token(req_tok, sizeof(req_tok), "iso_hk");
        make_token(sess_tok, sizeof(sess_tok), "iso_hks");
        snprintf(expected_req, sizeof(expected_req),
            "/org/freedesktop/portal/desktop/request/%.120s/%.60s", sender_clean, req_tok);

        DBusMessage *call = db.message_new_method_call(PORTAL_NAME, PORTAL_PATH, SHORTCUTS_IFACE, "CreateSession");
        if (!call) goto transport_fail;
        DBusMessageIter it, opts;
        db.message_iter_init_append(call, &it);
        if (!db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opts) ||
            !append_dict_str(&opts, "handle_token", req_tok) ||
            !append_dict_str(&opts, "session_handle_token", sess_tok) ||
            !db.message_iter_close_container(&it, &opts)) {
            db.message_unref(call);
            goto transport_fail;
        }
        DBusMessage *reply = NULL;
        bool got_early = false;
        DBusMessage *early_msg = NULL;
        int rc = call_dbus_sync(conn, req->turn, call, ANSWER_MS, &reply,
            portal_owner, NULL, NULL, NULL, expected_req, &got_early, &early_msg);
        db.message_unref(call);
        if (rc == -1) {
            if (reply) db.message_unref(reply);
            if (early_msg) db.message_unref(early_msg);
            goto cancelled;
        }
        if (rc == 0) {
            if (early_msg) db.message_unref(early_msg);
            fill_unavailable_regs(req, regs, "it did not answer within 5 s", !registered);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        if (rc != 1) {
            char en[128] = "CreateSession", em[256] = "failed";
            if (reply) { extract_dbus_error(reply, en, sizeof(en), em, sizeof(em)); db.message_unref(reply); }
            if (early_msg) db.message_unref(early_msg);
            char detail[400];
            snprintf(detail, sizeof(detail), "%.120s: %.240s", en, em);
            bool not_found = strcmp(en, "org.freedesktop.DBus.Error.UnknownInterface") == 0 ||
                strcmp(en, "org.freedesktop.DBus.Error.UnknownMethod") == 0 ||
                strcmp(en, "org.freedesktop.DBus.Error.ServiceUnknown") == 0;
            fill_unavailable_regs(req, regs, detail, !registered && !not_found);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        char req_path[320] = {0};
        DBusMessageIter ri;
        if (db.message_iter_init(reply, &ri) &&
            (db.message_iter_get_arg_type(&ri) == DBUS_TYPE_OBJECT_PATH ||
             db.message_iter_get_arg_type(&ri) == DBUS_TYPE_STRING)) {
            const char *rp = NULL;
            db.message_iter_get_basic(&ri, &rp);
            if (rp) snprintf(req_path, sizeof(req_path), "%s", rp);
        }
        db.message_unref(reply);
        if (!req_path[0]) snprintf(req_path, sizeof(req_path), "%s", expected_req);

        DBusMessage *resp = NULL;
        if (got_early && early_msg && strcmp(req_path, expected_req) == 0) {
            resp = early_msg;
            early_msg = NULL;
        } else {
            if (early_msg) { db.message_unref(early_msg); early_msg = NULL; }
            uint64_t deadline = now_ms() + ANSWER_MS;
            for (;;) {
                DBusMessage *m = NULL;
                int mrc = next_dbus_msg(conn, req->turn, deadline, &m);
                if (mrc == -1) goto cancelled;
                if (mrc == 0) {
                    fill_unavailable_regs(req, regs, "it did not answer within 5 s", !registered);
                    publish_settled(req->turn, req->generation, true, regs, req->count);
                    goto done;
                }
                if (mrc < 0) goto transport_fail;
                if (db.message_get_type(m) == DBUS_MESSAGE_TYPE_SIGNAL) {
                    const char *iface = db.message_get_interface(m);
                    const char *member = db.message_get_member(m);
                    const char *path = db.message_get_path(m);
                    const char *sender = db.message_get_sender(m);
                    if (iface && member && path && sender &&
                        strcmp(sender, portal_owner) == 0 &&
                        strcmp(iface, REQUEST_IFACE) == 0 &&
                        strcmp(member, "Response") == 0 &&
                        strcmp(path, req_path) == 0) {
                        resp = m;
                        break;
                    }
                }
                db.message_unref(m);
            }
        }
        uint32_t code = 2;
        bool ok = parse_create_session_response(resp, &code, session_path, sizeof(session_path));
        db.message_unref(resp);
        if (!ok || code != 0 || !session_path[0]) {
            fill_unavailable_regs(req, regs, "CreateSession did not return a session handle", !registered);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
    }

    // Subscribe to Session.Closed and GlobalShortcuts signals (one stream!) before BindShortcuts.
    {
        char rule[512];
        snprintf(rule, sizeof(rule),
            "type='signal',sender='%.120s',interface='%s',path='%.240s',member='Closed'",
            portal_owner, SESSION_IFACE, session_path);
        int rc = add_match_rule(conn, req->turn, rule);
        if (rc == -1) { close_portal_session(conn, portal_owner, session_path); goto cancelled; }
        if (rc != 1) { close_portal_session(conn, portal_owner, session_path); goto transport_fail; }

        snprintf(rule, sizeof(rule),
            "type='signal',sender='%s',interface='%s',path='%s'",
            portal_owner, SHORTCUTS_IFACE, PORTAL_PATH);
        rc = add_match_rule(conn, req->turn, rule);
        if (rc == -1) { close_portal_session(conn, portal_owner, session_path); goto cancelled; }
        if (rc != 1) { close_portal_session(conn, portal_owner, session_path); goto transport_fail; }
    }

    // BindShortcuts: waits indefinitely on desktop dialog, instantly cancellable.
    size_t assigned_count = 0;
    {
        char bind_tok[64], expected_req[320];
        make_token(bind_tok, sizeof(bind_tok), "iso_bind");
        snprintf(expected_req, sizeof(expected_req),
            "/org/freedesktop/portal/desktop/request/%.120s/%.60s", sender_clean, bind_tok);

        DBusMessage *call = db.message_new_method_call(PORTAL_NAME, PORTAL_PATH, SHORTCUTS_IFACE, "BindShortcuts");
        if (!call) { close_portal_session(conn, portal_owner, session_path); goto transport_fail; }
        DBusMessageIter it, arr, opts;
        const char *spath = session_path;
        const char *parent = "";
        db.message_iter_init_append(call, &it);
        if (!db.message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &spath) ||
            !db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "(sa{sv})", &arr)) {
            db.message_unref(call);
            close_portal_session(conn, portal_owner, session_path);
            goto transport_fail;
        }
        for (size_t i = 0; i < req->count; ++i) {
            DBusMessageIter st, sdict;
            const char *bid = req->keys[i].binding;
            char desc[160];
            snprintf(desc, sizeof(desc), "Isocast: %s", req->keys[i].binding);
            if (!db.message_iter_open_container(&arr, DBUS_TYPE_STRUCT, NULL, &st) ||
                !db.message_iter_append_basic(&st, DBUS_TYPE_STRING, &bid) ||
                !db.message_iter_open_container(&st, DBUS_TYPE_ARRAY, "{sv}", &sdict) ||
                !append_dict_str(&sdict, "description", desc) ||
                !append_dict_str(&sdict, "preferred_trigger", req->keys[i].trigger) ||
                !db.message_iter_close_container(&st, &sdict) ||
                !db.message_iter_close_container(&arr, &st)) {
                db.message_unref(call);
                close_portal_session(conn, portal_owner, session_path);
                goto transport_fail;
            }
        }
        if (!db.message_iter_close_container(&it, &arr) ||
            !db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent) ||
            !db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opts) ||
            !append_dict_str(&opts, "handle_token", bind_tok) ||
            !db.message_iter_close_container(&it, &opts)) {
            db.message_unref(call);
            close_portal_session(conn, portal_owner, session_path);
            goto transport_fail;
        }

        DBusMessage *reply = NULL;
        bool saw_closed = false, saw_owner_lost = false, got_early = false;
        DBusMessage *early_msg = NULL;
        int rc = call_dbus_sync(conn, req->turn, call, ANSWER_MS, &reply,
            portal_owner, session_path, &saw_closed, &saw_owner_lost,
            expected_req, &got_early, &early_msg);
        db.message_unref(call);
        if (rc == -1) {
            if (reply) db.message_unref(reply);
            if (early_msg) db.message_unref(early_msg);
            close_portal_session(conn, portal_owner, session_path);
            goto cancelled;
        }
        if (rc != 1) {
            char en[128] = "BindShortcuts", em[256] = "failed";
            if (reply) { extract_dbus_error(reply, en, sizeof(en), em, sizeof(em)); db.message_unref(reply); }
            if (early_msg) db.message_unref(early_msg);
            close_portal_session(conn, portal_owner, session_path);
            char detail[400];
            snprintf(detail, sizeof(detail), "%.120s: %.240s", en, em);
            fill_unavailable_regs(req, regs, detail, !registered);
            publish_settled(req->turn, req->generation, true, regs, req->count);
            goto done;
        }
        char req_path[320] = {0};
        DBusMessageIter ri;
        if (db.message_iter_init(reply, &ri) &&
            (db.message_iter_get_arg_type(&ri) == DBUS_TYPE_OBJECT_PATH ||
             db.message_iter_get_arg_type(&ri) == DBUS_TYPE_STRING)) {
            const char *rp = NULL;
            db.message_iter_get_basic(&ri, &rp);
            if (rp) snprintf(req_path, sizeof(req_path), "%s", rp);
        }
        db.message_unref(reply);
        if (!req_path[0]) snprintf(req_path, sizeof(req_path), "%s", expected_req);

        DBusMessage *resp = NULL;
        if (got_early && early_msg && strcmp(req_path, expected_req) == 0) {
            resp = early_msg;
            early_msg = NULL;
        } else {
            if (early_msg) { db.message_unref(early_msg); early_msg = NULL; }
            for (;;) {
                if (saw_closed || saw_owner_lost) {
                    close_portal_session(conn, portal_owner, session_path);
                    fill_unavailable_regs(req, regs,
                        saw_closed ? "portal closed the shortcut session" : "desktop portal exited or restarted",
                        !registered);
                    publish_settled(req->turn, req->generation, true, regs, req->count);
                    goto done;
                }
                DBusMessage *m = NULL;
                int mrc = next_dbus_msg(conn, req->turn, 0 /* no timeout: user dialog */, &m);
                if (mrc == -1) {
                    close_portal_session(conn, portal_owner, session_path);
                    goto cancelled;
                }
                if (mrc < 0) {
                    close_portal_session(conn, portal_owner, session_path);
                    goto transport_fail;
                }
                if (db.message_get_type(m) == DBUS_MESSAGE_TYPE_SIGNAL) {
                    const char *iface = db.message_get_interface(m);
                    const char *member = db.message_get_member(m);
                    const char *path = db.message_get_path(m);
                    const char *sender = db.message_get_sender(m);
                    if (iface && member && path && sender &&
                        strcmp(sender, portal_owner) == 0 &&
                        strcmp(iface, REQUEST_IFACE) == 0 &&
                        strcmp(member, "Response") == 0 &&
                        strcmp(path, req_path) == 0) {
                        resp = m;
                        break;
                    }
                    if (iface && member && path && sender &&
                        strcmp(sender, portal_owner) == 0 &&
                        strcmp(iface, SESSION_IFACE) == 0 &&
                        strcmp(member, "Closed") == 0 &&
                        strcmp(path, session_path) == 0) {
                        saw_closed = true;
                    }
                    if (iface && member &&
                        strcmp(iface, DBUS_NAME) == 0 &&
                        strcmp(member, "NameOwnerChanged") == 0) {
                        DBusMessageIter ni;
                        if (db.message_iter_init(m, &ni) && db.message_iter_get_arg_type(&ni) == DBUS_TYPE_STRING) {
                            const char *name = NULL, *old_own = NULL;
                            db.message_iter_get_basic(&ni, &name);
                            if (name && strcmp(name, PORTAL_NAME) == 0 && db.message_iter_next(&ni) &&
                                db.message_iter_get_arg_type(&ni) == DBUS_TYPE_STRING) {
                                db.message_iter_get_basic(&ni, &old_own);
                                if (old_own && strcmp(old_own, portal_owner) == 0) saw_owner_lost = true;
                            }
                        }
                    }
                }
                db.message_unref(m);
            }
        }
        uint32_t code = 2;
        (void)parse_bind_response(resp, &code, assigned, &assigned_count);
        db.message_unref(resp);

        if (code == 1) {
            close_portal_session(conn, portal_owner, session_path);
            fill_focused_regs(req, regs, DECLINED_MSG);
            publish_settled(req->turn, req->generation, false, regs, req->count);
            goto done;
        }
        if (code != 0) {
            close_portal_session(conn, portal_owner, session_path);
            fill_focused_regs(req, regs, ENDED_MSG);
            publish_settled(req->turn, req->generation, false, regs, req->count);
            goto done;
        }
    }

    // Build settled registrations matching Rust registrations().
    for (size_t i = 0; i < req->count; ++i) {
        IsoLinuxReg *r = &regs[i];
        memset(r, 0, sizeof(*r));
        snprintf(r->binding, sizeof(r->binding), "%s", req->keys[i].binding);
        const AssignedShortcut *found = NULL;
        for (size_t j = 0; j < assigned_count; ++j) {
            if (strcmp(assigned[j].id, req->keys[i].binding) == 0) {
                found = &assigned[j];
                break;
            }
        }
        if (!found) {
            r->global = false;
            r->has_warning = true;
            snprintf(r->warning, sizeof(r->warning),
                "the desktop's GlobalShortcuts portal did not bind it; use focused input");
        } else if (found->trigger_desc[0] == '\0') {
            r->global = true;
            r->has_warning = true;
            snprintf(r->warning, sizeof(r->warning),
                "the desktop doesn't say which keys it uses; if none, assign them in its shortcut settings (Hyprland: bind = MODS, KEY, global, %s:%s)",
                portal_app_id(), req->keys[i].binding);
        } else {
            r->global = true;
            r->has_warning = false;
        }
    }
    publish_settled(req->turn, req->generation, false, regs, req->count);

    // Event listener loop: single D-Bus stream preserves Activated/Deactivated wire order.
    char held[ISO_HK_MAX_KEYS][128];
    size_t held_count = 0;
    const char *stop_reason = NULL;
    for (;;) {
        DBusMessage *m = NULL;
        int mrc = next_dbus_msg(conn, req->turn, 0, &m);
        if (mrc == -1) break;
        if (mrc < 0) { stop_reason = "session D-Bus connection closed"; break; }
        if (db.message_get_type(m) == DBUS_MESSAGE_TYPE_SIGNAL) {
            const char *iface = db.message_get_interface(m);
            const char *member = db.message_get_member(m);
            const char *path = db.message_get_path(m);
            const char *sender = db.message_get_sender(m);
            if (iface && member && path && sender &&
                strcmp(sender, portal_owner) == 0 &&
                strcmp(iface, SESSION_IFACE) == 0 &&
                strcmp(member, "Closed") == 0 &&
                strcmp(path, session_path) == 0) {
                db.message_unref(m);
                stop_reason = "portal closed the shortcut session";
                break;
            }
            if (iface && member &&
                strcmp(iface, DBUS_NAME) == 0 &&
                strcmp(member, "NameOwnerChanged") == 0) {
                DBusMessageIter ni;
                if (db.message_iter_init(m, &ni) && db.message_iter_get_arg_type(&ni) == DBUS_TYPE_STRING) {
                    const char *name = NULL, *old_own = NULL;
                    db.message_iter_get_basic(&ni, &name);
                    if (name && strcmp(name, PORTAL_NAME) == 0 && db.message_iter_next(&ni) &&
                        db.message_iter_get_arg_type(&ni) == DBUS_TYPE_STRING) {
                        db.message_iter_get_basic(&ni, &old_own);
                        if (old_own && strcmp(old_own, portal_owner) == 0) {
                            db.message_unref(m);
                            stop_reason = "desktop portal exited or restarted";
                            break;
                        }
                    }
                }
            }
            if (iface && member && path && sender &&
                strcmp(sender, portal_owner) == 0 &&
                strcmp(iface, SHORTCUTS_IFACE) == 0 &&
                strcmp(path, PORTAL_PATH) == 0 &&
                (strcmp(member, "Activated") == 0 || strcmp(member, "Deactivated") == 0)) {
                bool press = (strcmp(member, "Activated") == 0);
                DBusMessageIter si;
                if (db.message_iter_init(m, &si) &&
                    (db.message_iter_get_arg_type(&si) == DBUS_TYPE_OBJECT_PATH ||
                     db.message_iter_get_arg_type(&si) == DBUS_TYPE_STRING)) {
                    const char *sh = NULL, *sid = NULL;
                    db.message_iter_get_basic(&si, &sh);
                    if (sh && strcmp(sh, session_path) == 0 && db.message_iter_next(&si) &&
                        db.message_iter_get_arg_type(&si) == DBUS_TYPE_STRING) {
                        db.message_iter_get_basic(&si, &sid);
                        if (sid && sid[0]) {
                            const IsoLinuxKey *k = find_req_key(req, sid);
                            bool cov = k ? k->cover : false;
                            bool cov_on = k ? k->cover_on : false;
                            if (press) {
                                bool already = false;
                                for (size_t h = 0; h < held_count; ++h) {
                                    if (strcmp(held[h], sid) == 0) { already = true; break; }
                                }
                                if (!already && held_count < ISO_HK_MAX_KEYS) {
                                    snprintf(held[held_count++], sizeof(held[0]), "%s", sid);
                                }
                            } else {
                                for (size_t h = 0; h < held_count; ++h) {
                                    if (strcmp(held[h], sid) == 0) {
                                        held[h][0] = '\0';
                                        if (h + 1 < held_count) memmove(held[h], held[held_count - 1], sizeof(held[0]));
                                        held_count--;
                                        break;
                                    }
                                }
                            }
                            push_edge(sid, req->generation, press, cov, cov_on);
                        }
                    }
                }
            }
        }
        db.message_unref(m);
    }

    // Release every held binding on close, restart, or replacement so PTT/PTM never sticks.
    for (size_t h = 0; h < held_count; ++h) {
        const IsoLinuxKey *k = find_req_key(req, held[h]);
        push_edge(held[h], req->generation, false, k ? k->cover : false, k ? k->cover_on : false);
    }
    if (stop_reason && !turn_cancelled(req->turn)) {
        char warn[384];
        snprintf(warn, sizeof(warn),
            "GlobalShortcuts stopped (%s); released held keys, focused input still works until hotkeys are re-registered",
            stop_reason);
        push_warning(warn);
        // Flip registrations to global=false, retryable=true so the app restores
        // focused input and resubmitting hotkeys retries the portal.
        fill_focused_regs(req, regs, warn);
        publish_settled(req->turn, req->generation, true, regs, req->count);
    }
    close_portal_session(conn, portal_owner, session_path);
    goto done;

transport_fail:
    if (!turn_cancelled(req->turn)) {
        fill_unavailable_regs(req, regs, "D-Bus portal transport failed", !registered);
        publish_settled(req->turn, req->generation, true, regs, req->count);
    }
cancelled:
done:
    db.connection_close(conn);
    db.connection_unref(conn);
    free(regs);
    free(assigned);
}

static void *linux_hotkey_thread(void *arg) {
    (void)arg;
    IsoLinuxReq *req = (IsoLinuxReq *)calloc(1, sizeof(IsoLinuxReq));
    if (!req) return NULL;
    for (;;) {
        bool have = false;
        bool stop = false;
        pthread_mutex_lock(&g_mu);
        stop = g_shutdown;
        if (!stop && g_has_req) {
            *req = g_pending_req;
            g_has_req = false;
            have = true;
        }
        pthread_mutex_unlock(&g_mu);
        if (stop) break;
        if (!have) {
            struct pollfd p = { g_wake_pipe[0], POLLIN, 0 };
            if (poll(&p, 1, -1) > 0) drain_wake_pipe();
            continue;
        }
        if (req->count == 0) {
            // Empty profile: previous session already closed when loop returned here.
            continue;
        }
        run_portal_session(req);
    }
    free(req);
    pthread_mutex_lock(&g_mu);
    g_worker_exited = true;
    pthread_cond_broadcast(&g_exit_cv);
    pthread_mutex_unlock(&g_mu);
    return NULL;
}

static size_t handle_replace(const uint8_t *json, size_t len, uint8_t *dst, size_t cap) {
    IsoLinuxReq *req = (IsoLinuxReq *)calloc(1, sizeof(IsoLinuxReq));
    if (!req) return 0;
    if (!parse_linux_req(json, len, req)) { free(req); return 0; }

    pthread_mutex_lock(&g_mu);
    g_shutdown = false;
    g_turn += 1;
    req->turn = g_turn;
    g_current_gen = req->generation;
    if (req->count == 0 && !g_worker_started) {
        pthread_mutex_unlock(&g_mu);
        JsonBuf jb;
        jb_init(&jb, (char *)dst, cap);
        jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
        jb_u64(&jb, req->generation);
        jb_lit(&jb, ",\"retryable\":false,\"registrations\":[]}");
        free(req);
        return jb.overflow ? 0 : jb.len;
    }
    if (!open_wake_pipe_locked()) {
        pthread_mutex_unlock(&g_mu);
        IsoLinuxReg *regs = (IsoLinuxReg *)calloc(req->count > 0 ? req->count : 1, sizeof(IsoLinuxReg));
        size_t n = 0;
        if (regs) {
            fill_unavailable_regs(req, regs, "cannot create wake pipe", false);
            JsonBuf jb;
            jb_init(&jb, (char *)dst, cap);
            jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
            jb_u64(&jb, req->generation);
            jb_lit(&jb, ",\"retryable\":true,\"registrations\":");
            jb_regs(&jb, regs, req->count);
            jb_lit(&jb, "}");
            n = jb.overflow ? 0 : jb.len;
            free(regs);
        }
        free(req);
        return n;
    }
    g_pending_req = *req;
    g_has_req = true;
    if (!g_worker_started) {
        g_worker_exited = false;
        if (pthread_create(&g_worker, NULL, linux_hotkey_thread, NULL) == 0) {
            g_worker_started = true;
        } else {
            g_has_req = false;
            pthread_mutex_unlock(&g_mu);
            IsoLinuxReg *regs = (IsoLinuxReg *)calloc(req->count > 0 ? req->count : 1, sizeof(IsoLinuxReg));
            size_t n = 0;
            if (regs) {
                fill_unavailable_regs(req, regs, "cannot start portal thread", false);
                JsonBuf jb;
                jb_init(&jb, (char *)dst, cap);
                jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
                jb_u64(&jb, req->generation);
                jb_lit(&jb, ",\"retryable\":true,\"registrations\":");
                jb_regs(&jb, regs, req->count);
                jb_lit(&jb, "}");
                n = jb.overflow ? 0 : jb.len;
                free(regs);
            }
            free(req);
            return n;
        }
    }
    poke_worker_locked();
    pthread_mutex_unlock(&g_mu);

    if (req->count == 0) {
        JsonBuf jb;
        jb_init(&jb, (char *)dst, cap);
        jb_lit(&jb, "{\"state\":\"settled\",\"generation\":");
        jb_u64(&jb, req->generation);
        jb_lit(&jb, ",\"retryable\":false,\"registrations\":[]}");
        free(req);
        return jb.overflow ? 0 : jb.len;
    }

    IsoLinuxReg *waiting = (IsoLinuxReg *)calloc(req->count, sizeof(IsoLinuxReg));
    if (!waiting) { free(req); return 0; }
    fill_focused_regs(req, waiting, WAITING_MSG);
    JsonBuf jb;
    jb_init(&jb, (char *)dst, cap);
    jb_lit(&jb, "{\"state\":\"waiting\",\"generation\":");
    jb_u64(&jb, req->generation);
    jb_lit(&jb, ",\"pending_block\":false,\"registrations\":");
    jb_regs(&jb, waiting, req->count);
    jb_lit(&jb, "}");
    free(waiting);
    free(req);
    return jb.overflow ? 0 : jb.len;
}

static size_t handle_wait(uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&g_mu);
    while (!g_dirty && !g_shutdown) {
        pthread_cond_wait(&g_cv, &g_mu);
    }
    bool stop = g_shutdown && !g_dirty;
    if (g_dirty) g_dirty = false;
    pthread_mutex_unlock(&g_mu);
    const char *msg = stop ? "stop" : "ready";
    size_t n = strlen(msg);
    if (n > cap) return 0;
    memcpy(dst, msg, n);
    return n;
}

static void jb_ring(JsonBuf *jb, const IsoLinuxRing *ring) {
    jb_lit(jb, "[");
    for (size_t i = 0; i < ring->count; ++i) {
        if (i > 0) jb_lit(jb, ",");
        size_t idx = (ring->head + i) % ISO_HK_RING_CAP;
        const IsoLinuxEdge *e = &ring->items[idx];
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
    pthread_mutex_lock(&g_mu);
    bool anything = g_has_settled || g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    pthread_mutex_unlock(&g_mu);
    if (!anything || cap < 1) return 0;
    dst[0] = '1';
    return 1;
}

static size_t handle_poll(uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&g_mu);
    bool anything = g_has_settled || g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    if (!anything) {
        pthread_mutex_unlock(&g_mu);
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
    pthread_mutex_unlock(&g_mu);
    return jb.overflow ? 0 : jb.len;
}

static size_t handle_shutdown(void) {
    pthread_t th;
    bool started = false;
    bool exited = true;
    pthread_mutex_lock(&g_mu);
    g_turn += 1;
    g_has_req = false;
    g_shutdown = true;
    poke_worker_locked();
    if (g_worker_started) {
        th = g_worker;
        g_worker_started = false;
        started = true;
        // Wait up to 3 s so a hung session-bus connect cannot stall daemon exit.
        struct timespec ts;
        if (clock_gettime(CLOCK_REALTIME, &ts) == 0) {
            ts.tv_sec += 3;
            while (!g_worker_exited) {
                if (pthread_cond_timedwait(&g_exit_cv, &g_mu, &ts) == ETIMEDOUT) break;
            }
        }
        exited = g_worker_exited;
    }
    pthread_cond_broadcast(&g_cv);
    pthread_mutex_unlock(&g_mu);
    if (started) {
        if (exited) (void)pthread_join(th, NULL);
        else (void)pthread_detach(th);
    }
    if (exited) {
        pthread_mutex_lock(&g_mu);
        if (g_wake_pipe[0] >= 0) { close(g_wake_pipe[0]); g_wake_pipe[0] = -1; }
        if (g_wake_pipe[1] >= 0) { close(g_wake_pipe[1]); g_wake_pipe[1] = -1; }
        pthread_mutex_unlock(&g_mu);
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