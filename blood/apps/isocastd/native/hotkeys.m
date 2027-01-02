// macOS global hotkeys: Carbon RegisterEventHotKey (press + release edges,
// exclusive grabs, zero TCC prompts) plus passive CGEventTap for media_* keys
// only when Input Monitoring is already granted. Links Carbon/CoreGraphics/
// CoreFoundation only (AppKit is loaded dynamically when needed).

#import <Foundation/Foundation.h>
#include <Carbon/Carbon.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CoreGraphics.h>
#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <errno.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

extern uint64_t blood_ca_now(void);
extern bool iso_app_active(void);
extern void iso_app_pump(void);

enum {
    ISO_HK_MAX_KEYS = 256,
    ISO_HK_RING_CAP = 256,
    ISO_HK_WARN_CAP = 32,
    ISO_HK_SIG = 0x69736f68u, // 'isoh'
    ISO_NSEVENT_SYSDEFINED = 14,
    ISO_NX_SUBTYPE_AUX = 8,
};

typedef struct {
    char binding[128];
    char canonical[128];
    char key[64];
    uint32_t modifiers;
    bool hold;
    bool cover;
    bool cover_on;
} IsoHkKey;

typedef struct {
    char binding[128];
    uint64_t generation;
    uint64_t at_ticks;
    bool press;
} IsoHkEdge;

typedef struct {
    IsoHkEdge items[ISO_HK_RING_CAP];
    size_t head;
    size_t count;
} IsoHkRing;

typedef struct {
    uint32_t id;
    EventHotKeyRef ref;
    char binding[128];
    bool cover;
    bool cover_on;
} IsoMacEntry;

typedef struct {
    char binding[128];
    int media_code;
    uint32_t modifiers;
    bool cover;
    bool cover_on;
} IsoMacMedia;

// Shared state protected by g_mu.
static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_cv = PTHREAD_COND_INITIALIZER;
static bool g_dirty = false;
static bool g_shutdown = false;
static IsoHkRing g_urgent = {0};
static IsoHkRing g_ordinary = {0};
static bool g_urgent_overflow = false;
static bool g_pending_cover_on = false;
static bool g_overflow = false;
static char g_warnings[ISO_HK_WARN_CAP][256];
static size_t g_warn_count = 0;

static atomic_uint_fast64_t g_current_gen = 0;

// Main-thread-only native state (isocastd runs its control reactor on the main thread).
static EventHandlerRef g_handler = NULL;
static IsoMacEntry g_entries[ISO_HK_MAX_KEYS];
static size_t g_entry_count = 0;
static IsoMacMedia g_media[ISO_HK_MAX_KEYS];
static size_t g_media_count = 0;
static uint64_t g_main_gen = 0;
static uint32_t g_next_id = 0;
static CFMachPortRef g_tap = NULL;
static CFRunLoopSourceRef g_source = NULL;

static void wake_waiter_locked(void) {
    g_dirty = true;
    pthread_cond_broadcast(&g_cv);
}

static uint64_t carbon_event_ticks(EventRef event) {
    uint64_t now = blood_ca_now();
    EventTime et = GetEventTime(event);
    EventTime cur = GetCurrentEventTime();
    if (et > 0.0 && cur >= et) {
        double age = cur - et;
        if (age <= 30.0) {
            uint64_t delta = (uint64_t)(age * 141120000.0);
            if (delta < now) return now - delta;
        }
    }
    return now;
}

static uint64_t cg_event_ticks(CGEventRef event) {
    uint64_t now = blood_ca_now();
    uint64_t ts = (uint64_t)CGEventGetTimestamp(event);
    uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    if (ts > 0 && now_ns >= ts) {
        uint64_t age_ns = now_ns - ts;
        if (age_ns <= UINT64_C(30000000000)) {
            uint64_t delta = age_ns / UINT64_C(1000000000) * UINT64_C(141120000)
                           + age_ns % UINT64_C(1000000000) * UINT64_C(141120000) / UINT64_C(1000000000);
            if (delta < now) return now - delta;
        }
    }
    return now;
}

