//! macOS power assertions keeping the Mac and its display awake while
//! streaming or recording.

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;

use objc2::exception;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFString;
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

const ASSERTION_LEVEL_ON: u32 = 255;
const DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";
const SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: *const c_void,
        assertion_level: u32,
        assertion_name: *const c_void,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

/// Active IOKit power assertions and an `NSProcessInfo` activity preventing
/// idle display/system sleep, App Nap, latency throttling, and sudden or
/// automatic termination. Dropping releases every held assertion and ends the
/// activity.
pub(crate) struct SleepAssertion {
    ids: Vec<u32>,
    activity: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

// SAFETY: `NSProcessInfo` is thread-safe and activity tokens returned by
// `beginActivityWithOptions:reason:` may be ended from any thread. The token
// is private, never exposed through `&self`, and passed to `endActivity:` at
// most once in `Drop`.
unsafe impl Send for SleepAssertion {}
unsafe impl Sync for SleepAssertion {}

impl SleepAssertion {
    /// Hold prevent-idle-display-sleep and prevent-idle-system-sleep IOKit
    /// assertions plus a latency-critical `NSProcessInfo` activity named
    /// `reason`. Returns `None` if macOS refused all of them.
    pub(crate) fn hold(reason: &str) -> Option<Self> {
        let name = CFString::from_str(reason);
        let mut ids = Vec::with_capacity(2);
        for kind in [DISPLAY_SLEEP, SYSTEM_SLEEP] {
            let kind_cf = CFString::from_str(kind);
            let mut id: u32 = 0;
            // SAFETY: `kind_cf` and `name` are valid CFStringRef pointers for
            // the duration of the call, and `id` is a valid writable out-pointer.
            let status = unsafe {
                IOPMAssertionCreateWithName(
                    (&*kind_cf as *const CFString).cast(),
                    ASSERTION_LEVEL_ON,
                    (&*name as *const CFString).cast(),
                    &mut id,
                )
            };
            if status == 0 {
                ids.push(id);
            } else {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "power: could not hold {kind} assertion ({reason:?}): IOReturn {status:#x}"
                );
            }
        }
        // Foundation raises NSInvalidArgumentException on an empty reason.
        let activity_reason = if reason.is_empty() {
            "Isocast active output"
        } else {
            reason
        };
        let options = NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleSystemSleepDisabled
            | NSActivityOptions::SuddenTerminationDisabled
            | NSActivityOptions::AutomaticTerminationDisabled;
        let activity = match exception::catch(AssertUnwindSafe(|| {
            autoreleasepool(|_| {
                let ns_reason = NSString::from_str(activity_reason);
                NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &ns_reason)
            })
        })) {
            Ok(token) => Some(token),
            Err(err) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "power: could not begin NSProcessInfo activity ({reason:?}): {err:?}"
                );
                None
            }
        };
        (!ids.is_empty() || activity.is_some()).then_some(Self { ids, activity })
    }
}

impl Drop for SleepAssertion {
    fn drop(&mut self) {
        if let Some(activity) = self.activity.take() {
            autoreleasepool(|_| {
                // SAFETY: `activity` was returned by
                // `NSProcessInfo::beginActivityWithOptions_reason` and is
                // ended at most once.
                unsafe {
                    NSProcessInfo::processInfo().endActivity(&activity);
                }
                drop(activity);
            });
        }
        for id in self.ids.drain(..) {
            // SAFETY: `id` was returned by `IOPMAssertionCreateWithName` and is
            // released at most once.
            let status = unsafe { IOPMAssertionRelease(id) };
            if status != 0 {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "power: could not release assertion {id}: IOReturn {status:#x}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFType};
    use std::ptr::{self, NonNull};

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMCopyAssertionsByProcess(assertions: *mut *const CFDictionary) -> i32;
    }

    /// Active assertion types held by this process with name `reason`, read
    /// in-process from IOKit (without spawning a child process that could
    /// race parallel file-lock tests).
    fn own_assertion_types(reason: &str) -> Vec<String> {
        let mut raw: *const CFDictionary = ptr::null();
        let status = unsafe { IOPMCopyAssertionsByProcess(&mut raw) };
        assert_eq!(status, 0, "IOPMCopyAssertionsByProcess failed: {status:#x}");
        let Some(dict_ptr) = NonNull::new(raw.cast_mut()) else {
            return Vec::new();
        };
        // SAFETY: IOPMCopyAssertionsByProcess follows the Create/Copy rule.
        let by_pid: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(dict_ptr) };
        let by_pid: &CFDictionary<CFNumber, CFArray> = unsafe { by_pid.cast_unchecked() };
        let pid = CFNumber::new_i32(std::process::id() as i32);
        let Some(list) = by_pid.get(&pid) else {
            return Vec::new();
        };
        let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
        let type_key = CFString::from_str("AssertType");
        let name_key = CFString::from_str("AssertName");
        let mut out = Vec::new();
        for entry in list.iter() {
            let name = entry
                .get(&name_key)
                .and_then(|v| v.downcast::<CFString>().ok())
                .map(|s| s.to_string());
            if name.as_deref() != Some(reason) {
                continue;
            }
            if let Some(kind) = entry
                .get(&type_key)
                .and_then(|v| v.downcast::<CFString>().ok())
            {
                out.push(kind.to_string());
            }
        }
        out
    }

    #[test]
    fn sleep_assertion_holds_display_and_system_sleep_and_releases_on_drop() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SleepAssertion>();

        let reason = format!("Isocast power unit test {}", std::process::id());
        assert!(
            own_assertion_types(&reason).is_empty(),
            "unexpected pre-existing assertion"
        );

        let guard = SleepAssertion::hold(&reason).expect("macOS IOKit assertions");
        assert_eq!(guard.ids.len(), 2);
        assert!(guard.activity.is_some(), "missing NSProcessInfo activity");

        let during = own_assertion_types(&reason);
        assert!(
            during.iter().any(|kind| kind == DISPLAY_SLEEP),
            "missing {DISPLAY_SLEEP} in {during:?}"
        );
        assert!(
            during.iter().any(|kind| kind == SYSTEM_SLEEP),
            "missing {SYSTEM_SLEEP} in {during:?}"
        );

        drop(guard);
        // Foundation may release the NSProcessInfo activity's backing IOKit
        // assertion asynchronously after `endActivity:`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut after = own_assertion_types(&reason);
        while !after.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            after = own_assertion_types(&reason);
        }
        assert!(
            after.is_empty(),
            "assertions remained after drop: {after:?}"
        );
    }
}
