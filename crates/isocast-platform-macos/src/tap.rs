//! What the computer, or one app, plays, through a Core Audio process tap
//! (macOS 14.2+): a tap on the processes' output, read through a private
//! aggregate device. Unlike ScreenCaptureKit, no display stream runs.
//!
//! A tap names processes by their Core Audio process objects, which exist
//! only once a process has opened audio, so the tap's process list is kept
//! up to date as processes come and go. An app's sound often comes from
//! helper processes (a browser's renderers, WebKit's GPU process), so a
//! process belongs to the app macOS holds responsible for it.
//!
//! The aggregate device holds only the tap (no sub-device or explicit clock
//! device, so it never opens a microphone). When the output
//! changes (AirPods connect) or the tap's format changes, the tap and
//! device are built again; the engine fills the short gap with silence.
//! Audio is delivered as 48 kHz stereo floats stamped on the host clock,
//! resampled when the output runs at another rate.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_void};
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use isocast_engine::{AudioSink, SAMPLE_RATE, Time};
use isocast_protocol::devices::{AudioApp, Permission};
use objc2::AllocAnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::NSRunningApplication;
use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterReset, AudioConverterSetProperty, kAudioConverterQuality_High,
    kAudioConverterSampleRateConverterQuality,
};
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareDestroyAggregateDevice,
    AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener, AudioObjectSetPropertyData, CATapDescription,
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioDevicePropertyDeviceIsAlive, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreams,
    kAudioHardwareBadObjectError, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyProcessObjectList, kAudioHardwarePropertyServiceRestarted,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectSystemObject,
    kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningOutput, kAudioProcessPropertyPID,
    kAudioStreamPropertyVirtualFormat, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
    kAudioTapPropertyDescription, kAudioTapPropertyFormat, kAudioTapPropertyUID,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    AudioTimeStamp, AudioTimeStampFlags, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFDictionary, CFString};
use objc2_core_media::CMClock;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use crate::output::{
    address, aligned_bytes, audio_buffers, default_output, property, property_bytes,
    property_result, string_property,
};
use crate::try_from_cm_time;

/// Channels delivered: taps mix down to stereo.
pub const CHANNELS: u32 = 2;
/// Set to `screencapturekit` to capture system and app audio the way
/// macOS before 14.2 must (for comparing the two, and as an escape hatch).
const BACKEND_ENV: &str = "ISOCAST_AUDIO_CAPTURE";
/// How long a burst of Core Audio notifications is let settle before the
/// tap is rebuilt (switching outputs sends several).
const SETTLE: Duration = Duration::from_millis(100);
/// Rebuilding gives up after this many failures in a row.
const REBUILD_ATTEMPTS: u32 = 5;
/// Delay between failed rebuild attempts.
const REBUILD_BACKOFF: Duration = Duration::from_millis(500);
/// Fallback liveness poll when no Core Audio notification arrives.
const ALIVE_POLL: Duration = Duration::from_secs(1);
/// Bounded exponential backoff for retrying failed `Tap::update` calls.
const UPDATE_BACKOFF_MIN: Duration = Duration::from_millis(50);
const UPDATE_BACKOFF_MAX: Duration = Duration::from_secs(1);
/// Consecutive `AudioObjectSetPropertyData` failures before rebuilding the tap.
const UPDATE_APPLY_ATTEMPTS: u32 = 3;
/// Accepted sample-rate range for a tap's PCM stream.
const MIN_SAMPLE_RATE: f64 = 8_000.0;
const MAX_SAMPLE_RATE: f64 = 384_000.0;
/// Pre-allocated lock-free SPSC ring capacities (powers of two).
const RING_CHUNKS: usize = 256;
/// 65,536 stereo frames (512 KB, ~1.36 s at 48 kHz, ~0.68 s at 96 kHz).
const RING_SAMPLES: usize = 131_072;

/// `AudioHardwareCreateProcessTap` and `AudioHardwareDestroyProcessTap`,
/// looked up at run time: they're new in macOS 14.2 and the app runs on
/// 14.0, where linking them directly would keep it from launching.
struct TapFunctions {
    create: unsafe extern "C" fn(*const CATapDescription, *mut AudioObjectID) -> i32,
    destroy: unsafe extern "C" fn(AudioObjectID) -> i32,
}

fn functions() -> Option<&'static TapFunctions> {
    static FUNCTIONS: OnceLock<Option<TapFunctions>> = OnceLock::new();
    FUNCTIONS
        .get_or_init(|| {
            let find = |name: &CStr| {
                // SAFETY: a plain symbol lookup in the loaded images.
                let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
                (!symbol.is_null()).then_some(symbol)
            };
            let create = find(c"AudioHardwareCreateProcessTap")?;
            let destroy = find(c"AudioHardwareDestroyProcessTap")?;
            // SAFETY: Core Audio's own signatures (AudioHardware.h).
            Some(unsafe {
                TapFunctions {
                    create: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*const CATapDescription, *mut AudioObjectID) -> i32,
                    >(create),
                    destroy: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(AudioObjectID) -> i32,
                    >(destroy),
                }
            })
        })
        .as_ref()
}

/// TCC's own preflight and request (private; Apple's sample for process
/// taps and other recorders use them the same way): the only way to know
/// whether System Audio Recording is allowed without opening a tap, which
/// shows macOS's prompt and blocks until it's answered.
struct Tcc {
    preflight: unsafe extern "C" fn(*const CFString, *const c_void) -> i32,
    request: unsafe extern "C" fn(*const CFString, *const c_void, *mut c_void),
}

fn tcc() -> Option<&'static Tcc> {
    static TCC: OnceLock<Option<Tcc>> = OnceLock::new();
    TCC.get_or_init(|| {
        let path = c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC";
        // SAFETY: loading a system framework and looking up two symbols.
        unsafe {
            let handle = libc::dlopen(path.as_ptr(), libc::RTLD_NOW);
            let (preflight, request) = if handle.is_null() {
                (ptr::null_mut(), ptr::null_mut())
            } else {
                (
                    libc::dlsym(handle, c"TCCAccessPreflight".as_ptr()),
                    libc::dlsym(handle, c"TCCAccessRequest".as_ptr()),
                )
            };
            if preflight.is_null() || request.is_null() {
                // System audio recording then reads as "not asked", so
                // screen recording records it where that's allowed.
                isocast_diagnostics::diagnostic!("warn";
                    "audio tap: TCC's preflight isn't available; system audio recording \
                     can't be checked");
                return None;
            }
            Some(Tcc {
                preflight: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const CFString, *const c_void) -> i32,
                >(preflight),
                request: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const CFString, *const c_void, *mut c_void),
                >(request),
            })
        }
    })
    .as_ref()
}

const AUDIO_CAPTURE: &str = "kTCCServiceAudioCapture";

/// Whether System Audio Recording is allowed: granted where macOS has no
/// such permission (before 14.2), not determined if TCC can't say.
pub fn permission() -> Permission {
    if !supported() {
        return Permission::Granted;
    }
    let Some(tcc) = tcc() else {
        return Permission::NotDetermined;
    };
    let service = CFString::from_str(AUDIO_CAPTURE);
    // SAFETY: a CFString and no options, as TCC.h declares.
    match unsafe { (tcc.preflight)(&*service, ptr::null()) } {
        0 => Permission::Granted,
        1 => Permission::Denied,
        _ => Permission::NotDetermined,
    }
}

/// Ask for System Audio Recording, showing macOS's prompt if it hasn't
/// been decided, and wait up to `timeout` for the answer.
pub fn request_permission(timeout: Duration) -> Permission {
    let state = permission();
    if state != Permission::NotDetermined {
        return state;
    }
    let Some(tcc) = tcc() else {
        return Permission::NotDetermined;
    };
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    // The callback's argument is a CoreFoundation Boolean (a byte).
    let answered = block2::RcBlock::new(move |granted: u8| {
        let guard = tx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.send(granted != 0);
    });
    let service = CFString::from_str(AUDIO_CAPTURE);
    let block = block2::RcBlock::as_ptr(&answered);
    // SAFETY: TCC copies the block; the service is a CFString.
    unsafe { (tcc.request)(&*service, ptr::null(), block.cast()) };
    match rx.recv_timeout(timeout) {
        Ok(true) => Permission::Granted,
        Ok(false) => Permission::Denied,
        Err(_) => permission(),
    }
}

/// Which way system and app audio are captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Core Audio process taps (macOS 14.2+).
    ProcessTap,
    /// A ScreenCaptureKit stream (before 14.2, or when asked for).
    ScreenCaptureKit,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Backend::ProcessTap => "Core Audio process tap",
            Backend::ScreenCaptureKit => "ScreenCaptureKit",
        }
    }
}

/// Process taps on macOS 14.2 and later where System Audio Recording is
/// allowed. Where it isn't but screen recording is, ScreenCaptureKit, so
/// a setup that recorded before doesn't stop at a new prompt (or fail
/// once turned down); with neither, a tap, whose prompt asks for less.
/// `ISOCAST_AUDIO_CAPTURE=screencapturekit` forces ScreenCaptureKit.
pub fn backend() -> Backend {
    let forced = std::env::var(BACKEND_ENV)
        .is_ok_and(|v| v.eq_ignore_ascii_case("screencapturekit") || v.eq_ignore_ascii_case("sck"));
    if forced || !supported() {
        return Backend::ScreenCaptureKit;
    }
    match permission() {
        Permission::Granted => Backend::ProcessTap,
        _ if objc2_core_graphics::CGPreflightScreenCaptureAccess() => Backend::ScreenCaptureKit,
        _ => Backend::ProcessTap,
    }
}

/// Whether this macOS has process taps (14.2 or later).
pub fn supported() -> bool {
    let version = crate::system::sysctl_string("kern.osproductversion").unwrap_or_default();
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (major, minor) >= (14, 2) && functions().is_some()
}

/// What a tap captures.
#[derive(Debug, Clone)]
pub enum Target {
    /// Everything played, except these apps (matched as apps are
    /// elsewhere, by name too), the processes of apps with these bundle
    /// ids (exactly), and this process itself (always, by exact PID).
    System {
        exclude: Vec<String>,
        exclude_bundles: Vec<String>,
    },
    /// What one app plays.
    App(String),
}

/// A process Core Audio knows: one that has opened audio.
#[derive(Debug, Clone)]
struct Process {
    object: AudioObjectID,
    pid: i32,
    /// The app (or tool) it belongs to: the one macOS holds responsible.
    app: Owner,
    playing: bool,
}

impl Process {
    /// The process itself has one of these bundle ids, exactly: its own
    /// (Core Audio's), or it is the app it belongs to. Not helpers or tools
    /// an app launched, and no name matching.
    fn bundle_listed(&self, bundles: &[String]) -> bool {
        bundle_listed(&self.app.process_bundle_id, bundles)
            || (self.app.pid == self.pid && bundle_listed(&self.app.bundle_id, bundles))
    }
}

/// An app, or a command-line tool without a bundle (like `afplay`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owner {
    pid: i32,
    name: String,
    bundle_id: String,
    /// The executable's name ("afplay", "Google Chrome Helper").
    executable: String,
    /// The process's own bundle id, when it differs from the app's.
    process_bundle_id: String,
}

