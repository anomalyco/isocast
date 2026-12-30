//! Host-owned COM objects shared with plugins. A factory result transfers a
//! reference; accessors on existing objects borrow from their owner.
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_void};
use std::ptr;
use std::sync::Mutex;

use anyhow::{Result, ensure};
use isocast_vst3_protocol::MAX_STATE_BYTES;
use vst3::Steinberg::{
    Vst::{IAttributeList_::AttrID, *},
    *,
};
use vst3::{Class, ComWrapper};

pub fn wide(s: &[u16]) -> String {
    let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..len])
}

pub fn narrow(s: &[char8]) -> String {
    let bytes = unsafe { std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), s.len()) };
    let len = bytes.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

pub struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication, IPlugInterfaceSupport);
}

impl IPlugInterfaceSupportTrait for HostApplication {
    unsafe fn isPlugInterfaceSupported(&self, iid: *const TUID) -> tresult {
        let Some(iid) = (unsafe { iid.as_ref() }) else {
            return kInvalidArgument;
        };
        const SUPPORTED: &[TUID] = &[
            IComponent_iid,
            IAudioProcessor_iid,
            IEditController_iid,
            IConnectionPoint_iid,
            IPluginBase_iid,
            IPluginFactory_iid,
            IPluginFactory2_iid,
            IPluginFactory3_iid,
            IPlugView_iid,
        ];
        let supported =
            SUPPORTED.contains(iid) || (cfg!(windows) && *iid == IPlugViewContentScaleSupport_iid);
        if supported { kResultTrue } else { kResultFalse }
    }
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        let Some(name) = (unsafe { name.as_mut() }) else {
            return kInvalidArgument;
        };
        name.fill(0);
        for (out, unit) in name.iter_mut().zip("Isocast".encode_utf16()) {
            *out = unit;
        }
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: *mut TUID,
        iid: *mut TUID,
        obj: *mut *mut c_void,
    ) -> tresult {
        let Some(obj) = (unsafe { obj.as_mut() }) else {
            return kInvalidArgument;
        };
        *obj = ptr::null_mut();
        let (Some(cid), Some(iid)) = (unsafe { (cid.as_ref(), iid.as_ref()) }) else {
            return kInvalidArgument;
        };
        if cid != iid && *iid != FUnknown_iid {
            return kNoInterface;
        }
        *obj = if *cid == IMessage_iid {
            ComWrapper::new(HostMessage {
                id: Mutex::default(),
                attributes: ComWrapper::new(HostAttributeList::default()),
            })
            .to_com_ptr::<IMessage>()
            .unwrap()
            .into_raw()
            .cast()
        } else if *cid == IAttributeList_iid {
            ComWrapper::new(HostAttributeList::default())
                .to_com_ptr::<IAttributeList>()
                .unwrap()
                .into_raw()
                .cast()
        } else {
            return kNoInterface;
        };
        kResultOk
    }
}

struct HostMessage {
    id: Mutex<Option<CString>>,
    attributes: ComWrapper<HostAttributeList>,
}

impl Class for HostMessage {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for HostMessage {
    unsafe fn getMessageID(&self) -> FIDString {
        self.id
            .lock()
            .unwrap()
            .as_ref()
            .map_or(ptr::null(), |s| s.as_ptr())
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        let copy = (!id.is_null()).then(|| unsafe { CStr::from_ptr(id) }.to_owned());
        *self.id.lock().unwrap() = copy;
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attributes
            .as_com_ref::<IAttributeList>()
            .unwrap()
            .as_ptr()
    }
}

const MAX_ATTRIBUTE_BYTES: usize = 16 * 1024 * 1024;

enum Attribute {
    Int(i64),
    Float(f64),
    String(Vec<u16>),
    Binary(Vec<u8>),
}

#[derive(Default)]
struct HostAttributeList(Mutex<HashMap<Vec<u8>, Attribute>>);

impl Class for HostAttributeList {
    type Interfaces = (IAttributeList,);
}

impl HostAttributeList {
    unsafe fn set(&self, id: AttrID, attr: Attribute) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        let key = unsafe { CStr::from_ptr(id) }.to_bytes();
        self.0.lock().unwrap().insert(key.to_owned(), attr);
        kResultOk
    }

    unsafe fn get(&self, id: AttrID, f: impl FnOnce(&Attribute) -> tresult) -> tresult {
        if id.is_null() {
            return kInvalidArgument;
        }
        let key = unsafe { CStr::from_ptr(id) }.to_bytes();
        self.0.lock().unwrap().get(key).map_or(kResultFalse, f)
    }
}

