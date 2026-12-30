#ifndef BLOOD_WL_PROTOCOL_H
#define BLOOD_WL_PROTOCOL_H

/* xdg-shell v1 and linux-dmabuf v3 wire descriptions, adapted from
 * wayland-protocols. Only the requests and events negotiated here are used.
 * Copyright © 2008-2013 Kristian Høgsberg
 * Copyright © 2013      Rafael Antognolli
 * Copyright © 2013      Jasper St. Pierre
 * Copyright © 2010-2013 Intel Corporation
 * Copyright © 2015-2017 Samsung Electronics Co., Ltd
 * Copyright © 2015-2017 Red Hat Inc.
 * Copyright © 2014, 2015 Collabora, Ltd.
 *
 * Permission is hereby granted, free of charge, to any person obtaining a
 * copy of this software and associated documentation files (the "Software"),
 * to deal in the Software without restriction, including without limitation
 * the rights to use, copy, modify, merge, publish, distribute, sublicense,
 * and/or sell copies of the Software, and to permit persons to whom the
 * Software is furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice (including the next
 * paragraph) shall be included in all copies or substantial portions of the
 * Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
 * THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
 * FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
 * DEALINGS IN THE SOFTWARE.
 */
#include <stdint.h>

typedef struct wl_proxy Proxy;
typedef struct wl_display Display;
typedef struct wl_interface Interface;
typedef struct wl_message Message;
struct wl_message {
    const char *name, *signature;
    const Interface **types;
};
struct wl_interface {
    const char *name;
    int version, method_count;
    const Message *methods;
    int event_count;
    const Message *events;
};

typedef void (*Listener)(void);
typedef struct {
    Display *(*connect_fd)(int);
    void (*disconnect)(Display *);
    int (*fd)(Display *);
    int (*dispatch)(Display *);
    int (*prepare)(Display *);
    int (*read)(Display *);
    void (*cancel)(Display *);
    int (*flush)(Display *);
    Proxy *(*marshal)(Proxy *, uint32_t, const Interface *, uint32_t, uint32_t, ...);
    int (*listen)(Proxy *, Listener *, void *);
    void (*destroy)(Proxy *);
    uint32_t (*version)(Proxy *);
    const Interface *registry, *callback, *compositor, *surface, *output, *shm, *pool, *buffer;
} Wayland;

static const Interface xdg_surface, toplevel, params;
static const Interface *plain[6];
static const Interface *surface_types[] = {&xdg_surface, NULL};
static const Interface *top_types[] = {&toplevel};
static const Interface *output_types[1];
static const Interface *param_types[] = {&params};
static const Interface *buffer_types[5];

static const Message wm_requests[] = {
    {"destroy", "", plain}, {"create_positioner", "n", plain},
    {"get_xdg_surface", "no", surface_types}, {"pong", "u", plain}
};
static const Message wm_events[] = {{"ping", "u", plain}};
static const Interface wm_base = {"xdg_wm_base", 1, 4, wm_requests, 1, wm_events};

static const Message shell_requests[] = {
    {"destroy", "", plain}, {"get_toplevel", "n", top_types}, {"get_popup", "n?oo", plain},
    {"set_window_geometry", "iiii", plain}, {"ack_configure", "u", plain}
};
static const Message shell_events[] = {{"configure", "u", plain}};
static const Interface xdg_surface = {"xdg_surface", 1, 5, shell_requests, 1, shell_events};

static const Message top_requests[] = {
    {"destroy", "", plain}, {"set_parent", "?o", top_types},
    {"set_title", "s", plain}, {"set_app_id", "s", plain}, {"show_window_menu", "ouii", plain},
    {"move", "ou", plain}, {"resize", "ouu", plain}, {"set_max_size", "ii", plain},
    {"set_min_size", "ii", plain}, {"set_maximized", "", plain}, {"unset_maximized", "", plain},
    {"set_fullscreen", "?o", output_types}, {"unset_fullscreen", "", plain}, {"set_minimized", "", plain}
};
static const Message top_events[] = {{"configure", "iia", plain}, {"close", "", plain}};
static const Interface toplevel = {"xdg_toplevel", 1, 14, top_requests, 2, top_events};

static const Message dma_requests[] = {{"destroy", "", plain}, {"create_params", "n", param_types}};
static const Message dma_events[] = {{"format", "u", plain}, {"modifier", "3uuu", plain}};
static const Interface dmabuf = {"zwp_linux_dmabuf_v1", 3, 2, dma_requests, 2, dma_events};

static const Message param_requests[] = {
    {"destroy", "", plain}, {"add", "huuuuu", plain}, {"create", "iiuu", plain},
    {"create_immed", "2niiuu", buffer_types}
};
static const Message param_events[] = {{"created", "n", buffer_types}, {"failed", "", plain}};
static const Interface params = {"zwp_linux_buffer_params_v1", 3, 4, param_requests, 2, param_events};

enum {
    DISPLAY_SYNC = 0, DISPLAY_REGISTRY = 1, REGISTRY_BIND = 0, CREATE_SURFACE = 0,
    SURFACE_ATTACH = 1, SURFACE_DAMAGE = 2, SURFACE_FRAME = 3, SURFACE_COMMIT = 6,
    SHM_CREATE_POOL = 0, POOL_CREATE_BUFFER = 0, POOL_DESTROY = 1,
    WM_GET_SURFACE = 2, WM_PONG = 3, GET_TOPLEVEL = 1, ACK_CONFIGURE = 4,
    TOP_TITLE = 2, TOP_FULLSCREEN = 11, DMA_PARAMS = 1, PARAMS_ADD = 1, PARAMS_CREATE = 2,
    DESTROY_PROXY = 1, ARGB8888 = 0, XRGB8888 = 1, MODE_CURRENT = 1
};
#endif
