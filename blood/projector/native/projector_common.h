// Shared constants and C ABI between platform host/surface shims and host.blood.
#ifndef ISOPROJ_COMMON_H
#define ISOPROJ_COMMON_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

enum {
    ISOPROJ_MAX_TILES = 16,
    ISOPROJ_MAX_SLOTS = 8,
    ISOPROJ_MAX_FDS = 24,
    ISOPROJ_MAX_SURFACES = 512,
    ISOPROJ_MAX_SIDE = 8192,
    ISOPROJ_EV_CAP = 64,
};

// Pixel format FourCC tags.
enum {
    ISOPROJ_FMT_RGBA = 0x52474241u, // 'RGBA'
    ISOPROJ_FMT_BGRA = 0x42475241u, // 'BGRA'
};

// Surface fetch return codes.
enum {
    ISOPROJ_FETCH_OK = 0,
    ISOPROJ_FETCH_REFUSED = 1,
    ISOPROJ_FETCH_TIMEOUT = 2,
    ISOPROJ_FETCH_LOOKUP = 3,
    ISOPROJ_FETCH_BAD_REPLY = 4,
    ISOPROJ_FETCH_BAD_FORMAT = 5,
    ISOPROJ_FETCH_OPEN_FAIL = 6,
    ISOPROJ_FETCH_TABLE_FULL = 7,
    ISOPROJ_FETCH_IO = 8,
};

// Color space tag choices.
enum {
    ISOPROJ_CS_SRGB = 0,
    ISOPROJ_CS_P3 = 1,
};

// Tile tally styles.
enum {
    ISOPROJ_TALLY_NONE = 0,
    ISOPROJ_TALLY_SUBTLE = 1,
    ISOPROJ_TALLY_PREVIEW = 2,
    ISOPROJ_TALLY_PROGRAM = 3,
};

// Tile flags for isoproj_tile_config.
enum {
    ISOPROJ_TILE_VISIBLE = 1u << 0,
    ISOPROJ_TILE_HEADER = 1u << 1,
    ISOPROJ_TILE_SAFE_GUIDES = 1u << 2,
    ISOPROJ_TILE_EMPTY = 1u << 3,
    ISOPROJ_TILE_CLICKABLE = 1u << 4,
    ISOPROJ_TILE_MONO_TAG = 1u << 5,
    ISOPROJ_TILE_MUTED_NAME = 1u << 6,
};

// Host event kinds packed into 4 x uint64_t words per event: [kind, a, b, c].
enum {
    ISOPROJ_EV_QUIT = 1,
    ISOPROJ_EV_GEOMETRY = 2,   // a=w_pt, b=h_pt, c=(scale_x1000<<32)|flags
    ISOPROJ_EV_VISIBILITY = 3, // a=visible(0/1), b=immediate_away(0/1: min/hide)
    ISOPROJ_EV_CLICK = 4,      // a=tile_idx, b=click_count(1 or 2)
    ISOPROJ_EV_KEY_SCENE = 5,  // a=scene_index(0..8)
    ISOPROJ_EV_KEY_FS = 6,     // a=0 exit, 1 toggle
    ISOPROJ_EV_STATS_SIG = 7,  // SIGUSR1
    ISOPROJ_EV_DISPLAYS = 8,   // display configuration changed
};

// Geometry flags in ISOPROJ_EV_GEOMETRY.c low 32 bits.
enum {
    ISOPROJ_GEOM_FULLSCREEN = 1u << 0,
    ISOPROJ_GEOM_MINIMIZED = 1u << 1,
    ISOPROJ_GEOM_MOVED = 1u << 2,
    ISOPROJ_GEOM_RESIZED = 1u << 3,
    ISOPROJ_GEOM_SCREEN = 1u << 4,
    ISOPROJ_GEOM_LIVE = 1u << 5,
};

// Fixed watched-handle tags.
enum {
    ISOPROJ_TAG_WATCH = 16,
    ISOPROJ_TAG_RPC = 17,
    ISOPROJ_TAG_STDIN = 18,
};

// Exported to Blood (surface_*).
int32_t isoproj_surface_fetch_ring(
    const uint8_t *service, size_t service_len,
    const uint8_t *token, size_t token_len,
    uint32_t expected_slots,
    uint32_t color_space,
    uint32_t timeout_ms,
    uint32_t *out_handles, size_t out_handles_len,
    uint32_t *out_meta, size_t out_meta_len);
uint32_t isoproj_surface_in_use(uint32_t handle);
void isoproj_surface_release(uint32_t handle);
uint32_t isoproj_surface_live_count(void);
void isoproj_surface_invalidate_service(void);

// Exported to Blood (host_* IPC).
int32_t isoproj_ipc_connect(const uint8_t *socket, size_t socket_len);
void isoproj_ipc_close(int32_t handle);
int32_t isoproj_ipc_read(int32_t handle, uint8_t *buf, size_t cap);
int32_t isoproj_ipc_write(int32_t handle, const uint8_t *data, size_t len);
int32_t isoproj_stdin_read(uint8_t *buf, size_t cap);
void isoproj_host_shutdown(void);
uint64_t isoproj_tx_commit(uint32_t flush_now);

#endif