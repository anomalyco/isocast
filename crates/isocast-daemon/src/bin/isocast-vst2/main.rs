//! One native effect per process. Only this binary links the VST2 entry
//! point; isocastd never opens an effect as a dynamic library.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod sandbox;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn main() -> anyhow::Result<()> {
    use std::io::Write;
    let mut args = std::env::args_os().skip(1);
    let parent = args
        .next()
        .and_then(|p| p.into_string().ok()?.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("expected daemon PID"))?;
    let mut channel = sandbox::startup(parent)?;
    let digest = args
        .next()
        .and_then(|s| s.into_string().ok())
        .unwrap_or_default();
    let path = args
        .next()
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    anyhow::ensure!(path.is_absolute() && path.ends_with("effect.so") && args.next().is_none());
    let result = sandbox::image(&path, &digest).and_then(|image| {
        sandbox::restrict()?;
        effect::serve(&image, &mut channel)
    });
    if result.is_err() {
        let _ = channel.write_all(b"FAIL");
    }
    result
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
fn main() {
    eprintln!("isocast-vst2 requires Linux x86-64 or arm64");
    std::process::exit(1);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod effect {
    use std::ffi::{CString, c_void};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::ptr;

    use anyhow::{Result, ensure};
    use isocast_engine::SAMPLE_RATE;
    use isocast_engine::wasm::vst2::{FRAMES, HELLO, PACKET};

    // Public C ABI: docs.rs/vst/0.4.0/vst/api/struct.AEffect.html and
    // docs.rs/vst2-sys/latest/vst2_sys (host/effect opcodes and flags).
    // Only the prefix through processReplacing is needed.
    type Callback = unsafe extern "C" fn(*mut Effect, i32, i32, isize, *mut c_void, f32) -> isize;
    type Replace = unsafe extern "C" fn(*mut Effect, *mut *mut f32, *mut *mut f32, i32);
    type Entry = unsafe extern "C" fn(Callback) -> *mut Effect;

    #[repr(C)]
    struct Effect {
        magic: i32,
        dispatch: Option<Callback>,
        _process_set_get: [*mut c_void; 3],
        _programs: i32,
        _params: i32,
        inputs: i32,
        outputs: i32,
        flags: i32,
        _reserved: [isize; 2],
        delay: i32,
        _qualities: [i32; 2],
        _ratio: f32,
        _object: *mut c_void,
        _user: *mut c_void,
        _unique_id: i32,
        _version: i32,
        replace: Option<Replace>,
    }

    unsafe extern "C" fn host(
        _: *mut Effect,
        opcode: i32,
        _: i32,
        _: isize,
        _: *mut c_void,
        _: f32,
    ) -> isize {
        match opcode {
            1 => 2400, // VST version
            16 => SAMPLE_RATE as isize,
            17 => FRAMES as isize,
            23 => 2, // real-time processing
            _ => 0,  // no editor, events, automation or host services
        }
    }

    struct Instance {
        effect: *mut Effect,
        dispatch: Callback,
        replace: Replace,
    }

    impl Instance {
        fn open(entry: Entry) -> Result<Self> {
            // SAFETY: only the approved image's VSTPluginMain is called,
            // using the public callback ABI. The ABI requires a live
            // AEffect until close; a bad native implementation can crash
            // only this sandboxed process.
            unsafe {
                let effect = entry(host);
                ensure!(!effect.is_null() && effect.is_aligned());
                ensure!((*effect).magic == i32::from_be_bytes(*b"VstP"));
                let dispatch = (*effect)
                    .dispatch
                    .ok_or_else(|| anyhow::anyhow!("no dispatcher"))?;
                let send = |op, value, opt| dispatch(effect, op, 0, value, ptr::null_mut(), opt);
                send(0, 0, 0.0); // open
                send(10, 0, SAMPLE_RATE as f32);
                send(11, FRAMES as isize, 0.0);
                ensure!((*effect).flags & (16 | 256) == 16); // replacing, not a synth
                let replace = (*effect)
                    .replace
                    .ok_or_else(|| anyhow::anyhow!("no processReplacing"))?;
                let instance = Self {
                    effect,
                    dispatch,
                    replace,
                };
                instance.check()?;
                send(12, 1, 0.0); // resume
                send(71, 0, 0.0); // start processing
                instance.check()?;
                Ok(instance)
            }
        }

        fn check(&self) -> Result<()> {
            // SAFETY: this instance owns the still-open effect. We
            // support only fixed stereo and no internal lookahead.
            unsafe {
                ensure!(
                    (*self.effect).inputs == 2
                        && (*self.effect).outputs == 2
                        && (*self.effect).delay == 0
                );
            }
            Ok(())
        }

        fn process(&mut self, packet: &mut [u8]) -> Result<()> {
            let mut input = [[0.0; FRAMES]; 2];
            let mut output = [[0.0; FRAMES]; 2];
            let samples = packet.as_chunks_mut::<4>().0;
            for (i, sample) in samples.iter().enumerate() {
                input[i % 2][i / 2] = f32::from_le_bytes(*sample);
            }
            let mut inputs = [input[0].as_mut_ptr(), input[1].as_mut_ptr()];
            let mut outputs = [output[0].as_mut_ptr(), output[1].as_mut_ptr()];
            // SAFETY: two independent channels of FRAMES f32s apiece,
            // valid through the call, matching the checked effect format.
            unsafe {
                (self.replace)(
                    self.effect,
                    inputs.as_mut_ptr(),
                    outputs.as_mut_ptr(),
                    FRAMES as i32,
                )
            };
            self.check()?;
            for (i, sample) in samples.iter_mut().enumerate() {
                *sample = output[i % 2][i / 2].to_le_bytes();
            }
            Ok(())
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            // SAFETY: sole owner, module stays loaded for this process.
            // effClose is the final operation on this pointer.
            unsafe {
                for op in [72, 12, 1] {
                    // stop, suspend, close
                    (self.dispatch)(self.effect, op, 0, 0, ptr::null_mut(), 0.0);
                }
            }
        }
    }

    pub(super) fn serve(image: &File, channel: &mut File) -> Result<()> {
        let path = CString::new(format!("/proc/self/fd/{}", image.as_raw_fd()))?;
        // SAFETY: valid NUL-terminated strings and the approved, sealed
        // image, after sandbox installation. Never unload behind a callback.
        let entry = unsafe {
            let library = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            ensure!(!library.is_null());
            let symbol = libc::dlsym(library, c"VSTPluginMain".as_ptr());
            ensure!(!symbol.is_null());
            std::mem::transmute::<*mut c_void, Entry>(symbol)
        };
        let mut instance = Instance::open(entry)?;
        channel.write_all(HELLO)?;
        let mut expected = None;
        let mut packet = [0; PACKET + 1];
        while channel.read(&mut packet)? == PACKET {
            let number = u64::from_le_bytes(packet[..8].try_into()?);
            if expected.is_some_and(|n| n != number) {
                drop(instance);
                instance = Instance::open(entry)?;
            }
            expected = number.checked_add(1);
            instance.process(&mut packet[8..PACKET])?;
            channel.write_all(&packet[..PACKET])?;
        }
        Ok(())
    }
}
