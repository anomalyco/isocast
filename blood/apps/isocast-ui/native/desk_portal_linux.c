#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Non-blocking Linux file dialogs and external http/https URL opening for
// isocast-ui. Uses org.freedesktop.portal.FileChooser and OpenURI over
// libdbus-1.so.3 loaded lazily via dlopen (zero compile-time header dependency,
// zero DT_NEEDED entries, matching isocastd-linux/native/portal.c). Falls back
// to zenity/kdialog for file dialogs and xdg-open for URLs when no portal is
// available. Never invokes a shell and closes all fds >= 3 in children.
//
// Avoid scanf/strtol families so no GLIBC_2.38 symbols are imported.

extern char **environ;
extern void ish_linux_desk_say(const char *text);

enum {
    PICK_OPEN_ONE = 1,
    PICK_OPEN_MULTI = 2,
    PICK_FOLDER = 3,
};

enum {
    RESULT_MAX_BYTES = 1048576,
    RESULT_MAX_ITEMS = 4096,
    URL_MAX_BYTES = 65536,
    EXT_MAX_COUNT = 64,
    EXT_MAX_LEN = 32,
    BUS_CALL_TIMEOUT_MS = 5000,
    OPENURI_RESP_TIMEOUT_MS = 60000,
    XDG_WAIT_MS = 1500,
};

typedef enum {
    OUT_UNAVAILABLE = 0, // No portal/interface; caller may try CLI fallback.
    OUT_OK_URIS = 1,     // NUL-separated file:// URIs in buf.
    OUT_OK_PATHS = 2,    // NUL-separated raw paths in buf.
    OUT_CANCEL = 3,      // User cancelled or app cancelled (silent).
    OUT_ERR = 4,         // Portal/tool failed.
} OpOutcome;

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
    DBUS_MESSAGE_TYPE_METHOD_RETURN = 2,
    DBUS_MESSAGE_TYPE_ERROR = 3,
    DBUS_TYPE_INVALID = 0,
    DBUS_TYPE_BYTE = 'y',
    DBUS_TYPE_BOOLEAN = 'b',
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
    dbus_bool_t (*connection_get_unix_fd)(DBusConnection *, int *);
    dbus_bool_t (*connection_has_messages_to_send)(DBusConnection *);
    const char *(*bus_get_unique_name)(DBusConnection *);
    DBusMessage *(*message_new_method_call)(const char *, const char *, const char *, const char *);
    void (*message_unref)(DBusMessage *);
    dbus_bool_t (*connection_send)(DBusConnection *, DBusMessage *, uint32_t *);
    void (*message_set_no_reply)(DBusMessage *, dbus_bool_t);
    const char *(*message_get_sender)(DBusMessage *);
    const char *(*message_get_error_name)(DBusMessage *);
    uint32_t (*message_get_reply_serial)(DBusMessage *);
    int (*message_get_type)(DBusMessage *);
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
    SYM(connection_get_unix_fd, "dbus_connection_get_unix_fd");
    SYM(connection_has_messages_to_send, "dbus_connection_has_messages_to_send");
    SYM(bus_get_unique_name, "dbus_bus_get_unique_name");
    SYM(message_new_method_call, "dbus_message_new_method_call");
    SYM(message_unref, "dbus_message_unref");
    SYM(connection_send, "dbus_connection_send");
    SYM(message_set_no_reply, "dbus_message_set_no_reply");
    SYM(message_get_sender, "dbus_message_get_sender");
    SYM(message_get_error_name, "dbus_message_get_error_name");
    SYM(message_get_reply_serial, "dbus_message_get_reply_serial");
    SYM(message_get_type, "dbus_message_get_type");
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

static const char PORTAL_NAME[] = "org.freedesktop.portal.Desktop";
static const char PORTAL_PATH[] = "/org/freedesktop/portal/desktop";
static const char FILE_CHOOSER_IFACE[] = "org.freedesktop.portal.FileChooser";
static const char OPEN_URI_IFACE[] = "org.freedesktop.portal.OpenURI";
static const char REQUEST_IFACE[] = "org.freedesktop.portal.Request";
static const char DBUS_NAME[] = "org.freedesktop.DBus";
static const char DBUS_PATH[] = "/org/freedesktop/DBus";

// --- Small helpers ---

static void wipe_bytes(void *ptr, size_t n) {
    if (!ptr || n == 0) return;
    volatile uint8_t *p = (volatile uint8_t *)ptr;
    for (size_t i = 0; i < n; ++i) p[i] = 0;
}

static uint64_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static void sleep_ms(int ms) {
    if (ms <= 0) return;
    struct timespec ts = { .tv_sec = ms / 1000, .tv_nsec = (long)(ms % 1000) * 1000000L };
    while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {}
}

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

static char ascii_lower(char c) {
    return (c >= 'A' && c <= 'Z') ? (char)(c + ('a' - 'A')) : c;
}

static char ascii_upper(char c) {
    return (c >= 'a' && c <= 'z') ? (char)(c - ('a' - 'A')) : c;
}

static bool has_prefix_ci(const uint8_t *s, size_t n, const char *pfx) {
    size_t pn = strlen(pfx);
    if (n < pn) return false;
    for (size_t i = 0; i < pn; ++i) {
        if (ascii_lower((char)s[i]) != pfx[i]) return false;
    }
    return true;
}

// Defense-in-depth check matching framex_desk.blood: http:// and https:// only,
// no NUL/controls/whitespace/backslash, non-empty host.
static bool valid_http_url(const uint8_t *url, size_t len) {
    if (!url || len == 0 || len > URL_MAX_BYTES) return false;
    size_t off = 0;
    if (has_prefix_ci(url, len, "https://")) off = 8u;
    else if (has_prefix_ci(url, len, "http://")) off = 7u;
    else return false;
    for (size_t i = 0; i < len; ++i) {
        uint8_t b = url[i];
        if (b <= 0x20u || b == 0x7fu || b == '\\') return false;
        // Reject UTF-8 C1 controls (U+0080..U+009F = 0xC2 0x80..0x9F).
        if (b == 0xc2u && i + 1u < len && url[i + 1u] >= 0x80u && url[i + 1u] <= 0x9fu) return false;
    }
    size_t auth_end = off;
    while (auth_end < len && url[auth_end] != '/' && url[auth_end] != '?' && url[auth_end] != '#') {
        ++auth_end;
    }
    if (auth_end == off) return false;
    size_t host_start = off;
    for (size_t i = off; i < auth_end; ++i) {
        if (url[i] == '@') host_start = i + 1u;
    }
    if (host_start >= auth_end || url[host_start] == ':') return false;
    if (url[host_start] == '[') {
        const uint8_t *rb = memchr(url + host_start + 1u, ']', auth_end - host_start - 1u);
        if (!rb || rb == url + host_start + 1u) return false;
        if (rb + 1 != url + auth_end && rb[1] != ':') return false;
    }
    return true;
}

