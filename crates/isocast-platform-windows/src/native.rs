use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    CloseHandle, E_INVALIDARG, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, BELOW_NORMAL_PRIORITY_CLASS,
    CreateEventW, GetCurrentProcess, GetCurrentThread, GetPriorityClass, GetProcessInformation,
    IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetEvent, SetPriorityClass,
    SetProcessInformation, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{Owned, w};

/// An owned, unnamed NT sharing handle, created once per resource. D3D11
/// CreateSharedHandle cannot be called repeatedly on the same texture.
pub(crate) struct SharedHandle {
    handle: Owned<HANDLE>,
    _owner: isocast_surfaces::generation::Owner,
}

// SAFETY: these are shareable kernel resource/fence handles, not apartment
// objects. The enclosing frame/device owns them until its last reference.
unsafe impl Send for SharedHandle {}
unsafe impl Sync for SharedHandle {}

impl SharedHandle {
    /// Takes ownership of a newly created/duplicated sharing handle, including
    /// on failure. Enforce non-inheritance even though every creator also
    /// requests it (null security attributes or DuplicateHandle(false)).
    pub(crate) unsafe fn new(
        handle: HANDLE,
        owner: isocast_surfaces::generation::Owner,
    ) -> Result<Self> {
        let owned = Self {
            handle: unsafe { Owned::new(handle) },
            _owner: owner,
        };
        unsafe { SetHandleInformation(owned.handle(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
            .context("could not make the GPU sharing handle non-inheritable")?;
        Ok(owned)
    }

    pub(crate) fn handle(&self) -> HANDLE {
        *self.handle
    }
}

pub(crate) struct Apartment;

impl Apartment {
    pub(crate) fn new() -> Result<Self> {
        process_mta()?;
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
        Ok(Self)
    }
}

/// Keep the process MTA alive for the rest of the process. Threads that
/// never initialize COM then use MTA-agile objects (Media Foundation's
/// Source Reader among them) as implicit members of it.
pub(crate) fn process_mta() -> Result<()> {
    // windows-rs caches agile WinRT activation factories for the process.
    // Ending the LAST MTA after a capture unloads their implementation on
    // Windows 10: reopening then calls an unmapped IsSupported vtable.
    // Keep one MTA reference for exactly that process-lifetime cache;
    // individual workers still balance their own RoInitialize.
    static MTA: OnceLock<windows::core::Result<usize>> = OnceLock::new();
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(|cookie| cookie.0 as usize))
        .as_ref()
        .map_err(|error| anyhow!("could not keep the capture MTA alive: {error}"))?;
    Ok(())
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

pub(crate) struct Event(HANDLE);

// SAFETY: an owned kernel event can be signalled/waited on from any thread;
// the handle remains open until all users of the enclosing Arc have left.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, false, false, None) }?))
    }

    /// Manual-reset kernel event: once signaled, it stays signaled and wakes
    /// every concurrent and subsequent waiter.
    pub(crate) fn manual_reset() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, true, false, None) }?))
    }

    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn signal(&self) {
        // This owned, unnamed event cannot be closed by another thread.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct AudioTask(HANDLE);

impl Drop for AudioTask {
    fn drop(&mut self) {
        if let Err(error) = unsafe { AvRevertMmThreadCharacteristics(self.0) } {
            eprintln!("Windows audio scheduling cleanup: {error}");
        }
    }
}

/// Call once on an owned audio worker, not a shared executor thread. MMCSS
/// registration belongs to that thread and is reverted on normal thread exit.
pub fn audio_thread() -> Result<()> {
    thread_local! {
        static TASK: std::result::Result<AudioTask, String> = {
            let mut index = 0;
            unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) }
                .map(AudioTask)
                .map_err(|error| format!("Windows audio MMCSS registration: {error}"))
        };
    }
    TASK.with(|task| {
        task.as_ref()
            .map(|_| ())
            .map_err(|error| anyhow!("{error}"))
    })
}

/// Call once on an owned capture, frame-clock or completion worker. Video
/// uses above-normal priority, NOT MMCSS/time-critical or a process-wide
/// priority-class change. The setting ends with the worker thread.
pub fn video_thread() -> Result<()> {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
        .context("Windows video thread priority")
}

