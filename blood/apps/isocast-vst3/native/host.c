// Host-side COM implementations. Accessors borrow their results, factories
// transfer a reference. A stream can be retained beyond the call, so it never
// holds a pointer into a Blood buffer.
#include "bridge.h"
#include <stdlib.h>

uint32_t object_retain(void *p) {
    Object *o = p;
    return atomic_fetch_add(&o->refs, 1) + 1;
}
uint32_t object_release(void *p) {
    Object *o = p;
    uint32_t left = atomic_fetch_sub(&o->refs, 1) - 1;
    if (!left && o->destroy) o->destroy(o);
    return left;
}
Result object_query(void *p, const UID iid, void **out) {
    if (!out || !iid) return INVALID;
    Object *o = p;
    if (same(iid, FUnknown)) {
        if (same(o->iid, IPlugInterfaceSupport) || same(o->iid, IComponentHandler2)) o = o->peer;
    } else if (!same(iid, o->iid)) {
        o = o->peer;
        if (!o || !same(iid, o->iid)) { *out = NULL; return NO_INTERFACE; }
    }
    *out = o;
    object_retain(o);
    return OK;
}

typedef struct {
    Object object;
    size_t pos, length, limit, capacity;
    bool overflow;
    uint8_t *data;
} Memory;
static Lock streams = LOCK_INIT;
static Result read_bytes(void *p, void *dst, int32_t n, int32_t *read) {
    Memory *m = p;
    if (read) *read = 0;
    if (n < 0 || (n && !dst)) return INVALID;
    lock(&streams);
    size_t count = m->pos < m->length ? m->length - m->pos : 0;
    if (count > (size_t)n) count = n;
    if (count) memcpy(dst, m->data + m->pos, count);
    m->pos += count;
    if (read) *read = (int32_t)count;
    unlock(&streams);
    return !count && n ? REFUSED : OK;
}
static Result write_bytes(void *p, const void *src, int32_t n, int32_t *written) {
    Memory *m = p;
    if (written) *written = 0;
    if (n < 0 || (n && !src)) return INVALID;
    if (!n) return OK;
    lock(&streams);
    size_t end = m->pos + (size_t)n;
    if (end > m->limit) goto overflow;
    if (end > m->capacity) {
        size_t cap = end * 2 < m->limit ? end * 2 : m->limit;
        void *data = realloc(m->data, cap);
        if (!data) goto overflow;
        m->capacity = cap;
        m->data = data;
    }
    if (m->pos > m->length) memset(m->data + m->length, 0, m->pos - m->length);
    memcpy(m->data + m->pos, src, n);
    if (end > m->length) m->length = end;
    m->pos = end;
    if (written) *written = n;
    unlock(&streams);
    return OK;
overflow:
    m->overflow = true;
    unlock(&streams);
    return NO_MEMORY;
}
static Result seek_bytes(void *p, int64_t off, int32_t mode, int64_t *pos) {
    Memory *m = p;
    if (mode < 0 || mode > 2) return INVALID;
    lock(&streams);
    int64_t base = mode == 0 ? 0 : (int64_t)(mode == 1 ? m->pos : m->length);
    Result result = OK;
    if (off < -base) result = INVALID;
    else if (off > (int64_t)m->limit - base) {
        m->overflow = true;
        result = NO_MEMORY;
    } else {
        m->pos = base + off;
        if (pos) *pos = m->pos;
    }
    unlock(&streams);
    return result;
}
static Result tell_bytes(void *p, int64_t *pos) {
    return pos ? seek_bytes(p, 0, 1, pos) : INVALID;
}
static void free_stream(void *p) { free(((Memory *)p)->data); free(p); }
void *stream_new(const uint8_t *bytes, size_t n, size_t limit) {
    static const Stream vt = { UNKNOWN, read_bytes, write_bytes, seek_bytes, tell_bytes };
    Memory *m = calloc(1, sizeof *m);
    if (!m || n > limit) { free(m); return NULL; }
    m->object = (Object)OBJECT(vt, IBStream);
    m->object.destroy = free_stream;
    m->limit = limit;
    if (n && write_bytes(m, bytes, (int32_t)n, NULL)) { drop(m); return NULL; }
    m->pos = 0;
    return m;
}
int32_t stream_copy(void *p, uint8_t *dst) {
    Memory *m = p;
    lock(&streams);
    int32_t n = m->overflow ? -1 : (int32_t)m->length;
    if (n > 0) memcpy(dst, m->data, n);
    unlock(&streams);
    return n;
}

