// One-use Mach rendezvous. A socket client can redeem only its own ticket.
// The reactor services requests without blocking or copying a pixel plane.
#include <mach/mach.h>
#include <servers/bootstrap.h>
#include <os/lock.h>
#include <stdint.h>
#include <string.h>
#include <stdbool.h>
#include <unistd.h>
#include <CoreVideo/CoreVideo.h>
#include <IOSurface/IOSurface.h>

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);

enum { REQUEST = 0x1500ca51, REPLY = 0x1500ca52, REFUSED = 0x1500ca53 };
typedef struct { mach_msg_header_t header; uint8_t token[16]; } Request;
typedef struct {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t ports[8];
} Reply;
typedef struct {
    uint8_t token[16];
    mach_port_t rights[8];
    unsigned count;
    uint64_t pid;
} Offer;
static Offer offers[4];
// Keep the IOSurface, not the allocating CVPixelBuffer: the latter holds
// the global use count above zero even after WindowServer is done.
static IOSurfaceRef kept[4][8];
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static mach_port_t receiver = MACH_PORT_NULL;
static void clear(Offer *item) {
    for (unsigned i=0; i<item->count; i++) mach_port_deallocate(mach_task_self(),item->rights[i]);
    memset(item,0,sizeof(*item));
}
static void clear_kept(uint32_t index) {
    for (unsigned i=0; i<8; i++) {
        if (kept[index][i]) { CFRelease(kept[index][i]); kept[index][i] = NULL; }
    }
}
bool iso_ring_open(const uint8_t *name, size_t n) {
    if (receiver) return true;
    char service[128] = {0};
    if (!n || n >= sizeof(service)) return false;
    memcpy(service, name, n);
    mach_port_t port;
    if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &port)) return false;
    if (mach_port_insert_right(mach_task_self(),port,port,MACH_MSG_TYPE_MAKE_SEND)) {
        mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
        return false;
    }
    // The projector protocol uses a per-process rendezvous. A static
    // launchd MachServices job cannot represent a dynamic service name.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    kern_return_t registered = bootstrap_register(bootstrap_port, service, port);
#pragma clang diagnostic pop
    mach_port_deallocate(mach_task_self(), port);
    if (registered != KERN_SUCCESS) {
        mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
        return false;
    }
    receiver = port;
    return true;
}
void iso_ring_close(void) {
    if (receiver) mach_port_mod_refs(mach_task_self(), receiver, MACH_PORT_RIGHT_RECEIVE, -1);
    receiver = MACH_PORT_NULL;
    os_unfair_lock_lock(&lock);
    for (unsigned i=0; i<4; i++) { clear(&offers[i]); clear_kept(i); }
    os_unfair_lock_unlock(&lock);
}
static bool eq16(const uint8_t a[16], const uint8_t b[16]) {
    uint8_t diff = 0;
    for (size_t i = 0; i < 16; i++) diff |= (uint8_t)(a[i] ^ b[i]);
    return diff == 0;
}
void iso_ring_offer(uint32_t index, uint64_t pid, const uint8_t *key, size_t n,
                    const uint32_t *ports, size_t count) {
    if (index >= 4 || n != 16 || count > 8 || !key || (count && !ports)) return;
    os_unfair_lock_lock(&lock);
    Offer *o = &offers[index];
    clear(o);
    clear_kept(index);
    o->pid = pid;
    memcpy(o->token,key,n);
    o->count = (unsigned)count;
    bool ok = true;
    for (size_t i=0; i<count; i++) {
        o->rights[i] = ports[i];
        kept[index][i] = IOSurfaceLookupFromMachPort(ports[i]);
        if (!kept[index][i]) ok = false;
    }
    if (!ok) { clear(o); clear_kept(index); }
    os_unfair_lock_unlock(&lock);
}
bool iso_ring_bind(uint32_t index, uint32_t slot, uint64_t token) {
    if (index >= 4 || slot >= 8) return false;
    os_unfair_lock_lock(&lock);
    IOSurfaceRef s = kept[index][slot];
    if (s) CFRetain(s);
    os_unfair_lock_unlock(&lock);
    if (!s) return false;
    CVPixelBufferRef pb = NULL;
    CVReturn cr = CVPixelBufferCreateWithIOSurface(NULL, s, NULL, &pb);
    CFRelease(s);
    if (cr || !pb) return false;
    int32_t rc = blood_iosurf_bind_external(token, pb);
    CVPixelBufferRelease(pb);
    return rc == 0;
}
void iso_ring_receive(void) {
    if (!receiver) return;
    for (int i=0; i<64; i++) {
        union { Request req; mach_msg_header_t h; uint64_t storage[256]; } msg = {0};
        mach_msg_option_t opts = MACH_RCV_MSG | MACH_RCV_TIMEOUT |
            MACH_RCV_TRAILER_TYPE(MACH_MSG_TRAILER_FORMAT_0) | MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT);
        kern_return_t kr = mach_msg(&msg.h,opts,0,sizeof(msg),receiver,0,MACH_PORT_NULL);
        if (kr == MACH_RCV_TOO_LARGE) continue;
        if (kr != KERN_SUCCESS) break;
        if (msg.h.msgh_size != sizeof(Request) || msg.h.msgh_id != REQUEST ||
            (msg.h.msgh_bits & MACH_MSGH_BITS_COMPLEX) ||
            MACH_MSGH_BITS_REMOTE(msg.h.msgh_bits) != MACH_MSG_TYPE_PORT_SEND_ONCE ||
            !MACH_PORT_VALID(msg.h.msgh_remote_port)) {
            mach_msg_destroy(&msg.h);
            continue;
        }
        mach_msg_audit_trailer_t *tr = (void *)((uint8_t *)&msg + sizeof(Request));
        Reply r = {0};
        r.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE,0);
        r.header.msgh_remote_port = msg.h.msgh_remote_port;
        r.header.msgh_size = sizeof(r.header);
        r.header.msgh_id = REFUSED;
        os_unfair_lock_lock(&lock);
        for (int j=0; j<4; j++) {
            Offer *o = &offers[j];
            if (!o->count || tr->msgh_trailer_size < sizeof(*tr) ||
                tr->msgh_audit.val[1] != geteuid() || tr->msgh_audit.val[5] != o->pid ||
                !eq16(o->token,msg.req.token)) continue;
            r.header.msgh_id = REPLY;
            r.header.msgh_bits |= MACH_MSGH_BITS_COMPLEX;
            r.header.msgh_size += sizeof(r.body) + o->count*sizeof(r.ports[0]);
            r.body.msgh_descriptor_count = o->count;
            for (unsigned k=0; k<o->count; k++) {
                r.ports[k].name = o->rights[k];
                r.ports[k].disposition = MACH_MSG_TYPE_MOVE_SEND;
                r.ports[k].type = MACH_MSG_PORT_DESCRIPTOR;
            }
            memset(o,0,sizeof(*o));
            break;
        }
        os_unfair_lock_unlock(&lock);
        if (mach_msg(&r.header,MACH_SEND_MSG|MACH_SEND_TIMEOUT,r.header.msgh_size,0,MACH_PORT_NULL,0,MACH_PORT_NULL))
            mach_msg_destroy(&r.header);
    }
}
