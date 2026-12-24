//! Audio output devices: listing them, and playing monitored audio on one
//! through a Core Audio output unit. "default" uses the system's default
//! output unit, which follows the system output when it changes; a named
//! device gets the HAL output unit pointed at it. The unit converts the
//! engine's 48 kHz stereo floats to whatever the device runs at.

use std::ffi::c_void;
use std::mem::{MaybeUninit, offset_of, size_of, size_of_val};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::slice;

use anyhow::{Result, anyhow, bail};
use isocast_engine::{AudioRender, SAMPLE_RATE};
use isocast_protocol::devices::AudioOutput;
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext,
    AudioComponentInstanceDispose, AudioComponentInstanceNew, AudioOutputUnitStart,
    AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRenderActionFlags,
    AudioUnitSetProperty, AudioUnitUninitialize, kAudioOutputUnitProperty_CurrentDevice,
    kAudioUnitManufacturer_Apple, kAudioUnitProperty_MaximumFramesPerSlice,
    kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Global,
    kAudioUnitScope_Input, kAudioUnitSubType_DefaultOutput, kAudioUnitSubType_HALOutput,
    kAudioUnitType_Output,
};
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwareBadPropertySizeError, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyElementName, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFRetained, CFString};

/// The output devices, the system's default output first.
pub fn audio_outputs() -> Result<Vec<AudioOutput>> {
    let default = default_output();
    let mut outputs: Vec<AudioOutput> = output_devices()?
        .into_iter()
        .map(|(device, channels)| AudioOutput {
            id: string_property(device, kAudioDevicePropertyDeviceUID).unwrap_or_default(),
            name: device_name(device),
            default: Some(device) == default,
            sample_rate: property::<f64>(
                device,
                kAudioDevicePropertyNominalSampleRate,
                kAudioObjectPropertyScopeGlobal,
            )
            .unwrap_or(0.0),
            channels,
        })
        .collect();
    outputs.sort_by_key(|output| !output.default);
    Ok(outputs)
}

/// Every device with output channels, and how many it has.
fn output_devices() -> Result<Vec<(AudioObjectID, u32)>> {
    let (words, len) = property_bytes(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )
    .map_err(|status| anyhow!("Core Audio did not list the audio devices (error {status})"))?;
    let devices = aligned_bytes(&words, len).as_chunks::<4>().0.iter();
    Ok(devices
        .map(|id| AudioObjectID::from_ne_bytes(*id))
        .map(|device| (device, output_channels(device)))
        .filter(|(_, channels)| *channels > 0)
        .collect())
}

/// The output channels of `device` (0 for an input-only device).
fn output_channels(device: AudioObjectID) -> u32 {
    scope_channels(device, kAudioObjectPropertyScopeOutput)
}

/// The channels of `device` in `scope` (input or output).
fn scope_channels(device: AudioObjectID, scope: u32) -> u32 {
    let Ok((words, len)) = property_bytes(device, kAudioDevicePropertyStreamConfiguration, scope)
    else {
        return 0;
    };
    // SAFETY: `words` is 8-byte aligned and initialized for at least `len`
    // bytes; `audio_buffers` reads via raw pointers and clamps to `len`.
    let buffers = unsafe { audio_buffers(words.as_ptr().cast::<AudioBufferList>(), Some(len)) };
    buffers.iter().map(|buffer| buffer.mNumberChannels).sum()
}

/// The Core Audio device with UID `uid` (an AVCaptureDevice's uniqueID).
pub(crate) fn device_with_uid(uid: &str) -> Option<AudioObjectID> {
    let (words, len) = property_bytes(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )
    .ok()?;
    aligned_bytes(&words, len)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|id| AudioObjectID::from_ne_bytes(*id))
        .find(|device| {
            string_property(*device, kAudioDevicePropertyDeviceUID).as_deref() == Some(uid)
        })
}

/// The input channels `device` has in its current (active) format.
pub(crate) fn input_channels(device: AudioObjectID) -> u32 {
    scope_channels(device, kAudioObjectPropertyScopeInput)
}

/// The names the device with Core Audio UID `uid` gives its input
/// channels, one per channel from channel 1 ("" where it names none), or
/// none when it names none (most single microphones).
pub(crate) fn input_channel_names(uid: &str) -> Vec<String> {
    let Some(device) = device_with_uid(uid) else {
        return Vec::new();
    };
    let channels = input_channels(device);
    let names: Vec<String> = (1..=channels)
        .map(|channel| {
            let address = AudioObjectPropertyAddress {
                mSelector: kAudioObjectPropertyElementName,
                mScope: kAudioObjectPropertyScopeInput,
                mElement: channel,
            };
            element_string(device, &address).unwrap_or_default()
        })
        .collect();
    if names.iter().all(|name| name.trim().is_empty()) {
        return Vec::new();
    }
    names
        .into_iter()
        .map(|name| name.trim().to_string())
        .collect()
}

