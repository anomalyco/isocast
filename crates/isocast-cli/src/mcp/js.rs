//! Sandboxed JavaScript execution engine for the MCP `run` tool (`rquickjs` /
//! QuickJS-NG).
//!
//! Sandbox properties:
//! - Only standard ECMAScript built-ins, `isocast` and `console` exist: no
//!   filesystem, network, process, environment, module loader or timers.
//! - Hard memory limit (`MEMORY_LIMIT`), stack limit (`STACK_LIMIT`), and wall
//!   time limit (default 60 s, max 300 s) enforced via QuickJS's interrupt
//!   handler, cancellation token, and bounded socket deadlines.
//! - Errors include line numbers (`script.js:<line>`).
//! - Any failed `isocast.<method>()` call rejects with the engine's exact error
//!   message so scripts cannot silently ignore refusals.
//! - Once timed out or cancelled, no further engine calls are dispatched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use isocast_protocol::api::{EventKind, SourceRun, WatchParams, method_names};
use rquickjs::context::EvalOptions;
use rquickjs::prelude::{Async, Func, Rest};
use rquickjs::promise::Promised;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Exception, Promise,
    Value as JsValue,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::client::Client;
use crate::mcp::search::STREAMING_METHODS;

/// Default wall-clock time limit for one `run` script.
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 60.0;
/// Maximum allowed wall-clock time limit for one `run` script.
pub const MAX_TIMEOUT_SECONDS: f64 = 300.0;
/// QuickJS heap limit (64 MiB).
pub const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
/// QuickJS stack limit (256 KiB inside a 4 MiB OS worker stack).
pub const STACK_LIMIT: usize = 256 * 1024;
/// Maximum bytes captured across `console.log`/`warn`/`error`.
const MAX_LOG_BYTES: usize = 64 * 1024;
/// Maximum number of log lines captured.
const MAX_LOG_LINES: usize = 500;
/// Maximum JS source size (512 KiB).
const MAX_CODE_BYTES: usize = 512 * 1024;
/// Maximum serialized JSON payload for one `isocast.<method>` call or script
/// return value (16 MiB; matches the daemon's request cap and fits snapshot PNGs).
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// Maximum serialized JSON payload for `isocast.wait(spec)` (64 KiB).
const MAX_WAIT_SPEC_BYTES: usize = 64 * 1024;
/// Maximum blocking threads in a `run` script's Tokio runtime.
const MAX_BLOCKING_THREADS: usize = 8;
/// Maximum concurrent in-flight engine RPCs and waits per `run` script.
const MAX_CONCURRENT_CALLS: usize = 8;
/// Maximum queued plus in-flight engine RPCs and waits per `run` script.
const MAX_PENDING_CALLS: usize = 32;
/// How long to wait for blocking tasks when tearing down the script runtime.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(200);
const LOG_TRUNCATED_MARKER: &str = "... (console output truncated)";
/// Slice length for interruptible event waits on the watch socket.
const WAIT_POLL_SLICE: Duration = Duration::from_millis(50);

/// Result of a completed JS script.
#[derive(Debug, Clone, Serialize)]
pub struct RunOutput {
    pub result: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    pub duration_ms: u64,
}

/// Failure from executing a JS script (carries any logs written before failing).
#[derive(Debug, Clone)]
pub struct RunError {
    pub message: String,
    pub logs: Vec<String>,
    #[cfg_attr(not(test), expect(dead_code))]
    pub timed_out: bool,
    #[expect(dead_code)]
    pub cancelled: bool,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        if !self.logs.is_empty() {
            write!(
                f,
                "\n\nconsole output before error:\n{}",
                self.logs.join("\n")
            )?;
        }
        Ok(())
    }
}

/// Specification passed to `isocast.wait(spec)`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitSpec {
    /// Wait for one source id to reach `state`.
    #[serde(default)]
    pub source: Option<String>,
    /// Wait for multiple source ids to reach `state`.
    #[serde(default)]
    pub sources: Option<Vec<String>>,
    /// Desired source state: `settled` (default: running, paused, failed, or
    /// waiting_for_permission), `running`, or `failed`.
    #[serde(default)]
    pub state: Option<String>,
    /// Wait for an engine event kind (e.g. `scene_changed`, `stopped`, `warning`).
    #[serde(default)]
    pub event: Option<String>,
    /// Optional exact key/value match on the awaited event object.
    #[serde(default, rename = "match")]
    pub r#match: Option<Map<String, Value>>,
    /// Seconds to wait (default 10, clamped to script's remaining time).
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
}

/// Engine RPC backend invoked from JS (trait so unit tests can mock it without
/// launching a daemon, while production uses [`DaemonBridge`]).
pub trait EngineBridge: Send + Sync + 'static {
    fn call(&self, method: &str, params: Option<Value>, deadline: Instant)
    -> Result<Value, String>;

    fn wait(
        &self,
        spec: WaitSpec,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
    ) -> Result<Value, String>;
}

/// Production bridge talking to `isocastd` over its local or remote client.
pub struct DaemonBridge {
    pub by: String,
}

impl EngineBridge for DaemonBridge {
    fn call(
        &self,
        method: &str,
        params: Option<Value>,
        deadline: Instant,
    ) -> Result<Value, String> {
        if STREAMING_METHODS.contains(&method) {
            return Err(format!(
                "`{method}` opens a streaming connection and cannot be called directly; use \
                 `isocast.wait(...)` for events or `snapshot`/`frame` for pictures"
            ));
        }
        crate::mcp::compact::invoke_engine_for_mcp(&self.by, method, params, Some(deadline))
    }

