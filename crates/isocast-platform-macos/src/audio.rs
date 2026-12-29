//! Audio capture: microphones through AVFoundation, and what the computer
//! or an app plays through Core Audio process taps (`tap.rs`, macOS 14.2+)
//! or, before 14.2, ScreenCaptureKit.

use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use isocast_engine::{AudioSink, SAMPLE_RATE, SamplesCallback};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate, AVCaptureConnection,
    AVCaptureDevice, AVCaptureDeviceInput, AVCaptureOutput, AVCaptureSession,
};
use objc2_avf_audio::{
    AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
    AVLinearPCMIsNonInterleaved, AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_core_audio::{
    AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectSystemObject,
};
use objc2_core_audio_types::{
    AudioBufferList, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMClock, CMSampleBuffer,
    CMTime, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType,
};

use crate::camera::{host_time, session_clock, watch};
use crate::devices::{find_display, find_microphone, shareable_content};
use crate::tap::{self, Backend, TapCapture, Target};
use crate::writer::catch;

/// Channels recorded from a microphone by default at most: a 1- or
/// 2-input device's own signal, or a larger interface's inputs 1 + 2
/// (unless the source's `channels` picks inputs).
const MAX_CHANNELS: u32 = 2;
/// A muxed iPhone or iPad screen (a `device_screen` camera) lists no audio
/// formats, but delivers stereo 48 kHz PCM when an audio output is attached.
pub(crate) const DEVICE_SCREEN_CHANNELS: u32 = 2;
pub(crate) const DEVICE_SCREEN_SAMPLE_RATE: f64 = 48_000.0;
/// How long starting or stopping a stream may take.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// A running microphone capture. Dropping it stops the session.
pub struct MicrophoneCapture {
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureAudioDataOutput>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    _watch: Option<ChannelWatch>,
    delegate: Retained<AudioDelegate>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: as for cameras; the session may be stopped from any thread.
unsafe impl Send for MicrophoneCapture {}

impl Drop for MicrophoneCapture {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            crate::camera::unwatch(&self.observers);
            unsafe {
                self.output.setSampleBufferDelegate_queue(None, None);
                self.session.stopRunning();
            }
        });
    }
}

/// Start capturing the microphone `query` names ("default" for the system
/// default input): the input channels `channels` picks (from 1), or by
/// default its inputs 1 + 2. Returns the capture and the channels delivered.
pub fn capture_microphone(
    query: &str,
    channels: Option<&[u32]>,
    sink: AudioSink,
) -> Result<(MicrophoneCapture, u32)> {
    autoreleasepool(|_| capture_microphone_inner(query, channels, sink))
}

/// An iPhone or iPad's sound comes from the same muxed device as its picture,
/// which macOS only opens with Camera access.
pub(crate) fn check_screen_permission(device: &AVCaptureDevice) -> Result<()> {
    if crate::devices::is_device_screen(device)
        && let Ok(perms) = crate::devices::permissions()
        && !matches!(
            perms.camera,
            isocast_protocol::devices::Permission::Granted
                | isocast_protocol::devices::Permission::Unknown
        )
    {
        bail!(
            "camera permission is {} (an iPhone or iPad's sound is captured with its camera \
             access: run `isocast permissions --request camera` or allow Camera access in \
             System Settings → Privacy & Security → Camera)",
            perms.camera.label()
        );
    }
    Ok(())
}

fn capture_microphone_inner(
    query: &str,
    channels: Option<&[u32]>,
    sink: AudioSink,
) -> Result<(MicrophoneCapture, u32)> {
    // Match `capture_camera`: refuse to report a microphone as running while
    // macOS has not granted access (use `devices::permissions`, not
    // `live_report`, which spawns a child process).
    if let Ok(perms) = crate::devices::permissions()
        && !matches!(
            perms.microphone,
            isocast_protocol::devices::Permission::Granted
                | isocast_protocol::devices::Permission::Unknown
        )
    {
        bail!(
            "microphone permission is {} (run `isocast permissions --request microphone` or allow \
             Microphone access in System Settings → Privacy & Security → Microphone)",
            perms.microphone.label()
        );
    }
    let device = find_microphone(query)?;
    let device_screen = crate::devices::is_device_screen(&device);
    check_screen_permission(&device)?;
    let device_id = unsafe { device.uniqueID() }.to_string();
    let name = unsafe { device.localizedName() }.to_string();
    let format = microphone_format(&device, channels)?;
    let channels = format.channels();

    let input =
        unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }.map_err(|err| {
            let permission = if device_screen {
                "camera and microphone permission: System Settings → Privacy & Security → Camera \
                 and Microphone"
            } else {
                "microphone permission: System Settings → Privacy & Security → Microphone"
            };
            anyhow!(
                "could not open {name:?}: {} ({permission})",
                err.localizedDescription()
            )
        })?;
    let session = unsafe { AVCaptureSession::new() };
    let output = unsafe { AVCaptureAudioDataOutput::new() };
    let delegate = AudioDelegate::new(
        sink,
        format.request,
        format.pick,
        format.default,
        &name,
        false,
    );
    let queue = crate::interactive_queue("isocast.microphone-capture");
    // Ask AVFoundation for the engine's format, resampled if needed.
    let settings = pcm_settings(format.request);
    catch(|| unsafe { output.setAudioSettings(Some(&settings)) })?;
    unsafe {
        output.setSampleBufferDelegate_queue(
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        );
    }
    let mut began = false;
    let mut committed = false;
    let added = catch(|| unsafe {
        session.beginConfiguration();
        began = true;
        let added = session.canAddInput(&input) && session.canAddOutput(&output);
        if added {
            session.addInput(&input);
            session.addOutput(&output);
        }
        session.commitConfiguration();
        committed = true;
        added
    });
    if began && !committed {
        let _ = catch(|| unsafe { session.commitConfiguration() });
    }
    added?
        .then_some(())
        .with_context(|| format!("{name:?} can't be added to a capture session"))?;

    let stopped = delegate.ivars().stopped.clone();
    let observers = watch(&session, &device, move |reason| stopped(reason));
    let channel_watch = format
        .core_audio
        .zip(delegate.ivars().check.as_ref())
        .map(|(device, check)| ChannelWatch::new(device, check));
    // Own the session and observers right away so a failed start runs `unwatch`,
    // clears the delegate, and stops the session via `Drop`.
    let capture = MicrophoneCapture {
        device_id,
        device_name: name.clone(),
        session,
        output,
        observers,
        _watch: channel_watch,
        delegate,
        _queue: queue,
    };
    catch(|| unsafe { capture.session.startRunning() })?;
    if !unsafe { capture.session.isRunning() } {
        bail!("{name:?} did not start");
    }
    *capture
        .delegate
        .ivars()
        .clock
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = session_clock(&capture.session, &name);
    capture
        .delegate
        .ivars()
        .ready
        .store(true, Ordering::Release);
    Ok((capture, channels))
}

