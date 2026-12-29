//! Control/event-rate hooks; no per-frame or per-audio-buffer log writes.
use crate::Daemon;
use isocast_diagnostics::{emit, emit_developer, redact::Redactor};
use isocast_protocol::api::{Event, Response, RpcError};
use isocast_protocol::diagnostics::{BugReport, BugReportParams};
use serde_json::{Value, json};
use std::sync::{Arc, Weak};

use std::time::{Duration, Instant};
pub(crate) static CONNECTION_PANIC: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn is_pairing_method(method: &str) -> bool {
    method
        .get(.."remote_pair_".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("remote_pair_"))
}

fn is_credential_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("stream_key_set")
        || method.eq_ignore_ascii_case("websocket_enable")
        || method.eq_ignore_ascii_case("whep_offer")
}

fn minimal_request(request: &Value, method: &str, params_note: &str) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(id) = request
        .get("id")
        .filter(|v| v.is_u64() || v.is_i64() || v.is_null())
    {
        map.insert("id".into(), id.clone());
    }
    map.insert("method".into(), json!(method));
    if request.get("params").is_some() {
        map.insert("params".into(), json!(params_note));
    }
    Value::Object(map)
}

/// Replace any `*_base64` image/binary payload with `<key>_bytes` without
/// cloning the encoded payload string into the audit record.
fn strip_base64_payloads(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                if isocast_diagnostics::redact::is_base64_payload(key) {
                    if !item.is_null() {
                        let bytes = match item {
                            Value::String(text) => text.len(),
                            other => other.to_string().len(),
                        };
                        out.entry(format!("{key}_bytes"))
                            .or_insert_with(|| json!(bytes));
                    }
                } else {
                    out.insert(key.clone(), strip_base64_payloads(item));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_base64_payloads).collect()),
        other => other.clone(),
    }
}

pub struct ApiCall {
    started: Instant,
    /// Captured before redaction so a learned secret equal to a method name
    /// (such as `"snapshot"`, `"frame"` or `"bug_report"`) cannot bypass poll
    /// classification or payload omission. Never emitted unredacted.
    method: Option<String>,
    request: Value,
    client: Value,
    pairing: bool,
    credential: bool,
    done: bool,
}
impl ApiCall {
    pub fn new(line: &str, client: &Value) -> Self {
        Self::new_with(line, client, |value| Redactor::default().value(value))
    }
    fn new_with(line: &str, client: &Value, mut redact: impl FnMut(&Value) -> Value) -> Self {
        // Malformed JSON may contain credentials: don't retain its raw bytes.
        let raw = serde_json::from_str::<Value>(line)
            .unwrap_or_else(|_| json!({"invalid_json":true,"bytes":line.len()}));
        let method = raw["method"].as_str().map(str::to_owned);
        let pairing = method.as_deref().is_some_and(is_pairing_method);
        let credential = method.as_deref().is_some_and(is_credential_method);
        let request = match method.as_deref() {
            Some("chat_read") => json!({"method":"chat_read"}),
            Some(name) if pairing => minimal_request(&raw, name, "[pairing material omitted]"),
            Some(name) if credential => {
                // Learn any >=8-char sensitive fields before dropping params so
                // downstream errors cannot echo them, even on malformed calls.
                if let Some(params) = raw.get("params") {
                    let _ = redact(params);
                }
                minimal_request(&raw, name, "[credential params omitted]")
            }
            // Successful poll RPCs are summarized without payloads; defer
            // redaction to emit()/emit_developer() when a record is written.
            Some(name) if isocast_diagnostics::poll::is_poll(name) => strip_base64_payloads(&raw),
            _ => redact(&strip_base64_payloads(&raw)),
        };
        Self {
            started: Instant::now(),
            method,
            request,
            client: client.clone(),
            pairing,
            credential,
            done: false,
        }
    }
    pub fn pairing(&self) -> bool {
        self.pairing
    }
    pub fn response(&mut self, response: &Response) {
        self.response_bytes(response, 0);
    }
    pub fn response_bytes(&mut self, response: &Response, bytes: usize) {
        let method = self.method.as_deref().unwrap_or("invalid");
        if response.error.is_none() && isocast_diagnostics::poll::is_poll(method) {
            let ms = self.started.elapsed().as_secs_f64() * 1000.0;
            isocast_diagnostics::poll::record(method, &self.client, ms, bytes);
            // Developer mode: every call on its own, without the (large,
            // frequent) payloads the summary leaves out too.
            if isocast_diagnostics::developer() {
                emit_developer(
                    "debug",
                    "api",
                    "request completed",
                    json!({"request":self.request,"response_bytes":bytes,"duration_ms":ms,"client":self.client}),
                );
            }
            self.done = true;
        } else if response.error.is_none() && self.pairing {
            self.emit_value(json!({"pairing":"opened"}), true);
        } else if response.error.is_none()
            && matches!(
                method,
                "bug_report" | "logs" | "report_file" | "frame" | "snapshot" | "chat_read"
            )
        {
            self.emit_value(json!({"success":true,"response_bytes":bytes}), true);
        } else {
            let mut map = serde_json::Map::new();
            map.insert("jsonrpc".into(), json!(response.jsonrpc));
            map.insert("id".into(), json!(response.id));
            if let Some(result) = &response.result {
                map.insert("result".into(), strip_base64_payloads(result));
            }
            if let Some(error) = &response.error {
                map.insert(
                    "error".into(),
                    serde_json::to_value(error).unwrap_or_default(),
                );
            }
            self.emit_value(Value::Object(map), true);
        }
    }
    fn sanitize_response(&self, value: Value, already_stripped: bool) -> (Value, bool, bool) {
        let error = value.get("error").is_some_and(|e| !e.is_null());
        let code = value["error"]["code"].as_i64();
        // Something this engine can't do here at all is an answer, not a
        // failure (logged as info, as the client does).
        let unsupported = code == Some(RpcError::UNSUPPORTED);
        let value = if self.pairing && !error {
            json!({"pairing":"opened"})
        } else {
            match self.method.as_deref() {
                // The bundle and log reader already contain diagnostics; logging
                // their payload would recursively copy all previous logs.
                Some("bug_report" | "logs" | "report_file") if !error => {
                    json!({"summary":"diagnostic payload not duplicated","success":true})
                }
                Some("frame" | "snapshot") if !error => {
                    json!({"summary":"image payload omitted","success":true})
                }
                Some("chat_read") if !error => {
                    json!({"summary":"chat payload omitted","success":true})
                }
                _ => {
                    let mut value = if already_stripped {
                        value
                    } else {
                        strip_base64_payloads(&value)
                    };
                    // Malformed credential/pairing RPCs can echo raw secrets
                    // (including <8-char values or wrong-field values) through
                    // serde's located error message; retain only the code.
                    if error
                        && (self.credential || self.pairing)
                        && matches!(
                            code,
                            Some(
                                RpcError::PARSE_ERROR
                                    | RpcError::INVALID_REQUEST
                                    | RpcError::INVALID_PARAMS
                            )
                        )
                        && let Some(err) = value.get_mut("error").and_then(Value::as_object_mut)
                    {
                        err.insert(
                            "message".into(),
                            json!("[credential request error omitted]"),
                        );
                    }
                    value
                }
            }
        };
        (value, error, unsupported)
    }
    pub fn value(&mut self, value: Value) {
        self.emit_value(value, false);
    }
    fn emit_value(&mut self, value: Value, already_stripped: bool) {
        let (value, error, unsupported) = self.sanitize_response(value, already_stripped);
        if !error && !isocast_diagnostics::poll::permit(&self.client) {
            // Over the ordinary log's per-peer rate: developer mode keeps it.
            if isocast_diagnostics::developer() {
                emit_developer(
                    "debug",
                    "api",
                    "request completed",
                    json!({"request":self.request,"response":value,"duration_ms":self.started.elapsed().as_secs_f64()*1000.0,"client":self.client,"over_rate":true}),
                );
            }
            self.done = true;
            return;
        }
        emit(
            if error && !unsupported {
                "error"
            } else {
                "info"
            },
            "api",
            "request completed",
            json!({"request":self.request,"response":value,"duration_ms":self.started.elapsed().as_secs_f64()*1000.0,"client":self.client}),
        );
        self.done = true;
    }
}
impl Drop for ApiCall {
    fn drop(&mut self) {
        if !self.done {
            emit(
                "warn",
                "api",
                "connection ended before response",
                json!({"request":self.request,"client":self.client,"duration_ms":self.started.elapsed().as_secs_f64()*1000.0}),
            );
        }
    }
}

