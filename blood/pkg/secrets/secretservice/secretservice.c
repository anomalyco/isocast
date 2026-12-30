#define _DEFAULT_SOURCE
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
    void (*g_object_unref)(void *);
    void (*g_error_free)(GError *);
    void (*g_list_free_full)(GList *, void (*)(void *));
} Api;

static Api api;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static int available;

static void load(void) {
    void *lib = dlopen("libsecret-1.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
#define RESOLVE(f) if (!(api.f = dlsym(lib, #f))) { dlclose(lib); return; }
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
    RESOLVE(g_object_unref)
    RESOLVE(g_error_free)
    RESOLVE(g_list_free_full)
#undef RESOLVE
    available = 1; /* Keep the module resident: GTypes outlive a request. */
}

enum { UNAVAILABLE = -1, FULL = -2, MISSING = -3 };
typedef struct { uint32_t size; uint8_t bytes[256]; } Account;
typedef struct {
    SecretService *service;
    SecretCollection *collection;
    SecretSchema *schema;
    GHashTable *attrs;
    GList *items;
    GError *error;
    char group[257], account[257];
} Request;

static void finish(Request *r) {
    if (r->items) api.g_list_free_full(r->items, api.g_object_unref);
    if (r->attrs) api.g_hash_table_unref(r->attrs);
    if (r->schema) api.secret_schema_unref(r->schema);
    if (r->collection) api.g_object_unref(r->collection);
    if (r->service) api.g_object_unref(r->service);
    if (r->error) api.g_error_free(r->error);
}

static int begin(Request *r, const uint8_t *group, size_t ng, const uint8_t *account, size_t na) {
    if (!group || !ng || ng > 256 || memchr(group, 0, ng) || na > 256 ||
        (na && (!account || memchr(account, 0, na)))) return 0;
    pthread_once(&once, load);
    if (!available) return 0;
    memcpy(r->group, group, ng);
    if (na) memcpy(r->account, account, na);
    r->service = api.secret_service_get_sync(OPEN_SESSION, NULL, &r->error);
    if (!r->service) return 0;
    /* Never ask the desktop to unlock a keyring from a worker thread. */
    r->collection = api.secret_collection_for_alias_sync(r->service, "default", 0, NULL, &r->error);
    if (!r->collection || api.secret_collection_get_locked(r->collection)) return 0;
    r->schema = api.secret_schema_new("org.blood.Secrets", 0, "service", ATTRIBUTE_STRING,
                                      "account", ATTRIBUTE_STRING, NULL);
    if (!r->schema) return 0;
    r->attrs = na ? api.secret_attributes_build(r->schema, "service", r->group, "account", r->account, NULL)
                  : api.secret_attributes_build(r->schema, "service", r->group, NULL);
    return r->attrs != NULL;
}

static int search(Request *r, unsigned flags) {
    r->items = api.secret_service_search_sync(r->service, r->schema, r->attrs, SEARCH_ALL | flags,
                                              NULL, &r->error);
    if (r->error) return 0;
    for (GList *p = r->items; p; p = p->next)
        if (api.secret_item_get_locked(p->data)) return 0;
    return 1;
}

void blood_ss_wipe(uint8_t *dst, size_t n) {
    if (dst && n) explicit_bzero(dst, n);
}

int32_t blood_ss_get(const uint8_t *group, size_t ng, const uint8_t *account, size_t na,
                     uint8_t *dst, size_t cap) {
    Request r = {0};
    int result = UNAVAILABLE;
    if (!na || !dst || !begin(&r, group, ng, account, na) || !search(&r, LOAD_SECRETS)) goto out;
    if (!r.items) { result = MISSING; goto out; }
    SecretValue *value = api.secret_item_get_secret(r.items->data);
    if (!value) goto out;
    size_t size = 0;
    const char *bytes = api.secret_value_get(value, &size);
    if (size > cap || size > 65536) result = FULL;
    else if (!size || bytes) {
        if (size) memcpy(dst, bytes, size);
        result = (int)size;
    }
    api.secret_value_unref(value);
out:
    finish(&r);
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
                                      value, NULL, &r.error)) result = 0;
    api.secret_value_unref(value);
out:
    finish(&r);
    return result;
}

int32_t blood_ss_delete(const uint8_t *group, size_t ng, const uint8_t *account, size_t na) {
    Request r = {0};
    int result = UNAVAILABLE;
    if (!na || !begin(&r, group, ng, account, na) || !search(&r, 0)) goto out;
    if (!r.items) result = 0;
    else if (api.secret_service_clear_sync(r.service, r.schema, r.attrs, NULL, &r.error)) result = 1;
out:
    finish(&r);
    return result;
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
    finish(&r);
    return result;
}
