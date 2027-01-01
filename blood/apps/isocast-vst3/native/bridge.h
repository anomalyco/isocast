#pragma once
#include "abi.h"
#include <stdatomic.h>
#include "platform.h"

// Long-lived interfaces belong to this process. Objects transferred to a
// plugin (messages and streams) instead release their storage at refcount 0.
typedef struct Object {
    const void *vt;
    const uint8_t *iid;
    struct Object *peer;
    _Atomic uint32_t refs;
    void (*destroy)(void *);
} Object;
Result object_query(void *, const UID, void **);
uint32_t object_retain(void *);
uint32_t object_release(void *);
#define UNKNOWN { object_query, object_retain, object_release }
#define OBJECT(table,id) { .vt = &(table), .iid = (id), .refs = 1 }
bool problem(const char *fmt, ...);
void *host_application(void);
void *component_handler(void);
bool connect_pair(void *component, void *controller);
void disconnect_pair(void);
void deliver_messages(void);
void *stream_new(const uint8_t *bytes, size_t len, size_t limit);
int32_t stream_copy(void *stream, uint8_t *dst);
void *module_open(const uint8_t *path, size_t size);
void module_close(void);
bool has_controller(void);
void *editor_view(void);
void v3_close_editor(void);
void v3_release(void);
void shutdown_plugin(void);
