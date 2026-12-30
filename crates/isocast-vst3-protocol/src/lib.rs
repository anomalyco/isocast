//! Wire protocol between `isocastd` and the isolated `isocast-vst3` helper.
//!
//! Each helper receives one JSON [`InitMessage`] line on `stdin` (which then
//! stays open as a parent-death pipe: EOF stops the helper). All protocol
//! traffic travels over dedicated local sockets/named pipes, never `stdout` or
//! `stderr`, because third-party VST3 plugins may print to either at any time.
//!
//! In `Host` mode, control messages and audio blocks use separate channels so
//! a slow editor open or state chunk never stalls a 10 ms audio block.

pub mod transport;

use std::ffi::c_char;
use std::io::{self, BufRead, Read, Write};

use serde::{Deserialize, Serialize};

/// Wire protocol version; both sides reject mismatches.
pub const PROTOCOL_VERSION: u32 = 1;
/// Engine audio sample rate (Hz).
pub const SAMPLE_RATE: u32 = 48_000;
/// Frames per audio IPC block (10 ms at 48 kHz, matching `AUDIO_CHUNK`).
pub const FRAMES: usize = 480;
/// Interleaved stereo `f32` samples per audio block.
pub const STEREO_SAMPLES: usize = FRAMES * 2;
/// Maximum decoded size of either `IComponent` or `IEditController` state (1 MiB).
pub const MAX_STATE_BYTES: usize = 1024 * 1024;
/// Maximum base64 length for [`MAX_STATE_BYTES`] (with padding).
pub const MAX_STATE_BASE64_LEN: usize = MAX_STATE_BYTES.div_ceil(3) * 4;
/// Maximum plugin-reported latency in samples (1 s at 48 kHz).
pub const MAX_PLUGIN_LATENCY: u32 = SAMPLE_RATE;
/// Maximum length of a single JSON control frame (4 MiB).
pub const MAX_CTRL_FRAME: usize = 4 * 1024 * 1024;
/// Maximum length of the initial JSON line on `stdin` (4 MiB).
pub const MAX_INIT_LINE: usize = 4 * 1024 * 1024;
/// Maximum number of parameters returned for one plugin instance.
pub const MAX_PARAMS: usize = 4096;

/// One interleaved stereo audio block (`[L0, R0, L1, R1, ...]`).
pub type Samples = [f32; STEREO_SAMPLES];

const AUDIO_REQ_MAGIC: [u8; 4] = *b"V3AQ";
const AUDIO_REP_MAGIC: [u8; 4] = *b"V3AR";
const AUDIO_REQ_HEADER: usize = 16; // magic(4) + number(8) + flags(4)
const AUDIO_REP_HEADER: usize = 20; // magic(4) + number(8) + latency(4) + flags(4)
const SAMPLES_BYTES: usize = STEREO_SAMPLES * 4;

/// A sidechain stereo block immediately follows the main stereo block.
pub const AUDIO_FLAG_SIDECHAIN: u32 = 1 << 0;
/// Flush/reset plugin DSP state before processing this block (gap or privacy cut).
pub const AUDIO_FLAG_RESET: u32 = 1 << 1;

/// Helper was briefly paused (e.g. applying `setState`) and did not produce wet
/// output; the engine should emit its latency-aligned dry copy for this block.
pub const REPLY_FLAG_BYPASSED: u32 = 1 << 0;

/// Sent as a single newline-terminated JSON line on the helper's `stdin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitMessage {
    pub version: u32,
    /// 32 lowercase hex digits (128 random bits) authenticating both channels.
    pub token: String,
    pub ctrl_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_endpoint: Option<String>,
    pub mode: InitMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InitMode {
    Probe { bundle_path: String },
    Host(HostConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub bundle_path: String,
    /// Canonical 32-char uppercase hex VST3 class ID; if `None`, the bundle
    /// must expose exactly one supported audio effect class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_id: Option<String>,
    pub sample_rate: u32,
    pub max_block_size: u32,
    /// Activate the plugin's first `kAux` audio input bus when present.
    #[serde(default)]
    pub sidechain_enabled: bool,
    /// Base64-encoded `IComponent` state to restore before activation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Base64-encoded `IEditController` state to restore before activation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_state: Option<String>,
    /// Window title shown when the plugin's native editor is opened.
    #[serde(default)]
    pub title: String,
}

/// One supported VST3 audio effect class inside a `.vst3` bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedClass {
    /// Canonical 32-char uppercase hex UID (matching Steinberg `FUID::toString`
    /// and `moduleinfo.json` across macOS, Windows, and Linux).
    pub class_id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub subcategories: Vec<String>,
    pub main_inputs: u32,
    pub main_outputs: u32,
    pub sidechain_inputs: u32,
    pub has_sidechain: bool,
}