static bool is_existing_dir(const char *path) {
    if (!path || path[0] != '/') return false;
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

static bool find_in_path(const char *name, char *out, size_t cap) {
    if (!name || !name[0] || strchr(name, '/')) return false;
    size_t nlen = strlen(name);
    const char *env_path = getenv("PATH");
    if (!env_path || !env_path[0]) env_path = "/usr/local/bin:/usr/bin:/bin";
    const char *cur = env_path;
    while (*cur) {
        const char *colon = strchr(cur, ':');
        size_t seg = colon ? (size_t)(colon - cur) : strlen(cur);
        if (seg > 0 && cur[0] == '/' && seg + 1u + nlen < cap) {
            memcpy(out, cur, seg);
            out[seg] = '/';
            memcpy(out + seg + 1u, name, nlen + 1u);
            struct stat st;
            if (access(out, X_OK) == 0 && stat(out, &st) == 0 && S_ISREG(st.st_mode)) {
                return true;
            }
        }
        if (!colon) break;
        cur = colon + 1;
    }
    return false;
}

static int query_max_fd(void) {
    long m = sysconf(_SC_OPEN_MAX);
    if (m < 64) return 4096;
    if (m > 65536) return 65536;
    return (int)m;
}

// Async-signal-safe: closes every descriptor >= first without allocating.
static void close_fds_from(int first, int max_fd) {
#ifdef SYS_close_range
    if (syscall(SYS_close_range, (unsigned int)first, ~0u, 0u) == 0) return;
#endif
    for (int fd = first; fd < max_fd; ++fd) close(fd);
}

static void reset_child_signals(void) {
    signal(SIGPIPE, SIG_DFL);
    signal(SIGINT, SIG_DFL);
    signal(SIGTERM, SIG_DFL);
    signal(SIGCHLD, SIG_DFL);
    sigset_t none;
    sigemptyset(&none);
    sigprocmask(SIG_SETMASK, &none, NULL);
}

static bool valid_ext(const char *s, size_t n) {
    if (n == 0 || n > EXT_MAX_LEN) return false;
    for (size_t i = 0; i < n; ++i) {
        char c = s[i];
        bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                  (c >= '0' && c <= '9') || c == '_' || c == '+' || c == '-';
        if (!ok) return false;
    }
    return true;
}

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} ByteBuf;

static bool buf_push(ByteBuf *b, const void *src, size_t n, size_t limit) {
    if (n > limit || b->len > limit - n) return false;
    if (b->len + n > b->cap) {
        size_t next = b->cap ? b->cap * 2u : 256u;
        while (next < b->len + n) {
            if (next > limit) { next = limit; break; }
            next *= 2u;
        }
        if (next > limit) next = limit;
        if (next < b->len + n) return false;
        uint8_t *nb = realloc(b->data, next);
        if (!nb) return false;
        b->data = nb;
        b->cap = next;
    }
    if (n > 0) memcpy(b->data + b->len, src, n);
    b->len += n;
    return true;
}

static bool buf_push_cstr_nul(ByteBuf *b, const char *s, size_t n, size_t limit) {
    if (!buf_push(b, s, n, limit)) return false;
    uint8_t z = 0;
    return buf_push(b, &z, 1u, limit);
}

static bool make_token(char out[48]) {
    static const char hex[] = "0123456789abcdef";
    uint8_t raw[16];
    size_t got = 0;
    while (got < sizeof raw) {
        ssize_t r = getrandom(raw + got, sizeof raw - got, 0);
        if (r > 0) { got += (size_t)r; continue; }
        if (r < 0 && errno == EINTR) continue;
        return false;
    }
    memcpy(out, "isocast_", 8u);
    for (size_t i = 0; i < sizeof raw; ++i) {
        out[8u + 2u * i] = hex[raw[i] >> 4];
        out[8u + 2u * i + 1u] = hex[raw[i] & 0x0fu];
    }
    out[40] = '\0';
    return true;
}

// --- D-Bus portal helpers ---

typedef struct {
    DBusConnection *conn;
    char owner[64];
    char sender_clean[64];
    atomic_bool *cancel;
    int wake_fd;
} PortalCtx;

