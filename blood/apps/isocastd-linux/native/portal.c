#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

// xdg-desktop-portal ScreenCast client loaded lazily via dlopen("libdbus-1.so.3").
// Zero DT_NEEDED entries; runs CreateSession -> SelectSources -> Start ->
// OpenPipeWireRemote, persists single-use restore tokens, and hands Remote(fd)
// + PipeWire node ID to capture.pipewire.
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
    DBUS_TYPE_INVALID = 0,
    DBUS_TYPE_BOOLEAN = 'b',
    DBUS_TYPE_INT32 = 'i',
    DBUS_TYPE_UINT32 = 'u',
    DBUS_TYPE_STRING = 's',
    DBUS_TYPE_OBJECT_PATH = 'o',
    DBUS_TYPE_ARRAY = 'a',
    DBUS_TYPE_VARIANT = 'v',
    DBUS_TYPE_STRUCT = 'r',
    DBUS_TYPE_DICT_ENTRY = 'e',
    DBUS_TYPE_UNIX_FD = 'h',
};

static struct {
    void *lib;
    bool ok;
    void (*error_init)(DBusError *);
    void (*error_free)(DBusError *);
    dbus_bool_t (*error_is_set)(const DBusError *);
    DBusConnection *(*bus_get_private)(int, DBusError *);
    void (*connection_set_exit_on_disconnect)(DBusConnection *, dbus_bool_t);
    void (*connection_close)(DBusConnection *);
    void (*connection_unref)(DBusConnection *);
    const char *(*bus_get_unique_name)(DBusConnection *);
    void (*bus_add_match)(DBusConnection *, const char *, DBusError *);
    void (*bus_remove_match)(DBusConnection *, const char *, DBusError *);
    DBusMessage *(*message_new_method_call)(const char *, const char *, const char *, const char *);
    void (*message_unref)(DBusMessage *);
    DBusMessage *(*connection_send_with_reply_and_block)(DBusConnection *, DBusMessage *, int, DBusError *);
    dbus_bool_t (*connection_read_write_dispatch)(DBusConnection *, int);
    dbus_bool_t (*connection_read_write)(DBusConnection *, int);
    DBusMessage *(*connection_pop_message)(DBusConnection *);
    dbus_bool_t (*message_is_signal)(DBusMessage *, const char *, const char *);
    const char *(*message_get_path)(DBusMessage *);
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

static pthread_once_t db_once = PTHREAD_ONCE_INIT;

static void load_dbus(void) {
    db.lib = dlopen("libdbus-1.so.3", RTLD_NOW | RTLD_LOCAL);
    if (!db.lib) return;
#define SYM(field, name) if (!(db.field = dlsym(db.lib, name))) { dlclose(db.lib); db.lib = NULL; return; }
    SYM(error_init, "dbus_error_init");
    SYM(error_free, "dbus_error_free");
    SYM(error_is_set, "dbus_error_is_set");
    SYM(bus_get_private, "dbus_bus_get_private");
    SYM(connection_set_exit_on_disconnect, "dbus_connection_set_exit_on_disconnect");
    SYM(connection_close, "dbus_connection_close");
    SYM(connection_unref, "dbus_connection_unref");
    SYM(bus_get_unique_name, "dbus_bus_get_unique_name");
    SYM(bus_add_match, "dbus_bus_add_match");
    SYM(bus_remove_match, "dbus_bus_remove_match");
    SYM(message_new_method_call, "dbus_message_new_method_call");
    SYM(message_unref, "dbus_message_unref");
    SYM(connection_send_with_reply_and_block, "dbus_connection_send_with_reply_and_block");
    SYM(connection_read_write_dispatch, "dbus_connection_read_write_dispatch");
    SYM(connection_read_write, "dbus_connection_read_write");
    SYM(connection_pop_message, "dbus_connection_pop_message");
    SYM(message_is_signal, "dbus_message_is_signal");
    SYM(message_get_path, "dbus_message_get_path");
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

static uint64_t portal_now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

// Active portal sessions (either awaiting claim after screen_pick, or live).
enum { PORTAL_MAX = 16 };
typedef struct {
    bool used;
    bool claimed;
    uint64_t id;
    char key[160];
    DBusConnection *conn;
    char session_path[256];
    int pw_fd;
    uint32_t node_id;
    uint32_t width;
    uint32_t height;
} PortalSession;

static pthread_mutex_t portal_lock = PTHREAD_MUTEX_INITIALIZER;
static PortalSession portal_sessions[PORTAL_MAX];
static uint64_t portal_seq = 1;

static void close_dbus_session(DBusConnection *conn, const char *session_path) {
    if (!conn) return;
    if (session_path && session_path[0] && db.ok) {
        DBusMessage *msg = db.message_new_method_call(
            "org.freedesktop.portal.Desktop", session_path,
            "org.freedesktop.portal.Session", "Close");
        if (msg) {
            DBusError err;
            db.error_init(&err);
            DBusMessage *rep = db.connection_send_with_reply_and_block(conn, msg, 1000, &err);
            if (rep) db.message_unref(rep);
            db.error_free(&err);
            db.message_unref(msg);
        }
    }
    db.connection_close(conn);
    db.connection_unref(conn);
}

static void drop_session_locked(PortalSession *s) {
    if (!s->used) return;
    if (s->pw_fd >= 0) close(s->pw_fd);
    DBusConnection *conn = s->conn;
    char spath[256];
    memcpy(spath, s->session_path, sizeof spath);
    memset(s, 0, sizeof *s);
    s->pw_fd = -1;
    if (conn) close_dbus_session(conn, spath);
}

static void append_dict_str(DBusMessageIter *dict, const char *k, const char *v) {
    DBusMessageIter entry, var;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_STRING, &v);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void append_dict_u32(DBusMessageIter *dict, const char *k, uint32_t v) {
    DBusMessageIter entry, var;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void append_dict_bool(DBusMessageIter *dict, const char *k, dbus_bool_t v) {
    DBusMessageIter entry, var;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "b", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_BOOLEAN, &v);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void make_request_path(DBusConnection *conn, const char *token, char *out, size_t cap) {
    const char *uniq = db.bus_get_unique_name(conn);
    char sender[128] = {0};
    size_t j = 0;
    if (uniq) {
        for (size_t i = (uniq[0] == ':' ? 1u : 0u); uniq[i] && j + 1 < sizeof sender; ++i) {
            sender[j++] = (uniq[i] == '.' || uniq[i] == '-') ? '_' : uniq[i];
        }
    }
    snprintf(out, cap, "/org/freedesktop/portal/desktop/request/%s/%s", sender, token);
}

static DBusMessage *wait_portal_response(DBusConnection *conn, const char *req_path,
                                         int timeout_ms, uint32_t *out_code) {
    uint64_t deadline = portal_now_ms() + (uint64_t)timeout_ms;
    while (portal_now_ms() < deadline) {
        DBusMessage *msg = db.connection_pop_message(conn);
        if (!msg) {
            int left = (int)(deadline - portal_now_ms());
            if (left > 250) left = 250;
            if (left < 1) left = 1;
            if (!db.connection_read_write(conn, left)) return NULL;
            continue;
        }
        const char *mpath = db.message_get_path(msg);
        if (db.message_is_signal(msg, "org.freedesktop.portal.Request", "Response") &&
            mpath && strcmp(mpath, req_path) == 0) {
            DBusMessageIter it;
            if (db.message_iter_init(msg, &it) &&
                db.message_iter_get_arg_type(&it) == DBUS_TYPE_UINT32) {
                db.message_iter_get_basic(&it, out_code);
                return msg;
            }
            db.message_unref(msg);
            return NULL;
        }
        db.message_unref(msg);
    }
    return NULL;
}

static bool extract_dict_str(DBusMessage *msg, const char *want_key, char *out, size_t cap) {
    DBusMessageIter it, arr;
    if (!db.message_iter_init(msg, &it) || !db.message_iter_next(&it) ||
        db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) return false;
    db.message_iter_recurse(&it, &arr);
    while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter entry, var;
        db.message_iter_recurse(&arr, &entry);
        const char *k = NULL;
        if (db.message_iter_get_arg_type(&entry) == DBUS_TYPE_STRING) {
            db.message_iter_get_basic(&entry, &k);
            if (k && strcmp(k, want_key) == 0 && db.message_iter_next(&entry) &&
                db.message_iter_get_arg_type(&entry) == DBUS_TYPE_VARIANT) {
                db.message_iter_recurse(&entry, &var);
                int t = db.message_iter_get_arg_type(&var);
                if (t == DBUS_TYPE_STRING || t == DBUS_TYPE_OBJECT_PATH) {
                    const char *v = NULL;
                    db.message_iter_get_basic(&var, &v);
                    if (v) {
                        snprintf(out, cap, "%s", v);
                        return true;
                    }
                }
            }
        }
        db.message_iter_next(&arr);
    }
    return false;
}

static bool extract_first_stream(DBusMessage *msg, uint32_t *out_node, uint32_t *out_w, uint32_t *out_h) {
    DBusMessageIter it, arr;
    *out_node = 0; *out_w = 0; *out_h = 0;
    if (!db.message_iter_init(msg, &it) || !db.message_iter_next(&it) ||
        db.message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY) return false;
    db.message_iter_recurse(&it, &arr);
    while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter entry, var, streams, st;
        db.message_iter_recurse(&arr, &entry);
        const char *k = NULL;
        if (db.message_iter_get_arg_type(&entry) == DBUS_TYPE_STRING) {
            db.message_iter_get_basic(&entry, &k);
            if (k && strcmp(k, "streams") == 0 && db.message_iter_next(&entry) &&
                db.message_iter_get_arg_type(&entry) == DBUS_TYPE_VARIANT) {
                db.message_iter_recurse(&entry, &var);
                if (db.message_iter_get_arg_type(&var) != DBUS_TYPE_ARRAY) return false;
                db.message_iter_recurse(&var, &streams);
                if (db.message_iter_get_arg_type(&streams) != DBUS_TYPE_STRUCT) return false;
                db.message_iter_recurse(&streams, &st);
                if (db.message_iter_get_arg_type(&st) != DBUS_TYPE_UINT32) return false;
                db.message_iter_get_basic(&st, out_node);
                if (db.message_iter_next(&st) && db.message_iter_get_arg_type(&st) == DBUS_TYPE_ARRAY) {
                    DBusMessageIter props;
                    db.message_iter_recurse(&st, &props);
                    while (db.message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY) {
                        DBusMessageIter pe, pv, sz;
                        db.message_iter_recurse(&props, &pe);
                        const char *pk = NULL;
                        if (db.message_iter_get_arg_type(&pe) == DBUS_TYPE_STRING) {
                            db.message_iter_get_basic(&pe, &pk);
                            if (pk && strcmp(pk, "size") == 0 && db.message_iter_next(&pe) &&
                                db.message_iter_get_arg_type(&pe) == DBUS_TYPE_VARIANT) {
                                db.message_iter_recurse(&pe, &pv);
                                if (db.message_iter_get_arg_type(&pv) == DBUS_TYPE_STRUCT) {
                                    db.message_iter_recurse(&pv, &sz);
                                    int32_t sw = 0, sh = 0;
                                    if (db.message_iter_get_arg_type(&sz) == DBUS_TYPE_INT32) {
                                        db.message_iter_get_basic(&sz, &sw);
                                        if (db.message_iter_next(&sz) &&
                                            db.message_iter_get_arg_type(&sz) == DBUS_TYPE_INT32) {
                                            db.message_iter_get_basic(&sz, &sh);
                                            if (sw > 0 && sh > 0) { *out_w = (uint32_t)sw; *out_h = (uint32_t)sh; }
                                        }
                                    }
                                }
                            }
                        }
                        db.message_iter_next(&props);
                    }
                }
                return *out_node != 0;
            }
        }
        db.message_iter_next(&arr);
    }
    return false;
}

// Simple JSON string field extractor (sufficient for flat string objects).
static bool json_str_field(const char *s, size_t n, const char *key, char *out, size_t cap) {
    char pat[160];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return false;
    const char *p = s, *end = s + n;
    while (p + pl < end) {
        const char *hit = memmem(p, (size_t)(end - p), pat, (size_t)pl);
        if (!hit) return false;
        const char *q = hit + pl;
        while (q < end && (*q == ' ' || *q == '\t')) ++q;
        if (q < end && *q == ':') {
            ++q;
            while (q < end && (*q == ' ' || *q == '\t')) ++q;
            if (q < end && *q == '"') {
                ++q;
                size_t j = 0;
                while (q < end && *q != '"' && j + 1 < cap) {
                    if (*q == '\\' && q + 1 < end) { ++q; }
                    out[j++] = *q++;
                }
                if (q < end && *q == '"') {
                    out[j] = '\0';
                    return true;
                }
            }
        }
        p = hit + 1;
    }
    return false;
}

static bool json_bool_field(const char *s, size_t n, const char *key, bool def) {
    char pat[64];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return def;
    const char *hit = memmem(s, n, pat, (size_t)pl);
    if (!hit) return def;
    const char *q = hit + pl, *end = s + n;
    while (q < end && (*q == ' ' || *q == '\t' || *q == ':')) ++q;
    if (q + 4 <= end && memcmp(q, "true", 4) == 0) return true;
    if (q + 5 <= end && memcmp(q, "false", 5) == 0) return false;
    return def;
}

static size_t portal_json_escape(const char *src, char *dst, size_t cap) {
    size_t j = 0;
    for (size_t i = 0; src && src[i] && j + 2 < cap; ++i) {
        unsigned char c = (unsigned char)src[i];
        if (c == '"' || c == '\\') { dst[j++] = '\\'; dst[j++] = (char)c; }
        else if (c >= 0x20 && c < 0x7f) dst[j++] = (char)c;
    }
    dst[j] = '\0';
    return j;
}

static bool load_restore_token(const char *state_dir, const char *key, char *out, size_t cap) {
    if (!state_dir || !state_dir[0] || !key || !key[0]) return false;
    char path[PATH_MAX];
    int n = snprintf(path, sizeof path, "%s/portal-grants.json", state_dir);
    if (n <= 0 || (size_t)n >= sizeof path) return false;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return false;
    char buf[16384];
    ssize_t r = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (r <= 0) return false;
    buf[r] = '\0';
    return json_str_field(buf, (size_t)r, key, out, cap) && out[0] != '\0';
}

static void save_restore_token(const char *state_dir, const char *key, const char *token) {
    if (!state_dir || !state_dir[0] || !key || !key[0] || !token || !token[0]) return;
    char path[PATH_MAX], tmp[PATH_MAX + 16];
    int n = snprintf(path, sizeof path, "%s/portal-grants.json", state_dir);
    if (n <= 0 || (size_t)n >= sizeof path) return;
    // Read existing flat map entries if any (preserve other keys).
    char existing[16384] = {0};
    int rfd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    ssize_t rlen = 0;
    if (rfd >= 0) {
        rlen = read(rfd, existing, sizeof existing - 1);
        close(rfd);
        if (rlen < 0) rlen = 0;
        existing[rlen] = '\0';
    }
    char out_buf[16384];
    size_t pos = 0;
    out_buf[pos++] = '{';
    // Copy existing entries except `key`.
    const char *p = existing;
    bool first = true;
    while (p && *p) {
        const char *q1 = strchr(p, '"');
        if (!q1) break;
        const char *q2 = strchr(q1 + 1, '"');
        if (!q2) break;
        const char *colon = strchr(q2 + 1, ':');
        if (!colon) break;
        const char *v1 = strchr(colon + 1, '"');
        if (!v1) break;
        const char *v2 = strchr(v1 + 1, '"');
        if (!v2) break;
        size_t kl = (size_t)(q2 - (q1 + 1));
        size_t vl = (size_t)(v2 - (v1 + 1));
        if (!(kl == strlen(key) && memcmp(q1 + 1, key, kl) == 0) &&
            pos + kl + vl + 8 < sizeof out_buf - 512) {
            if (!first) out_buf[pos++] = ',';
            first = false;
            out_buf[pos++] = '"';
            memcpy(out_buf + pos, q1 + 1, kl); pos += kl;
            out_buf[pos++] = '"'; out_buf[pos++] = ':'; out_buf[pos++] = '"';
            memcpy(out_buf + pos, v1 + 1, vl); pos += vl;
            out_buf[pos++] = '"';
        }
        p = v2 + 1;
    }
    char ke[256], te[512];
    portal_json_escape(key, ke, sizeof ke);
    portal_json_escape(token, te, sizeof te);
    if (pos + strlen(ke) + strlen(te) + 10 < sizeof out_buf) {
        if (!first) out_buf[pos++] = ',';
        pos += (size_t)snprintf(out_buf + pos, sizeof out_buf - pos, "\"%s\":\"%s\"", ke, te);
    }
    out_buf[pos++] = '}';
    out_buf[pos] = '\0';

    snprintf(tmp, sizeof tmp, "%s.XXXXXX", path);
    int fd = mkostemp(tmp, O_CLOEXEC);
    if (fd < 0) return;
    (void)fchmod(fd, 0600);
    size_t wrote = 0;
    while (wrote < pos) {
        ssize_t w = write(fd, out_buf + wrote, pos - wrote);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) break;
        wrote += (size_t)w;
    }
    if (close(fd) == 0 && wrote == pos) {
        if (rename(tmp, path) != 0) unlink(tmp);
    } else {
        unlink(tmp);
    }
}

