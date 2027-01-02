// Global pointer and click reader over macOS displays.
// Uses only CoreGraphics queries available to every process: never requires
// Input Monitoring, Accessibility or Screen Recording, and never prompts.
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#include <math.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <time.h>

enum {
    PTR_MAX_SLOTS = 8,
    PTR_SAMPLE_CAP = 256,
    PTR_CLICK_CAP = 64,
};

static const uint64_t PTR_BOUNDS_EVERY_NS = 500ULL * 1000000ULL;
static const uint64_t PTR_READ_EVERY_NS   = 8ULL * 1000000ULL;
static const uint64_t PTR_READ_ON_NS      = 1000ULL * 1000000ULL;
static const uint64_t PTR_ONE_PRESS_NS    = 20ULL * 1000000ULL;
static const uint64_t PTR_RING_NS         = 450ULL * 1000000ULL;

typedef struct {
    uint64_t seq;
    uint64_t at_ns;
    double x;
    double y;
    bool on_screen;
} PtrSample;

typedef struct {
    uint64_t seq;
    uint64_t at_ns;
    double x;
    double y;
} PtrClick;

typedef struct {
    bool active;
    CGDirectDisplayID display_id;
    CGRect bounds;
    uint64_t bounds_at_ns;
    bool bounds_valid;
    uint64_t wanted_until_ns;
    uint64_t clicks_until_ns;
    uint64_t last_read_ns;
    uint64_t last_pressed_ns;
    PtrSample latest;
    bool has_latest;
    PtrSample samples[PTR_SAMPLE_CAP];
    uint32_t sample_head;
    uint32_t sample_count;
    uint64_t sample_seq;
    PtrClick clicks[PTR_CLICK_CAP];
    uint32_t click_head;
    uint32_t click_count;
    uint64_t click_seq;
} PtrSlot;

static pthread_mutex_t g_ptr_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_ptr_cond = PTHREAD_COND_INITIALIZER;
static PtrSlot g_ptr_slots[PTR_MAX_SLOTS];
static bool g_ptr_running = false;
static bool g_ptr_stop = false;

static uint64_t ptr_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static uint64_t ptr_click_time(uint64_t at_ns, double since_secs) {
    if (!isfinite(since_secs) || since_secs < 0.0 || since_secs > 1e9) return 0;
    double ns_f = since_secs * 1e9;
    if (!isfinite(ns_f) || ns_f < 0.0 || ns_f >= (double)at_ns) return 0;
    uint64_t ns = (uint64_t)ns_f;
    if (ns >= at_ns) return 0;
    uint64_t clicked = at_ns - ns;
    return clicked > 0 ? clicked : 0;
}

static bool ptr_display_online(CGDirectDisplayID target) {
    if (target == 0) return false;
    CGDirectDisplayID ids[64];
    uint32_t count = 0;
    if (CGGetOnlineDisplayList(64, ids, &count) != kCGErrorSuccess) return false;
    for (uint32_t i = 0; i < count; ++i) {
        if (ids[i] == target) return true;
    }
    return false;
}

static bool ptr_parse_u32(NSString *s, uint32_t *out) {
    if (!s || !s.length || s.length > 10) return false;
    uint64_t v = 0;
    for (NSUInteger i = 0; i < s.length; ++i) {
        unichar c = [s characterAtIndex:i];
        if (c < '0' || c > '9') return false;
        v = v * 10ULL + (uint64_t)(c - '0');
        if (v > UINT32_MAX) return false;
    }
    *out = (uint32_t)v;
    return true;
}

static void ptr_push_sample(PtrSlot *slot, uint64_t at_ns, bool on_screen, double x, double y) {
    bool should_add = true;
    if (slot->sample_count > 0) {
        uint32_t last_idx = (slot->sample_head + slot->sample_count - 1) % PTR_SAMPLE_CAP;
        PtrSample *last = &slot->samples[last_idx];
        bool same_pos = (last->on_screen == on_screen) &&
            (!on_screen || (last->x == x && last->y == y));
        if (same_pos || last->at_ns >= at_ns) should_add = false;
    }
    PtrSample cur;
    cur.at_ns = at_ns;
    cur.x = x;
    cur.y = y;
    cur.on_screen = on_screen;
    if (should_add) {
        slot->sample_seq += 1;
        cur.seq = slot->sample_seq;
        if (slot->sample_count == PTR_SAMPLE_CAP) {
            slot->samples[slot->sample_head] = cur;
            slot->sample_head = (slot->sample_head + 1) % PTR_SAMPLE_CAP;
        } else {
            uint32_t idx = (slot->sample_head + slot->sample_count) % PTR_SAMPLE_CAP;
            slot->samples[idx] = cur;
            slot->sample_count += 1;
        }
    } else {
        cur.seq = slot->sample_seq;
    }
    slot->latest = cur;
    slot->has_latest = true;
}