static bool valid_object_path(const char *p) {
    if (!p || p[0] != '/' || strlen(p) >= 256u) return false;
    for (size_t i = 1; p[i]; ++i) {
        unsigned char c = (unsigned char)p[i];
        if (c == '/') {
            if (p[i - 1] == '/' || !p[i + 1]) return false;
        } else if (!(c == '_' || (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
                     (c >= '0' && c <= '9'))) {
            return false;
        }
    }
    return true;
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

static bool is_missing_portal_error(const char *err_name) {
    if (!err_name) return false;
    return strcmp(err_name, "org.freedesktop.DBus.Error.ServiceUnknown") == 0 ||
           strcmp(err_name, "org.freedesktop.DBus.Error.NameHasNoOwner") == 0 ||
           strcmp(err_name, "org.freedesktop.DBus.Error.UnknownInterface") == 0 ||
           strcmp(err_name, "org.freedesktop.DBus.Error.UnknownMethod") == 0 ||
           strcmp(err_name, "org.freedesktop.DBus.Error.UnknownObject") == 0 ||
           strcmp(err_name, "org.freedesktop.DBus.Error.NotSupported") == 0;
}

// Avoid libdbus X11 autolaunch (dbus-launch) when no session bus is configured.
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

static void portal_send_close(PortalCtx *ctx, const char *req_path) {
    if (!ctx->conn || !valid_object_path(req_path) || !valid_unique_name(ctx->owner)) return;
    DBusMessage *msg = db.message_new_method_call(ctx->owner, req_path, REQUEST_IFACE, "Close");
    if (!msg) return;
    db.message_set_no_reply(msg, 1u);
    (void)db.connection_send(ctx->conn, msg, NULL);
    db.message_unref(msg);
    for (int i = 0; i < 4 && db.connection_has_messages_to_send(ctx->conn); ++i) {
        if (!db.connection_read_write(ctx->conn, 10)) break;
    }
}

// Waits for incoming D-Bus data, outgoing flush, cancel wake, or timeout_ms (-1 = forever).
// Returns false if disconnected or cancelled.
static bool portal_wait_io(PortalCtx *ctx, int timeout_ms) {
    if (atomic_load(ctx->cancel)) return false;
    int dfd = -1;
    if (!db.connection_get_unix_fd(ctx->conn, &dfd) || dfd < 0) {
        int slice = (timeout_ms < 0 || timeout_ms > 50) ? 50 : timeout_ms;
        return db.connection_read_write(ctx->conn, slice) != 0 && !atomic_load(ctx->cancel);
    }
    struct pollfd pfds[2];
    nfds_t nf = 0;
    pfds[nf].fd = dfd;
    pfds[nf].events = POLLIN | (db.connection_has_messages_to_send(ctx->conn) ? POLLOUT : 0);
    pfds[nf].revents = 0;
    nf++;
    if (ctx->wake_fd >= 0) {
        pfds[nf].fd = ctx->wake_fd;
        pfds[nf].events = POLLIN;
        pfds[nf].revents = 0;
        nf++;
    }
    int rc = poll(pfds, nf, timeout_ms);
    if (rc < 0) return errno == EINTR && !atomic_load(ctx->cancel);
    if (nf == 2 && (pfds[1].revents & POLLIN)) drain_wake(ctx->wake_fd);
    if (atomic_load(ctx->cancel)) return false;
    if (pfds[0].revents & (POLLIN | POLLOUT | POLLERR | POLLHUP)) {
        if (!db.connection_read_write(ctx->conn, 0)) return false;
    }
    return true;
}

static bool portal_owner_lost(DBusMessage *msg, const char *owner) {
    if (!owner[0] || !db.message_is_signal(msg, DBUS_NAME, "NameOwnerChanged")) return false;
    const char *from = db.message_get_sender(msg);
    if (!from || strcmp(from, DBUS_NAME) != 0) return false;
    DBusMessageIter it;
    const char *name = NULL, *old_o = NULL, *new_o = NULL;
    if (!db.message_iter_init(msg, &it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return false;
    db.message_iter_get_basic(&it, &name);
    if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return false;
    db.message_iter_get_basic(&it, &old_o);
    if (!db.message_iter_next(&it) || db.message_iter_get_arg_type(&it) != DBUS_TYPE_STRING) return false;
    db.message_iter_get_basic(&it, &new_o);
    return name && old_o && new_o &&
           strcmp(name, PORTAL_NAME) == 0 && strcmp(old_o, owner) == 0 && strcmp(new_o, owner) != 0;
}

// Sends `call` (taking ownership) and waits for its method return (and, when
// `req_path` is non-NULL, the matching Request.Response signal).
// `resp_timeout_ms` is -1 to wait indefinitely for the user to finish a dialog.
static OpOutcome portal_exchange(PortalCtx *ctx, DBusMessage *call, const char *sender,
                                 const char *req_path, int resp_timeout_ms, DBusMessage **out_msg) {
    *out_msg = NULL;
    uint32_t serial = 0;
    bool sent = !atomic_load(ctx->cancel) && db.connection_send(ctx->conn, call, &serial);
    db.message_unref(call);
    if (!sent) return atomic_load(ctx->cancel) ? OUT_CANCEL : OUT_ERR;
    if (!db.connection_read_write(ctx->conn, 0)) return OUT_ERR;

    char active_req[256] = {0};
    if (req_path) snprintf(active_req, sizeof active_req, "%s", req_path);

    bool has_deadline = true;
    uint64_t deadline = now_ms() + BUS_CALL_TIMEOUT_MS;
    bool returned = false;
    DBusMessage *response = NULL;
    OpOutcome fail_kind = OUT_ERR;

    while (!atomic_load(ctx->cancel)) {
        DBusMessage *msg = db.connection_pop_message(ctx->conn);
        if (!msg) {
            if (!db.connection_read_write(ctx->conn, 0)) {
                fail_kind = atomic_load(ctx->cancel) ? OUT_CANCEL : OUT_ERR;
                break;
            }
            msg = db.connection_pop_message(ctx->conn);
        }
        if (!msg) {
            int wait_ms = -1;
            if (has_deadline) {
                uint64_t now = now_ms();
                if (now >= deadline) { fail_kind = OUT_ERR; break; }
                uint64_t rem = deadline - now;
                wait_ms = rem > (uint64_t)INT_MAX ? INT_MAX : (int)rem;
            }
            if (!portal_wait_io(ctx, wait_ms)) {
                fail_kind = atomic_load(ctx->cancel) ? OUT_CANCEL : OUT_ERR;
                break;
            }
            continue;
        }

        if (req_path && portal_owner_lost(msg, ctx->owner)) {
            db.message_unref(msg);
            fail_kind = OUT_ERR;
            break;
        }

        const char *from = db.message_get_sender(msg);
        bool is_bus_err = !returned && from && strcmp(from, DBUS_NAME) == 0 &&
                          db.message_get_type(msg) == DBUS_MESSAGE_TYPE_ERROR &&
                          db.message_get_reply_serial(msg) == serial;
        if (!is_bus_err && (!from || strcmp(from, sender) != 0)) {
            db.message_unref(msg);
            continue;
        }

        if (!returned && db.message_get_reply_serial(msg) == serial) {
            int mtype = db.message_get_type(msg);
            if (mtype != DBUS_MESSAGE_TYPE_METHOD_RETURN) {
                if (mtype == DBUS_MESSAGE_TYPE_ERROR &&
                    is_missing_portal_error(db.message_get_error_name(msg))) {
                    fail_kind = OUT_UNAVAILABLE;
                } else {
                    fail_kind = OUT_ERR;
                }
                db.message_unref(msg);
                active_req[0] = '\0';
                break;
            }
            if (!req_path) {
                *out_msg = msg;
                return OUT_OK_URIS;
            }
            DBusMessageIter it;
            const char *handle = NULL;
            if (db.message_iter_init(msg, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_OBJECT_PATH) {
                db.message_iter_get_basic(&it, &handle);
            }
            if (!handle || !valid_object_path(handle)) {
                db.message_unref(msg);
                fail_kind = OUT_ERR;
                break;
            }
            if (strcmp(handle, active_req) != 0) {
                // Older portal ignored handle_token: subscribe to the returned handle.
                snprintf(active_req, sizeof active_req, "%s", handle);
                char rule[512];
                int rw = snprintf(rule, sizeof rule,
                    "type='signal',sender='%s',interface='%s',member='Response',path='%s'",
                    ctx->owner, REQUEST_IFACE, active_req);
                if (rw > 0 && (size_t)rw < sizeof rule) {
                    DBusMessage *am = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "AddMatch");
                    if (am) {
                        DBusMessageIter ait;
                        const char *rp = rule;
                        db.message_iter_init_append(am, &ait);
                        db.message_iter_append_basic(&ait, DBUS_TYPE_STRING, &rp);
                        db.message_set_no_reply(am, 1u);
                        (void)db.connection_send(ctx->conn, am, NULL);
                        db.message_unref(am);
                    }
                }
            }
            db.message_unref(msg);
            returned = true;
            if (resp_timeout_ms < 0) {
                has_deadline = false;
            } else {
                has_deadline = true;
                deadline = now_ms() + (uint64_t)resp_timeout_ms;
            }
        } else if (req_path && !response && db.message_is_signal(msg, REQUEST_IFACE, "Response")) {
            const char *path = db.message_get_path(msg);
            if (path && strcmp(path, active_req) == 0) response = msg;
            else db.message_unref(msg);
        } else {
            db.message_unref(msg);
        }

        if (returned && response) {
            *out_msg = response;
            return OUT_OK_URIS;
        }
    }

    if (atomic_load(ctx->cancel)) fail_kind = OUT_CANCEL;
    if (response) db.message_unref(response);
    if (active_req[0]) portal_send_close(ctx, active_req);
    return fail_kind;
}

static OpOutcome portal_bus_call(PortalCtx *ctx, const char *method, const char *arg, DBusMessage **out) {
    *out = NULL;
    DBusMessage *call = db.message_new_method_call(DBUS_NAME, DBUS_PATH, DBUS_NAME, method);
    if (!call) return OUT_ERR;
    DBusMessageIter it;
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &arg);
    if (strcmp(method, "StartServiceByName") == 0) {
        uint32_t flags = 0;
        db.message_iter_append_basic(&it, DBUS_TYPE_UINT32, &flags);
    }
    return portal_exchange(ctx, call, DBUS_NAME, NULL, 0, out);
}

static OpOutcome portal_open(PortalCtx *ctx, atomic_bool *cancel, int wake_fd) {
    memset(ctx, 0, sizeof *ctx);
    ctx->cancel = cancel;
    ctx->wake_fd = wake_fd;
    if (!session_bus_present()) return OUT_UNAVAILABLE;
    pthread_once(&g_db_once, load_dbus);
    if (!db.ok) return OUT_UNAVAILABLE;

    DBusError err;
    db.error_init(&err);
    ctx->conn = db.bus_get_private(DBUS_BUS_SESSION, &err);
    db.error_free(&err);
    if (!ctx->conn) return OUT_UNAVAILABLE;
    db.connection_set_exit_on_disconnect(ctx->conn, 0u);

    const char *me = db.bus_get_unique_name(ctx->conn);
    if (!valid_unique_name(me)) goto unavail;
    size_t j = 0;
    for (size_t i = 1; me[i] && j + 1u < sizeof ctx->sender_clean; ++i) {
        ctx->sender_clean[j++] = (me[i] == '.') ? '_' : me[i];
    }
    ctx->sender_clean[j] = '\0';

    // Watch for the portal disappearing before resolving its owner so an exit
    // between GetNameOwner and the method call cannot be missed.
    char watch_rule[256];
    int ww = snprintf(watch_rule, sizeof watch_rule,
        "type='signal',sender='%s',interface='%s',member='NameOwnerChanged',arg0='%s'",
        DBUS_NAME, DBUS_NAME, PORTAL_NAME);
    OpOutcome st = OUT_OK_URIS;
    if (ww > 0 && (size_t)ww < sizeof watch_rule) {
        DBusMessage *wrep = NULL;
        st = portal_bus_call(ctx, "AddMatch", watch_rule, &wrep);
        if (wrep) db.message_unref(wrep);
        if (st == OUT_CANCEL) goto cancelled;
    }

    DBusMessage *rep = NULL;
    st = portal_bus_call(ctx, "GetNameOwner", PORTAL_NAME, &rep);
    if (st == OUT_CANCEL) goto cancelled;
    if (st != OUT_OK_URIS) {
        DBusMessage *act = NULL;
        st = portal_bus_call(ctx, "StartServiceByName", PORTAL_NAME, &act);
        if (act) db.message_unref(act);
        if (st == OUT_CANCEL) goto cancelled;
        if (st != OUT_OK_URIS) goto unavail;
        st = portal_bus_call(ctx, "GetNameOwner", PORTAL_NAME, &rep);
        if (st == OUT_CANCEL) goto cancelled;
        if (st != OUT_OK_URIS) goto unavail;
    }
    const char *owner = NULL;
    DBusMessageIter it;
    if (rep && db.message_iter_init(rep, &it) && db.message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
        db.message_iter_get_basic(&it, &owner);
    }
    bool ok = valid_unique_name(owner);
    if (ok) snprintf(ctx->owner, sizeof ctx->owner, "%s", owner);
    if (rep) db.message_unref(rep);
    if (!ok) goto unavail;
    return OUT_OK_URIS;

cancelled:
    db.connection_close(ctx->conn);
    db.connection_unref(ctx->conn);
    ctx->conn = NULL;
    return OUT_CANCEL;

unavail:
    db.connection_close(ctx->conn);
    db.connection_unref(ctx->conn);
    ctx->conn = NULL;
    return OUT_UNAVAILABLE;
}

static void portal_close(PortalCtx *ctx) {
    if (ctx->conn) {
        db.connection_close(ctx->conn);
        db.connection_unref(ctx->conn);
        ctx->conn = NULL;
    }
}

static OpOutcome portal_subscribe_request(PortalCtx *ctx, char token[48], char req_path[256]) {
    if (!make_token(token)) return OUT_ERR;
    int pw = snprintf(req_path, 256u, "/org/freedesktop/portal/desktop/request/%s/%s",
                      ctx->sender_clean, token);
    if (pw <= 0 || (size_t)pw >= 256u || !valid_object_path(req_path)) return OUT_ERR;
    char rule[512];
    int rw = snprintf(rule, sizeof rule,
        "type='signal',sender='%s',interface='%s',member='Response',path='%s'",
        ctx->owner, REQUEST_IFACE, req_path);
    if (rw <= 0 || (size_t)rw >= sizeof rule) return OUT_ERR;
    DBusMessage *rep = NULL;
    OpOutcome st = portal_bus_call(ctx, "AddMatch", rule, &rep);
    if (rep) db.message_unref(rep);
    return st;
}

static void dict_str(DBusMessageIter *dict, const char *k, const char *v) {
    DBusMessageIter entry, var;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_STRING, &v);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void dict_bool(DBusMessageIter *dict, const char *k, bool v) {
    DBusMessageIter entry, var;
    dbus_bool_t bv = v ? 1u : 0u;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "b", &var);
    db.message_iter_append_basic(&var, DBUS_TYPE_BOOLEAN, &bv);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void dict_bytestring(DBusMessageIter *dict, const char *k, const char *path) {
    size_t n = strlen(path) + 1u; // Portal current_folder is NUL-terminated ay.
    if (n > (size_t)INT_MAX) return;
    DBusMessageIter entry, var, arr;
    const uint8_t *bytes = (const uint8_t *)path;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "ay", &var);
    db.message_iter_open_container(&var, DBUS_TYPE_ARRAY, "y", &arr);
    db.message_iter_append_fixed_array(&arr, DBUS_TYPE_BYTE, &bytes, (int)n);
    db.message_iter_close_container(&var, &arr);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

static void append_glob_rule(DBusMessageIter *rules, const char *pat) {
    DBusMessageIter st;
    uint32_t kind = 0u; // 0 = glob pattern
    db.message_iter_open_container(rules, DBUS_TYPE_STRUCT, NULL, &st);
    db.message_iter_append_basic(&st, DBUS_TYPE_UINT32, &kind);
    db.message_iter_append_basic(&st, DBUS_TYPE_STRING, &pat);
    db.message_iter_close_container(rules, &st);
}

static void dict_filters(DBusMessageIter *dict, const char exts[][EXT_MAX_LEN + 1], size_t n_exts) {
    if (n_exts == 0) return;
    const char *k = "filters";
    DBusMessageIter entry, var, arr, flt, rules;
    db.message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    db.message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k);
    db.message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "a(sa(us))", &var);
    db.message_iter_open_container(&var, DBUS_TYPE_ARRAY, "(sa(us))", &arr);

    const char *label = "Supported files";
    db.message_iter_open_container(&arr, DBUS_TYPE_STRUCT, NULL, &flt);
    db.message_iter_append_basic(&flt, DBUS_TYPE_STRING, &label);
    db.message_iter_open_container(&flt, DBUS_TYPE_ARRAY, "(us)", &rules);
    for (size_t i = 0; i < n_exts; ++i) {
        char lo[EXT_MAX_LEN + 4], hi[EXT_MAX_LEN + 4];
        size_t el = strlen(exts[i]);
        lo[0] = '*'; lo[1] = '.';
        hi[0] = '*'; hi[1] = '.';
        for (size_t j = 0; j < el; ++j) {
            lo[2u + j] = ascii_lower(exts[i][j]);
            hi[2u + j] = ascii_upper(exts[i][j]);
        }
        lo[2u + el] = '\0';
        hi[2u + el] = '\0';
        append_glob_rule(&rules, lo);
        if (strcmp(lo, hi) != 0) append_glob_rule(&rules, hi);
    }
    db.message_iter_close_container(&flt, &rules);
    db.message_iter_close_container(&arr, &flt);

    const char *all_label = "All files";
    db.message_iter_open_container(&arr, DBUS_TYPE_STRUCT, NULL, &flt);
    db.message_iter_append_basic(&flt, DBUS_TYPE_STRING, &all_label);
    db.message_iter_open_container(&flt, DBUS_TYPE_ARRAY, "(us)", &rules);
    append_glob_rule(&rules, "*");
    db.message_iter_close_container(&flt, &rules);
    db.message_iter_close_container(&arr, &flt);

    db.message_iter_close_container(&var, &arr);
    db.message_iter_close_container(&entry, &var);
    db.message_iter_close_container(dict, &entry);
}

// --- File picker (portal + zenity/kdialog fallback) ---

typedef struct {
    uint64_t id;
    uint32_t kind;
    char dir[PATH_MAX];
    char exts[EXT_MAX_COUNT][EXT_MAX_LEN + 1];
    size_t n_exts;
    int wake_fd;
    int max_fd;
} PickReq;

static const char *pick_title(uint32_t kind) {
    switch (kind) {
        case PICK_OPEN_MULTI: return "Choose files";
        case PICK_FOLDER: return "Choose a folder";
        default: return "Choose a file";
    }
}

static OpOutcome run_portal_pick(const PickReq *req, atomic_bool *cancel, ByteBuf *out) {
    PortalCtx ctx;
    OpOutcome st = portal_open(&ctx, cancel, req->wake_fd);
    if (st != OUT_OK_URIS) return st;

    char token[48], req_path[256];
    st = portal_subscribe_request(&ctx, token, req_path);
    if (st != OUT_OK_URIS) { portal_close(&ctx); return st; }

    DBusMessage *call = db.message_new_method_call(ctx.owner, PORTAL_PATH, FILE_CHOOSER_IFACE, "OpenFile");
    if (!call) { portal_close(&ctx); return OUT_ERR; }

    const char *parent = "";
    const char *title = pick_title(req->kind);
    DBusMessageIter it, dict;
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &title);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dict_str(&dict, "handle_token", token);
    dict_str(&dict, "accept_label", "Choose");
    dict_bool(&dict, "modal", true);
    if (req->kind == PICK_OPEN_MULTI) dict_bool(&dict, "multiple", true);
    if (req->kind == PICK_FOLDER) dict_bool(&dict, "directory", true);
    if (is_existing_dir(req->dir)) {
        dict_bytestring(&dict, "current_folder", req->dir);
    }
    if (req->kind != PICK_FOLDER && req->n_exts > 0) {
        dict_filters(&dict, req->exts, req->n_exts);
    }
    db.message_iter_close_container(&it, &dict);

    DBusMessage *resp = NULL;
    st = portal_exchange(&ctx, call, ctx.owner, req_path, -1, &resp);
    if (st != OUT_OK_URIS) { portal_close(&ctx); return st; }

    OpOutcome result = OUT_ERR;
    DBusMessageIter rit;
    uint32_t code = 2u;
    if (db.message_iter_init(resp, &rit) && db.message_iter_get_arg_type(&rit) == DBUS_TYPE_UINT32) {
        db.message_iter_get_basic(&rit, &code);
        // 1 = cancelled, 2 = ended in another way (xdg-desktop-portal-gtk
        // emits 2 with empty uris when the user presses Escape or closes it).
        if (code == 1u || code == 2u) {
            result = OUT_CANCEL;
        } else if (code == 0u && db.message_iter_next(&rit) &&
                   db.message_iter_get_arg_type(&rit) == DBUS_TYPE_ARRAY) {
            DBusMessageIter arr;
            db.message_iter_recurse(&rit, &arr);
            size_t count = 0;
            bool overflow = false;
            while (db.message_iter_get_arg_type(&arr) == DBUS_TYPE_DICT_ENTRY) {
                DBusMessageIter entry, var, uarr;
                db.message_iter_recurse(&arr, &entry);
                const char *k = NULL;
                if (db.message_iter_get_arg_type(&entry) == DBUS_TYPE_STRING) {
                    db.message_iter_get_basic(&entry, &k);
                    if (k && strcmp(k, "uris") == 0 && db.message_iter_next(&entry) &&
                        db.message_iter_get_arg_type(&entry) == DBUS_TYPE_VARIANT) {
                        db.message_iter_recurse(&entry, &var);
                        if (db.message_iter_get_arg_type(&var) == DBUS_TYPE_ARRAY) {
                            db.message_iter_recurse(&var, &uarr);
                            while (db.message_iter_get_arg_type(&uarr) == DBUS_TYPE_STRING) {
                                const char *u = NULL;
                                db.message_iter_get_basic(&uarr, &u);
                                if (u && u[0]) {
                                    if (count >= RESULT_MAX_ITEMS ||
                                        !buf_push_cstr_nul(out, u, strlen(u), RESULT_MAX_BYTES)) {
                                        overflow = true;
                                        break;
                                    }
                                    count++;
                                    if (req->kind != PICK_OPEN_MULTI) break;
                                }
                                db.message_iter_next(&uarr);
                            }
                        }
                        break;
                    }
                }
                db.message_iter_next(&arr);
            }
            if (overflow) result = OUT_ERR;
            else if (count == 0) result = OUT_CANCEL;
            else result = OUT_OK_URIS;
        }
    }
    db.message_unref(resp);
    portal_close(&ctx);
    return result;
}