fn low_priority_class(class: u32) -> Option<&'static str> {
    if class == IDLE_PRIORITY_CLASS.0 {
        Some("idle")
    } else if class == BELOW_NORMAL_PRIORITY_CLASS.0 {
        Some("below normal")
    } else {
        None
    }
}

/// Call once when the Windows engine starts. If it inherited Idle or Below
/// Normal priority (for example from Task Scheduler's default priority 7),
/// raise it to Normal so `video_thread` stays above ordinary Normal work.
/// Never raises above Normal and never lowers Normal or higher priorities.
/// Returns the prior priority name when it changed the class.
pub fn ensure_normal_priority() -> Result<Option<&'static str>> {
    let process = unsafe { GetCurrentProcess() };
    let current = unsafe { GetPriorityClass(process) };
    if current == 0 {
        return Err(windows::core::Error::from_thread())
            .context("read Windows process priority class");
    }
    let Some(previous) = low_priority_class(current) else {
        return Ok(None);
    };
    unsafe { SetPriorityClass(process, NORMAL_PRIORITY_CLASS) }
        .with_context(|| format!("raise Windows process priority from {previous} to normal"))?;
    Ok(Some(previous))
}

#[derive(Default)]
struct PowerState {
    users: usize,
    previous: Option<PROCESS_POWER_THROTTLING_STATE>,
    applied: u32,
}

impl PowerState {
    fn restore(&mut self) -> Result<()> {
        if let Some(previous) = &self.previous {
            set_power(previous).context("restore recording power policy")?;
            self.previous = None;
            self.applied = 0;
        }
        Ok(())
    }
}

fn power_state() -> &'static Mutex<PowerState> {
    static STATE: OnceLock<Mutex<PowerState>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn set_power(state: &PROCESS_POWER_THROTTLING_STATE) -> windows::core::Result<()> {
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of_val(state) as u32,
        )
    }
}

/// A recording-lifetime lease on this process's power-throttling opt-out.
/// Nested recordings share one saved policy; the last lease restores it.
/// No process priority-class change and no timeBeginPeriod request: the
/// high-resolution waitable timer does not require a raised timer period.
pub struct RecordingPowerGuard {
    applied: u32,
}

fn apply_power_policy(
    query: impl FnOnce(&mut PROCESS_POWER_THROTTLING_STATE) -> windows::core::Result<()>,
    mut set: impl FnMut(&PROCESS_POWER_THROTTLING_STATE) -> windows::core::Result<()>,
) -> Result<Option<(PROCESS_POWER_THROTTLING_STATE, u32)>> {
    let mut previous = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ..Default::default()
    };
    if let Err(error) = query(&mut previous) {
        if error.code() != E_INVALIDARG {
            return Err(error).context("read recording power policy");
        }
        // Windows 10 rejects GetProcessInformation(ProcessPowerThrottling) with
        // E_INVALIDARG even though SetProcessInformation works since 1709.
        // Restore zero masks (system-managed default) when the last lease drops.
        previous = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        };
    }
    let mut applied =
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    let policy = |flags: u32| PROCESS_POWER_THROTTLING_STATE {
        Version: previous.Version,
        ControlMask: previous.ControlMask | flags,
        StateMask: previous.StateMask & !flags,
    };
    if let Err(error) = set(&policy(applied)) {
        if error.code() != E_INVALIDARG {
            return Err(error).context("set recording power policy");
        }
        // IGNORE_TIMER_RESOLUTION is not available on every Windows 10 build.
        // Retry EXECUTION_SPEED alone; if that is also rejected with
        // E_INVALIDARG, leave the policy untouched.
        applied = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        if let Err(error) = set(&policy(applied)) {
            if error.code() == E_INVALIDARG {
                return Ok(None);
            }
            return Err(error).context("set recording execution-speed policy");
        }
    }
    Ok(Some((previous, applied)))
}