/// Whether `bundle_id` is one of `bundles`, exactly (bundle ids ignore
/// case); an empty id never is.
pub(crate) fn bundle_listed(bundle_id: &str, bundles: &[String]) -> bool {
    !bundle_id.is_empty() && bundles.iter().any(|b| b.eq_ignore_ascii_case(bundle_id))
}

impl Owner {
    /// Matched as apps are elsewhere: the name or bundle id, ignoring case,
    /// or part of the name. Tools match by their executable's name too.
    fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return false;
        }
        let name = self.name.to_lowercase();
        let executable = self.executable.to_lowercase();
        [&self.bundle_id, &self.process_bundle_id]
            .iter()
            .any(|id| !id.is_empty() && id.to_lowercase() == query)
            || name == query
            || executable == query
            || (!name.is_empty() && name.contains(&query))
    }
}

/// Every process Core Audio knows, with the app each belongs to.
/// Returns an error on HAL failure so callers never fail open with an empty
/// exclusion list; only objects that vanished (`kAudioHardwareBadObjectError`)
/// are skipped.
fn processes() -> Result<Vec<Process>> {
    let (words, len) = property_bytes(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyScopeGlobal,
    )
    .map_err(|status| anyhow!("could not list audio processes (Core Audio error {status})"))?;
    let mut out = Vec::new();
    for id in aligned_bytes(&words, len).as_chunks::<4>().0 {
        let object = AudioObjectID::from_ne_bytes(*id);
        let pid = match property_result::<i32>(
            object,
            kAudioProcessPropertyPID,
            kAudioObjectPropertyScopeGlobal,
        ) {
            Ok(pid) => pid,
            Err(status) if status == kAudioHardwareBadObjectError => continue,
            Err(status) => {
                bail!("could not read PID for audio process {object} (Core Audio error {status})");
            }
        };
        let process_bundle_id =
            string_property(object, kAudioProcessPropertyBundleID).unwrap_or_default();
        let playing = property::<u32>(
            object,
            kAudioProcessPropertyIsRunningOutput,
            kAudioObjectPropertyScopeGlobal,
        )
        .is_some_and(|v| v != 0);
        // A helper belongs to the app responsible for it; a tool run
        // from a terminal is its own (the terminal didn't play it).
        let mut app = owner(responsible(pid));
        if app.bundle_id.is_empty() {
            app = owner(pid);
        }
        app.process_bundle_id = process_bundle_id;
        out.push(Process {
            object,
            pid,
            app,
            playing,
        });
    }
    Ok(out)
}

/// The process macOS holds responsible for `pid` (the app that launched a
/// helper or XPC service), or `pid` itself.
pub(crate) fn responsible(pid: i32) -> i32 {
    unsafe extern "C" {
        // libSystem; not in public headers, but stable since macOS 10.14
        // (permissions.rs uses its sibling the same way).
        fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
    }
    // SAFETY: takes and returns a plain pid.
    let owner = unsafe { responsibility_get_pid_responsible_for_pid(pid) };
    if owner > 0 { owner } else { pid }
}

/// The app with process id `pid`, or the tool's executable name.
fn owner(pid: i32) -> Owner {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
    let name = app
        .as_ref()
        .and_then(|a| a.localizedName())
        .map(|n| n.to_string())
        .unwrap_or_default();
    let bundle_id = app
        .as_ref()
        .and_then(|a| a.bundleIdentifier())
        .map(|n| n.to_string())
        .unwrap_or_default();
    let executable = executable(pid);
    Owner {
        pid,
        name: if name.is_empty() {
            executable.clone()
        } else {
            name
        },
        bundle_id,
        executable,
        process_bundle_id: String::new(),
    }
}

/// A process's executable name, as `ps` shows it.
fn executable(pid: i32) -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer and its size match.
    let n = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buffer[..n as usize]).into_owned()
}

/// The apps that have opened audio, by name, for choosing one to capture
/// or leave out: apps, and tools (like `afplay`) while they play. System
/// services and this process aren't listed.
pub fn audio_apps() -> Vec<AudioApp> {
    autoreleasepool(|_| audio_apps_inner())
}

fn audio_apps_inner() -> Vec<AudioApp> {
    let all = match processes() {
        Ok(all) => all,
        Err(error) => {
            isocast_diagnostics::diagnostic!("warn"; "audio tap: {error:#}");
            return Vec::new();
        }
    };
    let own = std::process::id() as i32;
    let mut apps: Vec<AudioApp> = Vec::new();
    for process in all {
        let tool = process.app.bundle_id.is_empty();
        if process.pid == own
            || process.app.pid == own
            || process.app.name.is_empty()
            || (tool && !process.playing)
        {
            continue;
        }
        match apps.iter_mut().find(|a| a.pid == process.app.pid as u32) {
            Some(app) => app.playing |= process.playing,
            None => apps.push(AudioApp {
                id: if process.app.bundle_id.is_empty() {
                    process.app.name.clone()
                } else {
                    process.app.bundle_id.clone()
                },
                name: process.app.name.clone(),
                bundle_id: (!process.app.bundle_id.is_empty())
                    .then(|| process.app.bundle_id.clone()),
                pid: process.app.pid as u32,
                binary: None,
                playing: process.playing,
            }),
        }
    }
    apps.sort_by(|a, b| {
        (!a.playing, a.name.to_lowercase()).cmp(&(!b.playing, b.name.to_lowercase()))
    });
    apps
}

/// The process objects `target` taps (an app) or leaves out (system).
fn chosen(target: &Target, processes: &[Process]) -> Vec<AudioObjectID> {
    let own = std::process::id() as i32;
    let mut objects: Vec<AudioObjectID> = processes
        .iter()
        .filter(|p| match target {
            Target::App(query) => p.pid != own && p.app.matches(query),
            Target::System {
                exclude,
                exclude_bundles,
            } => {
                p.pid == own
                    || exclude.iter().any(|q| p.app.matches(q))
                    || p.bundle_listed(exclude_bundles)
            }
        })
        .map(|p| p.object)
        .collect();
    objects.sort_unstable();
    objects
}

/// Log which processes a system tap leaves out (or an app tap takes),
/// by pid, bundle id and name, each time that changes.
fn log_chosen(target: &Target, all: &[Process], objects: &[AudioObjectID]) {
    let named: Vec<String> = all
        .iter()
        .filter(|p| objects.contains(&p.object))
        .map(|p| {
            format!(
                "{} ({}, {})",
                p.pid,
                if p.app.process_bundle_id.is_empty() {
                    "no bundle id"
                } else {
                    &p.app.process_bundle_id
                },
                p.app.executable
            )
        })
        .collect();
    let what = match target {
        Target::System { .. } => "leaves out",
        Target::App(_) => "takes",
    };
    isocast_diagnostics::diagnostic!("info";
        "audio tap: {what} {} process(es): {}", named.len(), named.join(", "));
}

/// Check that `query` names a running app (or a tool playing audio); the
/// error lists the apps that have opened audio.
pub fn check_app(query: &str) -> Result<String> {
    autoreleasepool(|_| {
        let own = std::process::id() as i32;
        let all = processes()?;
        if let Some(found) = all.iter().find(|p| p.pid != own && p.app.matches(query)) {
            return Ok(found.app.name.clone());
        }
        if let Some(name) = running_app(query) {
            return Ok(name);
        }
        let mut names: Vec<String> = audio_apps_inner().into_iter().map(|a| a.name).collect();
        names.dedup();
        bail!(
            "no running app matches {query:?}; apps with audio: {}",
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            }
        )
    })
}

/// A running app matching `query` that hasn't opened audio yet.
fn running_app(query: &str) -> Option<String> {
    let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
    let apps = workspace.runningApplications();
    apps.iter()
        .map(|app| owner(app.processIdentifier()))
        .find(|o| o.matches(query))
        .map(|o| o.name)
}