/// Reply sent on the control channel in `Probe` mode before exiting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeResult {
    Ok { classes: Vec<ProbedClass> },
    Err { message: String },
}

/// One parameter exposed by `IEditController`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamInfo {
    pub id: u32,
    pub title: String,
    pub short_title: String,
    pub units: String,
    /// Normalized value in `0.0..=1.0`.
    pub value: f64,
    /// Default normalized value in `0.0..=1.0`.
    pub default_value: f64,
    /// Plugin-formatted value (e.g. `"-6.0"` or `"On"`).
    pub display: String,
    /// `0` for continuous, `1` for toggle, `> 1` for discrete steps.
    pub step_count: i32,
    pub automatable: bool,
    pub read_only: bool,
    pub is_bypass: bool,
    pub is_list: bool,
    pub hidden: bool,
}

/// Base64-encoded plugin state snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_state: Option<String>,
}

/// Request from `isocastd` to `isocast-vst3` on the control channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtrlRequest {
    pub id: u64,
    #[serde(flatten)]
    pub cmd: CtrlCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum CtrlCommand {
    GetParams,
    SetParam {
        param_id: u32,
        value: f64,
    },
    GetState,
    SetState(StateSnapshot),
    SetSidechain {
        enabled: bool,
    },
    OpenEditor {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    CloseEditor,
    Shutdown,
}

/// Message from `isocast-vst3` to `isocastd` on the control channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CtrlMessage {
    /// Sent once right after loading and activating the plugin in `Host` mode.
    Ready {
        class: ProbedClass,
        latency_samples: u32,
    },
    /// Sent instead of `Ready` if initialization failed; the helper then exits.
    InitFailed { message: String },
    /// Reply matching a [`CtrlRequest::id`].
    Reply { id: u64, result: CtrlResult },
    /// Unsolicited notification from the plugin or its editor window.
    Event(CtrlEvent),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CtrlResult {
    Ok,
    Params {
        editor_open: bool,
        latency_samples: u32,
        params: Vec<ParamInfo>,
    },
    ParamSet {
        param: ParamInfo,
        snapshot: StateSnapshot,
    },
    State(StateSnapshot),
    Editor {
        open: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    Err {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CtrlEvent {
    /// Plugin state changed (e.g. user adjusted a control in the native GUI),
    /// debounced after `endEdit` or flushed on editor close.
    StateChanged(StateSnapshot),
    /// The native editor window was closed (by the user or by `CloseEditor`).
    EditorClosed,
    /// The plugin reported a new latency via `restartComponent(kLatencyChanged)`.
    LatencyChanged { latency_samples: u32 },
}

/// Write one length-prefixed (u32 LE) JSON frame, enforcing [`MAX_CTRL_FRAME`].
pub fn write_json_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if bytes.len() > MAX_CTRL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "VST3 control frame too large ({} bytes, max {MAX_CTRL_FRAME})",
                bytes.len()
            ),
        ));
    }
    let len = (bytes.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(&bytes)?;
    writer.flush()
}

/// Read one length-prefixed (u32 LE) JSON frame, enforcing [`MAX_CTRL_FRAME`]
/// before allocating.
pub fn read_json_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CTRL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid VST3 control frame length {len} (max {MAX_CTRL_FRAME})"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Read a single bounded newline-terminated line from `reader` (for `stdin` init).
/// Uses buffered reads so large base64 state chunks avoid per-byte syscalls.
pub fn read_init_line<R: BufRead>(reader: &mut R) -> io::Result<InitMessage> {
    let mut buf = Vec::with_capacity(512);
    loop {
        let available = match reader.fill_buf() {
            Ok([]) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF before VST3 init line",
                ));
            }
            Ok(chunk) => chunk,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_INIT_LINE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "VST3 init line exceeds limit",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len() + available.len() > MAX_INIT_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "VST3 init line exceeds limit",
            ));
        }
        let len = available.len();
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    let msg: InitMessage = serde_json::from_slice(&buf)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if msg.version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "VST3 protocol version mismatch: got {}, expected {PROTOCOL_VERSION}",
                msg.version
            ),
        ));
    }
    Ok(msg)
}

