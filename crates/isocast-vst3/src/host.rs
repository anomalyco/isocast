//! Main-thread ownership of the VST3 lifecycle, controller, editor and state.
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use isocast_vst3_protocol::{
    CtrlCommand, CtrlEvent, CtrlMessage, CtrlResult, FRAMES, HostConfig, MAX_PARAMS, ParamInfo,
    SAMPLE_RATE, StateSnapshot, transport::Channel, write_json_frame,
};
use vst3::Steinberg::{
    Vst::{ParameterInfo_::ParameterFlags_::*, RestartFlags_::*, *},
    *,
};
use vst3::{ComPtr, ComWrapper};

use crate::buses::{AUDIO, INPUT, Layout, REALTIME, SAMPLE32};
use crate::callbacks::{Callbacks, ComponentHandler, Connection};
use crate::check;
use crate::com::wide;
use crate::dsp::{Audio, DspState};
use crate::editor::{Editor, Pump, Wake};
use crate::factory::{Effect, Factory};
use crate::params::Values;
use crate::state::Chunks;

pub struct Host {
    pub editor: Option<Editor>,
    connections: Option<[Connection; 2]>,
    controller: Option<ComPtr<IEditController>>,
    single: bool,
    handler: ComWrapper<ComponentHandler>,
    pub audio: Arc<Audio>,
    active: bool,
    effect: Effect,
    // The factory, its host context and the loaded module outlive all instances.
    factory: Factory,
    title: String,
    last_emitted_state: StateSnapshot,
    output: Values,
    next_output: Instant,
}

impl Host {
    pub fn load(cfg: HostConfig, wake: Arc<Wake>) -> Result<Self> {
        ensure!(
            cfg.sample_rate == SAMPLE_RATE && cfg.max_block_size == FRAMES as u32,
            "VST3 requires {SAMPLE_RATE} Hz and {FRAMES} frames per block"
        );
        let snapshot = StateSnapshot {
            state: cfg.state,
            controller_state: cfg.controller_state,
        };
        let chunks = Chunks::decode(&snapshot)?;
        let factory = Factory::load(&cfg.bundle_path)?;
        let effect = factory.select(cfg.class_id.as_deref())?;
        let callbacks = Callbacks::new(wake);
        let audio = Audio::new(
            effect.processor.clone(),
            callbacks.clone(),
            DspState::new(effect.layout.clone(), cfg.sidechain_enabled),
        );
        let title = if cfg.title.is_empty() {
            effect.class.name.clone()
        } else {
            cfg.title
        };
        let mut host = Self {
            editor: None,
            controller: None,
            connections: None,
            single: false,
            handler: ComWrapper::new(ComponentHandler(callbacks)),
            audio,
            active: false,
            effect,
            factory,
            title,
            last_emitted_state: snapshot,
            output: Values::with_capacity(MAX_PARAMS),
            next_output: Instant::now(),
        };
        host.init_controller()?;
        host.effect
            .layout
            .activate(&host.effect.component, cfg.sidechain_enabled)?;
        host.setup()?;
        chunks.restore(&host.effect.component, host.split(), true)?;
        check(unsafe { host.effect.component.setActive(1) }, "setActive")?;
        host.active = true;
        host.audio.paused(|dsp| {
            host.audio.processing(true)?;
            dsp.running = true;
            host.audio.update_latency();
            Ok(())
        })?;
        Ok(host)
    }

    fn setup(&self) -> Result<()> {
        let mut setup = ProcessSetup {
            processMode: REALTIME,
            symbolicSampleSize: SAMPLE32,
            maxSamplesPerBlock: FRAMES as i32,
            sampleRate: SAMPLE_RATE as f64,
        };
        check(
            unsafe { self.audio.processor.setupProcessing(&mut setup) },
            "setupProcessing",
        )
    }

