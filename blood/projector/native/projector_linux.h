// Linux internal bridge between surface_linux.c and host_linux.c.
#ifndef ISOPROJ_LINUX_H
#define ISOPROJ_LINUX_H

#include "projector_common.h"

typedef struct {
    const uint8_t *pixels;
    uint32_t width;
    uint32_t height;
    bool is_bgra;
} IsoProjLinuxSurface;

bool isoproj_surface_borrow(uint32_t handle, IsoProjLinuxSurface *out);
void isoproj_surface_shutdown(void);

#endif