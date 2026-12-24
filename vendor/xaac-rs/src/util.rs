use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::CStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    pub name: String,
    pub version: String,
}

pub fn c_string(ptr: *mut i8) -> String {
    if ptr.is_null() {
        return String::new();
    }

    unsafe { CStr::from_ptr(ptr.cast()) }
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn xaac_alloc(size: u32, alignment: u32) -> *mut std::ffi::c_void {
    let Some(align_u32) = alignment
        .max(libxaac_sys::DEFAULT_MEM_ALIGN_8)
        .checked_next_power_of_two()
    else {
        return std::ptr::null_mut();
    };
    let requested_align = (align_u32 as usize).max(std::mem::align_of::<usize>());
    let header_bytes = 2 * std::mem::size_of::<usize>();
    let Some(total_size) = (size as usize)
        .checked_add(requested_align - 1)
        .and_then(|n| n.checked_add(header_bytes))
    else {
        return std::ptr::null_mut();
    };
    let Ok(layout) = Layout::from_size_align(total_size, std::mem::align_of::<usize>()) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `total_size >= header_bytes > 0` and `layout` is validated.
    let base = unsafe { alloc_zeroed(layout) };
    if base.is_null() {
        return std::ptr::null_mut();
    }

    // Store the byte offset from `base` so both alloc and free preserve
    // pointer provenance without integer-to-pointer casts.
    let rem = base.addr().wrapping_add(header_bytes) & (requested_align - 1);
    let pad = if rem == 0 { 0 } else { requested_align - rem };
    let offset = header_bytes + pad;
    // SAFETY: `offset + size <= header_bytes + (requested_align - 1) + size == total_size`,
    // and `aligned` is aligned to `requested_align >= align_of::<usize>()`.
    let aligned = unsafe { base.add(offset) };
    let meta = unsafe { aligned.cast::<usize>().sub(2) };
    unsafe {
        meta.write(offset);
        meta.add(1).write(total_size);
    }
    aligned.cast()
}

unsafe extern "C" fn xaac_free(ptr: *mut std::ffi::c_void) {
    if ptr.is_null() {
        return;
    }

    let aligned = ptr.cast::<u8>();
    // SAFETY: `ptr` came from `xaac_alloc`, which wrote `(offset, total_size)`
    // immediately before `aligned` inside the same allocation.
    let meta = unsafe { aligned.cast::<usize>().sub(2) };
    let offset = unsafe { meta.read() };
    let total_size = unsafe { meta.add(1).read() };
    let Ok(layout) = Layout::from_size_align(total_size, std::mem::align_of::<usize>()) else {
        return;
    };
    // SAFETY: subtracting `offset` recovers `base` with its original provenance.
    let base = unsafe { aligned.sub(offset) };
    unsafe {
        dealloc(base, layout);
    }
}

pub(crate) fn encoder_alloc() -> Option<unsafe extern "C" fn(u32, u32) -> *mut std::ffi::c_void> {
    Some(xaac_alloc)
}

pub(crate) fn encoder_free() -> Option<unsafe extern "C" fn(*mut std::ffi::c_void)> {
    Some(xaac_free)
}
