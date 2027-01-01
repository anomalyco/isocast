#define _GNU_SOURCE
#include <semaphore.h>
#include <stdatomic.h>
#include <time.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <sys/types.h>

/* Stable public libsecret and GLib ABI. No private fields or generated
 * architecture-specific headers. Build schemas with the public constructor. */
typedef struct _SecretService SecretService;
typedef struct _SecretCollection SecretCollection;
typedef struct _SecretItem SecretItem;
typedef struct _SecretValue SecretValue;
typedef struct Schema SecretSchema;
typedef struct _GCancellable GCancellable;
typedef struct _GError GError;
typedef struct _GDBusConnection GDBusConnection;
typedef struct _GVariant GVariant;
typedef struct _GVariantType GVariantType;
typedef struct _GHashTable GHashTable;
typedef struct _GList {
    void *data;
    struct _GList *next, *prev;
} GList;
enum { OPEN_SESSION = 2, SEARCH_ALL = 2, LOAD_SECRETS = 8, ATTRIBUTE_STRING = 0 };

typedef struct {
    SecretSchema *(*secret_schema_new)(const char *, unsigned, ...);
    void (*secret_schema_unref)(SecretSchema *);
    SecretService *(*secret_service_get_sync)(unsigned, GCancellable *, GError **);
    SecretCollection *(*secret_collection_for_alias_sync)(SecretService *, const char *, unsigned,
                                                          GCancellable *, GError **);
    int (*secret_collection_get_locked)(SecretCollection *);
    GHashTable *(*secret_attributes_build)(const SecretSchema *, ...);
    GList *(*secret_service_search_sync)(SecretService *, const SecretSchema *, GHashTable *,
                                         unsigned, GCancellable *, GError **);
    int (*secret_service_store_sync)(SecretService *, const SecretSchema *, GHashTable *,
                                     const char *, const char *, SecretValue *, GCancellable *, GError **);
    int (*secret_service_clear_sync)(SecretService *, const SecretSchema *, GHashTable *,
                                     GCancellable *, GError **);
    int (*secret_item_get_locked)(SecretItem *);
    SecretValue *(*secret_item_get_secret)(SecretItem *);
    GHashTable *(*secret_item_get_attributes)(SecretItem *);
    SecretValue *(*secret_value_new)(const char *, ssize_t, const char *);
    const char *(*secret_value_get)(SecretValue *, size_t *);
    void (*secret_value_unref)(void *);
    void *(*g_hash_table_lookup)(GHashTable *, const void *);
    void (*g_hash_table_unref)(GHashTable *);
    GCancellable *(*g_cancellable_new)(void);
    void (*g_cancellable_cancel)(GCancellable *);
    GDBusConnection *(*g_bus_get_sync)(int, GCancellable *, GError **);
    GVariant *(*g_dbus_connection_call_sync)(GDBusConnection *, const char *, const char *, const char *,
                                             const char *, GVariant *, const GVariantType *, unsigned,
                                             int, GCancellable *, GError **);
    unsigned (*g_io_error_quark)(void);
    int (*g_io_error_from_errno)(int);
    int (*g_error_matches)(const GError *, unsigned, int);
    char *(*g_dbus_error_get_remote_error)(const GError *);
    void (*g_free)(void *);
    void (*g_variant_unref)(GVariant *);
    void (*g_object_unref)(void *);
    void (*g_error_free)(GError *);
    void (*g_list_free_full)(GList *, void (*)(void *));
} Api;

static Api api;
static pthread_once_t once = PTHREAD_ONCE_INIT, gio_once = PTHREAD_ONCE_INIT;
static int available, have_gio;

#define RESOLVE(f) if (!(api.f = dlsym(lib, #f))) { dlclose(lib); return; }

/* Keep both modules resident: GTypes and the shared bus connection outlive
 * a request. The startup probe also works without libsecret installed. */
