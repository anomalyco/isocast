//! Callbacks may arrive from the processor, editor or a plugin worker thread.
//! Only the main thread talks to the controller and sends control messages.
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use isocast_vst3_protocol::MAX_PARAMS;
use vst3::Steinberg::{Vst::*, *};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use crate::editor::Wake;
use crate::params::{ParamChanges, Values};

const DEBOUNCE: Duration = Duration::from_millis(300);
const PARAM_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Default)]
pub struct Edits {
    active: HashSet<ParamID>,
    dirty: Option<Instant>,
}

impl Edits {
    pub fn editing(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn mark(&mut self) {
        self.dirty = Some(Instant::now() + DEBOUNCE);
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.dirty.filter(|_| !self.editing())
    }

    pub fn take_dirty(&mut self) -> bool {
        self.dirty.take().is_some()
    }
}

struct Message {
    target: Weak<ComPtr<IConnectionPoint>>,
    message: ComPtr<IMessage>,
}

pub struct Callbacks {
    wake: Arc<Wake>,
    main: ThreadId,
    pub edits: Mutex<Edits>,
    pub restart: AtomicI32,
    pub pending: Mutex<Values>,
    output: Mutex<Values>,
    messages: Mutex<VecDeque<Message>>,
}

impl Callbacks {
    pub fn new(wake: Arc<Wake>) -> Arc<Self> {
        Arc::new(Self {
            wake,
            main: thread::current().id(),
            edits: Mutex::default(),
            restart: AtomicI32::new(0),
            pending: Mutex::new(Values::with_capacity(MAX_PARAMS)),
            output: Mutex::new(Values::with_capacity(MAX_PARAMS)),
            messages: Mutex::default(),
        })
    }

    pub fn enqueue(&self, id: ParamID, value: ParamValue) -> Result<()> {
        let mut pending = self.pending.lock().unwrap();
        ensure!(
            pending.len() < MAX_PARAMS || pending.contains_key(&id),
            "too many pending VST3 parameters"
        );
        pending.insert(id, value);
        Ok(())
    }

    pub fn collect(&self, changes: &ParamChanges) {
        let mut output = self.output.lock().unwrap();
        let empty = output.is_empty();
        changes.collect_output(&mut output);
        if empty && !output.is_empty() {
            drop(output);
            self.wake.signal();
        }
    }

    pub fn clear_values(&self) {
        self.pending.lock().unwrap().clear();
        self.output.lock().unwrap().clear();
    }

    pub fn deliver(&self) {
        let messages = std::mem::take(&mut *self.messages.lock().unwrap());
        for msg in messages {
            if let Some(target) = msg.target.upgrade() {
                unsafe {
                    target.notify(msg.message.as_ptr());
                }
            }
        }
    }

    pub fn apply_output(
        &self,
        controller: Option<&ComPtr<IEditController>>,
        values: &mut Values,
        next: &mut Instant,
    ) {
        std::mem::swap(&mut *self.output.lock().unwrap(), values);
        if !values.is_empty() {
            for (id, value) in values.drain() {
                if let Some(c) = controller {
                    unsafe {
                        c.setParamNormalized(id, value);
                    }
                }
            }
            *next = Instant::now() + PARAM_INTERVAL;
        }
    }

    pub fn output_deadline(&self, next: Instant) -> Option<Instant> {
        (!self.output.lock().unwrap().is_empty()).then_some(next)
    }
}

pub struct ComponentHandler(pub Arc<Callbacks>);

impl Class for ComponentHandler {
    // Both interfaces derive directly from FUnknown.
    type Interfaces = (IComponentHandler, IComponentHandler2);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, id: ParamID) -> tresult {
        self.0.edits.lock().unwrap().active.insert(id);
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        if !value.is_finite() {
            return kInvalidArgument;
        }
        if self.0.enqueue(id, value.clamp(0.0, 1.0)).is_err() {
            return kOutOfMemory;
        }
        self.0.edits.lock().unwrap().mark();
        self.0.wake.signal();
        kResultOk
    }