static void ptr_record_reading(PtrSlot *slot, uint64_t at_ns, bool on_screen, double x, double y,
                               uint64_t clicked_ns) {
    uint64_t before = slot->last_read_ns;
    ptr_push_sample(slot, at_ns, on_screen, x, y);
    if (at_ns > slot->last_read_ns) slot->last_read_ns = at_ns;
    if (clicked_ns == 0) return;
    if (slot->last_pressed_ns != 0) {
        if (clicked_ns < slot->last_pressed_ns || (clicked_ns - slot->last_pressed_ns) < PTR_ONE_PRESS_NS) {
            return;
        }
    }
    slot->last_pressed_ns = clicked_ns;
    if (on_screen && before != 0 &&
        clicked_ns + PTR_ONE_PRESS_NS > before &&
        at_ns >= before && (at_ns - before) < PTR_RING_NS &&
        at_ns >= clicked_ns && (at_ns - clicked_ns) < PTR_RING_NS) {
        slot->click_seq += 1;
        PtrClick c;
        c.seq = slot->click_seq;
        c.at_ns = clicked_ns;
        c.x = x;
        c.y = y;
        if (slot->click_count == PTR_CLICK_CAP) {
            slot->clicks[slot->click_head] = c;
            slot->click_head = (slot->click_head + 1) % PTR_CLICK_CAP;
        } else {
            uint32_t idx = (slot->click_head + slot->click_count) % PTR_CLICK_CAP;
            slot->clicks[idx] = c;
            slot->click_count += 1;
        }
    }
}

typedef struct {
    int slot_index;
    CGDirectDisplayID display_id;
    CGRect bounds;
    bool need_bounds;
    bool want_clicks;
} PtrTask;

static void ptr_poll_batch(PtrTask *tasks, int ntasks) {
    if (ntasks <= 0) return;
    CGEventRef ev = CGEventCreate(NULL);
    uint64_t at_ns = ptr_now_ns();
    bool has_ev = (ev != NULL);
    CGPoint loc = has_ev ? CGEventGetLocation(ev) : CGPointZero;
    if (ev) CFRelease(ev);

    bool any_clicks = false;
    for (int i = 0; i < ntasks; ++i) {
        if (tasks[i].want_clicks) { any_clicks = true; break; }
    }
    uint64_t clicked_ns = 0;
    if (any_clicks) {
        double left_s = CGEventSourceSecondsSinceLastEventType(
            kCGEventSourceStateCombinedSessionState, kCGEventLeftMouseDown);
        double right_s = CGEventSourceSecondsSinceLastEventType(
            kCGEventSourceStateCombinedSessionState, kCGEventRightMouseDown);
        uint64_t left_t = ptr_click_time(at_ns, left_s);
        uint64_t right_t = ptr_click_time(at_ns, right_s);
        clicked_ns = left_t > right_t ? left_t : right_t;
    }

    CGRect fresh_bounds[PTR_MAX_SLOTS];
    bool fresh_ok[PTR_MAX_SLOTS];
    for (int i = 0; i < ntasks; ++i) {
        if (tasks[i].need_bounds) {
            if (ptr_display_online(tasks[i].display_id)) {
                fresh_bounds[i] = CGDisplayBounds(tasks[i].display_id);
                fresh_ok[i] = true;
            } else {
                fresh_bounds[i] = CGRectZero;
                fresh_ok[i] = false;
            }
        } else {
            fresh_bounds[i] = tasks[i].bounds;
            fresh_ok[i] = true;
        }
    }

    pthread_mutex_lock(&g_ptr_lock);
    for (int i = 0; i < ntasks; ++i) {
        int idx = tasks[i].slot_index;
        if (idx < 0 || idx >= PTR_MAX_SLOTS) continue;
        PtrSlot *slot = &g_ptr_slots[idx];
        if (!slot->active || slot->display_id != tasks[i].display_id) continue;
        if (tasks[i].need_bounds) {
            slot->bounds = fresh_bounds[i];
            slot->bounds_valid = fresh_ok[i];
            slot->bounds_at_ns = at_ns;
        }
        bool on_screen = false;
        double across = -1.0;
        double down = -1.0;
        CGRect b = slot->bounds;
        if (has_ev && slot->bounds_valid &&
            isfinite(b.size.width) && isfinite(b.size.height) &&
            b.size.width > 0.0 && b.size.height > 0.0) {
            double ax = (loc.x - b.origin.x) / b.size.width;
            double ay = (loc.y - b.origin.y) / b.size.height;
            if (isfinite(ax) && isfinite(ay) && ax >= 0.0 && ax < 1.0 && ay >= 0.0 && ay < 1.0) {
                on_screen = true;
                across = ax;
                down = ay;
            }
        }
        ptr_record_reading(slot, at_ns, on_screen, across, down,
                           tasks[i].want_clicks ? clicked_ns : 0);
    }
    pthread_mutex_unlock(&g_ptr_lock);
}

