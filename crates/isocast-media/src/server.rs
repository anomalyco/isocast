use std::{
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
};

use crate::decoder;
use anyhow::{Result, bail, ensure};
use isocast_media_protocol::{Header, MediaPart, read_header, write_record};

pub(super) fn serve(out: &mut std::fs::File, operation: &str) -> Result<()> {
    let mut input = io::stdin().lock();
    decoder::init()?;
    write_record(out, b"INIT", &[])?;
    if operation == "check" {
        let json = serde_json::to_vec(&decoder::decoders_check())?;
        return Ok(write_record(out, b"CHCK", &[&json])?);
    }
    let Header::Path(len) = read_header(&mut input)? else {
        bail!("expected media path")
    };
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    let path = Path::new(std::ffi::OsStr::from_bytes(&bytes));
    let part = match operation {
        "info" => {
            let info = decoder::media_info(path)?;
            let json = serde_json::to_vec(&(
                info.video,
                info.audio,
                u64::try_from(info.duration.as_nanos())?,
            ))?;
            return Ok(write_record(out, b"INFO", &[&json])?);
        }
        "video" => MediaPart::Video,
        "audio" => MediaPart::Audio,
        _ => bail!("unknown media operation"),
    };
    let mut reader = decoder::open_media(path, part)?;
    let mut test_stdout = std::env::var_os("ISOCAST_TEST_MEDIA_STDOUT").is_some();
    write_record(out, b"REDY", &[])?;
    loop {
        ensure!(read_header(&mut input)? == Header::Next, "expected NEXT");
        let wrote = match part {
            MediaPart::Video => reader.write_next_video(out, || {
                if std::mem::take(&mut test_stdout) {
                    gstreamer::glib::g_print!("isocast-media: decoded sample stdout probe\n");
                }
            })?,
            MediaPart::Audio => reader.write_next_audio(out)?,
        };
        if wrote {
            continue;
        }
        return Ok(write_record(out, b"END!", &[])?);
    }
}