/// Flushes the peer's omitted-record count when its connection ends.
pub struct PeerClosed(pub Value);
impl Drop for PeerClosed {
    fn drop(&mut self) {
        isocast_diagnostics::poll::peer_closed(&self.0);
    }
}

/// Minimum new video frames dropped within [`DROP_WARN_WINDOW`] before
/// publishing a user-facing `Event::Warning` (single stray drops stay in live
/// counters, the manifest, and diagnostics logs).
pub(crate) const DROP_WARN_BURST: u64 = 10;
/// Window over which dropped frames accumulate toward [`DROP_WARN_BURST`].
pub(crate) const DROP_WARN_WINDOW: Duration = Duration::from_secs(10);
/// Minimum interval between `Event::Warning` popups for the same output.
pub(crate) const DROP_WARN_COOLDOWN: Duration = Duration::from_secs(30);

/// Coalesces live frame-drop and audio-dropout `Event::Warning` events while
/// still returning every newly observed delta for diagnostics logging.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct DropWarnGate {
    seen_total: u64,
    warned_total: u64,
    window_start: Option<Instant>,
    window_drops: u64,
    last_warned: Option<Instant>,
}

impl DropWarnGate {
    pub(crate) const fn new() -> Self {
        Self {
            seen_total: 0,
            warned_total: 0,
            window_start: None,
            window_drops: 0,
            last_warned: None,
        }
    }

    /// Start tracking from an existing baseline (e.g. after a stream reconnect).
    pub(crate) fn from_total(total: u64) -> Self {
        Self {
            seen_total: total,
            warned_total: total,
            ..Self::new()
        }
    }

    /// Allow the next qualifying drop to warn at once (e.g. when a new cause
    /// such as a slow disk first appears).
    pub(crate) fn clear_cooldown(&mut self) {
        self.last_warned = None;
    }

    /// Observe the monotonic `total` count at `now`. Returns
    /// `(new_since_last_seen, warn_delta_since_last_warning)`.
    ///
    /// When `immediate` is true (audio dropouts or a slow disk), even a single
    /// new loss warns once the cooldown has elapsed. Otherwise a burst of at
    /// least [`DROP_WARN_BURST`] within [`DROP_WARN_WINDOW`] is required.
    pub(crate) fn observe(
        &mut self,
        total: u64,
        now: Instant,
        immediate: bool,
    ) -> (u64, Option<u64>) {
        if total < self.seen_total {
            // Counter reset (for example a new take after a split).
            *self = Self::new();
        }
        if total == self.seen_total {
            return (0, None);
        }
        let delta = total - self.seen_total;
        self.seen_total = total;
        if self
            .window_start
            .is_some_and(|start| now.saturating_duration_since(start) <= DROP_WARN_WINDOW)
        {
            self.window_drops = self.window_drops.saturating_add(delta);
        } else {
            self.window_start = Some(now);
            self.window_drops = delta;
        }
        let cooled = self
            .last_warned
            .is_none_or(|at| now.saturating_duration_since(at) >= DROP_WARN_COOLDOWN);
        if cooled && (immediate || self.window_drops >= DROP_WARN_BURST) {
            let warned = total.saturating_sub(self.warned_total);
            self.warned_total = total;
            self.last_warned = Some(now);
            self.window_start = None;
            self.window_drops = 0;
            (delta, Some(warned))
        } else {
            (delta, None)
        }
    }
}