/// What a microphone capture asks AVFoundation for, and keeps.
pub(crate) struct MicrophoneFormat {
    /// The device's first `request` channels are asked for.
    request: u32,
    /// Which of those are delivered (from 0), in order; `None` delivers
    /// all of them.
    pick: Option<Vec<usize>>,
    /// The Core Audio device, watched for format changes while picked
    /// channels are recorded.
    core_audio: Option<AudioObjectID>,
    /// No `channels` given: a larger interface's inputs 1 + 2, which fall
    /// back to input 1 instead of stopping if the device shrinks.
    default: bool,
}

impl MicrophoneFormat {
    /// The channels delivered.
    pub(crate) fn channels(&self) -> u32 {
        self.pick
            .as_ref()
            .map_or(self.request, |pick| pick.len() as u32)
    }
}

/// How to capture `channels` (from 1; by default a 1- or 2-input
/// device's own signal, a larger one's inputs 1 + 2) of a microphone. The
/// error names the channel and lists the device's.
pub(crate) fn microphone_format(
    device: &AVCaptureDevice,
    channels: Option<&[u32]>,
) -> Result<MicrophoneFormat> {
    let most = device_channels(device);
    // Inputs are counted in the format the device runs now: an ADAT
    // interface at 96 kHz has fewer inputs than its formats list, and
    // AVFoundation's formats are cached per process (#99).
    let core_audio = crate::output::device_with_uid(&unsafe { device.uniqueID() }.to_string());
    let available = core_audio
        .map(crate::output::input_channels)
        .filter(|channels| *channels > 0)
        .unwrap_or(most);
    let Some(channels) = channels else {
        if available <= MAX_CHANNELS {
            // One or two inputs: the device's own signal, as before.
            return Ok(MicrophoneFormat {
                request: available.clamp(1, MAX_CHANNELS),
                pick: None,
                core_audio: None,
                default: false,
            });
        }
        // More: inputs 1 + 2 as stereo, read like picked inputs, since
        // AVFoundation asked for two mixes every input down (#99, Ryan's
        // call: an interface's first pair, not a mix of all of them).
        return Ok(MicrophoneFormat {
            request: available,
            pick: Some(vec![0, 1]),
            core_audio,
            default: true,
        });
    };
    if channels.is_empty() || channels.len() > 2 {
        bail!("channels: give one channel (mono) or two (stereo)");
    }
    // Picked inputs are checked against the current format: a channel the
    // device lacks would be AVFoundation's upmix of the others.
    if let Some((i, channel)) = channels
        .iter()
        .enumerate()
        .find(|(_, c)| **c == 0 || **c > available)
    {
        let uid = unsafe { device.uniqueID() }.to_string();
        let names = crate::output::input_channel_names(&uid);
        let now = if available < most {
            format!(" in its current format (up to {most} in others)")
        } else {
            String::new()
        };
        let valid: Vec<String> = (1..=available)
            .map(
                |c| match names.get(c as usize - 1).filter(|n| !n.is_empty()) {
                    Some(name) => format!("{c} ({name})"),
                    None => c.to_string(),
                },
            )
            .collect();
        bail!(
            "channels[{i}]: {:?} has no input channel {channel}{now}; valid: {}",
            unsafe { device.localizedName() }.to_string(),
            valid.join(", ")
        );
    }
    // Asked for fewer channels than the device has, AVFoundation mixes
    // them down instead of dropping the rest (BlackHole 16ch asked for 2,
    // 3 or 4: mixes of all 16, or silence), so it is asked for all of
    // them, unconverted, and only the picked ones go on.
    Ok(MicrophoneFormat {
        request: available,
        pick: Some(channels.iter().map(|c| *c as usize - 1).collect()),
        core_audio,
        default: false,
    })
}

/// `samples`, interleaved with `channels` channels, as only the channels
/// `pick` names (from 0), in its order.
fn pick_channels(samples: &[f32], channels: usize, pick: &[usize]) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples.len() / channels.max(1) * pick.len());
    for frame in samples.chunks_exact(channels.max(1)) {
        out.extend(pick.iter().map(|&c| frame[c]));
    }
    out
}

/// The most input channels any of the device's formats has.
fn device_channels(device: &AVCaptureDevice) -> u32 {
    let most = unsafe { device.formats() }
        .iter()
        .filter_map(|format| {
            let description = unsafe { format.formatDescription() };
            let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description) };
            unsafe { asbd.as_ref() }.map(|asbd| asbd.mChannelsPerFrame)
        })
        .max()
        .unwrap_or(0);
    default_channels(most, crate::devices::is_device_screen(device))
}

/// A device's input channels from the highest channel count among its audio
/// formats (`0` when none has an audio format description). A muxed iPhone
/// or iPad screen lists none and carries stereo sound; other devices
/// without one keep the 1-input default.
fn default_channels(most: u32, device_screen: bool) -> u32 {
    if most > 0 {
        most
    } else if device_screen {
        DEVICE_SCREEN_CHANNELS
    } else {
        1
    }
}

pub(crate) fn pcm_settings(channels: u32) -> Retained<NSDictionary<NSString, AnyObject>> {
    let format = NSNumber::new_u32(kAudioFormatLinearPCM);
    let rate = NSNumber::new_f64(SAMPLE_RATE as f64);
    let channels = NSNumber::new_u32(channels);
    let bits = NSNumber::new_u32(32);
    let yes = NSNumber::new_bool(true);
    let no = NSNumber::new_bool(false);
    let big_endian = NSNumber::new_bool(cfg!(target_endian = "big"));
    // Explicitly ask for native byte order: AVAssetReaderTrackOutput
    // otherwise inherits big-endian byte order from AIFF, AIFC and
    // big-endian CAF files.
    unsafe {
        NSDictionary::from_slices(
            &[
                AVFormatIDKey,
                AVSampleRateKey,
                AVNumberOfChannelsKey,
                AVLinearPCMBitDepthKey,
                AVLinearPCMIsFloatKey,
                AVLinearPCMIsBigEndianKey,
                AVLinearPCMIsNonInterleaved,
            ]
            .map(|key| key.expect("AVFoundation audio settings key")),
            &[
                &*format,
                &*rate,
                &*channels,
                &*bits,
                &*yes,
                &*big_endian,
                &*no,
            ],
        )
    }
}

