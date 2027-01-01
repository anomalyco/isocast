// macOS internal bridge between surface_mac.m and host_mac.m.
// 100% public macOS 14+ APIs; zero Metal, zero CAMetalLayer, zero private SPI.
#ifndef ISOPROJ_MAC_H
#define ISOPROJ_MAC_H

#include "projector_common.h"
#include <IOSurface/IOSurface.h>

IOSurfaceRef isoproj_surface_borrow(uint32_t handle);
void isoproj_surface_shutdown(void);

#endif