    fn wait(
        &self,
        spec: WaitSpec,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
    ) -> Result<Value, String> {
        let wait_secs = spec.timeout_seconds.unwrap_or(10.0);
        if !wait_secs.is_finite() || wait_secs < 0.0 || wait_secs > MAX_TIMEOUT_SECONDS {
            return Err(format!(
                "wait: timeout_seconds must be between 0 and {MAX_TIMEOUT_SECONDS}"
            ));
        }
        let wait_deadline = (Instant::now() + Duration::from_secs_f64(wait_secs)).min(deadline);

        match (&spec.source, &spec.sources, &spec.event) {
            (None, None, Some(event_kind)) => {
                wait_for_event(event_kind, spec.r#match.as_ref(), cancel, wait_deadline)
            }
            (Some(_), _, None) | (_, Some(_), None) => {
                let mut ids = Vec::new();
                if let Some(s) = spec.source {
                    ids.push(s);
                }
                if let Some(list) = spec.sources {
                    ids.extend(list);
                }
                if ids.is_empty() {
                    return Err("wait: give at least one source id".into());
                }
                let want_state = spec.state.as_deref().unwrap_or("settled");
                if !matches!(want_state, "settled" | "running" | "failed") {
                    return Err(format!(
                        "wait: unknown state {want_state:?}; valid: settled, running, failed"
                    ));
                }
                wait_for_sources(&ids, want_state, cancel, wait_deadline)
            }
            (None, None, None) => Err(
                "wait: give `source`, `sources`, or `event` (e.g. { source: \"cam\", state: \
                 \"running\" } or { event: \"stopped\" })"
                    .into(),
            ),
            _ => Err("wait: give either `source`/`sources` or `event`, not both".into()),
        }
    }
}

fn wait_for_event(
    event_kind: &str,
    filter: Option<&Map<String, Value>>,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
) -> Result<Value, String> {
    let parsed_kind: EventKind = serde_json::from_value(Value::String(event_kind.to_string()))
        .map_err(|_| {
            format!(
                "wait: unknown event {event_kind:?}; valid: {}",
                EventKind::NAMES.join(", ")
            )
        })?;
    if cancel.load(Ordering::Relaxed) {
        return Err("wait cancelled".into());
    }
    if Instant::now() >= deadline {
        return Err(format!("wait: timed out waiting for event {event_kind:?}"));
    }
    let client = Client::connect_or_launch().map_err(|err| format!("{err:#}"))?;
    let (_, mut stream) = client
        .watch_stream(Some(WatchParams {
            kinds: Some(vec![parsed_kind]),
            except: Vec::new(),
        }))
        .map_err(|err| format!("{err:#}"))?;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("wait cancelled".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("wait: timed out waiting for event {event_kind:?}"));
        }
        let slice = (deadline - now).min(WAIT_POLL_SLICE);
        if let Some(ev) = stream
            .next_timeout(slice)
            .map_err(|err| format!("{err:#}"))?
            && event_matches(&ev, event_kind, filter)
        {
            return Ok(ev);
        }
    }
}

fn event_matches(event: &Value, event_kind: &str, filter: Option<&Map<String, Value>>) -> bool {
    // Remote watches also deliver `remote_heartbeat` regardless of `kinds`.
    if event.get("type").and_then(Value::as_str) != Some(event_kind) {
        return false;
    }
    let Some(filter) = filter else {
        return true;
    };
    let Some(obj) = event.as_object() else {
        return false;
    };
    filter.iter().all(|(k, v)| obj.get(k) == Some(v))
}

fn wait_for_sources(
    ids: &[String],
    want_state: &str,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
) -> Result<Value, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("wait cancelled".into());
    }
    if Instant::now() >= deadline {
        return Err(format!(
            "wait: timed out waiting for sources [{}] to reach {want_state:?}",
            ids.join(", ")
        ));
    }
    // Open watch BEFORE reading status so no transition slips between them.
    let watch_client = Client::connect_or_launch().map_err(|err| format!("{err:#}"))?;
    let (_, mut stream) = watch_client
        .watch_stream(Some(WatchParams {
            kinds: Some(vec![EventKind::SourceChanged]),
            except: Vec::new(),
        }))
        .map_err(|err| format!("{err:#}"))?;

    let mut query = Client::connect_or_launch().map_err(|err| format!("{err:#}"))?;
    let status = query
        .call_value_until("status", None, deadline)
        .map_err(|err| format!("{err:#}"))?;
    drop(query);

    let mut states: Map<String, Value> = Map::new();
    if let Some(sources) = status.pointer("/engine/sources").and_then(Value::as_array) {
        for s in sources {
            if let Some(id) = s.get("source").and_then(Value::as_str)
                && ids.iter().any(|wanted| wanted == id)
            {
                states.insert(id.to_string(), s.clone());
            }
        }
    }

    loop {
        if let Some(result) = evaluate_source_wait(ids, want_state, &states)? {
            return Ok(result);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("wait cancelled".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "wait: timed out waiting for sources [{}] to reach {want_state:?}",
                ids.join(", ")
            ));
        }
        let slice = (deadline - now).min(WAIT_POLL_SLICE);
        if let Some(ev) = stream
            .next_timeout(slice)
            .map_err(|err| format!("{err:#}"))?
            && let Some(st) = ev.get("status")
            && let Some(id) = st.get("source").and_then(Value::as_str)
            && ids.iter().any(|wanted| wanted == id)
        {
            states.insert(id.to_string(), st.clone());
        }
    }
}