static size_t format_glob_list(const PickReq *req, char *out, size_t cap) {
    size_t at = 0;
    for (size_t i = 0; i < req->n_exts; ++i) {
        char lo[EXT_MAX_LEN + 4], hi[EXT_MAX_LEN + 4];
        size_t el = strlen(req->exts[i]);
        lo[0] = '*'; lo[1] = '.';
        hi[0] = '*'; hi[1] = '.';
        for (size_t j = 0; j < el; ++j) {
            lo[2u + j] = ascii_lower(req->exts[i][j]);
            hi[2u + j] = ascii_upper(req->exts[i][j]);
        }
        lo[2u + el] = '\0';
        hi[2u + el] = '\0';
        int w = snprintf(out + at, cap - at, "%s%s", at > 0 ? " " : "", lo);
        if (w <= 0 || (size_t)w >= cap - at) break;
        at += (size_t)w;
        if (strcmp(lo, hi) != 0) {
            w = snprintf(out + at, cap - at, " %s", hi);
            if (w <= 0 || (size_t)w >= cap - at) break;
            at += (size_t)w;
        }
    }
    if (cap > 0) out[at < cap ? at : cap - 1u] = '\0';
    return at;
}

static void stop_child(pid_t pid) {
    if (pid <= 0) return;
    (void)kill(pid, SIGTERM);
    for (int i = 0; i < 30; ++i) {
        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid || (r < 0 && errno == ECHILD)) return;
        sleep_ms(10);
    }
    (void)kill(pid, SIGKILL);
    int st = 0;
    while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
}

