//! Select hardware before opening an output; never switch codecs mid-file.

use std::time::Duration;

use anyhow::{Context, Result};
use isocast_engine::{EncodedVideo, LiveVideoSpec, Time, VideoEncoder};
use isocast_protocol::CanvasId;

use crate::{encoder, frames::Frame, nvenc};

pub enum Encoder {
    Nvenc(Box<nvenc::Encoder>),
    Software(Box<encoder::Encoder>),
}

impl Encoder {
    pub fn new(spec: &LiveVideoSpec) -> Result<Self> {
        if let Some(reason) = nvenc::permanently_unavailable() {
            return encoder::Encoder::new(spec)
                .map(|encoder| Self::Software(Box::new(encoder)))
                .with_context(|| {
                    format!("OpenH264 fallback failed (NVENC unavailable: {reason})")
                });
        }
        match nvenc::Encoder::new(spec) {
            Ok(encoder) => Ok(Self::Nvenc(Box::new(encoder))),
            Err(error) => {
                if nvenc::permanently_unavailable().is_none() {
                    isocast_diagnostics::output::deferred(
                        "info",
                        module_path!(),
                        format!("NVENC live encoder could not open; using OpenH264: {error:#}"),
                    );
                }
                encoder::Encoder::new(spec)
                    .map(|encoder| Self::Software(Box::new(encoder)))
                    .with_context(|| {
                        format!("OpenH264 fallback failed after NVENC error: {error:#}")
                    })
            }
        }
    }

    pub(crate) fn recording(width: u32, height: u32, fps: u32, quality: u8) -> Result<Self> {
        if let Some(reason) = nvenc::permanently_unavailable() {
            return encoder::Encoder::recording(width, height, fps, quality)
                .map(|encoder| Self::Software(Box::new(encoder)))
                .with_context(|| {
                    format!("OpenH264 fallback failed (NVENC unavailable: {reason})")
                });
        }
        match nvenc::Encoder::recording(width, height, fps, quality) {
            Ok(encoder) => Ok(Self::Nvenc(Box::new(encoder))),
            Err(error) => {
                if nvenc::permanently_unavailable().is_none() {
                    isocast_diagnostics::output::deferred(
                        "warn",
                        module_path!(),
                        format!(
                            "NVENC recording encoder could not open although NVENC is available; using OpenH264 (previews or other applications may hold the available sessions): {error:#}"
                        ),
                    );
                }
                encoder::Encoder::recording(width, height, fps, quality)
                    .map(|encoder| Self::Software(Box::new(encoder)))
                    .with_context(|| {
                        format!("OpenH264 fallback failed after NVENC error: {error:#}")
                    })
            }
        }
    }

    pub(crate) fn decoder_config(&self) -> Result<Vec<u8>> {
        match self {
            Self::Nvenc(encoder) => encoder.decoder_config(),
            Self::Software(encoder) => encoder.decoder_config(),
        }
    }

    pub(crate) fn hardware_accelerated(&self) -> bool {
        matches!(self, Self::Nvenc(_))
    }

    pub(crate) fn has_priority(&self) -> bool {
        matches!(self, Self::Nvenc(encoder) if encoder.has_priority())
    }

    pub(crate) fn release_stale_pressure(&mut self) {
        if let Self::Nvenc(encoder) = self {
            encoder.release_stale_pressure();
        }
    }

    pub(crate) fn clear_priority(&mut self) {
        if let Self::Nvenc(encoder) = self {
            encoder.clear_priority();
        }
    }
}

impl VideoEncoder for Encoder {
    type Frame = Frame;

    fn intentional_video_drops(&self) -> u64 {
        match self {
            Self::Nvenc(encoder) => encoder.intentional_video_drops(),
            Self::Software(encoder) => encoder.intentional_video_drops(),
        }
    }

    fn prioritize_video(&mut self, canvas: CanvasId) {
        match self {
            Self::Nvenc(encoder) => encoder.prioritize_video(canvas),
            Self::Software(encoder) => encoder.prioritize_video(canvas),
        }
    }

    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        match self {
            Self::Nvenc(encoder) => encoder.encode(frame, pts, keyframe),
            Self::Software(encoder) => encoder.encode(frame, pts, keyframe),
        }
    }

    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        match self {
            Self::Nvenc(encoder) => encoder.receive(),
            Self::Software(encoder) => encoder.receive(),
        }
    }

    fn receive_timeout(&mut self, timeout: Duration) -> Result<Option<EncodedVideo>> {
        match self {
            Self::Nvenc(encoder) => encoder.receive_timeout(timeout),
            Self::Software(encoder) => encoder.receive_timeout(timeout),
        }
    }

    fn dropped(&self) -> u64 {
        match self {
            Self::Nvenc(encoder) => encoder.dropped(),
            Self::Software(encoder) => encoder.dropped(),
        }
    }

    fn rate_uncertain(&self) -> bool {
        match self {
            Self::Nvenc(encoder) => encoder.rate_uncertain(),
            Self::Software(encoder) => encoder.rate_uncertain(),
        }
    }

    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        match self {
            Self::Nvenc(encoder) => encoder.set_rate(fps, bitrate_kbps),
            Self::Software(encoder) => encoder.set_rate(fps, bitrate_kbps),
        }
    }
}
