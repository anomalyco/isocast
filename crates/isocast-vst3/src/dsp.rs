//! The audio thread never waits for control-plane work. Both paths share the
//! same processing buffers, including when flushing changes with zero samples.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use isocast_vst3_protocol::{
    FRAMES, MAX_PLUGIN_LATENCY, SAMPLE_RATE, STEREO_SAMPLES, Samples, read_audio_request,
    transport::Channel, write_audio_reply,
};
use vst3::Steinberg::{Vst::*, *};
use vst3::{ComPtr, ComWrapper};

use crate::buses::{Layout, REALTIME, SAMPLE32};
use crate::callbacks::Callbacks;
use crate::check;
use crate::params::{EmptyEventList, ParamChanges};

struct Bus {
    samples: Vec<[f32; FRAMES]>,
    channels: Vec<*mut f32>,
}

// SAFETY: the pointers refer only to this bus's fixed heap allocation. Each
// process call rebuilds them under the DSP mutex; the plugin may borrow the
// buffers only during that call.
unsafe impl Send for Bus {}

struct Buses {
    storage: Vec<Bus>,
    buffers: Vec<AudioBusBuffers>,
}

impl Buses {
    fn new(counts: &[usize]) -> Self {
        let storage = counts
            .iter()
            .map(|&n| Bus {
                samples: vec![[0.; FRAMES]; n],
                channels: vec![std::ptr::null_mut(); n.max(1)],
            })
            .collect();
        Self {
            storage,
            buffers: Vec::with_capacity(counts.len()),
        }
    }

    fn clear(&mut self) {
        self.buffers.clear();
        for bus in &mut self.storage {
            let count = bus.samples.len();
            for (channel, ptr) in bus.samples.iter_mut().zip(&mut bus.channels) {
                channel.fill(0.);
                *ptr = channel.as_mut_ptr();
            }
            self.buffers.push(AudioBusBuffers {
                numChannels: count as i32,
                silenceFlags: 1u64.checked_shl(count as u32).unwrap_or(0).wrapping_sub(1),
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: bus.channels.as_mut_ptr(),
                },
            });
        }
    }

    fn input(&mut self, index: usize, src: &Samples) {
        let channels = &mut self.storage[index].samples;
        let mut audible = false;
        for (i, &[l, r]) in src.as_chunks::<2>().0.iter().enumerate() {
            if channels.len() == 1 {
                let mono = 0.5 * (l + r);
                channels[0][i] = mono;
                audible |= mono != 0.;
            } else {
                channels[0][i] = l;
                channels[1][i] = r;
                audible |= l != 0. || r != 0.;
            }
        }
        if audible {
            self.buffers[index].silenceFlags = 0;
        }
    }

    fn output(&self, index: usize, dst: &mut Samples) {
        let channels = &self.storage[index].samples;
        let left = &channels[0];
        let right = channels.get(1).unwrap_or(left);
        for (i, pair) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *pair = [left[i], right[i]];
        }
    }
}

pub struct DspState {
    inputs: Buses,
    outputs: Buses,
    changes_in: ComWrapper<ParamChanges>,
    changes_out: ComWrapper<ParamChanges>,
    events: ComWrapper<EmptyEventList>,
    position: i64,
    pub layout: Layout,
    pub sidechain: bool,
    pub running: bool,
}

impl DspState {
    pub fn new(layout: Layout, sidechain: bool) -> Self {
        Self {
            inputs: Buses::new(&layout.inputs),
            outputs: Buses::new(&layout.outputs),
            changes_in: ComWrapper::new(ParamChanges::default()),
            changes_out: ComWrapper::new(ParamChanges::default()),
            events: ComWrapper::new(EmptyEventList),
            position: 0,
            layout,
            sidechain,
            running: false,
        }
    }

    pub fn reconfigure(&mut self, layout: Layout) {
        self.inputs = Buses::new(&layout.inputs);
        self.outputs = Buses::new(&layout.outputs);
        self.layout = layout;
    }

    #[allow(clippy::unnecessary_cast)]
    fn context(&self) -> ProcessContext {
        use ProcessContext_::StatesAndFlags_::*;
        ProcessContext {
            state: (kPlaying | kContTimeValid | kTempoValid | kTimeSigValid) as u32,
            sampleRate: SAMPLE_RATE as f64,
            projectTimeSamples: self.position,
            continousTimeSamples: self.position,
            tempo: 120.,
            timeSigNumerator: 4,
            timeSigDenominator: 4,
            ..unsafe { std::mem::zeroed() }
        }
    }