    fn init_controller(&mut self) -> Result<()> {
        let component = &self.effect.component;
        self.controller = component.cast::<IEditController>();
        self.single = self.controller.is_some();
        if !self.single {
            let mut cid = [0; 16];
            if unsafe { component.getControllerClassId(&mut cid) } != kResultOk || cid == [0; 16] {
                return Ok(());
            }
            let controller = self.factory.create::<IEditController>(cid)?;
            check(
                unsafe { controller.initialize(self.factory.context()) },
                "controller.initialize",
            )?;
            self.controller = Some(controller);
        }
        let controller = self.controller.as_ref().unwrap();
        let handler = self.handler.as_com_ref::<IComponentHandler>().unwrap();
        check(
            unsafe { controller.setComponentHandler(handler.as_ptr()) },
            "setComponentHandler",
        )?;
        if !self.single {
            self.connections = Connection::pair(component, controller, &self.audio.callbacks)?;
        }
        Ok(())
    }

    fn split(&self) -> Option<&ComPtr<IEditController>> {
        self.controller.as_ref().filter(|_| !self.single)
    }

    pub fn ready(&self) -> CtrlMessage {
        CtrlMessage::Ready {
            class: self.effect.class.clone(),
            latency_samples: self.audio.latency(),
        }
    }

    fn params(&self) -> impl Iterator<Item = ParameterInfo> + '_ {
        self.controller.iter().flat_map(|c| {
            let count = unsafe { c.getParameterCount() }.min(MAX_PARAMS as i32);
            (0..count).filter_map(|i| {
                let mut p = unsafe { std::mem::zeroed::<ParameterInfo>() };
                (unsafe { c.getParameterInfo(i, &mut p) } == kResultOk).then_some(p)
            })
        })
    }

    fn info(&self, p: ParameterInfo) -> ParamInfo {
        let c = self.controller.as_ref().unwrap();
        let normalize = |v: f64| if v.is_finite() { v.clamp(0., 1.) } else { 0. };
        let value = normalize(unsafe { c.getParamNormalized(p.id) });
        let mut text = [0; 128];
        let display = if unsafe { c.getParamStringByValue(p.id, value, &mut text) } == kResultOk {
            wide(&text)
        } else {
            String::new()
        };
        ParamInfo {
            id: p.id,
            title: wide(&p.title),
            short_title: wide(&p.shortTitle),
            units: wide(&p.units),
            value,
            default_value: normalize(p.defaultNormalizedValue),
            display,
            step_count: p.stepCount,
            automatable: p.flags & kCanAutomate != 0,
            read_only: p.flags & kIsReadOnly != 0,
            is_bypass: p.flags & kIsBypass != 0,
            is_list: p.flags & kIsList != 0,
            hidden: p.flags & kIsHidden != 0,
        }
    }

    fn apply_output(&mut self) {
        self.audio.callbacks.apply_output(
            self.controller.as_ref(),
            &mut self.output,
            &mut self.next_output,
        );
    }

    fn capture(&self, dsp: &mut DspState) -> Result<Chunks> {
        dsp.flush(&self.audio)?;
        Chunks::capture(&self.effect.component, self.split())
    }

    fn snapshot(&self) -> Result<StateSnapshot> {
        Ok(self.audio.paused(|dsp| self.capture(dsp))?.encode())
    }

    fn set_param(&mut self, id: ParamID, value: f64) -> Result<CtrlResult> {
        ensure!(
            value.is_finite() && (0.0..=1.0).contains(&value),
            "value must be finite and in 0..=1"
        );
        let p = self
            .params()
            .find(|p| p.id == id)
            .with_context(|| format!("unknown VST3 param_id {id}"))?;
        ensure!(
            p.flags & kIsReadOnly == 0,
            "VST3 param_id {id} is read-only"
        );
        let audio = self.audio.clone();
        let chunks = audio.paused(|dsp| {
            self.apply_output();
            let controller = self.controller.as_ref().unwrap();
            check(
                unsafe { controller.setParamNormalized(id, value) },
                "setParamNormalized",
            )?;
            audio.callbacks.enqueue(id, value)?;
            // Clear before capture so edits arriving during getState survive.
            audio.callbacks.edits.lock().unwrap().take_dirty();
            self.capture(dsp)
                .inspect_err(|_| audio.callbacks.edits.lock().unwrap().mark())
        })?;
        let snapshot = chunks.encode();
        self.last_emitted_state = snapshot.clone();
        self.apply_output();
        Ok(CtrlResult::ParamSet {
            param: self.info(p),
            snapshot,
        })
    }

    fn restore(&mut self, snapshot: StateSnapshot) -> Result<()> {
        let chunks = Chunks::decode(&snapshot)?;
        self.audio.paused(|_| {
            self.audio.callbacks.clear_values();
            chunks.restore(&self.effect.component, self.split(), false)
        })?;
        self.last_emitted_state = snapshot;
        self.audio.callbacks.edits.lock().unwrap().take_dirty();
        Ok(())
    }

    fn emit_state(&mut self, ctrl: &mut Channel, force: bool) -> Result<()> {
        if !self.audio.callbacks.edits.lock().unwrap().take_dirty() && !force {
            return Ok(());
        }
        let snapshot = self.snapshot()?;
        if snapshot != self.last_emitted_state {
            send_event(ctrl, CtrlEvent::StateChanged(snapshot.clone()))?;
            self.last_emitted_state = snapshot;
        }
        Ok(())
    }

    fn close_editor(&mut self, ctrl: &mut Channel) -> Result<()> {
        let Some(editor) = self.editor.take() else {
            return Ok(());
        };
        drop(editor);
        // The editor is closed even if the plugin cannot serialize its state.
        let _ = self.emit_state(ctrl, true);
        send_event(ctrl, CtrlEvent::EditorClosed)
    }

    // Stop processing before changing an active bus. If activation is rejected,
    // restart the previous configuration and report the error to the caller.
    fn restart(
        &mut self,
        ctrl: &mut Channel,
        sidechain: Option<bool>,
        io_changed: bool,
    ) -> Result<()> {
        let audio = self.audio.clone();
        let (latency_changed, change) = audio.paused(|dsp| {
            if let Some(enabled) = sidechain
                && (dsp.layout.aux.is_none() || enabled == dsp.sidechain)
            {
                return Ok((false, Ok(())));
            }
            if dsp.running {
                audio.processing(false)?;
                dsp.running = false;
            }
            if self.active {
                let deactivate = check(
                    unsafe { self.effect.component.setActive(0) },
                    "setActive(false)",
                );
                if let Err(err) = deactivate {
                    dsp.running = audio.processing(true).is_ok();
                    return Err(err);
                }
                self.active = false;
            }
            let mut change = Ok(());
            if let (Some(enabled), Some(i)) = (sidechain, dsp.layout.aux) {
                change = check(
                    unsafe {
                        self.effect
                            .component
                            .activateBus(AUDIO, INPUT, i as i32, enabled.into())
                    },
                    "activateBus(sidechain)",
                );
                if change.is_ok() {
                    dsp.sidechain = enabled;
                }
            }
            if io_changed {
                let layout = Layout::read(&self.effect.component)?;
                layout.validate()?;
                if layout != dsp.layout {
                    layout.activate(&self.effect.component, dsp.sidechain)?;
                    self.setup()?;
                    dsp.reconfigure(layout);
                }
            }
            check(
                unsafe { self.effect.component.setActive(1) },
                "setActive(true)",
            )?;
            self.active = true;
            audio.processing(true)?;
            dsp.running = true;
            Ok((audio.update_latency(), change))
        })?;
        if latency_changed {
            send_event(
                ctrl,
                CtrlEvent::LatencyChanged {
                    latency_samples: audio.latency(),
                },
            )?;
        }
        change
    }

    pub fn command(
        &mut self,
        cmd: CtrlCommand,
        ctrl: &mut Channel,
        pump: &mut Pump,
    ) -> Result<CtrlResult> {
        match cmd {
            CtrlCommand::GetParams => {
                self.apply_output();
                Ok(CtrlResult::Params {
                    editor_open: self.editor.is_some(),
                    latency_samples: self.audio.latency(),
                    params: self.params().map(|p| self.info(p)).collect(),
                })
            }
            CtrlCommand::SetParam { param_id, value } => self.set_param(param_id, value),
            CtrlCommand::GetState => Ok(CtrlResult::State(self.snapshot()?)),
            CtrlCommand::SetState(snapshot) => {
                self.restore(snapshot)?;
                Ok(CtrlResult::Ok)
            }
            CtrlCommand::SetSidechain { enabled } => {
                self.restart(ctrl, Some(enabled), false)?;
                Ok(CtrlResult::Ok)
            }
            CtrlCommand::OpenEditor { title } => {
                if let Some(editor) = &self.editor {
                    editor.focus()?;
                } else {
                    let title = title
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&self.title);
                    self.editor = Some(Editor::open(pump, self.controller.as_ref(), title)?);
                }
                let (w, h) = self.editor.as_ref().unwrap().size();
                Ok(CtrlResult::Editor {
                    open: true,
                    width: Some(w),
                    height: Some(h),
                })
            }
            CtrlCommand::CloseEditor => {
                self.close_editor(ctrl)?;
                Ok(CtrlResult::Editor {
                    open: false,
                    width: None,
                    height: None,
                })
            }
            CtrlCommand::Shutdown => {
                let _ = self.close_editor(ctrl);
                let _ = self.emit_state(ctrl, false);
                Ok(CtrlResult::Ok)
            }
        }
    }

    pub fn tick(&mut self, ctrl: &mut Channel) -> Result<Duration> {
        let callbacks = self.audio.callbacks.clone();
        callbacks.deliver();
        let flags = callbacks.restart.swap(0, Ordering::AcqRel);
        if flags & (kLatencyChanged | kIoChanged | kReloadComponent) != 0 {
            self.restart(ctrl, None, flags & (kIoChanged | kReloadComponent) != 0)?;
        }
        if flags & (kReloadComponent | kParamValuesChanged | kParamTitlesChanged) != 0 {
            // GetParams always re-reads titles and flags, never caches metadata.
            let mut edits = callbacks.edits.lock().unwrap();
            if flags & kReloadComponent != 0
                || (self.split().is_some() && !edits.editing() && flags & kParamValuesChanged != 0)
            {
                edits.mark();
            }
        }
        if self.next_output <= Instant::now() {
            self.apply_output();
        }
        if self.editor.as_ref().is_some_and(Editor::close_requested) {
            let _ = self.close_editor(ctrl);
        }
        let deadline = callbacks.edits.lock().unwrap().deadline();
        if deadline.is_some_and(|d| d <= Instant::now()) {
            // A plugin with unsavable state can still process audio. Explicit
            // GetState and SetParam report the actual stream error to the caller.
            let _ = self.emit_state(ctrl, false);
        }
        let mut wait = Duration::from_millis(250);
        let dirty = callbacks.edits.lock().unwrap().deadline();
        for deadline in [dirty, callbacks.output_deadline(self.next_output)]
            .into_iter()
            .flatten()
        {
            wait = wait.min(deadline.saturating_duration_since(Instant::now()));
        }
        Ok(wait)
    }
}

fn send_event(ctrl: &mut Channel, event: CtrlEvent) -> Result<()> {
    write_json_frame(ctrl, &CtrlMessage::Event(event))?;
    Ok(())
}

impl Drop for Host {
    fn drop(&mut self) {
        // The audio worker is joined before Host is released.
        self.editor.take();
        let _ = self.audio.paused(|dsp| {
            if dsp.running {
                let _ = self.audio.processing(false);
            }
            if self.active {
                unsafe {
                    self.effect.component.setActive(0);
                }
            }
            Ok(())
        });
        self.connections.take();
        if let Some(controller) = self.controller.take() {
            unsafe {
                controller.setComponentHandler(null_mut());
                if !self.single {
                    controller.terminate();
                }
            }
        }
        // Effect terminates the component, then releases processor/component;
        // Factory clears the host context before releasing its interfaces.
    }
}