static OpOutcome run_cli_pick(const PickReq *req, atomic_bool *cancel, ByteBuf *out) {
    char exe[PATH_MAX];
    bool is_zenity = find_in_path("zenity", exe, sizeof exe);
    if (!is_zenity && !find_in_path("kdialog", exe, sizeof exe)) {
        return OUT_UNAVAILABLE;
    }

    char title_arg[64];
    char start_arg[PATH_MAX + 32];
    char globs[EXT_MAX_COUNT * (EXT_MAX_LEN * 2 + 8) + 16];
    char filter_arg[sizeof globs + 64];
    char sep_arg[] = "--separator=\n";
    char *argv[16];
    int argc = 0;
    bool has_dir = is_existing_dir(req->dir);
    bool has_exts = (req->kind != PICK_FOLDER && req->n_exts > 0 &&
                     format_glob_list(req, globs, sizeof globs) > 0);
    const char *title = pick_title(req->kind);

    argv[argc++] = exe;
    if (is_zenity) {
        argv[argc++] = "--file-selection";
        snprintf(title_arg, sizeof title_arg, "--title=%s", title);
        argv[argc++] = title_arg;
        if (req->kind == PICK_OPEN_MULTI) {
            argv[argc++] = "--multiple";
            argv[argc++] = sep_arg;
        } else if (req->kind == PICK_FOLDER) {
            argv[argc++] = "--directory";
        }
        if (has_dir) {
            size_t dl = strlen(req->dir);
            const char *slash = (dl > 0 && req->dir[dl - 1u] == '/') ? "" : "/";
            snprintf(start_arg, sizeof start_arg, "--filename=%s%s", req->dir, slash);
            argv[argc++] = start_arg;
        }
        if (has_exts) {
            snprintf(filter_arg, sizeof filter_arg, "--file-filter=Supported files | %s", globs);
            argv[argc++] = filter_arg;
            argv[argc++] = "--file-filter=All files | *";
        }
    } else {
        argv[argc++] = "--title";
        argv[argc++] = (char *)title;
        if (has_dir) {
            snprintf(start_arg, sizeof start_arg, "%s", req->dir);
        } else {
            snprintf(start_arg, sizeof start_arg, ".");
        }
        if (req->kind == PICK_FOLDER) {
            argv[argc++] = "--getexistingdirectory";
            argv[argc++] = start_arg;
        } else {
            argv[argc++] = "--getopenfilename";
            if (req->kind == PICK_OPEN_MULTI) {
                argv[argc++] = "--multiple";
                argv[argc++] = "--separate-output";
            }
            argv[argc++] = start_arg;
        }
        if (has_exts) {
            snprintf(filter_arg, sizeof filter_arg, "Supported files (%s);;All files (*)", globs);
            argv[argc++] = filter_arg;
        }
    }
    argv[argc] = NULL;

    int pfd[2] = { -1, -1 };
    if (pipe2(pfd, O_CLOEXEC | O_NONBLOCK) != 0) return OUT_ERR;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return OUT_ERR;
    }
    if (pid == 0) {
        reset_child_signals();
        // Move the pipe write end onto stdout first in case fd 0/1/2 were closed.
        if (pfd[1] == STDOUT_FILENO) {
            if (fcntl(STDOUT_FILENO, F_SETFD, 0) < 0) _exit(127);
        } else {
            if (dup2(pfd[1], STDOUT_FILENO) < 0) _exit(127);
        }
        // Clear O_NONBLOCK on the child's stdout so large writes do not fail with EAGAIN.
        int fl = fcntl(STDOUT_FILENO, F_GETFL);
        if (fl >= 0) (void)fcntl(STDOUT_FILENO, F_SETFL, fl & ~O_NONBLOCK);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            if (devnull != STDIN_FILENO) (void)dup2(devnull, STDIN_FILENO);
            if (devnull != STDERR_FILENO) (void)dup2(devnull, STDERR_FILENO);
        }
        close_fds_from(3, req->max_fd);
        execve(exe, argv, environ);
        _exit(127);
    }
    close(pfd[1]);

    ByteBuf raw = {0};
    bool overflow = false;
    bool cancelled = false;
    bool eof = false;
    while (!eof) {
        if (atomic_load(cancel)) { cancelled = true; break; }
        struct pollfd pfds[2];
        nfds_t nf = 0;
        pfds[nf].fd = pfd[0];
        pfds[nf].events = POLLIN;
        pfds[nf].revents = 0;
        nf++;
        if (req->wake_fd >= 0) {
            pfds[nf].fd = req->wake_fd;
            pfds[nf].events = POLLIN;
            pfds[nf].revents = 0;
            nf++;
        }
        int rc = poll(pfds, nf, -1);
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (nf == 2 && (pfds[1].revents & POLLIN)) drain_wake(req->wake_fd);
        if (atomic_load(cancel)) { cancelled = true; break; }
        if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            uint8_t chunk[4096];
            for (;;) {
                ssize_t n = read(pfd[0], chunk, sizeof chunk);
                if (n > 0) {
                    if (!buf_push(&raw, chunk, (size_t)n, RESULT_MAX_BYTES)) {
                        overflow = true;
                        eof = true;
                        break;
                    }
                    continue;
                }
                if (n == 0) { eof = true; break; }
                if (errno == EINTR) continue;
                if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                eof = true;
                break;
            }
        }
    }
    close(pfd[0]);

    if (cancelled || overflow || !eof) {
        stop_child(pid);
        free(raw.data);
        return cancelled ? OUT_CANCEL : OUT_ERR;
    }

    int status = 0;
    pid_t wr = 0;
    for (;;) {
        if (atomic_load(cancel)) {
            stop_child(pid);
            free(raw.data);
            return OUT_CANCEL;
        }
        wr = waitpid(pid, &status, WNOHANG);
        if (wr == pid) break;
        if (wr < 0) {
            if (errno == EINTR) continue;
            free(raw.data);
            return OUT_ERR;
        }
        if (req->wake_fd >= 0) {
            struct pollfd wp = { .fd = req->wake_fd, .events = POLLIN, .revents = 0 };
            if (poll(&wp, 1, 10) > 0 && (wp.revents & POLLIN)) drain_wake(req->wake_fd);
        } else {
            sleep_ms(10);
        }
    }
    if (!WIFEXITED(status)) {
        free(raw.data);
        return OUT_ERR;
    }
    int code = WEXITSTATUS(status);
    if (code == 1 || (is_zenity && code == 5)) {
        free(raw.data);
        return OUT_CANCEL;
    }
    if (code != 0) {
        free(raw.data);
        return OUT_ERR;
    }

    // Split newline-separated output into NUL-separated paths.
    size_t count = 0;
    size_t start = 0;
    for (size_t i = 0; i <= raw.len; ++i) {
        if (i == raw.len || raw.data[i] == '\n') {
            size_t end = i;
            if (end > start && raw.data[end - 1u] == '\r') end--;
            if (end > start) {
                if (memchr(raw.data + start, 0, end - start) != NULL ||
                    count >= RESULT_MAX_ITEMS ||
                    !buf_push_cstr_nul(out, (const char *)(raw.data + start), end - start, RESULT_MAX_BYTES)) {
                    free(raw.data);
                    return OUT_ERR;
                }
                count++;
                if (req->kind != PICK_OPEN_MULTI) break;
            }
            start = i + 1u;
        }
    }
    free(raw.data);
    return count == 0 ? OUT_CANCEL : OUT_OK_PATHS;
}