/// A running tap capture. Dropping it stops the capture.
pub struct TapCapture {
    control: Sender<Event>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for TapCapture {
    fn drop(&mut self) {
        let _ = self.control.send(Event::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// What the worker thread is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    /// Processes started or stopped using audio.
    Processes,
    /// The output device, the tap's format, or the aggregate device
    /// changed: build the tap again.
    Rebuild,
    /// `coreaudiod` restarted: re-register system listeners and rebuild.
    ServiceRestarted,
    Stop,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Pending {
    processes: bool,
    rebuild: bool,
    service_restarted: bool,
    stop: bool,
}

impl Pending {
    fn record(&mut self, event: Event) {
        match event {
            Event::Processes => self.processes = true,
            Event::Rebuild => self.rebuild = true,
            Event::ServiceRestarted => {
                self.service_restarted = true;
                self.rebuild = true;
            }
            Event::Stop => self.stop = true,
        }
    }

    fn any(self) -> bool {
        self.processes || self.rebuild || self.service_restarted || self.stop
    }
}

/// Wait until `duration` elapses, coalescing incoming events into `pending`.
/// Exits immediately on `Event::Stop` or channel disconnection (setting
/// `pending.stop = true`), unlike `thread::sleep` or a single `recv_timeout`.
fn wait_coalescing(events: &Receiver<Event>, duration: Duration, pending: &mut Pending) {
    let deadline = Instant::now() + duration;
    while !pending.stop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match events.recv_timeout(remaining) {
            Ok(event) => pending.record(event),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => pending.stop = true,
        }
    }
    while !pending.stop {
        match events.try_recv() {
            Ok(event) => pending.record(event),
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => pending.stop = true,
        }
    }
}

enum UpdateError {
    /// Reading Core Audio's process list failed; keep the working tap and
    /// retry with backoff.
    Query(anyhow::Error),
    /// `AudioObjectSetPropertyData` failed; retry with backoff and rebuild if
    /// it persists.
    Apply(anyhow::Error),
}

fn update_backoff(failures: u32) -> Duration {
    UPDATE_BACKOFF_MIN
        .saturating_mul(1u32 << failures.min(5))
        .min(UPDATE_BACKOFF_MAX)
}

#[derive(Default)]
struct UpdateRetry {
    failures: u32,
    apply_failures: u32,
    retry_at: Option<Instant>,
}

impl UpdateRetry {
    fn reset(&mut self) {
        self.failures = 0;
        self.apply_failures = 0;
        self.retry_at = None;
    }

    /// Run `tap.update(target)` inside an autorelease pool. Returns `true`
    /// when persistent `SetPropertyData` errors warrant rebuilding the tap.
    fn apply(&mut self, tap: &mut Tap, target: &Target, when: &str) -> bool {
        match autoreleasepool(|_| tap.update(target)) {
            Ok(()) => {
                self.reset();
                false
            }
            Err(UpdateError::Query(error)) => {
                let delay = update_backoff(self.failures);
                self.failures = self.failures.saturating_add(1);
                self.retry_at = Some(Instant::now() + delay);
                isocast_diagnostics::diagnostic!("warn";
                    "audio tap: could not list audio processes{when} ({error:#}); \
                     keeping current filter and retrying in {} ms",
                    delay.as_millis());
                false
            }
            Err(UpdateError::Apply(error)) => {
                self.apply_failures = self.apply_failures.saturating_add(1);
                if self.apply_failures >= UPDATE_APPLY_ATTEMPTS {
                    isocast_diagnostics::diagnostic!("warn";
                        "audio tap: could not update its processes{when} after {} attempts \
                         ({error:#}); rebuilding",
                        self.apply_failures);
                    return true;
                }
                let delay = update_backoff(self.failures);
                self.failures = self.failures.saturating_add(1);
                self.retry_at = Some(Instant::now() + delay);
                isocast_diagnostics::diagnostic!("warn";
                    "audio tap: could not update its processes{when} ({error:#}); \
                     retrying in {} ms ({}/{UPDATE_APPLY_ATTEMPTS})",
                    delay.as_millis(),
                    self.apply_failures);
                false
            }
        }
    }
}

/// Where delivered audio goes, shared by every tap the capture builds.
struct Delivery {
    samples: isocast_engine::SamplesCallback,
    report_gap: Box<dyn Fn(Time, Duration) + Send + Sync>,
    stopped: Box<dyn Fn(String) + Send + Sync>,
}

/// Start capturing `target`. Returns the capture and its channel count.
pub fn capture(target: Target, sink: AudioSink) -> Result<(TapCapture, u32)> {
    if functions().is_none() {
        bail!("Core Audio process taps need macOS 14.2 or later");
    }
    // Keep `NotDetermined` allowed so opening a tap can prompt (and when
    // TCC's private preflight is unavailable); refuse an explicit denial.
    if permission() == Permission::Denied {
        bail!(
            "system audio recording permission is denied (allow access in System Settings → \
             Privacy & Security → Screen & System Audio Recording)"
        );
    }
    if let Target::App(query) = &target {
        check_app(query)?;
    }
    let delivery = Arc::new(Delivery {
        samples: sink.samples,
        report_gap: sink.report_gap,
        stopped: sink.stopped,
    });
    let (control, events) = mpsc::channel();
    let mut listeners = Listeners::new(control.clone());
    let tap = autoreleasepool(|_| Tap::start(&target, delivery.clone()))?;
    isocast_diagnostics::diagnostic!("info";
        "audio tap: started on {} at {} Hz", tap.output_name, tap.format.mSampleRate);
    listeners.watch_tap(&tap);
    let worker = std::thread::Builder::new()
        .name("isocast.audio-tap".into())
        .spawn(move || run(target, tap, delivery, events, listeners))
        .context("could not start the audio tap's thread")?;
    Ok((
        TapCapture {
            control,
            worker: Some(worker),
        },
        CHANNELS,
    ))
}

/// The worker: keeps the tap's processes current and rebuilds it when
/// the output changes, until stopped.
fn run(
    target: Target,
    mut tap: Tap,
    delivery: Arc<Delivery>,
    events: Receiver<Event>,
    mut listeners: Listeners,
) {
    let mut failures = 0u32;
    let mut update_retry = UpdateRetry::default();
    let mut pending = Pending::default();
    // Close the window between reading the initial tap's output/format and
    // registering `watch_tap` in `capture()`.
    if autoreleasepool(|_| tap.needs_rebuild()) {
        pending.rebuild = true;
    }
    loop {
        if !pending.any() {
            let now = Instant::now();
            let timeout = match update_retry.retry_at {
                Some(at) => at.saturating_duration_since(now).min(ALIVE_POLL),
                None => ALIVE_POLL,
            };
            match events.recv_timeout(timeout) {
                Ok(event) => pending.record(event),
                Err(RecvTimeoutError::Timeout) => {
                    // A device that went away doesn't always say so.
                    if !tap.alive() {
                        pending.rebuild = true;
                    } else if update_retry.retry_at.is_some_and(|at| Instant::now() >= at) {
                        update_retry.retry_at = None;
                        pending.processes = true;
                    } else {
                        continue;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => pending.stop = true,
            }
        }
        wait_coalescing(&events, Duration::ZERO, &mut pending);
        if pending.stop {
            break;
        }
        // Let a burst of output changes settle, then act once. Process
        // changes act at once: an app to leave out is heard until then.
        if pending.rebuild {
            wait_coalescing(&events, SETTLE, &mut pending);
            if pending.stop {
                break;
            }
        }
        let mut work = std::mem::take(&mut pending);
        if !work.rebuild {
            if work.processes && update_retry.apply(&mut tap, &target, "") {
                work.rebuild = true;
            }
            if !work.rebuild {
                continue;
            }
        }
        listeners.unwatch_tap();
        autoreleasepool(|_| drop(tap));
        let mut reregister = work.service_restarted;
        tap = loop {
            if reregister {
                reregister = false;
                isocast_diagnostics::diagnostic!("info";
                    "audio tap: Core Audio service restarted; re-registering listeners");
                listeners.reregister_system();
            }
            match autoreleasepool(|_| Tap::start(&target, delivery.clone())) {
                Ok(tap) => {
                    failures = 0;
                    update_retry.reset();
                    break tap;
                }
                Err(error) => {
                    failures += 1;
                    isocast_diagnostics::diagnostic!("warn";
                        "audio tap: rebuild {failures} failed: {error:#}");
                    if failures >= REBUILD_ATTEMPTS {
                        (delivery.stopped)(format!(
                            "the audio tap could not be rebuilt: {error:#}"
                        ));
                        return;
                    }
                    wait_coalescing(&events, REBUILD_BACKOFF, &mut pending);
                    if pending.stop {
                        return;
                    }
                    if pending.service_restarted {
                        pending.service_restarted = false;
                        reregister = true;
                    }
                    // The next `Tap::start` reads fresh state, so queued
                    // process/rebuild notifications are subsumed by it.
                    pending.processes = false;
                    pending.rebuild = false;
                }
            }
        };
        listeners.watch_tap(&tap);
        isocast_diagnostics::diagnostic!("info";
            "audio tap: rebuilt on {} at {} Hz", tap.output_name, tap.format.mSampleRate);
        // Apply any process change that landed while rebuilding right away,
        // before waiting for the settle window, then settle and re-check
        // output, format, and liveness unconditionally.
        if update_retry.apply(&mut tap, &target, " after a rebuild") {
            pending.rebuild = true;
        }
        let mut settled = Pending::default();
        wait_coalescing(&events, SETTLE, &mut settled);
        if settled.stop {
            break;
        }
        if settled.service_restarted {
            pending.service_restarted = true;
            pending.rebuild = true;
            continue;
        }
        if settled.processes && update_retry.apply(&mut tap, &target, " after a rebuild") {
            pending.rebuild = true;
        }
        if autoreleasepool(|_| tap.needs_rebuild()) {
            pending.rebuild = true;
        }
    }
    listeners.unwatch_tap();
    autoreleasepool(|_| drop(tap));
}

/// Active listener senders keyed by a non-zero integer token passed as Core
/// Audio's `inClientData` (never dereferenced). `AudioObjectRemovePropertyListener`
/// does not guarantee an in-flight callback has returned, so removing the
/// token *after* unregistering avoids both use-after-free and leaking senders.
static LISTENER_SENDERS: Mutex<Vec<(usize, Sender<Event>)>> = Mutex::new(Vec::new());
static NEXT_LISTENER_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Clone, Copy)]
struct WatchedTap {
    tap: AudioObjectID,
    aggregate: AudioObjectID,
    stream: AudioObjectID,
}

/// Core Audio property listeners that tell the worker what changed.
/// Unregisters every watched property and releases its sender on `Drop`.
struct Listeners {
    id: usize,
    watched: Option<WatchedTap>,
}

const SYSTEM_EVENTS: [u32; 3] = [
    kAudioHardwarePropertyProcessObjectList,
    kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyServiceRestarted,
];

impl Listeners {
    fn new(control: Sender<Event>) -> Self {
        let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        LISTENER_SENDERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, control));
        let this = Listeners { id, watched: None };
        this.add_system();
        this
    }

    fn token(&self) -> *mut c_void {
        ptr::without_provenance_mut(self.id)
    }

    fn add_system(&self) {
        for selector in SYSTEM_EVENTS {
            self.add(kAudioObjectSystemObject as AudioObjectID, selector);
        }
    }

    fn remove_system(&self) {
        for selector in SYSTEM_EVENTS {
            self.drop_listener(kAudioObjectSystemObject as AudioObjectID, selector);
        }
    }

    fn reregister_system(&self) {
        self.remove_system();
        self.add_system();
    }

    fn add(&self, object: AudioObjectID, selector: u32) {
        let address = address(selector, kAudioObjectPropertyScopeGlobal);
        // SAFETY: `self.token()` is an opaque integer key, never dereferenced,
        // and `changed` looks it up in `LISTENER_SENDERS` (already populated).
        let status = unsafe {
            AudioObjectAddPropertyListener(
                object,
                NonNull::from(&address),
                Some(changed),
                self.token(),
            )
        };
        if status != 0 {
            isocast_diagnostics::diagnostic!(
                "warn";
                "audio tap: could not watch property {selector:#010x} on object {object} \
                 (Core Audio error {status})"
            );
        }
    }

    fn drop_listener(&self, object: AudioObjectID, selector: u32) {
        let address = address(selector, kAudioObjectPropertyScopeGlobal);
        // SAFETY: matches the `(changed, self.token())` registered in `add`.
        let status = unsafe {
            AudioObjectRemovePropertyListener(
                object,
                NonNull::from(&address),
                Some(changed),
                self.token(),
            )
        };
        if status != 0 && status != kAudioHardwareBadObjectError {
            isocast_diagnostics::debug!(
                "audio tap: removing listener {selector:#010x} on object {object} returned {status}"
            );
        }
    }

    fn watch_tap(&mut self, tap: &Tap) {
        self.unwatch_tap();
        let watched = WatchedTap {
            tap: tap.tap,
            aggregate: tap.aggregate,
            stream: tap.stream,
        };
        self.add(watched.tap, kAudioTapPropertyFormat);
        self.add(watched.aggregate, kAudioDevicePropertyNominalSampleRate);
        self.add(watched.aggregate, kAudioDevicePropertyDeviceIsAlive);
        if watched.stream != 0 {
            self.add(watched.stream, kAudioStreamPropertyVirtualFormat);
        }
        self.watched = Some(watched);
    }

    fn unwatch_tap(&mut self) {
        let Some(watched) = self.watched.take() else {
            return;
        };
        if watched.stream != 0 {
            self.drop_listener(watched.stream, kAudioStreamPropertyVirtualFormat);
        }
        self.drop_listener(watched.aggregate, kAudioDevicePropertyDeviceIsAlive);
        self.drop_listener(watched.aggregate, kAudioDevicePropertyNominalSampleRate);
        self.drop_listener(watched.tap, kAudioTapPropertyFormat);
    }
}

impl Drop for Listeners {
    fn drop(&mut self) {
        // Unregister without holding `LISTENER_SENDERS` so a synchronous
        // callback cannot deadlock, then drop the sender entry.
        self.unwatch_tap();
        self.remove_system();
        LISTENER_SENDERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.id);
    }
}

