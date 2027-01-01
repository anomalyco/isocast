// Windows IPlugFrame and HWND parent window for native VST3 plugin editors.
#include "bridge.h"
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <limits.h>
#include <stdlib.h>

typedef struct {
    Object object;
    void *view;
    HWND hwnd;
    DWORD style;
    int32_t width, height;
    bool attached, resizing, resizable, close;
} Frame;

static Frame *current = NULL;
static const char platform[] = "HWND";
static const WCHAR class_name[] = L"IsocastVst3Editor";

void win_request_close(void) {
    if (current) current->close = true;
}

static bool dimensions(ViewRect r, int32_t *w, int32_t *h) {
    int64_t width = (int64_t)r.right - r.left;
    int64_t height = (int64_t)r.bottom - r.top;
    if (width < 1 || width > 8192 || height < 1 || height > 8192) return false;
    *w = (int32_t)width;
    *h = (int32_t)height;
    return true;
}

static void set_scale(void *view, UINT dpi) {
    if (!dpi || !view) return;
    void *scale = query(view, IPlugViewContentScaleSupport);
    if (scale) {
        VT(ContentScale, scale)->set_scale(scale, (float)dpi / 96.0f);
        drop(scale);
    }
}

static bool outer_size(int32_t w, int32_t h, DWORD style, UINT dpi, int32_t *ow, int32_t *oh) {
    RECT r = { 0, 0, w, h };
    if (!AdjustWindowRectExForDpi(&r, style, FALSE, 0, dpi)) return false;
    *ow = r.right - r.left;
    *oh = r.bottom - r.top;
    return true;
}

static bool window_resize(Frame *f, int32_t w, int32_t h) {
    int32_t ow = 0, oh = 0;
    if (!outer_size(w, h, f->style, GetDpiForWindow(f->hwnd), &ow, &oh)) return false;
    return SetWindowPos(f->hwnd, NULL, 0, 0, ow, oh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE) != 0;
}

static void constrain_rect(Frame *f, UINT edge, RECT *rc) {
    if (!f->resizable || f->resizing) return;
    int32_t bw = 0, bh = 0;
    if (!outer_size(0, 0, f->style, GetDpiForWindow(f->hwnd), &bw, &bh)) return;
    int32_t pw = (rc->right - rc->left) - bw;
    int32_t ph = (rc->bottom - rc->top) - bh;
    int32_t cw = f->width, ch = f->height;
    ViewRect vr = { 0, 0, pw, ph };
    if (VT(PlugView, f->view)->constrain(f->view, &vr) == OK && dimensions(vr, &cw, &ch)) {
        // Plugin accepted/clamped the proposed size.
    } else if (pw >= 1 && pw <= 8192 && ph >= 1 && ph <= 8192) {
        cw = pw;
        ch = ph;
    }
    int32_t tw = cw + bw;
    int32_t th = ch + bh;
    if (edge == WMSZ_LEFT || edge == WMSZ_TOPLEFT || edge == WMSZ_BOTTOMLEFT) rc->left = rc->right - tw;
    else rc->right = rc->left + tw;
    if (edge == WMSZ_TOP || edge == WMSZ_TOPLEFT || edge == WMSZ_TOPRIGHT) rc->top = rc->bottom - th;
    else rc->bottom = rc->top + th;
}

static LRESULT CALLBACK window_proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l) {
    if (msg == WM_NCDESTROY) SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    Frame *f = (Frame *)(uintptr_t)GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if (f && f == current) {
        switch (msg) {
            case WM_CLOSE:
                f->close = true;
                return 0;
            case WM_DESTROY:
                f->close = true;
                f->hwnd = NULL;
                return 0;
            case WM_SIZE: {
                RECT rc;
                int32_t nw = 0, nh = 0;
                if (GetClientRect(hwnd, &rc)) {
                    ViewRect vr = { 0, 0, rc.right - rc.left, rc.bottom - rc.top };
                    if (!f->resizing && dimensions(vr, &nw, &nh) && (nw != f->width || nh != f->height)) {
                        f->resizing = true;
                        f->width = nw;
                        f->height = nh;
                        VT(PlugView, f->view)->on_size(f->view, &vr);
                        f->resizing = false;
                    }
                }
                return 0;
            }
            case WM_SIZING:
                if (f->resizable && l != 0) {
                    constrain_rect(f, (UINT)w, (RECT *)l);
                    return TRUE;
                }
                break;
            case WM_DPICHANGED:
                if (l != 0) {
                    set_scale(f->view, (UINT)(w & 0xffff));
                    const RECT *rc = (const RECT *)l;
                    SetWindowPos(hwnd, NULL, rc->left, rc->top, rc->right - rc->left, rc->bottom - rc->top,
                                 SWP_NOZORDER | SWP_NOACTIVATE);
                    return 0;
                }
                break;
            default:
                break;
        }
    }
    return DefWindowProcW(hwnd, msg, w, l);
}