/// A string property at `address` (a retained CFString), if it has one.
fn element_string(object: AudioObjectID, address: &AudioObjectPropertyAddress) -> Option<String> {
    let mut value: *const CFString = ptr::null();
    let mut size = size_of::<*const CFString>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    if status != 0 || size as usize != size_of::<*const CFString>() {
        return None;
    }
    let string = unsafe { CFRetained::from_raw(NonNull::new(value.cast_mut())?) };
    Some(string.to_string())
}

pub(crate) fn default_output() -> Option<AudioObjectID> {
    property::<AudioObjectID>(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|device| *device != 0)
}

pub(crate) fn device_name(device: AudioObjectID) -> String {
    string_property(device, kAudioObjectPropertyName).unwrap_or_else(|| format!("Device {device}"))
}

/// Find an output device by id, name, name ignoring case, or the shortest
/// name containing `query`, as microphones and cameras are matched.
fn find_output(query: &str) -> Result<(AudioObjectID, String)> {
    let named: Vec<(AudioObjectID, String, String)> = output_devices()?
        .into_iter()
        .map(|(device, _)| {
            let id = string_property(device, kAudioDevicePropertyDeviceUID).unwrap_or_default();
            (device, id, device_name(device))
        })
        .collect();
    let lower = query.to_lowercase();
    let found = if query.trim().is_empty() {
        None
    } else {
        named
            .iter()
            .find(|(_, id, name)| id == query || name == query)
            .or_else(|| {
                named
                    .iter()
                    .find(|(_, _, name)| name.to_lowercase() == lower)
            })
            .or_else(|| {
                named
                    .iter()
                    .filter(|(_, _, name)| name.to_lowercase().contains(&lower))
                    .min_by_key(|(_, _, name)| name.len())
            })
    };
    match found {
        Some((device, _, name)) => Ok((*device, name.clone())),
        None => {
            let valid: Vec<String> = named
                .iter()
                .map(|(_, id, name)| format!("{name:?} (id {id})"))
                .collect();
            bail!(
                "no audio output matches {query:?}; valid: \"default\", {}",
                valid.join(", ")
            )
        }
    }
}

pub(crate) fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// A fixed-size property of a Core Audio object.
pub(crate) fn property<T: Copy>(object: AudioObjectID, selector: u32, scope: u32) -> Option<T> {
    property_result(object, selector, scope).ok()
}

/// A fixed-size property of a Core Audio object, preserving Core Audio's
/// `OSStatus` on failure.
pub(crate) fn property_result<T: Copy>(
    object: AudioObjectID,
    selector: u32,
    scope: u32,
) -> std::result::Result<T, i32> {
    let address = address(selector, scope);
    let mut value = MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(value.as_mut_ptr().cast()).expect("not null"),
        )
    };
    if status != 0 {
        return Err(status);
    }
    if size as usize != size_of::<T>() {
        return Err(kAudioHardwareBadPropertySizeError);
    }
    Ok(unsafe { value.assume_init() })
}

/// A variable-size property, returned as 8-byte-aligned `u64` words and the
/// valid byte count (zero-sized properties return `Ok((Vec::new(), 0))`).
/// Allocates headroom and retries on `!siz` or full-buffer growth so a list
/// expanding between sizing and reading is neither truncated nor silently
/// treated as empty.
pub(crate) fn property_bytes(
    object: AudioObjectID,
    selector: u32,
    scope: u32,
) -> std::result::Result<(Vec<u64>, usize), i32> {
    const ATTEMPTS: usize = 4;
    let address = address(selector, scope);
    let mut prev_bad_size: Option<u32> = None;
    for attempt in 0..ATTEMPTS {
        let mut reported = 0u32;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object,
                NonNull::from(&address),
                0,
                ptr::null(),
                NonNull::from(&mut reported),
            )
        };
        if status != 0 {
            return Err(status);
        }
        if reported == 0 {
            return Ok((Vec::new(), 0));
        }
        // Multiple of 16 bytes covers whole AudioObjectIDs (4 B) and
        // AudioBuffers (16 B). If a property repeatedly returned `!siz` with
        // an unchanged reported size, try the exact size on the last attempt
        // in case a driver rejects oversized buffers.
        let exact = attempt + 1 == ATTEMPTS && prev_bad_size == Some(reported);
        let headroom = if exact {
            0
        } else {
            (64u32 << attempt).max((reported / 4) & !15)
        };
        let capacity = reported.saturating_add(headroom);
        // u64s keep the returned buffer 8-byte aligned without copying into a
        // 1-byte-aligned Vec<u8>.
        let mut words = vec![0u64; (capacity as usize).div_ceil(size_of::<u64>())];
        let mut io_size = capacity;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&address),
                0,
                ptr::null(),
                NonNull::from(&mut io_size),
                NonNull::new(words.as_mut_ptr().cast()).expect("not null"),
            )
        };
        if status == kAudioHardwareBadPropertySizeError {
            prev_bad_size = Some(reported);
            continue;
        }
        if status != 0 {
            return Err(status);
        }
        prev_bad_size = None;
        if !exact && io_size >= capacity {
            continue;
        }
        return Ok((words, (io_size as usize).min(capacity as usize)));
    }
    Err(kAudioHardwareBadPropertySizeError)
}

