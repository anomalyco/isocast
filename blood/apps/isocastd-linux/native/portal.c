#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdatomic.h>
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
    DBUS_MESSAGE_TYPE_METHOD_RETURN = 2,
    DBUS_MESSAGE_TYPE_ERROR = 3,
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
    DBusConnection *(*bus_get_private)(int, DBusError *);
    void (*connection_set_exit_on_disconnect)(DBusConnection *, dbus_bool_t);
    void (*connection_close)(DBusConnection *);
    void (*connection_unref)(DBusConnection *);
    const char *(*bus_get_unique_name)(DBusConnection *);
    DBusMessage *(*message_new_method_call)(const char *, const char *, const char *, const char *);
    void (*message_unref)(DBusMessage *);
    dbus_bool_t (*connection_send)(DBusConnection *, DBusMessage *, uint32_t *);
    void (*message_set_no_reply)(DBusMessage *, dbus_bool_t);
    const char *(*message_get_sender)(DBusMessage *);
    uint32_t (*message_get_reply_serial)(DBusMessage *);
    int (*message_get_type)(DBusMessage *);
    const char *(*message_get_error_name)(DBusMessage *);
    dbus_bool_t (*validate_utf8)(const char *, DBusError *);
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
    SYM(bus_get_private, "dbus_bus_get_private");
    SYM(connection_set_exit_on_disconnect, "dbus_connection_set_exit_on_disconnect");
    SYM(connection_close, "dbus_connection_close");
    SYM(connection_unref, "dbus_connection_unref");
    SYM(bus_get_unique_name, "dbus_bus_get_unique_name");
    SYM(message_new_method_call, "dbus_message_new_method_call");
    SYM(message_unref, "dbus_message_unref");
    SYM(connection_send, "dbus_connection_send");
    SYM(message_set_no_reply, "dbus_message_set_no_reply");
    SYM(message_get_sender, "dbus_message_get_sender");
    SYM(message_get_reply_serial, "dbus_message_get_reply_serial");
    SYM(message_get_type, "dbus_message_get_type");
    SYM(message_get_error_name, "dbus_message_get_error_name");
    SYM(validate_utf8, "dbus_validate_utf8");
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

extern void iso_random(uint8_t *, size_t);
extern uint32_t iso_x11_session(void);
extern int32_t iso_x11_pick(uint32_t is_window, uint32_t cursor, const atomic_bool *cancel,
                            uint64_t *out_handle, uint32_t *out_w, uint32_t *out_h,
                            char *err, size_t err_cap);
extern void iso_x11_drop_handle(uint64_t handle);

enum { PORTAL_MAX = 16, MAX_RESTORES = 4, MAX_FAILED = 256, HANDOFF_MS = 60000 };
typedef struct {
    uint64_t id, expires;
    char key[160], owner[64], session_path[256];
    DBusConnection *conn;
    int pw_fd;
    uint32_t node_id, width, height;
    bool is_x11;
    uint64_t x11_handle;
} PortalSession;

typedef struct {
    enum { IDLE, QUEUED, RUNNING, DONE, REPLY } state;
    pthread_t thread;
    atomic_bool cancel;
    char key[160], source[128], state_dir[PATH_MAX];
    uint32_t types;
    bool cursor;
    char token[256], replacement[256];
    PortalSession session;
    uint64_t handoff_id;
    int code;
    enum { EX_OK, EX_TIMEOUT, EX_CANCEL, EX_ERROR, EX_BAD_REPLY, EX_IO } last_ex;
    bool is_pick, user_cancelled, denied, backend_failed;
    char dbus_err[128], error[256], reply[768];
} PortalJob;

static const char desktop[] = "org.freedesktop.portal.Desktop";
static const char bus[] = "org.freedesktop.DBus";
static const char request_iface[] = "org.freedesktop.portal.Request";