/// Write one binary audio request block in a single contiguous buffer.
pub fn write_audio_request<W: Write>(
    writer: &mut W,
    number: u64,
    reset: bool,
    main: &Samples,
    sidechain: Option<&Samples>,
) -> io::Result<()> {
    let mut flags = 0u32;
    if sidechain.is_some() {
        flags |= AUDIO_FLAG_SIDECHAIN;
    }
    if reset {
        flags |= AUDIO_FLAG_RESET;
    }
    let mut buf = [0u8; AUDIO_REQ_HEADER + SAMPLES_BYTES * 2];
    buf[0..4].copy_from_slice(&AUDIO_REQ_MAGIC);
    buf[4..12].copy_from_slice(&number.to_le_bytes());
    buf[12..16].copy_from_slice(&flags.to_le_bytes());
    encode_samples(
        main,
        &mut buf[AUDIO_REQ_HEADER..AUDIO_REQ_HEADER + SAMPLES_BYTES],
    );
    let total = if let Some(sc) = sidechain {
        encode_samples(
            sc,
            &mut buf[AUDIO_REQ_HEADER + SAMPLES_BYTES..AUDIO_REQ_HEADER + SAMPLES_BYTES * 2],
        );
        AUDIO_REQ_HEADER + SAMPLES_BYTES * 2
    } else {
        AUDIO_REQ_HEADER + SAMPLES_BYTES
    };
    writer.write_all(&buf[..total])?;
    writer.flush()
}

/// Header returned by [`read_audio_request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRequestMeta {
    pub number: u64,
    pub has_sidechain: bool,
    pub reset: bool,
}

/// Read one binary audio request block into caller-owned buffers (zero heap alloc).
pub fn read_audio_request<R: Read>(
    reader: &mut R,
    main: &mut Samples,
    sidechain: &mut Samples,
) -> io::Result<AudioRequestMeta> {
    let mut head = [0u8; AUDIO_REQ_HEADER];
    reader.read_exact(&mut head)?;
    if head[0..4] != AUDIO_REQ_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad VST3 audio request magic",
        ));
    }
    let number = u64::from_le_bytes(head[4..12].try_into().unwrap());
    let flags = u32::from_le_bytes(head[12..16].try_into().unwrap());
    if flags & !(AUDIO_FLAG_SIDECHAIN | AUDIO_FLAG_RESET) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown VST3 audio request flags {flags:#x}"),
        ));
    }
    let mut raw = [0u8; SAMPLES_BYTES];
    reader.read_exact(&mut raw)?;
    decode_samples(&raw, main);
    let has_sidechain = flags & AUDIO_FLAG_SIDECHAIN != 0;
    if has_sidechain {
        reader.read_exact(&mut raw)?;
        decode_samples(&raw, sidechain);
    } else {
        sidechain.fill(0.0);
    }
    Ok(AudioRequestMeta {
        number,
        has_sidechain,
        reset: flags & AUDIO_FLAG_RESET != 0,
    })
}

/// Header returned by [`read_audio_reply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioReplyMeta {
    pub number: u64,
    pub latency_samples: u32,
    pub bypassed: bool,
}

/// Write one binary audio reply block in a single contiguous buffer.
pub fn write_audio_reply<W: Write>(
    writer: &mut W,
    number: u64,
    latency_samples: u32,
    bypassed: bool,
    main: &Samples,
) -> io::Result<()> {
    let flags = if bypassed { REPLY_FLAG_BYPASSED } else { 0 };
    let latency = latency_samples.min(MAX_PLUGIN_LATENCY);
    let mut buf = [0u8; AUDIO_REP_HEADER + SAMPLES_BYTES];
    buf[0..4].copy_from_slice(&AUDIO_REP_MAGIC);
    buf[4..12].copy_from_slice(&number.to_le_bytes());
    buf[12..16].copy_from_slice(&latency.to_le_bytes());
    buf[16..20].copy_from_slice(&flags.to_le_bytes());
    encode_samples(main, &mut buf[AUDIO_REP_HEADER..]);
    writer.write_all(&buf)?;
    writer.flush()
}