/// The first `len` bytes of an 8-byte-aligned buffer from [`property_bytes`].
pub(crate) fn aligned_bytes(words: &[u64], len: usize) -> &[u8] {
    let len = len.min(size_of_val(words));
    // SAFETY: `words` is initialized for `size_of_val(words)` bytes and `u8`
    // has alignment 1.
    unsafe { slice::from_raw_parts(words.as_ptr().cast::<u8>(), len) }
}

/// Borrow the `AudioBuffer` entries of a variable-length `AudioBufferList`
/// through raw pointers without forming `&AudioBufferList`, whose
/// `mBuffers: [AudioBuffer; 1]` field would restrict provenance to one entry.
///
/// # Safety
/// `list` must be non-null and aligned for `AudioBufferList`. When `max_bytes`
/// is `Some(len)`, at least `len` initialized bytes starting at `list` must be
/// readable for `'a` (entries beyond `len` are clamped away). When `max_bytes`
/// is `None`, the header and all `mNumberBuffers` entries must be readable for
/// `'a`.
pub(crate) unsafe fn audio_buffers<'a>(
    list: *const AudioBufferList,
    max_bytes: Option<usize>,
) -> &'a [AudioBuffer] {
    const _: () = assert!(align_of::<AudioBufferList>() <= align_of::<u64>());
    let header = offset_of!(AudioBufferList, mBuffers);
    let limit = match max_bytes {
        Some(len) if len < header => return &[],
        Some(len) => (len - header) / size_of::<AudioBuffer>(),
        None => usize::MAX,
    };
    if limit == 0 {
        return &[];
    }
    // SAFETY: `list` is aligned and readable for at least `header` bytes (and
    // `limit >= 1` when bounded), plus the clamped `count` `AudioBuffer`s.
    unsafe {
        let count = (ptr::addr_of!((*list).mNumberBuffers).read() as usize).min(limit);
        if count == 0 {
            return &[];
        }
        let first = list.cast::<u8>().add(header).cast::<AudioBuffer>();
        slice::from_raw_parts(first, count)
    }
}

/// A string property (Core Audio hands over a retained CFString).
pub(crate) fn string_property(object: AudioObjectID, selector: u32) -> Option<String> {
    let string = property::<*const CFString>(object, selector, kAudioObjectPropertyScopeGlobal)?;
    let string = unsafe { CFRetained::from_raw(NonNull::new(string.cast_mut())?) };
    Some(string.to_string())
}

/// Audio playing on an output device. Dropping it stops and closes the
/// unit.
pub struct Playback {
    unit: AudioUnit,
    /// What the unit's callback calls; stored as a raw pointer (not `Box`) so
    /// moving `Playback` or taking `&mut self` in `Drop` never asserts unique
    /// ownership while `render_callback` holds `&mut Renderer`. Freed only
    /// after `AudioComponentInstanceDispose`.
    renderer: *mut Renderer,
    initialized: bool,
    started: bool,
}

// SAFETY: the unit is only started on creation and stopped and disposed
// on drop, which Core Audio allows from any thread. `renderer` is accessed
// solely by `render_callback` until the unit is stopped and disposed.
unsafe impl Send for Playback {}

impl Drop for Playback {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                AudioOutputUnitStop(self.unit);
            }
            if self.initialized {
                AudioUnitUninitialize(self.unit);
            }
            AudioComponentInstanceDispose(self.unit);
            if !self.renderer.is_null() {
                drop(Box::from_raw(self.renderer));
                self.renderer = ptr::null_mut();
            }
        }
    }
}

struct Renderer {
    render: AudioRender,
}