fn evaluate_source_wait(
    ids: &[String],
    want_state: &str,
    states: &Map<String, Value>,
) -> Result<Option<Value>, String> {
    let mut all_ready = true;
    for id in ids {
        let Some(st) = states.get(id) else {
            all_ready = false;
            continue;
        };
        let run: Option<SourceRun> = st
            .get("state")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok());
        match want_state {
            "running" => match run {
                Some(SourceRun::Running | SourceRun::Paused) => {}
                Some(SourceRun::Failed | SourceRun::WaitingForPermission) => {
                    let err = st
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("source failed");
                    return Err(format!("source {id:?} failed: {err}"));
                }
                _ => all_ready = false,
            },
            "failed" => match run {
                Some(SourceRun::Failed | SourceRun::WaitingForPermission) => {}
                _ => all_ready = false,
            },
            _ => {
                // "settled"
                match run {
                    Some(
                        SourceRun::Running
                        | SourceRun::Paused
                        | SourceRun::Off
                        | SourceRun::Failed
                        | SourceRun::WaitingForPermission,
                    ) => {}
                    _ => all_ready = false,
                }
            }
        }
    }
    if all_ready {
        Ok(Some(Value::Object(states.clone())))
    } else {
        Ok(None)
    }
}

#[derive(Default)]
struct LogBuffer {
    lines: Vec<String>,
    bytes: usize,
    truncated: bool,
}

impl LogBuffer {
    fn remaining_bytes(&self) -> Option<usize> {
        if self.truncated || self.lines.len() >= MAX_LOG_LINES || self.bytes >= MAX_LOG_BYTES {
            None
        } else {
            Some(MAX_LOG_BYTES - self.bytes)
        }
    }

    fn mark_truncated(&mut self) {
        if !self.truncated {
            self.truncated = true;
            self.lines.push(LOG_TRUNCATED_MARKER.into());
        }
    }

    fn push(&mut self, mut line: String, line_truncated: bool) {
        let Some(remaining) = self.remaining_bytes() else {
            self.mark_truncated();
            return;
        };
        let mut cut = line_truncated;
        if line.len() > remaining {
            line.truncate(line.floor_char_boundary(remaining));
            cut = true;
        }
        if !line.is_empty() || !cut {
            self.bytes += line.len();
            self.lines.push(line);
        }
        if cut {
            self.mark_truncated();
        }
    }
}

struct CancelGuard(Arc<AtomicBool>);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(SHUTDOWN_TIMEOUT);
        }
    }
}

/// Execute JavaScript `code` in a fresh sandboxed QuickJS-NG runtime on a
/// dedicated worker thread with strict memory, stack, and wall-time limits.
pub fn execute_script<B: EngineBridge>(
    code: &str,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    bridge: Arc<B>,
) -> Result<RunOutput, RunError> {
    if code.len() > MAX_CODE_BYTES {
        return Err(RunError {
            message: format!(
                "script exceeds maximum length ({} bytes > {MAX_CODE_BYTES})",
                code.len()
            ),
            logs: Vec::new(),
            timed_out: false,
            cancelled: false,
        });
    }

    let started = Instant::now();
    let deadline = started + timeout;
    let code = code.to_string();
    let logs = Arc::new(Mutex::new(LogBuffer::default()));
    let logs_worker = logs.clone();
    let cancel_worker = cancel.clone();

    let handle = std::thread::Builder::new()
        .name("mcp-js-run".into())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .max_blocking_threads(MAX_BLOCKING_THREADS)
                .build()
                .map_err(|err| RunError {
                    message: format!("failed to create async runtime: {err}"),
                    logs: Vec::new(),
                    timed_out: false,
                    cancelled: false,
                })?;
            let rt_guard = RuntimeGuard(Some(rt));
            let cancel_guard = CancelGuard(cancel_worker.clone());
            let local = tokio::task::LocalSet::new();
            let result = local.block_on(
                rt_guard.0.as_ref().expect("runtime is present"),
                async move {
                    run_in_quickjs(&code, started, deadline, cancel_worker, bridge, logs_worker)
                        .await
                },
            );
            drop(local);
            drop(cancel_guard);
            drop(rt_guard);
            result
        })
        .map_err(|err| RunError {
            message: format!("failed to spawn JS worker thread: {err}"),
            logs: Vec::new(),
            timed_out: false,
            cancelled: false,
        })?;

    match handle.join() {
        Ok(res) => res,
        Err(_) => Err(RunError {
            message: "JS sandbox worker panicked".into(),
            logs: std::mem::take(&mut logs.lock().unwrap_or_else(|e| e.into_inner()).lines),
            timed_out: false,
            cancelled: false,
        }),
    }
}