impl IAttributeListTrait for HostAttributeList {
    unsafe fn setInt(&self, id: AttrID, value: i64) -> tresult {
        unsafe { self.set(id, Attribute::Int(value)) }
    }

    unsafe fn getInt(&self, id: AttrID, value: *mut i64) -> tresult {
        let Some(value) = (unsafe { value.as_mut() }) else {
            return kInvalidArgument;
        };
        unsafe {
            self.get(id, |attr| {
                let Attribute::Int(n) = attr else {
                    return kResultFalse;
                };
                *value = *n;
                kResultOk
            })
        }
    }

    unsafe fn setFloat(&self, id: AttrID, value: f64) -> tresult {
        unsafe { self.set(id, Attribute::Float(value)) }
    }

    unsafe fn getFloat(&self, id: AttrID, value: *mut f64) -> tresult {
        let Some(value) = (unsafe { value.as_mut() }) else {
            return kInvalidArgument;
        };
        unsafe {
            self.get(id, |attr| {
                let Attribute::Float(n) = attr else {
                    return kResultFalse;
                };
                *value = *n;
                kResultOk
            })
        }
    }

    unsafe fn setString(&self, id: AttrID, string: *const u16) -> tresult {
        if string.is_null() {
            return kInvalidArgument;
        }
        for len in 0..MAX_ATTRIBUTE_BYTES / 2 {
            if unsafe { *string.add(len) } == 0 {
                let copy = unsafe { std::slice::from_raw_parts(string, len) }.to_vec();
                return unsafe { self.set(id, Attribute::String(copy)) };
            }
        }
        kOutOfMemory
    }

    unsafe fn getString(&self, id: AttrID, string: *mut u16, size: u32) -> tresult {
        let capacity = size as usize / 2;
        if string.is_null() || capacity == 0 {
            return kInvalidArgument;
        }
        unsafe {
            self.get(id, |attr| {
                let Attribute::String(s) = attr else {
                    return kResultFalse;
                };
                let n = s.len().min(capacity - 1);
                ptr::copy_nonoverlapping(s.as_ptr(), string, n);
                *string.add(n) = 0;
                kResultOk
            })
        }
    }

    unsafe fn setBinary(&self, id: AttrID, data: *const c_void, size: u32) -> tresult {
        if size as usize > MAX_ATTRIBUTE_BYTES {
            return kOutOfMemory;
        }
        let copy = if size == 0 {
            Vec::new()
        } else if data.is_null() {
            return kInvalidArgument;
        } else {
            unsafe { std::slice::from_raw_parts(data.cast(), size as usize) }.to_vec()
        };
        unsafe { self.set(id, Attribute::Binary(copy)) }
    }

    unsafe fn getBinary(&self, id: AttrID, data: *mut *const c_void, size: *mut u32) -> tresult {
        if data.is_null() || size.is_null() {
            return kInvalidArgument;
        }
        unsafe {
            self.get(id, |attr| {
                let Attribute::Binary(bytes) = attr else {
                    return kResultFalse;
                };
                *data = bytes.as_ptr().cast();
                *size = bytes.len() as u32;
                kResultOk
            })
        }
    }
}

#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    pos: usize,
    overflow: bool,
}

pub struct MemoryStream(Mutex<Buffer>);

impl MemoryStream {
    pub fn new(bytes: Vec<u8>) -> ComWrapper<Self> {
        ComWrapper::new(Self(Mutex::new(Buffer {
            bytes,
            ..Default::default()
        })))
    }