static void push_edge(const char *binding, uint64_t generation, bool press, bool cover, bool cover_on, uint64_t at_ticks) {
    if (at_ticks == 0) at_ticks = blood_ca_now();
    pthread_mutex_lock(&g_mu);
    uint64_t cur = atomic_load_explicit(&g_current_gen, memory_order_acquire);
    bool is_live_cover_on = press && cover_on && generation == cur;
    IsoHkRing *ring = cover ? &g_urgent : &g_ordinary;
    if (ring->count >= ISO_HK_RING_CAP) {
        if (cover) {
            if (is_live_cover_on) g_pending_cover_on = true;
            g_urgent_overflow = true;
        } else {
            g_overflow = true;
        }
    } else {
        size_t idx = (ring->head + ring->count) % ISO_HK_RING_CAP;
        IsoHkEdge *slot = &ring->items[idx];
        strlcpy(slot->binding, binding, sizeof(slot->binding));
        slot->generation = generation;
        slot->at_ticks = at_ticks;
        slot->press = press;
        ring->count += 1;
    }
    wake_waiter_locked();
    pthread_mutex_unlock(&g_mu);
}

static int mac_key_code(const char *k) {
    typedef struct { const char *name; int code; } Map;
    static const Map table[] = {
        {"a", 0}, {"s", 1}, {"d", 2}, {"f", 3}, {"h", 4}, {"g", 5},
        {"z", 6}, {"x", 7}, {"c", 8}, {"v", 9}, {"b", 11}, {"q", 12},
        {"w", 13}, {"e", 14}, {"r", 15}, {"y", 16}, {"t", 17},
        {"1", 18}, {"2", 19}, {"3", 20}, {"4", 21}, {"6", 22}, {"5", 23},
        {"equal", 24}, {"9", 25}, {"7", 26}, {"minus", 27}, {"8", 28}, {"0", 29},
        {"right_bracket", 30}, {"o", 31}, {"u", 32}, {"left_bracket", 33},
        {"i", 34}, {"p", 35}, {"return", 36}, {"l", 37}, {"j", 38},
        {"quote", 39}, {"k", 40}, {"semicolon", 41}, {"backslash", 42},
        {"comma", 43}, {"slash", 44}, {"n", 45}, {"m", 46}, {"period", 47},
        {"tab", 48}, {"space", 49}, {"grave", 50}, {"backspace", 51}, {"escape", 53},
        {"numpad_decimal", 65}, {"numpad_multiply", 67}, {"numpad_plus", 69},
        {"numpad_clear", 71}, {"numpad_divide", 75}, {"numpad_enter", 76},
        {"numpad_minus", 78}, {"numpad_equal", 81},
        {"numpad_0", 82}, {"numpad_1", 83}, {"numpad_2", 84}, {"numpad_3", 85},
        {"numpad_4", 86}, {"numpad_5", 87}, {"numpad_6", 88}, {"numpad_7", 89},
        {"numpad_8", 91}, {"numpad_9", 92},
        {"f1", 122}, {"f2", 120}, {"f3", 99}, {"f4", 118}, {"f5", 96},
        {"f6", 97}, {"f7", 98}, {"f8", 100}, {"f9", 101}, {"f10", 109},
        {"f11", 103}, {"f12", 111}, {"f13", 105}, {"f14", 107}, {"f15", 113},
        {"f16", 106}, {"f17", 64}, {"f18", 79}, {"f19", 80}, {"f20", 90},
        {"home", 115}, {"pageup", 116}, {"delete", 117}, {"end", 119},
        {"pagedown", 121}, {"left", 123}, {"right", 124}, {"down", 125}, {"up", 126},
    };
    for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); ++i) {
        if (strcmp(k, table[i].name) == 0) return table[i].code;
    }
    return -1;
}

static int mac_media_code(const char *k) {
    if (strcmp(k, "media_volume_up") == 0) return 0;
    if (strcmp(k, "media_volume_down") == 0) return 1;
    if (strcmp(k, "media_mute") == 0) return 7;
    if (strcmp(k, "media_play_pause") == 0) return 16;
    if (strcmp(k, "media_next") == 0) return 17;
    if (strcmp(k, "media_previous") == 0) return 18;
    return -1;
}

