//! WHEP offer/answer semantics over an already authenticated R1 connection.
//! The connection owns the media, including revocation and disconnect.

use super::*;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Instant;

use isocast_engine::governor::RemoteViewer;
use isocast_engine::record::OpusFeed;
use isocast_protocol::api::{WhepAnswer, WhepOfferParams, frames};
use isocast_protocol::caller::Origin;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::{Codec, CodecConfig, FormatParams, PayloadParams};
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, Input, Output, Rtc, RtcConfig};

const MAX_SDP: usize = 64 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(5);
type Track = (Mid, Pt);

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: RpcError::FAILED,
        message: format!("WebRTC: {error}"),
    }
}

fn invalid(message: &str) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

fn unavailable(message: &str) -> RpcError {
    RpcError {
        code: RpcError::WRONG_STATE,
        message: message.into(),
    }
}

fn viewer_reply(request: &Request) -> Response {
    if request.method == Method::WhepClose {
        Response::ok(request.id, serde_json::Value::Null)
    } else {
        Response::err(
            Some(request.id),
            unavailable(
                "only whep_close is accepted on a viewer connection; open another connection for other methods",
            ),
        )
    }
}

fn transient_send(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOBUFS) {
        return true;
    }
    // WSAENOBUFS, from Winsock (not POSIX's ENOBUFS value).
    #[cfg(windows)]
    if error.raw_os_error() == Some(10055) {
        return true;
    }
    false
}

const MAX_VIEWER_LINE: usize = 1024;
const VIEWER_LINE_TIMEOUT: Duration = Duration::from_secs(2);
const SEND_DROP_LOG_EVERY: Duration = Duration::from_secs(5);

fn ignorable_recv(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::Interrupted {
        return true;
    }
    // Winsock reports ICMP Port Unreachable on UDP as WSAECONNRESET (10054).
    cfg!(windows) && error.kind() == io::ErrorKind::ConnectionReset
}

#[derive(Debug, PartialEq, Eq)]
enum LinePoll {
    Incomplete,
    Eof,
    TooLong,
    Line(String),
}

/// Read at most one already-ready chunk toward a `<= MAX_VIEWER_LINE` request
/// line so a 1-byte trickle cannot stall shedding or shutdown.
fn poll_viewer_line<R: BufRead>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    started: &mut Option<Instant>,
    now: Instant,
) -> io::Result<LinePoll> {
    let chunk = match reader.fill_buf() {
        Ok(chunk) => chunk,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(LinePoll::Incomplete);
        }
        Err(error) => return Err(error),
    };
    if chunk.is_empty() {
        return Ok(LinePoll::Eof);
    }
    started.get_or_insert(now);
    let nl = chunk.iter().position(|&b| b == b'\n');
    let take = nl.map_or(chunk.len(), |i| i + 1);
    if pending.len().saturating_add(take) > MAX_VIEWER_LINE {
        let consume = (MAX_VIEWER_LINE + 1 - pending.len()).min(take);
        reader.consume(consume);
        pending.clear();
        *started = None;
        return Ok(LinePoll::TooLong);
    }
    pending.extend_from_slice(&chunk[..take]);
    reader.consume(take);
    if nl.is_some() {
        let raw = std::mem::take(pending);
        *started = None;
        let line = String::from_utf8(raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(LinePoll::Line(line))
    } else {
        Ok(LinePoll::Incomplete)
    }
}

fn profile_compatible(encoded: u32, negotiated: Option<u32>) -> bool {
    let offered = negotiated.unwrap_or(0x42001f);
    let target = h264_codec(offered);
    let p = target.params()[0];
    let codecs = h264_codec(encoded);
    let high_subset = encoded >> 8 == 0x640c
        && offered >> 8 == 0x6400
        && h264_codec(0x64001f).match_params(p).is_some();
    let baseline_subset = codecs
        .match_params(h264_codec(0x42e01f).params()[0])
        .is_some()
        && h264_codec(0x42001f).match_params(p).is_some();
    (codecs.match_params(p).is_some() || high_subset || baseline_subset)
        && level_rank(encoded) <= level_rank(offered)
}

pub(super) struct Viewer {
    answer: WhepAnswer,
    rtc: Rtc,
    socket: UdpSocket,
    peer: IpAddr,
    local: SocketAddr,
    video: FrameFeed,
    audio: OpusFeed,
    video_track: (Mid, Pt),
    audio_track: (Mid, Pt),
    config: Vec<u8>,
    parameter_sets: Vec<u8>,
    negotiated_profile: Option<u32>,
    admission: RemoteViewer,
}

pub(super) fn prepare(
    daemon: &Arc<Daemon>,
    params: &WhepOfferParams,
    caller: &Caller,
) -> Result<Viewer, RpcError> {
    let offer = validate_offer(&params.sdp)?;
    prepare_offer(daemon, offer, caller)
}

fn validate_offer(sdp: &str) -> Result<SdpOffer, RpcError> {
    if sdp.len() > MAX_SDP {
        return Err(invalid("params.sdp: at most 65536 bytes"));
    }
    // SDP parsing is authenticated; diagnostics never echo offers or ICE credentials.
    let offer =
        SdpOffer::from_sdp_string(sdp).map_err(|_| invalid("params.sdp: invalid SDP offer"))?;
    let lines: Vec<_> = sdp.lines().collect();
    if lines.iter().filter(|line| line.starts_with("m=")).count() != 2
        || lines
            .iter()
            .filter(|line| line.starts_with("m=video "))
            .count()
            != 1
        || lines
            .iter()
            .filter(|line| line.starts_with("m=audio "))
            .count()
            != 1
        || lines
            .iter()
            .any(|line| matches!(*line, "a=sendonly" | "a=sendrecv" | "a=inactive"))
        || !lines.contains(&"a=recvonly")
        || lines
            .iter()
            .filter(|line| line.starts_with("a=candidate:"))
            .count()
            > 32
        || lines
            .iter()
            .filter(|line| line.starts_with("a=candidate:"))
            .any(|line| !line.contains(" typ host"))
    {
        return Err(invalid(
            "params.sdp: expected one recvonly H.264 video and one recvonly Opus audio track, at most 32 host candidates",
        ));
    }
    Ok(offer)
}