pub struct AudioIvars {
    samples: SamplesCallback,
    stopped: Arc<dyn Fn(String) + Send + Sync>,
    channels: u32,
    /// The channels delivered (from 0) of `channels`; all if `None`.
    pick: Option<Vec<usize>>,
    /// Stops a capture of picked channels once one of them is gone.
    check: Option<Arc<ChannelCheck>>,
    /// The session's clock, which sample times are on; none for
    /// ScreenCaptureKit, which uses the host clock.
    clock: Mutex<Option<Retained<CMClock>>>,
    /// Label for rate-limited timestamp warnings.
    name: String,
    /// False for microphones until `session_clock` is stored; true for
    /// ScreenCaptureKit (already stamped on the host clock).
    ready: AtomicBool,
    /// Ensures a sample-decode error stops the capture at most once.
    failed: AtomicBool,
    /// Rate-limited count of skipped buffers with invalid timestamps.
    invalid_pts: Mutex<(Option<Instant>, u64)>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and AudioDelegate
    // doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "IsocastAudioOutput"]
    #[ivars = AudioIvars]
    pub struct AudioDelegate;

    unsafe impl NSObjectProtocol for AudioDelegate {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for AudioDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| self.deliver(sample));
            }));
        }
    }

    unsafe impl SCStreamOutput for AudioDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Audio {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    autoreleasepool(|_| self.deliver(sample));
                }));
            }
        }
    }

    unsafe impl SCStreamDelegate for AudioDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| {
                    (self.ivars().stopped)(error.localizedDescription().to_string());
                });
            }));
        }
    }
);

