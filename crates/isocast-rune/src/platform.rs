/// An NSString with `text`.
pub(crate) unsafe fn ns_string(text: &str) -> objc2::rc::Retained<objc2::runtime::AnyObject> {
    use objc2::{class, msg_send};
    let text = std::ffi::CString::new(text.replace('\0', "")).expect("no NULs left");
    // SAFETY: a valid C string, copied by NSString.
    unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
}

/// An NSString's text.
pub(crate) unsafe fn rust_string(string: &objc2::runtime::AnyObject) -> String {
    use objc2::msg_send;
    // SAFETY: UTF8String lives as long as the string, which outlives this.
    unsafe {
        let utf8: *const std::ffi::c_char = msg_send![string, UTF8String];
        if utf8.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(utf8)
            .to_string_lossy()
            .into_owned()
    }
}
