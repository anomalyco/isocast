//! A helper loads one image. Keep it mapped through process exit: unloading
//! third-party TLS destructors or Objective-C classes is unsafe.
use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use vst3::{ComPtr, Steinberg::IPluginFactory};

type GetFactory = unsafe extern "system" fn() -> *mut IPluginFactory;
type Exit = unsafe extern "system" fn() -> bool;

pub struct Module {
    exit: Option<Exit>,
    #[cfg(target_os = "macos")]
    _bundle: objc2_core_foundation::CFRetained<objc2_core_foundation::CFBundle>,
}

fn contained_binary(bundle: &Path, binary: &Path) -> Result<PathBuf> {
    let path = binary
        .canonicalize()
        .with_context(|| format!("VST3 executable {}", binary.display()))?;
    ensure!(
        path.is_file(),
        "VST3 executable {} is not a file",
        path.display()
    );
    ensure!(
        if bundle.is_dir() {
            path.starts_with(bundle)
        } else {
            path == bundle
        },
        "VST3 executable escapes its bundle: {}",
        path.display()
    );
    Ok(path)
}

impl Module {
    pub fn load(path: &str) -> Result<(Self, ComPtr<IPluginFactory>)> {
        let bundle = Path::new(path)
            .canonicalize()
            .with_context(|| format!("VST3 bundle {path}"))?;
        ensure!(
            bundle
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("vst3")),
            "expected a .vst3 bundle"
        );
        let stem = bundle.file_stem().context("missing VST3 bundle name")?;

        #[cfg(target_os = "macos")]
        let (cf_bundle, binary) = {
            use objc2_core_foundation::{CFBundle, CFURL};
            use std::os::unix::ffi::OsStrExt;
            ensure!(bundle.is_dir(), "macOS VST3 bundles must be directories");
            let bytes = bundle.as_os_str().as_bytes();
            let url = unsafe {
                CFURL::from_file_system_representation(
                    None,
                    bytes.as_ptr(),
                    bytes.len() as isize,
                    true,
                )
            }
            .context("cannot create VST3 bundle URL")?;
            let cf = CFBundle::new(None, Some(&url)).context("cannot create VST3 CFBundle")?;
            let path = if let Some(url) = cf.executable_url() {
                let mut buf = [0; libc::PATH_MAX as usize];
                ensure!(
                    unsafe {
                        url.file_system_representation(true, buf.as_mut_ptr(), buf.len() as isize)
                    },
                    "invalid VST3 executable URL"
                );
                PathBuf::from(std::ffi::OsStr::from_bytes(
                    CStr::from_bytes_until_nul(&buf)?.to_bytes(),
                ))
            } else {
                bundle.join("Contents/MacOS").join(stem)
            };
            (cf, path)
        };
        #[cfg(target_os = "linux")]
        let binary = if bundle.is_dir() {
            let mut file = stem.to_owned();
            file.push(".so");
            bundle
                .join("Contents")
                .join(format!("{}-linux", std::env::consts::ARCH))
                .join(file)
        } else {
            bundle.clone()
        };
        #[cfg(windows)]
        let binary = if bundle.is_dir() {
            let mut file = stem.to_owned();
            file.push(".vst3");
            let contents = bundle.join("Contents");
            #[cfg(target_arch = "aarch64")]
            let arch = if contents.join("arm64-win").join(&file).is_file() {
                "arm64-win"
            } else {
                "arm64ec-win"
            };
            #[cfg(not(target_arch = "aarch64"))]
            let arch = "x86_64-win";
            contents.join(arch).join(file)
        } else {
            bundle.clone()
        };
        let binary = contained_binary(&bundle, &binary)?;
        let handle = open(&binary)?;
        // VST3 exports use the platform calling convention. An entry point
        // that declines initialization must not receive a matching exit.
        unsafe {
            let get = symbol(handle, c"GetPluginFactory")
                .context("missing VST3 GetPluginFactory export")?;
            let get = std::mem::transmute::<*mut c_void, GetFactory>(get);
            #[cfg(target_os = "macos")]
            let (entry, exit, arg) = (
                c"bundleEntry",
                c"bundleExit",
                objc2_core_foundation::CFRetained::as_ptr(&cf_bundle)
                    .as_ptr()
                    .cast(),
            );
            #[cfg(target_os = "linux")]
            let (entry, exit, arg) = (c"ModuleEntry", c"ModuleExit", handle);
            #[cfg(windows)]
            let (entry, exit) = (c"InitDll", c"ExitDll");
            if let Some(ptr) = symbol(handle, entry) {
                #[cfg(unix)]
                let entered = std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "system" fn(*mut c_void) -> bool,
                >(ptr)(arg);
                #[cfg(windows)]
                let entered =
                    std::mem::transmute::<*mut c_void, unsafe extern "system" fn() -> bool>(ptr)();
                ensure!(entered, "VST3 {} failed", entry.to_string_lossy());
            }
            let module = Self {
                exit: symbol(handle, exit).map(|ptr| std::mem::transmute::<*mut c_void, Exit>(ptr)),
                #[cfg(target_os = "macos")]
                _bundle: cf_bundle,
            };
            let factory = ComPtr::from_raw(get()).context("GetPluginFactory returned null")?;
            Ok((module, factory))
        }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if let Some(exit) = self.exit {
            unsafe {
                exit();
            }
        }
    }
}

#[cfg(unix)]
fn open(path: &Path) -> Result<*mut c_void> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        let err = unsafe { libc::dlerror() };
        let detail = if err.is_null() {
            "unknown dlopen error".into()
        } else {
            unsafe { CStr::from_ptr(err) }.to_string_lossy()
        };
        anyhow::bail!("loading {}: {detail}", path.display());
    }
    Ok(handle)
}

#[cfg(windows)]
fn open(path: &Path) -> Result<*mut c_void> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };
    let mut name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // Keep verbatim UNC paths intact. Containment was checked before removing
    // the Windows canonicalization prefix from ordinary drive paths.
    if matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::VerbatimDisk(_)))
    {
        name.drain(..4);
    }
    let handle = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "loading {}",
                String::from_utf16_lossy(&name[..name.len() - 1])
            )
        });
    }
    Ok(handle)
}

fn symbol(handle: *mut c_void, name: &CStr) -> Option<*mut c_void> {
    #[cfg(unix)]
    {
        let p = unsafe { libc::dlsym(handle, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(handle, name.as_ptr().cast())
            .map(|p| p as *mut c_void)
    }
}