/// A Core Audio property listener: tell the worker. Runs on Core Audio's
/// non-RT HAL notification thread (none of our watched selectors are
/// `DeviceIsRunning` or `ProcessorOverload`).
unsafe extern "C-unwind" fn changed(
    _object: AudioObjectID,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    context: *mut c_void,
) -> i32 {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let key = context.addr();
        let sender = LISTENER_SENDERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find_map(|(id, tx)| (*id == key).then(|| tx.clone()));
        let Some(control) = sender else {
            return;
        };
        // SAFETY: Core Audio passes `count` valid addresses for this call.
        let addresses = unsafe { slice::from_raw_parts(addresses.as_ptr(), count as usize) };
        for address in addresses {
            let event = if address.mSelector == kAudioHardwarePropertyProcessObjectList {
                Event::Processes
            } else if address.mSelector == kAudioHardwarePropertyServiceRestarted {
                Event::ServiceRestarted
            } else {
                Event::Rebuild
            };
            let _ = control.send(event);
        }
    }));
    0
}

/// One tap, its aggregate device and the IOProc reading it.
struct Tap {
    tap: AudioObjectID,
    aggregate: AudioObjectID,
    stream: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    description: Retained<CATapDescription>,
    /// The process objects in the description, sorted.
    processes: Vec<AudioObjectID>,
    /// The tap's own format and the aggregate input stream's virtual format,
    /// stored and compared separately so an expected difference between the
    /// two never causes a rebuild loop.
    tap_format: AudioStreamBasicDescription,
    stream_format: Option<AudioStreamBasicDescription>,
    nominal_rate: Option<f64>,
    /// The format `reader` was configured for (`stream_format` when present,
    /// else `tap_format`).
    format: AudioStreamBasicDescription,
    output_name: String,
    /// The system output's UID when the tap was built.
    output_uid: Option<String>,
    /// What the IOProc uses; boxed so its address stays put.
    reader: *mut Reader,
}

// SAFETY: Core Audio objects may be used from any thread; the reader is
// only touched by the IOProc until it's stopped, then freed by drop.
unsafe impl Send for Tap {}

impl Tap {
    fn start(target: &Target, delivery: Arc<Delivery>) -> Result<Self> {
        let functions = functions().context("Core Audio process taps need macOS 14.2")?;
        let all = processes()?;
        let processes = chosen(target, &all);
        log_chosen(target, &all, &processes);
        let description = describe(target, &processes);
        let mut tap: AudioObjectID = 0;
        let status = unsafe { (functions.create)(Retained::as_ptr(&description), &mut tap) };
        if status != 0 || tap == 0 {
            bail!(
                "could not create an audio tap (Core Audio error {status}{})",
                permission_hint(status)
            );
        }
        // Built step by step; drop undoes whatever was made.
        let mut this = Tap {
            tap,
            aggregate: 0,
            stream: 0,
            proc_id: None,
            description,
            processes,
            tap_format: zero_format(),
            stream_format: None,
            nominal_rate: None,
            format: zero_format(),
            output_name: String::new(),
            output_uid: None,
            reader: ptr::null_mut(),
        };
        let tap_uid = string_property(tap, kAudioTapPropertyUID).context("the tap has no UID")?;
        this.tap_format = property::<AudioStreamBasicDescription>(
            tap,
            kAudioTapPropertyFormat,
            kAudioObjectPropertyScopeGlobal,
        )
        .context("the tap has no format")?;
        this.format = this.tap_format;
        // The output it follows, for the log and to notice a change made
        // while it was being built.
        let output = default_output();
        this.output_uid = output.and_then(|o| string_property(o, kAudioDevicePropertyDeviceUID));
        this.output_name = output.map_or_else(|| "no output".into(), crate::output::device_name);
        this.aggregate = aggregate(&tap_uid)?;
        let (stream_words, stream_len) = property_bytes(
            this.aggregate,
            kAudioDevicePropertyStreams,
            kAudioObjectPropertyScopeInput,
        )
        .map_err(|status| {
            anyhow!("could not list the tap device's input streams (Core Audio error {status})")
        })?;
        let inputs = aligned_bytes(&stream_words, stream_len).as_chunks::<4>().0;
        if inputs.len() != 1 {
            bail!(
                "the tap's device has {} input streams, not one",
                inputs.len()
            );
        }
        this.stream = AudioObjectID::from_ne_bytes(inputs[0]);
        // The IOProc gets the tap as the aggregate device's only input
        // stream; read the format it says it delivers.
        this.stream_format = stream_format(this.stream);
        if let Some(format) = this.stream_format {
            this.format = format;
        }
        this.nominal_rate = nominal_sample_rate(this.aggregate);
        let reader = Reader::new(this.format, delivery)?;
        this.reader = Box::into_raw(Box::new(reader));
        let mut proc_id: AudioDeviceIOProcID = None;
        check(
            unsafe {
                AudioDeviceCreateIOProcID(
                    this.aggregate,
                    Some(io_proc),
                    this.reader.cast(),
                    NonNull::from(&mut proc_id),
                )
            },
            "attach to the tap's device",
        )?;
        this.proc_id = proc_id;
        check(
            unsafe { AudioDeviceStart(this.aggregate, this.proc_id) },
            "start the tap's device",
        )?;
        Ok(this)
    }

    /// Point the tap at the processes `target` names now, if they changed.
    /// Leaves `self.processes` and `self.description` untouched on error.
    fn update(&mut self, target: &Target) -> std::result::Result<(), UpdateError> {
        let all = processes().map_err(UpdateError::Query)?;
        let processes = chosen(target, &all);
        if processes == self.processes {
            return Ok(());
        }
        let description = describe(target, &processes);
        // The tap keeps its UUID, so the aggregate device stays attached.
        unsafe { description.setUUID(&self.description.UUID()) };
        let pointer = Retained::as_ptr(&description);
        let status = unsafe {
            AudioObjectSetPropertyData(
                self.tap,
                NonNull::from(&address(
                    kAudioTapPropertyDescription,
                    kAudioObjectPropertyScopeGlobal,
                )),
                0,
                ptr::null(),
                size_of::<*const CATapDescription>() as u32,
                NonNull::from(&pointer).cast(),
            )
        };
        check(status, "change the tap's processes").map_err(UpdateError::Apply)?;
        log_chosen(target, &all, &processes);
        self.description = description;
        self.processes = processes;
        Ok(())
    }

    /// Whether the system output is no longer the one the tap was built on.
    fn output_moved(&self) -> bool {
        let now = default_output().and_then(|o| string_property(o, kAudioDevicePropertyDeviceUID));
        now != self.output_uid
    }

    /// Whether the tap's format, the aggregate stream's virtual format, or
    /// the aggregate's nominal sample rate changed since `start`.
    fn format_changed(&self) -> bool {
        let tap_now = property::<AudioStreamBasicDescription>(
            self.tap,
            kAudioTapPropertyFormat,
            kAudioObjectPropertyScopeGlobal,
        );
        if tap_now.is_none_or(|now| !same_format(now, self.tap_format)) {
            return true;
        }
        match (self.stream_format, stream_format(self.stream)) {
            (Some(was), Some(now)) if !same_format(was, now) => return true,
            (Some(_), None) => return true,
            // If the stream format only appeared after `AudioDeviceStart`,
            // rebuild only when it differs from the format `reader` uses.
            (None, Some(now)) if !same_format(now, self.format) => return true,
            _ => {}
        }
        matches!(
            (self.nominal_rate, nominal_sample_rate(self.aggregate)),
            (Some(was), Some(now))
                if now.to_bits() != was.to_bits()
                    && now.to_bits() != self.format.mSampleRate.to_bits()
        )
    }

    fn needs_rebuild(&self) -> bool {
        self.output_moved() || self.format_changed() || !self.alive()
    }

    /// Whether the aggregate device still runs.
    fn alive(&self) -> bool {
        property::<u32>(
            self.aggregate,
            kAudioDevicePropertyDeviceIsAlive,
            kAudioObjectPropertyScopeGlobal,
        )
        .is_some_and(|alive| alive != 0)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            if self.proc_id.is_some() {
                // From a thread other than the IOProc's, this waits until
                // the IOProc has returned for the last time.
                AudioDeviceStop(self.aggregate, self.proc_id);
                AudioDeviceDestroyIOProcID(self.aggregate, self.proc_id);
            }
            if self.aggregate != 0 {
                AudioHardwareDestroyAggregateDevice(self.aggregate);
            }
            if let Some(functions) = functions() {
                (functions.destroy)(self.tap);
            }
            if !self.reader.is_null() {
                drop(Box::from_raw(self.reader));
            }
        }
    }
}

/// The virtual format of an input stream, when it reports a positive rate.
fn stream_format(stream: AudioObjectID) -> Option<AudioStreamBasicDescription> {
    if stream == 0 {
        return None;
    }
    property::<AudioStreamBasicDescription>(
        stream,
        kAudioStreamPropertyVirtualFormat,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|f| f.mSampleRate.is_finite() && f.mSampleRate > 0.0)
}

fn nominal_sample_rate(device: AudioObjectID) -> Option<f64> {
    property::<f64>(
        device,
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|r| r.is_finite() && *r > 0.0)
}

/// Compare two ASBDs, ignoring `mReserved` and comparing sample-rate bits so
/// a non-finite value cannot compare unequal to itself.
fn same_format(a: AudioStreamBasicDescription, b: AudioStreamBasicDescription) -> bool {
    a.mSampleRate.to_bits() == b.mSampleRate.to_bits()
        && a.mFormatID == b.mFormatID
        && a.mFormatFlags == b.mFormatFlags
        && a.mBytesPerPacket == b.mBytesPerPacket
        && a.mFramesPerPacket == b.mFramesPerPacket
        && a.mBytesPerFrame == b.mBytesPerFrame
        && a.mChannelsPerFrame == b.mChannelsPerFrame
        && a.mBitsPerChannel == b.mBitsPerChannel
}

fn zero_format() -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: 0.0,
        mFormatID: 0,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: 0,
        mBytesPerFrame: 0,
        mChannelsPerFrame: 0,
        mBitsPerChannel: 0,
        mReserved: 0,
    }
}

/// A tap description for `target` with these process objects.
fn describe(target: &Target, processes: &[AudioObjectID]) -> Retained<CATapDescription> {
    let numbers: Vec<Retained<NSNumber>> =
        processes.iter().map(|&p| NSNumber::new_u32(p)).collect();
    let list = NSArray::from_retained_slice(&numbers);
    let description = unsafe {
        match target {
            Target::System { .. } => CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &list,
            ),
            Target::App(_) => {
                CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &list)
            }
        }
    };
    unsafe {
        description.setName(&NSString::from_str("Isocast audio capture"));
        // Only this process sees it; it goes away with the process.
        description.setPrivate(true);
    }
    description
}