static bool decode_media_cgevent(CGEventRef event, int *out_code, int *out_state) {
    if (!event) return false;
    // Lazy dlopen of AppKit only when a media key tap is actually active,
    // preserving the headless binary's zero AppKit link dependency.
    static Class ns_event_cls = Nil;
    static SEL sel_with_cg = NULL;
    static SEL sel_type = NULL;
    static SEL sel_subtype = NULL;
    static SEL sel_data1 = NULL;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        (void)dlopen("/System/Library/Frameworks/AppKit.framework/AppKit", RTLD_LAZY | RTLD_LOCAL);
        ns_event_cls = objc_getClass("NSEvent");
        sel_with_cg = sel_registerName("eventWithCGEvent:");
        sel_type = sel_registerName("type");
        sel_subtype = sel_registerName("subtype");
        sel_data1 = sel_registerName("data1");
    });
    if (!ns_event_cls || !sel_with_cg || !sel_type || !sel_subtype || !sel_data1) return false;
    @autoreleasepool {
        id (*fn_make)(Class, SEL, CGEventRef) = (id (*)(Class, SEL, CGEventRef))objc_msgSend;
        id ns = fn_make(ns_event_cls, sel_with_cg, event);
        if (!ns) return false;
        NSUInteger (*fn_type)(id, SEL) = (NSUInteger (*)(id, SEL))objc_msgSend;
        if (fn_type(ns, sel_type) != ISO_NSEVENT_SYSDEFINED) return false;
        short (*fn_sub)(id, SEL) = (short (*)(id, SEL))objc_msgSend;
        if (fn_sub(ns, sel_subtype) != ISO_NX_SUBTYPE_AUX) return false;
        NSInteger (*fn_data1)(id, SEL) = (NSInteger (*)(id, SEL))objc_msgSend;
        NSInteger data1 = fn_data1(ns, sel_data1);
        *out_code = (int)((data1 >> 16) & 0xffff);
        *out_state = (int)((data1 >> 8) & 0xff);
        return true;
    }
}

static OSStatus carbon_event(EventHandlerCallRef next, EventRef event, void *user_data) {
    (void)next;
    (void)user_data;
    EventHotKeyID hkid = {0, 0};
    OSStatus status = GetEventParameter(
        event,
        kEventParamDirectObject,
        typeEventHotKeyID,
        NULL,
        sizeof(hkid),
        NULL,
        &hkid);
    if (status != noErr || hkid.signature != ISO_HK_SIG) {
        return eventNotHandledErr;
    }
    bool press = (GetEventKind(event) == kEventHotKeyPressed);
    for (size_t i = 0; i < g_entry_count; ++i) {
        if (g_entries[i].id == hkid.id) {
            push_edge(g_entries[i].binding, g_main_gen, press, g_entries[i].cover, g_entries[i].cover_on, carbon_event_ticks(event));
            break;
        }
    }
    return noErr;
}

static CGEventRef media_event(CGEventTapProxy proxy, CGEventType type, CGEventRef event, void *user_data) {
    (void)proxy;
    (void)user_data;
    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        for (size_t i = 0; i < g_media_count; ++i) {
            push_edge(g_media[i].binding, g_main_gen, false, g_media[i].cover, g_media[i].cover_on, 0);
        }
        if (g_tap) CGEventTapEnable(g_tap, true);
        return event;
    }
    if (type != (CGEventType)ISO_NSEVENT_SYSDEFINED || !event) return event;
    int code = -1, state = -1;
    if (!decode_media_cgevent(event, &code, &state)) return event;
    if (state != 0x0a && state != 0x0b) return event;
    CGEventFlags flags = CGEventGetFlags(event);
    uint32_t mods = ((flags & (1ULL << 18)) ? 1u : 0u)
                  | ((flags & (1ULL << 19)) ? 2u : 0u)
                  | ((flags & (1ULL << 17)) ? 4u : 0u)
                  | ((flags & (1ULL << 20)) ? 8u : 0u);
    for (size_t i = 0; i < g_media_count; ++i) {
        // Release even if modifiers were lifted before the media key.
        if (code == g_media[i].media_code && (state == 0x0b || mods == g_media[i].modifiers)) {
            push_edge(g_media[i].binding, g_main_gen, state == 0x0a, g_media[i].cover, g_media[i].cover_on, cg_event_ticks(event));
        }
    }
    return event;
}

static void mac_pump_carbon_on_main(void) {
    if (!pthread_main_np()) return;
    if (g_entry_count == 0 && !g_tap && !iso_app_active()) return;
    // Drain CFRunLoop sources first (pulls WindowServer Mach messages & CGEventTap).
    for (int i = 0; i < 64; ++i) {
        if (CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, true) != kCFRunLoopRunHandledSource) break;
    }
    if (g_entry_count > 0) {
        EventTypeSpec specs[2] = {
            { kEventClassKeyboard, kEventHotKeyPressed },
            { kEventClassKeyboard, kEventHotKeyReleased },
        };
        EventRef ev = NULL;
        while (ReceiveNextEvent(2, specs, kEventDurationNoWait, true, &ev) == noErr && ev) {
            SendEventToEventTarget(ev, GetEventDispatcherTarget());
            ReleaseEvent(ev);
        }
    }
    if (iso_app_active()) iso_app_pump();
}