async fn run_in_quickjs<B: EngineBridge>(
    code: &str,
    started: Instant,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    bridge: Arc<B>,
    logs: Arc<Mutex<LogBuffer>>,
) -> Result<RunOutput, RunError> {
    let take_logs = || std::mem::take(&mut logs.lock().unwrap_or_else(|e| e.into_inner()).lines);
    let make_err = |message: String, timed_out: bool, cancelled: bool| RunError {
        message,
        logs: take_logs(),
        timed_out,
        cancelled,
    };

    let runtime = AsyncRuntime::new()
        .map_err(|err| make_err(format!("failed to start JS runtime: {err}"), false, false))?;
    runtime.set_memory_limit(MEMORY_LIMIT).await;
    runtime.set_max_stack_size(STACK_LIMIT).await;

    let cancel_interrupt = cancel.clone();
    let timed_out_flag = Arc::new(AtomicBool::new(false));
    let timed_out_interrupt = timed_out_flag.clone();
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            if cancel_interrupt.load(Ordering::Relaxed) {
                return true;
            }
            if Instant::now() >= deadline {
                timed_out_interrupt.store(true, Ordering::Relaxed);
                return true;
            }
            false
        })))
        .await;

    let context = AsyncContext::full(&runtime)
        .await
        .map_err(|err| make_err(format!("failed to create JS context: {err}"), false, false))?;

    let wrapped = format!("(async () => {{{code}\n}})()");
    let cancel_eval = cancel.clone();
    let timed_out_eval = timed_out_flag.clone();
    let logs_eval = logs.clone();

    let eval_outcome: Result<Result<Value, String>, rquickjs::JobError> = context
        .async_with(async |ctx| {
            // 1. Install `console`.
            install_console(
                &ctx,
                logs_eval.clone(),
                cancel_eval.clone(),
                timed_out_eval.clone(),
                deadline,
            )
            .map_err(|err| format_ctx_err(&ctx, err))?;

            // 2. Install internal async host bridges `__isocast_call` and `__isocast_wait`.
            install_host_bridges(
                &ctx,
                bridge.clone(),
                cancel_eval.clone(),
                timed_out_eval.clone(),
                deadline,
            )
            .map_err(|err| format_ctx_err(&ctx, err))?;

            // 3. Build `globalThis.isocast` proxy exposing every engine method + `wait`,
            //    then delete internal host globals so user code sees only `isocast` and `console`.
            install_isocast_object(&ctx).map_err(|err| format_ctx_err(&ctx, err))?;

            // 4. Evaluate user script with exact line numbers (`script.js`).
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = true;
            opts.promise = false;
            opts.filename = Some("script.js".to_string());

            let promise = ctx
                .eval_with_options::<Promise<'_>, _>(wrapped.as_bytes(), opts)
                .catch(&ctx)
                .map_err(format_caught_error)?;

            let fut = promise.into_future::<JsValue<'_>>();
            let tokio_deadline = tokio::time::Instant::from_std(deadline);
            let resolved = tokio::select! {
                res = fut => res,
                _ = tokio::time::sleep_until(tokio_deadline) => {
                    timed_out_eval.store(true, Ordering::SeqCst);
                    cancel_eval.store(true, Ordering::SeqCst);
                    return Err("script timed out".to_string());
                }
                _ = wait_cancelled(cancel_eval.clone()) => {
                    return Err("script cancelled".to_string());
                }
            };

            let value = resolved.catch(&ctx).map_err(format_caught_error)?;
            if value.is_undefined() {
                return Ok(Value::Null);
            }
            match ctx.json_stringify(value).catch(&ctx) {
                Ok(Some(json_str)) => {
                    parse_bounded_js_json(json_str, MAX_JSON_BYTES, "return value")
                }
                Ok(None) => Ok(Value::Null),
                Err(err) => Err(format_caught_error(err)),
            }
        })
        .await;

    // Signal cancellation so any detached wait stops promptly before dropping runtime.
    cancel.store(true, Ordering::SeqCst);
    drop(context);
    drop(runtime);

    let was_timed_out = timed_out_flag.load(Ordering::Relaxed);
    let was_cancelled = cancel.load(Ordering::Relaxed) && !was_timed_out;

    match eval_outcome {
        Ok(Ok(result)) => Ok(RunOutput {
            result,
            logs: take_logs(),
            duration_ms: started.elapsed().as_millis() as u64,
        }),
        Ok(Err(msg)) => {
            if was_timed_out {
                Err(make_err(
                    format!(
                        "script timed out after {:.1}s",
                        deadline.saturating_duration_since(started).as_secs_f64()
                    ),
                    true,
                    false,
                ))
            } else if msg == "script cancelled" {
                Err(make_err("script cancelled".into(), false, true))
            } else {
                Err(make_err(msg, false, was_cancelled))
            }
        }
        Err(_) => {
            if was_timed_out {
                Err(make_err(
                    format!(
                        "script timed out after {:.1}s",
                        deadline.saturating_duration_since(started).as_secs_f64()
                    ),
                    true,
                    false,
                ))
            } else {
                Err(make_err(
                    "unhandled asynchronous error in script".into(),
                    false,
                    was_cancelled,
                ))
            }
        }
    }
}

async fn wait_cancelled(cancel: Arc<AtomicBool>) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn check_active(
    cancel: &AtomicBool,
    timed_out: &AtomicBool,
    deadline: Instant,
) -> Result<(), &'static str> {
    if cancel.load(Ordering::Relaxed) {
        return Err("script cancelled");
    }
    if Instant::now() >= deadline {
        timed_out.store(true, Ordering::SeqCst);
        cancel.store(true, Ordering::SeqCst);
        return Err("script timed out");
    }
    Ok(())
}

fn push_bounded_str(out: &mut String, text: &str, max_bytes: usize) -> bool {
    let left = max_bytes.saturating_sub(out.len());
    if text.len() <= left {
        out.push_str(text);
        false
    } else {
        out.push_str(&text[..text.floor_char_boundary(left)]);
        true
    }
}

fn push_bounded_js_string(
    out: &mut String,
    s: rquickjs::String<'_>,
    max_bytes: usize,
) -> rquickjs::Result<bool> {
    let cstr = s.to_cstring()?;
    let bytes = cstr.as_bytes();
    let left = max_bytes.saturating_sub(out.len());
    let truncated = bytes.len() > left;
    let slice = &bytes[..bytes.len().min(left)];
    match std::str::from_utf8(slice) {
        Ok(text) => out.push_str(text),
        Err(err) if err.error_len().is_none() => {
            if let Ok(valid) = std::str::from_utf8(&slice[..err.valid_up_to()]) {
                out.push_str(valid);
            }
        }
        Err(_) => {
            let lossy = String::from_utf8_lossy(slice);
            return Ok(push_bounded_str(out, &lossy, max_bytes) || truncated);
        }
    }
    Ok(truncated)
}

fn check_js_string_len(
    s: &rquickjs::String<'_>,
    max_bytes: usize,
    what: &str,
) -> Result<(), String> {
    let cstr = s
        .clone()
        .to_cstring()
        .map_err(|e| format!("{what}: could not read string: {e}"))?;
    if cstr.len() > max_bytes {
        return Err(format!(
            "{what} exceeds maximum size ({} bytes > {max_bytes})",
            cstr.len()
        ));
    }
    Ok(())
}