pub fn event(event: &Event) {
    if matches!(event, Event::Levels { .. } | Event::ChatChanged { .. }) {
        return;
    }
    if let Event::Status { live } = event {
        // macOS `engine metrics` already logs `recording` counters; drops and
        // overload emit their own Warning/EncoderOverload events.
        #[cfg(target_os = "macos")]
        {
            let _ = live;
            return;
        }
        // Windows and Linux have no `engine metrics` sampler yet: keep
        // recording progress logged, throttled to 10 s unless state/drops move.
        #[cfg(not(target_os = "macos"))]
        {
            #[derive(Clone, Copy)]
            struct StatusStamp {
                at: Instant,
                paused: bool,
                drops: u64,
                dropouts: u64,
            }
            static STATUS_LOG: std::sync::Mutex<Option<StatusStamp>> = std::sync::Mutex::new(None);
            let drops = live
                .files
                .iter()
                .map(|f| f.dropped_frames)
                .fold(0u64, u64::saturating_add);
            let dropouts = live
                .files
                .iter()
                .map(|f| f.audio_dropouts)
                .fold(0u64, u64::saturating_add);
            let now = Instant::now();
            let mut prev = STATUS_LOG.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(last) = *prev
                && last.paused == live.paused
                && last.drops == drops
                && last.dropouts == dropouts
                && now.duration_since(last.at) < Duration::from_secs(10)
            {
                return;
            }
            *prev = Some(StatusStamp {
                at: now,
                paused: live.paused,
                drops,
                dropouts,
            });
        }
    }
    if let Event::DataChanged { revision, keys } = event {
        static DATA_LOG: std::sync::Mutex<(Option<Instant>, u64)> =
            std::sync::Mutex::new((None, 0));
        let coalesced = {
            let mut state = DATA_LOG.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            if state
                .0
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(10))
            {
                state.1 += 1;
                return;
            }
            state.0 = Some(now);
            std::mem::take(&mut state.1)
        };
        emit(
            "info",
            "event",
            "engine event",
            json!({"type":"data_changed","revision":revision,"key_count":keys.len(),"coalesced":coalesced}),
        );
        return;
    }
    let mut fields = serde_json::to_value(event).unwrap_or_default();
    if matches!(event, Event::Status { .. })
        && let Some(files) = fields
            .get_mut("live")
            .and_then(|live| live.get_mut("files"))
            .and_then(Value::as_array_mut)
    {
        // The static encoder admission plan is already logged once when the
        // take opens and saved in `.session.json`; don't repeat it every 10 s.
        for file in files {
            if let Some(obj) = file.as_object_mut() {
                obj.remove("encoder");
            }
        }
    }
    let failed = fields["error"].is_string()
        || fields["status"]["error"].is_string()
        || fields["stream"]["state"] == "failed"
        || fields["report"]["errors"]
            .as_array()
            .is_some_and(|e| !e.is_empty());
    let level = if failed {
        "error"
    } else if matches!(event, Event::Warning { .. }) {
        "warn"
    } else {
        "info"
    };
    emit(level, "event", "engine event", fields);
}

pub fn start(daemon: &Arc<Daemon>) {
    crate::debug::start(daemon);
    let weak = Arc::downgrade(daemon);
    isocast_diagnostics::native::on_warning(move |message| {
        if let Some(daemon) = weak.upgrade() {
            daemon.publish(Event::Warning { message });
        }
    });
    let weak = Arc::downgrade(daemon);
    isocast_diagnostics::on_worker_warning(move |message| {
        if let Some(daemon) = weak.upgrade() {
            daemon.worker_failed(message);
        }
    });
    let health = isocast_diagnostics::health();
    if let Some(error) = health["init_error"].as_str() {
        daemon.publish(Event::Warning {
            message: format!("diagnostics unavailable; using stderr: {error}"),
        });
    }
    for previous in isocast_diagnostics::previous_abnormal() {
        daemon.publish(Event::Warning {
            message: format!(
                "previous isocastd launch ended abnormally: {}; use isocast report",
                previous["launch"].as_str().unwrap_or("unknown")
            ),
        });
    }
    let weak = Arc::downgrade(daemon);
    // Hold only a Weak<Daemon> across the loop so Daemon can drop cleanly;
    // panics route through `on_worker_warning` registered above.
    let _ = isocast_diagnostics::spawn("diagnostics", move || timeline(weak), |_| {});
    // One owner consumes native peak counters and immediately evaluates the
    // quality policy; never create a second LoadMonitor for the governor.
    crate::governor::start(daemon);
    // Explicit isolated, debug-only fault injection, never a public method.
    if (cfg!(debug_assertions) || isocast_protocol::api::path_env("ISOCAST_SOCKET").is_some())
        && let Ok(seconds) = std::env::var("ISOCAST_DEBUG_PANIC_AFTER")
            .unwrap_or_default()
            .parse::<u64>()
    {
        let daemon = daemon.clone();
        let _ = std::thread::Builder::new()
            .name("debug fault".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(seconds));
                match std::env::var("ISOCAST_DEBUG_PANIC_MODE").as_deref() {
                    Ok("native_exit") => {
                        use std::io::Write;
                        let text = std::env::var("ISOCAST_DEBUG_NATIVE_LINE")
                            .unwrap_or_else(|_| "native fatal marker\n".into());
                        let _ = std::io::stderr().write_all(text.as_bytes());
                        // Simulate an uncatchable native termination without
                        // running Rust destructors; never used for panics.
                        unsafe { libc::_exit(71) }
                    }
                    Ok("connection") => {
                        CONNECTION_PANIC.store(true, std::sync::atomic::Ordering::SeqCst)
                    }
                    // A panic mid-change to the control state: it may be
                    // half-updated, so recordings end by emergency stop.
                    Ok("state") => daemon.contain("debug broken control state", || {
                        let _change = daemon.state.lock();
                        panic!("requested shared-state break");
                    }),
                    // A panic while only looking at it (housekeeping, like
                    // the sampler): recordings and the stream keep running.
                    Ok("state_read") => daemon.contain("debug control-state reader", || {
                        let _look = daemon.state.read();
                        panic!("requested panic while reading shared state");
                    }),
                    _ => daemon.contain("debug worker", || {
                        panic!("ISOCAST_DEBUG_PANIC_AFTER: requested diagnostic worker panic")
                    }),
                }
            });
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct MetricsPulse {
    engine: bool,
    recording: bool,
    paused: bool,
    streaming: bool,
    stream_state: Option<isocast_protocol::stream::StreamState>,
    worker_errors: usize,
    load_warning: bool,
    drops: (u64, u64, u64, u64, u64),
}