static void mac_clear_on_main(void) {
    for (size_t i = 0; i < g_entry_count; ++i) {
        if (g_entries[i].ref) UnregisterEventHotKey(g_entries[i].ref);
    }
    g_entry_count = 0;
    g_media_count = 0;
    if (g_tap) {
        if (g_source) {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), g_source, kCFRunLoopCommonModes);
            CFRelease(g_source);
            g_source = NULL;
        }
        CFMachPortInvalidate(g_tap);
        CFRelease(g_tap);
        g_tap = NULL;
    }
}

static NSArray *mac_fallback_regs(const IsoHkKey *keys, size_t count) {
    NSMutableArray *out = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; ++i) {
        [out addObject:@{
            @"binding": [NSString stringWithUTF8String:keys[i].binding],
            @"global": @NO,
            @"warning": @"main event loop unavailable; focused hotkeys remain available",
        }];
    }
    return out;
}

static NSArray *mac_replace_on_main(const IsoHkKey *keys, size_t count, uint64_t generation) {
    mac_clear_on_main();
    g_main_gen = generation;
    EventTargetRef target = GetEventDispatcherTarget();
    OSStatus installed = noErr;
    if (!g_handler && count > 0) {
        EventTypeSpec types[2] = {
            { kEventClassKeyboard, kEventHotKeyPressed },
            { kEventClassKeyboard, kEventHotKeyReleased },
        };
        installed = InstallEventHandler(target, carbon_event, 2, types, NULL, &g_handler);
    }
    bool needs_media = false;
    for (size_t i = 0; i < count; ++i) {
        if (strncmp(keys[i].key, "media_", 6) == 0) {
            needs_media = true;
            break;
        }
    }
    if (needs_media && CGPreflightListenEventAccess()) {
        g_tap = CGEventTapCreate(
            kCGSessionEventTap,
            kCGTailAppendEventTap,
            kCGEventTapOptionListenOnly,
            (CGEventMask)(1ULL << ISO_NSEVENT_SYSDEFINED),
            media_event,
            NULL);
        if (g_tap) {
            g_source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, g_tap, 0);
            if (!g_source) {
                CFMachPortInvalidate(g_tap);
                CFRelease(g_tap);
                g_tap = NULL;
            } else {
                CFRunLoopAddSource(CFRunLoopGetMain(), g_source, kCFRunLoopCommonModes);
            }
        }
    }
    NSMutableArray *regs = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; ++i) {
        NSString *bname = [NSString stringWithUTF8String:keys[i].binding];
        bool global = false;
        id warning = [NSNull null];
        if (strncmp(keys[i].key, "media_", 6) == 0) {
            if (g_tap) {
                int mcode = mac_media_code(keys[i].key);
                if (mcode >= 0 && g_media_count < ISO_HK_MAX_KEYS) {
                    IsoMacMedia *m = &g_media[g_media_count++];
                    strlcpy(m->binding, keys[i].binding, sizeof(m->binding));
                    m->media_code = mcode;
                    m->modifiers = keys[i].modifiers;
                    m->cover = keys[i].cover;
                    m->cover_on = keys[i].cover_on;
                    global = true;
                } else {
                    warning = @"key is unsupported on macOS; focused input remains available";
                }
            } else {
                warning = @"media keys need Input Monitoring for Isocast (System Settings > Privacy & Security > Input Monitoring), then restart the daemon; no permission is requested automatically. Focused input remains available; system media behavior is not suppressed";
            }
        } else if (installed != noErr) {
            warning = [NSString stringWithFormat:@"Carbon event handler failed (%d); focused input remains available", (int)installed];
        } else {
            int code = mac_key_code(keys[i].key);
            if (code >= 0) {
                g_next_id += 1;
                if (g_next_id == 0) g_next_id = 1;
                uint32_t id = g_next_id;
                uint32_t bits = keys[i].modifiers;
                uint32_t carbon_mods = ((bits & 1u) ? (uint32_t)controlKey : 0u)
                                     | ((bits & 2u) ? (uint32_t)optionKey : 0u)
                                     | ((bits & 4u) ? (uint32_t)shiftKey : 0u)
                                     | ((bits & 8u) ? (uint32_t)cmdKey : 0u);
                EventHotKeyRef ref = NULL;
                EventHotKeyID hkid = { .signature = ISO_HK_SIG, .id = id };
                OSStatus st = RegisterEventHotKey((UInt32)code, (UInt32)carbon_mods, hkid, target, kEventHotKeyExclusive, &ref);
                if (st == noErr && ref) {
                    if (g_entry_count < ISO_HK_MAX_KEYS) {
                        IsoMacEntry *e = &g_entries[g_entry_count++];
                        e->id = id;
                        e->ref = ref;
                        strlcpy(e->binding, keys[i].binding, sizeof(e->binding));
                        e->cover = keys[i].cover;
                        e->cover_on = keys[i].cover_on;
                        global = true;
                    } else {
                        UnregisterEventHotKey(ref);
                        warning = @"too many registered bindings";
                    }
                } else {
                    warning = [NSString stringWithFormat:@"%s: global registration failed (Carbon %d); another app/system shortcut may own this chord. Choose another key; focused input remains available",
                        keys[i].canonical, (int)st];
                }
            } else {
                warning = @"key is unsupported on macOS; focused input remains available";
            }
        }
        [regs addObject:@{
            @"binding": bname,
            @"global": @(global),
            @"warning": warning,
        }];
    }
    return regs;
}