static bool object_path(const char *p) {
    if (!p || p[0] != '/' || strlen(p) >= 256) return false;
    for (size_t i = 1; p[i]; ++i) {
        unsigned char c = (unsigned char)p[i];
        if (c == '/') {
            if (p[i-1] == '/' || !p[i+1]) return false;
        } else if (!(c == '_' || (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
                     (c >= '0' && c <= '9'))) return false;
    }
    return true;
}

static bool unique_name(const char *p) {
    return p && !strncmp(p, ":1.", 3) && p[3] && strlen(p) < 64 &&
           strspn(p + 3, "0123456789") == strlen(p + 3);
}

static void random_token(char token[33]) {
    static const char hex[] = "0123456789abcdef";
    uint8_t bytes[16];
    iso_random(bytes, sizeof bytes);
    for (size_t i = 0; i < sizeof bytes; ++i) {
        token[2*i] = hex[bytes[i] >> 4];
        token[2*i+1] = hex[bytes[i] & 15];
    }
    token[32] = 0;
}

// Never wait for Close. Closing this private connection also tears down the
// request and session if the bus cannot accept the final write.
static void send_close(PortalSession *s, const char *path, const char *iface) {
    if (!object_path(path) || !unique_name(s->owner)) return;
    DBusMessage *msg = db.message_new_method_call(s->owner, path, iface, "Close");
    if (!msg) return;
    db.message_set_no_reply(msg, 1);
    db.connection_send(s->conn, msg, NULL);
    db.message_unref(msg);
    db.connection_read_write(s->conn, 0);
}

static void drop_session(PortalSession *s) {
    if (s->pw_fd >= 0) close(s->pw_fd);
    if (s->x11_handle) iso_x11_drop_handle(s->x11_handle);
    if (s->conn) {
        send_close(s, s->session_path, "org.freedesktop.portal.Session");
        db.connection_close(s->conn);
        db.connection_unref(s->conn);
    }
    *s = (PortalSession){ .pw_fd = -1 };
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

// One private connection per flow. Pop messages ourselves: dispatching through
// libdbus would consume Response, which can even precede the method return.
// Bound both waits (including AddMatch) and check cancellation on every turn.
/* Match crates/isocast-platform-linux/src/portal.rs backend_failure():
 * explicit denial and cancellation never allow an X11 fallback picker. */
static bool is_denied_dbus_error(const char *name) {
    if (!name) return false;
    return !strcmp(name, "org.freedesktop.DBus.Error.AccessDenied") ||
           !strcmp(name, "org.freedesktop.DBus.Error.AuthFailed") ||
           !strcmp(name, "org.freedesktop.portal.Error.NotAllowed") ||
           !strcmp(name, "org.freedesktop.portal.Error.Cancelled");
}

/* Technical portal/D-Bus errors matching ashpd PortalNotFound, RequiresVersion,
 * and PortalError::Failed. */
static bool is_backend_dbus_error(const char *name) {
    if (!name) return false;
    return !strcmp(name, "org.freedesktop.DBus.Error.ServiceUnknown") ||
           !strcmp(name, "org.freedesktop.DBus.Error.NameHasNoOwner") ||
           !strcmp(name, "org.freedesktop.DBus.Error.UnknownInterface") ||
           !strcmp(name, "org.freedesktop.DBus.Error.UnknownMethod") ||
           !strcmp(name, "org.freedesktop.DBus.Error.UnknownObject") ||
           !strcmp(name, "org.freedesktop.DBus.Error.NotSupported") ||
           !strcmp(name, "org.freedesktop.portal.Error.Failed");
}

static DBusMessage *exchange(PortalJob *job, DBusMessage *call, const char *sender,
                             const char *request, int timeout_ms) {
    PortalSession *s = &job->session;
    job->last_ex = EX_IO;
    job->dbus_err[0] = 0;
    uint32_t serial = 0;
    if (atomic_load(&job->cancel)) {
        db.message_unref(call);
        job->last_ex = EX_CANCEL;
        return NULL;
    }
    bool sent = db.connection_send(s->conn, call, &serial);
    db.message_unref(call);
    if (!sent) return NULL;

    uint64_t deadline = portal_now_ms() + 5000;
    DBusMessage *response = NULL;
    bool returned = false;
    while (!atomic_load(&job->cancel)) {
        uint64_t now = portal_now_ms();
        if (now >= deadline) { job->last_ex = EX_TIMEOUT; break; }
        DBusMessage *msg = db.connection_pop_message(s->conn);
        if (!msg) {
            int slice = deadline - now > 50 ? 50 : (int)(deadline - now);
            if (!db.connection_read_write(s->conn, slice)) { job->last_ex = EX_IO; break; }
            continue;
        }
        const char *from = db.message_get_sender(msg);
        int mtype = db.message_get_type(msg);
        bool bus_err = !returned && from && !strcmp(from, bus) &&
                       mtype == DBUS_MESSAGE_TYPE_ERROR &&
                       db.message_get_reply_serial(msg) == serial;
        if (!from || (strcmp(from, sender) && !bus_err)) {
            db.message_unref(msg);
            continue;
        }
        const char *path = db.message_get_path(msg);
        if (!returned && db.message_get_reply_serial(msg) == serial) {
            if (mtype != DBUS_MESSAGE_TYPE_METHOD_RETURN) {
                if (mtype == DBUS_MESSAGE_TYPE_ERROR) {
                    const char *ename = db.message_get_error_name(msg);
                    if (ename) snprintf(job->dbus_err, sizeof job->dbus_err, "%s", ename);
                    if (is_denied_dbus_error(ename)) job->denied = true;
                    job->last_ex = EX_ERROR;
                } else {
                    job->last_ex = EX_BAD_REPLY;
                }
                db.message_unref(msg);
                break;
            }
            if (!request) { job->last_ex = EX_OK; return msg; }
            DBusMessageIter it;
            const char *handle = NULL;
            if (db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_OBJECT_PATH)
                db.message_iter_get_basic(&it, &handle);
            bool valid = handle && object_path(handle) && !strcmp(handle, request);
            db.message_unref(msg);
            if (!valid) { job->last_ex = EX_BAD_REPLY; break; }
            returned = true;
            deadline = portal_now_ms() + (uint64_t)timeout_ms;
        } else if (request && !response && db.message_is_signal(msg, request_iface, "Response") &&
                   path && !strcmp(path, request)) {
            response = msg;
        } else {
            db.message_unref(msg);
        }
        if (returned && response) { job->last_ex = EX_OK; return response; }
    }
    if (atomic_load(&job->cancel)) job->last_ex = EX_CANCEL;
    if (response) db.message_unref(response);
    if (request) send_close(s, request, request_iface);
    return NULL;
}

static DBusMessage *bus_call(PortalJob *job, const char *method, const char *arg) {
    DBusMessage *call = db.message_new_method_call(bus, "/org/freedesktop/DBus", bus, method);
    if (!call) return NULL;
    DBusMessageIter it;
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &arg);
    if (!strcmp(method, "StartServiceByName")) {
        uint32_t flags = 0;
        db.message_iter_append_basic(&it, DBUS_TYPE_UINT32, &flags);
    }
    return exchange(job, call, bus, NULL, 0);
}

// Pin one unique owner for all calls and signals on this session. GetNameOwner
// does not auto-activate a stopped portal, so allow one activation and refresh.
static bool resolve_owner(PortalJob *job) {
    DBusMessage *rep = bus_call(job, "GetNameOwner", desktop);
    if (!rep && !job->denied && !atomic_load(&job->cancel)) {
        rep = bus_call(job, "StartServiceByName", desktop);
        if (!rep) return false;
        db.message_unref(rep);
        rep = bus_call(job, "GetNameOwner", desktop);
    }
    if (!rep) return false;
    const char *owner = NULL;
    DBusMessageIter it;
    if (db.message_iter_init(rep, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING)
        db.message_iter_get_basic(&it, &owner);
    bool valid = unique_name(owner);
    if (valid) strcpy(job->session.owner, owner);
    db.message_unref(rep);
    return valid;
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
                    if (v && strlen(v) < cap) {
                        strcpy(out, v);
                        return true;
                    }
                }
            }
        }
        db.message_iter_next(&arr);
    }
    return false;
}