#[cfg(any(target_os = "macos", test))]
impl MetricsPulse {
    #[cfg(target_os = "macos")]
    fn from_status(status: &isocast_protocol::api::Status) -> Self {
        use isocast_protocol::stream::StreamState;
        let active =
            |s: &isocast_protocol::stream::StreamStatus| !matches!(s.state, StreamState::Offline);
        let all_streams = status
            .streams
            .iter()
            .chain(status.vertical_streams.iter())
            .chain(status.canvases.iter().flat_map(|c| c.streams.iter()));
        let mut streaming = status.stream.as_ref().is_some_and(active);
        let mut stream_drops = 0u64;
        let mut stream_dropouts = 0u64;
        for stream in all_streams {
            streaming |= active(stream);
            stream_drops = stream_drops.saturating_add(stream.dropped_frames);
            stream_dropouts = stream_dropouts.saturating_add(stream.audio_dropouts);
        }
        if status.streams.is_empty()
            && let Some(stream) = &status.stream
        {
            stream_drops = stream_drops.saturating_add(stream.dropped_frames);
            stream_dropouts = stream_dropouts.saturating_add(stream.audio_dropouts);
        }
        let (file_drops, file_dropouts) = status.live.as_ref().map_or((0, 0), |live| {
            live.files.iter().fold((0u64, 0u64), |(d, a), f| {
                (
                    d.saturating_add(f.dropped_frames),
                    a.saturating_add(f.audio_dropouts),
                )
            })
        });
        Self {
            engine: status.engine.is_some(),
            recording: status.live.is_some(),
            paused: status.live.as_ref().is_some_and(|l| l.paused),
            streaming,
            stream_state: status.stream.as_ref().map(|s| s.state),
            worker_errors: status.engine.as_ref().map_or(0, |e| e.worker_errors.len()),
            load_warning: status.load_warning.is_some(),
            drops: (
                status.engine.as_ref().map_or(0, |e| e.missed_frames),
                file_drops,
                file_dropouts,
                stream_drops,
                stream_dropouts,
            ),
        }
    }

    fn same_state(&self, other: &Self) -> bool {
        self.engine == other.engine
            && self.recording == other.recording
            && self.paused == other.paused
            && self.streaming == other.streaming
            && self.stream_state == other.stream_state
            && self.worker_errors == other.worker_errors
            && self.load_warning == other.load_warning
    }
}

/// Steady-state metrics cadence: 10 s while recording/streaming, 15 s on idle
/// preview, 30 s when idle; immediate on state changes and 1 Hz for the first
/// 5 s of a drop burst (then every 5 s while drops persist).
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct MetricsCadence {
    last: Option<MetricsPulse>,
    last_emit: u64,
    drop_streak: u32,
}

#[cfg(any(target_os = "macos", test))]
impl MetricsCadence {
    fn should_emit(&mut self, tick: u64, pulse: MetricsPulse) -> bool {
        let Some(prev) = self.last else {
            self.last = Some(pulse);
            self.last_emit = tick;
            self.drop_streak = 0;
            return true;
        };
        let interval = if pulse.recording || pulse.streaming {
            10
        } else if pulse.engine {
            15
        } else {
            30
        };
        let dropping = pulse.drops != prev.drops;
        if dropping {
            self.drop_streak = self.drop_streak.saturating_add(1);
        } else {
            self.drop_streak = 0;
        }
        let drop_due =
            dropping && (self.drop_streak <= 5 || tick.saturating_sub(self.last_emit) >= 5);
        let due =
            !pulse.same_state(&prev) || drop_due || tick.saturating_sub(self.last_emit) >= interval;
        self.last = Some(pulse);
        if due {
            self.last_emit = tick;
        }
        due
    }
}

#[cfg(target_os = "macos")]
fn strip_static_metrics(
    system: &mut Value,
    encoders: &mut Value,
    recording: &mut Value,
    drop_prose: bool,
) {
    if drop_prose {
        if let Some(map) = system.as_object_mut() {
            map.remove("vt_scope");
            map.remove("gpu_scope");
            if let Some(power) = map.get_mut("power").and_then(Value::as_object_mut) {
                power.remove("thermal_states");
            }
        }
        if let Some(map) = encoders.as_object_mut() {
            map.remove("asset_writer_queue_reason");
            if map
                .get("asset_writer_internal_queue")
                .is_some_and(Value::is_null)
            {
                map.remove("asset_writer_internal_queue");
            }
        }
    }
    if let Some(map) = recording.as_object_mut() {
        map.remove("levels");
    }
}