static void *ptr_thread_main(void *arg) {
    (void)arg;
    pthread_setname_np("isocast.pointer");
    for (;;) {
        uint64_t now = ptr_now_ns();
        PtrTask tasks[PTR_MAX_SLOTS];
        int ntasks = 0;
        pthread_mutex_lock(&g_ptr_lock);
        if (g_ptr_stop) {
            g_ptr_running = false;
            pthread_cond_broadcast(&g_ptr_cond);
            pthread_mutex_unlock(&g_ptr_lock);
            return NULL;
        }
        for (int i = 0; i < PTR_MAX_SLOTS; ++i) {
            PtrSlot *s = &g_ptr_slots[i];
            if (!s->active) continue;
            if (now >= s->wanted_until_ns) continue;
            tasks[ntasks].slot_index = i;
            tasks[ntasks].display_id = s->display_id;
            tasks[ntasks].bounds = s->bounds;
            tasks[ntasks].need_bounds = !s->bounds_valid || (now - s->bounds_at_ns) >= PTR_BOUNDS_EVERY_NS;
            tasks[ntasks].want_clicks = now < s->clicks_until_ns;
            ntasks += 1;
        }
        if (ntasks == 0) {
            g_ptr_running = false;
            pthread_cond_broadcast(&g_ptr_cond);
            pthread_mutex_unlock(&g_ptr_lock);
            return NULL;
        }
        pthread_mutex_unlock(&g_ptr_lock);

        ptr_poll_batch(tasks, ntasks);

        struct timespec ts;
        ts.tv_sec = 0;
        ts.tv_nsec = (long)PTR_READ_EVERY_NS;
        nanosleep(&ts, NULL);
    }
}

static int ptr_find_or_alloc_slot_locked(CGDirectDisplayID did) {
    int empty = -1;
    int oldest = 0;
    uint64_t oldest_wanted = UINT64_MAX;
    for (int i = 0; i < PTR_MAX_SLOTS; ++i) {
        if (g_ptr_slots[i].active && g_ptr_slots[i].display_id == did) return i;
        if (!g_ptr_slots[i].active && empty < 0) empty = i;
        if (g_ptr_slots[i].active && g_ptr_slots[i].wanted_until_ns < oldest_wanted) {
            oldest_wanted = g_ptr_slots[i].wanted_until_ns;
            oldest = i;
        }
    }
    int idx = empty >= 0 ? empty : oldest;
    memset(&g_ptr_slots[idx], 0, sizeof(PtrSlot));
    g_ptr_slots[idx].active = true;
    g_ptr_slots[idx].display_id = did;
    return idx;
}

static void ptr_ensure_thread_locked(void) {
    if (g_ptr_running || g_ptr_stop) return;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return;
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    pthread_t th;
    if (pthread_create(&th, &attr, ptr_thread_main, NULL) == 0) {
        g_ptr_running = true;
    }
    pthread_attr_destroy(&attr);
}

void iso_pointer_stop(void) {
    pthread_mutex_lock(&g_ptr_lock);
    g_ptr_stop = true;
    while (g_ptr_running) {
        pthread_cond_wait(&g_ptr_cond, &g_ptr_lock);
    }
    memset(g_ptr_slots, 0, sizeof(g_ptr_slots));
    g_ptr_stop = false;
    pthread_mutex_unlock(&g_ptr_lock);
}