/// Read one binary audio reply block into `main` (zero heap alloc).
pub fn read_audio_reply<R: Read>(reader: &mut R, main: &mut Samples) -> io::Result<AudioReplyMeta> {
    let mut buf = [0u8; AUDIO_REP_HEADER + SAMPLES_BYTES];
    reader.read_exact(&mut buf)?;
    if buf[0..4] != AUDIO_REP_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad VST3 audio reply magic",
        ));
    }
    let number = u64::from_le_bytes(buf[4..12].try_into().unwrap());
    let latency_samples =
        u32::from_le_bytes(buf[12..16].try_into().unwrap()).min(MAX_PLUGIN_LATENCY);
    let flags = u32::from_le_bytes(buf[16..20].try_into().unwrap());
    if flags & !REPLY_FLAG_BYPASSED != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown VST3 audio reply flags {flags:#x}"),
        ));
    }
    decode_samples(&buf[AUDIO_REP_HEADER..], main);
    Ok(AudioReplyMeta {
        number,
        latency_samples,
        bypassed: flags & REPLY_FLAG_BYPASSED != 0,
    })
}

#[inline]
fn encode_samples(src: &Samples, dst: &mut [u8]) {
    for (chunk, sample) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.iter()) {
        *chunk = sample.to_le_bytes();
    }
}

#[inline]
fn decode_samples(src: &[u8], dst: &mut Samples) {
    for (sample, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        *sample = f32::from_le_bytes(*chunk);
    }
}

/// Format a platform-order VST3 `TUID` (`[c_char; 16]`, where `c_char` is `u8`
/// on Linux arm64 and `i8` elsewhere) as the canonical 32-char uppercase hex
/// string (matching Steinberg `FUID::toString` and `moduleinfo.json`:
/// big-endian `(l1, l2, l3, l4)` on every OS, converting from COM mixed-endian
/// on Windows).
#[allow(clippy::unnecessary_cast)]
pub fn tuid_to_hex(tuid: [c_char; 16]) -> String {
    let b = tuid.map(|x| x as u8);
    let canonical = if cfg!(target_os = "windows") {
        [
            b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13],
            b[14], b[15],
        ]
    } else {
        b
    };
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(32);
    for byte in canonical {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Parse a canonical 32-char hex VST3 class ID (case-insensitive) into a
/// platform-order `TUID` (`[c_char; 16]`).
#[allow(clippy::unnecessary_cast)]
pub fn hex_to_tuid(hex: &str) -> Option<[c_char; 16]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut c = [0u8; 16];
    for (i, slot) in c.iter_mut().enumerate() {
        *slot = (nibble(bytes[i * 2])? << 4) | nibble(bytes[i * 2 + 1])?;
    }
    let raw = if cfg!(target_os = "windows") {
        [
            c[3], c[2], c[1], c[0], c[5], c[4], c[7], c[6], c[8], c[9], c[10], c[11], c[12], c[13],
            c[14], c[15],
        ]
    } else {
        c
    };
    Some(raw.map(|x| x as c_char))
}