/// A private aggregate device holding only the tap. No sub-device: an
/// output device that has inputs too (AirPods, most USB interfaces) would
/// bring its microphone streams into the aggregate, opening the
/// microphone (its permission and indicator) and putting its sound before
/// the tap's.
fn aggregate(tap_uid: &str) -> Result<AudioObjectID> {
    let key = |k: &CStr| NSString::from_str(k.to_str().unwrap_or_default());
    let uid = format!("{DEVICE_PREFIX}{}", uuid());
    // AudioHardware.h specifies CFNumber (0/1), not CFBoolean, for these keys.
    let yes = NSNumber::new_i32(1);
    let no = NSNumber::new_i32(0);
    let tap = NSDictionary::<NSString, AnyObject>::from_slices(
        &[
            &*key(kAudioSubTapUIDKey),
            &*key(kAudioSubTapDriftCompensationKey),
        ],
        &[NSString::from_str(tap_uid).as_ref(), yes.as_ref()],
    );
    let taps = NSArray::from_retained_slice(&[tap]);
    let name = NSString::from_str("Isocast audio capture");
    let uid = NSString::from_str(&uid);
    let keys = [
        key(kAudioAggregateDeviceNameKey),
        key(kAudioAggregateDeviceUIDKey),
        key(kAudioAggregateDeviceIsPrivateKey),
        key(kAudioAggregateDeviceIsStackedKey),
        key(kAudioAggregateDeviceTapAutoStartKey),
        key(kAudioAggregateDeviceTapListKey),
    ];
    let values: [&AnyObject; 6] = [
        name.as_ref(),
        uid.as_ref(),
        yes.as_ref(),
        no.as_ref(),
        yes.as_ref(),
        taps.as_ref(),
    ];
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let description = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &values);
    // SAFETY: NSDictionary is toll-free bridged with CFDictionary.
    let dictionary = unsafe { &*(Retained::as_ptr(&description).cast::<CFDictionary>()) };
    let mut device: AudioObjectID = 0;
    check(
        unsafe { AudioHardwareCreateAggregateDevice(dictionary, NonNull::from(&mut device)) },
        "create the tap's aggregate device",
    )?;
    Ok(device)
}

/// The UID prefix of the aggregate devices taps are read through.
const DEVICE_PREFIX: &str = "dev.isocast.tap.";

/// Whether a device UID is one of this process's tap devices.
pub(crate) fn is_ours(uid: &str) -> bool {
    uid.starts_with(DEVICE_PREFIX)
}

fn uuid() -> String {
    objc2_foundation::NSUUID::new().UUIDString().to_string()
}

fn check(status: i32, what: &str) -> Result<()> {
    match status {
        0 => Ok(()),
        status => Err(anyhow!("could not {what} (Core Audio error {status})")),
    }
}

/// What a refused tap most likely means.
fn permission_hint(status: i32) -> &'static str {
    // 'nope' and kAudioHardwareIllegalOperationError ('nope') /
    // kAudioDevicePermissionsError ('!hog').
    if status == 0x6e6f7065 || status == 0x21686f67 {
        "; System Audio Recording may not be allowed: System Settings → Privacy & Security → \
         Screen & System Audio Recording"
    } else {
        ""
    }
}

/// A Darwin Mach semaphore created eagerly off the real-time thread so
/// `signal()` is a single wait-free kernel trap with no allocation or lazy
/// port creation.
///
/// `mach2` 0.6.0 misdeclares `semaphore_signal`, `semaphore_wait`, and
/// `semaphore_destroy` as taking `*mut semaphore_t` instead of `semaphore_t`
/// by value (`<mach/semaphore.h>`, `<mach/task.h>`), so those three are
/// declared directly against `libSystem` using `mach2`'s types.
struct MachSemaphore {
    port: mach2::mach_types::semaphore_t,
}

unsafe extern "C" {
    fn semaphore_signal(
        semaphore: mach2::mach_types::semaphore_t,
    ) -> mach2::kern_return::kern_return_t;
    fn semaphore_wait(
        semaphore: mach2::mach_types::semaphore_t,
    ) -> mach2::kern_return::kern_return_t;
    fn semaphore_destroy(
        task: mach2::mach_types::task_t,
        semaphore: mach2::mach_types::semaphore_t,
    ) -> mach2::kern_return::kern_return_t;
}

impl MachSemaphore {
    fn new() -> Result<Self> {
        let mut port: mach2::mach_types::semaphore_t = 0;
        // SAFETY: creates a FIFO semaphore owned by this task into `port`.
        let kr = unsafe {
            mach2::semaphore::semaphore_create(
                mach2::traps::mach_task_self(),
                &raw mut port,
                mach2::sync_policy::SYNC_POLICY_FIFO,
                0,
            )
        };
        if kr != mach2::kern_return::KERN_SUCCESS || port == 0 {
            bail!("could not create an audio tap wake semaphore (Mach error {kr})");
        }
        Ok(Self { port })
    }

    fn signal(&self) {
        // SAFETY: `self.port` stays valid until `Drop` (after IOProc stop and
        // drain-worker join).
        unsafe {
            let _ = semaphore_signal(self.port);
        }
    }

    fn wait(&self) -> bool {
        loop {
            // SAFETY: `self.port` stays valid until `Drop`.
            let kr = unsafe { semaphore_wait(self.port) };
            if kr == mach2::kern_return::KERN_SUCCESS {
                return true;
            }
            if kr != mach2::kern_return::KERN_ABORTED {
                return false;
            }
        }
    }
}

impl Drop for MachSemaphore {
    fn drop(&mut self) {
        // SAFETY: destroyed only after `AudioDeviceStop` and joining the drain
        // worker, so no thread can still signal or wait on `self.port`.
        unsafe {
            let _ = semaphore_destroy(mach2::traps::mach_task_self(), self.port);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ChunkMeta {
    host_time: u64,
    sample_time: f64,
    sample_time_valid: bool,
    frames: u32,
    offset: u32,
    /// Frames dropped by ring overruns immediately before this chunk.
    dropped_before: u64,
}

/// Bounded, pre-allocated, lock-free single-producer / single-consumer ring
/// carrying interleaved stereo `f32` chunks from `io_proc` to the drain worker.
struct TapRing {
    meta: Box<[UnsafeCell<ChunkMeta>]>,
    chunk_cap: usize,
    samples: NonNull<f32>,
    sample_cap: usize,
    chunk_write: AtomicU64,
    chunk_read: AtomicU64,
    sample_write: AtomicU64,
    sample_read: AtomicU64,
    /// Total chunks dropped because the ring was full.
    overruns: AtomicU64,
    /// Frames dropped since the last successful push (producer-only).
    dropped_frames: AtomicU64,
    /// Coalesces `semaphore_signal` calls so the RT thread skips the trap when
    /// a wakeup is already pending; modified only via `AcqRel` `swap`.
    wake_pending: AtomicBool,
    stop: AtomicBool,
    failed: AtomicBool,
    wake: MachSemaphore,
}

// SAFETY: `push_stereo` is called strictly by the single producer (`Reader` on
// `io_proc`) and `pop` strictly by the single drain worker; `chunk_write`,
// `chunk_read`, and `sample_read` synchronize disjoint regions with
// `Acquire`/`Release`, and `samples` is freed in `Drop` after both stop.
unsafe impl Send for TapRing {}
unsafe impl Sync for TapRing {}

impl TapRing {
    fn with_capacity(chunk_cap: usize, sample_cap: usize) -> Result<Self> {
        assert!(chunk_cap.is_power_of_two());
        assert!(sample_cap.is_power_of_two() && (2..=u32::MAX as usize).contains(&sample_cap));
        let wake = MachSemaphore::new()?;
        let meta = (0..chunk_cap)
            .map(|_| UnsafeCell::new(ChunkMeta::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let boxed = vec![0.0f32; sample_cap].into_boxed_slice();
        let samples = NonNull::new(Box::into_raw(boxed).cast::<f32>()).expect("non-null");
        Ok(Self {
            meta,
            chunk_cap,
            samples,
            sample_cap,
            chunk_write: AtomicU64::new(0),
            chunk_read: AtomicU64::new(0),
            sample_write: AtomicU64::new(0),
            sample_read: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            wake_pending: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            wake,
        })
    }

    fn notify(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            self.wake.signal();
        }
    }

    /// Producer-only, wait-free, zero-allocation push from `io_proc`.
    fn push_stereo(
        &self,
        buffers: &[AudioBuffer],
        channels: usize,
        planar: bool,
        host_time: u64,
        sample_time: f64,
        sample_time_valid: bool,
    ) -> bool {
        let frames = stereo_frames(buffers, channels, planar);
        if frames == 0 {
            return true;
        }
        let needed = frames.saturating_mul(2);
        let cw = self.chunk_write.load(Ordering::Relaxed);
        let cr = self.chunk_read.load(Ordering::Acquire);
        let sw = self.sample_write.load(Ordering::Relaxed);
        let sr = self.sample_read.load(Ordering::Acquire);
        if cw - cr >= self.chunk_cap as u64 || needed as u64 > (self.sample_cap as u64) - (sw - sr)
        {
            self.overruns.fetch_add(1, Ordering::Relaxed);
            self.dropped_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
            self.notify();
            return false;
        }
        let start = (sw as usize) & (self.sample_cap - 1);
        let first_len = needed.min(self.sample_cap - start);
        let second_len = needed - first_len;
        let first_frames = first_len / 2;
        // SAFETY: `(sw - sr) + needed <= sample_cap` and `sr` was loaded with
        // `Acquire` after the consumer finished reading `[..sr)`, so both
        // slices are disjoint from each other and from the consumer. `start`,
        // `first_len`, and `second_len` are even (whole stereo frames).
        unsafe {
            let first = slice::from_raw_parts_mut(self.samples.as_ptr().add(start), first_len);
            write_stereo_range(buffers, channels, planar, 0, first);
            if second_len > 0 {
                let second = slice::from_raw_parts_mut(self.samples.as_ptr(), second_len);
                write_stereo_range(buffers, channels, planar, first_frames, second);
            }
            let dropped_before = self.dropped_frames.swap(0, Ordering::Relaxed);
            self.meta[(cw as usize) & (self.chunk_cap - 1)]
                .get()
                .write(ChunkMeta {
                    host_time,
                    sample_time,
                    sample_time_valid,
                    frames: frames as u32,
                    offset: start as u32,
                    dropped_before,
                });
        }
        self.sample_write
            .store(sw + needed as u64, Ordering::Relaxed);
        self.chunk_write.store(cw + 1, Ordering::Release);
        self.notify();
        true
    }

    /// Consumer-only pop into `out` (reusing `out`'s allocation).
    fn pop(&self, out: &mut Vec<f32>) -> Option<ChunkMeta> {
        let cr = self.chunk_read.load(Ordering::Relaxed);
        let cw = self.chunk_write.load(Ordering::Acquire);
        if cr == cw {
            return None;
        }
        // SAFETY: `cr < cw` and `cw` was loaded with `Acquire` after the
        // producer finished writing both `meta` and the chunk's samples.
        let meta = unsafe { self.meta[(cr as usize) & (self.chunk_cap - 1)].get().read() };
        let needed = meta.frames as usize * 2;
        let start = meta.offset as usize;
        let first_len = needed.min(self.sample_cap - start);
        let second_len = needed - first_len;
        out.clear();
        out.reserve(needed);
        unsafe {
            out.extend_from_slice(slice::from_raw_parts(
                self.samples.as_ptr().add(start),
                first_len,
            ));
            if second_len > 0 {
                out.extend_from_slice(slice::from_raw_parts(self.samples.as_ptr(), second_len));
            }
        }
        let sr = self.sample_read.load(Ordering::Relaxed);
        self.sample_read
            .store(sr + needed as u64, Ordering::Release);
        self.chunk_read.store(cr + 1, Ordering::Release);
        Some(meta)
    }
}

impl Drop for TapRing {
    fn drop(&mut self) {
        // SAFETY: allocated from `Box<[f32]>` of length `self.sample_cap`.
        unsafe {
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                self.samples.as_ptr(),
                self.sample_cap,
            )));
        }
    }
}

/// Reads the tap's buffers on Core Audio's real-time thread into a lock-free
/// SPSC ring; a `USER_INTERACTIVE` drain worker stamps, resamples, reports
/// gaps, and delivers them off the real-time thread.
struct Reader {
    ring: Arc<TapRing>,
    channels: usize,
    planar: bool,
    worker: Option<JoinHandle<()>>,
}

impl Reader {
    fn new(format: AudioStreamBasicDescription, delivery: Arc<Delivery>) -> Result<Self> {
        let float = format.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        if format.mFormatID != kAudioFormatLinearPCM || !float || format.mBitsPerChannel != 32 {
            bail!(
                "the tap delivers an unsupported format ({}-bit, float: {float})",
                format.mBitsPerChannel
            );
        }
        let big_endian = format.mFormatFlags & kAudioFormatFlagIsBigEndian != 0;
        if big_endian != cfg!(target_endian = "big") {
            bail!("the tap delivers non-native-endian audio (big-endian: {big_endian})");
        }
        if !format.mSampleRate.is_finite()
            || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&format.mSampleRate)
        {
            bail!(
                "the tap delivers an unsupported sample rate ({} Hz)",
                format.mSampleRate
            );
        }
        if format.mChannelsPerFrame == 0 {
            bail!("the tap delivers 0 audio channels");
        }
        let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
        let expected_stride = if planar {
            size_of::<f32>() as u32
        } else {
            format
                .mChannelsPerFrame
                .checked_mul(size_of::<f32>() as u32)
                .context("the tap's channel count overflows")?
        };
        if format.mBytesPerFrame != 0 && format.mBytesPerFrame != expected_stride {
            bail!(
                "the tap delivers an unsupported stride ({} bytes/frame, expected {expected_stride})",
                format.mBytesPerFrame
            );
        }
        let resampler = if format.mSampleRate == f64::from(SAMPLE_RATE) {
            None
        } else {
            Some(Resampler::new(format.mSampleRate)?)
        };
        let ring = Arc::new(TapRing::with_capacity(RING_CHUNKS, RING_SAMPLES)?);
        let worker_ring = ring.clone();
        let mut processor = Processor {
            delivery,
            rate: format.mSampleRate,
            resampler,
            expected_sample_time: None,
            last_end: None,
            pending_dropped: 0,
            failed: false,
            invalid_pts: (None, 0),
        };
        let worker = std::thread::Builder::new()
            .name("isocast.audio-tap-drain".into())
            .spawn(move || {
                // SAFETY: sets only this drain worker's own QoS class.
                unsafe {
                    libc::pthread_set_qos_class_self_np(
                        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                        0,
                    );
                }
                drain_loop(&worker_ring, &mut processor);
            })
            .context("could not start the audio tap's drain thread")?;
        Ok(Reader {
            ring,
            channels: format.mChannelsPerFrame as usize,
            planar,
            worker: Some(worker),
        })
    }

