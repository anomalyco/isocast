//! Core Foundation alone services the helper until an editor is requested.
//! VST3 ViewRect dimensions on macOS are Cocoa points, including on Retina.
use std::cell::Cell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use objc2::{
    DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, kCFRunLoopDefaultMode,
};
use objc2_foundation::{
    MainThreadMarker, NSDate, NSDefaultRunLoopMode, NSNotification, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString,
};
use vst3::Steinberg::{FIDString, kPlatformTypeNSView};

use super::{Editor, Size, View};

pub(super) const PLATFORM: FIDString = kPlatformTypeNSView;

thread_local! { static APP_READY: Cell<bool> = const { Cell::new(false) }; }

// The source runs on the main thread. A CF wake alone doesn't make AppKit's
// nextEvent return, so also put a dummy event in its queue once launched.
unsafe extern "C-unwind" fn perform(_: *mut c_void) {
    if !APP_READY.get() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined, NSPoint::new(0., 0.), NSEventModifierFlags::empty(),
        0., 0, None, 0, 0, 0,
    );
    if let Some(event) = event {
        app.postEvent_atStart(&event, true);
    }
}

pub struct Wake {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
}

// SAFETY: workers only signal a source and wake its loop. Core Foundation
// permits those operations from any thread; AppKit stays on the main thread.
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Wake {
    pub fn signal(&self) {
        self.source.signal();
        self.run_loop.wake_up();
    }
}

pub struct Pump {
    pub wake: Arc<Wake>,
    app: Option<Retained<NSApplication>>,
}

impl Pump {
    pub fn new() -> Result<Self> {
        let run_loop = CFRunLoop::main().context("missing main run loop")?;
        let mut context = CFRunLoopSourceContext {
            perform: Some(perform),
            ..unsafe { std::mem::zeroed() }
        };
        let source = unsafe { CFRunLoopSource::new(None, 0, &mut context) }
            .context("cannot create VST3 wake source")?;
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
        Ok(Self {
            wake: Arc::new(Wake { run_loop, source }),
            app: None,
        })
    }

    pub(super) fn prepare(&mut self) -> Result<()> {
        if self.app.is_none() {
            let mtm = MainThreadMarker::new().context("VST3 editor requires the main thread")?;
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            app.finishLaunching();
            self.app = Some(app);
            APP_READY.set(true);
        }
        Ok(())
    }

    pub fn wait(&self, timeout: Duration, _: Option<&Editor>) -> Result<()> {
        if let Some(app) = &self.app {
            let until = NSDate::dateWithTimeIntervalSinceNow(timeout.as_secs_f64());
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                unsafe { NSDefaultRunLoopMode },
                true,
            ) {
                app.sendEvent(&event);
            }
            app.updateWindows();
        } else {
            CFRunLoop::run_in_mode(
                unsafe { kCFRunLoopDefaultMode },
                timeout.as_secs_f64(),
                true,
            );
        }
        Ok(())
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        APP_READY.set(false);
        self.wake.source.invalidate();
    }
}

impl Size {
    fn cocoa(self) -> NSSize {
        NSSize::new(f64::from(self.0), f64::from(self.1))
    }
    fn points(size: NSSize) -> Self {
        Self(size.width.round() as i32, size.height.round() as i32)
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Weak<View>]
    struct IsocastVst3WindowDelegate;

    unsafe impl NSObjectProtocol for IsocastVst3WindowDelegate {}

    unsafe impl NSWindowDelegate for IsocastVst3WindowDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _: &NSWindow) -> bool {
            if let Some(view) = self.ivars().upgrade() { view.close.set(true); }
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, _: &NSNotification) {
            if let Some(view) = self.ivars().upgrade() && let Some(window) = view.window.get() {
                view.resized(Size::points(window.content.bounds().size));
            }
        }

        #[unsafe(method(windowWillResize:toSize:))]
        fn will_resize(&self, sender: &NSWindow, frame: NSSize) -> NSSize {
            let Some(view) = self.ivars().upgrade() else { return frame };
            if view.resizing.get() || !view.can_resize { return frame; }
            let mut rect = sender.contentRectForFrameRect(NSRect::new(NSPoint::new(0., 0.), frame));
            rect.size = view.constrain(Size::points(rect.size)).cocoa();
            sender.frameRectForContentRect(rect).size
        }
    }
);

pub(super) struct Window {
    native: Retained<NSWindow>,
    content: Retained<NSView>,
    _delegate: Retained<IsocastVst3WindowDelegate>,
}

impl Window {
    pub(super) fn new(view: &Rc<View>, title: &str) -> Result<Self> {
        let mtm = MainThreadMarker::new().context("VST3 editor requires the main thread")?;
        let mut style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        if view.can_resize {
            style |= NSWindowStyleMask::Resizable;
        }
        let rect = NSRect::new(NSPoint::new(0., 0.), view.size.get().cocoa());
        let native = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe {
            native.setReleasedWhenClosed(false);
        }
        native.setTitle(&NSString::from_str(title));
        native.center();
        let content = native
            .contentView()
            .context("missing NSWindow content view")?;
        let delegate = IsocastVst3WindowDelegate::alloc(mtm).set_ivars(Rc::downgrade(view));
        let delegate: Retained<IsocastVst3WindowDelegate> =
            unsafe { msg_send![super(delegate), init] };
        native.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Ok(Self {
            native,
            content,
            _delegate: delegate,
        })
    }

    pub(super) fn handle(&self) -> *mut c_void {
        Retained::as_ptr(&self.content).cast_mut().cast()
    }

    pub(super) fn resize(&self, size: Size) -> Result<()> {
        self.native.setContentSize(size.cocoa());
        Ok(())
    }

    pub(super) fn focus(&self) -> Result<()> {
        self.native.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        NSApplication::sharedApplication(self.native.mtm()).activateIgnoringOtherApps(true);
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.native.setDelegate(None);
        self.native.close();
    }
}