static void load_gio(void) {
    void *lib = dlopen("libgio-2.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
    RESOLVE(g_cancellable_new)
    RESOLVE(g_cancellable_cancel)
    RESOLVE(g_bus_get_sync)
    RESOLVE(g_dbus_connection_call_sync)
    RESOLVE(g_io_error_quark)
    RESOLVE(g_io_error_from_errno)
    RESOLVE(g_error_matches)
    RESOLVE(g_dbus_error_get_remote_error)
    RESOLVE(g_free)
    RESOLVE(g_variant_unref)
    RESOLVE(g_object_unref)
    RESOLVE(g_error_free)
    have_gio = 1;
}

static void load(void) {
    void *lib = dlopen("libsecret-1.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
    RESOLVE(secret_schema_new)
    RESOLVE(secret_schema_unref)
    RESOLVE(secret_service_get_sync)
    RESOLVE(secret_collection_for_alias_sync)
    RESOLVE(secret_collection_get_locked)
    RESOLVE(secret_attributes_build)
    RESOLVE(secret_service_search_sync)
    RESOLVE(secret_service_store_sync)
    RESOLVE(secret_service_clear_sync)
    RESOLVE(secret_item_get_locked)
    RESOLVE(secret_item_get_secret)
    RESOLVE(secret_item_get_attributes)
    RESOLVE(secret_value_new)
    RESOLVE(secret_value_get)
    RESOLVE(secret_value_unref)
    RESOLVE(g_hash_table_lookup)
    RESOLVE(g_hash_table_unref)
    RESOLVE(g_list_free_full)
#undef RESOLVE
    available = 1;
}

enum { UNAVAILABLE = -1, FULL = -2, MISSING = -3 };
enum { CALL_MS = 5000, SLOW_MS = 1000, RETRY_MS = 60000 };

/* Share the pause across startup, status and explicit operations, like the
 * desktop store. A fast lock error never starts or extends this interval. */
static _Atomic uint64_t retry_at;

typedef struct {
    GCancellable *cancel;
    pthread_t timer;
    sem_t done;
    uint64_t started;
    int expired;
    SecretService *service;
    SecretCollection *collection;
    SecretSchema *schema;
    GHashTable *attrs;
    GList *items;
    GError *error;
    char group[257], account[257];
} Request;

static uint64_t now_ms(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) return 0;
    return (uint64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

/* Synchronous GIO/libsecret calls have no caller-driven main loop. One
 * cancellable covers bus connection, Ping and all steps after the reply. */
static void *watch(void *arg) {
    Request *r = arg;
    uint64_t end = r->started + CALL_MS;
    struct timespec until = { (time_t)(end / 1000), (long)(end % 1000) * 1000000 };
    while (sem_clockwait(&r->done, CLOCK_MONOTONIC, &until)) {
        if (errno == EINTR) continue;
        r->expired = 1;
        api.g_cancellable_cancel(r->cancel);
        break;
    }
    return NULL;
}

static int timeout_error(GError *error) {
    if (!error) return 0;
    if (api.g_error_matches(error, api.g_io_error_quark(), api.g_io_error_from_errno(ETIMEDOUT))) return 1;
    char *name = api.g_dbus_error_get_remote_error(error);
    int timeout = name && (!strcmp(name, "org.freedesktop.DBus.Error.NoReply") ||
                           !strcmp(name, "org.freedesktop.DBus.Error.Timeout") ||
                           !strcmp(name, "org.freedesktop.DBus.Error.TimedOut"));
    api.g_free(name);
    return timeout;
}

static int finish(Request *r, int result) {
    if (r->cancel) {
        sem_post(&r->done);
        pthread_join(r->timer, NULL);
        sem_destroy(&r->done);
        api.g_object_unref(r->cancel);
        uint64_t now = now_ms();
        if (r->expired || (result == UNAVAILABLE && (now - r->started >= SLOW_MS || timeout_error(r->error)))) {
            atomic_store(&retry_at, now + RETRY_MS);
            result = UNAVAILABLE;
        }
    }
    if (r->items) api.g_list_free_full(r->items, api.g_object_unref);
    if (r->attrs) api.g_hash_table_unref(r->attrs);
    if (r->schema) api.secret_schema_unref(r->schema);
    if (r->collection) api.g_object_unref(r->collection);
    if (r->service) api.g_object_unref(r->service);
    if (r->error) api.g_error_free(r->error);
    return result;
}

static int ping(Request *r) {
    r->started = now_ms();
    if (!r->started || r->started < atomic_load(&retry_at)) return UNAVAILABLE;
    pthread_once(&gio_once, load_gio);
    if (!have_gio || sem_init(&r->done, 0, 0)) return UNAVAILABLE;
    r->cancel = api.g_cancellable_new();
    if (!r->cancel || pthread_create(&r->timer, NULL, watch, r)) {
        if (r->cancel) api.g_object_unref(r->cancel);
        r->cancel = NULL;
        sem_destroy(&r->done);
        return UNAVAILABLE;
    }

    enum { BUS_SESSION = 2 };
    GDBusConnection *conn = api.g_bus_get_sync(BUS_SESSION, r->cancel, &r->error);
    if (!conn) {
        if (r->error && (api.g_error_matches(r->error, api.g_io_error_quark(), api.g_io_error_from_errno(ENOENT)) ||
                         api.g_error_matches(r->error, api.g_io_error_quark(), api.g_io_error_from_errno(ECONNREFUSED)))) return 0;
        return UNAVAILABLE;
    }
    /* Allow activation. No reply is an error, never evidence of absence. */
    GVariant *reply = api.g_dbus_connection_call_sync(conn, "org.freedesktop.secrets", "/org/freedesktop/secrets",
        "org.freedesktop.DBus.Peer", "Ping", NULL, NULL, 0, CALL_MS, r->cancel, &r->error);
    api.g_object_unref(conn);
    if (reply) {
        api.g_variant_unref(reply);
        return 1;
    }
    char *name = r->error ? api.g_dbus_error_get_remote_error(r->error) : NULL;
    int absent = name && (!strcmp(name, "org.freedesktop.DBus.Error.ServiceUnknown") ||
                          !strcmp(name, "org.freedesktop.DBus.Error.NameHasNoOwner"));
    api.g_free(name);
    return absent ? 0 : UNAVAILABLE;
}

/* Probe the bus separately. A failed libsecret session/collection lookup
 * cannot distinguish an absent service from a locked or broken one. GIO
 * is also usable on desktops without libsecret. Only definite absence is
 * a reason to use files. Never turn a timeout into a storage downgrade. */
int32_t blood_ss_present(void) {
    const char *address = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!address || !*address) {
        const char *runtime = getenv("XDG_RUNTIME_DIR");
        char path[PATH_MAX];
        int n = runtime && *runtime ? snprintf(path, sizeof path, "%s/bus", runtime)
                                    : snprintf(path, sizeof path, "/run/user/%lu/bus", (unsigned long)getuid());
        if (n < 0 || (size_t)n >= sizeof path) return UNAVAILABLE;
        struct stat st;
        int found = lstat(path, &st);
        if (found < 0 && errno == ENOENT) return 0;
        if (!runtime || !*runtime) {
            /* GIO would otherwise search the cache directory or autolaunch
             * another bus. Pin both this probe and later libsecret calls,
             * even if the socket is temporarily inaccessible. The path
             * here contains only fixed text and a decimal uid. */
            char resolved[sizeof "unix:path=" + PATH_MAX];
            snprintf(resolved, sizeof resolved, "unix:path=%s", path);
            if (setenv("DBUS_SESSION_BUS_ADDRESS", resolved, 1) != 0) return UNAVAILABLE;
        }
        if (found < 0) return UNAVAILABLE;
    }

    Request r = {0};
    return finish(&r, ping(&r));
}

static int private_entry(int fd, int dir) {
    struct stat st;
    if (fstat(fd, &st) || st.st_uid != geteuid() || (st.st_mode & 077)) return 0;
    if (dir) return S_ISDIR(st.st_mode);
    return S_ISREG(st.st_mode) && st.st_nlink == 1 && st.st_size >= 0 && st.st_size <= 65536;
}

/* Old XDG stores name each item with a lowercase SHA-256 digest. Validate
 * the open descriptors, including the one used for the relative open.
 * Never create, repair or remove anything in the previous store. */
int32_t blood_ss_file(const uint8_t *app, size_t n, const uint8_t *name, size_t m,
                      uint8_t *dst, size_t cap) {
    if (!app || !n || n > 255 || !name || m != 64 || !dst || cap < 65537) return UNAVAILABLE;
    for (size_t i = 0; i < n; ++i)
        if (!(app[i] >= 'a' && app[i] <= 'z') && !(app[i] >= '0' && app[i] <= '9') &&
            app[i] != '-' && app[i] != '_') return UNAVAILABLE;
    for (size_t i = 0; i < m; ++i)
        if (!(name[i] >= '0' && name[i] <= '9') && !(name[i] >= 'a' && name[i] <= 'f')) return UNAVAILABLE;
    const char *root = getenv("XDG_CONFIG_HOME"), *suffix = "";
    if (!root || !*root) { root = getenv("HOME"); suffix = "/.config"; }
    if (!root || *root != '/') return UNAVAILABLE;
    char path[PATH_MAX], file[65] = {0};
    int len = snprintf(path, sizeof path, "%s%s/%.*s/credentials", root, suffix, (int)n, (const char *)app);
    if (len < 0 || (size_t)len >= sizeof path) return UNAVAILABLE;
    memcpy(file, name, m);
    int dir = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_DIRECTORY);
    if (dir < 0) return errno == ENOENT ? MISSING : UNAVAILABLE;
    int32_t result = UNAVAILABLE;
    if (private_entry(dir, 1)) {
        int fd = openat(dir, file, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
        if (fd < 0) result = errno == ENOENT ? MISSING : UNAVAILABLE;
        else {
            if (private_entry(fd, 0)) {
                size_t used = 0;
                while (used <= 65536) {
                    ssize_t count = read(fd, dst + used, 65537 - used);
                    if (count < 0 && errno == EINTR) continue;
                    if (count < 0) break;
                    if (!count) { result = (int32_t)used; break; }
                    used += (size_t)count;
                }
                if (used > 65536) result = FULL;
            }
            close(fd);
        }
    }
    close(dir);
    return result;
}

typedef struct { uint32_t size; uint8_t bytes[256]; } Account;
static int open_collection(Request *r) {
    if (ping(r) != 1) return 0;
    pthread_once(&once, load);
    if (!available) return 0;
    r->service = api.secret_service_get_sync(OPEN_SESSION, r->cancel, &r->error);
    if (!r->service) return 0;
    /* Never ask the desktop to unlock a keyring from a worker thread. */
    r->collection = api.secret_collection_for_alias_sync(r->service, "default", 0, r->cancel, &r->error);
    if (!r->collection || api.secret_collection_get_locked(r->collection)) return 0;
    return 1;
}

static int begin(Request *r, const uint8_t *group, size_t ng, const uint8_t *account, size_t na) {
    if (!group || !ng || ng > 256 || memchr(group, 0, ng) || na > 256 ||
        (na && (!account || memchr(account, 0, na)))) return 0;
    if (!open_collection(r)) return 0;
    memcpy(r->group, group, ng);
    if (na) memcpy(r->account, account, na);
    r->schema = api.secret_schema_new("org.blood.Secrets", 0, "service", ATTRIBUTE_STRING,
                                      "account", ATTRIBUTE_STRING, NULL);
    if (!r->schema) return 0;
    r->attrs = na ? api.secret_attributes_build(r->schema, "service", r->group, "account", r->account, NULL)
                  : api.secret_attributes_build(r->schema, "service", r->group, NULL);
    return r->attrs != NULL;
}

static int search(Request *r, unsigned flags) {
    r->items = api.secret_service_search_sync(r->service, r->schema, r->attrs, SEARCH_ALL | flags,
                                              r->cancel, &r->error);
    if (r->error) return 0;
    for (GList *p = r->items; p; p = p->next)
        if (api.secret_item_get_locked(p->data)) return 0;
    return 1;
}

void blood_ss_wipe(uint8_t *dst, size_t n) {
    if (dst && n) explicit_bzero(dst, n);
}

static int read_secret(Request *r, uint8_t *dst, size_t cap) {
    int result = UNAVAILABLE;
    if (!search(r, LOAD_SECRETS)) return UNAVAILABLE;
    if (!r->items) return MISSING;
    SecretValue *value = api.secret_item_get_secret(r->items->data);
    if (!value) return UNAVAILABLE;
    size_t size = 0;
    const char *bytes = api.secret_value_get(value, &size);
    if (size > cap || size > 65536) result = FULL;
    else if (!size || bytes) {
        if (size) memcpy(dst, bytes, size);
        result = (int)size;
    }
    api.secret_value_unref(value);
    return result;
}

int32_t blood_ss_get(const uint8_t *group, size_t ng, const uint8_t *account, size_t na,
                     uint8_t *dst, size_t cap) {
    Request r = {0};
    int result = UNAVAILABLE;
    if (na && dst && begin(&r, group, ng, account, na)) result = read_secret(&r, dst, cap);
    return finish(&r, result);
}

/* The old desktop store wrote three attributes with no xdg:schema.
 * Keep this query entirely separate from normal, schema-bound mutations. */
int32_t blood_ss_lookup(const uint8_t *app, size_t n, const uint8_t *group, size_t ng,
                        const uint8_t *account, size_t na, uint8_t *dst, size_t cap) {
    if (!n || n > 256 || !ng || ng > 256 || !na || na > 65536 || !dst ||
        memchr(app, 0, n) || memchr(group, 0, ng) || memchr(account, 0, na)) return UNAVAILABLE;
    Request r = {0};
    int result = UNAVAILABLE;
    char application[257] = {0};
    char *name = strndup((const char *)account, na);
    if (!name) return UNAVAILABLE;
    memcpy(application, app, n);
    memcpy(r.group, group, ng);
    if (!open_collection(&r)) goto out;
    enum { DONT_MATCH_NAME = 2 };
    r.schema = api.secret_schema_new("org.freedesktop.Secret.Generic", DONT_MATCH_NAME,
                                      "application", ATTRIBUTE_STRING, "service", ATTRIBUTE_STRING,
                                      "account", ATTRIBUTE_STRING, NULL);
    if (!r.schema) goto out;
    r.attrs = api.secret_attributes_build(r.schema, "application", application, "service", r.group,
                                          "account", name, NULL);
    if (r.attrs) result = read_secret(&r, dst, cap);
out:
    result = finish(&r, result);
    free(name);
    return result;
}

int32_t blood_ss_set(const uint8_t *group, size_t ng, const uint8_t *account, size_t na,
                     const uint8_t *bytes, size_t n) {
    if (n > 65536) return FULL;
    Request r = {0};
    int result = UNAVAILABLE;
    if (!na || (n && !bytes) || !begin(&r, group, ng, account, na)) goto out;
    SecretValue *value = api.secret_value_new(n ? (const char *)bytes : "", (ssize_t)n,
                                               "application/octet-stream");
    if (!value) goto out;
    if (api.secret_service_store_sync(r.service, r.schema, r.attrs, "default", r.group,
                                      value, r.cancel, &r.error)) result = 0;
    api.secret_value_unref(value);
out:
    return finish(&r, result);
}

int32_t blood_ss_delete(const uint8_t *group, size_t ng, const uint8_t *account, size_t na) {
    Request r = {0};
    int result = UNAVAILABLE;
    if (!na || !begin(&r, group, ng, account, na) || !search(&r, 0)) goto out;
    if (!r.items) result = 0;
    else if (api.secret_service_clear_sync(r.service, r.schema, r.attrs, r.cancel, &r.error)) result = 1;
out:
    return finish(&r, result);
}

int32_t blood_ss_list(const uint8_t *group, size_t ng, Account *rows, size_t cap) {
    Request r = {0};
    int result = UNAVAILABLE;
    if (!begin(&r, group, ng, NULL, 0) || !search(&r, 0)) goto out;
    size_t count = 0;
    for (GList *p = r.items; p; p = p->next) {
        GHashTable *attrs = api.secret_item_get_attributes(p->data);
        if (!attrs) goto out;
        const char *name = api.g_hash_table_lookup(attrs, "account");
        const char *service = api.g_hash_table_lookup(attrs, "service");
        size_t n = name ? strnlen(name, 257) : 0;
        if (service && !strcmp(service, r.group) && n && n <= 256) {
            size_t i = 0;
            while (i < count && (rows[i].size != n || memcmp(rows[i].bytes, name, n))) ++i;
            if (i == count) {
                if (!rows || count == cap || count == 1024) {
                    api.g_hash_table_unref(attrs);
                    result = FULL;
                    goto out;
                }
                rows[count].size = (uint32_t)n;
                memcpy(rows[count++].bytes, name, n);
            }
        }
        api.g_hash_table_unref(attrs);
    }
    result = (int)count;
out:
    return finish(&r, result);
}