    fn process(
        &mut self,
        audio: &Audio,
        main: Option<&mut Samples>,
        sidechain: Option<&Samples>,
    ) -> Result<()> {
        ensure!(self.running, "VST3 processor is inactive");
        {
            let mut pending = audio.callbacks.pending.lock().unwrap();
            if main.is_none() && pending.is_empty() {
                return Ok(());
            }
            self.changes_in.set_input(&mut pending);
        }
        self.changes_out.clear();
        self.inputs.clear();
        self.outputs.clear();
        // Only the processor can determine whether its active output is silent.
        self.outputs.buffers[self.layout.main_out].silenceFlags = 0;
        if let Some(block) = main.as_deref() {
            self.inputs.input(self.layout.main_in, block);
        }
        if self.sidechain
            && let (Some(i), Some(block)) = (self.layout.aux, sidechain)
        {
            self.inputs.input(i, block);
        }
        let mut context = self.context();
        let events = self.events.as_com_ref::<IEventList>().unwrap().as_ptr();
        let samples = if main.is_some() { FRAMES as i32 } else { 0 };
        let mut data = ProcessData {
            processMode: REALTIME,
            symbolicSampleSize: SAMPLE32,
            numSamples: samples,
            numInputs: self.inputs.buffers.len() as i32,
            numOutputs: self.outputs.buffers.len() as i32,
            inputs: self.inputs.buffers.as_mut_ptr(),
            outputs: self.outputs.buffers.as_mut_ptr(),
            inputParameterChanges: self
                .changes_in
                .as_com_ref::<IParameterChanges>()
                .unwrap()
                .as_ptr(),
            outputParameterChanges: self
                .changes_out
                .as_com_ref::<IParameterChanges>()
                .unwrap()
                .as_ptr(),
            inputEvents: events,
            outputEvents: events,
            processContext: &mut context,
        };
        let result = unsafe { audio.processor.process(&mut data) };
        self.position += i64::from(samples);
        check(result, "process")?;
        audio.callbacks.collect(&self.changes_out);
        if let Some(block) = main {
            self.outputs.output(self.layout.main_out, block);
        }
        Ok(())
    }

    pub fn flush(&mut self, audio: &Audio) -> Result<()> {
        self.process(audio, None, None)
    }
}

pub struct Audio {
    pub processor: ComPtr<IAudioProcessor>,
    pub callbacks: Arc<Callbacks>,
    latency: AtomicU32,
    pause_requested: AtomicBool,
    dsp_lock: Mutex<DspState>,
}

impl Audio {
    pub fn new(
        processor: ComPtr<IAudioProcessor>,
        callbacks: Arc<Callbacks>,
        state: DspState,
    ) -> Arc<Self> {
        Arc::new(Self {
            processor,
            callbacks,
            latency: AtomicU32::new(0),
            pause_requested: AtomicBool::new(false),
            dsp_lock: Mutex::new(state),
        })
    }

    pub fn latency(&self) -> u32 {
        self.latency.load(Ordering::Acquire)
    }

    pub fn update_latency(&self) -> bool {
        let value = unsafe { self.processor.getLatencySamples() }.min(MAX_PLUGIN_LATENCY);
        self.latency.swap(value, Ordering::AcqRel) != value
    }

    pub fn processing(&self, enabled: bool) -> Result<()> {
        let result = unsafe { self.processor.setProcessing(enabled.into()) };
        if result != kNotImplemented {
            check(result, "setProcessing")?;
        }
        Ok(())
    }

    pub fn paused<T>(&self, f: impl FnOnce(&mut DspState) -> Result<T>) -> Result<T> {
        struct Resume<'a>(&'a AtomicBool);
        impl Drop for Resume<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.pause_requested.store(true, Ordering::Release);
        let _resume = Resume(&self.pause_requested);
        let mut state = self.dsp_lock.lock().unwrap();
        f(&mut state)
    }

    pub fn run(&self, mut channel: Channel) {
        let mut main = [0.; STEREO_SAMPLES];
        let mut side = [0.; STEREO_SAMPLES];
        let mut reset = false;
        while let Ok(meta) = read_audio_request(&mut channel, &mut main, &mut side) {
            reset |= meta.reset;
            let mut bypass = true;
            if !self.pause_requested.load(Ordering::Acquire)
                && let Ok(mut state) = self.dsp_lock.try_lock()
                && state.running
                && (!reset || (self.processing(false).is_ok() && self.processing(true).is_ok()))
            {
                reset = false;
                bypass = state
                    .process(self, Some(&mut main), meta.has_sidechain.then_some(&side))
                    .is_err();
            }
            if write_audio_reply(&mut channel, meta.number, self.latency(), bypass, &main).is_err()
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buses_keep_inactive_storage_and_support_mono_and_wide_aux() {
        let mut buses = Buses::new(&[1, 4, 64, 0]);
        buses.clear();
        assert_eq!(buses.buffers[2].silenceFlags, u64::MAX);
        for b in &buses.buffers {
            assert!(!unsafe { b.__field0.channelBuffers32 }.is_null());
        }
        let mut block = [0.; STEREO_SAMPLES];
        block[..2].copy_from_slice(&[1., 0.5]);
        buses.input(0, &block);
        buses.input(1, &block);
        assert_eq!(buses.buffers[1].silenceFlags, 0);
        assert_eq!(buses.storage[1].samples[2][0], 0.);
        buses.output(0, &mut block);
        assert_eq!(&block[..2], &[0.75, 0.75]);
        buses.clear();
        assert_eq!(buses.buffers[1].silenceFlags, 15);
        assert_eq!(buses.storage[1].samples[0][0], 0.);
    }
}