/// Start playing on `device` ("default" for the system output), pulling
/// samples from `render`. Returns the playback and the device's name.
pub fn play_audio(device: &str, render: AudioRender) -> Result<(Playback, String)> {
    let (subtype, target) = match device {
        "default" => (kAudioUnitSubType_DefaultOutput, None),
        query => (kAudioUnitSubType_HALOutput, Some(find_output(query)?)),
    };
    let description = AudioComponentDescription {
        componentType: kAudioUnitType_Output,
        componentSubType: subtype,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    let component = unsafe { AudioComponentFindNext(ptr::null_mut(), NonNull::from(&description)) };
    if component.is_null() {
        bail!("Core Audio has no output unit");
    }
    let mut unit: AudioUnit = ptr::null_mut();
    check(
        unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) },
        "create an output unit",
    )?;
    let mut playback = Playback {
        unit,
        renderer: Box::into_raw(Box::new(Renderer { render })),
        initialized: false,
        started: false,
    };
    let name = match target {
        Some((device, name)) => {
            set_property(
                unit,
                kAudioOutputUnitProperty_CurrentDevice,
                kAudioUnitScope_Global,
                &device,
            )
            .map_err(|err| anyhow!("could not use {name:?}: {err}"))?;
            name
        }
        None => default_output().map_or_else(|| "the system output".into(), device_name),
    };
    let format = AudioStreamBasicDescription {
        mSampleRate: f64::from(SAMPLE_RATE),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 8,
        mFramesPerPacket: 1,
        mBytesPerFrame: 8,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    set_property(
        unit,
        kAudioUnitProperty_StreamFormat,
        kAudioUnitScope_Input,
        &format,
    )?;
    let max_frames: u32 = 4096;
    if let Err(err) = set_property(
        unit,
        kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitScope_Global,
        &max_frames,
    ) {
        isocast_diagnostics::diagnostic!(
            "warn";
            "audio output {name:?}: could not set MaximumFramesPerSlice to {max_frames}: {err:#}"
        );
    }
    let callback = AURenderCallbackStruct {
        inputProc: Some(render_callback),
        inputProcRefCon: playback.renderer.cast(),
    };
    set_property(
        unit,
        kAudioUnitProperty_SetRenderCallback,
        kAudioUnitScope_Input,
        &callback,
    )?;
    check(
        unsafe { AudioUnitInitialize(unit) },
        "initialize the output unit",
    )?;
    playback.initialized = true;
    check(
        unsafe { AudioOutputUnitStart(unit) },
        "start the output unit",
    )?;
    playback.started = true;
    Ok((playback, name))
}

fn set_property<T>(unit: AudioUnit, property: u32, scope: u32, value: &T) -> Result<()> {
    let status = unsafe {
        AudioUnitSetProperty(
            unit,
            property,
            scope,
            0,
            (value as *const T).cast::<c_void>(),
            size_of::<T>() as u32,
        )
    };
    check(status, &format!("set output unit property {property}"))
}

fn check(status: i32, what: &str) -> Result<()> {
    match status {
        0 => Ok(()),
        status => Err(anyhow!("could not {what} (Core Audio error {status})")),
    }
}

/// Interleaved stereo `f32` samples to render for `frames` into a buffer of
/// `byte_size` bytes, clamped to whole stereo frames.
pub(crate) fn render_sample_count(frames: u32, byte_size: u32) -> usize {
    (frames as usize)
        .saturating_mul(2)
        .min(byte_size as usize / size_of::<f32>())
        & !1
}

/// Called by the output unit on its real-time thread for each buffer it
/// needs: interleaved stereo floats, in one buffer.
unsafe extern "C-unwind" fn render_callback(
    refcon: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _time: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    if data.is_null() {
        return 0;
    }
    // SAFETY: the refcon is the playback's `Box::into_raw` renderer, freed only
    // after the unit is stopped and disposed, and only this callback uses it.
    let renderer = unsafe { refcon.cast::<Renderer>().as_mut() };
    // SAFETY: Core Audio supplies a valid `AudioBufferList` for this call;
    // access through raw pointers so provenance is not narrowed if more than
    // one buffer is present.
    let count = unsafe { ptr::addr_of!((*data).mNumberBuffers).read() };
    if count == 0 {
        return 0;
    }
    let buffer = unsafe { &mut *ptr::addr_of_mut!((*data).mBuffers).cast::<AudioBuffer>() };
    if buffer.mData.is_null() {
        return 0;
    }
    let samples = render_sample_count(frames, buffer.mDataByteSize);
    buffer.mDataByteSize = (samples * size_of::<f32>()) as u32;
    if samples == 0 {
        return 0;
    }
    let out = unsafe { slice::from_raw_parts_mut(buffer.mData.cast::<f32>(), samples) };
    // A panic must not unwind into Core Audio; play silence instead.
    if catch_unwind(AssertUnwindSafe(|| (renderer.render)(out))).is_err() {
        out.fill(0.0);
    }
    0
}
