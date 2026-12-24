// Shared constants and C ABI between Blood (`host.blood`) and the minimal
// zero-Metal AppKit NSPanel shim (`hud_host.m`, `hud_view.m`).
// 100% public macOS 14+ APIs. Zero Metal, zero CAMetalLayer, zero WebKit,
// zero logging of chat text, zero disk/NSUserDefaults writes.
#ifndef ISOHUD_MAC_H
#define ISOHUD_MAC_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

enum {
    ISOHUD_MAX_FDS = 8,
    ISOHUD_EV_CAP = 32,
};

// Host events packed into out_events[i].
enum {
    ISOHUD_EV_QUIT = 1,
    ISOHUD_EV_STATS = 2,
};

// Recording tally states.
enum {
    ISOHUD_REC_OFF = 0,
    ISOHUD_REC_STARTING = 1,
    ISOHUD_REC_ON = 2,
    ISOHUD_REC_PAUSED = 3,
};

// Stream tally states.
enum {
    ISOHUD_LIVE_OFF = 0,
    ISOHUD_LIVE_CONNECTING = 1,
    ISOHUD_LIVE_ON = 2,
    ISOHUD_LIVE_RECONNECTING = 3,
    ISOHUD_LIVE_FAILED = 4,
};

// Footer status dot tone.
enum {
    ISOHUD_DOT_DIM = 0,
    ISOHUD_DOT_OK = 1,
    ISOHUD_DOT_WARN = 2,
    ISOHUD_DOT_BAD = 3,
};

// Role bitmask (matches isocast_sdk.ROLE_*).
enum {
    ISOHUD_ROLE_OWNER = 1u,
    ISOHUD_ROLE_MOD = 2u,
    ISOHUD_ROLE_VIP = 4u,
    ISOHUD_ROLE_MEMBER = 8u,
    ISOHUD_ROLE_VERIFIED = 16u,
};

// Internal bridge from hud_view.m to hud_host.m.
void isohud_push_event(uint32_t ev);

// Internal bridge from hud_host.m to hud_view.m.
#ifdef __OBJC__
@class NSPanel;
NSPanel *isohud_create_panel(uint32_t w, uint32_t h, bool always_on_top, bool demo_mode);
void isohud_destroy_panel(void);
void isohud_view_set_tally(uint32_t rec, uint32_t live, uint32_t cover, uint32_t dot,
                           const uint8_t *footer_l, size_t footer_l_len,
                           const uint8_t *footer_r, size_t footer_r_len,
                           const uint8_t *empty_title, size_t empty_title_len,
                           const uint8_t *empty_sub, size_t empty_sub_len);
void isohud_view_begin_rows(uint32_t count, uint32_t show_channel);
void isohud_view_push_row(const uint8_t *time_s, size_t time_len,
                          const uint8_t *chan, size_t chan_len,
                          const uint8_t *author, size_t author_len,
                          uint32_t color_rgb, uint32_t has_color, uint32_t roles,
                          const uint8_t *text, size_t text_len,
                          const uint8_t *reply, size_t reply_len,
                          const uint8_t *paid, size_t paid_len,
                          const uint8_t *notice, size_t notice_len);
void isohud_view_end_rows(void);
#endif

#endif