static bool portal_run_flow(const char *key, uint32_t source_types, bool cursor,
                            const char *restore_in, const char *state_dir,
                            int timeout_ms, PortalSession *out,
                            bool *out_remembered, int *out_code, char *err_msg, size_t err_cap) {
    pthread_once(&db_once, load_dbus);
    if (!db.ok) {
        *out_code = -32002;
        snprintf(err_msg, err_cap, "screen_pick: libdbus-1.so.3 unavailable on this system");
        return false;
    }
    DBusError err;
    db.error_init(&err);
    DBusConnection *conn = db.bus_get_private(DBUS_BUS_SESSION, &err);
    if (!conn || db.error_is_set(&err)) {
        *out_code = -32002;
        snprintf(err_msg, err_cap, "screen_pick: desktop ScreenCast portal unavailable (%s)",
            err.message ? err.message : "no D-Bus session bus");
        db.error_free(&err);
        if (conn) { db.connection_close(conn); db.connection_unref(conn); }
        return false;
    }
    db.connection_set_exit_on_disconnect(conn, 0);

    static uint32_t tok_seq = 1;
    uint32_t seq = __sync_fetch_and_add(&tok_seq, 1);
    char htok[64], stok[64], req_path[256], match_rule[384], session_path[256] = {0};

    // 1. CreateSession
    snprintf(htok, sizeof htok, "iso_cs_%u_%u", (unsigned)getpid(), seq);
    snprintf(stok, sizeof stok, "iso_s_%u_%u", (unsigned)getpid(), seq);
    make_request_path(conn, htok, req_path, sizeof req_path);
    snprintf(match_rule, sizeof match_rule,
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='%s'", req_path);
    db.bus_add_match(conn, match_rule, &err);
    if (db.error_is_set(&err)) {
        *out_code = -32002;
        snprintf(err_msg, err_cap, "screen_pick: D-Bus match failed (%s)", err.message ? err.message : "");
        db.error_free(&err);
        db.connection_close(conn); db.connection_unref(conn);
        return false;
    }
    DBusMessage *call = db.message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "CreateSession");
    DBusMessageIter it, dict;
    db.message_iter_init_append(call, &it);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    append_dict_str(&dict, "handle_token", htok);
    append_dict_str(&dict, "session_handle_token", stok);
    db.message_iter_close_container(&it, &dict);
    DBusMessage *rep = db.connection_send_with_reply_and_block(conn, call, 5000, &err);
    db.message_unref(call);
    if (!rep || db.error_is_set(&err)) {
        *out_code = -32002;
        snprintf(err_msg, err_cap, "screen_pick: ScreenCast CreateSession failed (%s)",
            err.message ? err.message : "portal not running");
        db.error_free(&err);
        if (rep) db.message_unref(rep);
        db.bus_remove_match(conn, match_rule, NULL);
        db.connection_close(conn); db.connection_unref(conn);
        return false;
    }
    db.message_unref(rep);

    uint32_t resp_code = 2;
    DBusMessage *sig = wait_portal_response(conn, req_path, 5000, &resp_code);
    db.bus_remove_match(conn, match_rule, NULL);
    if (!sig || resp_code != 0 || !extract_dict_str(sig, "session_handle", session_path, sizeof session_path)) {
        if (sig) db.message_unref(sig);
        *out_code = -32002;
        snprintf(err_msg, err_cap, "screen_pick: ScreenCast CreateSession rejected (response %u)", resp_code);
        db.connection_close(conn); db.connection_unref(conn);
        return false;
    }
    db.message_unref(sig);

    // 2. SelectSources
    seq = __sync_fetch_and_add(&tok_seq, 1);
    snprintf(htok, sizeof htok, "iso_ss_%u_%u", (unsigned)getpid(), seq);
    make_request_path(conn, htok, req_path, sizeof req_path);
    snprintf(match_rule, sizeof match_rule,
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='%s'", req_path);
    db.bus_add_match(conn, match_rule, &err);
    db.error_free(&err);

    call = db.message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "SelectSources");
    const char *spath_ptr = session_path;
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &spath_ptr);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    append_dict_str(&dict, "handle_token", htok);
    append_dict_u32(&dict, "types", source_types);
    append_dict_bool(&dict, "multiple", 0);
    append_dict_u32(&dict, "cursor_mode", cursor ? 2u : 1u);
    append_dict_u32(&dict, "persist_mode", 2u);
    if (restore_in && restore_in[0]) append_dict_str(&dict, "restore_token", restore_in);
    db.message_iter_close_container(&it, &dict);
    rep = db.connection_send_with_reply_and_block(conn, call, 5000, &err);
    db.message_unref(call);
    if (!rep || db.error_is_set(&err)) {
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: SelectSources failed (%s)", err.message ? err.message : "");
        db.error_free(&err);
        if (rep) db.message_unref(rep);
        db.bus_remove_match(conn, match_rule, NULL);
        close_dbus_session(conn, session_path);
        return false;
    }
    db.message_unref(rep);

    resp_code = 2;
    sig = wait_portal_response(conn, req_path, 5000, &resp_code);
    db.bus_remove_match(conn, match_rule, NULL);
    if (!sig || resp_code != 0) {
        if (sig) db.message_unref(sig);
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: SelectSources rejected (response %u)", resp_code);
        close_dbus_session(conn, session_path);
        return false;
    }
    db.message_unref(sig);

    // 3. Start
    seq = __sync_fetch_and_add(&tok_seq, 1);
    snprintf(htok, sizeof htok, "iso_st_%u_%u", (unsigned)getpid(), seq);
    make_request_path(conn, htok, req_path, sizeof req_path);
    snprintf(match_rule, sizeof match_rule,
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='%s'", req_path);
    db.bus_add_match(conn, match_rule, &err);
    db.error_free(&err);

    call = db.message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "Start");
    const char *parent_win = "";
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &spath_ptr);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent_win);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    append_dict_str(&dict, "handle_token", htok);
    db.message_iter_close_container(&it, &dict);
    rep = db.connection_send_with_reply_and_block(conn, call, 5000, &err);
    db.message_unref(call);
    if (!rep || db.error_is_set(&err)) {
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: Start failed (%s)", err.message ? err.message : "");
        db.error_free(&err);
        if (rep) db.message_unref(rep);
        db.bus_remove_match(conn, match_rule, NULL);
        close_dbus_session(conn, session_path);
        return false;
    }
    db.message_unref(rep);

    resp_code = 2;
    sig = wait_portal_response(conn, req_path, timeout_ms, &resp_code);
    db.bus_remove_match(conn, match_rule, NULL);
    if (!sig || resp_code != 0) {
        if (sig) db.message_unref(sig);
        *out_code = -32000;
        snprintf(err_msg, err_cap, "%s", resp_code == 1
            ? "screen_pick: sharing dialog cancelled"
            : "screen_pick: ScreenCast Start failed or timed out");
        close_dbus_session(conn, session_path);
        return false;
    }
    uint32_t node_id = 0, w = 0, h = 0;
    bool got_stream = extract_first_stream(sig, &node_id, &w, &h);
    char new_token[256] = {0};
    bool got_token = extract_dict_str(sig, "restore_token", new_token, sizeof new_token) && new_token[0] != '\0';
    db.message_unref(sig);
    if (!got_stream) {
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: desktop portal returned no PipeWire stream");
        close_dbus_session(conn, session_path);
        return false;
    }
    if (got_token && state_dir && state_dir[0]) save_restore_token(state_dir, key, new_token);
    *out_remembered = got_token;

    // 4. OpenPipeWireRemote
    call = db.message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "OpenPipeWireRemote");
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &spath_ptr);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    db.message_iter_close_container(&it, &dict);
    rep = db.connection_send_with_reply_and_block(conn, call, 5000, &err);
    db.message_unref(call);
    if (!rep || db.error_is_set(&err)) {
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: OpenPipeWireRemote failed (%s)", err.message ? err.message : "");
        db.error_free(&err);
        if (rep) db.message_unref(rep);
        close_dbus_session(conn, session_path);
        return false;
    }
    int pw_fd = -1;
    if (db.message_iter_init(rep, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
        db.message_iter_get_basic(&it, &pw_fd);
    }
    db.message_unref(rep);
    if (pw_fd < 0) {
        *out_code = -32000;
        snprintf(err_msg, err_cap, "screen_pick: OpenPipeWireRemote returned no PipeWire descriptor");
        close_dbus_session(conn, session_path);
        return false;
    }
    (void)fcntl(pw_fd, F_SETFD, FD_CLOEXEC);

    memset(out, 0, sizeof *out);
    out->used = true;
    out->claimed = false;
    snprintf(out->key, sizeof out->key, "%s", key);
    out->conn = conn;
    snprintf(out->session_path, sizeof out->session_path, "%s", session_path);
    out->pw_fd = pw_fd;
    out->node_id = node_id;
    out->width = w;
    out->height = h;
    return true;
}