impl AudioDelegate {
    /// `name` names the device in errors.
    /// `default`: `pick` is a larger interface's default inputs 1 + 2.
    fn new(
        sink: AudioSink,
        channels: u32,
        pick: Option<Vec<usize>>,
        default: bool,
        name: &str,
        ready: bool,
    ) -> Retained<Self> {
        let stopped: Arc<dyn Fn(String) + Send + Sync> = Arc::from(sink.stopped);
        let check = pick.as_ref().map(|pick| {
            Arc::new(ChannelCheck {
                name: name.to_string(),
                opened: channels,
                seen: AtomicU32::new(channels),
                picked: pick.iter().map(|c| *c as u32 + 1).collect(),
                default,
                mono: AtomicBool::new(false),
                stopped: stopped.clone(),
                failed: AtomicBool::new(false),
            })
        });
        let this = Self::alloc().set_ivars(AudioIvars {
            samples: sink.samples,
            stopped,
            channels,
            pick,
            check,
            clock: Mutex::new(None),
            name: name.to_string(),
            ready: AtomicBool::new(ready),
            failed: AtomicBool::new(false),
            invalid_pts: Mutex::new((None, 0)),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn deliver(&self, sample: &CMSampleBuffer) {
        let ivars = self.ivars();
        if !ivars.ready.load(Ordering::Acquire) || ivars.failed.load(Ordering::Acquire) {
            return;
        }
        let mut mono = false;
        if let Some(check) = &ivars.check {
            let delivered = delivered_channels(sample).unwrap_or(ivars.channels);
            if check.default {
                mono = check.default_mono(delivered);
            } else if !check.check(delivered, "delivers") {
                return;
            }
        }
        if unsafe { sample.num_samples() } <= 0 {
            return;
        }
        let time = unsafe { sample.presentation_time_stamp() };
        // Release the clock lock before converting timestamps or delivering.
        let clock = ivars
            .clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(pts) = host_time(time, clock.as_deref()) else {
            let mut invalid = ivars.invalid_pts.lock().unwrap_or_else(|e| e.into_inner());
            invalid.1 += 1;
            if invalid
                .0
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
            {
                isocast_diagnostics::output::deferred(
                    "warn",
                    module_path!(),
                    format!(
                        "isocastd: audio {:?}: skipped {} buffer(s) with invalid timestamps",
                        ivars.name, invalid.1
                    ),
                );
                *invalid = (Some(Instant::now()), 0);
            }
            return;
        };
        match interleaved_f32(sample, ivars.channels) {
            Ok(Some(samples)) => {
                let samples = match &ivars.pick {
                    // The default's input 2 is gone: input 1 in both.
                    Some(_) if mono => pick_channels(&samples, ivars.channels as usize, &[0, 0]),
                    Some(pick) => pick_channels(&samples, ivars.channels as usize, pick),
                    None => samples,
                };
                (ivars.samples)(&samples, pts);
            }
            Ok(None) => {}
            Err(err) => {
                if !ivars.failed.swap(true, Ordering::AcqRel) {
                    (ivars.stopped)(format!("{err:#}"));
                }
            }
        }
    }
}

/// The channels a sample buffer holds, if it says.
fn delivered_channels(sample: &CMSampleBuffer) -> Option<u32> {
    let description = unsafe { sample.format_description() }?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref() }?;
    Some(asbd.mChannelsPerFrame)
}

/// Picked channels are read from a device opened with `opened` inputs.
/// If it then has (or delivers) fewer than a picked channel needs (a format
/// change, an ADAT interface switched to 96 kHz), the capture stops with
/// the reason, like a disconnected device, instead of recording silence or
/// another input. A change that keeps every picked input records on:
/// AVFoundation keeps delivering them (BlackHole in an aggregate going
/// 16 -> 18 or 18 -> 16 inputs kept its input 3 exact).
///
/// A larger interface's default inputs 1 + 2 (`default`) never stop: with
/// fewer than two inputs left, input 1 is recorded in both channels until
/// input 2 is back, and the diagnostics say so.
struct ChannelCheck {
    name: String,
    opened: u32,
    /// The count Core Audio last reported (for the log, and the default's
    /// fallback).
    seen: AtomicU32,
    /// From 1.
    picked: Vec<u32>,
    default: bool,
    /// The default records input 1 in both channels.
    mono: AtomicBool,
    stopped: Arc<dyn Fn(String) + Send + Sync>,
    failed: AtomicBool,
}

impl ChannelCheck {
    /// Whether the device, which `what` (has or delivers) `now` channels,
    /// still gives the picked ones; stops the capture (once) if not.
    fn check(&self, now: u32, what: &str) -> bool {
        if self.failed.load(Ordering::Acquire) {
            return false;
        }
        let Some((i, channel)) = self.picked.iter().enumerate().find(|(_, c)| **c > now) else {
            return true;
        };
        let reason = format!(
            "channels[{i}]: {:?} now {what} {now} input channels instead of {}, so input \
             channel {channel} is gone (its format changed while recording)",
            self.name, self.opened
        );
        if !self.failed.swap(true, Ordering::AcqRel) {
            isocast_diagnostics::output::deferred(
                "warn",
                module_path!(),
                format!("microphone: {reason}"),
            );
            (self.stopped)(reason);
        }
        false
    }

    /// Whether the default inputs 1 + 2 must fall back to input 1 alone,
    /// with the device delivering `delivered` channels and having the
    /// count last seen; says so when that changes.
    fn default_mono(&self, delivered: u32) -> bool {
        let now = delivered.min(self.seen.load(Ordering::Acquire));
        let mono = now < 2;
        if self.mono.swap(mono, Ordering::AcqRel) != mono {
            if mono {
                isocast_diagnostics::output::deferred(
                    "warn",
                    module_path!(),
                    format!(
                        "microphone: {:?} now has {now} input channel(s) instead of {}, so the \
                         default inputs 1 + 2 record input 1 in both channels until input 2 is \
                         back",
                        self.name, self.opened
                    ),
                );
            } else {
                isocast_diagnostics::output::deferred(
                    "info",
                    module_path!(),
                    format!(
                        "microphone: {:?} has input 2 again ({now} input channels); the default \
                         records inputs 1 + 2",
                        self.name
                    ),
                );
            }
        }
        mono
    }

    /// The device has `now` input channels: stop if a picked one is gone,
    /// and log any other change.
    fn changed(&self, now: u32) {
        // 0 is what Core Audio reports mid-reconfiguration (and when the
        // property can't be read): unknown, as validation treats it, never
        // a reason to stop the source.
        if now == 0 {
            return;
        }
        let was = self.seen.swap(now, Ordering::AcqRel);
        if self.default {
            // Never stops; the next buffer falls back if input 2 is gone.
            if was != now {
                isocast_diagnostics::output::deferred(
                    "info",
                    module_path!(),
                    format!(
                        "microphone: {:?} now has {now} input channels instead of {was}; the \
                         default records inputs 1 + 2 (input 1 alone in both channels with fewer \
                         than two)",
                        self.name
                    ),
                );
            }
            return;
        }
        if self.check(now, "has") && was != now {
            isocast_diagnostics::output::deferred(
                "info",
                module_path!(),
                format!(
                    "microphone: {:?} now has {now} input channels instead of {was}; the picked \
                     inputs {:?} are still there, so it records on",
                    self.name, self.picked
                ),
            );
        }
    }
}

/// Core Audio listeners that run a [`ChannelCheck`] when the device's
/// input format changes. Removed on drop; the context they were given (a
/// weak reference) is never freed, as a call may still be under way.
struct ChannelWatch {
    device: AudioObjectID,
    context: *mut Weak<ChannelCheck>,
}

// SAFETY: the context is a Weak (Send + Sync) that is never freed.
unsafe impl Send for ChannelWatch {}

/// What a [`ChannelWatch`] listens for: the input streams' layout, and the
/// sample rate (ADAT inputs halve at 88.2/96 kHz).
const CHANNEL_EVENTS: [(u32, u32); 2] = [
    (
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeInput,
    ),
    (
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
    ),
];

impl ChannelWatch {
    fn new(device: AudioObjectID, check: &Arc<ChannelCheck>) -> Self {
        let this = ChannelWatch {
            device,
            context: Box::into_raw(Box::new(Arc::downgrade(check))),
        };
        for (selector, scope) in CHANNEL_EVENTS {
            let address = crate::output::address(selector, scope);
            // SAFETY: the context is never freed.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    device,
                    NonNull::from(&address),
                    Some(channels_changed),
                    this.context.cast(),
                )
            };
            if status != 0 {
                isocast_diagnostics::diagnostic!("warn";
                    "microphone: couldn't watch {:?} for input format changes (Core Audio \
                     status {status}); a lost input is still caught by the capture", check.name);
            }
        }
        // A change between opening and listening counts too.
        check.changed(crate::output::input_channels(device));
        this
    }
}

impl Drop for ChannelWatch {
    fn drop(&mut self) {
        for (selector, scope) in CHANNEL_EVENTS {
            let address = crate::output::address(selector, scope);
            unsafe {
                AudioObjectRemovePropertyListener(
                    self.device,
                    NonNull::from(&address),
                    Some(channels_changed),
                    self.context.cast(),
                )
            };
        }
    }
}

unsafe extern "C-unwind" fn channels_changed(
    device: AudioObjectID,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    context: *mut c_void,
) -> i32 {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the context is a ChannelWatch's Weak, never freed.
        let check = unsafe { &*context.cast::<Weak<ChannelCheck>>() };
        if let Some(check) = check.upgrade() {
            check.changed(crate::output::input_channels(device));
        }
    }));
    0
}

