//! Unregistered Windows 11 camera source. The COM host owns MF startup.
//! The receiver can only see publishers in this process's user and session.
#![cfg(windows)]

use isocast_vcam_receiver::{API, CameraApi};
use std::ffi::c_void;
use std::panic::catch_unwind;

unsafe extern "C" {
    fn mf_factory(
        api: &CameraApi,
        cls: *const c_void,
        iid: *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn mf_can_unload() -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    cls: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    catch_unwind(|| {
        // SAFETY: COM supplies two GUIDs and an output slot. The native
        // factory checks null pointers and the callback table is static.
        unsafe { mf_factory(&API, cls, iid, out) }
    })
    .unwrap_or(0x8000_ffffu32 as i32) // E_UNEXPECTED
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> i32 {
    // SAFETY: reads only the DLL's atomic object and lock counts.
    catch_unwind(|| unsafe { mf_can_unload() }).unwrap_or(1) // S_FALSE
}

#[cfg(test)]
mod tests;
