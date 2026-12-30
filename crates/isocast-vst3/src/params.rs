//! Reusable VST3 process lists. The COM pointers returned by ParameterChanges
//! are borrowed for one process call; the pool owns each queue throughout.
use std::collections::HashMap;
use std::ptr;
use std::sync::Mutex;

use isocast_vst3_protocol::{FRAMES, MAX_PARAMS};
use vst3::Steinberg::{Vst::*, *};
use vst3::{Class, ComWrapper};

pub type Values = HashMap<ParamID, ParamValue>;

#[derive(Default)]
struct Points {
    id: ParamID,
    values: Vec<(i32, ParamValue)>,
}

#[derive(Default)]
struct ParamValueQueue(Mutex<Points>);

impl Class for ParamValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParamValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.0.lock().unwrap().id
    }

    unsafe fn getPointCount(&self) -> i32 {
        self.0.lock().unwrap().values.len() as i32
    }

    unsafe fn getPoint(&self, index: i32, offset: *mut i32, value: *mut ParamValue) -> tresult {
        if offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        let points = self.0.lock().unwrap();
        let Some(&(sample, val)) = points.values.get(index as usize) else {
            return kResultFalse;
        };
        unsafe {
            *offset = sample;
            *value = val;
        }
        kResultOk
    }

    unsafe fn addPoint(&self, offset: i32, value: ParamValue, index: *mut i32) -> tresult {
        if !(0..=FRAMES as i32).contains(&offset) || !value.is_finite() {
            return kInvalidArgument;
        }
        let mut points = self.0.lock().unwrap();
        let idx = match points.values.binary_search_by_key(&offset, |p| p.0) {
            Ok(i) => {
                points.values[i].1 = value;
                i
            }
            Err(i) => {
                points.values.insert(i, (offset, value));
                i
            }
        };
        if let Some(index) = unsafe { index.as_mut() } {
            *index = idx as i32;
        }
        kResultOk
    }
}

#[derive(Default)]
struct Pool {
    slots: Vec<ComWrapper<ParamValueQueue>>,
    indices: HashMap<ParamID, usize>,
}

impl Pool {
    fn queue(&mut self, id: ParamID) -> Option<usize> {
        if let Some(&i) = self.indices.get(&id) {
            return Some(i);
        }
        let i = self.indices.len();
        if i >= MAX_PARAMS {
            return None;
        }
        if self.slots.len() == i {
            self.slots.push(ComWrapper::new(ParamValueQueue::default()));
        }
        let mut points = self.slots[i].0.lock().unwrap();
        points.id = id;
        points.values.clear();
        self.indices.insert(id, i);
        Some(i)
    }

    fn borrowed(&self, i: usize) -> *mut IParamValueQueue {
        if i >= self.indices.len() {
            return ptr::null_mut();
        }
        self.slots[i]
            .as_com_ref::<IParamValueQueue>()
            .unwrap()
            .as_ptr()
    }
}

#[derive(Default)]
pub struct ParamChanges(Mutex<Pool>);

impl ParamChanges {
    pub fn clear(&self) {
        self.0.lock().unwrap().indices.clear();
    }

    pub fn set_input(&self, pending: &mut Values) {
        let mut pool = self.0.lock().unwrap();
        pool.indices.clear();
        for (id, value) in pending.drain() {
            if let Some(i) = pool.queue(id) {
                pool.slots[i].0.lock().unwrap().values.push((0, value));
            }
        }
    }

    pub fn collect_output(&self, out: &mut Values) {
        let pool = self.0.lock().unwrap();
        for queue in &pool.slots[..pool.indices.len()] {
            let points = queue.0.lock().unwrap();
            if let Some(&(_, value)) = points.values.last()
                && (out.len() < MAX_PARAMS || out.contains_key(&points.id))
            {
                out.insert(points.id, value.clamp(0.0, 1.0));
            }
        }
    }
}

impl Class for ParamChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParamChanges {
    unsafe fn getParameterCount(&self) -> i32 {
        self.0.lock().unwrap().indices.len() as i32
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        self.0.lock().unwrap().borrowed(index as usize)
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut i32,
    ) -> *mut IParamValueQueue {
        let Some(&id) = (unsafe { id.as_ref() }) else {
            return ptr::null_mut();
        };
        let mut pool = self.0.lock().unwrap();
        let Some(i) = pool.queue(id) else {
            return ptr::null_mut();
        };
        if let Some(index) = unsafe { index.as_mut() } {
            *index = i as i32;
        }
        pool.borrowed(i)
    }
}

pub struct EmptyEventList;

impl Class for EmptyEventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for EmptyEventList {
    unsafe fn getEventCount(&self) -> i32 {
        0
    }
    unsafe fn getEvent(&self, _: i32, _: *mut Event) -> tresult {
        kResultFalse
    }
    unsafe fn addEvent(&self, _: *mut Event) -> tresult {
        kResultOk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_queues_reuse_storage_and_take_latest_point() {
        let changes = ComWrapper::new(ParamChanges::default());
        let list = changes.as_com_ref::<IParameterChanges>().unwrap();
        unsafe {
            let mut i = -1;
            let raw = list.addParameterData(&7, &mut i);
            assert_eq!(i, 0);
            assert_eq!(raw, list.getParameterData(0));
            assert_eq!(raw, list.addParameterData(&7, &mut i));
            let q = vst3::ComRef::from_raw(raw).unwrap();
            for (n, v) in [(3, 0.1), (1, 0.2), (3, 0.3)] {
                assert_eq!(q.addPoint(n, v, &mut i), kResultOk);
            }
            assert_eq!(q.getPointCount(), 2);
            let mut out = Values::new();
            changes.collect_output(&mut out);
            assert_eq!(out[&7], 0.3);
            changes.clear();
            assert!(list.getParameterData(0).is_null());
            changes.set_input(&mut Values::from([(8, 0.8)]));
            let q = vst3::ComRef::from_raw(list.getParameterData(0)).unwrap();
            assert_eq!(q.getParameterId(), 8);
            let (mut pos, mut val) = (-1, 0.);
            assert_eq!(q.getPoint(0, &mut pos, &mut val), kResultOk);
            assert_eq!((pos, val), (0, 0.8));
        }
    }
}