fn timeline(weak: Weak<Daemon>) {
    #[cfg(target_os = "macos")]
    let mut sampler = isocast_platform_macos::diagnostics::Sampler::default();
    #[cfg(target_os = "macos")]
    let mut device_changes = isocast_platform_macos::diagnostics::DeviceChanges::default();
    #[cfg(target_os = "macos")]
    let mut cadence = MetricsCadence::default();
    #[cfg(target_os = "macos")]
    let mut emitted_once = false;
    #[cfg(target_os = "macos")]
    let mut inventory = Value::Null;
    #[cfg(target_os = "macos")]
    let mut permissions = Value::Null;
    #[cfg(target_os = "macos")]
    let mut sampler_cpu_us = 0.0;
    #[cfg(target_os = "macos")]
    let mut count = 0u64;
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        next += Duration::from_secs(1);
        let Some(daemon) = weak.upgrade() else { return };
        #[cfg(target_os = "macos")]
        let started = Instant::now();
        #[cfg(target_os = "macos")]
        let cpu = thread_cpu();
        let status = daemon.status();
        crate::debug::tick(&daemon, &status);
        #[cfg(target_os = "macos")]
        {
            let pulse = MetricsPulse::from_status(&status);
            let should_emit = cadence.should_emit(count, pulse);
            if should_emit {
                let folder = status
                    .files
                    .first()
                    .and_then(|f| f.parent())
                    .map(std::path::Path::to_owned)
                    .or_else(|| {
                        let state = daemon.state.read();
                        state
                            .setup
                            .as_ref()
                            .map(|s| crate::expand_home(&s.recording.folder))
                    })
                    .unwrap_or_else(isocast_diagnostics::logs_folder);
                let mut system = sampler.sample(&folder);
                let mut encoders = isocast_platform_macos::diagnostics::encoder_metrics();
                let mut recording = serde_json::to_value(&status.live).unwrap_or_default();
                strip_static_metrics(&mut system, &mut encoders, &mut recording, emitted_once);
                emitted_once = true;
                let log_health = isocast_diagnostics::log_health_summary();
                emit(
                    "info",
                    "metrics",
                    "engine metrics",
                    json!({"system":system,"engine":status.engine,"recording":recording,"stream":status.stream,
                    "sampler_previous_cpu_us":sampler_cpu_us,"sampler_collection_wall_us":started.elapsed().as_micros(),
                    "encoders":encoders,"log_health":log_health}),
                );
            }
            if count.is_multiple_of(10) {
                let now = isocast_platform_macos::diagnostics::permissions();
                if now != permissions {
                    emit(
                        "info",
                        "permissions",
                        "permission state changed",
                        json!({"previous":permissions,"current":now}),
                    );
                    permissions = now;
                }
            }
            let changed = device_changes.poll();
            let active = pulse.recording || pulse.streaming;
            if changed.is_some() || count == 0 || (!active && count.is_multiple_of(300)) {
                if let Some(changed) = changed {
                    emit("info", "devices", "OS device change notifications", changed);
                }
                let now = isocast_platform_macos::diagnostics::inventory();
                if now != inventory {
                    emit(
                        "info",
                        "devices",
                        "device inventory or formats changed",
                        json!({"previous":inventory,"current":now}),
                    );
                    // Devices that came or went since the last inventory
                    // (none for the first one), for watchers.
                    if !inventory.is_null() {
                        for event in devices_came_or_went(&inventory, &now) {
                            daemon.publish(event);
                        }
                    }
                    inventory = now;
                }
            }
            if should_emit {
                sampler_cpu_us = (thread_cpu() - cpu) * 1e6;
            }
            count += 1;
        }
        if Instant::now() > next {
            next = Instant::now() + Duration::from_secs(1);
        }
    }
}

/// `device_changed` events for the cameras, microphones, displays and
/// audio outputs that appear in only one of two inventories (by id). An
/// inventory that failed (no lists) compares as unchanged.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn devices_came_or_went(before: &Value, after: &Value) -> Vec<isocast_protocol::api::Event> {
    use isocast_protocol::api::{DeviceAction, DeviceKind, Event};
    let mut events = Vec::new();
    for (key, kind) in [
        ("cameras", DeviceKind::Camera),
        ("microphones", DeviceKind::Microphone),
        ("displays", DeviceKind::Display),
        ("audio_outputs", DeviceKind::AudioOutput),
    ] {
        let (Some(old), Some(new)) = (before[key].as_array(), after[key].as_array()) else {
            continue;
        };
        let id = |device: &Value| {
            device["id"]
                .as_str()
                .map_or_else(|| device["id"].to_string(), str::to_owned)
        };
        let name = |device: &Value| device["name"].as_str().unwrap_or_default().to_string();
        for (from, to, action) in [
            (new, old, DeviceAction::Added),
            (old, new, DeviceAction::Removed),
        ] {
            for device in from {
                if !to.iter().any(|other| id(other) == id(device)) {
                    events.push(Event::DeviceChanged {
                        action,
                        kind,
                        id: id(device),
                        name: name(device),
                    });
                }
            }
        }
    }
    events
}

#[cfg(target_os = "macos")]
fn thread_cpu() -> f64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    let time = unsafe { time.assume_init() };
    time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