// --- OpenURI (portal + xdg-open fallback) ---

typedef struct {
    uint64_t id;
    char *url;
    size_t url_len;
    int wake_fd;
    int max_fd;
} BrowseReq;

static OpOutcome run_portal_open_url(const BrowseReq *req, atomic_bool *cancel) {
    PortalCtx ctx;
    OpOutcome st = portal_open(&ctx, cancel, req->wake_fd);
    if (st != OUT_OK_URIS) return st;
    if (!db.validate_utf8(req->url, NULL)) { portal_close(&ctx); return OUT_ERR; }

    char token[48], req_path[256];
    st = portal_subscribe_request(&ctx, token, req_path);
    if (st != OUT_OK_URIS) { portal_close(&ctx); return st; }

    DBusMessage *call = db.message_new_method_call(ctx.owner, PORTAL_PATH, OPEN_URI_IFACE, "OpenURI");
    if (!call) { portal_close(&ctx); return OUT_ERR; }

    const char *parent = "";
    const char *uri = req->url;
    DBusMessageIter it, dict;
    db.message_iter_init_append(call, &it);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &parent);
    db.message_iter_append_basic(&it, DBUS_TYPE_STRING, &uri);
    db.message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dict_str(&dict, "handle_token", token);
    dict_bool(&dict, "ask", false);
    db.message_iter_close_container(&it, &dict);

    DBusMessage *resp = NULL;
    st = portal_exchange(&ctx, call, ctx.owner, req_path, OPENURI_RESP_TIMEOUT_MS, &resp);
    if (st != OUT_OK_URIS) { portal_close(&ctx); return st; }

    OpOutcome result = OUT_ERR;
    DBusMessageIter rit;
    uint32_t code = 2u;
    if (db.message_iter_init(resp, &rit) && db.message_iter_get_arg_type(&rit) == DBUS_TYPE_UINT32) {
        db.message_iter_get_basic(&rit, &code);
        if (code == 0u) result = OUT_OK_URIS;
        else if (code == 1u) result = OUT_CANCEL;
    }
    db.message_unref(resp);
    portal_close(&ctx);
    return result;
}

// Double-forks xdg-open so a long-lived browser is reparented to init (never a
// zombie and never killed when isocast-ui exits), while still catching execve
// failures and immediate non-zero exits (e.g. no browser configured).
static OpOutcome run_xdg_open_url(const BrowseReq *req, atomic_bool *cancel) {
    char exe[PATH_MAX];
    if (!find_in_path("xdg-open", exe, sizeof exe)) return OUT_ERR;

    int sp[2] = { -1, -1 };
    if (pipe2(sp, O_CLOEXEC | O_NONBLOCK) != 0) return OUT_ERR;

    pid_t c1 = fork();
    if (c1 < 0) {
        close(sp[0]);
        close(sp[1]);
        return OUT_ERR;
    }
    if (c1 == 0) {
        reset_child_signals();
        (void)setsid();
        // Move the status write end to fd 3 first in case fd 0/1/2 were closed.
        int wfd = 3;
        if (sp[1] == 3) {
            (void)fcntl(3, F_SETFD, 0);
        } else {
            if (dup2(sp[1], 3) < 0) _exit(127);
        }
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            if (devnull != STDIN_FILENO) (void)dup2(devnull, STDIN_FILENO);
            if (devnull != STDOUT_FILENO) (void)dup2(devnull, STDOUT_FILENO);
            if (devnull != STDERR_FILENO) (void)dup2(devnull, STDERR_FILENO);
        }
        close_fds_from(4, req->max_fd);

        pid_t c2 = fork();
        if (c2 < 0) {
            uint8_t bad = 127u;
            ssize_t ignored = write(wfd, &bad, 1u);
            (void)ignored;
            _exit(127);
        }
        if (c2 == 0) {
            close(wfd);
            char *argv[] = { exe, req->url, NULL };
            execve(exe, argv, environ);
            _exit(127);
        }
        uint8_t rc_byte = 0u;
        int steps = XDG_WAIT_MS / 20;
        for (int i = 0; i < steps; ++i) {
            int st = 0;
            pid_t r = waitpid(c2, &st, WNOHANG);
            if (r == c2) {
                rc_byte = (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? 0u : 1u;
                break;
            }
            if (r < 0 && errno != EINTR) { rc_byte = 1u; break; }
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 20000000L };
            nanosleep(&ts, NULL);
        }
        ssize_t ignored = write(wfd, &rc_byte, 1u);
        (void)ignored;
        close(wfd);
        _exit(0);
    }
    close(sp[1]);

    bool cancelled = false;
    uint8_t rc_byte = 1u;
    bool got = false;
    uint64_t deadline = now_ms() + XDG_WAIT_MS + 1000u;
    while (!got) {
        if (atomic_load(cancel)) { cancelled = true; break; }
        uint64_t now = now_ms();
        if (now >= deadline) break;
        struct pollfd pfds[2];
        nfds_t nf = 0;
        pfds[nf].fd = sp[0];
        pfds[nf].events = POLLIN;
        pfds[nf].revents = 0;
        nf++;
        if (req->wake_fd >= 0) {
            pfds[nf].fd = req->wake_fd;
            pfds[nf].events = POLLIN;
            pfds[nf].revents = 0;
            nf++;
        }
        int rc = poll(pfds, nf, (int)(deadline - now));
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (nf == 2 && (pfds[1].revents & POLLIN)) drain_wake(req->wake_fd);
        if (atomic_load(cancel)) { cancelled = true; break; }
        if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            ssize_t n = read(sp[0], &rc_byte, 1u);
            if (n == 1) got = true;
            else if (n == 0 || (errno != EINTR && errno != EAGAIN && errno != EWOULDBLOCK)) break;
        }
    }
    close(sp[0]);
    if (cancelled || !got) {
        stop_child(c1);
        return cancelled ? OUT_CANCEL : OUT_ERR;
    }
    int st = 0;
    while (waitpid(c1, &st, 0) < 0 && errno == EINTR) {}
    return rc_byte == 0u ? OUT_OK_URIS : OUT_ERR;
}