static bool extract_first_stream(DBusMessage *msg, uint32_t *out_node, uint32_t *out_w,
                                 uint32_t *out_h, uint32_t *out_source_type) {
    DBusMessageIter it, arr;
    *out_node = 0; *out_w = 0; *out_h = 0; *out_source_type = 0;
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
                            } else if (pk && strcmp(pk, "source_type") == 0 && db.message_iter_next(&pe) &&
                                       db.message_iter_get_arg_type(&pe) == DBUS_TYPE_VARIANT) {
                                db.message_iter_recurse(&pe, &pv);
                                if (db.message_iter_get_arg_type(&pv) == DBUS_TYPE_UINT32)
                                    db.message_iter_get_basic(&pv, out_source_type);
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
    while ((size_t)(end - p) > (size_t)pl) {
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
    if (end - q >= 4 && memcmp(q, "true", 4) == 0) return true;
    if (end - q >= 5 && memcmp(q, "false", 5) == 0) return false;
    return def;
}

static size_t portal_json_escape(const char *src, char *dst, size_t cap) {
    size_t j = 0;
    for (size_t i = 0; src && src[i] && j + 2 < cap; ++i) {
        unsigned char c = (unsigned char)src[i];
        if (c == '"' || c == '\\') { dst[j++] = '\\'; dst[j++] = (char)c; }
        else if (c >= 0x20) dst[j++] = (char)c;
    }
    dst[j] = '\0';
    return j;
}

// Only the supervisor reads or rewrites this flat map. A restore consumes its
// single-use grant *before* showing a dialog, even if the daemon exits mid-flow.
// A new grant is saved only after OpenPipeWireRemote succeeds.
static const char *end_quote(const char *s) {
    while (*s && *s != '"') {
        if ((unsigned char)*s < 0x20) return NULL;
        if (*s == '\\') {
            if (s[1] != '\\' && s[1] != '"') return NULL;
            ++s;
        }
        ++s;
    }
    return *s ? s : NULL;
}

static const char *grant_space(const char *s) { return s + strspn(s, " \t\r\n"); }

static bool grant(const char *dir, const char *key, const char *token, char *take) {
    char path[PATH_MAX], tmp[PATH_MAX + 16], ke[320], te[512];
    int n = snprintf(path, sizeof path, "%s/portal-grants.json", dir);
    if (!*dir || !*key || n <= 0 || (size_t)n >= sizeof path) return false;
    portal_json_escape(key, ke, sizeof ke);
    portal_json_escape(token, te, sizeof te);
    static bool warned;
    char existing[16384] = "{}", out[16384];
    size_t pos = 1;
    out[0] = '{';
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0 && errno != ENOENT) return false;
    if (fd >= 0) {
        struct stat st;
        if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0) { close(fd); return false; }
        if ((uint64_t)st.st_size >= sizeof existing) { close(fd); goto corrupt; }
        ssize_t got = read(fd, existing, (size_t)st.st_size);
        close(fd);
        if (got != st.st_size) return false;
        existing[got] = 0;
        pthread_once(&db_once, load_dbus);
        if (memchr(existing, 0, (size_t)got) || (db.ok && !db.validate_utf8(existing, NULL))) goto corrupt;
    }
    bool found = false;
    const char *p = grant_space(existing);
    if (*p != '{') goto corrupt;
    p = grant_space(p + 1);
    while (*p == '"') {
        const char *k = end_quote(p + 1);
        const char *colon = k ? grant_space(k + 1) : NULL;
        const char *v = colon && *colon == ':' ? grant_space(colon + 1) : NULL;
        const char *end = v && *v == '"' ? end_quote(v + 1) : NULL;
        if (!end) goto corrupt;
        if (strlen(ke) == (size_t)(k - p - 1) && !memcmp(p + 1, ke, strlen(ke))) {
            found = true;
            if (take) {
                size_t len = 0;
                for (++v; v < end && len < 255; ++v) {
                    if (*v == '\\') ++v;
                    take[len++] = *v;
                }
                take[len] = 0;
                if (v != end) take[0] = 0;
            }
        } else {
            size_t len = (size_t)(end - p + 1);
            if (pos + len + (pos > 1) + 1 >= sizeof out) goto corrupt;
            if (pos > 1) out[pos++] = ',';
            memcpy(out + pos, p, len);
            pos += len;
        }
        p = grant_space(end + 1);
        if (*p != ',') break;
        p = grant_space(p + 1);
        if (*p != '"') goto corrupt;
    }
    if (*p != '}' || *grant_space(p + 1)) goto corrupt;
    if (!found && !*te) return !take;
    goto save;

corrupt:
    if (!warned) fprintf(stderr, "warning: invalid portal-grants.json; the next screen selection will replace it\n");
    warned = true;
    if (take) take[0] = 0;
    if (!*te) return false;
    pos = 1;