fn parse_bounded_js_json<T: serde::de::DeserializeOwned>(
    s: rquickjs::String<'_>,
    max_bytes: usize,
    what: &str,
) -> Result<T, String> {
    let cstr = s
        .to_cstring()
        .map_err(|e| format!("{what}: could not read string: {e}"))?;
    if cstr.len() > max_bytes {
        return Err(format!(
            "{what} exceeds maximum size ({} bytes > {max_bytes})",
            cstr.len()
        ));
    }
    let utf8 = cstr
        .validate()
        .map_err(|e| format!("{what}: invalid UTF-8: {e}"))?;
    serde_json::from_str(utf8.as_str()).map_err(|e| format!("{what}: invalid JSON: {e}"))
}

fn install_console<'js>(
    ctx: &Ctx<'js>,
    logs: Arc<Mutex<LogBuffer>>,
    cancel: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    deadline: Instant,
) -> rquickjs::Result<()> {
    let console = rquickjs::Object::new(ctx.clone())?;
    for (name, prefix) in [
        ("log", None),
        ("info", None),
        ("warn", Some("warn")),
        ("error", Some("error")),
    ] {
        let buf = logs.clone();
        let cancel_fn = cancel.clone();
        let timed_out_fn = timed_out.clone();
        let func = Func::from(
            move |ctx: Ctx<'js>, args: Rest<JsValue<'js>>| -> rquickjs::Result<()> {
                let budget = {
                    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(remaining) = guard.remaining_bytes() else {
                        guard.mark_truncated();
                        return Ok(());
                    };
                    remaining
                };
                let mut line = String::new();
                let mut truncated = false;
                if let Some(tag) = prefix {
                    truncated = push_bounded_str(&mut line, &format!("[{tag}] "), budget);
                }
                for (idx, v) in args.0.into_iter().enumerate() {
                    if truncated {
                        break;
                    }
                    check_active(&cancel_fn, &timed_out_fn, deadline)
                        .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                    if idx > 0 && push_bounded_str(&mut line, " ", budget) {
                        truncated = true;
                        break;
                    }
                    if append_js_arg(&ctx, v, &mut line, budget) {
                        truncated = true;
                    }
                    check_active(&cancel_fn, &timed_out_fn, deadline)
                        .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                }
                buf.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line, truncated);
                Ok(())
            },
        );
        console.set(name, func)?;
    }
    ctx.globals().set("console", console)?;
    Ok(())
}

fn append_js_arg<'js>(
    ctx: &Ctx<'js>,
    val: JsValue<'js>,
    out: &mut String,
    max_bytes: usize,
) -> bool {
    if let Some(s) = val.as_string() {
        return match push_bounded_js_string(out, s.clone(), max_bytes) {
            Ok(cut) => cut,
            Err(_) => push_bounded_str(out, "[string]", max_bytes),
        };
    }
    if val.is_undefined() {
        return push_bounded_str(out, "undefined", max_bytes);
    }
    if val.is_null() {
        return push_bounded_str(out, "null", max_bytes);
    }
    if let Ok(Some(json)) = ctx.json_stringify(val.clone()).catch(ctx)
        && let Ok(cut) = push_bounded_js_string(out, json, max_bytes)
    {
        return cut;
    }
    push_bounded_str(out, &format!("{val:?}"), max_bytes)
}

async fn acquire_slot(
    active: Arc<tokio::sync::Semaphore>,
    cancel: &Arc<AtomicBool>,
    timed_out: &AtomicBool,
    deadline: Instant,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    tokio::select! {
        permit = active.acquire_owned() => permit.map_err(|_| "script cancelled"),
        _ = tokio::time::sleep_until(tokio_deadline) => {
            timed_out.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
            Err("script timed out")
        }
        _ = wait_cancelled(cancel.clone()) => Err("script cancelled"),
    }
}

async fn await_blocking(
    task: tokio::task::JoinHandle<Result<Value, String>>,
    label: &str,
    cancel: &Arc<AtomicBool>,
    timed_out: &AtomicBool,
    deadline: Instant,
) -> Result<Value, String> {
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    tokio::select! {
        joined = task => match joined {
            Ok(inner) => inner,
            Err(err) => Err(format!("isocast.{label}: worker failed: {err}")),
        },
        _ = tokio::time::sleep_until(tokio_deadline) => {
            timed_out.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
            Err("script timed out".into())
        }
        _ = wait_cancelled(cancel.clone()) => Err("script cancelled".into()),
    }
}

