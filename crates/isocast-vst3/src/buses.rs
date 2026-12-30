//! Bus indices are the plugin's indices, including inactive and non-main buses.
use anyhow::{Context, Result, ensure};
use isocast_vst3_protocol::ProbedClass;
use vst3::ComPtr;
use vst3::Steinberg::{
    Vst::{
        SpeakerArr::{kMono, kStereo},
        *,
    },
    *,
};

use crate::check;

#[allow(clippy::unnecessary_cast)]
mod enums {
    use vst3::Steinberg::Vst::*;
    pub const AUDIO: i32 = MediaTypes_::kAudio as i32;
    pub const EVENT: i32 = MediaTypes_::kEvent as i32;
    pub const INPUT: i32 = BusDirections_::kInput as i32;
    pub const OUTPUT: i32 = BusDirections_::kOutput as i32;
    pub const MAIN: i32 = BusTypes_::kMain as i32;
    pub const AUX: i32 = BusTypes_::kAux as i32;
    pub const SAMPLE32: i32 = SymbolicSampleSizes_::kSample32 as i32;
    pub const REALTIME: i32 = ProcessModes_::kRealtime as i32;
}
pub use enums::*;

#[derive(Clone, PartialEq)]
pub struct Layout {
    pub inputs: Vec<usize>,
    pub outputs: Vec<usize>,
    pub main_in: usize,
    pub main_out: usize,
    pub aux: Option<usize>,
}

fn bus_count(c: &ComPtr<IComponent>, media: i32, direction: i32) -> Result<i32> {
    let count = unsafe { c.getBusCount(media, direction) };
    ensure!((0..=64).contains(&count), "invalid VST3 bus count {count}");
    Ok(count)
}

fn inspect(c: &ComPtr<IComponent>, direction: i32) -> Result<Vec<BusInfo>> {
    (0..bus_count(c, AUDIO, direction)?)
        .map(|i| {
            let mut bus = unsafe { std::mem::zeroed::<BusInfo>() };
            check(
                unsafe { c.getBusInfo(AUDIO, direction, i, &mut bus) },
                "getBusInfo",
            )?;
            ensure!(
                (0..=64).contains(&bus.channelCount),
                "invalid VST3 channel count {}",
                bus.channelCount
            );
            Ok(bus)
        })
        .collect()
}

fn arrangements(
    p: &ComPtr<IAudioProcessor>,
    direction: i32,
    channels: &[usize],
) -> Vec<SpeakerArrangement> {
    channels
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let mut arr = 0;
            if unsafe { p.getBusArrangement(direction, i as i32, &mut arr) } == kResultOk {
                arr
            } else {
                match n {
                    1 => kMono,
                    2 => kStereo,
                    _ => 0,
                }
            }
        })
        .collect()
}

impl Layout {
    pub fn read(c: &ComPtr<IComponent>) -> Result<Self> {
        let inputs = inspect(c, INPUT)?;
        let outputs = inspect(c, OUTPUT)?;
        let main = |b: &BusInfo| b.busType == MAIN && b.channelCount > 0;
        let main_in = inputs
            .iter()
            .position(main)
            .context("no main VST3 audio input")?;
        let main_out = outputs
            .iter()
            .position(main)
            .context("no main VST3 audio output")?;
        let aux = inputs
            .iter()
            .position(|b| b.busType == AUX && b.channelCount > 0);
        let channels = |b: &BusInfo| b.channelCount as usize;
        Ok(Self {
            inputs: inputs.iter().map(channels).collect(),
            outputs: outputs.iter().map(channels).collect(),
            main_in,
            main_out,
            aux,
        })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.inputs[self.main_in] <= 2 && self.outputs[self.main_out] <= 2,
            "the VST3 main input and output must each be mono or stereo"
        );
        Ok(())
    }

    pub fn negotiate(c: &ComPtr<IComponent>, p: &ComPtr<IAudioProcessor>) -> Result<Self> {
        let initial = Self::read(c)?;
        let ins = arrangements(p, INPUT, &initial.inputs);
        let outs = arrangements(p, OUTPUT, &initial.outputs);
        let aux = initial.aux.map_or(0, |i| ins[i]);
        let try_layout = |input, output, sidechain| {
            let mut a = ins.clone();
            let mut b = outs.clone();
            a[initial.main_in] = input;
            b[initial.main_out] = output;
            if let Some(i) = initial.aux {
                a[i] = sidechain;
            }
            unsafe {
                p.setBusArrangements(
                    a.as_mut_ptr(),
                    a.len() as i32,
                    b.as_mut_ptr(),
                    b.len() as i32,
                ) == kResultOk
            }
        };
        // A rejected request may still select a different arrangement. Always
        // use the component's final channel counts, even if all attempts fail.
        let _ = try_layout(kStereo, kStereo, kStereo)
            || (initial.aux.is_some()
                && try_layout(
                    kStereo,
                    kStereo,
                    if aux == kStereo || aux == 0 {
                        kMono
                    } else {
                        aux
                    },
                ))
            || try_layout(kMono, kStereo, aux)
            || try_layout(kMono, kMono, aux);
        let layout = Self::read(c)?;
        layout.validate()?;
        Ok(layout)
    }

    pub fn describe(&self, class: &mut ProbedClass) {
        class.main_inputs = self.inputs[self.main_in] as u32;
        class.main_outputs = self.outputs[self.main_out] as u32;
        class.sidechain_inputs = self.aux.map_or(0, |i| self.inputs[i] as u32);
        class.has_sidechain = self.aux.is_some();
    }

    pub fn activate(&self, c: &ComPtr<IComponent>, sidechain: bool) -> Result<()> {
        for (direction, count, main) in [
            (INPUT, self.inputs.len(), self.main_in),
            (OUTPUT, self.outputs.len(), self.main_out),
        ] {
            for i in 0..count {
                let active = i == main || (direction == INPUT && sidechain && Some(i) == self.aux);
                let result = unsafe { c.activateBus(AUDIO, direction, i as i32, active.into()) };
                if active {
                    check(result, "activateBus")?;
                }
            }
            for i in 0..bus_count(c, EVENT, direction)? {
                unsafe {
                    c.activateBus(EVENT, direction, i, 0);
                }
            }
        }
        Ok(())
    }
}