save:
    if (*te) {
        n = snprintf(out + pos, sizeof out - pos, "%s\"%s\":\"%s\"", pos > 1 ? "," : "", ke, te);
        if (n < 0 || (size_t)n + 2 > sizeof out - pos) return false;
        pos += (size_t)n;
    }
    out[pos++] = '}';
    snprintf(tmp, sizeof tmp, "%s.XXXXXX", path);
#ifdef __linux__
    fd = mkostemp(tmp, O_CLOEXEC);
#else
    fd = mkstemp(tmp);
#endif
    if (fd < 0) return false;
    (void)fchmod(fd, 0600);
    size_t wrote = 0;
    while (wrote < pos) {
        ssize_t w = write(fd, out + wrote, pos - wrote);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) break;
        wrote += (size_t)w;
    }
    if (close(fd) == 0 && wrote == pos && rename(tmp, path) == 0) return true;
    unlink(tmp);
    return false;
}

/* Refuse a stream of the wrong kind with tab-name-neutral guidance (matching
 * crates/isocast-platform-linux/src/portal.rs check_shared). A portal that
 * omits source_type (or reports an unrecognized value) is trusted. */
static bool check_shared_type(uint32_t requested_types, uint32_t shared_type,
                              bool is_pick, char *err, size_t cap) {
    if (shared_type != 1u && shared_type != 2u && shared_type != 4u) return true;
    const char *again = is_pick ? "choose again and pick" : "start the source again and choose";
    if (requested_types == 2u) {
        if (shared_type == 2u) return true;
        const char *got = (shared_type == 4u) ? "region or virtual screen" : "screen";
        snprintf(err, cap,
                 "window source: a %s was chosen in the desktop's sharing dialog, not a window; "
                 "%s a window, or use a display source to record a screen",
                 got, again);
        return false;
    }
    if (shared_type == 1u || shared_type == 4u) return true;
    snprintf(err, cap,
             "display source: a window was chosen in the desktop's sharing dialog, not a screen; "
             "%s a screen, or use a window source to record one window",
             again);
    return false;
}

/* Read-only check for a non-empty remembered restore token; never consumes or
 * rewrites portal-grants.json. */
static bool grant_exists(const char *dir, const char *key) {
    char path[PATH_MAX], ke[320], existing[16384];
    int n = snprintf(path, sizeof path, "%s/portal-grants.json", dir);
    if (!*dir || !*key || n <= 0 || (size_t)n >= sizeof path) return false;
    portal_json_escape(key, ke, sizeof ke);
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return false;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size <= 0 ||
        (uint64_t)st.st_size >= sizeof existing) {
        close(fd);
        return false;
    }
    ssize_t got = read(fd, existing, (size_t)st.st_size);
    close(fd);
    if (got != st.st_size || memchr(existing, 0, (size_t)got)) return false;
    existing[got] = 0;
    const char *p = grant_space(existing);
    if (*p != '{') return false;
    p = grant_space(p + 1);
    size_t klen = strlen(ke);
    while (*p == '"') {
        const char *k = end_quote(p + 1);
        const char *colon = k ? grant_space(k + 1) : NULL;
        const char *v = colon && *colon == ':' ? grant_space(colon + 1) : NULL;
        const char *end = v && *v == '"' ? end_quote(v + 1) : NULL;
        if (!end) return false;
        if (klen == (size_t)(k - p - 1) && !memcmp(p + 1, ke, klen)) {
            return end > v + 1;
        }
        p = grant_space(end + 1);
        if (*p != ',') break;
        p = grant_space(p + 1);
        if (*p != '"') return false;
    }
    return false;
}

enum Step { CREATE, SELECT_SOURCES, START, OPEN_REMOTE };

static DBusMessage *portal_call(PortalJob *job, enum Step step) {
    static const char *const methods[] = {"CreateSession", "SelectSources", "Start", "OpenPipeWireRemote"};
    PortalSession *s = &job->session;
    char token[33], request[256], rule[512];
    if (step != CREATE && !object_path(s->session_path)) return NULL;
    if (step != OPEN_REMOTE) {
        const char *name = db.bus_get_unique_name(s->conn);
        if (!unique_name(name)) return NULL;
        random_token(token);
        snprintf(request, sizeof request, "/org/freedesktop/portal/desktop/request/1_%s/%s", name + 3, token);
        if (!object_path(request)) return NULL;
        int n = snprintf(rule, sizeof rule,
            "type='signal',sender='%s',interface='%s',member='Response',path='%s'",
            s->owner, request_iface, request);
        if (n < 0 || (size_t)n >= sizeof rule) return NULL;
        DBusMessage *added = bus_call(job, "AddMatch", rule);
        if (!added) return NULL;
        db.message_unref(added);
    }
    DBusMessage *call = db.message_new_method_call(s->owner, "/org/freedesktop/portal/desktop",
                                                   "org.freedesktop.portal.ScreenCast", methods[step]);
    if (!call) return NULL;
    DBusMessageIter it, dict;
    db.message_iter_init_append(call, &it);
    if (step != CREATE) {
        const char *path = s->session_path;
        db.message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &path);
    }
    if (step == START) {
        const char *parent = "";
        db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent);
    }
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    if (step != OPEN_REMOTE) append_dict_str(&dict, "handle_token", token);
    if (step == CREATE) {
        char session_token[33];
        random_token(session_token);
        append_dict_str(&dict, "session_handle_token", session_token);
    } else if (step == SELECT_SOURCES) {
        append_dict_u32(&dict, "types", job->types);
        append_dict_bool(&dict, "multiple", 0);
        append_dict_u32(&dict, "cursor_mode", job->cursor ? 2u : 1u);
        append_dict_u32(&dict, "persist_mode", 2u);
        if (*job->token) append_dict_str(&dict, "restore_token", job->token);
    }
    db.message_iter_close_container(&it, &dict);
    int timeout = step == START ? (*job->token ? 15000 : 180000) : 5000;
    DBusMessage *msg = exchange(job, call, s->owner, step == OPEN_REMOTE ? NULL : request, timeout);
    if (!msg) {
        if (job->denied) {
            strcpy(job->error, "screen sharing denied by desktop portal");
        } else if (job->last_ex == EX_TIMEOUT) {
            if (step == START) strcpy(job->error, "sharing dialog timed out");
        } else if (job->last_ex == EX_ERROR) {
            /* Rust wraps connect() (CreateSession) and OpenPipeWireRemote in
             * BackendUnavailable (excluding denials); SelectSources/Start fall
             * back only on PortalNotFound / RequiresVersion / PortalError::Failed. */
            if (step == CREATE || step == OPEN_REMOTE || is_backend_dbus_error(job->dbus_err))
                job->backend_failed = true;
        } else if (job->last_ex == EX_IO && (step == CREATE || step == OPEN_REMOTE)) {
            job->backend_failed = true;
        }
        return NULL;
    }
    if (step == OPEN_REMOTE) return msg;
    // Match rules belong to this private connection and die with it.
    uint32_t code = UINT32_MAX;
    bool has_code = db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_UINT32;
    if (has_code) db.message_iter_get_basic(&it, &code);
    if (has_code && code == 0) return msg;
    db.message_unref(msg);
    if (has_code && code == 1) {
        job->user_cancelled = true;
        strcpy(job->error, "sharing dialog cancelled");
    } else if (has_code && code == 2) {
        /* ashpd ResponseError::Other: portal backend failed to complete the request. */
        job->backend_failed = true;
    }
    return NULL;
}