pub fn bug_report(daemon: &Daemon, params: &BugReportParams) -> Result<BugReport, RpcError> {
    if params.preview_id.is_some() {
        return isocast_diagnostics::bundle::from_preview(params).map_err(error);
    }
    let status = daemon.status();
    let live = daemon.get(Default::default()).ok();
    let library = daemon.library();
    let mut credentials = Vec::new();
    if let Ok(key) = std::env::var("ISOCAST_STREAM_KEY") {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            credentials.push(trimmed.to_owned());
        }
    }
    if let Ok(password) = std::env::var("ISOCAST_WEBSOCKET_PASSWORD")
        && !password.is_empty()
    {
        credentials.push(password);
    }
    // Old CLI/app/native/plugin logs may predate this daemon's memory. Seed
    // the export redactor from every configured profile and the live setup
    // (including multistream destinations and extra canvases), without
    // returning those credentials on the API or writing an inventory to disk.
    let mut accounts = std::collections::BTreeSet::new();
    for entry in &library.profiles {
        if let Ok(document) = daemon.library_get(isocast_protocol::library::LibraryTarget {
            kind: isocast_protocol::library::LibraryKind::Profile,
            id: entry.id.clone(),
        }) && let Some(profile) = document.profile
        {
            push_stream_accounts(
                profile.stream.as_ref(),
                profile.vertical.as_ref().and_then(|v| v.stream.as_ref()),
                profile
                    .canvases
                    .iter()
                    .map(|c| (c.id.as_deref(), c.stream.as_ref())),
                &mut accounts,
            );
        }
    }
    if let Some(setup) = live.as_ref().and_then(|live| live.setup.as_ref()) {
        push_stream_accounts(
            setup.stream.as_ref(),
            setup.vertical.as_ref().and_then(|v| v.stream.as_ref()),
            setup
                .canvases
                .iter()
                .map(|c| (c.id.as_deref(), c.stream.as_ref())),
            &mut accounts,
        );
    }
    // This build's key and an old one it may still read (#63).
    for account in accounts {
        if account.is_empty() {
            continue;
        }
        for service in [
            crate::key_service(),
            isocast_engine::stream::LEGACY_KEY_SERVICE,
        ] {
            if let Ok(Some(key)) = crate::secret(service, &account)
                && !key.is_empty()
            {
                credentials.push(key);
            }
        }
    }
    // Seed engine-local obs-websocket password and remote identity key even
    // when those servers were not started in this launch (read-only, no UI
    // prompt on macOS, skipped when never configured).
    let setup_path = isocast_protocol::api::setup_path();
    let ws_settings = setup_path.with_extension("websocket.json");
    let remote_settings = setup_path.with_extension("remote.json");
    if ws_settings.is_file() || remote_settings.is_file() {
        let app_id = crate::app_identifier().unwrap_or_else(|| "dev.isocast.unbundled".into());
        if ws_settings.is_file() {
            let socket = isocast_protocol::api::socket_path();
            let account = if socket == isocast_protocol::api::default_socket_path() {
                "obs-websocket".to_string()
            } else {
                format!("obs-websocket:{}", socket.display())
            };
            if let Ok(Some(password)) = crate::secret(&format!("{app_id}.websocket"), &account)
                && !password.is_empty()
            {
                credentials.push(password);
            }
        }
        if remote_settings.is_file()
            && let Ok(abs) = std::path::absolute(&remote_settings)
            && let Ok(Some(key)) =
                crate::secret(&format!("{app_id}.remote.engine"), &abs.to_string_lossy())
            && !key.is_empty()
        {
            credentials.push(key);
        }
    }
    let profile = library.profile.as_ref().and_then(|id| {
        daemon
            .library_get(isocast_protocol::library::LibraryTarget {
                kind: isocast_protocol::library::LibraryKind::Profile,
                id: id.clone(),
            })
            .ok()
    });
    let mut folders = Vec::new();
    if let Some(setup) = live.as_ref().and_then(|live| live.setup.as_ref()) {
        // The recordings folder and its newest project folders.
        folders.extend(isocast_protocol::project::recording_folders(
            &crate::expand_home(&setup.recording.folder),
            10,
        ));
    }
    if let Some(last) = &status.last {
        folders.push(last.folder.clone());
    }
    for file in &status.files {
        if let Some(parent) = file.parent() {
            folders.push(parent.to_owned());
        }
    }
    folders.sort();
    folders.dedup();
    // Machine-only doctor: no source opens, consent dialogs or recording-disk write test.
    let doctor = crate::doctor(None, None, &|_| false);
    #[cfg(target_os = "macos")]
    let folder = folders
        .first()
        .cloned()
        .unwrap_or_else(isocast_diagnostics::logs_folder);
    #[cfg(target_os = "macos")]
    let platform = json!({"environment":isocast_platform_macos::diagnostics::environment(&folder),
        "permissions":isocast_platform_macos::diagnostics::permissions(),"devices":isocast_platform_macos::diagnostics::inventory()});
    #[cfg(not(target_os = "macos"))]
    let platform = {
        let devices = crate::devices()
            .map(|d| report_devices(&d))
            .unwrap_or_else(|e| json!({"error":e.to_string()}));
        let gpu = isocast_engine::gpu::Gpu::adapter_info().map(|g| json!({"name":g.name,"backend":format!("{:?}",g.backend),"driver":g.driver,"driver_info":g.driver_info})).unwrap_or_else(|e| json!({"error":e.to_string()}));
        let permissions = crate::permissions()
            .map(|p| json!(p))
            .unwrap_or_else(|e| json!({"error":e.to_string()}));
        json!({"environment":{"os":doctor.machine.os,"hardware":doctor.machine,"gpu":gpu}, "permissions":{"capture":permissions}, "devices":devices})
    };
    let snapshot = json!({"environment":platform["environment"],"permissions":platform["permissions"],"devices":platform["devices"],
        "doctor":doctor,"status":status,"setup":isocast_protocol::to_json(live).unwrap_or_default(),"library":library,"profile":profile,"plugins":daemon.plugins.list(),
        "diagnostics":isocast_diagnostics::health(),"build":{"version":env!("CARGO_PKG_VERSION"),"commit":env!("ISOCAST_BUILD_COMMIT"),"profile":env!("ISOCAST_BUILD_PROFILE"),"arch":std::env::consts::ARCH}});
    isocast_diagnostics::bundle::generate(params, snapshot, &folders, credentials).map_err(error)
}