/// Constant-time equality for equal-length authentication tokens.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn audio_frames_round_trip_with_and_without_sidechain() {
        let mut main = [0.0f32; STEREO_SAMPLES];
        let mut sc = [0.0f32; STEREO_SAMPLES];
        for i in 0..STEREO_SAMPLES {
            main[i] = (i as f32) * 0.001 - 0.5;
            sc[i] = -((i as f32) * 0.0005);
        }
        let mut wire = Vec::new();
        write_audio_request(&mut wire, 42, true, &main, Some(&sc)).unwrap();
        let mut out_main = [0.0f32; STEREO_SAMPLES];
        let mut out_sc = [1.0f32; STEREO_SAMPLES];
        let meta = read_audio_request(&mut Cursor::new(&wire), &mut out_main, &mut out_sc).unwrap();
        assert_eq!(
            meta,
            AudioRequestMeta {
                number: 42,
                has_sidechain: true,
                reset: true,
            }
        );
        assert_eq!(out_main, main);
        assert_eq!(out_sc, sc);

        wire.clear();
        write_audio_request(&mut wire, 43, false, &main, None).unwrap();
        let meta = read_audio_request(&mut Cursor::new(&wire), &mut out_main, &mut out_sc).unwrap();
        assert!(!meta.has_sidechain && !meta.reset);
        assert!(out_sc.iter().all(|&s| s == 0.0));

        wire.clear();
        write_audio_reply(&mut wire, 43, 99_999, true, &main).unwrap();
        let rep = read_audio_reply(&mut Cursor::new(&wire), &mut out_main).unwrap();
        assert_eq!(
            rep,
            AudioReplyMeta {
                number: 43,
                latency_samples: MAX_PLUGIN_LATENCY,
                bypassed: true,
            }
        );
        assert_eq!(out_main, main);
    }

    #[test]
    fn json_frame_rejects_oversized_and_zero_length() {
        let mut bad = Cursor::new(0u32.to_le_bytes());
        assert!(read_json_frame::<_, CtrlMessage>(&mut bad).is_err());
        let mut huge = Cursor::new(((MAX_CTRL_FRAME + 1) as u32).to_le_bytes());
        assert!(read_json_frame::<_, CtrlMessage>(&mut huge).is_err());

        let mut buf = Vec::new();
        let req = CtrlRequest {
            id: 7,
            cmd: CtrlCommand::SetParam {
                param_id: 3,
                value: 0.25,
            },
        };
        write_json_frame(&mut buf, &req).unwrap();
        let got: CtrlRequest = read_json_frame(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(got.id, 7);
    }

    #[test]
    fn tuid_hex_round_trips() {
        let s = "0123456789ABCDEF0011223344556677";
        let tuid = hex_to_tuid(&s.to_lowercase()).unwrap();
        assert_eq!(tuid_to_hex(tuid), s);
        assert!(hex_to_tuid("0123").is_none());
        assert!(hex_to_tuid("ZZZZ456789ABCDEF0011223344556677").is_none());
    }

    #[test]
    fn local_transport_round_trips_and_rejects_bad_token() {
        let server = transport::Server::bind(true).unwrap();
        let ctrl_ep = server.ctrl_endpoint().to_owned();
        let audio_ep = server.audio_endpoint().unwrap().to_owned();
        let token = server.token().to_owned();
        let pid = std::process::id();
        let handle = std::thread::spawn(move || {
            let mut c = transport::Channel::connect(
                &ctrl_ep,
                transport::Role::Control,
                &token,
                std::time::Duration::from_secs(2),
            )
            .unwrap();
            let mut a = transport::Channel::connect(
                &audio_ep,
                transport::Role::Audio,
                &token,
                std::time::Duration::from_secs(2),
            )
            .unwrap();
            let req: CtrlRequest = read_json_frame(&mut c).unwrap();
            write_json_frame(
                &mut c,
                &CtrlMessage::Reply {
                    id: req.id,
                    result: CtrlResult::Ok,
                },
            )
            .unwrap();
            let mut m = [0.0f32; STEREO_SAMPLES];
            let mut sc = [0.0f32; STEREO_SAMPLES];
            let meta = read_audio_request(&mut a, &mut m, &mut sc).unwrap();
            m[0] *= 2.0;
            write_audio_reply(&mut a, meta.number, 128, false, &m).unwrap();
        });
        let (mut ctrl, audio) = server
            .accept(pid, std::time::Duration::from_secs(2))
            .unwrap();
        let mut audio = audio.unwrap();
        write_json_frame(
            &mut ctrl,
            &CtrlRequest {
                id: 1,
                cmd: CtrlCommand::Shutdown,
            },
        )
        .unwrap();
        let msg: CtrlMessage = read_json_frame(&mut ctrl).unwrap();
        assert!(matches!(msg, CtrlMessage::Reply { id: 1, .. }));
        let mut m = [0.0f32; STEREO_SAMPLES];
        m[0] = 0.25;
        write_audio_request(&mut audio, 9, false, &m, None).unwrap();
        let rep = read_audio_reply(&mut audio, &mut m).unwrap();
        assert_eq!(rep.number, 9);
        assert_eq!(rep.latency_samples, 128);
        assert_eq!(m[0], 0.5);
        handle.join().unwrap();

        let bad_server = transport::Server::bind(false).unwrap();
        let ep = bad_server.ctrl_endpoint().to_owned();
        let wrong = "0".repeat(32);
        let h2 = std::thread::spawn(move || {
            let _ = transport::Channel::connect(
                &ep,
                transport::Role::Control,
                &wrong,
                std::time::Duration::from_secs(2),
            );
        });
        assert!(
            bad_server
                .accept(pid, std::time::Duration::from_secs(2))
                .is_err()
        );
        h2.join().unwrap();
    }
}