static void portal_run_flow(PortalJob *job) {
    PortalSession *s = &job->session;
    job->code = -32002;
    job->backend_failed = false;
    job->denied = false;
    job->user_cancelled = false;
    strcpy(job->error, "libdbus-1.so.3 unavailable on this system");
    pthread_once(&db_once, load_dbus);
    if (atomic_load(&job->cancel)) return;
    if (!db.ok) { job->backend_failed = true; return; }
    if (*job->token && !db.validate_utf8(job->token, NULL)) return;

    DBusError err;
    db.error_init(&err);
    s->conn = db.bus_get_private(DBUS_BUS_SESSION, &err);
    bool conn_denied = !s->conn && is_denied_dbus_error(err.name);
    db.error_free(&err);
    strcpy(job->error, "desktop ScreenCast portal unavailable");
    if (!s->conn) {
        if (conn_denied) { job->denied = true; strcpy(job->error, "session bus access denied"); }
        else job->backend_failed = true;
        return;
    }
    db.connection_set_exit_on_disconnect(s->conn, 0);
    if (!resolve_owner(job)) {
        if (job->denied) strcpy(job->error, "screen sharing denied by desktop portal");
        else if (!atomic_load(&job->cancel) && job->last_ex != EX_TIMEOUT) job->backend_failed = true;
        return;
    }

    strcpy(job->error, "ScreenCast CreateSession failed");
    DBusMessage *msg = portal_call(job, CREATE);
    if (!msg) return;
    bool valid = extract_dict_str(msg, "session_handle", s->session_path, sizeof s->session_path) &&
                 object_path(s->session_path);
    db.message_unref(msg);
    if (!valid) return;

    job->code = -32000;
    strcpy(job->error, "SelectSources failed");
    msg = portal_call(job, SELECT_SOURCES);
    if (!msg) return;
    db.message_unref(msg);

    strcpy(job->error, "ScreenCast Start failed or timed out");
    msg = portal_call(job, START);
    if (!msg) return;
    uint32_t source_type = 0;
    valid = extract_first_stream(msg, &s->node_id, &s->width, &s->height, &source_type);
    extract_dict_str(msg, "restore_token", job->replacement, sizeof job->replacement);
    db.message_unref(msg);
    /* An empty/invalid stream list or wrong source_type after Start is not a backend failure (no X11 fallback). */
    if (!valid) { strcpy(job->error, "desktop portal returned no PipeWire stream"); return; }
    if (!check_shared_type(job->types, source_type, job->is_pick, job->error, sizeof job->error)) {
        job->replacement[0] = '\0';
        return;
    }

    strcpy(job->error, "OpenPipeWireRemote failed");
    msg = portal_call(job, OPEN_REMOTE);
    if (!msg) return;
    DBusMessageIter it;
    if (db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD)
        db.message_iter_get_basic(&it, &s->pw_fd);
    db.message_unref(msg);
    if (s->pw_fd < 0) { job->backend_failed = true; return; }
    (void)fcntl(s->pw_fd, F_SETFD, FD_CLOEXEC);
    strcpy(s->key, job->key);
    job->code = 0;
}

// The reactor and renderer only copy requests/results under this lock. A
// supervisor serializes grant-file updates and joins completed workers; no
// file I/O, D-Bus calls or joins run under portal_lock. Slot zero is reserved
// for the interactive picker, even when all restore workers are busy.
static pthread_mutex_t portal_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static pthread_t supervisor;
static bool started, stopping;
static PortalJob jobs[1 + MAX_RESTORES];
static PortalSession sessions[PORTAL_MAX];
static uint64_t next_id = 1;
static char failed[MAX_FAILED][160];
static size_t failed_count;

static size_t failed_index(const char *key) {
    for (size_t i = 0; i < failed_count; ++i)
        if (!strcmp(failed[i], key)) return i;
    return failed_count;
}