/// A sample buffer's PCM audio as interleaved f32 with `channels`
/// channels. Missing channels are filled from the first; extra ones are
/// dropped. `None` for an empty buffer.
pub(crate) fn interleaved_f32(sample: &CMSampleBuffer, channels: u32) -> Result<Option<Vec<f32>>> {
    let num_samples = unsafe { sample.num_samples() };
    if num_samples <= 0 {
        return Ok(None);
    }
    let frames = num_samples as usize;
    let description = unsafe { sample.format_description() }.context("audio without a format")?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref() }
        .context("audio without a stream description")?;
    if asbd.mSampleRate != SAMPLE_RATE as f64 {
        bail!(
            "audio arrived at {} Hz instead of {SAMPLE_RATE} Hz",
            asbd.mSampleRate
        );
    }
    let float = asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0;
    let big_endian = asbd.mFormatFlags & kAudioFormatFlagIsBigEndian != 0;
    let signed_int = asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0;
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    let bits = asbd.mBitsPerChannel;
    if asbd.mFormatID != kAudioFormatLinearPCM
        || !matches!(
            (float, signed_int, bits),
            (true, _, 32) | (false, true, 16 | 32)
        )
    {
        bail!(
            "unsupported audio format ({bits}-bit, float: {float}, signed: {signed_int},              big-endian: {big_endian})"
        );
    }
    let sample_bytes = bits / 8;
    let expected_frame_bytes = if planar {
        sample_bytes
    } else {
        sample_bytes * asbd.mChannelsPerFrame.max(1)
    };
    if asbd.mBytesPerFrame != 0 && asbd.mBytesPerFrame != expected_frame_bytes {
        bail!(
            "unsupported audio stride ({} bytes/frame, expected {expected_frame_bytes})",
            asbd.mBytesPerFrame
        );
    }

    // Ask how big the buffer list is, then fill one that size (it has one
    // buffer per channel for planar audio).
    let mut size = 0usize;
    let size_status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut size,
            ptr::null_mut(),
            0,
            None,
            None,
            0,
            ptr::null_mut(),
        )
    };
    if size_status != 0 {
        bail!("could not size audio buffer list (CoreMedia error {size_status})");
    }
    if size < size_of::<AudioBufferList>() {
        return Ok(None);
    }
    let mut storage = vec![0u64; size.div_ceil(size_of::<u64>())];
    let storage_bytes = std::mem::size_of_val(storage.as_slice());
    let list = storage.as_mut_ptr().cast::<AudioBufferList>();
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            ptr::null_mut(),
            list,
            size,
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        )
    };
    // Owns the memory the buffer list points into; adopt before checking
    // `status` so a partially returned block buffer cannot leak.
    let _block = NonNull::new(block).map(|b| unsafe { CFRetained::from_raw(b) });
    if status != 0 {
        bail!("could not read audio (CoreMedia error {status})");
    }
    // SAFETY: `storage` is 8-byte aligned and initialized for `storage_bytes`
    // bytes (`>= size`); `audio_buffers` reads via raw pointers and clamps
    // `mNumberBuffers` to `size`.
    let buffers =
        unsafe { crate::output::audio_buffers(list.cast_const(), Some(size.min(storage_bytes))) };

    let out_channels = channels as usize;
    let mut out = vec![0.0f32; frames * out_channels];
    let mut channel = 0;
    for buffer in buffers {
        let in_channels = buffer.mNumberChannels.max(1) as usize;
        let bytes = buffer.mDataByteSize as usize;
        let data = buffer.mData.cast::<u8>().cast_const();
        if data.is_null() {
            channel += in_channels;
            if !planar {
                break;
            }
            continue;
        }
        // SAFETY: CoreMedia guarantees mData points to mDataByteSize valid
        // bytes for the lifetime of _block.
        let raw = unsafe { slice::from_raw_parts(data, bytes) };
        decode_pcm_buffer(
            raw,
            &mut out,
            frames,
            in_channels,
            out_channels,
            channel,
            float,
            big_endian,
            bits,
        );
        channel += in_channels;
        if !planar {
            break;
        }
    }
    // A mono source recorded as more channels plays in all of them.
    for c in channel.max(1)..out_channels {
        for frame in 0..frames {
            out[frame * out_channels + c] = out[frame * out_channels];
        }
    }
    Ok(Some(out))
}

#[allow(clippy::too_many_arguments)]
fn decode_pcm_buffer(
    raw: &[u8],
    out: &mut [f32],
    frames: usize,
    in_channels: usize,
    out_channels: usize,
    channel_offset: usize,
    float: bool,
    big_endian: bool,
    bits: u32,
) {
    let width = (bits / 8) as usize;
    if width == 0 || in_channels == 0 {
        return;
    }
    let available = raw.len() / width / in_channels;
    let count = frames.min(available);
    let read = |index: usize| -> f32 {
        let start = index * width;
        match (float, big_endian, bits) {
            (true, false, 32) => f32::from_le_bytes(raw[start..start + 4].try_into().unwrap()),
            (true, true, 32) => f32::from_be_bytes(raw[start..start + 4].try_into().unwrap()),
            (false, false, 16) => {
                i16::from_le_bytes(raw[start..start + 2].try_into().unwrap()) as f32 / 32768.0
            }
            (false, true, 16) => {
                i16::from_be_bytes(raw[start..start + 2].try_into().unwrap()) as f32 / 32768.0
            }
            (false, false, 32) => {
                i32::from_le_bytes(raw[start..start + 4].try_into().unwrap()) as f32
                    / 2_147_483_648.0
            }
            (false, true, 32) => {
                i32::from_be_bytes(raw[start..start + 4].try_into().unwrap()) as f32
                    / 2_147_483_648.0
            }
            _ => 0.0,
        }
    };
    for c in 0..in_channels {
        if channel_offset + c >= out_channels {
            break;
        }
        for frame in 0..count {
            out[frame * out_channels + channel_offset + c] = read(frame * in_channels + c);
        }
    }
}

/// A running system or app audio capture. Dropping it stops it.
pub struct SystemAudioCapture {
    _stream: Option<StreamAudio>,
    _tap: Option<TapCapture>,
}

impl SystemAudioCapture {
    fn stream(stream: StreamAudio) -> Self {
        SystemAudioCapture {
            _stream: Some(stream),
            _tap: None,
        }
    }

    fn tap(tap: TapCapture) -> Self {
        SystemAudioCapture {
            _stream: None,
            _tap: Some(tap),
        }
    }
}

/// Audio from a ScreenCaptureKit stream. Dropping it stops the stream.
struct StreamAudio {
    stream: Retained<SCStream>,
    _delegate: Retained<AudioDelegate>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: as for display capture.
unsafe impl Send for StreamAudio {}

impl Drop for StreamAudio {
    fn drop(&mut self) {
        let (tx, rx) = mpsc::channel();
        let handler = RcBlock::new(move |_error: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&handler)) };
        let _ = rx.recv_timeout(STREAM_TIMEOUT);
    }
}

/// The Isocast app's bundle id (crates/isocast-rune/Info.plist).
const ISOCAST_APP: &str = "dev.isocast.app";

