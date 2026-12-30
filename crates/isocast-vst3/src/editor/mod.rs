//! One native top-level window per helper. View, frame and native callbacks
//! run on the main thread. Neither the frame nor the window retains the view.
use std::cell::{Cell, OnceCell};
use std::ptr::null_mut;
use std::rc::{Rc, Weak};
use std::thread::{self, ThreadId};

use anyhow::{Context, Result, ensure};
use vst3::Steinberg::{Vst::*, *};
use vst3::{Class, ComPtr, ComWrapper};

use crate::check;

#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod platform;

use platform::{PLATFORM, Window};
pub use platform::{Pump, Wake};

pub fn autorelease<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| f())
    }
    #[cfg(not(target_os = "macos"))]
    {
        f()
    }
}

const NO_EDITOR: &str = "this VST3 plugin does not provide a native editor window";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size(i32, i32);

impl Size {
    fn valid(self) -> bool {
        (1..=8192).contains(&self.0) && (1..=8192).contains(&self.1)
    }

    fn from_rect(rect: &ViewRect) -> Option<Self> {
        let size = Self(
            rect.right.checked_sub(rect.left)?,
            rect.bottom.checked_sub(rect.top)?,
        );
        size.valid().then_some(size)
    }

    fn rect(self) -> ViewRect {
        ViewRect {
            left: 0,
            top: 0,
            right: self.0,
            bottom: self.1,
        }
    }
}

struct View {
    // Drop the view's COM reference before destroying the native parent.
    ptr: ComPtr<IPlugView>,
    window: OnceCell<Window>,
    can_resize: bool,
    size: Cell<Size>,
    resizing: Cell<bool>,
    close: Cell<bool>,
}

impl View {
    fn window(&self) -> &Window {
        self.window.get().unwrap()
    }

    fn resized(&self, size: Size) {
        if !size.valid() || self.resizing.get() || self.size.get() == size {
            return;
        }
        self.resizing.set(true);
        self.size.set(size);
        unsafe {
            self.ptr.onSize(&mut size.rect());
        }
        self.resizing.set(false);
    }

    #[cfg(not(target_os = "linux"))]
    fn constrain(&self, proposed: Size) -> Size {
        if !self.can_resize || self.resizing.get() {
            return self.size.get();
        }
        let mut rect = proposed.rect();
        if unsafe { self.ptr.checkSizeConstraint(&mut rect) } == kResultOk
            && let Some(size) = Size::from_rect(&rect)
        {
            return size;
        }
        if proposed.valid() {
            proposed
        } else {
            self.size.get()
        }
    }
}

struct PlugFrame {
    thread: ThreadId,
    view: Weak<View>,
    #[cfg(target_os = "linux")]
    handlers: platform::Handlers,
}

impl Class for PlugFrame {
    #[cfg(target_os = "linux")]
    type Interfaces = (IPlugFrame, Linux::IRunLoop);
    #[cfg(not(target_os = "linux"))]
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for PlugFrame {
    unsafe fn resizeView(&self, ptr: *mut IPlugView, rect: *mut ViewRect) -> tresult {
        if self.thread != thread::current().id() || rect.is_null() {
            return kInvalidArgument;
        }
        let Some(view) = self.view.upgrade() else {
            return kResultFalse;
        };
        if view.ptr.as_ptr() != ptr {
            return kInvalidArgument;
        }
        let Some(size) = Size::from_rect(unsafe { &*rect }) else {
            return kInvalidArgument;
        };
        if view.resizing.replace(true) {
            return kResultFalse;
        }
        let result = if view.window.get().is_some_and(|w| w.resize(size).is_err()) {
            kResultFalse
        } else {
            view.size.set(size);
            unsafe { view.ptr.onSize(rect) }
        };
        view.resizing.set(false);
        result
    }
}

pub struct Editor {
    view: Rc<View>,
    frame: ComWrapper<PlugFrame>,
    attached: bool,
}

impl Editor {
    pub fn open(
        pump: &mut Pump,
        controller: Option<&ComPtr<IEditController>>,
        title: &str,
    ) -> Result<Self> {
        let controller = controller.context(NO_EDITOR)?;
        pump.prepare()?;
        let ptr = unsafe { ComPtr::from_raw(controller.createView(ViewType::kEditor)) }
            .context(NO_EDITOR)?;
        ensure!(
            unsafe { ptr.isPlatformTypeSupported(PLATFORM) } == kResultTrue,
            "the VST3 editor does not support this window system"
        );
        #[cfg(windows)]
        platform::initial_scale(&ptr);
        let view = Rc::new(View {
            can_resize: unsafe { ptr.canResize() } == kResultTrue,
            ptr,
            window: OnceCell::new(),
            size: Cell::new(Size(640, 480)),
            resizing: Cell::new(false),
            close: Cell::new(false),
        });
        let frame = ComWrapper::new(PlugFrame {
            thread: thread::current().id(),
            view: Rc::downgrade(&view),
            #[cfg(target_os = "linux")]
            handlers: platform::Handlers::new(pump.wake.clone()),
        });
        let mut editor = Self {
            view,
            frame,
            attached: false,
        };
        let view = &editor.view;
        let frame_ptr = editor.frame.as_com_ref::<IPlugFrame>().unwrap().as_ptr();
        check(unsafe { view.ptr.setFrame(frame_ptr) }, "editor.setFrame")?;
        let mut rect = Size(0, 0).rect();
        if unsafe { view.ptr.getSize(&mut rect) } == kResultOk
            && let Some(size) = Size::from_rect(&rect)
        {
            view.size.set(size);
        }
        let window = Window::new(view, title)?;
        view.window.set(window).ok().unwrap();
        check(
            unsafe { view.ptr.attached(view.window().handle(), PLATFORM) },
            "editor.attached",
        )?;
        editor.attached = true;
        editor.focus()?;
        Ok(editor)
    }

    pub fn focus(&self) -> Result<()> {
        self.view.window().focus()
    }
    pub fn close_requested(&self) -> bool {
        self.view.close.get()
    }

    pub fn size(&self) -> (u32, u32) {
        let Size(w, h) = self.view.size.get();
        (w as u32, h as u32)
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        unsafe {
            if self.attached {
                self.view.ptr.removed();
            }
            self.view.ptr.setFrame(null_mut());
        }
    }
}