    unsafe fn endEdit(&self, id: ParamID) -> tresult {
        let mut edits = self.0.edits.lock().unwrap();
        edits.active.remove(&id);
        edits.mark();
        drop(edits);
        self.0.wake.signal();
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: i32) -> tresult {
        self.0.restart.fetch_or(flags, Ordering::Release);
        self.0.wake.signal();
        kResultOk
    }
}

impl IComponentHandler2Trait for ComponentHandler {
    unsafe fn setDirty(&self, state: TBool) -> tresult {
        if state != 0 {
            self.0.edits.lock().unwrap().mark();
            self.0.wake.signal();
        }
        kResultOk
    }

    unsafe fn requestOpenEditor(&self, _: FIDString) -> tresult {
        kNotImplemented
    }
    unsafe fn startGroupEdit(&self) -> tresult {
        kResultOk
    }
    unsafe fn finishGroupEdit(&self) -> tresult {
        kResultOk
    }
}

struct ConnectionProxy {
    callbacks: Arc<Callbacks>,
    // Neither the proxy nor a queued message should form a COM reference
    // cycle, or call the controller's addRef/release on the audio thread.
    target: Weak<ComPtr<IConnectionPoint>>,
}

impl Class for ConnectionProxy {
    type Interfaces = (IConnectionPoint,);
}

impl IConnectionPointTrait for ConnectionProxy {
    unsafe fn connect(&self, _: *mut IConnectionPoint) -> tresult {
        kNotImplemented
    }
    unsafe fn disconnect(&self, _: *mut IConnectionPoint) -> tresult {
        kNotImplemented
    }

    unsafe fn notify(&self, message: *mut IMessage) -> tresult {
        let Some(msg) = (unsafe { ComRef::from_raw(message) }) else {
            return kInvalidArgument;
        };
        if thread::current().id() == self.callbacks.main {
            let Some(target) = self.target.upgrade() else {
                return kResultFalse;
            };
            return unsafe { target.notify(message) };
        }
        let message = msg.to_com_ptr();
        let mut messages = self.callbacks.messages.lock().unwrap();
        if self.target.strong_count() == 0 || messages.len() >= 256 {
            return kResultFalse;
        }
        messages.push_back(Message {
            target: self.target.clone(),
            message,
        });
        drop(messages);
        self.callbacks.wake.signal();
        kResultOk
    }
}

pub struct Connection {
    source: ComPtr<IConnectionPoint>,
    target: Option<Arc<ComPtr<IConnectionPoint>>>,
    proxy: ComWrapper<ConnectionProxy>,
}

impl Connection {
    pub fn pair(
        component: &ComPtr<IComponent>,
        controller: &ComPtr<IEditController>,
        callbacks: &Arc<Callbacks>,
    ) -> Result<Option<[Self; 2]>> {
        let (Some(a), Some(b)) = (
            component.cast::<IConnectionPoint>(),
            controller.cast::<IConnectionPoint>(),
        ) else {
            return Ok(None);
        };
        let connect = |source: &ComPtr<IConnectionPoint>,
                       target: &ComPtr<IConnectionPoint>|
         -> Result<Self> {
            let target = Arc::new(target.clone());
            let proxy = ComWrapper::new(ConnectionProxy {
                callbacks: callbacks.clone(),
                target: Arc::downgrade(&target),
            });
            let result =
                unsafe { source.connect(proxy.as_com_ref::<IConnectionPoint>().unwrap().as_ptr()) };
            ensure!(
                result == kResultOk,
                "VST3 IConnectionPoint.connect failed ({result})"
            );
            Ok(Self {
                source: source.clone(),
                target: Some(target),
                proxy,
            })
        };
        Ok(Some([connect(&a, &b)?, connect(&b, &a)?]))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            self.source.disconnect(
                self.proxy
                    .as_com_ref::<IConnectionPoint>()
                    .unwrap()
                    .as_ptr(),
            );
        }
        self.target.take();
        let queued = std::mem::take(&mut *self.proxy.callbacks.messages.lock().unwrap());
        drop(queued);
    }
}
