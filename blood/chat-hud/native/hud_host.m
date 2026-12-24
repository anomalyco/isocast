// Single-threaded AppKit + kqueue event host for isocast-chat-hud.
// Blocks in NSApp nextEventMatchingMask:untilDate:distantFuture when idle so
// the HUD causes 0 timer wakeups/s between socket or user events.
#if !__has_feature(objc_arc)
#error "hud_host.m requires -fobjc-arc"
#endif

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include "hud_mac.h"

#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <signal.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <unistd.h>

typedef struct {
    int32_t fd;
    bool want_r;
    bool want_w;
} WatchedFd;

static bool g_inited = false;
static int g_kq = -1;
static dispatch_source_t g_kq_src = nil;
static WatchedFd g_fds[ISOHUD_MAX_FDS];
static uint32_t g_rmask = 0;
static uint32_t g_wmask = 0;
static uint32_t g_evs[ISOHUD_EV_CAP];
static uint32_t g_ev_count = 0;
static bool g_in_wait = false;
static bool g_wake_posted = false;
static NSPanel *g_panel = nil;
static mach_timebase_info_data_t g_tb = {0, 0};

static void wake_wait(void) {
    if (!g_in_wait || g_wake_posted) return;
    g_wake_posted = true;
    NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                     location:NSZeroPoint
                                modifierFlags:0
                                    timestamp:0
                                 windowNumber:0
                                      context:nil
                                      subtype:1
                                        data1:0
                                        data2:0];
    [NSApp postEvent:ev atStart:NO];
}

void isohud_push_event(uint32_t ev) {
    if (g_ev_count < ISOHUD_EV_CAP) {
        g_evs[g_ev_count++] = ev;
    }
    wake_wait();
}

static void drain_kq(void) {
    if (g_kq < 0) return;
    struct kevent out[16];
    struct timespec zero = {0, 0};
    for (;;) {
        int n = kevent(g_kq, NULL, 0, out, 16, &zero);
        if (n <= 0) break;
        for (int i = 0; i < n; i++) {
            if (out[i].filter == EVFILT_SIGNAL) {
                if (out[i].ident == (uintptr_t)SIGUSR1) {
                    isohud_push_event(ISOHUD_EV_STATS);
                } else {
                    isohud_push_event(ISOHUD_EV_QUIT);
                }
                continue;
            }
            uint32_t tag = (uint32_t)(uintptr_t)out[i].udata;
            if (tag >= ISOHUD_MAX_FDS) continue;
            if (out[i].filter == EVFILT_READ) {
                g_rmask |= (1u << tag);
            } else if (out[i].filter == EVFILT_WRITE) {
                g_wmask |= (1u << tag);
            }
            if (out[i].flags & (EV_EOF | EV_ERROR)) {
                g_rmask |= (1u << tag);
            }
        }
        if (n < 16) break;
    }
}

static bool init_kq(void) {
    for (int i = 0; i < ISOHUD_MAX_FDS; i++) {
        g_fds[i].fd = -1;
        g_fds[i].want_r = false;
        g_fds[i].want_w = false;
    }
    g_kq = kqueue();
    if (g_kq < 0) return false;
    (void)fcntl(g_kq, F_SETFD, FD_CLOEXEC);

    signal(SIGPIPE, SIG_IGN);
    signal(SIGTERM, SIG_IGN);
    signal(SIGINT, SIG_IGN);
    signal(SIGUSR1, SIG_IGN);
    struct kevent sigs[3];
    EV_SET(&sigs[0], SIGTERM, EVFILT_SIGNAL, EV_ADD | EV_ENABLE, 0, 0, NULL);
    EV_SET(&sigs[1], SIGINT, EVFILT_SIGNAL, EV_ADD | EV_ENABLE, 0, 0, NULL);
    EV_SET(&sigs[2], SIGUSR1, EVFILT_SIGNAL, EV_ADD | EV_ENABLE, 0, 0, NULL);
    struct timespec zero = {0, 0};
    (void)kevent(g_kq, sigs, 3, NULL, 0, &zero);

    g_kq_src = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, (uintptr_t)g_kq, 0, dispatch_get_main_queue());
    if (!g_kq_src) {
        close(g_kq);
        g_kq = -1;
        return false;
    }
    int kq_fd = g_kq;
    dispatch_source_set_event_handler(g_kq_src, ^{
        drain_kq();
        wake_wait();
    });
    dispatch_source_set_cancel_handler(g_kq_src, ^{
        close(kq_fd);
    });
    dispatch_resume(g_kq_src);
    return true;
}

