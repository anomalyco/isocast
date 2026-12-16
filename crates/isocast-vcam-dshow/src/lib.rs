//! DirectShow entry point. Both camera DLLs use the same private receiver ABI.
#![cfg(windows)]

use isocast_vcam_receiver::{API, CameraApi};
use std::ffi::c_void;

unsafe extern "C" {
    fn camera_factory(
        api: &CameraApi,
        cls: *const c_void,
        iid: *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    cls: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    // SAFETY: COM supplies the CLSID, IID and output slot per DllGetClassObject's ABI; API lives for the DLL's lifetime.
    unsafe { camera_factory(&API, cls, iid, out) }
}