fn install_host_bridges<'js, B: EngineBridge>(
    ctx: &Ctx<'js>,
    bridge: Arc<B>,
    cancel: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    deadline: Instant,
) -> rquickjs::Result<()> {
    let active = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CALLS));
    let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_CALLS));

    // `__isocast_call(method: string, params_json: string | null) -> Promise<string>`
    let bridge_call = bridge.clone();
    let cancel_call = cancel.clone();
    let timed_out_call = timed_out.clone();
    let active_call = active.clone();
    let pending_call = pending.clone();
    let call_fn = rquickjs::Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              method: String,
              params_json: Option<rquickjs::String<'js>>|
              -> rquickjs::Result<Promised<_>> {
            check_active(&cancel_call, &timed_out_call, deadline)
                .map_err(|msg| Exception::throw_message(&ctx, msg))?;
            let pending_permit = pending_call.clone().try_acquire_owned().map_err(|_| {
                Exception::throw_message(
                    &ctx,
                    &format!(
                        "too many pending isocast calls (at most {MAX_PENDING_CALLS}); await \
                         earlier calls first"
                    ),
                )
            })?;
            if let Some(raw) = &params_json {
                check_js_string_len(raw, MAX_JSON_BYTES, &format!("isocast.{method} params"))
                    .map_err(|msg| Exception::throw_message(&ctx, &msg))?;
            }
            let bridge = bridge_call.clone();
            let cancel = cancel_call.clone();
            let timed_out = timed_out_call.clone();
            let active = active_call.clone();
            Ok(Promised::from(async move {
                let active_permit = acquire_slot(active, &cancel, &timed_out, deadline)
                    .await
                    .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                check_active(&cancel, &timed_out, deadline)
                    .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                let params: Option<Value> = match params_json {
                    Some(raw) => Some(
                        parse_bounded_js_json(
                            raw,
                            MAX_JSON_BYTES,
                            &format!("isocast.{method} params"),
                        )
                        .map_err(|msg| Exception::throw_message(&ctx, &msg))?,
                    ),
                    None => None,
                };
                let method_for_task = method.clone();
                let cancel_task = cancel.clone();
                let timed_out_task = timed_out.clone();
                let rpc = tokio::task::spawn_blocking(move || {
                    let _pending = pending_permit;
                    let _active = active_permit;
                    check_active(&cancel_task, &timed_out_task, deadline)
                        .map_err(str::to_string)?;
                    bridge.call(&method_for_task, params, deadline)
                });
                let res = await_blocking(rpc, &method, &cancel, &timed_out, deadline).await;
                match res {
                    Ok(value) => serde_json::to_string(&value).map_err(|err| {
                        Exception::throw_message(
                            &ctx,
                            &format!("isocast.{method}: could not encode result: {err}"),
                        )
                    }),
                    Err(msg) => Err(Exception::throw_message(
                        &ctx,
                        &format!("isocast.{method}: {msg}"),
                    )),
                }
            }))
        },
    )?;

    // `__isocast_wait(spec_json: string) -> Promise<string>`
    let wait_fn = rquickjs::Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, spec_json: rquickjs::String<'js>| -> rquickjs::Result<Promised<_>> {
            check_active(&cancel, &timed_out, deadline)
                .map_err(|msg| Exception::throw_message(&ctx, msg))?;
            let pending_permit = pending.clone().try_acquire_owned().map_err(|_| {
                Exception::throw_message(
                    &ctx,
                    &format!(
                        "too many pending isocast calls (at most {MAX_PENDING_CALLS}); await \
                         earlier calls first"
                    ),
                )
            })?;
            check_js_string_len(&spec_json, MAX_WAIT_SPEC_BYTES, "isocast.wait spec")
                .map_err(|msg| Exception::throw_message(&ctx, &msg))?;
            let bridge = bridge.clone();
            let cancel = cancel.clone();
            let timed_out = timed_out.clone();
            let active = active.clone();
            Ok(Promised::from(async move {
                let active_permit = acquire_slot(active, &cancel, &timed_out, deadline)
                    .await
                    .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                check_active(&cancel, &timed_out, deadline)
                    .map_err(|msg| Exception::throw_message(&ctx, msg))?;
                let spec: WaitSpec =
                    parse_bounded_js_json(spec_json, MAX_WAIT_SPEC_BYTES, "isocast.wait spec")
                        .map_err(|msg| Exception::throw_message(&ctx, &msg))?;
                let cancel_task = cancel.clone();
                let timed_out_task = timed_out.clone();
                let task = tokio::task::spawn_blocking(move || {
                    let _pending = pending_permit;
                    let _active = active_permit;
                    check_active(&cancel_task, &timed_out_task, deadline)
                        .map_err(str::to_string)?;
                    bridge.wait(spec, cancel_task, deadline)
                });
                let res = await_blocking(task, "wait", &cancel, &timed_out, deadline).await;
                match res {
                    Ok(value) => serde_json::to_string(&value).map_err(|err| {
                        Exception::throw_message(
                            &ctx,
                            &format!("isocast.wait: could not encode result: {err}"),
                        )
                    }),
                    Err(msg) => Err(Exception::throw_message(&ctx, &msg)),
                }
            }))
        },
    )?;

    let globals = ctx.globals();
    globals.set("__isocast_call", call_fn)?;
    globals.set("__isocast_wait", wait_fn)?;
    // Silence unused warning if Async isn't directly referenced elsewhere.
    let _ = std::marker::PhantomData::<Async<()>>;
    Ok(())
}

fn install_isocast_object<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    let methods_json =
        serde_json::to_string(method_names()).expect("method names serialize cleanly");
    let bootstrap = format!(
        r#"(() => {{
  const __call = globalThis.__isocast_call;
  const __wait = globalThis.__isocast_wait;
  delete globalThis.__isocast_call;
  delete globalThis.__isocast_wait;

  const rethrowWithCaller = (e, callerStack) => {{
    const msg = e && typeof e === "object" && "message" in e ? String(e.message) : String(e);
    const err = new Error(msg);
    if (callerStack) {{
      const frames = String(callerStack)
        .split("\n")
        .filter((line) => line.includes("script.js"));
      if (frames.length > 0) {{
        err.stack = frames.join("\n");
      }}
    }}
    throw err;
  }};

  const target = {{}};
  for (const name of {methods_json}) {{
    target[name] = async function(params) {{
      const callerStack = new Error().stack;
      const payload = params === undefined || params === null ? null : JSON.stringify(params);
      try {{
        const raw = await __call(name, payload);
        return JSON.parse(raw);
      }} catch (e) {{
        rethrowWithCaller(e, callerStack);
      }}
    }};
  }}
  target.wait = async function(spec) {{
    const callerStack = new Error().stack;
    if (!spec || typeof spec !== "object") {{
      throw new Error("isocast.wait: pass an object such as {{ source: 'cam', state: 'running' }} or {{ event: 'stopped' }}");
    }}
    try {{
      const raw = await __wait(JSON.stringify(spec));
      return JSON.parse(raw);
    }} catch (e) {{
      rethrowWithCaller(e, callerStack);
    }}
  }};

  globalThis.isocast = new Proxy(target, {{
    get(obj, prop, receiver) {{
      if (typeof prop === "string" && !(prop in obj) && prop !== "then" && prop !== "toJSON") {{
        return async function() {{
          throw new Error("unknown isocast method: " + prop + " (use the `search` tool to find valid method names)");
        }};
      }}
      return Reflect.get(obj, prop, receiver);
    }}
  }});
}})();"#
    );
    ctx.eval::<(), _>(bootstrap.as_bytes())
}