/// Start capturing what the computer plays, as stereo, leaving out the
/// apps `exclude` names. `exclude_own` leaves out what this process plays
/// (monitoring).
pub fn capture_system_audio(
    exclude: &[String],
    sink: AudioSink,
    exclude_own: bool,
) -> Result<(SystemAudioCapture, u32)> {
    // The Isocast app is always left out (#94), by its bundle id exactly
    // (never the fuzzy name matching of `exclude`): its editor plays takes
    // aloud, which must not land in a recording, stream or replay before
    // the app learns that one started (the app also goes silent then).
    let exclude_bundles = vec![ISOCAST_APP.to_string()];
    let backend = tap::backend();
    isocast_diagnostics::diagnostic!("info";
        "system audio: capturing through {}", backend.label());
    match backend {
        Backend::ProcessTap => {
            // Process taps exclude this process by exact PID unconditionally so
            // monitoring turned on later never leaks, without silencing sibling
            // tools launched from the same terminal.
            let target = Target::System {
                exclude: exclude.to_vec(),
                exclude_bundles,
            };
            let (tap, channels) = tap::capture(target, sink)?;
            Ok((SystemAudioCapture::tap(tap), channels))
        }
        Backend::ScreenCaptureKit => {
            let (stream, channels) =
                capture_played_audio(None, exclude, &exclude_bundles, sink, exclude_own)?;
            Ok((SystemAudioCapture::stream(stream), channels))
        }
    }
}

/// Start capturing what one app plays, as stereo.
pub fn capture_application_audio(app: &str, sink: AudioSink) -> Result<(SystemAudioCapture, u32)> {
    if app.trim().is_empty() {
        bail!("application_audio.app: give an app name or bundle id");
    }
    let backend = tap::backend();
    isocast_diagnostics::diagnostic!("info";
        "application audio: capturing {app:?} through {}", backend.label());
    match backend {
        Backend::ProcessTap => {
            let (tap, channels) = tap::capture(Target::App(app.to_string()), sink)?;
            Ok((SystemAudioCapture::tap(tap), channels))
        }
        Backend::ScreenCaptureKit => {
            let (stream, channels) = capture_played_audio(Some(app), &[], &[], sink, false)?;
            Ok((SystemAudioCapture::stream(stream), channels))
        }
    }
}

/// What the computer (or only `app`) plays, through ScreenCaptureKit,
/// leaving out the running apps `exclude` names and those whose bundle id
/// is one of `exclude_bundles` (exactly).
fn capture_played_audio(
    app: Option<&str>,
    exclude: &[String],
    exclude_bundles: &[String],
    sink: AudioSink,
    exclude_own: bool,
) -> Result<(StreamAudio, u32)> {
    const CHANNELS: u32 = 2;
    // ScreenCaptureKit captures audio as part of a display stream; the
    // video is kept tiny and slow, and dropped.
    let (id, _) = find_display("main")?;
    let content = shareable_content().context(
        "screen recording permission is needed for system audio: System Settings → Privacy \
         & Security → Screen & System Audio Recording",
    )?;
    let display = unsafe { content.displays() }
        .iter()
        .find(|d| unsafe { d.displayID() } == id)
        .context("ScreenCaptureKit can't see the main display")?;
    let filter = match app {
        None => {
            // Apps that aren't running have nothing to leave out.
            let excluded: Vec<_> = unsafe { content.applications() }
                .iter()
                .filter(|a| {
                    exclude
                        .iter()
                        .any(|q| !q.trim().is_empty() && crate::capture::app_matches(a, q))
                        || tap::bundle_listed(
                            &unsafe { a.bundleIdentifier() }.to_string(),
                            exclude_bundles,
                        )
                })
                .collect();
            isocast_diagnostics::diagnostic!("info";
                "system audio: ScreenCaptureKit leaves out {} app(s): {}",
                excluded.len(),
                excluded
                    .iter()
                    .map(|a| format!(
                        "{} ({}, {})",
                        unsafe { a.processID() },
                        unsafe { a.bundleIdentifier() },
                        unsafe { a.applicationName() }
                    ))
                    .collect::<Vec<_>>()
                    .join(", "));
            unsafe {
                SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::from_retained_slice(&excluded),
                    &NSArray::new(),
                )
            }
        }
        // Only the app's sound is captured.
        Some(app) => {
            let apps = crate::capture::find_applications(&content, app)?;
            unsafe {
                SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &apps,
                    &NSArray::new(),
                )
            }
        }
    };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setCapturesAudio(true);
        config.setSampleRate(SAMPLE_RATE as isize);
        config.setChannelCount(CHANNELS as isize);
        // Always exclude this process when it is its own responsible app (the
        // bundled daemon), so monitoring enabled later never leaks or echoes.
        // When run bare from a terminal, excluding "this process" also
        // silences sibling tools such as `afplay`, so do it only when
        // `exclude_own` is set.
        let own = std::process::id() as i32;
        config.setExcludesCurrentProcessAudio(exclude_own || tap::responsible(own) == own);
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime::new(1, 1));
    }
    let delegate = AudioDelegate::new(sink, CHANNELS, None, false, "system audio", true);
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*delegate)),
        )
    };
    let queue = crate::interactive_queue("isocast.system-audio");
    // Screen frames go to the same object, which ignores them; without a
    // screen output ScreenCaptureKit logs every dropped frame.
    for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*delegate),
                kind,
                Some(&queue),
            )
        }
        .map_err(|err| {
            anyhow!(
                "could not attach to the stream: {}",
                err.localizedDescription()
            )
        })?;
    }
    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new({
        let stream = stream.clone();
        move |error: *mut NSError| {
            let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
            let started = error.is_none();
            if tx.send(error).is_err() && started {
                // Caller already timed out; stop the late-started stream.
                unsafe { stream.stopCaptureWithCompletionHandler(None) };
            }
        }
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
    match rx.recv_timeout(STREAM_TIMEOUT) {
        Ok(None) => {}
        Ok(Some(error)) => bail!("could not start capturing system audio: {error}"),
        Err(_) => {
            // Drop `rx` first so a completion racing after this point sees a
            // closed channel and also stops the stream.
            drop(rx);
            unsafe { stream.stopCaptureWithCompletionHandler(None) };
            bail!("system audio capture did not start in time");
        }
    }
    Ok((
        StreamAudio {
            stream,
            _delegate: delegate,
            _queue: queue,
        },
        CHANNELS,
    ))
}

static DEFAULT_INPUT: Mutex<Option<(String, String)>> = Mutex::new(None);
static DEFAULT_INPUT_WATCH: OnceLock<bool> = OnceLock::new();

fn read_default_input() -> Option<(String, String)> {
    let device = crate::output::property::<AudioObjectID>(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|device| *device != 0)?;
    let uid = crate::output::string_property(device, kAudioDevicePropertyDeviceUID)
        .filter(|uid| !uid.is_empty() && !crate::tap::is_ours(uid))?;
    let name = crate::output::device_name(device);
    Some((uid, name))
}

unsafe extern "C-unwind" fn default_input_changed(
    _object: AudioObjectID,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    _context: *mut c_void,
) -> i32 {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let current = read_default_input();
        *DEFAULT_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = current;
    }));
    0
}