static size_t write_json_obj(id obj, uint8_t *dst, size_t cap) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:obj
        options:NSJSONWritingWithoutEscapingSlashes error:NULL];
    if (!data || data.length == 0 || data.length > cap) return 0;
    memcpy(dst, data.bytes, data.length);
    return data.length;
}

static size_t handle_replace(const uint8_t *json, size_t len, uint8_t *dst, size_t cap) {
    NSData *input = [NSData dataWithBytesNoCopy:(void *)json length:len freeWhenDone:NO];
    id args = [NSJSONSerialization JSONObjectWithData:input options:0 error:NULL];
    if (![args isKindOfClass:[NSDictionary class]]) return 0;
    uint64_t generation = [args[@"generation"] unsignedLongLongValue];
    NSArray *arr = [args[@"keys"] isKindOfClass:[NSArray class]] ? args[@"keys"] : @[];
    size_t count = arr.count > ISO_HK_MAX_KEYS ? ISO_HK_MAX_KEYS : arr.count;

    IsoHkKey *keys = (IsoHkKey *)calloc(count > 0 ? count : 1, sizeof(IsoHkKey));
    if (!keys) return 0;
    for (size_t i = 0; i < count; ++i) {
        id row = arr[i];
        if (![row isKindOfClass:[NSDictionary class]]) continue;
        NSString *b = [row[@"binding"] isKindOfClass:[NSString class]] ? row[@"binding"] : @"";
        NSString *c = [row[@"canonical"] isKindOfClass:[NSString class]] ? row[@"canonical"] : @"";
        NSString *k = [row[@"key"] isKindOfClass:[NSString class]] ? row[@"key"] : @"";
        strlcpy(keys[i].binding, b.UTF8String ?: "", sizeof(keys[i].binding));
        strlcpy(keys[i].canonical, c.UTF8String ?: "", sizeof(keys[i].canonical));
        strlcpy(keys[i].key, k.UTF8String ?: "", sizeof(keys[i].key));
        keys[i].modifiers = [row[@"modifiers"] unsignedIntValue];
        keys[i].hold = [row[@"hold"] boolValue];
        keys[i].cover = [row[@"cover"] boolValue];
        keys[i].cover_on = [row[@"cover_on"] boolValue];
    }

    atomic_store_explicit(&g_current_gen, generation, memory_order_release);

    NSArray *regs = pthread_main_np()
        ? mac_replace_on_main(keys, count, generation)
        : mac_fallback_regs(keys, count);
    free(keys);
    return write_json_obj(@{
        @"state": @"settled",
        @"generation": @(generation),
        @"retryable": @NO,
        @"registrations": regs,
    }, dst, cap);
}

