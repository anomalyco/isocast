//! Processor and split-controller chunks have independent wire limits.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use isocast_vst3_protocol::{MAX_STATE_BASE64_LEN, MAX_STATE_BYTES, StateSnapshot};
use vst3::ComPtr;
use vst3::Steinberg::{Vst::*, *};

use crate::check;
use crate::com::MemoryStream;

fn decode(text: Option<&str>) -> Result<Option<Vec<u8>>> {
    let Some(text) = text.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    ensure!(
        text.len() <= MAX_STATE_BASE64_LEN,
        "VST3 state exceeds {MAX_STATE_BYTES} bytes"
    );
    let bytes = STANDARD.decode(text).context("invalid VST3 state base64")?;
    ensure!(
        bytes.len() <= MAX_STATE_BYTES,
        "VST3 state exceeds {MAX_STATE_BYTES} bytes"
    );
    Ok(Some(bytes))
}

fn read_chunk(get: impl FnOnce(*mut IBStream) -> tresult) -> Result<Option<Vec<u8>>> {
    let stream = MemoryStream::new(Vec::new());
    let code = get(stream.as_com_ref::<IBStream>().unwrap().as_ptr());
    // Some plugins ignore failing writes and still return success.
    let bytes = stream.take()?;
    if code == kNotImplemented {
        return Ok(None);
    }
    check(code, "getState")?;
    Ok((!bytes.is_empty()).then_some(bytes))
}

fn write_chunk(
    bytes: Vec<u8>,
    method: &str,
    set: impl FnOnce(*mut IBStream) -> tresult,
) -> Result<()> {
    let stream = MemoryStream::new(bytes);
    let code = set(stream.as_com_ref::<IBStream>().unwrap().as_ptr());
    if code != kNotImplemented {
        check(code, method)?;
    }
    Ok(())
}

pub struct Chunks {
    component: Option<Vec<u8>>,
    controller: Option<Vec<u8>>,
}

impl Chunks {
    pub fn decode(snapshot: &StateSnapshot) -> Result<Self> {
        Ok(Self {
            component: decode(snapshot.state.as_deref())?,
            controller: decode(snapshot.controller_state.as_deref())?,
        })
    }

    pub fn capture(
        component: &ComPtr<IComponent>,
        split: Option<&ComPtr<IEditController>>,
    ) -> Result<Self> {
        let component =
            read_chunk(|s| unsafe { component.getState(s) }).context("component state")?;
        let controller = match split {
            Some(c) => read_chunk(|s| unsafe { c.getState(s) }).context("controller state")?,
            None => None,
        };
        Ok(Self {
            component,
            controller,
        })
    }

    pub fn encode(self) -> StateSnapshot {
        StateSnapshot {
            state: self.component.map(|b| STANDARD.encode(b)),
            controller_state: self.controller.map(|b| STANDARD.encode(b)),
        }
    }

    pub fn restore(
        self,
        component: &ComPtr<IComponent>,
        split: Option<&ComPtr<IEditController>>,
        initial: bool,
    ) -> Result<()> {
        if let Some(bytes) = self.component {
            if let Some(c) = split {
                write_chunk(bytes.clone(), "component.setState", |s| unsafe {
                    component.setState(s)
                })?;
                write_chunk(bytes, "controller.setComponentState", |s| unsafe {
                    c.setComponentState(s)
                })?;
            } else {
                write_chunk(bytes, "component.setState", |s| unsafe {
                    component.setState(s)
                })?;
            }
        } else if initial
            && let Some(c) = split
            && let Ok(Some(bytes)) = read_chunk(|s| unsafe { component.getState(s) })
        {
            // The default-state sync is optional; plugins may not support it.
            let _ = write_chunk(bytes, "controller.setComponentState", |s| unsafe {
                c.setComponentState(s)
            });
        }
        if let (Some(c), Some(bytes)) = (split, self.controller) {
            write_chunk(bytes, "controller.setState", |s| unsafe { c.setState(s) })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_or_oversized_chunks_including_padding_boundary() {
        assert!(decode(Some("??")).is_err());
        assert_eq!(decode(Some("")).unwrap(), None);
        let encoded = STANDARD.encode(vec![0; MAX_STATE_BYTES + 1]);
        assert_eq!(encoded.len(), MAX_STATE_BASE64_LEN);
        assert!(decode(Some(&encoded)).is_err());
    }
}