NSDictionary *iso_pointer_rpc(NSDictionary *args) {
    NSString *dispStr = [args[@"display"] isKindOfClass:NSString.class] ? args[@"display"] : @"";
    bool want_clicks = [args[@"clicks"] isKindOfClass:NSNumber.class] ? [args[@"clicks"] boolValue] : false;
    bool immediate = [args[@"immediate"] isKindOfClass:NSNumber.class] ? [args[@"immediate"] boolValue] : false;
    uint64_t after_sample = [args[@"after_sample"] isKindOfClass:NSNumber.class]
        ? [args[@"after_sample"] unsignedLongLongValue] : 0;
    uint64_t after_click = [args[@"after_click"] isKindOfClass:NSNumber.class]
        ? [args[@"after_click"] unsignedLongLongValue] : 0;

    CGDirectDisplayID did = 0;
    if (!dispStr.length || [dispStr isEqualToString:@"main"]) {
        did = CGMainDisplayID();
    } else {
        uint32_t parsed = 0;
        if (ptr_parse_u32(dispStr, &parsed) && parsed != 0) {
            did = (CGDirectDisplayID)parsed;
        } else {
            did = CGMainDisplayID();
        }
    }

    uint64_t now = ptr_now_ns();
    if (did == 0) {
        return @{@"ok": @NO, @"now_ns": @(now)};
    }

    pthread_mutex_lock(&g_ptr_lock);
    int idx = ptr_find_or_alloc_slot_locked(did);
    PtrSlot *slot = &g_ptr_slots[idx];
    slot->wanted_until_ns = now + PTR_READ_ON_NS;
    if (want_clicks) slot->clicks_until_ns = now + PTR_READ_ON_NS;
    PtrTask imm_task;
    imm_task.slot_index = idx;
    imm_task.display_id = did;
    imm_task.bounds = slot->bounds;
    imm_task.need_bounds = !slot->bounds_valid || (now - slot->bounds_at_ns) >= PTR_BOUNDS_EVERY_NS;
    imm_task.want_clicks = want_clicks;
    ptr_ensure_thread_locked();
    pthread_mutex_unlock(&g_ptr_lock);

    // Immediate read is only requested on mouse_zoom toggle (control thread),
    // never on the media/render thread.
    if (immediate) {
        ptr_poll_batch(&imm_task, 1);
        now = ptr_now_ns();
    }

    NSMutableArray *samples = [NSMutableArray array];
    NSMutableArray *clicks = [NSMutableArray array];
    NSArray *latest = nil;
    uint64_t sample_seq = 0;
    uint64_t click_seq = 0;

    pthread_mutex_lock(&g_ptr_lock);
    slot = &g_ptr_slots[idx];
    if (slot->active && slot->display_id == did) {
        sample_seq = slot->sample_seq;
        click_seq = slot->click_seq;
        for (uint32_t k = 0; k < slot->sample_count; ++k) {
            uint32_t pos = (slot->sample_head + k) % PTR_SAMPLE_CAP;
            PtrSample *s = &slot->samples[pos];
            if (s->seq <= after_sample) continue;
            if (s->on_screen) {
                [samples addObject:@[@(s->at_ns), @(s->x), @(s->y)]];
            } else {
                [samples addObject:@[@(s->at_ns)]];
            }
        }
        if (want_clicks) {
            for (uint32_t k = 0; k < slot->click_count; ++k) {
                uint32_t pos = (slot->click_head + k) % PTR_CLICK_CAP;
                PtrClick *c = &slot->clicks[pos];
                if (c->seq <= after_click) continue;
                [clicks addObject:@[@(c->at_ns), @(c->x), @(c->y)]];
            }
        }
        if (slot->has_latest) {
            if (slot->latest.on_screen) {
                latest = @[@(slot->latest.at_ns), @(slot->latest.x), @(slot->latest.y)];
            } else {
                latest = @[@(slot->latest.at_ns)];
            }
        }
    }
    pthread_mutex_unlock(&g_ptr_lock);

    NSMutableDictionary *res = [NSMutableDictionary dictionaryWithDictionary:@{
        @"ok": @YES,
        @"now_ns": @(now),
        @"display": @((uint32_t)did),
        @"sample_seq": @(sample_seq),
        @"click_seq": @(click_seq),
        @"samples": samples,
        @"clicks": clicks,
    }];
    if (latest) res[@"latest"] = latest;
    return res;
}