uint64_t isohud_now_ns(void) {
    if (g_tb.denom == 0) mach_timebase_info(&g_tb);
    __uint128_t t = (__uint128_t)mach_continuous_time() * g_tb.numer;
    return (uint64_t)(t / g_tb.denom);
}

uint32_t isohud_init(uint32_t width_pt, uint32_t height_pt, uint32_t always_on_top, uint32_t demo_mode) {
    @autoreleasepool {
        if (g_inited) return 1;
        if (!init_kq()) return 0;
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        [NSApp finishLaunching];
        g_panel = isohud_create_panel(width_pt, height_pt, always_on_top != 0, demo_mode != 0);
        if (!g_panel) return 0;
        g_inited = true;
        return 1;
    }
}

uint64_t isohud_window_id(void) {
    return g_panel ? (uint64_t)g_panel.windowNumber : 0;
}

void isohud_unwatch_fd(uint32_t tag) {
    if (tag >= ISOHUD_MAX_FDS) return;
    WatchedFd *w = &g_fds[tag];
    if (w->fd >= 0 && g_kq >= 0) {
        struct kevent ch[2];
        int n = 0;
        if (w->want_r) EV_SET(&ch[n++], (uintptr_t)w->fd, EVFILT_READ, EV_DELETE, 0, 0, NULL);
        if (w->want_w) EV_SET(&ch[n++], (uintptr_t)w->fd, EVFILT_WRITE, EV_DELETE, 0, 0, NULL);
        if (n > 0) {
            struct timespec zero = {0, 0};
            (void)kevent(g_kq, ch, n, NULL, 0, &zero);
        }
    }
    w->fd = -1;
    w->want_r = false;
    w->want_w = false;
    g_rmask &= ~(1u << tag);
    g_wmask &= ~(1u << tag);
}