// --- Worker state (at most one picker and one browse request at a time) ---

static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
// Starts closed so calls fail cleanly if ish_desktop_open was never called.
static bool g_closed = true;
static uint64_t g_next_id = 1u;

static struct {
    bool active;
    bool joinable;
    pthread_t thread;
    atomic_bool cancel;
    int wake_fd;
    // Queued only when a new picker starts while the previous one is already
    // cancelled and tearing down, keeping at most one dialog open at a time.
    PickReq *pending;
    uint64_t res_id;
    uint8_t *res_buf;
    size_t res_len;
} g_pick = { .wake_fd = -1 };

static struct {
    bool active;
    bool joinable;
    pthread_t thread;
    atomic_bool cancel;
    int wake_fd;
    // Latest-wins replacement request; supersedes the currently running open.
    BrowseReq *pending;
} g_browse = { .wake_fd = -1 };

static void free_browse_req(BrowseReq *req) {
    if (!req) return;
    // Never keep or echo a one-time sign-in URL.
    wipe_bytes(req->url, req->url_len);
    free(req->url);
    free(req);
}

static uint64_t alloc_id_locked(void) {
    uint64_t id = g_next_id++;
    if (g_next_id == 0u || g_next_id == UINT64_MAX) g_next_id = 1u;
    return id;
}

static void *pick_worker(void *arg) {
    PickReq *req = (PickReq *)arg;
    for (;;) {
        ByteBuf out = {0};
        OpOutcome st = run_portal_pick(req, &g_pick.cancel, &out);
        if (st == OUT_UNAVAILABLE && !atomic_load(&g_pick.cancel)) {
            free(out.data);
            out = (ByteBuf){0};
            st = run_cli_pick(req, &g_pick.cancel, &out);
        }
        if (atomic_load(&g_pick.cancel)) st = OUT_CANCEL;

        const char *tag = "err";
        size_t nbytes = 0;
        if (st == OUT_OK_URIS && out.len > 0) { tag = "uris"; nbytes = out.len; }
        else if (st == OUT_OK_PATHS && out.len > 0) { tag = "paths"; nbytes = out.len; }
        else if (st == OUT_CANCEL) { tag = "cancel"; }
        else if (st == OUT_UNAVAILABLE) { tag = "none"; }

        uint64_t id = req->id;
        free(req);
        req = NULL;

        pthread_mutex_lock(&g_mu);
        if (!g_closed && g_pick.pending) {
            req = g_pick.pending;
            g_pick.pending = NULL;
            atomic_store(&g_pick.cancel, false);
            drain_wake(g_pick.wake_fd);
            pthread_mutex_unlock(&g_mu);
            free(out.data);
            continue;
        }
        free(g_pick.res_buf);
        if (nbytes > 0 && !g_closed) {
            g_pick.res_id = id;
            g_pick.res_buf = out.data;
            g_pick.res_len = nbytes;
            out.data = NULL;
        } else {
            g_pick.res_id = 0;
            g_pick.res_buf = NULL;
            g_pick.res_len = 0;
        }
        if (g_pick.wake_fd >= 0) { close(g_pick.wake_fd); g_pick.wake_fd = -1; }
        g_pick.active = false;
        bool notify = !g_closed;
        pthread_mutex_unlock(&g_mu);

        free(out.data);
        if (notify) {
            char line[96];
            snprintf(line, sizeof line, "pick %llu %s %zu", (unsigned long long)id, tag, nbytes);
            ish_linux_desk_say(line);
        }
        return NULL;
    }
}

static void *browse_worker(void *arg) {
    BrowseReq *req = (BrowseReq *)arg;
    for (;;) {
        OpOutcome st = run_portal_open_url(req, &g_browse.cancel);
        if (st == OUT_UNAVAILABLE && !atomic_load(&g_browse.cancel)) {
            st = run_xdg_open_url(req, &g_browse.cancel);
        }
        if (atomic_load(&g_browse.cancel)) st = OUT_CANCEL;

        const char *tag = (st == OUT_OK_URIS) ? "ok" : (st == OUT_CANCEL ? "cancel" : "err");
        uint64_t id = req->id;
        free_browse_req(req);
        req = NULL;

        pthread_mutex_lock(&g_mu);
        if (!g_closed && g_browse.pending) {
            req = g_browse.pending;
            g_browse.pending = NULL;
            atomic_store(&g_browse.cancel, false);
            drain_wake(g_browse.wake_fd);
            pthread_mutex_unlock(&g_mu);
            continue;
        }
        if (g_browse.wake_fd >= 0) { close(g_browse.wake_fd); g_browse.wake_fd = -1; }
        g_browse.active = false;
        bool notify = !g_closed;
        pthread_mutex_unlock(&g_mu);

        if (notify) {
            char line[64];
            snprintf(line, sizeof line, "browse %llu %s", (unsigned long long)id, tag);
            ish_linux_desk_say(line);
        }
        return NULL;
    }
}

// --- Internal lifecycle hooks called by desktop_linux.c ---

void ish_linux_desk_open(void) {
    pthread_mutex_lock(&g_mu);
    g_closed = false;
    pthread_mutex_unlock(&g_mu);
}

void ish_linux_desk_shutdown(void) {
    bool join_pick = false, join_browse = false;
    pthread_t pt = 0, bt = 0;

    pthread_mutex_lock(&g_mu);
    g_closed = true;
    free(g_pick.pending);
    g_pick.pending = NULL;
    free_browse_req(g_browse.pending);
    g_browse.pending = NULL;
    if (g_pick.active) {
        atomic_store(&g_pick.cancel, true);
        signal_wake(g_pick.wake_fd);
    }
    if (g_pick.joinable) {
        join_pick = true;
        pt = g_pick.thread;
        g_pick.joinable = false;
    }
    if (g_browse.active) {
        atomic_store(&g_browse.cancel, true);
        signal_wake(g_browse.wake_fd);
    }
    if (g_browse.joinable) {
        join_browse = true;
        bt = g_browse.thread;
        g_browse.joinable = false;
    }
    pthread_mutex_unlock(&g_mu);

    if (join_pick) pthread_join(pt, NULL);
    if (join_browse) pthread_join(bt, NULL);

    pthread_mutex_lock(&g_mu);
    free(g_pick.res_buf);
    g_pick.res_buf = NULL;
    g_pick.res_len = 0;
    g_pick.res_id = 0;
    if (g_pick.wake_fd >= 0) { close(g_pick.wake_fd); g_pick.wake_fd = -1; }
    if (g_browse.wake_fd >= 0) { close(g_browse.wake_fd); g_browse.wake_fd = -1; }
    g_pick.active = false;
    g_browse.active = false;
    pthread_mutex_unlock(&g_mu);
}