uint64_t iso_portal_pick(const uint8_t *args, size_t alen, uint8_t *out, size_t cap) {
    if (!args || !out || cap < 128) return 0;
    char source[128] = {0}, kind[32] = {0}, key[160] = {0}, state_dir[PATH_MAX] = {0};
    (void)json_str_field((const char *)args, alen, "source", source, sizeof source);
    (void)json_str_field((const char *)args, alen, "kind", kind, sizeof kind);
    (void)json_str_field((const char *)args, alen, "key", key, sizeof key);
    (void)json_str_field((const char *)args, alen, "state_dir", state_dir, sizeof state_dir);
    bool cursor = json_bool_field((const char *)args, alen, "cursor", true);
    uint32_t types = strcmp(kind, "window") == 0 ? 2u : 1u;

    PortalSession sess;
    bool remembered = false;
    int code = -32002;
    char errmsg[384] = {0};
    if (!portal_run_flow(key, types, cursor, NULL, state_dir, 180000, &sess, &remembered, &code, errmsg, sizeof errmsg)) {
        char esc[512];
        portal_json_escape(errmsg, esc, sizeof esc);
        int n = snprintf((char *)out, cap, "{\"code\":%d,\"message\":\"%s\"}", code, esc);
        return (n > 0 && (size_t)n < cap) ? (size_t)n : 0;
    }

    pthread_mutex_lock(&portal_lock);
    // Replace any unclaimed handoff for the same key.
    int slot = -1;
    for (int i = 0; i < PORTAL_MAX; ++i) {
        if (portal_sessions[i].used && !portal_sessions[i].claimed &&
            strcmp(portal_sessions[i].key, key) == 0) {
            drop_session_locked(&portal_sessions[i]);
            slot = i;
            break;
        }
    }
    if (slot < 0) {
        for (int i = 0; i < PORTAL_MAX; ++i) {
            if (!portal_sessions[i].used) { slot = i; break; }
        }
    }
    if (slot < 0) {
        pthread_mutex_unlock(&portal_lock);
        close(sess.pw_fd);
        close_dbus_session(sess.conn, sess.session_path);
        int n = snprintf((char *)out, cap, "{\"code\":-32000,\"message\":\"screen_pick: too many active portal sessions\"}");
        return (n > 0 && (size_t)n < cap) ? (size_t)n : 0;
    }
    sess.id = portal_seq++;
    portal_sessions[slot] = sess;
    pthread_mutex_unlock(&portal_lock);

    char src_esc[256];
    portal_json_escape(source, src_esc, sizeof src_esc);
    int n = snprintf((char *)out, cap,
        "{\"source\":\"%s\",\"width\":%u,\"height\":%u,\"remembered\":%s,\"after_recording\":[]}",
        src_esc, sess.width, sess.height, remembered ? "true" : "false");
    return (n > 0 && (size_t)n < cap) ? (size_t)n : 0;
}