enum { INTEGER, REAL, STRING, BINARY, MAX_ATTRIBUTE = 16 * 1024 * 1024 };
typedef struct Entry {
    struct Entry *next;
    char *key;
    int kind;
    uint32_t size;
    uint8_t data[];
} Entry;
typedef struct { Object object; Entry *first; } List;
typedef struct { Object object; char *id; List *attrs; } Msg;
static Lock attributes = LOCK_INIT;

static void free_list(void *p) {
    Entry *e = ((List *)p)->first;
    while (e) {
        Entry *next = e->next;
        free(e->key);
        free(e);
        e = next;
    }
    free(p);
}
static void free_message(void *p) {
    Msg *m = p;
    drop(m->attrs);
    free(m->id);
    free(m);
}
static const char *get_id(void *p) {
    lock(&attributes);
    const char *id = ((Msg *)p)->id;
    unlock(&attributes);
    return id;
}
static void set_id(void *p, const char *id) {
    char *copy = id ? strdup(id) : NULL;
    lock(&attributes);
    free(((Msg *)p)->id);
    ((Msg *)p)->id = copy;
    unlock(&attributes);
}
static void *get_attrs(void *p) { return ((Msg *)p)->attrs; }
static Entry **lookup(List *l, const char *key) {
    Entry **slot = &l->first;
    while (*slot && strcmp((*slot)->key, key)) slot = &(*slot)->next;
    return slot;
}
static Result put(List *l, const char *key, int kind, const void *data, uint32_t size) {
    if (!key || (size && !data)) return INVALID;
    if (size > MAX_ATTRIBUTE) return NO_MEMORY;
    Entry *e = malloc(sizeof *e + size);
    if (!e || !(e->key = strdup(key))) { free(e); return NO_MEMORY; }
    e->size = size;
    e->kind = kind;
    if (size) memcpy(e->data, data, size);
    lock(&attributes);
    Entry **slot = lookup(l, key);
    e->next = NULL;
    if (*slot) {
        e->next = (*slot)->next;
        free((*slot)->key);
        free(*slot);
    }
    *slot = e;
    unlock(&attributes);
    return OK;
}
static Result get(List *l, const char *key, int kind, void *out, uint32_t *size) {
    if (!key || !out) return INVALID;
    lock(&attributes);
    Entry *e = *lookup(l, key);
    if (!e || e->kind != kind) { unlock(&attributes); return REFUSED; }
    if (kind == BINARY) {
        *(const void **)out = e->data;
        *size = e->size;
    } else if (kind == STRING) {
        uint32_t n = *size / 2 - 1;
        if (e->size / 2 < n) n = e->size / 2;
        memcpy(out, e->data, n * 2);
        ((uint16_t *)out)[n] = 0;
    } else memcpy(out, e->data, e->size);
    unlock(&attributes);
    return OK;
}
static Result set_int(void *p, const char *k, int64_t v) { return put(p, k, INTEGER, &v, sizeof v); }
static Result get_int(void *p, const char *k, int64_t *v) { return get(p, k, INTEGER, v, NULL); }
static Result set_float(void *p, const char *k, double v) { return put(p, k, REAL, &v, sizeof v); }
static Result get_float(void *p, const char *k, double *v) { return get(p, k, REAL, v, NULL); }
static Result set_string(void *p, const char *k, const uint16_t *s) {
    if (!s) return INVALID;
    for (uint32_t i = 0; i < MAX_ATTRIBUTE / 2; i++)
        if (!s[i]) return put(p, k, STRING, s, i * 2);
    return NO_MEMORY;
}
static Result get_string(void *p, const char *k, uint16_t *s, uint32_t n) {
    return n < 2 ? INVALID : get(p, k, STRING, s, &n);
}
static Result set_binary(void *p, const char *k, const void *b, uint32_t n) { return put(p, k, BINARY, b, n); }
static Result get_binary(void *p, const char *k, const void **b, uint32_t *n) {
    return n ? get(p, k, BINARY, b, n) : INVALID;
}
static Result create_message(void *p, UID cid, UID iid, void **out) {
    (void)p;
    static const Message msg = { UNKNOWN, get_id, set_id, get_attrs };
    static const Attributes attrs = { UNKNOWN, set_int, get_int, set_float, get_float, set_string, get_string, set_binary, get_binary };
    if (!out || !cid || !iid) return INVALID;
    *out = NULL;
    if ((!same(cid, iid) && !same(iid, FUnknown)) ||
        (!same(cid, IMessage) && !same(cid, IAttributeList))) return NO_INTERFACE;
    List *l = calloc(1, sizeof *l);
    if (!l) return NO_MEMORY;
    l->object = (Object)OBJECT(attrs, IAttributeList);
    l->object.destroy = free_list;
    if (same(cid, IAttributeList)) { *out = l; return OK; }
    Msg *m = calloc(1, sizeof *m);
    if (!m) { drop(l); return NO_MEMORY; }
    m->object = (Object)OBJECT(msg, IMessage);
    m->object.destroy = free_message;
    m->attrs = l;
    *out = m;
    return OK;
}
static Result host_name(void *p, Text out) {
    (void)p;
    if (!out) return INVALID;
    static const Text name = {'I','s','o','c','a','s','t'};
    memcpy(out, name, sizeof name);
    return OK;
}
static Result supports(void *p, const UID id) {
    (void)p;
    if (!id) return INVALID;
    const uint8_t *ids[] = { IComponent, IAudioProcessor, IEditController, IConnectionPoint, IPluginBase,
                             IPluginFactory, IPluginFactory2, IPluginFactory3, IPlugView
#ifdef _WIN32
                             , IPlugViewContentScaleSupport
#endif
    };
    for (size_t i = 0; i < sizeof ids / sizeof *ids; ++i) if (same(id, ids[i])) return OK;
    return REFUSED;
}
void *host_application(void) {
    static const Application app = { UNKNOWN, host_name, create_message };
    static const Support support = { UNKNOWN, supports };
    static Object a = OBJECT(app, IHostApplication), b = OBJECT(support, IPlugInterfaceSupport);
    if (!a.peer) { a.peer = &b; b.peer = &a; }
    return &a;
}

