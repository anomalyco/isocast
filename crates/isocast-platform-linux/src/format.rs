//! Linux recording capability rules shared by writers, encoders, Doctor and
//! the start preflight.

use anyhow::{Result, bail};
use isocast_protocol::{Codec, Container, Encoder as EncoderSettings};

/// Both Linux recording encoders (NVENC and OpenH264) accept the same
/// geometry and frame-rate range.
const MIN_DIMENSION: u32 = 16;
const MAX_LONG_DIMENSION: u32 = 3840;
const MAX_SHORT_DIMENSION: u32 = 2160;
const MIN_FPS: u32 = 1;
const MAX_FPS: u32 = 60;

pub(crate) fn dimensions_supported(width: u32, height: u32) -> bool {
    width >= MIN_DIMENSION
        && height >= MIN_DIMENSION
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width.max(height) <= MAX_LONG_DIMENSION
        && width.min(height) <= MAX_SHORT_DIMENSION
}

pub(crate) fn fps_supported(fps: u32) -> bool {
    (MIN_FPS..=MAX_FPS).contains(&fps)
}

fn check_container_and_codec(container: Container, encoder: &EncoderSettings) -> Result<()> {
    if !matches!(container, Container::Mov | Container::Mp4) {
        bail!("container: Linux recording supports mov, mp4");
    }
    if encoder.codec != Codec::H264 || encoder.effective_bit_depth() != 8 {
        bail!("video.encoder: Linux recording supports h264 with bit_depth = 8 only");
    }
    Ok(())
}

fn check_video(width: u32, height: u32, fps: u32) -> Result<()> {
    if !dimensions_supported(width, height) {
        bail!(
            "video.width/height: Linux H.264 requires even dimensions from 16 up to 3840x2160 (or portrait)"
        );
    }
    if !fps_supported(fps) {
        bail!("video.fps: Linux H.264 supports 1..=60");
    }
    Ok(())
}

/// The one recording-format rule: container, codec and bit depth always,
/// plus geometry and frame rate when the output size is known.
pub(crate) fn check_output(
    container: Container,
    encoder: &EncoderSettings,
    size: Option<(u32, u32, u32)>,
) -> Result<()> {
    check_container_and_codec(container, encoder)?;
    if let Some((width, height, fps)) = size {
        check_video(width, height, fps)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_limits_accept_4k60_and_portrait_and_reject_out_of_range() {
        for (width, height, fps) in [
            (16, 16, 1),
            (1920, 1080, 60),
            (3840, 2160, 60),
            (2160, 3840, 60),
            (1080, 1920, 60),
        ] {
            assert!(dimensions_supported(width, height), "{width}x{height}");
            assert!(fps_supported(fps), "{fps}");
            check_video(width, height, fps).unwrap();
        }
        for (width, height) in [
            (0, 1080),
            (14, 1080),
            (15, 1080),
            (1919, 1079),
            (3840, 2161),
            (3841, 2160),
            (4096, 2160),
            (3840, 4096),
            (7680, 4320),
        ] {
            assert!(!dimensions_supported(width, height), "{width}x{height}");
            assert!(check_video(width, height, 30).is_err(), "{width}x{height}");
        }
        for fps in [0, 61, 120, 240] {
            assert!(!fps_supported(fps), "{fps}");
            assert!(check_video(1920, 1080, fps).is_err(), "{fps}");
        }
    }

    #[test]
    fn output_check_covers_format_even_without_known_size() {
        let h264 = EncoderSettings {
            codec: Codec::H264,
            bit_depth: 8,
            ..Default::default()
        };
        assert!(check_output(Container::Mp4, &h264, None).is_ok());
        assert!(check_output(Container::Mov, &h264, Some((3840, 2160, 60))).is_ok());
        assert!(check_output(Container::Mp4, &h264, Some((4096, 2160, 30))).is_err());
        let hevc = EncoderSettings {
            codec: Codec::Hevc,
            ..Default::default()
        };
        let err = check_output(Container::Mp4, &hevc, None).unwrap_err();
        assert!(
            err.to_string().contains("h264 with bit_depth = 8 only"),
            "{err}"
        );
        let ten_bit = EncoderSettings {
            codec: Codec::H264,
            bit_depth: 10,
            ..Default::default()
        };
        assert!(check_output(Container::Mp4, &ten_bit, None).is_err());
    }
}