    pub fn take(&self) -> Result<Vec<u8>> {
        let mut buf = self.0.lock().unwrap();
        ensure!(!buf.overflow, "VST3 state exceeds {MAX_STATE_BYTES} bytes");
        Ok(std::mem::take(&mut buf.bytes))
    }
}

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryStream {
    unsafe fn read(&self, dst: *mut c_void, count: i32, read: *mut i32) -> tresult {
        if let Some(read) = unsafe { read.as_mut() } {
            *read = 0;
        }
        if count < 0 || (count > 0 && dst.is_null()) {
            return kInvalidArgument;
        }
        let mut buf = self.0.lock().unwrap();
        let len = (count as usize).min(buf.bytes.len().saturating_sub(buf.pos));
        if len != 0 {
            unsafe {
                ptr::copy_nonoverlapping(buf.bytes.as_ptr().add(buf.pos), dst.cast(), len);
            }
            buf.pos += len;
        }
        if let Some(read) = unsafe { read.as_mut() } {
            *read = len as i32;
        }
        if len == 0 && count > 0 {
            kResultFalse
        } else {
            kResultOk
        }
    }

    unsafe fn write(&self, src: *mut c_void, count: i32, written: *mut i32) -> tresult {
        if let Some(written) = unsafe { written.as_mut() } {
            *written = 0;
        }
        if count < 0 || (count > 0 && src.is_null()) {
            return kInvalidArgument;
        }
        if count == 0 {
            return kResultOk;
        }
        let mut buf = self.0.lock().unwrap();
        let end = buf.pos + count as usize;
        if end > MAX_STATE_BYTES {
            buf.overflow = true;
            return kOutOfMemory;
        }
        if end > buf.bytes.len() {
            buf.bytes.resize(end, 0);
        }
        let pos = buf.pos;
        unsafe {
            ptr::copy_nonoverlapping(src.cast(), buf.bytes.as_mut_ptr().add(pos), count as usize);
        }
        buf.pos = end;
        if let Some(written) = unsafe { written.as_mut() } {
            *written = count;
        }
        kResultOk
    }

    #[allow(clippy::unnecessary_cast)]
    unsafe fn seek(&self, pos: i64, mode: i32, result: *mut i64) -> tresult {
        use IBStream_::IStreamSeekMode_ as seek;
        let mut buf = self.0.lock().unwrap();
        let base = match mode as IBStream_::IStreamSeekMode {
            seek::kIBSeekSet => 0,
            seek::kIBSeekCur => buf.pos,
            seek::kIBSeekEnd => buf.bytes.len(),
            _ => return kInvalidArgument,
        };
        let new_pos = (base as i64).saturating_add(pos);
        if new_pos < 0 {
            return kInvalidArgument;
        }
        if new_pos > MAX_STATE_BYTES as i64 {
            buf.overflow = true;
            return kOutOfMemory;
        }
        buf.pos = new_pos as usize;
        if let Some(result) = unsafe { result.as_mut() } {
            *result = new_pos;
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut i64) -> tresult {
        let Some(pos) = (unsafe { pos.as_mut() }) else {
            return kInvalidArgument;
        };
        *pos = self.0.lock().unwrap().pos as i64;
        kResultOk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;

    #[test]
    fn stream_holes_and_sticky_overflow() {
        let stream = MemoryStream::new(vec![1, 2]);
        let s = stream.as_com_ref::<IBStream>().unwrap();
        unsafe {
            assert_eq!(s.seek(-1, 0, null_mut()), kInvalidArgument);
            assert_eq!(s.seek(2, 2, null_mut()), kResultOk);
            assert_eq!(
                s.write((&mut 3u8 as *mut u8).cast(), 1, null_mut()),
                kResultOk
            );
            assert_eq!(s.seek(0, 0, null_mut()), kResultOk);
            let mut bytes = [0u8; 8];
            let mut read = 0;
            assert_eq!(s.read(bytes.as_mut_ptr().cast(), 8, &mut read), kResultOk);
            assert_eq!(read, 5);
            assert_eq!(&bytes[..5], &[1, 2, 0, 0, 3]);
            assert_eq!(s.seek(MAX_STATE_BYTES as i64, 0, null_mut()), kResultOk);
            assert_eq!(
                s.write(bytes.as_mut_ptr().cast(), 1, null_mut()),
                kOutOfMemory
            );
            assert_eq!(s.seek(0, 0, null_mut()), kResultOk);
            assert!(stream.take().is_err());
        }
    }

    #[test]
    fn message_owns_attributes_and_string_sizes_are_bytes() {
        let mut raw = null_mut();
        unsafe {
            assert_eq!(
                HostApplication.createInstance(
                    &mut { IMessage_iid },
                    &mut { IMessage_iid },
                    &mut raw
                ),
                kResultOk
            );
            let msg = vst3::ComPtr::<IMessage>::from_raw(raw.cast()).unwrap();
            let attributes = vst3::ComRef::from_raw(msg.getAttributes()).unwrap();
            let key = c"label".as_ptr();
            let label = [65, 66, 67, 0];
            assert_eq!(attributes.setString(key, label.as_ptr()), kResultOk);
            let mut dst = [99; 3];
            assert_eq!(attributes.getString(key, dst.as_mut_ptr(), 4), kResultOk);
            assert_eq!(dst, [65, 0, 99]);
            let bytes = [1u8, 2, 3];
            assert_eq!(
                attributes.setBinary(key, bytes.as_ptr().cast(), 3),
                kResultOk
            );
            let mut p = ptr::null();
            let mut n = 0;
            assert_eq!(attributes.getBinary(key, &mut p, &mut n), kResultOk);
            assert_eq!(
                std::slice::from_raw_parts(p.cast::<u8>(), n as usize),
                bytes
            );
            assert_eq!(attributes.getInt(key, &mut 0), kResultFalse);
        }
    }
}