/// The system's current default input device (`(uid, name)`), cached through
/// a Core Audio listener on `kAudioHardwarePropertyDefaultInputDevice`.
pub(crate) fn default_input() -> Option<(String, String)> {
    let listening = *DEFAULT_INPUT_WATCH.get_or_init(|| {
        let addr = crate::output::address(
            kAudioHardwarePropertyDefaultInputDevice,
            kAudioObjectPropertyScopeGlobal,
        );
        // SAFETY: `default_input_changed` touches only the static `DEFAULT_INPUT`
        // mutex; `context` is null and never dereferenced.
        let status = unsafe {
            AudioObjectAddPropertyListener(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&addr),
                Some(default_input_changed),
                ptr::null_mut(),
            )
        };
        let listening = status == 0;
        if !listening {
            isocast_diagnostics::diagnostic!(
                "warn";
                "microphone: couldn't watch system default input changes (Core Audio status {status})"
            );
        }
        *DEFAULT_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = read_default_input();
        listening
    });
    if listening {
        DEFAULT_INPUT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    } else {
        read_default_input()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_channels_in_order() {
        // Three frames of four channels: frame f, channel c is f * 10 + c.
        let samples: Vec<f32> = (0..3)
            .flat_map(|f| (0..4).map(move |c| (f * 10 + c) as f32))
            .collect();
        assert_eq!(pick_channels(&samples, 4, &[2]), [2.0, 12.0, 22.0]);
        assert_eq!(
            pick_channels(&samples, 4, &[3, 0]),
            [3.0, 0.0, 13.0, 10.0, 23.0, 20.0]
        );
    }

    #[test]
    fn device_screens_without_audio_formats_default_to_stereo() {
        // Formats that report channels keep their count, screen or not.
        assert_eq!(default_channels(1, false), 1);
        assert_eq!(default_channels(2, false), 2);
        assert_eq!(default_channels(2, true), 2);
        // None reported: only a muxed device screen is stereo.
        assert_eq!(default_channels(0, true), DEVICE_SCREEN_CHANNELS);
        assert_eq!(default_channels(0, false), 1);
    }

    #[test]
    fn stops_once_when_a_picked_channel_is_gone() {
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let check = ChannelCheck {
            name: "Interface".into(),
            opened: 18,
            seen: AtomicU32::new(18),
            picked: vec![3, 9],
            default: false,
            mono: AtomicBool::new(false),
            stopped: Arc::new({
                let reasons = reasons.clone();
                move |reason| reasons.lock().unwrap().push(reason)
            }),
            failed: AtomicBool::new(false),
        };
        // Fewer or more inputs, the picked ones still there: records on.
        check.changed(16);
        check.changed(18);
        assert!(check.check(9, "delivers"));
        assert!(reasons.lock().unwrap().is_empty());
        // Input 9 gone: stops, once, naming the field and the count.
        check.changed(8);
        assert!(!check.check(18, "delivers"));
        check.changed(2);
        assert_eq!(
            *reasons.lock().unwrap(),
            [
                "channels[1]: \"Interface\" now has 8 input channels instead of 18, so input \
                 channel 9 is gone (its format changed while recording)"
            ]
        );
    }

    #[test]
    fn default_inputs_fall_back_instead_of_stopping() {
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let check = ChannelCheck {
            name: "Interface".into(),
            opened: 18,
            seen: AtomicU32::new(18),
            picked: vec![1, 2],
            default: true,
            mono: AtomicBool::new(false),
            stopped: Arc::new({
                let reasons = reasons.clone();
                move |reason| reasons.lock().unwrap().push(reason)
            }),
            failed: AtomicBool::new(false),
        };
        assert!(!check.default_mono(18));
        // Down to two inputs: still inputs 1 + 2.
        check.changed(2);
        assert!(!check.default_mono(18));
        // One input (or one delivered): input 1 in both, never stopped.
        check.changed(1);
        assert!(check.default_mono(18));
        check.changed(18);
        assert!(check.default_mono(1));
        assert!(!check.default_mono(18));
        assert!(reasons.lock().unwrap().is_empty());
    }

    #[test]
    fn default_input_returns_non_empty_identity_when_present() {
        if let Some((id, name)) = default_input() {
            assert!(!id.is_empty());
            assert!(!name.is_empty());
        }
    }

    #[test]
    fn decodes_big_and_little_endian_pcm_buffers() {
        let expected = [0.25_f32, -0.5_f32, 0.123_456_79_f32, -0.358_94_f32];
        // Big-endian f32 must decode back to the exact floats, not 1e36 garbage.
        let be_f32: Vec<u8> = expected.iter().flat_map(|s| s.to_be_bytes()).collect();
        let mut out = vec![0.0; 4];
        decode_pcm_buffer(&be_f32, &mut out, 2, 2, 2, 0, true, true, 32);
        assert_eq!(out, expected);

        // Little-endian f32.
        let le_f32: Vec<u8> = expected.iter().flat_map(|s| s.to_le_bytes()).collect();
        out.fill(0.0);
        decode_pcm_buffer(&le_f32, &mut out, 2, 2, 2, 0, true, false, 32);
        assert_eq!(out, expected);

        // Big-endian and little-endian i16.
        let i16s = [16_384_i16, -16_384_i16];
        let be_i16: Vec<u8> = i16s.iter().flat_map(|s| s.to_be_bytes()).collect();
        let mut out2 = vec![0.0; 2];
        decode_pcm_buffer(&be_i16, &mut out2, 1, 2, 2, 0, false, true, 16);
        assert_eq!(out2, [0.5, -0.5]);

        let le_i16: Vec<u8> = i16s.iter().flat_map(|s| s.to_le_bytes()).collect();
        out2.fill(0.0);
        decode_pcm_buffer(&le_i16, &mut out2, 1, 2, 2, 0, false, false, 16);
        assert_eq!(out2, [0.5, -0.5]);

        // Big-endian i32.
        let i32s = [1_073_741_824_i32, -536_870_912_i32];
        let be_i32: Vec<u8> = i32s.iter().flat_map(|s| s.to_be_bytes()).collect();
        out2.fill(0.0);
        decode_pcm_buffer(&be_i32, &mut out2, 1, 2, 2, 0, false, true, 32);
        assert_eq!(out2, [0.5, -0.25]);
    }

    #[test]
    fn interactive_capture_queue_runs_at_user_interactive_qos() {
        let queue = crate::interactive_queue("isocast.test.interactive-qos");
        let (tx, rx) = std::sync::mpsc::channel();
        queue.exec_async(move || {
            let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            // SAFETY: reads the executing thread's own QoS class into valid stack locals.
            let status = unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut qos, &raw mut rel)
            };
            assert_eq!(status, 0);
            let _ = tx.send(qos);
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("queue ran");
        assert_eq!(
            got as u32,
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32,
        );
    }

    #[test]
    fn recording_handoff_raises_and_restores_qos() {
        let current = || {
            let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            // SAFETY: reads the calling thread's own QoS class.
            assert_eq!(
                unsafe {
                    libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut qos, &raw mut rel)
                },
                0
            );
            (qos as u32, rel)
        };
        let ui = libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32;
        let default = libc::qos_class_t::QOS_CLASS_DEFAULT as u32;
        let unspecified = libc::qos_class_t::QOS_CLASS_UNSPECIFIED as u32;

        // Raw thread without pre-setting QOS_CLASS_DEFAULT.
        std::thread::spawn(move || {
            let (before, before_rel) = current();
            let expected = if before == unspecified {
                (default, 0)
            } else {
                (before, before_rel)
            };
            if before == ui && before_rel >= 0 {
                assert!(crate::raise_qos_scoped().is_none());
            } else {
                let guard = crate::raise_qos_scoped().expect("guard returned");
                assert_eq!(current(), (ui, 0));
                drop(guard);
                assert_eq!(current(), expected);
            }
        })
        .join()
        .expect("raw thread finished");

        // Explicit QOS_CLASS_DEFAULT, negative-offset USER_INTERACTIVE, and
        // QOS_CLASS_UNSPECIFIED -> QOS_CLASS_DEFAULT restore mapping.
        std::thread::spawn(move || {
            // SAFETY: sets only this test thread's QoS class.
            assert_eq!(
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_DEFAULT, 0)
                },
                0
            );
            assert_eq!(current(), (default, 0));
            let guard = crate::raise_qos_scoped().expect("guard returned");
            assert_eq!(current(), (ui, 0));
            drop(guard);
            assert_eq!(current(), (default, 0));

            // SAFETY: sets only this test thread's QoS class (-10 is within -15..=0).
            assert_eq!(
                unsafe {
                    libc::pthread_set_qos_class_self_np(
                        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                        -10,
                    )
                },
                0
            );
            assert_eq!(current(), (ui, -10));
            let guard = crate::raise_qos_scoped().expect("guard returned for relative < 0");
            assert_eq!(current(), (ui, 0));
            drop(guard);
            assert_eq!(current(), (ui, -10));

            // SAFETY: sets only this test thread's QoS class before testing RestoreQos.
            assert_eq!(
                unsafe {
                    libc::pthread_set_qos_class_self_np(
                        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                        0,
                    )
                },
                0
            );
            let (mapped, mapped_rel) =
                crate::restorable_qos(libc::qos_class_t::QOS_CLASS_UNSPECIFIED, -5);
            assert_eq!((mapped as u32, mapped_rel), (default, 0));
            let guard = crate::RestoreQos {
                class: libc::qos_class_t::QOS_CLASS_UNSPECIFIED,
                relative: -5,
            };
            drop(guard);
            assert_eq!(current(), (default, 0));
        })
        .join()
        .expect("thread finished");
    }

    #[test]
    fn audio_buffers_and_render_sample_count_clamp_safely() {
        use objc2_core_audio_types::AudioBuffer;
        use std::mem::offset_of;

        let header = offset_of!(AudioBufferList, mBuffers);
        let entry = size_of::<AudioBuffer>();
        // Space for header + 2 AudioBuffer entries (planar stereo), 8-byte aligned.
        let total = header + 2 * entry;
        let mut words = vec![0u64; total.div_ceil(size_of::<u64>())];
        let base = words.as_mut_ptr().cast::<AudioBufferList>();
        // SAFETY: `words` is 8-byte aligned and holds `header + 2 * entry` bytes.
        unsafe {
            ptr::addr_of_mut!((*base).mNumberBuffers).write(9); // lies: claims 9
            let first = base.cast::<u8>().add(header).cast::<AudioBuffer>();
            first.write(AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: 16,
                mData: ptr::null_mut(),
            });
            first.add(1).write(AudioBuffer {
                mNumberChannels: 3,
                mDataByteSize: 32,
                mData: ptr::null_mut(),
            });
            let list = base.cast_const();
            assert!(crate::output::audio_buffers(list, Some(0)).is_empty());
            assert!(crate::output::audio_buffers(list, Some(header)).is_empty());
            assert_eq!(
                crate::output::audio_buffers(list, Some(header + entry)).len(),
                1
            );
            let two = crate::output::audio_buffers(list, Some(total));
            assert_eq!(two.len(), 2);
            assert_eq!((two[0].mNumberChannels, two[1].mNumberChannels), (1, 3));
        }
        assert_eq!(
            crate::output::aligned_bytes(&[0x0102_0304_0506_0708], 3).len(),
            3
        );
        assert_eq!(crate::output::aligned_bytes(&[0u64], 99).len(), 8);

        // Render sample count clamps to min(frames * 2, bytes / 4) rounded down to even.
        assert_eq!(crate::output::render_sample_count(128, 4096), 256);
        assert_eq!(crate::output::render_sample_count(512, 100), 24);
        assert_eq!(crate::output::render_sample_count(512, 12), 2);
        assert_eq!(crate::output::render_sample_count(0, 1024), 0);
        assert_eq!(crate::output::render_sample_count(u32::MAX, 16), 4);
    }
}
