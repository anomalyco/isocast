//! Probe and instantiate only audio effects. Controllers, instruments without
//! audio inputs, and unsupported bus layouts are not hostable classes.
use std::ffi::c_void;
use std::ptr::null_mut;

use anyhow::{Context, Result, bail, ensure};
use isocast_vst3_protocol::{ProbedClass, hex_to_tuid, tuid_to_hex};
use vst3::Steinberg::{Vst::*, *};
use vst3::{ComPtr, ComWrapper, Interface};

use crate::buses::{Layout, SAMPLE32};
use crate::check;
use crate::com::{HostApplication, narrow, wide};
use crate::module::Module;

pub struct Factory {
    base: ComPtr<IPluginFactory>,
    v2: Option<ComPtr<IPluginFactory2>>,
    v3: Option<ComPtr<IPluginFactory3>>,
    app: ComWrapper<HostApplication>,
    vendor: String,
    // Last field: all factory interfaces must be released before module exit.
    _module: Module,
}

struct Description {
    cid: TUID,
    category: String,
    name: String,
    vendor: String,
    version: String,
    subcategories: String,
}

pub struct Effect {
    pub class: ProbedClass,
    pub layout: Layout,
    pub processor: ComPtr<IAudioProcessor>,
    pub component: ComPtr<IComponent>,
}

impl Drop for Effect {
    fn drop(&mut self) {
        unsafe {
            self.component.terminate();
        }
    }
}

impl Factory {
    pub fn load(path: &str) -> Result<Self> {
        let (module, base) = Module::load(path)?;
        let v3 = base.cast::<IPluginFactory3>();
        let v2 = base.cast::<IPluginFactory2>();
        let app = ComWrapper::new(HostApplication);
        if let Some(f) = &v3 {
            unsafe {
                f.setHostContext(app.as_com_ref::<FUnknown>().unwrap().as_ptr());
            }
        }
        let mut info = unsafe { std::mem::zeroed::<PFactoryInfo>() };
        let vendor = if unsafe { base.getFactoryInfo(&mut info) } == kResultOk {
            narrow(&info.vendor)
        } else {
            String::new()
        };
        Ok(Self {
            base,
            v2,
            v3,
            app,
            vendor,
            _module: module,
        })
    }

    pub fn context(&self) -> *mut FUnknown {
        self.app.as_com_ref::<FUnknown>().unwrap().as_ptr()
    }

    pub fn create<T: Interface>(&self, id: TUID) -> Result<ComPtr<T>> {
        let mut object: *mut c_void = null_mut();
        check(
            unsafe {
                self.base
                    .createInstance(id.as_ptr(), T::IID.as_ptr().cast(), &mut object)
            },
            "createInstance",
        )?;
        unsafe { ComPtr::from_raw(object.cast()) }.context("VST3 createInstance returned null")
    }

    fn describe(&self, index: i32) -> Option<Description> {
        unsafe {
            let mut w = std::mem::zeroed::<PClassInfoW>();
            if let Some(f) = &self.v3
                && f.getClassInfoUnicode(index, &mut w) == kResultOk
            {
                return Some(Description {
                    cid: w.cid,
                    category: narrow(&w.category),
                    name: wide(&w.name),
                    vendor: wide(&w.vendor),
                    version: wide(&w.version),
                    subcategories: narrow(&w.subCategories),
                });
            }
            let mut ext = std::mem::zeroed::<PClassInfo2>();
            if let Some(f) = &self.v2
                && f.getClassInfo2(index, &mut ext) == kResultOk
            {
                return Some(Description {
                    cid: ext.cid,
                    category: narrow(&ext.category),
                    name: narrow(&ext.name),
                    vendor: narrow(&ext.vendor),
                    version: narrow(&ext.version),
                    subcategories: narrow(&ext.subCategories),
                });
            }
            let mut basic = std::mem::zeroed::<PClassInfo>();
            (self.base.getClassInfo(index, &mut basic) == kResultOk).then(|| Description {
                cid: basic.cid,
                category: narrow(&basic.category),
                name: narrow(&basic.name),
                vendor: String::new(),
                version: String::new(),
                subcategories: String::new(),
            })
        }
    }

    fn classes(&self) -> impl Iterator<Item = Description> {
        (0..unsafe { self.base.countClasses() })
            .filter_map(|i| self.describe(i))
            .filter(|d| d.category == "Audio Module Class")
    }

    fn effect(&self, desc: Description) -> Result<Effect> {
        let component = self.create::<IComponent>(desc.cid)?;
        check(
            unsafe { component.initialize(self.context()) },
            "component.initialize",
        )?;
        let inspect = || -> Result<_> {
            let p = component
                .cast::<IAudioProcessor>()
                .context("missing VST3 IAudioProcessor")?;
            ensure!(
                unsafe { p.canProcessSampleSize(SAMPLE32) } == kResultTrue,
                "VST3 effect does not support 32-bit samples"
            );
            let layout = Layout::negotiate(&component, &p)?;
            Ok((p, layout))
        };
        let (processor, layout) = inspect().inspect_err(|_| unsafe {
            component.terminate();
        })?;
        let mut class = ProbedClass {
            class_id: tuid_to_hex(desc.cid),
            name: desc.name,
            vendor: if desc.vendor.is_empty() {
                self.vendor.clone()
            } else {
                desc.vendor
            },
            version: desc.version,
            subcategories: desc
                .subcategories
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            main_inputs: 0,
            main_outputs: 0,
            sidechain_inputs: 0,
            has_sidechain: false,
        };
        layout.describe(&mut class);
        Ok(Effect {
            class,
            layout,
            processor,
            component,
        })
    }

    pub fn probe(&self) -> Vec<ProbedClass> {
        self.classes()
            .filter_map(|desc| self.effect(desc).ok().map(|e| e.class.clone()))
            .collect()
    }

    pub fn select(&self, class_id: Option<&str>) -> Result<Effect> {
        if let Some(hex) = class_id {
            let cid =
                hex_to_tuid(hex).context("class_id must be a 32-digit hexadecimal VST3 UID")?;
            let desc = self
                .classes()
                .find(|d| d.cid == cid)
                .with_context(|| format!("no VST3 audio class {hex} in bundle"))?;
            return self.effect(desc);
        }
        let mut classes = self.classes();
        let first = classes
            .next()
            .context("bundle has no VST3 audio effect classes")?;
        if classes.next().is_none() {
            return self.effect(first);
        }
        let supported = self.probe();
        if let [only] = &supported[..] {
            return self.select(Some(&only.class_id));
        }
        let names = supported
            .iter()
            .map(|c| format!("{} ({})", c.name, c.class_id))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "expected exactly one supported VST3 audio effect; found {}. Specify class_id from: {names}",
            supported.len()
        )
    }
}

impl Drop for Factory {
    fn drop(&mut self) {
        if let Some(f) = &self.v3 {
            unsafe {
                f.setHostContext(null_mut());
            }
        }
    }
}
