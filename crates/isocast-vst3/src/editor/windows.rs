//! A single STA hosts the plugin and its HWND. The wake event also works
//! before the first editor is created.
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use vst3::ComPtr;
use vst3::Steinberg::{
    FIDString, IPlugView, IPlugViewContentScaleSupport, IPlugViewContentScaleSupportTrait,
    kPlatformTypeHWND,
};
use windows_sys::Win32::{
    Foundation::*,
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, SetEvent},
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
use windows_sys::core::w;

use super::{Editor, Size, View};

pub(super) const PLATFORM: FIDString = kPlatformTypeHWND;

pub struct Wake(OwnedHandle);

impl Wake {
    pub fn signal(&self) {
        unsafe {
            SetEvent(self.0.as_raw_handle());
        }
    }
}

pub struct Pump {
    pub wake: Arc<Wake>,
}

impl Pump {
    pub fn new() -> Result<Self> {
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let handle = CreateEventW(null(), 0, 0, null());
            if handle.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let event = OwnedHandle::from_raw_handle(handle);
            let code = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            ensure!(
                code >= 0,
                "VST3 editor COM initialization failed ({code:#x})"
            );
            Ok(Self {
                wake: Arc::new(Wake(event)),
            })
        }
    }

    pub(super) fn prepare(&mut self) -> Result<()> {
        Ok(())
    }

    pub fn wait(&self, timeout: Duration, editor: Option<&Editor>) -> Result<()> {
        unsafe {
            let event = self.wake.0.as_raw_handle();
            let ms = timeout.as_micros().div_ceil(1000).min(u32::MAX as u128) as u32;
            if MsgWaitForMultipleObjects(1, &event, 0, ms, QS_ALLINPUT) == WAIT_FAILED {
                return Err(io::Error::last_os_error().into());
            }
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    if let Some(editor) = editor {
                        editor.view.close.set(true);
                    }
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn set_scale(view: &ComPtr<IPlugView>, dpi: u32) {
    if dpi != 0
        && let Some(scale) = view.cast::<IPlugViewContentScaleSupport>()
    {
        unsafe {
            scale.setContentScaleFactor(dpi as f32 / 96.);
        }
    }
}

pub(super) fn initial_scale(ptr: &ComPtr<IPlugView>) {
    set_scale(ptr, unsafe { GetDpiForSystem() });
}

fn outer_size(size: Size, style: WINDOW_STYLE, dpi: u32) -> Result<Size> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: size.0,
        bottom: size.1,
    };
    if unsafe { AdjustWindowRectExForDpi(&mut rect, style, 0, 0, dpi) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Size(rect.right - rect.left, rect.bottom - rect.top))
}

pub(super) struct Window {
    hwnd: HWND,
    style: WINDOW_STYLE,
    // The address stored in GWLP_USERDATA must survive moves of Window.
    _view: Box<Weak<View>>,
}

impl Window {
    pub(super) fn new(view: &Rc<View>, title: &str) -> Result<Self> {
        let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
        let mut style = WS_OVERLAPPEDWINDOW;
        if !view.can_resize {
            style &= !(WS_THICKFRAME | WS_MAXIMIZEBOX);
        }
        unsafe {
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: w!("IsocastVst3Editor"),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(io::Error::last_os_error().into());
            }
            let dpi = GetDpiForSystem();
            let Size(w, h) = outer_size(view.size.get(), style, dpi)?;
            let hwnd = CreateWindowExW(
                0,
                class.lpszClassName,
                title.as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                w,
                h,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let weak = Box::new(Rc::downgrade(view));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*weak as *const Weak<View>) as isize);
            let window = Self {
                hwnd,
                style,
                _view: weak,
            };
            let actual = GetDpiForWindow(hwnd);
            if actual != dpi {
                set_scale(&view.ptr, actual);
                window.resize(view.size.get())?;
            }
            Ok(window)
        }
    }

    pub(super) fn handle(&self) -> *mut c_void {
        self.hwnd
    }

    pub(super) fn resize(&self, size: Size) -> Result<()> {
        let Size(w, h) = outer_size(size, self.style, unsafe { GetDpiForWindow(self.hwnd) })?;
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        if unsafe { SetWindowPos(self.hwnd, null_mut(), 0, 0, w, h, flags) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub(super) fn focus(&self) -> Result<()> {
        unsafe {
            ShowWindow(
                self.hwnd,
                if IsIconic(self.hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            SetForegroundWindow(self.hwnd);
        }
        Ok(())
    }

    fn constrain(&self, view: &View, edge: u32, rect: &mut RECT) {
        let Ok(border) = outer_size(Size(0, 0), self.style, unsafe {
            GetDpiForWindow(self.hwnd)
        }) else {
            return;
        };
        let size = view.constrain(Size(
            rect.right - rect.left - border.0,
            rect.bottom - rect.top - border.1,
        ));
        let (w, h) = (size.0 + border.0, size.1 + border.1);
        if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
            rect.left = rect.right - w;
        } else {
            rect.right = rect.left + w;
        }
        if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
            rect.top = rect.bottom - h;
        } else {
            rect.bottom = rect.top + h;
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        let weak = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Weak<View>;
        if let Some(view) = weak.as_ref().and_then(Weak::upgrade) {
            match msg {
                WM_CLOSE => {
                    view.close.set(true);
                    return 0;
                }
                WM_SIZE => {
                    let mut rect = RECT::default();
                    if GetClientRect(hwnd, &mut rect) != 0 {
                        view.resized(Size(rect.right - rect.left, rect.bottom - rect.top));
                    }
                    return 0;
                }
                WM_SIZING if view.can_resize && l != 0 => {
                    if let Some(window) = view.window.get() {
                        window.constrain(&view, w as u32, &mut *(l as *mut RECT));
                        return 1;
                    }
                }
                WM_DPICHANGED if l != 0 => {
                    set_scale(&view.ptr, (w & 0xffff) as u32);
                    let r = &*(l as *const RECT);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}