fn h264_offers(offer: &SdpOffer) -> Vec<PayloadParams> {
    offer
        .media_lines
        .iter()
        // MediaType is not exported by str0m; this converts to MediaType::Video.
        .filter(|line| !line.disabled && line.typ == MediaKind::Video.into())
        .flat_map(|line| {
            line.rtp_params()
                .into_iter()
                .filter(|p| line.pts.contains(&p.pt()) && p.spec().codec == Codec::H264)
        })
        .collect()
}

fn h264_codec(profile: u32) -> CodecConfig {
    let mut codecs = CodecConfig::empty();
    add_h264(&mut codecs, Some(profile));
    codecs
}

fn add_h264(codecs: &mut CodecConfig, profile: Option<u32>) {
    codecs.add_config(
        96.into(),
        Some(97.into()),
        Codec::H264,
        str0m::media::Frequency::NINETY_KHZ,
        None,
        FormatParams {
            level_asymmetry_allowed: Some(true),
            packetization_mode: Some(1),
            profile_level_id: profile,
            ..Default::default()
        },
    );
}

fn incompatible_h264(detail: &str) -> RpcError {
    RpcError {
        code: RpcError::UNSUPPORTED,
        message: format!(
            "params.sdp: no compatible H.264 ({detail}); engine can send constrained_baseline (42e0xx, also compatible with Baseline 4200xx/4280xx) or high (6400xx), packetization-mode=1; constrained high (640cxx) requires a platform guarantee; offer a sufficient level for the program monitor"
        ),
    }
}

/// Decide before opening an encoder. Use str0m's RFC 6184 profile matching,
/// including equivalent Constrained Baseline constraint-bit patterns and the
/// default packetization mode (0, which our fragmented NAL sender cannot use).
fn monitor_profile(offer: &SdpOffer, constrained_high: bool) -> Result<H264Profile, RpcError> {
    let offered = h264_offers(offer);
    for (profile, ids) in [
        (
            H264Profile::High,
            if constrained_high {
                &[0x64001f, 0x640c1f][..]
            } else {
                &[0x64001f][..]
            },
        ),
        // Constrained Baseline is also a subset of plain Baseline, including
        // an omitted profile-level-id (str0m's Baseline fallback).
        (H264Profile::ConstrainedBaseline, &[0x42e01f, 0x42001f][..]),
    ] {
        if ids.iter().any(|id| {
            offered
                .iter()
                .any(|p| h264_codec(*id).match_params(*p).is_some())
        }) {
            return Ok(profile);
        }
    }
    Err(incompatible_h264(
        "no offered profile/packetization-mode is supported",
    ))
}

fn level_rank(profile: u32) -> u32 {
    // RFC 6184 §8.2.2: 1b is between 1 and 1.1, whether signaled as
    // level_idc=11 + constraint_set3 (Baseline/Main/Extended), or 9 (others).
    let legacy = matches!(profile >> 16, 66 | 77 | 88);
    if (legacy && profile & 0x10ff == 0x100b) || (!legacy && profile & 0xff == 9) {
        21 // between levels 1 and 1.1
    } else {
        (profile & 0xff) * 2
    }
}

/// Never let str0m's level-tolerant matching advertise a codec the viewer did
/// not offer, or send an SPS above its receive level. The answer retains an
/// offered profile-level-id; the actual SPS may use a lower level or a subset.
fn answer_profile(offer: &SdpOffer, encoded: u32) -> Result<Option<u32>, RpcError> {
    let codecs = h264_codec(encoded);
    h264_offers(offer).into_iter().find_map(|p| {
        let format = p.spec().format;
        // Match str0m's documented libWebRTC compatibility default: Baseline
        // Level 3.1. Keep omission in the answer, never invent a profile id.
        let offered = format.profile_level_id.unwrap_or(0x42001f);
        // Constrained High contains fewer tools than High. A High receiver can
        // decode it, but never do the reverse for a Constrained High offer.
        let high_subset = encoded >> 8 == 0x640c && offered >> 8 == 0x6400
            && h264_codec(0x64001f).match_params(p).is_some();
        let baseline_subset = codecs.match_params(h264_codec(0x42e01f).params()[0]).is_some()
            && h264_codec(0x42001f).match_params(p).is_some();
        ((codecs.match_params(p).is_some() || high_subset || baseline_subset)
            && level_rank(encoded) <= level_rank(offered)).then_some(format.profile_level_id)
    }).ok_or_else(|| incompatible_h264(&format!("encoder SPS profile-level-id={encoded:06x} exceeds or differs from the offered receive capabilities")))
}