static Result resize(void *p, void *view, ViewRect *r) {
    Frame *f = p;
    int32_t w = 0, h = 0;
    if (!main_thread() || !r) return INVALID;
    if (f != current) return REFUSED;
    if (view != f->view || !dimensions(*r, &w, &h)) return INVALID;
    if (f->resizing) return REFUSED;
    f->resizing = true;
    Result result = OK;
    if (f->hwnd && !window_resize(f, w, h)) {
        result = REFUSED;
    } else {
        f->width = w;
        f->height = h;
        result = VT(PlugView, view)->on_size(view, r);
    }
    f->resizing = false;
    return result;
}

bool v3_close_requested(void) { return current && current->close; }

void v3_close_editor(void) {
    Frame *f = current;
    if (!f) return;
    if (f->attached) VT(PlugView, f->view)->remove(f->view);
    VT(PlugView, f->view)->frame(f->view, NULL);
    current = NULL;
    drop(f->view);
    f->view = NULL;
    if (f->hwnd) {
        SetWindowLongPtrW(f->hwnd, GWLP_USERDATA, 0);
        DestroyWindow(f->hwnd);
        f->hwnd = NULL;
    }
    drop(f);
}

static bool create_window(Frame *f, const uint8_t *title, size_t len) {
    WCHAR wtitle[512];
    if (len > 0 && len <= INT_MAX && !memchr(title, 0, len)) {
        int got = MultiByteToWideChar(CP_UTF8, 0, (const char *)title, (int)len, wtitle,
                                      (int)(sizeof wtitle / sizeof wtitle[0]) - 1);
        if (got > 0) wtitle[got] = 0;
        else wcscpy(wtitle, L"VST3");
    } else {
        wcscpy(wtitle, L"VST3");
    }
    DWORD style = WS_OVERLAPPEDWINDOW;
    if (!f->resizable) style &= ~(DWORD)(WS_THICKFRAME | WS_MAXIMIZEBOX);
    HINSTANCE inst = GetModuleHandleW(NULL);
    WNDCLASSW wc;
    memset(&wc, 0, sizeof wc);
    wc.lpfnWndProc = window_proc;
    wc.hInstance = inst;
    wc.hCursor = LoadCursorW(NULL, (LPCWSTR)IDC_ARROW);
    wc.lpszClassName = class_name;
    if (!RegisterClassW(&wc) && GetLastError() != ERROR_CLASS_ALREADY_EXISTS) {
        return problem("cannot register VST3 editor window class (%lu)", (unsigned long)GetLastError());
    }
    UINT dpi = GetDpiForSystem();
    int32_t ow = 0, oh = 0;
    if (!outer_size(f->width, f->height, style, dpi, &ow, &oh)) {
        return problem("cannot size VST3 editor window (%lu)", (unsigned long)GetLastError());
    }
    HWND hwnd = CreateWindowExW(
        0, class_name, wtitle, style,
        CW_USEDEFAULT, CW_USEDEFAULT, ow, oh,
        NULL, NULL, inst, NULL
    );
    if (!hwnd) {
        return problem("cannot create VST3 editor window (%lu)", (unsigned long)GetLastError());
    }
    f->hwnd = hwnd;
    f->style = style;
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (LONG_PTR)(uintptr_t)f);
    UINT actual = GetDpiForWindow(hwnd);
    if (actual != dpi) {
        set_scale(f->view, actual);
        if (!window_resize(f, f->width, f->height)) {
            return problem("cannot resize VST3 editor window for DPI (%lu)", (unsigned long)GetLastError());
        }
    }
    return true;
}

static bool attach(const uint8_t *title, size_t len) {
    static const PlugFrame vt = { UNKNOWN, resize };
    if (!has_controller()) return problem("this VST3 plugin does not provide a native editor window");
    void *view = editor_view();
    if (!view) return problem("this VST3 plugin does not provide a native editor window");
    if (VT(PlugView, view)->supported(view, platform) != OK) {
        drop(view);
        return problem("the VST3 editor does not support this window system");
    }
    set_scale(view, GetDpiForSystem());
    Frame *f = calloc(1, sizeof *f);
    if (!f) {
        drop(view);
        return problem("cannot allocate VST3 editor");
    }
    current = f;
    f->object = (Object)OBJECT(vt, IPlugFrame);
    f->object.destroy = free;
    f->view = view;
    f->width = 640;
    f->height = 480;
    f->resizable = VT(PlugView, view)->resizable(view) == OK;
    Result code = VT(PlugView, view)->frame(view, f);
    if (code != OK) return problem("VST3 editor.setFrame failed (%d)", code);
    ViewRect r = { 0, 0, 0, 0 };
    if (VT(PlugView, view)->size(view, &r) == OK) dimensions(r, &f->width, &f->height);
    if (!create_window(f, title, len)) return false;
    code = VT(PlugView, view)->attach(view, (void *)f->hwnd, platform);
    if (code != OK) return problem("VST3 editor.attached failed (%d)", code);
    f->attached = true;
    return true;
}

bool v3_open_editor(const uint8_t *title, size_t len, int32_t *size, size_t n) {
    if (n != 2) return false;
    bool refocus = current != NULL;
    if (!refocus && !attach(title, len)) {
        v3_close_editor();
        return false;
    }
    Frame *f = current;
    ShowWindow(f->hwnd, IsIconic(f->hwnd) ? SW_RESTORE : SW_SHOW);
    SetForegroundWindow(f->hwnd);
    size[0] = f->width;
    size[1] = f->height;
    return true;
}