fn push_stream_accounts<'a>(
    main: Option<&isocast_protocol::stream::StreamSettings>,
    vertical: Option<&isocast_protocol::stream::StreamSettings>,
    canvases: impl IntoIterator<
        Item = (
            Option<&'a str>,
            Option<&'a isocast_protocol::stream::StreamSettings>,
        ),
    >,
    out: &mut std::collections::BTreeSet<String>,
) {
    use isocast_protocol::CanvasId;
    if let Some(stream) = main {
        for destination in stream.resolve_canvas(CanvasId::Main) {
            out.insert(destination.key_account);
        }
    }
    if let Some(stream) = vertical {
        for destination in stream.resolve_canvas(CanvasId::Vertical) {
            out.insert(destination.key_account);
        }
    }
    for (id, stream) in canvases {
        if let (Some(id), Some(stream)) = (id, stream)
            && let Ok(canvas) = CanvasId::parse(id)
        {
            for destination in stream.resolve_canvas(canvas) {
                out.insert(destination.key_account);
            }
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn report_devices(devices: &isocast_protocol::devices::Devices) -> Value {
    // Never export desktop window lists, process paths, audio clients or their titles.
    json!({"displays":devices.displays,"cameras":devices.cameras,"microphones":devices.microphones,"audio_outputs":devices.audio_outputs})
}

pub fn error(message: String) -> RpcError {
    RpcError {
        code: if message.starts_with("params.") {
            RpcError::INVALID_PARAMS
        } else {
            RpcError::FAILED
        },
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::api::{DeviceAction, DeviceKind, Event};

    #[test]
    fn report_inventory_only_contains_capture_devices() {
        let devices = isocast_protocol::devices::Devices {
            windows: vec![isocast_protocol::devices::Window {
                id: 1,
                app: "private-app".into(),
                bundle_id: "private-path".into(),
                title: Some("private-title".into()),
                width: 20,
                height: 10,
            }],
            notes: vec!["private-note".into()],
            ..Default::default()
        };
        let inventory = report_devices(&devices);
        assert!(inventory["microphones"].is_array());
        assert!(inventory.get("windows").is_none());
        assert!(inventory.get("audio_apps").is_none());
        assert!(!inventory.to_string().contains("private"));
    }

    #[test]
    fn devices_that_came_or_went_become_events() {
        let before = json!({"cameras":[{"id":"a","name":"Cam A"}],"microphones":[{"id":"m","name":"Mic"}],
            "displays":[{"id":1,"name":"Built-in"}],"audio_outputs":[]});
        let after = json!({"cameras":[{"id":"b","name":"Cam B"}],"microphones":[{"id":"m","name":"Mic"}],
            "displays":[{"id":1,"name":"Built-in"}],"audio_outputs":[{"id":"o","name":"Out"}]});
        let events = devices_came_or_went(&before, &after);
        let found: Vec<_> = events
            .iter()
            .map(|e| match e {
                Event::DeviceChanged {
                    action, kind, id, ..
                } => (*action, *kind, id.as_str()),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            found,
            [
                (DeviceAction::Added, DeviceKind::Camera, "b"),
                (DeviceAction::Removed, DeviceKind::Camera, "a"),
                (DeviceAction::Added, DeviceKind::AudioOutput, "o"),
            ]
        );
        // A failed inventory (no lists) is no change.
        assert!(devices_came_or_went(&before, &json!({"error":"x"})).is_empty());
    }

    #[test]
    fn api_call_strips_base64_and_classifies_method_before_redaction() {
        let png = "iVBORw0KGgo=".repeat(100);
        let mut r = Redactor::report(
            false,
            &Value::Null,
            vec!["snapshot".into(), "bug_report".into(), "frame".into()],
        );
        let client = json!({"pid": 1});
        let mut apply = ApiCall::new_with(
            r#"{"jsonrpc":"2.0","id":1,"method":"apply_checked","params":{"patch":{}}}"#,
            &client,
            |v| r.value(v),
        );
        let (safe, is_err, _) = apply.sanitize_response(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "applied": true,
                    "revision": 7,
                    "contact_sheet": {"scenes": ["main"], "width": 640, "height": 360, "png_base64": png},
                    "extra": {"jpeg_base64": "AAAA", "data_base64": "BBBBBB"}
                }
            }),
            false,
        );
        apply.done = true;
        assert!(!is_err);
        assert_eq!(safe["result"]["applied"], true);
        assert!(safe["result"]["contact_sheet"].get("png_base64").is_none());
        assert_eq!(
            safe["result"]["contact_sheet"]["png_base64_bytes"],
            png.len()
        );
        assert_eq!(safe["result"]["extra"]["jpeg_base64_bytes"], 4);
        assert_eq!(safe["result"]["extra"]["data_base64_bytes"], 6);
        assert!(!safe.to_string().contains("iVBORw0KGgo"));

        // Even when a learned secret rewrites request.method to "[redacted]",
        // the pre-redaction method still triggers omission.
        for (method, expected) in [
            ("snapshot", "image payload omitted"),
            ("frame", "image payload omitted"),
            ("bug_report", "diagnostic payload not duplicated"),
            ("chat_read", "chat payload omitted"),
        ] {
            let line = format!(r#"{{"jsonrpc":"2.0","id":2,"method":"{method}"}}"#);
            let mut call = ApiCall::new_with(&line, &client, |v| r.value(v));
            assert_eq!(call.method.as_deref(), Some(method));
            if matches!(method, "snapshot" | "bug_report") {
                assert_eq!(call.request["method"], "[redacted]");
            }
            let (out, _, _) = call.sanitize_response(json!({"result": {"raw": "secret"}}), false);
            call.done = true;
            assert_eq!(out["summary"], expected, "{method}");
        }
        let mut pair = ApiCall::new_with(
            r#"{"jsonrpc":"2.0","id":3,"method":"remote_pair_begin","params":{"pin":"123456"}}"#,
            &client,
            |v| r.value(v),
        );
        assert!(pair.pairing());
        assert_eq!(pair.request["params"], "[pairing material omitted]");
        let (out, _, _) = pair.sanitize_response(json!({"result": {"code": "123456"}}), false);
        pair.done = true;
        assert_eq!(out, json!({"pairing": "opened"}));
    }

    #[test]
    fn api_call_omits_credential_params_and_malformed_errors() {
        let mut r = Redactor::report(false, &Value::Null, Vec::new());
        let client = json!({"pid": 1});
        for method in ["stream_key_set", "websocket_enable", "whep_offer"] {
            let line = format!(
                r#"{{"method":"{method}","id":"s3cr3t","extra":"leak","params":{{"service":"pw1","key":"long-secret-key"}}}}"#
            );
            let mut call = ApiCall::new_with(&line, &client, |v| r.value(v));
            assert!(!call.pairing());
            assert_eq!(call.request["params"], "[credential params omitted]");
            assert!(call.request.get("id").is_none());
            assert!(call.request.get("extra").is_none());
            assert!(!call.request.to_string().contains("pw1"));
            let (err_out, is_err, _) = call.sanitize_response(
                json!({"error": {"code": RpcError::INVALID_PARAMS, "message": "unknown variant `pw1`"}}),
                false,
            );
            call.done = true;
            assert!(is_err);
            assert_eq!(
                err_out["error"]["message"],
                "[credential request error omitted]"
            );
        }
        assert_eq!(r.text("echo long-secret-key"), "echo [redacted]");
    }

    #[test]
    fn stream_account_seeding_includes_multistream_and_extra_canvases() {
        use isocast_protocol::stream::StreamSettings;
        let main: StreamSettings = serde_json::from_value(json!({
            "service": "twitch",
            "destinations": [{"id": "yt", "service": "youtube"}]
        }))
        .unwrap();
        let vertical: StreamSettings =
            serde_json::from_value(json!({"service": "youtube"})).unwrap();
        let square: StreamSettings = serde_json::from_value(json!({
            "service": "twitch",
            "destinations": [{"id": "alt", "service": "youtube"}]
        }))
        .unwrap();
        let mut accounts = std::collections::BTreeSet::new();
        push_stream_accounts(
            Some(&main),
            Some(&vertical),
            [
                (Some("square"), Some(&square)),
                (Some("BAD ID"), Some(&square)),
            ],
            &mut accounts,
        );
        for expected in [
            "twitch",
            "youtube [yt]",
            "canvas:vertical:main:youtube",
            "canvas:square:main:twitch",
            "canvas:square:alt:youtube",
        ] {
            assert!(
                accounts.contains(expected),
                "{expected} missing from {accounts:?}"
            );
        }
        assert_eq!(accounts.len(), 5);
    }

    #[test]
    fn metrics_cadence_throttles_steady_state_and_bursts_on_drops() {
        let mut cadence = MetricsCadence::default();
        let mut pulse = MetricsPulse {
            engine: true,
            recording: true,
            ..Default::default()
        };
        assert!(cadence.should_emit(0, pulse));
        for tick in 1..10 {
            assert!(!cadence.should_emit(tick, pulse), "tick {tick}");
        }
        assert!(cadence.should_emit(10, pulse));
        // First 5 consecutive dropping ticks emit at 1 Hz, then every 5 s.
        for tick in 12..=16 {
            pulse.drops.0 += 1;
            assert!(cadence.should_emit(tick, pulse), "drop tick {tick}");
        }
        pulse.drops.0 += 1;
        assert!(!cadence.should_emit(17, pulse));
        pulse.drops.0 += 1;
        assert!(cadence.should_emit(21, pulse));
        // State transition emits immediately.
        pulse.recording = false;
        assert!(cadence.should_emit(22, pulse));
    }

    #[test]
    fn drop_warn_gate_quiets_stray_drops_and_coalesces_bursts() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut gate = DropWarnGate::new();

        // Stray 1-3 frame drops (matching 6 drops over 131 s) are logged, not toasted.
        assert_eq!(gate.observe(1, at(16), false), (1, None));
        assert_eq!(gate.observe(2, at(18), false), (1, None));
        assert_eq!(gate.observe(2, at(20), false), (0, None));
        assert_eq!(gate.observe(3, at(90), false), (1, None));
        assert_eq!(gate.observe(6, at(121), false), (3, None));

        // A burst of 10+ within 10 s warns once with accumulated unwarned drops.
        assert_eq!(gate.observe(10, at(125), false), (4, None));
        assert_eq!(gate.observe(13, at(129), false), (3, Some(13)));

        // Further drops inside the 30 s cooldown stay log-only.
        assert_eq!(gate.observe(33, at(140), false), (20, None));
        // Once cooled, a new burst reports everything since the last warning.
        assert_eq!(gate.observe(45, at(160), false), (12, Some(32)));

        // Immediate mode (audio dropouts / slow disk) warns on a single loss,
        // still respecting cooldown unless cleared for a new cause.
        let mut audio = DropWarnGate::new();
        assert_eq!(audio.observe(1, at(1), true), (1, Some(1)));
        assert_eq!(audio.observe(2, at(5), true), (1, None));
        audio.clear_cooldown();
        assert_eq!(audio.observe(3, at(6), true), (1, Some(2)));

        // Counter reset (e.g. take split) starts fresh.
        assert_eq!(gate.observe(10, at(200), false), (10, Some(10)));
    }
}
