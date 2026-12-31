// A read-only consumer opens Local\isocast-vcam-<pid>-<generation>.
// Bytes [0,48) are ICVCNV01, followed by tight limited-range Rec.709 NV12.
// Sequence zero marks a write or a closed feed: acquire-load it before and
// after copying and accept only equal nonzero values.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../../../pkg/frame/dxgi/include/blood_dxgi.h"

extern PSECURITY_DESCRIPTOR iso_user_security(void);
typedef struct {
    uint64_t generation, sent, dropped;
    uint32_t w, h, fps;
    int64_t last;
    HANDLE map;
    BYTE *wire, *pixels;
} Camera;
static Camera cam;
static uint64_t rendering;
static SRWLOCK guard = SRWLOCK_INIT;
static _Atomic uint64_t *sequence(void) { return (_Atomic uint64_t *)(cam.wire+24); }

void iso_camera_stop(void) {
    AcquireSRWLockExclusive(&guard);
    if (cam.wire) {
        atomic_store_explicit(sequence(), 0, memory_order_seq_cst);
        memset(cam.wire+48, 16, (size_t)cam.w*cam.h);
        memset(cam.wire+48+(size_t)cam.w*cam.h, 128, (size_t)cam.w*cam.h/2);
        UnmapViewOfFile(cam.wire);
    }
    if (cam.generation && !rendering) blood_dxgi_free_bank(19804);
    if (cam.map) CloseHandle(cam.map);
    free(cam.pixels);
    cam = (Camera){0};
    ReleaseSRWLockExclusive(&guard);
}

// The control thread can stop publication between acquiring the texture
// and executing the plan. In that case the render worker returns it here.
void iso_camera_unbind(void) {
    AcquireSRWLockExclusive(&guard);
    if (rendering && rendering != cam.generation) blood_dxgi_free_bank(19804);
    rendering = 0;
    ReleaseSRWLockExclusive(&guard);
}

bool iso_camera_start(uint64_t generation, UINT w, UINT h, UINT fps) {
    if (!generation || w < 2 || h < 2 || w > 3840 || h > 2160 || ((w|h)&1) || !fps || fps > 240)
        return false;
    WCHAR name[128];
    if (swprintf(name, ARRAYSIZE(name), L"Local\\isocast-vcam-%lu-%llu", GetCurrentProcessId(),
                 (unsigned long long)generation) <= 0) return false;
    SECURITY_ATTRIBUTES sa = {sizeof sa, iso_user_security(), FALSE};
    if (!sa.lpSecurityDescriptor) return false;
    DWORD size = 48+w*h*3/2;
    SetLastError(ERROR_SUCCESS);
    HANDLE map = CreateFileMappingW(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0, size, name);
    DWORD err = GetLastError();
    LocalFree(sa.lpSecurityDescriptor);
    if (!map) return false;
    if (err == ERROR_ALREADY_EXISTS) { CloseHandle(map); return false; }
    BYTE *wire = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, size);
    BYTE *pixels = malloc((size_t)w*h*4);
    if (!wire || !pixels) {
        if (wire) UnmapViewOfFile(wire);
        free(pixels);
        CloseHandle(map);
        return false;
    }
    memcpy(wire, "ICVCNV01", 8);
    memcpy(wire+8, &w, 4);
    memcpy(wire+12, &h, 4);
    memcpy(wire+16, &fps, 4);
    iso_camera_stop();
    AcquireSRWLockExclusive(&guard);
    cam = (Camera){generation, 0, 0, w, h, fps, -1, map, wire, pixels};
    ReleaseSRWLockExclusive(&guard);
    return true;
}

uint64_t iso_camera_status(uint64_t *sent, uint64_t *dropped) {
    AcquireSRWLockShared(&guard);
    uint64_t generation = cam.generation;
    *sent = cam.sent;
    *dropped = cam.dropped;
    ReleaseSRWLockShared(&guard);
    return generation;
}

static void nv12(const BYTE *src, BYTE *dst, UINT w, UINT h) {
    BYTE *uv = dst+(size_t)w*h;
    for (UINT y=0; y<h; y+=2) {
        for (UINT x=0; x<w; x+=2) {
            int b=0, g=0, r=0;
            for (UINT j=0; j<2; j++) {
                UINT pos = (y+j)*w+x;
                for (UINT k=0; k<2; k++, pos++) {
                    const BYTE *p = src+pos*4;
                    b += p[0]; g += p[1]; r += p[2];
                    dst[pos] = (BYTE)(16+((5983*p[2]+20127*p[1]+2032*p[0]+16384)/32768));
                }
            }
            // Average chroma over the complete 2x2 footprint.
            *uv++ = (BYTE)(128+((-3298*r-11094*g+14392*b+65536)>>17));
            *uv++ = (BYTE)(128+((14392*r-13073*g-1319*b+65536)>>17));
        }
    }
}

bool iso_camera_frame(uint64_t generation, uint64_t token, int64_t pts) {
    if ((token>>48) != 19804 || !TryAcquireSRWLockExclusive(&guard)) return false;
    bool ok = false;
    if (generation && generation == cam.generation) {
        if (pts < 0) {
            // The media thread is the sole owner of this reserved bank.
            // Keep the allocation and staging texture across frame deadlines.
            uint32_t w, h, pitch;
            ok = !blood_dxgi_plane_info(token, 0, &w, &h, &pitch) && w == cam.w && h == cam.h;
            if (!ok) {
                blood_dxgi_free_bank(19804);
                ok = !blood_dxgi_alloc_bank(19804, 1, cam.w, cam.h, DXGI_FORMAT_B8G8R8A8_UNORM, 0, 0) &&
                     !blood_dxgi_activate(token);
            }
            if (ok) rendering = generation;
            else blood_dxgi_free_bank(19804);
        } else {
            UINT pitch, height;
            if (pts > cam.last && !blood_dxgi_read_plane(token, 0, cam.pixels, (size_t)cam.w*cam.h*4, &pitch, &height) &&
                pitch == cam.w*4 && height == cam.h) {
                atomic_store_explicit(sequence(), 0, memory_order_seq_cst);
                nv12(cam.pixels, cam.wire+48, cam.w, cam.h);
                memcpy(cam.wire+32, &pts, 8);
                memcpy(cam.wire+40, &pts, 8);
                cam.last = pts;
                atomic_store_explicit(sequence(), ++cam.sent, memory_order_release);
                ok = true;
            }
        }
        if (!ok) cam.dropped++;
    }
    ReleaseSRWLockExclusive(&guard);
    return ok;
}
