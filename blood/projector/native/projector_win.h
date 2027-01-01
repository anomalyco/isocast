// Windows internal bridge between surface_win.c and host_win.c.
#ifndef ISOPROJ_WIN_H
#define ISOPROJ_WIN_H

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef COBJMACROS
#define COBJMACROS
#endif
#ifndef _CRT_SECURE_NO_WARNINGS
#define _CRT_SECURE_NO_WARNINGS
#endif

#include "projector_common.h"
#include <windows.h>
#include <d3d11_1.h>
#include <dxgi1_2.h>

enum {
    ISOPROJ_WIN_KIND_TEXTURE = 1,
    ISOPROJ_WIN_KIND_SECTION = 2,
};

typedef struct {
    uint32_t kind;
    uint32_t width;
    uint32_t height;
    bool is_bgra;
    ID3D11Texture2D *tex;
    IDXGIKeyedMutex *key;
    const uint8_t *section;
} IsoProjWinSurface;

// Provided by surface_win.c to host_win.c.
bool isoproj_win_d3d_ensure(
    ID3D11Device **out_dev,
    ID3D11Device1 **out_dev1,
    ID3D11DeviceContext **out_ctx,
    ID3D11DeviceContext1 **out_ctx1,
    IDXGIFactory2 **out_factory,
    uint64_t *out_luid);
bool isoproj_win_d3d_is_lost(HRESULT hr);
void isoproj_win_d3d_shutdown(void);
bool isoproj_surface_borrow(uint32_t handle, IsoProjWinSurface *out);
void isoproj_surface_shutdown(void);

// Provided by host_win.c to surface_win.c.
DWORD isoproj_ipc_server_pid(int32_t handle);
HANDLE isoproj_win_open_verified_pipe(
    const WCHAR *pipe_path,
    DWORD expected_pid,
    DWORD *out_pid,
    bool overlapped,
    uint32_t timeout_ms);
bool isoproj_win_pipe_name_valid(const WCHAR *path);

#endif