uint32_t isohud_watch_fd(uint32_t tag, int32_t fd, uint32_t want_read, uint32_t want_write) {
    if (tag >= ISOHUD_MAX_FDS || g_kq < 0 || fd < 0) return 0;
    WatchedFd *w = &g_fds[tag];
    if (w->fd != fd) {
        if (w->fd >= 0) isohud_unwatch_fd(tag);
        int fl = fcntl(fd, F_GETFL, 0);
        if (fl >= 0 && (fl & O_NONBLOCK) == 0) (void)fcntl(fd, F_SETFL, fl | O_NONBLOCK);
        int one = 1;
        (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
        w->fd = fd;
    }
    bool nr = want_read != 0;
    bool nw = want_write != 0;
    struct kevent ch[2];
    int n = 0;
    void *ud = (void *)(uintptr_t)tag;
    if (nr != w->want_r) {
        uint16_t flags = nr ? (EV_ADD | EV_ENABLE | EV_CLEAR) : EV_DELETE;
        EV_SET(&ch[n++], (uintptr_t)fd, EVFILT_READ, flags, 0, 0, ud);
    }
    if (nw != w->want_w) {
        uint16_t flags = nw ? (EV_ADD | EV_ENABLE | EV_CLEAR) : EV_DELETE;
        EV_SET(&ch[n++], (uintptr_t)fd, EVFILT_WRITE, flags, 0, 0, ud);
    }
    if (n > 0) {
        struct timespec zero = {0, 0};
        if (kevent(g_kq, ch, n, NULL, 0, &zero) < 0) return 0;
    }
    w->want_r = nr;
    w->want_w = nw;
    return 1;
}

uint32_t isohud_wait(int32_t timeout_ms, uint32_t *out_masks, size_t out_masks_len,
                     uint32_t *out_events, size_t out_events_len) {
    @autoreleasepool {
        if (g_panel) [g_panel displayIfNeeded];
        drain_kq();
        bool pending = (g_rmask != 0 || g_wmask != 0 || g_ev_count > 0);
        NSDate *until = (pending || timeout_ms == 0)
            ? NSDate.distantPast
            : (timeout_ms < 0
                ? NSDate.distantFuture
                : [NSDate dateWithTimeIntervalSinceNow:(double)timeout_ms / 1000.0]);
        g_in_wait = !(pending || timeout_ms == 0);
        g_wake_posted = false;
        NSEvent *e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                        untilDate:until
                                           inMode:NSDefaultRunLoopMode
                                          dequeue:YES];
        g_in_wait = false;
        bool sent = false;
        while (e) {
            if (e.type != NSEventTypeApplicationDefined) {
                [NSApp sendEvent:e];
                sent = true;
            }
            e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                   untilDate:NSDate.distantPast
                                      inMode:NSDefaultRunLoopMode
                                     dequeue:YES];
        }
        if (sent) [NSApp updateWindows];
        drain_kq();
        if (out_masks && out_masks_len >= 2) {
            out_masks[0] = g_rmask;
            out_masks[1] = g_wmask;
        }
        g_rmask = 0;
        g_wmask = 0;
        uint32_t n = g_ev_count;
        if (n > (uint32_t)out_events_len) n = (uint32_t)out_events_len;
        for (uint32_t i = 0; i < n; i++) out_events[i] = g_evs[i];
        if (n < g_ev_count) {
            memmove(g_evs, g_evs + n, (g_ev_count - n) * sizeof(uint32_t));
        }
        g_ev_count -= n;
        return n;
    }
}

void isohud_set_tally(uint32_t rec, uint32_t live, uint32_t cover, uint32_t dot,
                      const uint8_t *fl, size_t fl_len,
                      const uint8_t *fr, size_t fr_len,
                      const uint8_t *et, size_t et_len,
                      const uint8_t *es, size_t es_len) {
    @autoreleasepool {
        isohud_view_set_tally(rec, live, cover, dot, fl, fl_len, fr, fr_len, et, et_len, es, es_len);
    }
}

void isohud_begin_rows(uint32_t count, uint32_t show_channel) {
    @autoreleasepool { isohud_view_begin_rows(count, show_channel); }
}

void isohud_push_row(const uint8_t *ts, size_t ts_len,
                     const uint8_t *ch, size_t ch_len,
                     const uint8_t *au, size_t au_len,
                     uint32_t color_rgb, uint32_t has_color, uint32_t roles,
                     const uint8_t *tx, size_t tx_len,
                     const uint8_t *rp, size_t rp_len,
                     const uint8_t *pd, size_t pd_len,
                     const uint8_t *nt, size_t nt_len) {
    @autoreleasepool {
        isohud_view_push_row(ts, ts_len, ch, ch_len, au, au_len, color_rgb, has_color, roles,
                             tx, tx_len, rp, rp_len, pd, pd_len, nt, nt_len);
    }
}

void isohud_end_rows(void) {
    @autoreleasepool { isohud_view_end_rows(); }
}

void isohud_shutdown(void) {
    @autoreleasepool {
        if (!g_inited) return;
        for (uint32_t i = 0; i < ISOHUD_MAX_FDS; i++) isohud_unwatch_fd(i);
        if (g_kq_src) {
            dispatch_source_cancel(g_kq_src);
            g_kq_src = nil;
            g_kq = -1;
        }
        isohud_destroy_panel();
        g_panel = nil;
        g_inited = false;
    }
}