static PortalJob *restoring(const char *key) {
    for (int i = 1; i <= MAX_RESTORES; ++i)
        if (jobs[i].state != IDLE && !strcmp(jobs[i].key, key)) return &jobs[i];
    return NULL;
}

static void *iso_portal_pick(void *arg) {
    PortalJob *job = arg;
    portal_run_flow(job);
    /* Fall back to live X11 picker only on portal technical failure during an
     * interactive pick on an X11 session (never on user cancel or silent restore). */
    if (job->code != 0 && job == jobs && job->backend_failed && !job->denied &&
        !job->user_cancelled && !atomic_load(&job->cancel) && iso_x11_session() != 0) {
        drop_session(&job->session);
        uint64_t xh = 0;
        uint32_t xw = 0, xh_px = 0;
        char xerr[160] = {0};
        if (iso_x11_pick(job->types == 2u ? 1u : 0u, job->cursor ? 1u : 0u, &job->cancel,
                         &xh, &xw, &xh_px, xerr, sizeof(xerr)) == 0 && xh != 0) {
            strcpy(job->session.key, job->key);
            job->session.is_x11 = true;
            job->session.x11_handle = xh;
            job->session.width = xw;
            job->session.height = xh_px;
            job->replacement[0] = 0;
            job->code = 0;
        } else if (xerr[0]) {
            snprintf(job->error, sizeof(job->error), "%s", xerr);
        }
    }
    pthread_mutex_lock(&portal_lock);
    job->state = DONE;
    pthread_cond_signal(&changed);
    pthread_mutex_unlock(&portal_lock);
    return NULL;
}

static PortalSession *handoff_slot(const char *key) {
    PortalSession *slot = NULL;
    for (int i = 0; i < PORTAL_MAX; ++i) {
        PortalSession *s = &sessions[i];
        if (!s->id) slot = s;
        else if ((s->pw_fd >= 0 || s->x11_handle != 0) && !strcmp(s->key, key)) return s;
    }
    return slot;
}

// Called by the supervisor with the lock held. Keep the job busy until
// persistence and handoff agree. Only this thread installs or removes slots.
static void finish_job(PortalJob *job) {
    bool pick = job == jobs;
    PortalSession discard = { .pw_fd = -1 };
    PortalSession *slot = NULL;
    bool remembered = false;
    if (!job->code && !atomic_load(&job->cancel)) {
        slot = handoff_slot(job->key);
        if (!slot) {
            job->code = -32000;
            strcpy(job->error, "too many active portal sessions");
        } else {
            pthread_mutex_unlock(&portal_lock);
            remembered = grant(job->state_dir, job->key, job->replacement, NULL) && *job->replacement;
            pthread_mutex_lock(&portal_lock);
        }
    }
    bool cancelled = atomic_load(&job->cancel);
    size_t index = failed_index(job->key);
    if (slot && !cancelled) {
        if (slot->id) discard = *slot;
        *slot = job->session;
        slot->id = next_id++;
        slot->expires = portal_now_ms() + HANDOFF_MS;
        if (pick) {
            if (index < failed_count) {
                --failed_count;
                if (index != failed_count) strcpy(failed[index], failed[failed_count]);
            }
            char source[256];
            portal_json_escape(job->source, source, sizeof source);
            snprintf(job->reply, sizeof job->reply,
                "{\"source\":\"%s\",\"width\":%u,\"height\":%u,\"remembered\":%s,\"after_recording\":[]}",
                source, slot->width, slot->height, remembered ? "true" : "false");
        }
    } else {
        discard = job->session;
        if (!pick && index == failed_count && failed_count < MAX_FAILED)
            strcpy(failed[failed_count++], job->key);
        if (pick && !cancelled)
            snprintf(job->reply, sizeof job->reply, "{\"code\":%d,\"message\":\"screen_pick: %s\"}",
                     job->code, job->error);
    }
    job->session = (PortalSession){ .pw_fd = -1 };
    if (slot && !cancelled) job->handoff_id = slot->id;
    if (remembered && cancelled) {
        pthread_mutex_unlock(&portal_lock);
        grant(job->state_dir, job->key, "", NULL);
        pthread_mutex_lock(&portal_lock);
    }
    job->state = pick && !cancelled ? REPLY : IDLE;
    pthread_mutex_unlock(&portal_lock);
    drop_session(&discard);
    pthread_mutex_lock(&portal_lock);
}

static void start_job(PortalJob *job) {
    pthread_mutex_unlock(&portal_lock);
    bool ready = job == jobs || (grant(job->state_dir, job->key, "", job->token) && *job->token);
    bool launched = ready && !atomic_load(&job->cancel) &&
                    !pthread_create(&job->thread, NULL, iso_portal_pick, job);
    pthread_mutex_lock(&portal_lock);
    if (!launched) {
        job->code = -32000;
        strcpy(job->error, "could not start portal worker");
        finish_job(job);
    }
}

static void wait_for_change(uint64_t deadline) {
    if (deadline == UINT64_MAX) {
        pthread_cond_wait(&changed, &portal_lock);
        return;
    }
#ifdef __linux__
    struct timespec ts = { (time_t)(deadline / 1000), (long)(deadline % 1000) * 1000000L };
    pthread_cond_clockwait(&changed, &portal_lock, CLOCK_MONOTONIC, &ts);
#else
    uint64_t now = portal_now_ms();
    if (now >= deadline) return;
    uint64_t ms = deadline - now;
    struct timespec ts = { (time_t)(ms / 1000), (long)(ms % 1000) * 1000000L };
    pthread_cond_timedwait_relative_np(&changed, &portal_lock, &ts);
#endif
}