    /// Real-time entry point called by `io_proc`: zero allocation, zero locks.
    fn read(&mut self, list: NonNull<AudioBufferList>, time: &AudioTimeStamp) {
        if self.ring.failed.load(Ordering::Relaxed)
            || !time.mFlags.contains(AudioTimeStampFlags::HostTimeValid)
        {
            return;
        }
        // SAFETY: Core Audio guarantees `list` is valid for `mNumberBuffers`
        // entries during this `io_proc` invocation; `audio_buffers` reads
        // through raw pointers without forming `&AudioBufferList`.
        let buffers = unsafe { audio_buffers(list.as_ptr(), None) };
        let sample_time_valid = time.mFlags.contains(AudioTimeStampFlags::SampleTimeValid)
            && time.mSampleTime.is_finite();
        self.ring.push_stereo(
            buffers,
            self.channels,
            self.planar,
            time.mHostTime,
            time.mSampleTime,
            sample_time_valid,
        );
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // `Tap::drop` stops and destroys the IOProc before dropping `Reader`.
        // Join the drain worker before `self.ring` (and its MachSemaphore) is
        // dropped and destroyed.
        self.ring.stop.store(true, Ordering::Release);
        self.ring.notify();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let overruns = self.ring.overruns.load(Ordering::Relaxed);
        if overruns > 0 {
            isocast_diagnostics::diagnostic!(
                "warn";
                "audio tap: dropped {overruns} buffer(s) due to ring overruns"
            );
        }
    }
}

/// Non-RT consumer for `TapRing`: converts host timestamps, detects gaps,
/// resamples to 48 kHz when needed, and delivers to `AudioSink`.
struct Processor {
    delivery: Arc<Delivery>,
    rate: f64,
    resampler: Option<Resampler>,
    expected_sample_time: Option<f64>,
    last_end: Option<Time>,
    pending_dropped: u64,
    failed: bool,
    invalid_pts: (Option<Instant>, u64),
}

fn drain_loop(ring: &TapRing, processor: &mut Processor) {
    let mut scratch = Vec::new();
    loop {
        // Clear via `AcqRel` swap before draining: any `notify()` ordered
        // before this swap synchronizes its `chunk_write`/`stop` store to us;
        // the first `notify()` ordered after it reads `false` and signals.
        ring.wake_pending.swap(false, Ordering::AcqRel);
        while let Some(meta) = ring.pop(&mut scratch) {
            processor.process(meta, &scratch, &ring.failed);
        }
        if ring.stop.load(Ordering::Acquire) {
            while let Some(meta) = ring.pop(&mut scratch) {
                processor.process(meta, &scratch, &ring.failed);
            }
            break;
        }
        if !ring.wake.wait() {
            break;
        }
    }
}

impl Processor {
    fn process(&mut self, meta: ChunkMeta, samples: &[f32], ring_failed: &AtomicBool) {
        if self.failed {
            return;
        }
        let Some(at) =
            try_from_cm_time(unsafe { CMClock::make_host_time_from_system_units(meta.host_time) })
        else {
            self.pending_dropped = self
                .pending_dropped
                .saturating_add(meta.dropped_before)
                .saturating_add(u64::from(meta.frames));
            self.invalid_pts.1 += 1;
            if self
                .invalid_pts
                .0
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            {
                isocast_diagnostics::output::deferred(
                    "warn",
                    module_path!(),
                    format!(
                        "audio tap: skipped {} buffer(s) with invalid host timestamps",
                        self.invalid_pts.1
                    ),
                );
                self.invalid_pts = (Some(Instant::now()), 0);
            }
            return;
        };

        let dropped = self.pending_dropped.saturating_add(meta.dropped_before);
        self.pending_dropped = 0;
        let mut gap = if dropped > 0 {
            frames_duration(dropped as f64, self.rate)
        } else {
            Duration::ZERO
        };
        let mut discontinuity = dropped > 0;
        // 2 ms matches the engine's audio-jitter threshold for sample-time
        // jumps; without a valid sample time, use a wider 20 ms host-time
        // threshold so ordinary host-time jitter does not trigger resets.
        let sample_threshold = (self.rate * 0.002).max(1.0);
        if meta.sample_time_valid {
            if let Some(expected) = self.expected_sample_time {
                let delta = meta.sample_time - expected;
                if !delta.is_finite() || delta < -sample_threshold {
                    discontinuity = true;
                } else if delta > sample_threshold {
                    discontinuity = true;
                    let mut sample_gap = frames_duration(delta, self.rate);
                    if let Some(end) = self.last_end {
                        // Cap against elapsed host time so a sample-counter
                        // reset cannot report a bogus multi-hour hole.
                        let host_gap = at.saturating_since(end);
                        if host_gap.is_zero() {
                            sample_gap = Duration::ZERO;
                        } else {
                            sample_gap =
                                sample_gap.min(host_gap.saturating_add(Duration::from_millis(10)));
                        }
                    }
                    gap = gap.max(sample_gap);
                }
            }
        } else if let Some(end) = self.last_end {
            const HOST_GAP_THRESHOLD: Duration = Duration::from_millis(20);
            let forward = at.saturating_since(end);
            let backward = end.saturating_since(at);
            if forward > HOST_GAP_THRESHOLD {
                discontinuity = true;
                gap = gap.max(forward);
            } else if backward > HOST_GAP_THRESHOLD {
                discontinuity = true;
            }
        }
        self.expected_sample_time = meta
            .sample_time_valid
            .then_some(meta.sample_time + f64::from(meta.frames));
        let chunk_ns = frames_duration(f64::from(meta.frames), self.rate)
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        self.last_end = Some(Time::from_nanos(at.as_nanos().saturating_add(chunk_ns)));

        if discontinuity && let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        if !gap.is_zero() {
            (self.delivery.report_gap)(at, gap);
        }
        match &mut self.resampler {
            None => (self.delivery.samples)(samples, at),
            Some(resampler) => match resampler.convert(samples, at) {
                Ok(Some((converted, out_at))) => (self.delivery.samples)(converted, out_at),
                Ok(None) => {}
                Err(error) => {
                    self.failed = true;
                    ring_failed.store(true, Ordering::Relaxed);
                    (self.delivery.stopped)(format!("{error:#} (at {} Hz)", self.rate));
                }
            },
        }
    }
}

fn frames_duration(frames: f64, rate: f64) -> Duration {
    if !frames.is_finite() || frames <= 0.0 || !rate.is_finite() || rate <= 0.0 {
        return Duration::ZERO;
    }
    let nanos = (frames / rate * 1e9).round();
    if !nanos.is_finite() || nanos <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_nanos(nanos as u64)
}

fn buffer_f32(buffer: &AudioBuffer) -> &[f32] {
    let ptr = buffer.mData.cast::<f32>();
    if ptr.is_null() || !ptr.is_aligned() {
        return &[];
    }
    // SAFETY: Core Audio provides `mDataByteSize` valid bytes for the duration
    // of `io_proc`, and `ptr` is non-null and aligned for `f32`.
    unsafe { slice::from_raw_parts(ptr, buffer.mDataByteSize as usize / size_of::<f32>()) }
}

fn stereo_frames(buffers: &[AudioBuffer], channels: usize, planar: bool) -> usize {
    if planar {
        let left = buffers.first().map(buffer_f32).unwrap_or_default();
        let right = buffers.get(1).map(buffer_f32).unwrap_or(left);
        left.len().min(right.len())
    } else {
        let Some(buffer) = buffers.first() else {
            return 0;
        };
        let stride = match buffer.mNumberChannels as usize {
            0 => channels.max(1),
            n => n,
        };
        buffer_f32(buffer).len() / stride
    }
}