fn prepare_offer(
    daemon: &Arc<Daemon>,
    offer: SdpOffer,
    caller: &Caller,
) -> Result<Viewer, RpcError> {
    let peer = match caller.origin {
        Origin::Local => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Origin::Remote { addr, .. } => addr.ip(),
        Origin::ObsWebsocket { .. } => {
            return Err(invalid(
                "whep_offer requires a dedicated R1 or local connection",
            ));
        }
    };
    if !peer.is_loopback()
        && !isocast_remote::local_address(peer)
        && !isocast_protocol::remote::on_link(peer, &remote::prefixes())
    {
        return Err(invalid(
            "whep_offer: media is limited to loopback or LAN peers",
        ));
    }
    if daemon.shutting_down.load(Ordering::SeqCst) {
        return Err(unavailable("whep_offer: the daemon is shutting down"));
    }
    let constrained_high = daemon.state.read().engine.as_ref().map_or_else(
        || native().monitor_h264_constrained_high(),
        |engine| engine.monitor_h264_constrained_high(),
    );
    let requested_profile = monitor_profile(&offer, constrained_high)?;
    let admission =
        RemoteViewer::acquire().map_err(|reason| unavailable(&format!("whep_offer: {reason}")))?;
    let engine = daemon.ensure_engine()?;
    if daemon.shutting_down.load(Ordering::SeqCst) {
        return Err(unavailable("whep_offer: the daemon is shutting down"));
    }
    // UDP connect chooses the route without sending a packet. Bind the actual
    // media socket only to that interface, never advertise wildcard addresses.
    let probe = UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .map_err(failed)?;
    probe.connect(SocketAddr::new(peer, 9)).map_err(failed)?;
    let socket = UdpSocket::bind(SocketAddr::new(probe.local_addr().map_err(failed)?.ip(), 0))
        .map_err(failed)?;
    let local = socket.local_addr().map_err(failed)?;
    socket.set_read_timeout(Some(TICK)).map_err(failed)?;
    socket.set_write_timeout(Some(TICK)).map_err(failed)?;
    let (_, video) = daemon.frames(&FramesParams {
        target: PROGRAM.into(),
        max_width: Some(960),
        fps: Some(30),
        profile: Some(requested_profile),
    })?;
    // Check the actual SPS before answering, never label a High stream Baseline.
    let config = video_config(&video.records, &daemon.shutting_down)?;
    let parameter_sets = avcc_config(&config).map_err(failed)?;
    let encoded = u32::from_be_bytes([0, config[1], config[2], config[3]]);
    let profile = answer_profile(&offer, encoded)?;
    let audio = engine.opus().map_err(|message| RpcError {
        code: RpcError::FAILED,
        message,
    })?;
    let mut settings = RtcConfig::new()
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .set_send_buffer_audio(20)
        .set_send_buffer_video(256)
        .clear_codecs()
        .enable_opus(true, false);
    add_h264(settings.codec_config(), profile);
    let mut rtc = settings.build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").map_err(failed)?);
    let answer = rtc.sdp_api().accept_offer(offer).map_err(|_| {
        invalid("params.sdp: offer is not compatible with this program's H.264 profile and Opus")
    })?;
    // MediaAdded events are gated on DTLS/SRTP readiness in str0m. Read
    // the negotiated answer now; waiting for those events before replying
    // would make completing the handshake impossible.
    let (video_track, audio_track) = tracks(&mut rtc, &answer, profile)?;
    Ok(Viewer {
        answer: WhepAnswer {
            sdp: answer.to_sdp_string(),
            session: format!("viewer-{}", next_watcher_key()),
        },
        rtc,
        socket,
        peer,
        local,
        video,
        audio,
        video_track,
        audio_track,
        config,
        parameter_sets,
        negotiated_profile: profile,
        admission,
    })
}

fn video_config(
    records: &mpsc::Receiver<(u64, Arc<[u8]>)>,
    shutting_down: &AtomicBool,
) -> Result<Vec<u8>, RpcError> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if shutting_down.load(Ordering::SeqCst) {
            return Err(unavailable("whep_offer: the daemon is shutting down"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(invalid(
                "whep_offer: program encoder did not provide H.264 configuration within 3 seconds",
            ));
        }
        let (_, bytes) = match records.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(invalid("whep_offer: program encoder ended"));
            }
        };
        let record = frames::Record::read(&mut bytes.as_ref())
            .map_err(failed)?
            .ok_or_else(|| invalid("whep_offer: program encoder ended"))?;
        if record.kind == frames::END {
            return Err(failed(String::from_utf8_lossy(&record.payload)));
        }
        if record.kind == frames::CONFIG {
            return Ok(record.payload);
        }
    }
}

fn tracks(
    rtc: &mut Rtc,
    answer: &SdpAnswer,
    profile: Option<u32>,
) -> Result<(Track, Track), RpcError> {
    let mut video = None;
    let mut audio = None;
    for line in &answer.media_lines {
        if line.disabled || line.direction() != Direction::SendOnly {
            continue;
        }
        let mid = line.mid();
        let Some(media) = rtc.media(mid) else {
            continue;
        };
        let kind = media.kind();
        let codec = match kind {
            MediaKind::Video => Codec::H264,
            MediaKind::Audio => Codec::Opus,
        };
        let Some(writer) = rtc.writer(mid) else {
            continue;
        };
        if let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == codec)
            .map(|p| p.pt())
        {
            match kind {
                MediaKind::Video => video = Some((mid, pt)),
                MediaKind::Audio => audio = Some((mid, pt)),
            }
        }
    }
    match (video, audio) {
        (Some(video), Some(audio)) => Ok((video, audio)),
        _ => Err(invalid(&format!(
            "params.sdp: offer and engine H.264 profile_level_id={profile:06x?} must negotiate video and Opus audio"
        ))),
    }
}

/// Both m-lines were negotiated send-only. In str0m, disabling send
/// immediately clears the packetizer, paced sends, retransmissions and
/// RTX cache. Restore the direction locally without renegotiating ICE or
/// DTLS; no packet from the previous generation may be polled again.
fn discard_media(rtc: &mut Rtc, video: Mid, audio: Mid) {
    let mut api = rtc.sdp_api();
    for mid in [video, audio] {
        api.set_direction(mid, Direction::Inactive);
        api.set_direction(mid, Direction::SendOnly);
    }
}