// Forward controller/processor notifications on the main thread only.
// A queued entry owns the message, never the destination interface.
typedef struct { Object object; void *source, *target; bool connected; } Proxy;
typedef struct { Proxy *proxy; void *message; } Notice;
static Proxy pair[2];
static Notice notices[256];
static size_t used;
static Lock guard = LOCK_INIT;
static Result unsupported(void *p, void *other) { (void)p; (void)other; return UNIMPLEMENTED; }
static Result notify(void *p, void *msg) {
    Proxy *proxy = p;
    if (!msg) return INVALID;
    if (main_thread()) {
        void *target = proxy->target;
        return target ? VT(Connection,target)->notify(target, msg) : REFUSED;
    }
    VT(Unknown,msg)->retain(msg);
    lock(&guard);
    bool ok = proxy->target && used < 256;
    if (ok) notices[used++] = (Notice){proxy, msg};
    unlock(&guard);
    if (ok) wake_main();
    else drop(msg);
    return ok ? OK : REFUSED;
}
void deliver_messages(void) {
    Notice local[256];
    lock(&guard);
    size_t count = used;
    memcpy(local, notices, count * sizeof *local);
    used = 0;
    unlock(&guard);
    for (size_t i = 0; i < count; i++) {
        notify(local[i].proxy, local[i].message);
        drop(local[i].message);
    }
}
bool connect_pair(void *component, void *controller) {
    static const Connection vt = { UNKNOWN, unsupported, unsupported, notify };
    void *a = query(component, IConnectionPoint), *b = query(controller, IConnectionPoint);
    if (!a || !b) { drop(a); drop(b); return true; }
    pair[0] = (Proxy){ OBJECT(vt, IConnectionPoint), a, b, false };
    pair[1] = (Proxy){ OBJECT(vt, IConnectionPoint), b, a, false };
    for (int i = 0; i < 2; ++i) {
        void *src = pair[i].source;
        Result r = VT(Connection,src)->connect(src, &pair[i]);
        if (r) return problem("VST3 IConnectionPoint.connect failed (%d)", r);
        pair[i].connected = true;
    }
    return true;
}
void disconnect_pair(void) {
    for (int i = 0; i < 2; ++i) {
        void *src = pair[i].source;
        if (pair[i].connected) VT(Connection,src)->disconnect(src, &pair[i]);
    }
    lock(&guard);
    pair[0].target = pair[1].target = NULL;
    unlock(&guard);
    deliver_messages();
    for (int i = 0; i < 2; ++i) {
        drop(pair[i].source);
        pair[i].source = NULL;
        pair[i].connected = false;
    }
}