impl RecordingPowerGuard {
    /// `None` when the OS rejects power-throttling control with `E_INVALIDARG`.
    /// When `GetProcessInformation` returns `E_INVALIDARG` (Windows 10), still
    /// opts out of throttling and restores zero masks on the last drop.
    pub fn new() -> Result<Option<Self>> {
        let mut state = power_state().lock();
        if state.users == 0 {
            // If a prior restore failed, retain/retry its original snapshot,
            // never overwrite it with our own still-active policy.
            state.restore()?;
            let Some((previous, applied)) = apply_power_policy(
                |previous| unsafe {
                    GetProcessInformation(
                        GetCurrentProcess(),
                        ProcessPowerThrottling,
                        (previous as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
                        std::mem::size_of_val(previous) as u32,
                    )
                },
                set_power,
            )?
            else {
                return Ok(None);
            };
            state.previous = Some(previous);
            state.applied = applied;
        }
        state.users = state
            .users
            .checked_add(1)
            .context("recording power lease overflow")?;
        Ok(Some(Self {
            applied: state.applied,
        }))
    }

    /// The PROCESS_POWER_THROTTLING_* flags actually accepted by Windows.
    pub fn applied_flags(&self) -> u32 {
        self.applied
    }
}

impl Drop for RecordingPowerGuard {
    fn drop(&mut self) {
        let mut state = power_state().lock();
        state.users -= 1;
        if state.users == 0
            && let Err(error) = state.restore()
        {
            eprintln!("Windows recording power cleanup: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, REALTIME_PRIORITY_CLASS,
    };

    #[test]
    fn raises_only_idle_and_below_normal() {
        assert_eq!(low_priority_class(IDLE_PRIORITY_CLASS.0), Some("idle"));
        assert_eq!(
            low_priority_class(BELOW_NORMAL_PRIORITY_CLASS.0),
            Some("below normal")
        );
        assert_eq!(low_priority_class(NORMAL_PRIORITY_CLASS.0), None);
        assert_eq!(low_priority_class(ABOVE_NORMAL_PRIORITY_CLASS.0), None);
        assert_eq!(low_priority_class(HIGH_PRIORITY_CLASS.0), None);
        assert_eq!(low_priority_class(REALTIME_PRIORITY_CLASS.0), None);
        assert_eq!(low_priority_class(0), None);
    }

    #[test]
    fn power_policy_falls_back_to_execution_speed_and_zero_restore_on_invalid_arg() {
        let invalid = || Err(windows::core::Error::from_hresult(E_INVALIDARG));
        let mut seen = Vec::new();
        let (previous, applied) = apply_power_policy(
            |_| invalid(),
            |state| {
                seen.push((state.ControlMask, state.StateMask));
                if state.ControlMask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION != 0 {
                    invalid()
                } else {
                    Ok(())
                }
            },
        )
        .unwrap()
        .expect("execution speed accepted");
        assert_eq!(previous.Version, PROCESS_POWER_THROTTLING_CURRENT_VERSION);
        assert_eq!((previous.ControlMask, previous.StateMask), (0, 0));
        assert_eq!(applied, PROCESS_POWER_THROTTLING_EXECUTION_SPEED);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0));

        assert!(
            apply_power_policy(|_| invalid(), |_| invalid())
                .unwrap()
                .is_none()
        );
        let other_err = windows::Win32::Foundation::E_FAIL;
        assert!(
            apply_power_policy(
                |_| Err(windows::core::Error::from_hresult(other_err)),
                |_| Ok(()),
            )
            .is_err()
        );
    }

    #[test]
    fn manual_reset_event_stays_signaled_unlike_auto_reset() {
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::WaitForSingleObject;

        let auto = Event::new().unwrap();
        auto.signal();
        assert_eq!(
            unsafe { WaitForSingleObject(auto.handle(), 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(auto.handle(), 0) },
            WAIT_TIMEOUT
        );

        let manual = Event::manual_reset().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(manual.handle(), 0) },
            WAIT_TIMEOUT
        );
        manual.signal();
        assert_eq!(
            unsafe { WaitForSingleObject(manual.handle(), 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(manual.handle(), 0) },
            WAIT_OBJECT_0
        );
    }
}