impl Viewer {
    pub(super) fn run(
        mut self,
        mut reader: BufReader<UnixStream>,
        mut writer: UnixStream,
        daemon: &Arc<Daemon>,
        id: u64,
    ) -> io::Result<()> {
        writer.set_write_timeout(Some(WATCH_WRITE_TIMEOUT))?;
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(100)))?;
        writeln!(
            writer,
            "{}",
            serde_json::to_string(&Response::ok(id, serde_json::to_value(&self.answer)?))?
        )?;
        let result = self.media(&mut reader, &mut writer, daemon);
        if result.is_err() {
            // Detailed SDP/DTLS parser errors may contain credential material.
            isocast_diagnostics::diagnostic!("warn"; "WebRTC program viewer ended after a media transport error");
        }
        result
    }

    fn media(
        &mut self,
        reader: &mut BufReader<UnixStream>,
        writer: &mut UnixStream,
        daemon: &Arc<Daemon>,
    ) -> io::Result<()> {
        let began = Instant::now();
        let clock = now().as_nanos();
        let mut connected = false;
        let mut synced = false;
        let gate = &daemon.cover.gate;
        let output = gate.output("a WebRTC viewer", None);
        let mut generation = gate.times();
        let mut wanted_at = Instant::now();
        let mut buffer = [0u8; 2048];
        let mut annex = Vec::new();
        let mut pending_line = Vec::new();
        let mut line_started: Option<Instant> = None;
        let mut read_timeout = Some(TICK);
        let mut send_drops: u64 = 0;
        let mut send_drops_unlogged: u64 = 0;
        let mut last_send_drop_log: Option<Instant> = None;
        while self.rtc.is_alive()
            && !writer.aborted()
            && !hung_up(writer)
            && !daemon.shutting_down.load(Ordering::Acquire)
            && !self.admission.should_shed()
        {
            if wanted_at.elapsed() >= Duration::from_secs(1) {
                wanted_at = Instant::now();
                daemon.state.lock().wanted_at = Some(wanted_at);
            }
            if !connected && began.elapsed() > HANDSHAKE {
                isocast_diagnostics::diagnostic!("warn"; "WebRTC program viewer handshake timed out after 10 seconds");
                return Ok(());
            }
            if line_started.is_some_and(|at| at.elapsed() > VIEWER_LINE_TIMEOUT) {
                let reply = Response::err(
                    None,
                    RpcError {
                        code: RpcError::INVALID_REQUEST,
                        message: "viewer request timed out".into(),
                    },
                );
                writeln!(writer, "{}", serde_json::to_string(&reply)?)?;
                return Ok(());
            }
            if !reader.buffer().is_empty() || isocast_ipc::readable(reader.get_ref())? {
                match poll_viewer_line(
                    reader,
                    &mut pending_line,
                    &mut line_started,
                    Instant::now(),
                )? {
                    LinePoll::Incomplete => {}
                    LinePoll::Eof => return Ok(()),
                    LinePoll::TooLong => {
                        let reply = Response::err(
                            None,
                            RpcError {
                                code: RpcError::INVALID_REQUEST,
                                message: "viewer request exceeds 1024 bytes".into(),
                            },
                        );
                        writeln!(writer, "{}", serde_json::to_string(&reply)?)?;
                        return Ok(());
                    }
                    LinePoll::Line(line) => {
                        let (reply, close) = match serde_json::from_str::<Request>(&line) {
                            Ok(request) if request.jsonrpc == "2.0" => (
                                viewer_reply(&request),
                                request.method == Method::WhepClose,
                            ),
                            Ok(request) => (
                                Response::err(
                                    Some(request.id),
                                    RpcError {
                                        code: RpcError::INVALID_REQUEST,
                                        message: "jsonrpc: expected 2.0".into(),
                                    },
                                ),
                                false,
                            ),
                            Err(_) => (
                                Response::err(
                                    id_of(&line),
                                    RpcError {
                                        code: request_error_code(&line),
                                        message: "invalid viewer request; only whep_close is accepted on this connection".into(),
                                    },
                                ),
                                false,
                            ),
                        };
                        writeln!(writer, "{}", serde_json::to_string(&reply)?)?;
                        if close {
                            return Ok(());
                        }
                    }
                }
            }
            // Drain after each mutation, as required by str0m's sans-I/O API.
            let timeout = loop {
                let current = gate.times();
                if generation != current {
                    discard_media(&mut self.rtc, self.video_track.0, self.audio_track.0);
                    generation = current;
                    synced = false;
                    // A gate change must bypass the RTCP feedback rate limit.
                    self.video.connected();
                }
                match self.rtc.poll_output().map_err(io::Error::other)? {
                    Output::Timeout(timeout) => break timeout,
                    Output::Transmit(packet) => {
                        // A large IDR can produce a burst of datagrams. Revocation
                        // or recording pressure must not wait for that burst.
                        if writer.aborted() || self.admission.should_shed() {
                            return Ok(());
                        }
                        // Even authenticated SDP cannot make this an arbitrary UDP proxy.
                        if packet.destination.ip() == self.peer {
                            let Some(write) = output.begin(generation) else {
                                continue;
                            };
                            let sent = loop {
                                match self.socket.send_to(&packet.contents, packet.destination) {
                                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    other => break other,
                                }
                            };
                            match sent {
                                // SRTP leaves the RTP header visible. The marker on
                                // the last fragment completes a video access unit.
                                Ok(_)
                                    if synced
                                        && packet.contents.len() >= 12
                                        && packet.contents[0] >> 6 == 2
                                        && packet.contents[1] == (0x80 | *self.video_track.1) =>
                                {
                                    write.shown()
                                }
                                Ok(_) => {}
                                Err(error) if transient_send(&error) => {
                                    send_drops += 1;
                                    send_drops_unlogged += 1;
                                    let now = Instant::now();
                                    if last_send_drop_log.is_none_or(|at| {
                                        now.saturating_duration_since(at) >= SEND_DROP_LOG_EVERY
                                    }) {
                                        isocast_diagnostics::diagnostic!(
                                            "warn";
                                            "WebRTC program viewer dropped {send_drops_unlogged} \
                                             UDP packet(s) on transient send error ({:?}; \
                                             {send_drops} total)",
                                            error.kind()
                                        );
                                        send_drops_unlogged = 0;
                                        last_send_drop_log = Some(now);
                                    }
                                }
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    Output::Event(RtcEvent::KeyframeRequest(_)) => self.video.request_keyframe(),
                    _ => {}
                }
            };
            if self.rtc.is_connected() && !connected {
                connected = true;
                self.video.connected();
            }
            if connected {
                let video = match self.video.records.try_recv() {
                    Ok((cover, bytes)) if cover == generation => Some(bytes),
                    Ok((cover, bytes)) => {
                        let current = gate.times();
                        if cover > generation && cover == current {
                            discard_media(&mut self.rtc, self.video_track.0, self.audio_track.0);
                            generation = cover;
                            synced = false;
                            self.video.connected();
                            Some(bytes)
                        } else {
                            if let Some(record) = frames::Record::read(&mut bytes.as_ref())? {
                                if record.kind == frames::END {
                                    return Ok(());
                                }
                                if cover > generation
                                    && record.kind == frames::CONFIG
                                    && record.payload != self.config
                                {
                                    if !self.update_config(&record.payload) {
                                        return Ok(());
                                    }
                                    synced = false;
                                }
                            }
                            continue;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                };
                if let Some(bytes) = video {
                    let record = frames::Record::read(&mut bytes.as_ref())?
                        .ok_or_else(|| io::Error::other("empty frame"))?;
                    match record.kind {
                        frames::END => return Ok(()),
                        frames::CONFIG => {
                            if record.payload != self.config {
                                if !self.update_config(&record.payload) {
                                    return Ok(());
                                }
                                synced = false;
                            }
                            continue;
                        }
                        frames::KEY_FRAME | frames::FRAME => {
                            if record.kind == frames::KEY_FRAME {
                                synced = true;
                            }
                            if synced {
                                annex.clear();
                                let headers = if record.kind == frames::KEY_FRAME {
                                    self.parameter_sets.as_slice()
                                } else {
                                    &[]
                                };
                                avcc_frame(&record.payload, headers, &mut annex)?;
                                self.write(self.video_track, record.seq, &annex, began, clock)?;
                            }
                            continue;
                        }
                        _ => continue,
                    }
                }
                let audio = match self.audio.packets.try_recv() {
                    Ok(packet) if packet.cover == generation => Some(packet),
                    Ok(_) => continue,
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                };
                if let Some(packet) = audio {
                    self.write(
                        self.audio_track,
                        packet.pts.as_nanos().max(0) as u64,
                        &packet.bytes,
                        began,
                        clock,
                    )?;
                    continue;
                }
            } else {
                // Waiting for DTLS must never retain a seconds-old media backlog.
                loop {
                    match self.video.records.try_recv() {
                        Ok((_, bytes)) => {
                            let record = frames::Record::read(&mut bytes.as_ref())?
                                .ok_or_else(|| io::Error::other("empty frame"))?;
                            if record.kind == frames::END
                                || (record.kind == frames::CONFIG
                                    && record.payload != self.config
                                    && !self.update_config(&record.payload))
                            {
                                return Ok(());
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
                loop {
                    match self.audio.packets.try_recv() {
                        Ok(_) => {}
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
            }
            let wait = timeout.saturating_duration_since(Instant::now()).min(TICK);
            if wait.is_zero() {
                self.rtc
                    .handle_input(Input::Timeout(Instant::now()))
                    .map_err(io::Error::other)?;
                continue;
            }
            if read_timeout != Some(wait) {
                self.socket.set_read_timeout(Some(wait))?;
                read_timeout = Some(wait);
            }
            match self.socket.recv_from(&mut buffer) {
                Ok((length, source)) if source.ip() == self.peer => {
                    let Ok(contents) = (&buffer[..length]).try_into() else {
                        continue;
                    };
                    self.rtc
                        .handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: self.local,
                                contents,
                            },
                        ))
                        .map_err(io::Error::other)?;
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.rtc
                        .handle_input(Input::Timeout(Instant::now()))
                        .map_err(io::Error::other)?;
                }
                Err(error) if ignorable_recv(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn update_config(&mut self, payload: &[u8]) -> bool {
        let Ok(sets) = avcc_config(payload) else {
            return false;
        };
        let encoded = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
        if !profile_compatible(encoded, self.negotiated_profile) {
            return false;
        }
        self.config.clear();
        self.config.extend_from_slice(payload);
        self.parameter_sets = sets;
        true
    }

    fn write(
        &mut self,
        track: (Mid, Pt),
        pts: u64,
        bytes: &[u8],
        began: Instant,
        clock: i64,
    ) -> io::Result<()> {
        let wall = if pts >= clock.max(0) as u64 {
            began + Duration::from_nanos(pts - clock.max(0) as u64)
        } else {
            began
                .checked_sub(Duration::from_nanos(clock.max(0) as u64 - pts))
                .unwrap_or(began)
        };
        if let Some(writer) = self.rtc.writer(track.0) {
            writer
                .write(track.1, wall, MediaTime::from_micros(pts / 1000), bytes)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
}

fn avcc_config(bytes: &[u8]) -> io::Result<Vec<u8>> {
    if bytes.len() < 7 || bytes[0] != 1 || bytes[4] & 3 != 3 {
        return Err(io::Error::other("invalid AVC configuration"));
    }
    let mut output = Vec::new();
    let mut rest = &bytes[6..];
    let mut count = bytes[5] & 31;
    for group in 0..2 {
        if count == 0 {
            return Err(io::Error::other("missing AVC parameter sets"));
        }
        for _ in 0..count {
            if rest.len() < 2 {
                return Err(io::Error::other("truncated AVC parameter set"));
            }
            let length = u16::from_be_bytes([rest[0], rest[1]]) as usize;
            rest = &rest[2..];
            if length == 0 || rest.len() < length {
                return Err(io::Error::other("truncated AVC parameter set"));
            }
            output.extend_from_slice(&[0, 0, 0, 1]);
            output.extend_from_slice(&rest[..length]);
            rest = &rest[length..];
        }
        if group == 0 {
            count = *rest
                .first()
                .ok_or_else(|| io::Error::other("missing PPS count"))?;
            rest = &rest[1..];
        }
    }
    Ok(output)
}

/// Convert length-prefixed AVC NAL units to Annex B, placing `headers`
/// (Annex B SPS/PPS) after any leading Access Unit Delimiter (NAL type 9)
/// so AUD remains first in the access unit (H.264 §7.4.1.2.3).
fn avcc_frame(mut bytes: &[u8], headers: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
    output.reserve(headers.len() + bytes.len());
    let mut inserted = headers.is_empty();
    while !bytes.is_empty() {
        if bytes.len() < 4 {
            return Err(io::Error::other("truncated AVC length"));
        }
        let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        bytes = &bytes[4..];
        if length == 0 || bytes.len() < length {
            return Err(io::Error::other("truncated AVC NAL"));
        }
        let nal = &bytes[..length];
        if !inserted && (nal[0] & 0x1f) != 9 {
            output.extend_from_slice(headers);
            inserted = true;
        }
        output.extend_from_slice(&[0, 0, 0, 1]);
        output.extend_from_slice(nal);
        bytes = &bytes[length..];
    }
    if !inserted {
        output.extend_from_slice(headers);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_offer(profiles: &[u32], packetization: bool) -> SdpOffer {
        let mut config = RtcConfig::new()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_opus(true, false)
            .enable_vp8(true);
        for (index, profile) in profiles.iter().enumerate() {
            config.codec_config().add_h264(
                (100 + index as u8 * 2).into(),
                None,
                packetization,
                *profile,
            );
        }
        let mut rtc = config.build(Instant::now());
        rtc.add_local_candidate(
            Candidate::host("127.0.0.1:50000".parse().unwrap(), "udp").unwrap(),
        );
        let mut change = rtc.sdp_api();
        change.add_media(
            MediaKind::Video,
            Direction::RecvOnly,
            Some("program".into()),
            None,
            None,
        );
        change.add_media(
            MediaKind::Audio,
            Direction::RecvOnly,
            Some("program".into()),
            None,
            None,
        );
        let (offer, _) = change.apply().unwrap();
        validate_offer(&offer.to_sdp_string()).unwrap()
    }

    #[test]
    fn cover_discards_unpolled_h264_and_opus_without_closing_the_session() {
        let mut config = RtcConfig::new()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_opus(true, false);
        let profile = Some(0x64001f);
        add_h264(config.codec_config(), profile);
        let now = Instant::now();
        let mut sender = config.build(now);
        let answer = sender
            .sdp_api()
            .accept_offer(profile_offer(&[0x64001f], true))
            .unwrap();
        let (video, audio) = tracks(&mut sender, &answer, profile).unwrap();
        let enqueue = |rtc: &mut Rtc, (mid, pt): Track| {
            let packet: Arc<[u8]> = [0, 0, 0, 1, 0x65].into();
            let queued = Arc::downgrade(&packet);
            rtc.writer(mid)
                .unwrap()
                .write(pt, now, MediaTime::from_micros(0), packet)
                .unwrap();
            assert!(queued.upgrade().is_some());
            queued
        };
        let picture = enqueue(&mut sender, video);
        let sound = enqueue(&mut sender, audio);
        discard_media(&mut sender, video.0, audio.0);
        assert!(picture.upgrade().is_none() && sound.upgrade().is_none());
        for track in [video, audio] {
            assert_eq!(
                sender.media(track.0).unwrap().direction(),
                Direction::SendOnly
            );
            enqueue(&mut sender, track);
        }
    }
    #[test]
    fn h264_profile_negotiates_baseline_high_or_prefers_high_when_both_offered() {
        for (offered, requested, encoded) in [
            (vec![0x42e01f], H264Profile::ConstrainedBaseline, 0x42c01f),
            (vec![0x42e029], H264Profile::ConstrainedBaseline, 0x42e01f),
            (vec![0x64001f], H264Profile::High, 0x64001f),
            (vec![0x64001f], H264Profile::High, 0x640c1f),
            (vec![0x640c34], H264Profile::High, 0x640c1f),
            (vec![0x42e01f, 0x64001f], H264Profile::High, 0x64001f),
        ] {
            let offer = profile_offer(&offered, true);
            assert_eq!(
                monitor_profile(&offer, offered == [0x640c34]).unwrap(),
                requested
            );
            let profile = answer_profile(&offer, encoded).unwrap();
            assert!(offered.contains(&profile.unwrap()));
            let mut config = RtcConfig::new()
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .clear_codecs()
                .enable_opus(true, false);
            add_h264(config.codec_config(), profile);
            let mut sender = config.build(Instant::now());
            let answer = sender.sdp_api().accept_offer(offer).unwrap();
            assert!(tracks(&mut sender, &answer, profile).is_ok());
            let video: Vec<_> = answer
                .media_lines
                .iter()
                .flat_map(|line| line.rtp_params())
                .filter(|p| p.spec().codec == Codec::H264)
                .collect();
            assert_eq!(video.len(), 1);
            assert_eq!(video[0].spec().format.profile_level_id, profile);
            assert_eq!(video[0].spec().format.packetization_mode, Some(1));
        }
    }

    #[test]
    fn constrained_high_and_baseline_choose_once_without_an_encoder_retry() {
        let offer = profile_offer(&[0x640c1f, 0x42e01f], true);
        assert_eq!(
            monitor_profile(&offer, false).unwrap(),
            H264Profile::ConstrainedBaseline
        );
        assert_eq!(monitor_profile(&offer, true).unwrap(), H264Profile::High);
        assert!(answer_profile(&offer, 0x64001f).is_err());
        assert_eq!(answer_profile(&offer, 0x42c01f).unwrap(), Some(0x42e01f));
        assert!(answer_profile(&profile_offer(&[0x640c1f], true), 0x42c01f).is_err());
        assert!(monitor_profile(&profile_offer(&[0x640c1f], true), false).is_err());
        for ids in [[0x64001f, 0x42e01f], [0x42e01f, 0x64001f]] {
            assert_eq!(
                monitor_profile(&profile_offer(&ids, true), false).unwrap(),
                H264Profile::High
            );
        }
    }

    #[test]
    fn plain_and_implicit_baseline_offers_receive_the_constrained_subset() {
        for offered in [Some(0x42001f), Some(0x428029), None] {
            let offer = profile_offer(&[offered.unwrap_or(0x42001f)], true);
            let offer = if offered.is_none() {
                validate_offer(
                    &offer
                        .to_sdp_string()
                        .replace(";profile-level-id=42001f", "")
                        .replace("profile-level-id=42001f;", "")
                        .replace("profile-level-id=42001f", ""),
                )
                .unwrap()
            } else {
                offer
            };
            assert_eq!(
                monitor_profile(&offer, false).unwrap(),
                H264Profile::ConstrainedBaseline
            );
            let profile = answer_profile(&offer, 0x42c01f).unwrap();
            assert_eq!(profile, offered);
            let mut config = RtcConfig::new()
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .clear_codecs()
                .enable_opus(true, false);
            add_h264(config.codec_config(), profile);
            let mut sender = config.build(Instant::now());
            let answer = sender.sdp_api().accept_offer(offer).unwrap();
            assert!(tracks(&mut sender, &answer, profile).is_ok());
            let params: Vec<_> = answer
                .media_lines
                .iter()
                .flat_map(|line| line.rtp_params())
                .filter(|p| p.spec().codec == Codec::H264)
                .collect();
            assert_eq!(params.len(), 1);
            assert_eq!(params[0].spec().format.profile_level_id, offered);
            assert_eq!(params[0].spec().format.packetization_mode, Some(1));
        }
        assert!(answer_profile(&profile_offer(&[0x42000a], true), 0x42c01f).is_err());
        assert!(answer_profile(&profile_offer(&[0x42001f], true), 0x64001f).is_err());
        assert!(monitor_profile(&profile_offer(&[0x42001f], false), false).is_err());
    }

    #[test]
    fn encoder_refusal_reason_reaches_the_whep_client() {
        let (send, records) = std::sync::mpsc::channel();
        let reason = b"video.profile: this Mac's H.264 encoder refused constrained_baseline";
        send.send((0, frames::encode(frames::END, 0, 0, 0, reason).into()))
            .unwrap();
        let error = video_config(&records, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.code, RpcError::FAILED);
        assert_eq!(
            error.message,
            format!("WebRTC: {}", String::from_utf8_lossy(reason))
        );
    }

    #[test]
    fn h264_incompatible_offers_and_encoder_profiles_fail_explicitly() {
        for offer in [
            profile_offer(&[], true),
            profile_offer(&[0x4d001f], true),
            profile_offer(&[0x42e01f], false),
        ] {
            let error = monitor_profile(&offer, false).unwrap_err();
            assert_eq!(error.code, RpcError::UNSUPPORTED);
            assert!(error.message.contains("no compatible H.264"));
            assert!(error.message.contains("42e0xx"));
            assert!(error.message.contains("packetization-mode=1"));
        }
        assert!(answer_profile(&profile_offer(&[0x42e01f], true), 0x64001f).is_err());
        assert!(answer_profile(&profile_offer(&[0x640c1f], true), 0x64001f).is_err());
        assert!(answer_profile(&profile_offer(&[0x42e00a], true), 0x42e01f).is_err());
        assert!(level_rank(0x42f00b) > level_rank(0x42e00a));
        assert!(level_rank(0x42f00b) < level_rank(0x42e00b));
        assert_eq!(level_rank(0x640009), level_rank(0x42f00b));
        assert!(level_rank(0x640009) > level_rank(0x64000a));
        assert!(level_rank(0x640009) < level_rank(0x64000b));
    }

    #[test]
    fn other_viewer_methods_receive_a_json_rpc_error() {
        let reply = serde_json::to_value(viewer_reply(&Request::new(42, Method::Status))).unwrap();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["error"]["code"], RpcError::WRONG_STATE);
        assert_eq!(
            reply["error"]["message"],
            "only whep_close is accepted on a viewer connection; open another connection for other methods"
        );
        let close =
            serde_json::to_value(viewer_reply(&Request::new(43, Method::WhepClose))).unwrap();
        assert_eq!(close["id"], 43);
        assert!(close["result"].is_null());
        assert!(close.get("error").is_none());
    }

    #[test]
    fn accepts_standard_recvonly_offer_and_rejects_wrong_shapes() {
        let mut config = RtcConfig::new()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_opus(true, false)
            .enable_h264(true);
        config
            .codec_config()
            .add_h264(102.into(), Some(103.into()), true, 0x640c34);
        let mut rtc = config.build(Instant::now());
        rtc.add_local_candidate(
            Candidate::host("127.0.0.1:50000".parse().unwrap(), "udp").unwrap(),
        );
        let mut change = rtc.sdp_api();
        change.add_media(
            MediaKind::Video,
            Direction::RecvOnly,
            Some("program".into()),
            None,
            None,
        );
        change.add_media(
            MediaKind::Audio,
            Direction::RecvOnly,
            Some("program".into()),
            None,
            None,
        );
        let (offer, _) = change.apply().unwrap();
        let offer = offer.to_sdp_string();
        assert!(validate_offer(&offer).is_ok());
        // The receiver offers High via enable_h264 and Constrained High
        // explicitly. Both the preferred encoder profile and fallback work.
        for profile in [0x640c1f, 0x64001f] {
            let mut config = RtcConfig::new()
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .clear_codecs()
                .enable_opus(true, false);
            config
                .codec_config()
                .add_h264(96.into(), Some(97.into()), true, profile);
            let mut sender = config.build(Instant::now());
            let answer = sender
                .sdp_api()
                .accept_offer(validate_offer(&offer).unwrap())
                .unwrap();
            assert!(!sender.is_connected());
            assert!(
                tracks(&mut sender, &answer, Some(profile)).is_ok(),
                "both encoder profiles must negotiate before DTLS"
            );
        }
        assert!(validate_offer(&offer.replace("a=recvonly", "a=sendrecv")).is_err());
        assert!(validate_offer(&offer.replace("typ host", "typ relay")).is_err());
        assert!(
            validate_offer(
                &(offer.clone() + "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n")
            )
            .is_err()
        );
        assert!(validate_offer(&" ".repeat(MAX_SDP + 1)).is_err());
        assert!(validate_offer("not an SDP offer").is_err());
    }

    #[test]
    fn avcc_converts_lengths_and_rejects_truncation() {
        let mut bytes = Vec::new();
        avcc_frame(&[0, 0, 0, 2, 0x65, 7, 0, 0, 0, 1, 9], &[], &mut bytes).unwrap();
        assert_eq!(bytes, [0, 0, 0, 1, 0x65, 7, 0, 0, 0, 1, 9]);
        for bad in [&[0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 2, 5]] {
            assert!(avcc_frame(bad, &[], &mut Vec::new()).is_err());
        }
        // Leading AUD (NAL type 9) stays before prepended SPS/PPS headers.
        let headers = [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68];
        bytes.clear();
        avcc_frame(
            &[0, 0, 0, 2, 0x09, 0xf0, 0, 0, 0, 2, 0x65, 7],
            &headers,
            &mut bytes,
        )
        .unwrap();
        assert_eq!(
            bytes,
            [
                0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 7
            ]
        );
    }

    #[test]
    fn viewer_line_poll_handles_splits_limit_and_eof() {
        let now = Instant::now();
        let mut pending = Vec::new();
        let mut started = None;
        let mut first = io::Cursor::new(b"{\"id\":1".as_slice());
        assert_eq!(
            poll_viewer_line(&mut first, &mut pending, &mut started, now).unwrap(),
            LinePoll::Incomplete
        );
        assert_eq!(started, Some(now));
        let mut second = io::Cursor::new(b"}\n".as_slice());
        assert_eq!(
            poll_viewer_line(&mut second, &mut pending, &mut started, now).unwrap(),
            LinePoll::Line("{\"id\":1}\n".into())
        );
        assert!(started.is_none());
        let mut exact = vec![b'a'; MAX_VIEWER_LINE - 1];
        exact.push(b'\n');
        let mut cur = io::Cursor::new(exact.as_slice());
        assert!(matches!(
            poll_viewer_line(&mut cur, &mut pending, &mut started, now).unwrap(),
            LinePoll::Line(_)
        ));
        let over = vec![b'a'; MAX_VIEWER_LINE + 1];
        let mut cur = io::Cursor::new(over.as_slice());
        assert_eq!(
            poll_viewer_line(&mut cur, &mut pending, &mut started, now).unwrap(),
            LinePoll::TooLong
        );
        let mut empty = io::Cursor::new(b"".as_slice());
        assert_eq!(
            poll_viewer_line(&mut empty, &mut pending, &mut started, now).unwrap(),
            LinePoll::Eof
        );
        assert!(ignorable_recv(&io::Error::from(io::ErrorKind::Interrupted)));
        assert_eq!(
            ignorable_recv(&io::Error::from(io::ErrorKind::ConnectionReset)),
            cfg!(windows)
        );
        assert!(profile_compatible(0x640c1f, Some(0x64001f)));
        assert!(!profile_compatible(0x640028, Some(0x64001f)));
        let (_tx, rx) = std::sync::mpsc::channel();
        assert_eq!(
            video_config(&rx, &AtomicBool::new(true)).unwrap_err().code,
            RpcError::WRONG_STATE
        );
    }

    #[test]
    fn configuration_requires_complete_parameter_sets() {
        let bytes = [1, 100, 12, 31, 255, 225, 0, 2, 0x67, 1, 1, 0, 1, 0x68];
        assert_eq!(
            avcc_config(&bytes).unwrap(),
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68]
        );
        for length in 0..bytes.len() {
            assert!(avcc_config(&bytes[..length]).is_err());
        }
    }
}