fn format_ctx_err<'js>(ctx: &Ctx<'js>, err: rquickjs::Error) -> String {
    match err {
        rquickjs::Error::Exception => format_caught_error(CaughtError::from_error(ctx, err)),
        other => other.to_string(),
    }
}

fn format_caught_error(err: CaughtError<'_>) -> String {
    match err {
        CaughtError::Exception(exc) => format_exception(&exc),
        CaughtError::Value(val) => format!("thrown value: {val:?}"),
        CaughtError::Error(err) => err.to_string(),
    }
}

fn format_exception(exc: &Exception<'_>) -> String {
    let obj = exc.as_object();
    let name = obj
        .get::<_, Option<String>>("name")
        .ok()
        .flatten()
        .unwrap_or_else(|| "Error".into());
    let message = exc.message().unwrap_or_default();
    let line = obj.get::<_, Option<i32>>("lineNumber").ok().flatten();
    let stack = exc.stack().unwrap_or_default();

    let mut out = if message.is_empty() {
        name
    } else {
        format!("{name}: {message}")
    };
    if let Some(line) = line
        && !out.contains(&format!(":{line}"))
        && !stack.contains(&format!(":{line}"))
    {
        out.push_str(&format!(" (at script.js:{line})"));
    }
    let clean_stack = stack.trim();
    if !clean_stack.is_empty() {
        out.push('\n');
        out.push_str(clean_stack);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockBridge {
        calls: Mutex<Vec<(String, Option<Value>)>>,
        fail_method: Option<(String, String)>,
        delay: Duration,
        call_count: AtomicUsize,
    }

    impl MockBridge {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                fail_method: None,
                delay: Duration::ZERO,
                call_count: AtomicUsize::new(0),
            })
        }
    }

    impl EngineBridge for MockBridge {
        fn call(
            &self,
            method: &str,
            params: Option<Value>,
            _deadline: Instant,
        ) -> Result<Value, String> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), params.clone()));
            if let Some((bad, msg)) = &self.fail_method
                && bad == method
            {
                return Err(msg.clone());
            }
            Ok(serde_json::json!({ "ok": true, "method": method, "echo": params }))
        }

        fn wait(
            &self,
            spec: WaitSpec,
            _cancel: Arc<AtomicBool>,
            _deadline: Instant,
        ) -> Result<Value, String> {
            Ok(serde_json::json!({ "waited": true, "source": spec.source, "event": spec.event }))
        }
    }

    #[test]
    fn sandbox_denies_fs_network_process_env_and_supports_async_calls_and_logs() {
        let bridge = MockBridge::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let out = execute_script(
            r#"
console.log("checking globals", 42);
const globals = {
  fetch: typeof fetch,
  process: typeof process,
  require: typeof require,
  fs: typeof fs,
  os: typeof os,
  std: typeof std,
  Deno: typeof Deno,
  Bun: typeof Bun,
};
const st = await isocast.status();
const w = await isocast.wait({ source: "cam", state: "running" });
return { globals, st, w };
"#,
            Duration::from_secs(5),
            cancel,
            bridge.clone(),
        )
        .unwrap();

        for key in [
            "fetch", "process", "require", "fs", "os", "std", "Deno", "Bun",
        ] {
            assert_eq!(
                out.result["globals"][key], "undefined",
                "global {key} leaked"
            );
        }
        assert_eq!(out.result["st"]["method"], "status");
        assert_eq!(out.result["w"]["source"], "cam");
        assert_eq!(out.logs, vec!["checking globals 42"]);
    }

    #[test]
    fn failed_engine_call_throws_with_engine_message_and_line_number() {
        let bridge = Arc::new(MockBridge {
            calls: Mutex::new(Vec::new()),
            fail_method: Some((
                "apply_checked".into(),
                "scenes[0].items[0].source: unknown source `bad`; valid: cam, bg".into(),
            )),
            delay: Duration::ZERO,
            call_count: AtomicUsize::new(0),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let err = execute_script(
            "const a = 1;\nconst b = 2;\nawait isocast.apply_checked({ patch: {} });\nreturn 99;",
            Duration::from_secs(5),
            cancel,
            bridge,
        )
        .unwrap_err();
        assert!(
            err.message.contains("unknown source `bad`; valid: cam, bg"),
            "missing engine error: {}",
            err.message
        );
        assert!(
            err.message.contains("script.js:3") || err.message.contains(":3"),
            "missing line number: {}",
            err.message
        );
    }

    #[test]
    fn syntax_and_runtime_errors_report_line_numbers() {
        let bridge = MockBridge::new();
        let syntax_err = execute_script(
            "const ok = 1;\nconst bad = (;\n",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            syntax_err.message.contains(":2") || syntax_err.message.contains("line 2"),
            "syntax error missing line 2: {}",
            syntax_err.message
        );

        let runtime_err = execute_script(
            "const x = 1;\nconst y = 2;\nconst z = 3;\nthrow new Error('boom');",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge,
        )
        .unwrap_err();
        assert!(
            runtime_err.message.contains("boom"),
            "{}",
            runtime_err.message
        );
        assert!(
            runtime_err.message.contains("script.js:4"),
            "runtime error missing line 4: {}",
            runtime_err.message
        );
    }

    #[test]
    fn sandbox_enforces_timeout_memory_and_stack_limits() {
        let bridge = MockBridge::new();

        // 1. Infinite loop stopped cleanly by timeout.
        let t0 = Instant::now();
        let timeout_err = execute_script(
            "while (true) {}",
            Duration::from_millis(200),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            timeout_err.timed_out,
            "expected timeout: {}",
            timeout_err.message
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "took {:?}",
            t0.elapsed()
        );

        // 2. Memory bomb stopped cleanly by MEMORY_LIMIT.
        let mem_err = execute_script(
            "const arr = []; while (true) { arr.push('x'.repeat(1024 * 1024)); }",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            !mem_err.timed_out,
            "should hit memory limit before timeout: {}",
            mem_err.message
        );
        assert!(
            mem_err.message.to_lowercase().contains("memory")
                || mem_err.message.to_lowercase().contains("out of memory"),
            "expected out of memory error: {}",
            mem_err.message
        );

        // 3. Infinite recursion stopped cleanly by STACK_LIMIT.
        let stack_err = execute_script(
            "function f(n) { return f(n + 1); } f(0);",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge,
        )
        .unwrap_err();
        assert!(
            stack_err.message.to_lowercase().contains("stack"),
            "expected stack overflow error: {}",
            stack_err.message
        );
    }

    #[test]
    fn timeout_prevents_subsequent_engine_calls() {
        let bridge = Arc::new(MockBridge {
            calls: Mutex::new(Vec::new()),
            fail_method: None,
            delay: Duration::from_millis(120),
            call_count: AtomicUsize::new(0),
        });
        let err = execute_script(
            r#"
await isocast.status();
await isocast.status();
await isocast.status();
await isocast.status();
await isocast.status();
"#,
            Duration::from_millis(180),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(err.timed_out, "expected timeout: {}", err.message);
        let total = bridge.call_count.load(Ordering::SeqCst);
        assert!(
            total <= 2,
            "timed-out script must not keep dispatching calls (ran {total} of 5)"
        );
    }

    #[test]
    fn console_bounds_memory_truncates_utf8_and_catches_stringify_errors() {
        let bridge = MockBridge::new();
        let circular = execute_script(
            "const c = {}; c.self = c; console.log(c); console.log('after'); return 1;",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap();
        assert_eq!(circular.result, 1);
        assert_eq!(circular.logs.len(), 2, "{:?}", circular.logs);
        assert_eq!(circular.logs[1], "after");

        let huge = execute_script(
            "console.log(...Array(500).fill('x'.repeat(10 << 20))); console.log('ignored'); return 2;",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap();
        assert_eq!(huge.result, 2);
        assert_eq!(huge.logs.len(), 2);
        assert_eq!(huge.logs[0].len(), MAX_LOG_BYTES);
        assert_eq!(huge.logs[1], LOG_TRUNCATED_MARKER);

        // Odd remaining budget (MAX_LOG_BYTES - 1) splits a 2-byte 'é' cleanly.
        let utf8 = execute_script(
            "console.log('a'); console.log('é'.repeat(40000));",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge,
        )
        .unwrap();
        assert_eq!(utf8.logs.len(), 3);
        assert_eq!(utf8.logs[0], "a");
        assert_eq!(utf8.logs[1].len(), MAX_LOG_BYTES - 2);
        assert!(utf8.logs[1].chars().all(|c| c == 'é'));
        assert_eq!(utf8.logs[2], LOG_TRUNCATED_MARKER);
    }

    #[test]
    fn host_bridge_caps_payload_sizes_concurrency_and_queue() {
        struct CountingBridge {
            in_flight: AtomicUsize,
            peak: AtomicUsize,
            calls: AtomicUsize,
        }
        impl EngineBridge for CountingBridge {
            fn call(&self, _: &str, _: Option<Value>, _: Instant) -> Result<Value, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(serde_json::json!({ "ok": true }))
            }
            fn wait(&self, _: WaitSpec, _: Arc<AtomicBool>, _: Instant) -> Result<Value, String> {
                Ok(Value::Null)
            }
        }

        let bridge = Arc::new(CountingBridge {
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        });
        let spec_err = execute_script(
            "await isocast.wait({ source: 'x'.repeat(65 * 1024) });",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            spec_err.message.contains("exceeds maximum size"),
            "{}",
            spec_err.message
        );

        let ret_err = execute_script(
            "return 'x'.repeat(16 * 1024 * 1024);",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            ret_err.message.contains("exceeds maximum size")
                || ret_err.message.to_lowercase().contains("memory"),
            "{}",
            ret_err.message
        );

        let params_err = execute_script(
            "await isocast.status({ x: 'x'.repeat(16 * 1024 * 1024) });",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap_err();
        assert!(
            params_err.message.contains("exceeds maximum size")
                || params_err.message.to_lowercase().contains("memory"),
            "{}",
            params_err.message
        );
        assert_eq!(bridge.calls.load(Ordering::SeqCst), 0);

        let ok = execute_script(
            "const r = await Promise.all(Array.from({ length: 12 }, () => isocast.status())); return r.length;",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge.clone(),
        )
        .unwrap();
        assert_eq!(ok.result, 12);
        let peak = bridge.peak.load(Ordering::SeqCst);
        assert!(peak <= MAX_CONCURRENT_CALLS, "peak concurrency {peak}");

        let queue_err = execute_script(
            "await Promise.all(Array.from({ length: 40 }, () => isocast.status()));",
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
            bridge,
        )
        .unwrap_err();
        assert!(
            queue_err.message.contains("too many pending isocast calls"),
            "{}",
            queue_err.message
        );
    }

    #[test]
    fn event_matches_requires_requested_event_type() {
        let hb = serde_json::json!({ "type": "remote_heartbeat" });
        assert!(!event_matches(&hb, "stopped", None));
        let stopped = serde_json::json!({ "type": "stopped" });
        assert!(event_matches(&stopped, "stopped", None));
        let scene = serde_json::json!({ "type": "scene_changed", "scene": "live" });
        let want_live = serde_json::json!({ "scene": "live" });
        let want_brb = serde_json::json!({ "scene": "brb" });
        assert!(event_matches(
            &scene,
            "scene_changed",
            want_live.as_object()
        ));
        assert!(!event_matches(
            &scene,
            "scene_changed",
            want_brb.as_object()
        ));
    }
}