bool iso_portal_claim(const uint8_t *key_b, size_t klen, uint32_t kind, bool cursor,
                      const uint8_t *dir_b, size_t dlen,
                      int32_t *out_fd, uint32_t *out_node, uint64_t *out_session) {
    if (!key_b || !klen || klen >= 160 || !out_fd || !out_node || !out_session) return false;
    char key[160], state_dir[PATH_MAX] = {0};
    memcpy(key, key_b, klen);
    key[klen] = '\0';
    if (dir_b && dlen > 0 && dlen < sizeof state_dir) {
        memcpy(state_dir, dir_b, dlen);
        state_dir[dlen] = '\0';
    }

    // 1. Try an unclaimed handoff from screen_pick.
    pthread_mutex_lock(&portal_lock);
    for (int i = 0; i < PORTAL_MAX; ++i) {
        PortalSession *s = &portal_sessions[i];
        if (s->used && !s->claimed && strcmp(s->key, key) == 0 && s->pw_fd >= 0) {
            s->claimed = true;
            *out_fd = s->pw_fd;
            s->pw_fd = -1; // caller owns and closes after capture.pipewire.open
            *out_node = s->node_id;
            *out_session = s->id;
            pthread_mutex_unlock(&portal_lock);
            return true;
        }
    }
    pthread_mutex_unlock(&portal_lock);

    // 2. Otherwise try restoring silently from a saved restore_token.
    char saved_token[256] = {0};
    if (!load_restore_token(state_dir, key, saved_token, sizeof saved_token)) return false;

    PortalSession sess;
    bool remembered = false;
    int code = 0;
    char errmsg[256] = {0};
    uint32_t types = (kind == 1u) ? 2u : 1u; // 0=display, 1=window
    if (!portal_run_flow(key, types, cursor, saved_token, state_dir, 15000, &sess, &remembered, &code, errmsg, sizeof errmsg)) {
        return false;
    }
    pthread_mutex_lock(&portal_lock);
    int slot = -1;
    for (int i = 0; i < PORTAL_MAX; ++i) {
        if (!portal_sessions[i].used) { slot = i; break; }
    }
    if (slot < 0) {
        pthread_mutex_unlock(&portal_lock);
        close(sess.pw_fd);
        close_dbus_session(sess.conn, sess.session_path);
        return false;
    }
    sess.claimed = true;
    sess.id = portal_seq++;
    *out_fd = sess.pw_fd;
    sess.pw_fd = -1;
    *out_node = sess.node_id;
    *out_session = sess.id;
    portal_sessions[slot] = sess;
    pthread_mutex_unlock(&portal_lock);
    return true;
}

void iso_portal_release(uint64_t session_id) {
    if (!session_id) return;
    pthread_mutex_lock(&portal_lock);
    for (int i = 0; i < PORTAL_MAX; ++i) {
        if (portal_sessions[i].used && portal_sessions[i].id == session_id) {
            drop_session_locked(&portal_sessions[i]);
            break;
        }
    }
    pthread_mutex_unlock(&portal_lock);
}

void iso_close_fd(int32_t fd) {
    if (fd >= 0) close(fd);
}
static _Thread_local int staged_pw_fd = -1;
void iso_portal_stage_fd(int32_t fd) { staged_pw_fd = fd; }
int32_t iso_portal_take_fd(void) { int fd = staged_pw_fd; staged_pw_fd = -1; return fd; }