/// Write `out.len() / 2` interleaved stereo frames starting at frame
/// `offset` from `buffers` into `out` without allocating: a mono tap plays in
/// both channels, and extra channels are dropped.
fn write_stereo_range(
    buffers: &[AudioBuffer],
    channels: usize,
    planar: bool,
    offset: usize,
    out: &mut [f32],
) {
    let count = out.len() / 2;
    if count == 0 {
        return;
    }
    if planar {
        let left = buffers.first().map(buffer_f32).unwrap_or_default();
        let right = buffers.get(1).map(buffer_f32).unwrap_or(left);
        for i in 0..count {
            out[i * 2] = left[offset + i];
            out[i * 2 + 1] = right[offset + i];
        }
    } else if let Some(buffer) = buffers.first() {
        // The buffer says how many channels it interleaves; the format's
        // count stands in if it doesn't.
        let stride = match buffer.mNumberChannels as usize {
            0 => channels.max(1),
            n => n,
        };
        let data = buffer_f32(buffer);
        for (i, frame) in data
            .chunks_exact(stride)
            .skip(offset)
            .take(count)
            .enumerate()
        {
            out[i * 2] = frame[0];
            out[i * 2 + 1] = *frame.get(1).unwrap_or(&frame[0]);
        }
    }
}

/// Converts interleaved stereo floats at the output's rate to 48 kHz.
struct Resampler {
    converter: AudioConverterRef,
    rate: f64,
    pending: Vec<f32>,
    lent: Vec<f32>,
    output: Vec<f32>,
    /// Input frames handed in, and output frames made, since the start.
    frames_in: u64,
    frames_out: u64,
}

// SAFETY: an AudioConverter may be used from any thread, one at a time; it is
// created in `Reader::new` and then owned exclusively by the drain worker.
unsafe impl Send for Resampler {}

const NO_MORE_INPUT: i32 = 0x6e6f6d6f; // 'nomo', our own
const SUPPLY_PANICKED: i32 = -50; // paramErr

impl Resampler {
    fn new(rate: f64) -> Result<Self> {
        if !rate.is_finite() || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&rate) {
            bail!("unsupported resampler sample rate ({rate} Hz)");
        }
        let format = |rate: f64| AudioStreamBasicDescription {
            mSampleRate: rate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let (from, to) = (format(rate), format(f64::from(SAMPLE_RATE)));
        let mut converter: AudioConverterRef = ptr::null_mut();
        check(
            unsafe {
                AudioConverterNew(
                    NonNull::from(&from),
                    NonNull::from(&to),
                    NonNull::from(&mut converter),
                )
            },
            "create a resampler",
        )?;
        if converter.is_null() {
            bail!("could not create a resampler (null converter)");
        }
        let quality = kAudioConverterQuality_High;
        unsafe {
            AudioConverterSetProperty(
                converter,
                kAudioConverterSampleRateConverterQuality,
                size_of::<u32>() as u32,
                NonNull::from(&quality).cast(),
            )
        };
        Ok(Resampler {
            converter,
            rate,
            pending: Vec::new(),
            lent: Vec::new(),
            output: Vec::new(),
            frames_in: 0,
            frames_out: 0,
        })
    }

    /// Discard buffered input, converter filter state, and frame counters
    /// after a capture discontinuity so the next chunk starts cleanly at its
    /// own timestamp.
    fn reset(&mut self) {
        // SAFETY: `self.converter` is a valid converter owned solely by `self`.
        unsafe {
            let _ = AudioConverterReset(self.converter);
        }
        self.pending.clear();
        self.lent.clear();
        self.frames_in = 0;
        self.frames_out = 0;
    }

    /// Resample `input` (captured at `at`); the 48 kHz samples ready now
    /// and when the first of them was captured.
    fn convert(&mut self, input: &[f32], at: Time) -> Result<Option<(&[f32], Time)>> {
        let start_in = self.frames_in;
        let start_out = self.frames_out;
        self.pending.extend_from_slice(input);
        self.frames_in = self.frames_in.saturating_add((input.len() / 2) as u64);
        let room = (self.pending.len() / 2) as f64 * f64::from(SAMPLE_RATE) / self.rate;
        let capacity = (room.ceil() as usize)
            .saturating_add(64)
            .min(u32::MAX as usize / 8);
        self.output.resize(capacity * 2, 0.0);
        let mut taken = 0usize;
        let mut packets = capacity as u32;
        let status = {
            let mut feed = Feed {
                pending: &self.pending,
                taken: &mut taken,
                lent: &mut self.lent,
            };
            let mut list = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: 2,
                    mDataByteSize: (capacity * 8) as u32,
                    mData: self.output.as_mut_ptr().cast(),
                }],
            };
            unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(supply),
                    (&raw mut feed).cast(),
                    NonNull::from(&mut packets),
                    NonNull::from(&mut list),
                    ptr::null_mut::<AudioStreamPacketDescription>(),
                )
            }
        };
        // Drain consumed input even on error so `pending` never replays or
        // accumulates already-read frames.
        self.pending.drain(..(taken * 2).min(self.pending.len()));
        if status != 0 && status != NO_MORE_INPUT {
            bail!("resampling failed (Core Audio error {status})");
        }
        let produced = (packets as usize).min(capacity);
        if produced == 0 {
            return Ok(None);
        }
        self.frames_out = self.frames_out.saturating_add(produced as u64);
        // Output frame n came from input frame n × rate / 48000; `at` is
        // when input frame `start_in` was captured.
        let source = start_out as f64 * self.rate / f64::from(SAMPLE_RATE);
        let offset = (source - start_in as f64) / self.rate;
        let at = Time::from_nanos(at.as_nanos().saturating_add((offset * 1e9).round() as i64));
        Ok(Some((&self.output[..produced * 2], at)))
    }
}

impl Drop for Resampler {
    fn drop(&mut self) {
        unsafe { AudioConverterDispose(self.converter) };
    }
}

struct Feed<'a> {
    pending: &'a [f32],
    taken: &'a mut usize,
    lent: &'a mut Vec<f32>,
}

/// The resampler's input callback: the pending frames it asks for, once.
unsafe extern "C-unwind" fn supply(
    _converter: AudioConverterRef,
    count: NonNull<u32>,
    data: NonNull<AudioBufferList>,
    _descriptions: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if user.is_null() {
            unsafe { *count.as_ptr() = 0 };
            return SUPPLY_PANICKED;
        }
        let feed = unsafe { &mut *user.cast::<Feed<'_>>() };
        let available = (feed.pending.len() / 2).saturating_sub(*feed.taken);
        let wanted = unsafe { *count.as_ptr() } as usize;
        let n = wanted.min(available);
        let list = unsafe { &mut *data.as_ptr() };
        if n == 0 {
            unsafe { *count.as_ptr() = 0 };
            list.mBuffers[0].mDataByteSize = 0;
            list.mBuffers[0].mData = ptr::null_mut();
            return NO_MORE_INPUT;
        }
        let from = *feed.taken * 2;
        feed.lent.clear();
        feed.lent
            .extend_from_slice(&feed.pending[from..from + n * 2]);
        *feed.taken += n;
        list.mNumberBuffers = 1;
        list.mBuffers[0].mNumberChannels = 2;
        list.mBuffers[0].mDataByteSize = (n * 8) as u32;
        list.mBuffers[0].mData = feed.lent.as_mut_ptr().cast();
        unsafe { *count.as_ptr() = n as u32 };
        0
    }))
    .unwrap_or_else(|_| {
        unsafe { *count.as_ptr() = 0 };
        SUPPLY_PANICKED
    })
}