static size_t handle_wait(uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&g_mu);
    while (!g_dirty && !g_shutdown) {
        // An idle reactor with no bindings can sleep indefinitely. Let it
        // service application events even when no socket is active.
        if (iso_app_active()) {
            struct timespec interval = { .tv_nsec = 250000000 };
            if (pthread_cond_timedwait_relative_np(&g_cv, &g_mu, &interval) == ETIMEDOUT) break;
        } else {
            pthread_cond_wait(&g_cv, &g_mu);
        }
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

static NSArray *drain_ring(IsoHkRing *ring) {
    NSMutableArray *arr = [NSMutableArray arrayWithCapacity:ring->count];
    for (size_t i = 0; i < ring->count; ++i) {
        size_t idx = (ring->head + i) % ISO_HK_RING_CAP;
        IsoHkEdge *e = &ring->items[idx];
        [arr addObject:@{
            @"binding": [NSString stringWithUTF8String:e->binding],
            @"generation": @(e->generation),
            @"phase": e->press ? @"press" : @"release",
            @"at_ticks": @(e->at_ticks),
        }];
    }
    ring->head = 0;
    ring->count = 0;
    return arr;
}

static size_t handle_peek(uint8_t *dst, size_t cap) {
    mac_pump_carbon_on_main();
    pthread_mutex_lock(&g_mu);
    bool anything = g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    pthread_mutex_unlock(&g_mu);
    if (!anything || cap < 1) return 0;
    dst[0] = '1';
    return 1;
}

static size_t handle_poll(uint8_t *dst, size_t cap) {
    mac_pump_carbon_on_main();
    pthread_mutex_lock(&g_mu);
    bool anything = g_urgent.count > 0 || g_ordinary.count > 0 ||
        g_urgent_overflow || g_pending_cover_on || g_overflow || g_warn_count > 0;
    if (!anything) {
        pthread_mutex_unlock(&g_mu);
        return 0;
    }
    bool u_ovf = g_urgent_overflow;
    bool p_cov = g_pending_cover_on;
    bool o_ovf = g_overflow;
    g_urgent_overflow = false;
    g_pending_cover_on = false;
    g_overflow = false;

    NSArray *u_edges = drain_ring(&g_urgent);
    NSArray *o_edges = drain_ring(&g_ordinary);
    NSMutableArray *warns = [NSMutableArray arrayWithCapacity:g_warn_count];
    for (size_t i = 0; i < g_warn_count; ++i) {
        [warns addObject:[NSString stringWithUTF8String:g_warnings[i]]];
    }
    g_warn_count = 0;
    pthread_mutex_unlock(&g_mu);

    return write_json_obj(@{
        @"settled": [NSNull null],
        @"urgent_overflow": @(u_ovf),
        @"pending_cover_on": @(p_cov),
        @"urgent_edges": u_edges,
        @"overflow": @(o_ovf),
        @"edges": o_edges,
        @"warnings": warns,
    }, dst, cap);
}

static size_t handle_shutdown(void) {
    if (pthread_main_np()) {
        mac_clear_on_main();
        if (g_handler) {
            RemoveEventHandler(g_handler);
            g_handler = NULL;
        }
    }
    pthread_mutex_lock(&g_mu);
    g_shutdown = true;
    pthread_cond_broadcast(&g_cv);
    pthread_mutex_unlock(&g_mu);
    return 0;
}

uint64_t iso_hotkeys_rpc(const uint8_t *name, size_t n, const uint8_t *json, size_t len, uint8_t *dst, size_t capacity) {
    @autoreleasepool {
        if (n == 15 && memcmp(name, "hotkeys_replace", 15) == 0) {
            pthread_mutex_lock(&g_mu);
            g_shutdown = false;
            pthread_mutex_unlock(&g_mu);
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
}

// Local-only Carbon EventHandler test helper: posts an in-process EventRef for
// an already-registered binding onto GetMainEventQueue() so hotkeys_poll drains
// it through ReceiveNextEvent -> SendEventToEventTarget -> carbon_event without
// synthesizing system-wide keystrokes or requesting permissions.
bool iso_hotkeys_test_fire(const uint8_t *binding, size_t len, bool press) {
    if (!pthread_main_np() || !binding || len == 0 || len >= 128 || memchr(binding, 0, len)) return false;
    char target[128];
    memcpy(target, binding, len);
    target[len] = '\0';
    for (size_t i = 0; i < g_entry_count; ++i) {
        if (strcmp(g_entries[i].binding, target) == 0) {
            EventRef ev = NULL;
            EventHotKeyID hkid = { .signature = ISO_HK_SIG, .id = g_entries[i].id };
            OSStatus st = CreateEvent(
                NULL,
                kEventClassKeyboard,
                press ? kEventHotKeyPressed : kEventHotKeyReleased,
                0,
                kEventAttributeNone,
                &ev);
            if (st != noErr || !ev) return false;
            st = SetEventParameter(ev, kEventParamDirectObject, typeEventHotKeyID, sizeof(hkid), &hkid);
            if (st == noErr) {
                st = PostEventToQueue(GetMainEventQueue(), ev, kEventPriorityStandard);
            }
            ReleaseEvent(ev);
            return st == noErr;
        }
    }
    return false;
}