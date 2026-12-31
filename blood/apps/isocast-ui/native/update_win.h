#pragma once

// Private to the Windows desktop and WinSparkle bridge.
#include <windows.h>
#include <stdbool.h>
#include <stdint.h>

void ish_update_bind(const char *socket, size_t len);
void ish_update_busy(bool busy);
void ish_update_close(void);
uint32_t ish_updates(uint32_t ask);

// Success retains the launch lock until abort or desktop shutdown.
HANDLE ish_stop_for_update(const char *socket);
void ish_update_quit(void);
void ish_engine_start(const char *socket, size_t n);