// --- Exports for isocast_ui.MacDesktop (Linux only) ---

// Returns 0 on failure/invalid input, UINT64_MAX if a picker is already open,
// or a unique request id (1..UINT64_MAX-1) on success.
uint64_t ish_linux_pick_start(uint32_t kind,
                              const uint8_t *dir, size_t dir_len,
                              const uint8_t *exts_nl, size_t exts_len) {
    if (kind < PICK_OPEN_ONE || kind > PICK_FOLDER) return 0u;
    if (dir_len > 0 && (!dir || memchr(dir, 0, dir_len))) return 0u;
    if (exts_len > 4096u || (exts_len > 0 && (!exts_nl || memchr(exts_nl, 0, exts_len)))) return 0u;

    PickReq *req = calloc(1u, sizeof *req);
    if (!req) return 0u;
    req->kind = kind;
    req->max_fd = query_max_fd();
    // Drop an overlong starting-directory hint rather than failing the dialog.
    if (dir_len > 0 && dir_len < PATH_MAX && dir[0] == '/') {
        memcpy(req->dir, dir, dir_len);
        req->dir[dir_len] = '\0';
    }
    if (kind != PICK_FOLDER && exts_len > 0) {
        size_t start = 0;
        for (size_t i = 0; i <= exts_len && req->n_exts < EXT_MAX_COUNT; ++i) {
            if (i == exts_len || exts_nl[i] == '\n') {
                size_t el = i - start;
                if (el > 0 && valid_ext((const char *)(exts_nl + start), el)) {
                    memcpy(req->exts[req->n_exts], exts_nl + start, el);
                    req->exts[req->n_exts][el] = '\0';
                    req->n_exts++;
                }
                start = i + 1u;
            }
        }
    }

    int wfd = eventfd(0u, EFD_NONBLOCK | EFD_CLOEXEC);
    if (wfd < 0) { free(req); return 0u; }

    bool join_old = false;
    pthread_t old_t = 0;
    pthread_mutex_lock(&g_mu);
    if (g_closed) {
        pthread_mutex_unlock(&g_mu);
        close(wfd);
        free(req);
        return 0u;
    }
    if (g_pick.active) {
        if (atomic_load(&g_pick.cancel) && !g_pick.pending) {
            uint64_t id = alloc_id_locked();
            req->id = id;
            req->wake_fd = g_pick.wake_fd;
            g_pick.pending = req;
            signal_wake(g_pick.wake_fd);
            pthread_mutex_unlock(&g_mu);
            close(wfd);
            return id;
        }
        pthread_mutex_unlock(&g_mu);
        close(wfd);
        free(req);
        return UINT64_MAX;
    }
    if (g_pick.joinable) {
        join_old = true;
        old_t = g_pick.thread;
        g_pick.joinable = false;
    }
    free(g_pick.res_buf);
    g_pick.res_buf = NULL;
    g_pick.res_len = 0;
    g_pick.res_id = 0;
    uint64_t id = alloc_id_locked();
    req->id = id;
    req->wake_fd = wfd;
    atomic_store(&g_pick.cancel, false);
    g_pick.wake_fd = wfd;
    g_pick.active = true;
    pthread_t nt;
    if (pthread_create(&nt, NULL, pick_worker, req) != 0) {
        g_pick.active = false;
        g_pick.wake_fd = -1;
        pthread_mutex_unlock(&g_mu);
        if (join_old) pthread_join(old_t, NULL);
        close(wfd);
        free(req);
        return 0u;
    }
    g_pick.thread = nt;
    g_pick.joinable = true;
    pthread_mutex_unlock(&g_mu);

    if (join_old) pthread_join(old_t, NULL);
    return id;
}

// Copies and frees the stored result payload for `id`. Returns bytes copied (0 if
// missing or `cap` is smaller than the stored payload, which still discards it).
uint64_t ish_linux_pick_take(uint64_t id, uint8_t *out, size_t cap) {
    if (id == 0u) return 0u;
    uint64_t copied = 0u;
    pthread_mutex_lock(&g_mu);
    if (g_pick.res_id == id && g_pick.res_buf) {
        if (out && cap >= g_pick.res_len && g_pick.res_len > 0) {
            memcpy(out, g_pick.res_buf, g_pick.res_len);
            copied = (uint64_t)g_pick.res_len;
        }
        free(g_pick.res_buf);
        g_pick.res_buf = NULL;
        g_pick.res_len = 0;
        g_pick.res_id = 0;
    }
    pthread_mutex_unlock(&g_mu);
    return copied;
}

// Non-blocking cancellation of the active picker (if any).
void ish_linux_pick_cancel(void) {
    pthread_mutex_lock(&g_mu);
    free(g_pick.pending);
    g_pick.pending = NULL;
    if (g_pick.active) {
        atomic_store(&g_pick.cancel, true);
        signal_wake(g_pick.wake_fd);
    }
    pthread_mutex_unlock(&g_mu);
}

// Opens an http:// or https:// URL asynchronously via OpenURI portal or xdg-open.
// Supersedes any pending open request. Returns 0 on invalid URL/failure, or request id.
uint64_t ish_linux_open_url(const uint8_t *url, size_t url_len) {
    if (!valid_http_url(url, url_len)) return 0u;
    BrowseReq *req = calloc(1u, sizeof *req);
    if (!req) return 0u;
    req->url = malloc(url_len + 1u);
    if (!req->url) { free(req); return 0u; }
    memcpy(req->url, url, url_len);
    req->url[url_len] = '\0';
    req->url_len = url_len;
    req->max_fd = query_max_fd();

    int wfd = eventfd(0u, EFD_NONBLOCK | EFD_CLOEXEC);
    if (wfd < 0) { wipe_bytes(req->url, url_len); free(req->url); free(req); return 0u; }

    bool join_old = false;
    pthread_t old_t = 0;
    pthread_mutex_lock(&g_mu);
    if (g_closed) {
        pthread_mutex_unlock(&g_mu);
        close(wfd);
        free_browse_req(req);
        return 0u;
    }
    if (g_browse.active) {
        uint64_t id = alloc_id_locked();
        req->id = id;
        req->wake_fd = g_browse.wake_fd;
        free_browse_req(g_browse.pending);
        g_browse.pending = req;
        atomic_store(&g_browse.cancel, true);
        signal_wake(g_browse.wake_fd);
        pthread_mutex_unlock(&g_mu);
        close(wfd);
        return id;
    }
    if (g_browse.joinable) {
        join_old = true;
        old_t = g_browse.thread;
        g_browse.joinable = false;
    }
    uint64_t id = alloc_id_locked();
    req->id = id;
    req->wake_fd = wfd;
    atomic_store(&g_browse.cancel, false);
    g_browse.wake_fd = wfd;
    g_browse.active = true;
    pthread_t nt;
    if (pthread_create(&nt, NULL, browse_worker, req) != 0) {
        g_browse.active = false;
        g_browse.wake_fd = -1;
        pthread_mutex_unlock(&g_mu);
        if (join_old) pthread_join(old_t, NULL);
        close(wfd);
        wipe_bytes(req->url, url_len);
        free(req->url);
        free(req);
        return 0u;
    }
    g_browse.thread = nt;
    g_browse.joinable = true;
    pthread_mutex_unlock(&g_mu);

    if (join_old) pthread_join(old_t, NULL);
    return id;
}