/// The aggregate device's IOProc, on Core Audio's real-time thread.
unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    context: *mut c_void,
) -> i32 {
    // SAFETY: the context is the tap's Reader, freed only after the IOProc
    // has stopped; only this callback uses it meanwhile.
    let reader = unsafe { &mut *context.cast::<Reader>() };
    let time = unsafe { input_time.as_ref() };
    // A panic must not unwind into Core Audio. Keep `input` as a raw `NonNull`
    // so `mBuffers` is never sliced past len 1 from `&AudioBufferList`.
    let _ = catch_unwind(AssertUnwindSafe(|| reader.read(input, time)));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Owner {
        Owner {
            pid: 1,
            name: name.into(),
            bundle_id: String::new(),
            executable: name.into(),
            process_bundle_id: String::new(),
        }
    }

    #[test]
    fn apps_and_tools_match_by_name_bundle_or_part() {
        let music = Owner {
            pid: 2,
            name: "Music".into(),
            bundle_id: "com.apple.Music".into(),
            executable: "Music".into(),
            process_bundle_id: String::new(),
        };
        assert!(music.matches("music"));
        assert!(music.matches("com.apple.music"));
        assert!(music.matches("mus"));
        assert!(!music.matches("com.apple"));
        assert!(!music.matches(""));
        let helper = Owner {
            process_bundle_id: "com.google.Chrome.helper".into(),
            ..tool("Google Chrome")
        };
        assert!(helper.matches("com.google.chrome.helper"));
        assert!(tool("afplay").matches("afplay"));
        assert!(!tool("afplay").matches("say"));
    }

    fn stereo(buffers: &[AudioBuffer], channels: usize, planar: bool, out: &mut Vec<f32>) -> usize {
        let frames = stereo_frames(buffers, channels, planar);
        out.resize(frames * 2, 0.0);
        write_stereo_range(buffers, channels, planar, 0, out);
        frames
    }

    fn pcm_format(
        rate: f64,
        channels: u32,
        flags: u32,
        stride: u32,
    ) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            mSampleRate: rate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: flags,
            mBytesPerPacket: stride,
            mFramesPerPacket: 1,
            mBytesPerFrame: stride,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 32,
            mReserved: 0,
        }
    }

    #[test]
    fn interleaved_and_planar_buffers_become_stereo() {
        let mut out = Vec::new();
        let mut data = [1.0f32, 2.0, 3.0, 4.0];
        let buffer = AudioBuffer {
            mNumberChannels: 2,
            mDataByteSize: 16,
            mData: data.as_mut_ptr().cast(),
        };
        assert_eq!(stereo(&[buffer], 2, false, &mut out), 2);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        let mut left = [1.0f32, 3.0];
        let mut right = [2.0f32, 4.0];
        let planar = [
            AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: 8,
                mData: left.as_mut_ptr().cast(),
            },
            AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: 8,
                mData: right.as_mut_ptr().cast(),
            },
        ];
        assert_eq!(stereo(&planar, 2, true, &mut out), 2);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        let mut mono = [5.0f32, 6.0];
        let buffer = AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: 8,
            mData: mono.as_mut_ptr().cast(),
        };
        assert_eq!(stereo(&[buffer], 1, false, &mut out), 2);
        assert_eq!(out, [5.0, 5.0, 6.0, 6.0]);
    }

    #[test]
    fn resampling_keeps_time_and_length() {
        let mut resampler = Resampler::new(44_100.0).unwrap();
        let mut made = 0;
        let mut first = None;
        for i in 0..100u64 {
            let chunk = vec![0.25f32; 441 * 2];
            let at = Time::from_nanos((i * 10_000_000) as i64);
            if let Some((samples, at)) = resampler.convert(&chunk, at).unwrap() {
                first.get_or_insert(at);
                made += samples.len() / 2;
            }
        }
        // One second in, about one second out (the converter holds back
        // a few frames).
        assert!((47_000..=48_000).contains(&made), "{made}");
        assert_eq!(first, Some(Time::from_nanos(0)));
    }

    #[test]
    fn resampling_sine_waves_reset_and_saturating_time() {
        use std::f64::consts::TAU;
        assert!(Resampler::new(0.0).is_err());
        assert!(Resampler::new(f64::NAN).is_err());
        assert!(Resampler::new(1_000_000.0).is_err());

        for rate in [16_000u32, 24_000, 44_100, 96_000] {
            let mut resampler = Resampler::new(f64::from(rate)).unwrap();
            let chunk_frames = (rate / 100) as usize;
            let mut out = Vec::new();
            let mut first = None;
            let mut chunk = vec![0.0f32; chunk_frames * 2];
            for i in 0..100usize {
                for f in 0..chunk_frames {
                    let n = (i * chunk_frames + f) as f64;
                    let s = (0.5 * (TAU * 1000.0 * n / f64::from(rate)).sin()) as f32;
                    chunk[f * 2] = s;
                    chunk[f * 2 + 1] = -s;
                }
                let at = Time::from_nanos((i as i64) * 10_000_000);
                if let Some((samples, out_at)) = resampler.convert(&chunk, at).unwrap() {
                    first.get_or_insert(out_at);
                    out.extend_from_slice(samples);
                }
            }
            let made = out.len() / 2;
            assert!((46_000..=48_064).contains(&made), "rate={rate}: {made}");
            assert_eq!(first, Some(Time::from_nanos(0)), "rate={rate}");

            // 24,000 frames = 500 exact cycles of 1 kHz at 48 kHz, past the
            // converter's initial filter transient.
            let (start, count) = (4_800usize, 24_000usize);
            let (mut sq, mut diff, mut re, mut im) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            for k in 0..count {
                let l = f64::from(out[(start + k) * 2]);
                let r = f64::from(out[(start + k) * 2 + 1]);
                let phase = TAU * 1000.0 * (k as f64) / 48_000.0;
                sq += l * l;
                diff += (l + r).abs();
                re += l * phase.cos();
                im += l * phase.sin();
            }
            let rms = (sq / count as f64).sqrt();
            let amp = 2.0 * re.hypot(im) / count as f64;
            assert!((0.30..=0.40).contains(&rms), "rate={rate}: rms={rms}");
            assert!((0.45..=0.55).contains(&amp), "rate={rate}: amp={amp}");
            assert!(diff / (count as f64) < 0.01, "rate={rate}: diff={diff}");

            // Reset restarts timestamps cleanly at the post-gap chunk's time.
            resampler.reset();
            let base = 5_000_000_000i64;
            let mut after_reset = None;
            for i in 0..5i64 {
                let at = Time::from_nanos(base + i * 10_000_000);
                if let Some((_, out_at)) = resampler.convert(&chunk, at).unwrap() {
                    after_reset.get_or_insert(out_at);
                    break;
                }
            }
            assert_eq!(after_reset, Some(Time::from_nanos(base)), "rate={rate}");
            // Negative offset at i64::MIN saturates instead of overflowing.
            let _ = resampler
                .convert(&chunk, Time::from_nanos(i64::MIN))
                .unwrap();
        }
    }

    #[test]
    fn chosen_always_excludes_own_pid_not_terminal_siblings() {
        let own = std::process::id() as i32;
        let sibling_pid = if own == 42 { 43 } else { 42 };
        let term = Owner {
            pid: own.wrapping_add(1000),
            name: "Terminal".into(),
            bundle_id: "com.apple.Terminal".into(),
            executable: "Terminal".into(),
            process_bundle_id: String::new(),
        };
        let all = [
            Process {
                object: 10,
                pid: own,
                app: term.clone(),
                playing: true,
            },
            Process {
                object: 20,
                pid: sibling_pid,
                app: term,
                playing: true,
            },
        ];
        let system = Target::System {
            exclude: Vec::new(),
            exclude_bundles: vec!["dev.isocast.app".into()],
        };
        assert_eq!(chosen(&system, &all), [10]);
        assert_eq!(chosen(&Target::App("Terminal".into()), &all), [20]);
    }

    #[test]
    fn ring_wraps_and_tracks_overruns_at_exact_boundary() {
        let ring = TapRing::with_capacity(4, 8).unwrap(); // 4 stereo frames
        let mut a = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0];
        let mut b = [7.0f32, 8.0, 9.0, 10.0];
        let mut c = [11.0f32, 12.0, 13.0, 14.0, 15.0, 16.0];
        let buf = |data: &mut [f32]| AudioBuffer {
            mNumberChannels: 2,
            mDataByteSize: std::mem::size_of_val(data) as u32,
            mData: data.as_mut_ptr().cast(),
        };
        assert!(ring.push_stereo(&[buf(&mut a)], 2, false, 100, 0.0, true));
        // Only 1 stereo frame remains, so a 2-frame chunk overruns.
        assert!(!ring.push_stereo(&[buf(&mut b)], 2, false, 200, 3.0, true));
        assert_eq!(ring.overruns.load(Ordering::Relaxed), 1);

        let mut out = Vec::new();
        let m1 = ring.pop(&mut out).expect("first chunk");
        assert_eq!((m1.host_time, m1.frames, m1.dropped_before), (100, 3, 0));
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);

        // Wraps across the end of the 8-sample buffer ([6..8) + [0..4)).
        assert!(ring.push_stereo(&[buf(&mut c)], 2, false, 300, 5.0, true));
        let m2 = ring.pop(&mut out).expect("wrapped chunk");
        assert_eq!((m2.host_time, m2.frames, m2.dropped_before), (300, 3, 2));
        assert_eq!(m2.sample_time, 5.0);
        assert!(m2.sample_time_valid);
        assert_eq!(out, [11.0, 12.0, 13.0, 14.0, 15.0, 16.0]);
        assert!(ring.pop(&mut out).is_none());
    }

    #[test]
    fn reader_validates_format_drains_on_worker_and_reports_gap() {
        use objc2_core_audio_types::{SMPTETime, SMPTETimeFlags, SMPTETimeType};
        use objc2_core_media::CMTime;

        let noop = || {
            Arc::new(Delivery {
                samples: Box::new(|_, _| {}),
                report_gap: Box::new(|_, _| {}),
                stopped: Box::new(|_| {}),
            })
        };
        let float_packed = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
        assert!(Reader::new(pcm_format(4_000.0, 2, float_packed, 8), noop()).is_err());
        assert!(Reader::new(pcm_format(f64::NAN, 2, float_packed, 8), noop()).is_err());
        assert!(Reader::new(pcm_format(48_000.0, 0, float_packed, 0), noop()).is_err());
        assert!(Reader::new(pcm_format(48_000.0, 2, float_packed, 12), noop()).is_err());
        let wrong_endian = if cfg!(target_endian = "big") {
            float_packed
        } else {
            float_packed | kAudioFormatFlagIsBigEndian
        };
        assert!(Reader::new(pcm_format(48_000.0, 2, wrong_endian, 8), noop()).is_err());

        let (samples_tx, samples_rx) = mpsc::sync_channel(8);
        let (gaps_tx, gaps_rx) = mpsc::sync_channel(8);
        let delivery = Arc::new(Delivery {
            samples: Box::new(move |s, at| {
                let _ = samples_tx.send((s.to_vec(), at, std::thread::current().id()));
            }),
            report_gap: Box::new(move |until, dur| {
                let _ = gaps_tx.send((until, dur));
            }),
            stopped: Box::new(|_| {}),
        });
        let mut reader = Reader::new(pcm_format(48_000.0, 2, float_packed, 8), delivery).unwrap();
        let stamp = |ns: i64, sample_time: f64| AudioTimeStamp {
            mSampleTime: sample_time,
            mHostTime: unsafe {
                CMClock::convert_host_time_to_system_units(CMTime::new(ns, 1_000_000_000))
            },
            mRateScalar: 1.0,
            mWordClockTime: 0,
            mSMPTETime: SMPTETime {
                mSubframes: 0,
                mSubframeDivisor: 0,
                mCounter: 0,
                mType: SMPTETimeType(0),
                mFlags: SMPTETimeFlags(0),
                mHours: 0,
                mMinutes: 0,
                mSeconds: 0,
                mFrames: 0,
            },
            mFlags: AudioTimeStampFlags::SampleHostTimeValid,
            mReserved: 0,
        };
        let mut pcm = vec![0.25f32; 480 * 2]; // 10 ms at 48 kHz
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: std::mem::size_of_val(pcm.as_slice()) as u32,
                mData: pcm.as_mut_ptr().cast(),
            }],
        };
        reader.read(NonNull::from(&mut list), &stamp(1_000_000_000, 0.0));
        let (got1, _, tid) = samples_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chunk 1 drained");
        assert_eq!(got1.len(), 960);
        assert_ne!(tid, std::thread::current().id());

        // Skip 4,800 frames (100 ms) between chunk 1 (0..480) and chunk 2.
        reader.read(NonNull::from(&mut list), &stamp(1_110_000_000, 5_280.0));
        let (got2, at2, _) = samples_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chunk 2 drained");
        assert_eq!(got2.len(), 960);
        let (gap_at, gap_dur) = gaps_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("gap reported");
        assert_eq!(gap_at, at2);
        assert_eq!(gap_dur, Duration::from_millis(100));
        drop(reader);
    }

    #[test]
    fn wait_coalescing_holds_backoff_and_exits_on_stop_or_disconnect() {
        let (tx, rx) = mpsc::channel();
        tx.send(Event::Processes).unwrap();
        tx.send(Event::Rebuild).unwrap();
        tx.send(Event::ServiceRestarted).unwrap();
        let mut pending = Pending::default();
        let started = Instant::now();
        wait_coalescing(&rx, Duration::from_millis(60), &mut pending);
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(
            pending,
            Pending {
                processes: true,
                rebuild: true,
                service_restarted: true,
                stop: false,
            }
        );

        let mut stop_pending = Pending::default();
        tx.send(Event::Stop).unwrap();
        let started = Instant::now();
        wait_coalescing(&rx, Duration::from_secs(5), &mut stop_pending);
        assert!(stop_pending.stop);
        assert!(started.elapsed() < Duration::from_secs(2));

        drop(tx);
        let mut disc_pending = Pending::default();
        let started = Instant::now();
        wait_coalescing(&rx, Duration::from_secs(5), &mut disc_pending);
        assert!(disc_pending.stop);
        assert!(started.elapsed() < Duration::from_secs(2));

        // Format comparison ignores mReserved and does not loop on NaN.
        let flags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
        let a = pcm_format(48_000.0, 2, flags, 8);
        let mut b = a;
        b.mReserved = 7;
        assert!(same_format(a, b));
        b.mSampleRate = 96_000.0;
        assert!(!same_format(a, b));
        let nan = pcm_format(f64::NAN, 2, flags, 8);
        assert!(same_format(nan, nan));

        assert_eq!(update_backoff(0), UPDATE_BACKOFF_MIN);
        assert_eq!(update_backoff(20), UPDATE_BACKOFF_MAX);
    }
}