static void *supervise(void *unused) {
    (void)unused;
    pthread_mutex_lock(&portal_lock);
    for (;;) {
        // A disconnect can race completion, before the reactor accepts the
        // reply. Revoke the unpublished grant and close its handoff as well.
        PortalJob *pick = jobs;
        if (pick->state == REPLY && atomic_load(&pick->cancel)) {
            if (pick->handoff_id) {
                for (int i = 0; i < PORTAL_MAX; ++i)
                    if (sessions[i].id == pick->handoff_id) sessions[i].expires = 0;
                pthread_mutex_unlock(&portal_lock);
                grant(pick->state_dir, pick->key, "", NULL);
                pthread_mutex_lock(&portal_lock);
            }
            pick->state = IDLE;
            continue;
        }
        uint64_t next = UINT64_MAX, now = portal_now_ms();
        PortalSession *expired = NULL;
        for (int i = 0; i < PORTAL_MAX; ++i) {
            PortalSession *s = &sessions[i];
            if (!s->id) continue;
            if (stopping || s->expires <= now) { expired = s; break; }
            if (s->expires < next) next = s->expires;
        }
        if (expired) {
            if (jobs[0].state == REPLY && jobs[0].handoff_id == expired->id)
                strcpy(jobs[0].reply, "{\"code\":-32000,\"message\":\"screen_pick: handoff expired\"}");
            PortalSession old = *expired;
            *expired = (PortalSession){ .pw_fd = -1 };
            pthread_mutex_unlock(&portal_lock);
            drop_session(&old);
            pthread_mutex_lock(&portal_lock);
            continue;
        }
        bool active = false;
        PortalJob *ready = NULL;
        for (int i = 0; i <= MAX_RESTORES; ++i) {
            PortalJob *job = &jobs[i];
            if (job->state == IDLE || job->state == REPLY) continue;
            active = true;
            if (job->state == DONE) { ready = job; break; }
            // A fresh choice supersedes a restore. Finish disposing of the
            // old single-use grant before installing a new one for this key.
            if (job->state == QUEUED && (i || !restoring(job->key))) ready = job;
        }
        if (!ready) {
            if (stopping && !active) break;
            wait_for_change(next);
        } else if (ready->state == DONE) {
            pthread_mutex_unlock(&portal_lock);
            pthread_join(ready->thread, NULL);
            pthread_mutex_lock(&portal_lock);
            finish_job(ready);
        } else {
            ready->state = RUNNING;
            start_job(ready);
        }
    }
    pthread_mutex_unlock(&portal_lock);
    return NULL;
}

static bool enqueue(PortalJob *job, const char *key, const char *dir, uint32_t types, bool cursor) {
    if (stopping) return false;
    if (!started) {
        if (pthread_create(&supervisor, NULL, supervise, NULL)) return false;
        started = true;
    }
    memset(job, 0, sizeof *job);
    atomic_init(&job->cancel, false);
    job->session.pw_fd = -1;
    job->state = QUEUED;
    strcpy(job->key, key);
    strcpy(job->state_dir, dir);
    job->types = types;
    job->cursor = cursor;
    job->is_pick = (job == jobs);
    pthread_cond_signal(&changed);
    return true;
}

uint64_t iso_portal_pick_start(const uint8_t *args, size_t alen, uint8_t *out, size_t cap) {
    if (!args || !out || cap < 128) return 0;
    char source[128], kind[32], key[160], dir[PATH_MAX];
    const char *json = (const char *)args;
    if (!json_str_field(json, alen, "source", source, sizeof source) ||
        !json_str_field(json, alen, "kind", kind, sizeof kind) ||
        !json_str_field(json, alen, "key", key, sizeof key) || !*key ||
        !json_str_field(json, alen, "state_dir", dir, sizeof dir))
        return snprintf((char *)out, cap, "{\"code\":-32602,\"message\":\"screen_pick: invalid source or path\"}");
    bool cursor = json_bool_field(json, alen, "cursor", true);
    const char *reply = "{}";
    pthread_mutex_lock(&portal_lock);
    if (jobs[0].state != IDLE) {
        reply = "{\"code\":-32001,\"message\":\"screen_pick: another sharing dialog is already open\"}";
    } else if (enqueue(jobs, key, dir, !strcmp(kind, "window") ? 2u : 1u, cursor)) {
        strcpy(jobs[0].source, source);
        PortalJob *other = restoring(key);
        if (other) atomic_store(&other->cancel, true);
    } else {
        reply = "{\"code\":-32000,\"message\":\"screen_pick: could not start portal supervisor\"}";
    }
    pthread_mutex_unlock(&portal_lock);
    return snprintf((char *)out, cap, "%s", reply);
}

uint64_t iso_portal_pick_poll(uint8_t *out, size_t cap) {
    if (!out || cap < sizeof jobs[0].reply) return 0;
    pthread_mutex_lock(&portal_lock);
    bool done = jobs[0].state == REPLY && !atomic_load(&jobs[0].cancel);
    int n = snprintf((char *)out, cap, "%s", done ? jobs[0].reply : "null");
    if (done) jobs[0].state = IDLE;
    pthread_mutex_unlock(&portal_lock);
    return (uint64_t)n;
}

uint64_t iso_portal_selection(const uint8_t *args, size_t alen, uint8_t *out, size_t cap) {
    if (!args || !out || cap < 64) return 0;
    char key[160], dir[PATH_MAX];
    const char *json = (const char *)args;
    if (!json_str_field(json, alen, "key", key, sizeof key) || !*key ||
        !json_str_field(json, alen, "state_dir", dir, sizeof dir)) {
        return 0;
    }
    bool live = false, restoring_now = false, is_failed = false;
    uint32_t w = 0, h = 0;
    uint64_t now = portal_now_ms();
    pthread_mutex_lock(&portal_lock);
    for (int i = 0; i < PORTAL_MAX; ++i) {
        PortalSession *s = &sessions[i];
        if (s->id && !strcmp(s->key, key) && s->expires > now) {
            live = true;
            w = s->width;
            h = s->height;
            break;
        }
    }
    if (!live) {
        restoring_now = restoring(key) != NULL;
        is_failed = failed_index(key) != failed_count;
    }
    pthread_mutex_unlock(&portal_lock);
    int n;
    if (live) {
        n = snprintf((char *)out, cap, "{\"state\":\"live\",\"width\":%u,\"height\":%u}", w, h);
    } else if (restoring_now || (!is_failed && grant_exists(dir, key))) {
        n = snprintf((char *)out, cap, "{\"state\":\"remembered\",\"width\":0,\"height\":0}");
    } else {
        n = snprintf((char *)out, cap, "{\"state\":\"needs_pick\"}");
    }
    return (n > 0 && (size_t)n < cap) ? (uint64_t)n : 0;
}

void iso_portal_pick_cancel(void) {
    pthread_mutex_lock(&portal_lock);
    if (jobs[0].state != IDLE) atomic_store(&jobs[0].cancel, true);
    pthread_cond_signal(&changed);
    pthread_mutex_unlock(&portal_lock);
}

bool iso_portal_claim_ex(const uint8_t *key_b, size_t klen, uint32_t kind, bool cursor,
                         const uint8_t *dir_b, size_t dlen,
                         int32_t *out_fd, uint32_t *out_node, uint64_t *out_session,
                         uint32_t *out_is_x11, uint64_t *out_x11_handle) {
    if (!key_b || !klen || klen >= 160 || memchr(key_b, 0, klen) ||
        !dir_b || dlen >= PATH_MAX || memchr(dir_b, 0, dlen) ||
        !out_fd || !out_node || !out_session || !out_is_x11 || !out_x11_handle) return false;
    *out_fd = -1;
    *out_node = 0;
    *out_session = 0;
    *out_is_x11 = 0;
    *out_x11_handle = 0;
    char key[160], dir[PATH_MAX];
    memcpy(key, key_b, klen);
    key[klen] = 0;
    memcpy(dir, dir_b, dlen);
    dir[dlen] = 0;

    bool claimed = false;
    pthread_mutex_lock(&portal_lock);
    if (stopping || (jobs[0].state != IDLE && !strcmp(jobs[0].key, key)) || restoring(key)) goto done;
    for (int i = 0; i < PORTAL_MAX; ++i) {
        PortalSession *s = &sessions[i];
        if (!s->id || (s->pw_fd < 0 && !s->x11_handle) || strcmp(s->key, key) || s->expires <= portal_now_ms()) continue;
        *out_session = s->id;
        if (s->is_x11 && s->x11_handle) {
            *out_is_x11 = 1u;
            *out_x11_handle = s->x11_handle;
            s->x11_handle = 0;
        } else {
            *out_fd = s->pw_fd;
            *out_node = s->node_id;
            s->pw_fd = -1; // caller closes the FD after PipeWire duplicates it
        }
        s->expires = UINT64_MAX;
        claimed = true;
        goto done;
    }
    // Fail closed if the negative cache is full. Fresh picks still work.
    if (failed_count == MAX_FAILED || failed_index(key) != failed_count || !handoff_slot(key)) goto done;
    for (int i = 1; i <= MAX_RESTORES; ++i) {
        if (jobs[i].state != IDLE) continue;
        enqueue(&jobs[i], key, dir, kind == 1u ? 2u : 1u, cursor);
        break;
    }
done:
    pthread_mutex_unlock(&portal_lock);
    return claimed;
}

void iso_portal_release(uint64_t id);

bool iso_portal_claim(const uint8_t *key_b, size_t klen, uint32_t kind, bool cursor,
                      const uint8_t *dir_b, size_t dlen,
                      int32_t *out_fd, uint32_t *out_node, uint64_t *out_session) {
    uint32_t is_x11 = 0;
    uint64_t xh = 0;
    bool ok = iso_portal_claim_ex(key_b, klen, kind, cursor, dir_b, dlen,
                                  out_fd, out_node, out_session, &is_x11, &xh);
    if (ok && is_x11) {
        iso_x11_drop_handle(xh);
        iso_portal_release(*out_session);
        *out_session = 0;
        return false;
    }
    return ok;
}

void iso_portal_release(uint64_t id) {
    if (!id) return;
    pthread_mutex_lock(&portal_lock);
    for (int i = 0; i < PORTAL_MAX; ++i) {
        if (sessions[i].id == id) {
            sessions[i].expires = 0;
            pthread_cond_signal(&changed);
            break;
        }
    }
    pthread_mutex_unlock(&portal_lock);
}

void iso_portal_shutdown(void) {
    pthread_mutex_lock(&portal_lock);
    stopping = true;
    for (int i = 0; i <= MAX_RESTORES; ++i)
        if (jobs[i].state != IDLE) atomic_store(&jobs[i].cancel, true);
    pthread_cond_signal(&changed);
    pthread_mutex_unlock(&portal_lock);
    if (started) pthread_join(supervisor, NULL);
    pthread_mutex_lock(&portal_lock);
    jobs[0].state = IDLE;
    failed_count = 0;
    started = stopping = false;
    pthread_mutex_unlock(&portal_lock);
}

void iso_close_fd(int32_t fd) {
    if (fd >= 0) close(fd);
}
static _Thread_local int staged_pw_fd = -1;
void iso_portal_stage_fd(int32_t fd) { staged_pw_fd = fd; }
int32_t iso_portal_take_fd(void) { int fd = staged_pw_fd; staged_pw_fd = -1; return fd; }
