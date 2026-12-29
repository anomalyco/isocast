//! First launch and Tools › Auto-Configuration Wizard (#46): `obs_discover`
//! (OBS's collections and profiles on this Mac), `speed_test` (the upload
//! to a streaming service) and `optimize` (the live setup for recording,
//! streaming or both, checked by `tune`). The rules live in
//! `isocast_protocol::optimize`.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use isocast_engine::stream::speed;
use isocast_protocol::Setup;
use isocast_protocol::api::{ApplyParams, RpcError, TuneParams};
use isocast_protocol::change::{Change, diff, merge_patch};
use isocast_protocol::obs::{self, Discovery};
use isocast_protocol::optimize::{
    self, ObsDiscoverParams, OptimizeParams, Optimized, SPEED_TEST_CAP_KBPS, SpeedTest,
    SpeedTestParams, StreamChoice,
};
use isocast_protocol::stream::{
    MAIN_DESTINATION, STREAM_SERVICES, ServerUrl, StreamService, StreamSettings, canvas_key_account,
};

use crate::{Daemon, KEY_ENV, PluginCaller, key_service, stream_key};

fn failed(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::FAILED,
        message: message.into(),
    }
}

fn wrong_state(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::WRONG_STATE,
        message: message.into(),
    }
}

fn not_permitted(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::NOT_PERMITTED,
        message: message.into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallerKind {
    Local,
    Remote,
    Plugin,
    Mcp,
}

impl CallerKind {
    fn current() -> Self {
        if PluginCaller::current().is_some() {
            Self::Plugin
        } else if !crate::callers::current().is_local() {
            Self::Remote
        } else if crate::callers::is_mcp() {
            Self::Mcp
        } else {
            Self::Local
        }
    }
}

/// Services that have no test mode: a test publish would go out live.
/// (`Custom` is handled separately because local callers may opt in with
/// `allow_live`.)
fn no_test_mode(service: StreamService) -> Option<&'static str> {
    match service {
        StreamService::Youtube => Some("YouTube"),
        StreamService::Facebook => Some("Facebook"),
        StreamService::Kick => Some("Kick"),
        StreamService::Twitch | StreamService::Custom => None,
    }
}

fn missing_stream_key_reason(service: StreamService, canvas_flag: &str, dest_flag: &str) -> String {
    format!(
        "{} has no stream key, so the upload couldn't be tested; set it \
         (Settings › Stream, or `isocast stream key set{canvas_flag}{dest_flag}`) and test again",
        service.id()
    )
}

fn unmeasured(service: StreamService, url: &ServerUrl, fps: u32, reason: String) -> SpeedTest {
    SpeedTest {
        service,
        server: Some(url.to_string()),
        measured: false,
        upload_kbps: None,
        method: None,
        capped: false,
        seconds: 0.0,
        bytes: 0,
        recommended_kbps: optimize::stream_bitrate(service, None, fps),
        reason: Some(reason),
    }
}

/// Official Twitch RTMPS ingest hosts allowed when overriding `server` with a
/// stored Twitch key (matches `ingest.twitch.tv/ingests` `url_template_secure`).
/// Excludes arbitrary `*.global-contribute.live-video.net` subdomains because
/// Kick and third-party AWS IVS channels use them.
fn is_official_twitch_ingest(url: &ServerUrl) -> bool {
    if !url.secure || url.port != 443 || url.app != "app" {
        return false;
    }
    let host = url.host.strip_suffix('.').unwrap_or(&url.host);
    if host.is_empty()
        || host.starts_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return false;
    }
    host == "ingest.global-contribute.live-video.net"
        || host.ends_with(".contribute.live-video.net")
        || host.ends_with(".twitch.tv")
}

fn is_loopback_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Avoid echoing a pasted stream key when `ServerUrl::parse` rejects `raw`.
fn redact_server_parse_error(err: &str, raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return err.to_string();
    }
    let Some((_, rest)) = raw.split_once("://") else {
        return "stream.server: give an rtmp:// or rtmps:// address, like rtmp://host/app".into();
    };
    let mut out = err.to_string();
    if let Some((_, path)) = rest.split_once('/') {
        let path = path.trim_matches('/');
        if let Some((_, tail)) = path.split_once('/')
            && !tail.is_empty()
        {
            out = out.replace(&format!("/{tail}"), "/<redacted>");
        }
        if let Some((_, query)) = path.split_once('?')
            && !query.is_empty()
        {
            out = out.replace(&format!("?{query}"), "?<redacted>");
        }
    }
    out
}

/// Append Twitch's `bandwidthtest=true` query parameter without adding a
/// second `?` or leaving an existing `bandwidthtest=false` in place.
fn with_bandwidth_test(key: &str) -> String {
    let Some((base, query)) = key.split_once('?') else {
        return format!("{key}?bandwidthtest=true");
    };
    let mut parts: Vec<&str> = query
        .split('&')
        .filter(|part| {
            !part.is_empty()
                && !part
                    .split_once('=')
                    .map_or(*part, |(name, _)| name)
                    .eq_ignore_ascii_case("bandwidthtest")
        })
        .collect();
    parts.push("bandwidthtest=true");
    format!("{base}?{}", parts.join("&"))
}

/// Redact the published key, the stored key, and any bare prefix before `?`.
fn redact_stream_key(text: &str, full_key: &str, raw_key: &str) -> String {
    let mut out = isocast_engine::stream::redact(text, full_key);
    out = isocast_engine::stream::redact(&out, raw_key);
    if let Some((prefix, _)) = raw_key.split_once('?') {
        out = isocast_engine::stream::redact(&out, prefix);
    }
    out
}

#[derive(Debug)]
enum SpeedTestPlan {
    Fallback(SpeedTest),
    Run {
        service: StreamService,
        url: ServerUrl,
        fps: u32,
        seconds: u32,
        destination_id: String,
        account: String,
    },
}

/// Resolve and authorize a `speed_test` target before reading any stored key
/// or opening a socket.
fn plan_speed_test(
    setup: Option<&Setup>,
    live: Option<&StreamSettings>,
    params: &SpeedTestParams,
    caller: CallerKind,
    has_env_key: bool,
    machine: &str,
) -> Result<SpeedTestPlan, RpcError> {
    let canvas = params.canvas;
    if !canvas.is_main() {
        match setup {
            Some(setup) if !setup.has_canvas(canvas) => {
                return Err(failed(setup.unknown_canvas("canvas", canvas)));
            }
            None => {
                return Err(failed(format!(
                    "canvas: there is no live setup, so canvas {canvas} does not exist; \
                     canvases: main"
                )));
            }
            Some(_) => {}
        }
    }
    // The bitrate is for the chosen canvas's rate, as optimize picks it.
    let fps = setup
        .and_then(|s| s.canvas_of(canvas))
        .map_or(60, |c| c.fps);
    let configured_dest = if let Some(id) = &params.destination {
        let Some(settings) = live else {
            return Err(failed(format!(
                "destination: the live setup has no {}stream destinations",
                if canvas.is_main() {
                    String::new()
                } else {
                    format!("{canvas} ")
                }
            )));
        };
        let Some(dest) = settings
            .resolve_canvas(canvas)
            .into_iter()
            .find(|d| d.id == *id)
        else {
            return Err(failed(format!(
                "destination: no destination {id:?}; destinations: {}",
                settings.destination_ids().join(", ")
            )));
        };
        Some(dest)
    } else {
        live.and_then(|settings| settings.resolve_canvas(canvas).into_iter().next())
    };
    let service = match (params.service, &configured_dest) {
        (Some(service), _) => service,
        (None, Some(dest)) => dest.settings.service,
        (None, None) => {
            let ids: Vec<&str> = STREAM_SERVICES.iter().map(|s| s.id()).collect();
            let section = if canvas.is_main() {
                "[stream] section".to_string()
            } else if canvas.is_vertical() {
                "[vertical.stream] section".to_string()
            } else {
                format!("stream section for canvas {canvas}")
            };
            return Err(failed(format!(
                "service: which service? Give one ({}), or add a {section} to the live setup",
                ids.join(", ")
            )));
        }
    };
    if params.allow_live {
        match caller {
            CallerKind::Local => {}
            CallerKind::Remote => {
                return Err(not_permitted(format!(
                    "allow_live: an upload test from another computer cannot publish to a custom \
                     server (it has no test mode and may go live); run it on {machine}"
                )));
            }
            CallerKind::Plugin => {
                return Err(not_permitted(
                    "allow_live: a plugin cannot publish an upload test to a custom server (it \
                     has no test mode and may go live)",
                ));
            }
            CallerKind::Mcp => {
                return Err(not_permitted(format!(
                    "allow_live: an upload test from an MCP client cannot publish to a custom \
                     server (it has no test mode and may go live); run it in Isocast or with \
                     `isocast` on {machine}"
                )));
            }
        }
    }
    let matching_dest = configured_dest
        .as_ref()
        .filter(|d| d.settings.service == service);
    // A network caller's or plugin's test goes only to a configured stream
    // destination (decision 25): it publishes with the stored key, so a
    // chosen server or service could receive it. Checked here, so `optimize`
    // and anything else that tests the upload are held to it too.
    if caller != CallerKind::Local {
        let server_ok = params.server.as_ref().is_none_or(|given| {
            matching_dest.is_some_and(|d| d.settings.server.as_ref() == Some(given))
        });
        if matching_dest.is_none() || !server_ok {
            return Err(not_permitted(match caller {
                CallerKind::Remote => format!(
                    "an upload test from another computer goes only to the live setup's \
                     configured stream destination (it publishes with the stored stream key); \
                     leave out service and server, or test another server on {machine}"
                ),
                CallerKind::Plugin => "an upload test from a plugin goes only to the live \
                     setup's configured stream destination (it publishes with the stored stream \
                     key); leave out service and server"
                    .into(),
                CallerKind::Mcp => format!(
                    "an upload test from an MCP client goes only to the live setup's configured \
                     stream destination (it publishes with the stored stream key); leave out \
                     service and server, or test another server on {machine}"
                ),
                CallerKind::Local => String::new(),
            }));
        }
    }
    if let (Some(_), Some(dest)) = (&params.destination, &configured_dest) {
        if service != dest.settings.service {
            return Err(failed(format!(
                "service: destination {:?} uses {}, not {}; leave out service or choose another \
                 destination",
                dest.id,
                dest.settings.service.id(),
                service.id()
            )));
        }
        if service == StreamService::Custom
            && let Some(given) = &params.server
            && dest.settings.server.as_ref() != Some(given)
        {
            return Err(failed(format!(
                "server: destination {:?} is a custom destination with its own server and key; \
                 leave out server to test it, or leave out destination to test another server",
                dest.id
            )));
        }
    }
    let seconds = params.seconds.unwrap_or(8);
    if !(3..=20).contains(&seconds) {
        return Err(failed("seconds: from 3 to 20"));
    }
    let server = params
        .server
        .clone()
        .or_else(|| matching_dest.and_then(|d| d.settings.server.clone()));
    let settings: StreamSettings = serde_json::from_value(serde_json::json!({
        "service": service.id(),
        "server": server,
    }))
    .map_err(|err| failed(format!("server: {err}")))?;
    let url = settings.server().map_err(|err| {
        failed(match server.as_deref() {
            Some(raw) => redact_server_parse_error(&err, raw),
            None => err,
        })
    })?;
    if let Some(pasted) = settings.pasted_key() {
        let app = url.app.strip_suffix(&format!("/{pasted}")).unwrap_or("app");
        let alone = ServerUrl {
            app: app.to_string(),
            ..url.clone()
        };
        return Err(failed(format!(
            "server: this looks like it has the stream key after /{app}/; give the server alone \
             ({alone}) and keep the key in the {} with `isocast stream key set`",
            isocast_protocol::platform_text::CREDENTIAL_STORE
        )));
    }
    if service.requires_tls() && !url.secure {
        return Err(failed(format!(
            "server: {} only accepts RTMPS; use an rtmps:// address",
            service.id()
        )));
    }
    if url.app.is_empty() {
        return Err(failed(
            "server: give the application after the host, like rtmp://host/app (the stream key \
             is set separately with `isocast stream key set`)",
        ));
    }
    // Fallbacks: services that have no test mode, and custom servers without
    // explicit local opt-in, never read a key or open a connection.
    if let Some(name) = no_test_mode(service) {
        let safe =
            optimize::mbps(optimize::UNMEASURED_KBPS.min(optimize::service_ceiling(service, fps)));
        return Ok(SpeedTestPlan::Fallback(unmeasured(
            service,
            &url,
            fps,
            format!(
                "{name} has no test mode, so a test would go out live; the stream uses a safe \
                 {safe} instead (raise it in Settings › Stream if your connection allows)"
            ),
        )));
    }
    if service == StreamService::Custom && !params.allow_live {
        let safe =
            optimize::mbps(optimize::UNMEASURED_KBPS.min(optimize::service_ceiling(service, fps)));
        let hint = if caller == CallerKind::Local {
            "pass allow_live (`isocast stream speed-test --allow-live`) to test it anyway".into()
        } else {
            format!("run it on {machine} with allow_live (`--allow-live`) to test it anyway")
        };
        return Ok(SpeedTestPlan::Fallback(unmeasured(
            service,
            &url,
            fps,
            format!(
                "a custom server has no test mode, so a test publishes filler video that may go \
                 out live (for example on X or a relay); {hint}, or use the safe {safe} default"
            ),
        )));
    }
    // Never send a stored preset key (or ISOCAST_STREAM_KEY) to an arbitrary
    // unconfigured server.
    let is_configured_server = matching_dest
        .and_then(|d| d.settings.server().ok())
        .as_ref()
        == Some(&url);
    if !is_configured_server {
        if service == StreamService::Twitch {
            if !is_official_twitch_ingest(&url) && !(has_env_key && is_loopback_host(&url.host)) {
                return Err(not_permitted(
                    "server: refusing to send a stored twitch stream key to an unconfigured \
                     server outside official rtmps:// Twitch ingests \
                     (ingest.global-contribute.live-video.net, *.contribute.live-video.net, or \
                     *.twitch.tv on port 443); leave out server, use an official rtmps:// Twitch \
                     ingest, or save the server in the live setup first",
                ));
            }
        } else if has_env_key && !is_loopback_host(&url.host) {
            return Err(not_permitted(format!(
                "server: refusing to test an unconfigured server while {KEY_ENV} is set (every \
                 destination uses that key); leave out server, or save the destination in the \
                 live setup first"
            )));
        }
    }
    // Reuse the configured destination's account only when testing its own
    // configured server; overridden preset servers are host-scoped by
    // `canvas_key_account` (official RTMPS ingests still map to the bare
    // preset account).
    let (destination_id, account) = match matching_dest {
        Some(dest) if is_configured_server => (dest.id.clone(), dest.key_account.clone()),
        Some(dest) if service != StreamService::Custom => (
            dest.id.clone(),
            canvas_key_account(canvas, &dest.id, service, settings.server.as_deref()),
        ),
        _ => (
            MAIN_DESTINATION.to_string(),
            canvas_key_account(
                canvas,
                MAIN_DESTINATION,
                service,
                settings.server.as_deref(),
            ),
        ),
    };
    Ok(SpeedTestPlan::Run {
        service,
        url,
        fps,
        seconds,
        destination_id,
        account,
    })
}

/// Remote callers and plugins may only optimize against the live setup's
/// configured stream destination (decision 25).
fn check_optimize_caller(
    caller: CallerKind,
    live: Option<&StreamSettings>,
    service: Option<StreamService>,
    server: Option<&str>,
    machine: &str,
) -> Result<(), RpcError> {
    if caller == CallerKind::Local {
        return Ok(());
    }
    let service_changed = service.is_some_and(|s| live.map(|l| l.service) != Some(s));
    let server_changed = server.is_some_and(|s| live.and_then(|l| l.server.as_deref()) != Some(s));
    if !service_changed && !server_changed {
        return Ok(());
    }
    Err(not_permitted(match caller {
        CallerKind::Remote => format!(
            "server: optimize from another computer uses the live setup's configured stream \
             destination; leave out service and server, or choose another on {machine}"
        ),
        CallerKind::Plugin => "server: optimize from a plugin uses the live setup's configured \
             stream destination; leave out service and server"
            .into(),
        CallerKind::Mcp => format!(
            "server: optimize from an MCP client uses the live setup's configured stream \
             destination; leave out service and server, or choose another on {machine}"
        ),
        CallerKind::Local => String::new(),
    }))
}

impl Daemon {
    pub(crate) fn obs_discover(
        &self,
        params: Option<ObsDiscoverParams>,
    ) -> Result<Discovery, RpcError> {
        let folder = match params.and_then(|p| p.folder) {
            Some(folder) if !folder.trim().is_empty() => PathBuf::from(folder),
            _ => {
                // The home folder as this OS has it (USERPROFILE or the
                // profile known folder on Windows, where HOME is unset).
                let home = Some(isocast_protocol::api::home_folder())
                    .filter(|home| !home.as_os_str().is_empty());
                match (std::env::var_os(obs::FOLDER_ENV), home) {
                    (Some(folder), _) if !folder.is_empty() => PathBuf::from(folder),
                    (_, Some(home)) => obs::obs_folder(&home),
                    _ => {
                        return Err(failed(
                            "folder: isocastd can't find this user's home folder, so give \
                             OBS's settings folder",
                        ));
                    }
                }
            }
        };
        Ok(obs::discover(&folder))
    }

    pub(crate) fn speed_test(&self, params: SpeedTestParams) -> Result<SpeedTest, RpcError> {
        // Held from choosing the destination until its key is in hand,
        // migration included: destination changes (and their key clearing)
        // and key provisioning take this lock too, so the key is the one
        // for the destination checked, never one set after a network
        // caller's server became current (decision 26). Released before
        // the upload.
        let state = self.state.lock();
        if state.streaming() || state.streams_starting > 0 {
            return Err(wrong_state(
                "not while streaming: the test would compete with the stream for the upload",
            ));
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(wrong_state(
                "the daemon is shutting down; test again once it has restarted",
            ));
        }
        let env_key = std::env::var(KEY_ENV)
            .ok()
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty());
        let canvas = params.canvas;
        let live = crate::streams::canvas_stream_settings(&state, canvas);
        let plan = plan_speed_test(
            state.setup.as_ref(),
            live.as_ref(),
            &params,
            CallerKind::current(),
            env_key.is_some(),
            crate::callers::machine_name(),
        )?;
        let (service, url, fps, seconds, destination_id, account) = match plan {
            SpeedTestPlan::Fallback(mut result) => {
                if let (Some(secret), Some(server)) = (&env_key, &mut result.server) {
                    *server = redact_stream_key(server, secret, secret);
                }
                return Ok(result);
            }
            SpeedTestPlan::Run {
                service,
                url,
                fps,
                seconds,
                destination_id,
                account,
            } => (service, url, fps, seconds, destination_id, account),
        };
        let key = match env_key {
            Some(key) => Some(key),
            None => stream_key(&state, &account).map_err(crate::failed)?,
        };
        drop(state);
        let Some(bare) = key else {
            let canvas_flag = if canvas.is_main() {
                String::new()
            } else {
                format!(" --canvas {canvas}")
            };
            let dest_flag = if destination_id == MAIN_DESTINATION {
                String::new()
            } else {
                format!(" --destination {destination_id}")
            };
            return Ok(unmeasured(
                service,
                &url,
                fps,
                missing_stream_key_reason(service, &canvas_flag, &dest_flag),
            ));
        };
        // Errors never show the key, whichever form the server echoes.
        isocast_diagnostics::redact::remember_secret(key_service(), &account, &bare);
        if let Some((prefix, _)) = bare.split_once('?') {
            isocast_diagnostics::redact::remember_secret(key_service(), &account, prefix);
        }
        // Twitch takes it without going live.
        let key = if service == StreamService::Twitch {
            with_bandwidth_test(&bare)
        } else {
            bare.clone()
        };
        let shown_url = redact_stream_key(&url.to_string(), &key, &bare);
        let measured = speed::upload_test(
            &url,
            &key,
            f64::from(seconds),
            SPEED_TEST_CAP_KBPS,
            &self.shutting_down,
        )
        .map_err(|err| {
            failed(format!(
                "the upload test to {shown_url} failed: {}",
                redact_stream_key(&format!("{err:#}"), &key, &bare)
            ))
        })?;
        Ok(SpeedTest {
            service,
            server: Some(shown_url),
            measured: true,
            upload_kbps: Some(measured.kbps),
            method: Some(measured.method.to_string()),
            capped: measured.capped,
            seconds: measured.seconds,
            bytes: measured.bytes,
            recommended_kbps: optimize::stream_bitrate(service, Some(measured.kbps), fps),
            reason: None,
        })
    }

    pub(crate) fn optimize(&self, params: OptimizeParams) -> Result<Optimized, RpcError> {
        let state = self.state.read();
        if state.session.is_some() || state.streaming() || state.streams_starting > 0 {
            return Err(wrong_state(
                "not while recording or streaming: the benchmark would compete for the \
                 encoders; stop first",
            ));
        }
        let Some(live) = state.setup.clone() else {
            return Err(state.no_setup("no setup to optimize; make one first"));
        };
        // `apply` refuses the result if the setup changed meanwhile (the
        // benchmark takes a minute).
        let revision = state.revision;
        drop(state);
        // From another computer or a plugin it can't pick another service or
        // server (decision 25): the stream would publish the stored key there.
        check_optimize_caller(
            CallerKind::current(),
            live.stream.as_ref(),
            params.service,
            params.server.as_deref(),
            crate::callers::machine_name(),
        )?;
        let mut notes = Vec::new();
        let mut speed = None;
        let choice = if params.goal.streams() {
            let service = match (params.service, &live.stream) {
                (Some(service), _) => service,
                (None, Some(stream)) => stream.service,
                (None, None) => {
                    let ids: Vec<&str> = STREAM_SERVICES.iter().map(|s| s.id()).collect();
                    return Err(failed(format!(
                        "service: streaming needs a service ({})",
                        ids.join(", ")
                    )));
                }
            };
            let server = params.server.clone().or_else(|| {
                live.stream
                    .as_ref()
                    .filter(|s| s.service == service)
                    .and_then(|s| s.server.clone())
            });
            let upload_kbps = match params.upload_kbps {
                Some(kbps) => Some(kbps),
                // A custom server (maybe a relay to a live service) is
                // only tested when asked (`speed_test`).
                None if service == StreamService::Custom => {
                    notes.push(
                        "a custom server's upload is only tested when asked (`isocast stream \
                         speed-test --allow-live`, which publishes filler video to it for a few \
                         seconds); give --upload-kbps or test first"
                            .into(),
                    );
                    None
                }
                None => {
                    let test = self.speed_test(SpeedTestParams {
                        service: Some(service),
                        server: server.clone(),
                        ..Default::default()
                    })?;
                    if let Some(reason) = &test.reason {
                        notes.push(reason.clone());
                    }
                    let kbps = test.upload_kbps;
                    speed = Some(test);
                    kbps
                }
            };
            Some(StreamChoice {
                service,
                server,
                upload_kbps,
            })
        } else {
            None
        };
        let (prepared, prepare_notes) = optimize::prepare(&live, params.goal, choice.as_ref());
        notes.extend(prepare_notes);
        let problems = prepared.validate();
        if !problems.is_empty() {
            let lines: Vec<String> = problems
                .iter()
                .map(|i| format!("{}: {}", i.path, i.message))
                .collect();
            return Err(failed(format!(
                "the optimized setup has problems, so nothing changed: {}",
                lines.join("; ")
            )));
        }
        let tuning = self.tune(TuneParams {
            setup: Some(prepared.clone()),
            folder: params.folder.clone(),
        })?;
        // A benchmark that couldn't run measured nothing: say why, rather
        // than report "nothing to change" as if the setup had been judged.
        if tuning.candidates.iter().all(|c| c.capacity.is_none()) && tuning.variants.is_empty() {
            let reason = tuning
                .candidates
                .first()
                .and_then(|c| c.reason.as_deref())
                .unwrap_or("unknown error");
            return Err(failed(format!(
                "the benchmark could not run, so nothing was optimized: {reason}"
            )));
        }
        // A source that couldn't be opened is a warning of its own, first:
        // the rest was still optimized.
        for (at, skip) in tuning.skipped.iter().enumerate() {
            notes.insert(
                at,
                format!(
                    "Source {:?} couldn't be opened, so its ISO file was left out of the \
                     benchmark and the rest was optimized without it: {}",
                    skip.source, skip.reason
                ),
            );
        }
        let to_json =
            |setup: &Setup| isocast_protocol::to_json(setup).map_err(|e| failed(e.to_string()));
        let mut result = prepared;
        if let Some(change) = &tuning.change {
            let merged = merge_patch(&to_json(&result)?, change);
            result = Setup::from_value(merged)
                .map_err(|err| failed(format!("tune's change didn't fit the setup: {err}")))?;
        }
        // The setup benchmark doesn't include a live stream. A qualified
        // local machine profile also judges the combined workload, using
        // the exact same suggestions/admission model as `capacity`.
        // Respect the selected exact pass, including a different codec or
        // smaller variant that tune benchmarked successfully.
        let tuned_fits = tuning.candidates.iter().any(|candidate| {
            candidate.feasible && tuning.recommended.as_ref() == Some(&candidate.encoder)
        }) || tuning
            .variants
            .iter()
            .any(|variant| variant.feasible && tuning.change.as_ref() == Some(&variant.change));
        if let Ok(estimate) = self.estimate_capacity(isocast_protocol::api::CapacityParams {
            setup: Some(result.clone()),
            stream: Some(params.goal.streams()),
            add_iso: None,
        }) && (estimate.basis.starts_with("measured: local")
            || estimate.basis.starts_with("mixed: measured local")
            || !estimate.resources.is_empty())
        {
            notes.push(format!("Machine profile: {}", estimate.summary));
            if estimate.basis.starts_with("mixed:") {
                notes.push("The mixed estimate measures HEVC costs locally; H.264 recording and live costs remain per-chip table assumptions".into());
            }
            if (params.goal.streams() || !tuned_fits)
                && let Some(suggestion) = estimate.suggestions.iter().find(|s| {
                    s.capacity == isocast_protocol::api::Capacity::Fits && s.change.is_some()
                })
            {
                result = Setup::from_value(merge_patch(
                    &to_json(&result)?,
                    suggestion.change.as_ref().unwrap(),
                ))
                .map_err(|err| {
                    failed(format!(
                        "machine profile's change didn't fit the setup: {err}"
                    ))
                })?;
                notes.push(format!(
                    "Machine profile recommends: {}",
                    suggestion.description
                ));
            } else if !params.goal.streams() && tuned_fits && !estimate.suggestions.is_empty() {
                notes.push("Tune measured these files with headroom; keeping its result rather than applying the conservative machine-profile suggestion".into());
            }
        }
        // ISO frame thinning is the user's choice: Optimize keeps the live
        // setting, never counts it toward a fit, and only mentions it.
        result.governor = live.governor.clone();
        if result.recording.iso.enabled && !result.recording.iso.sources.is_empty() {
            notes.push(if result.governor.allow_iso_thinning {
                "ISO frame thinning is allowed in this setup by your choice, so automatic \
                 quality may skip ISO pictures under pressure (lost for good); Optimize left \
                 it as it is and didn't count it toward the fit"
                    .into()
            } else {
                format!(
                    "Automatic quality keeps ISO files at full frame rate. {}; Optimize never \
                     turns it on",
                    isocast_engine::estimate::ISO_THINNING_NOTE
                )
            });
        }
        if params.goal.streams() {
            notes.push(
                "the stream's H.264 encoder isn't part of the benchmark; watch for dropped \
                 frames in the status bar on the first stream"
                    .into(),
            );
        }
        let differences = diff(&to_json(&live)?, &to_json(&result)?);
        let summary = optimize::summary(&result, params.goal);
        let applied = if params.apply && !differences.is_empty() {
            Some(self.apply(ApplyParams {
                message: None,
                by: None,
                revision,
                change: Change::Setup(Box::new(result.clone())),
                live: false,
            })?)
        } else {
            None
        };
        Ok(Optimized {
            goal: params.goal,
            summary,
            setup: result,
            differences,
            tuning,
            speed,
            notes,
            applied,
        })
    }
}

#[cfg(test)]
mod tests {
    use isocast_protocol::CanvasId;

    use super::*;

    fn sample_setup() -> Setup {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "name": "test",
            "canvas": { "width": 1920, "height": 1080, "fps": 60 },
            "recording": {
                "folder": "/tmp",
                "program": { "enabled": false, "encoder": { "codec": "h264" } }
            },
            "sources": [],
            "scenes": [{ "id": "main", "items": [] }],
            "stream": {
                "service": "custom",
                "server": "rtmps://x.example.invalid/app",
                "destinations": [
                    { "id": "twitch", "service": "twitch" }
                ]
            },
            "canvases": [{
                "id": "square",
                "width": 1080,
                "height": 1080,
                "fps": 30,
                "stream": { "service": "twitch" }
            }]
        }))
        .unwrap()
    }

    fn plan(
        setup: &Setup,
        params: SpeedTestParams,
        caller: CallerKind,
        has_env_key: bool,
    ) -> Result<SpeedTestPlan, RpcError> {
        plan_speed_test(
            Some(setup),
            setup.stream_of(params.canvas),
            &params,
            caller,
            has_env_key,
            "host",
        )
    }

    #[test]
    fn missing_key_speed_test_reason_survives_diagnostic_redaction() {
        for service in [
            StreamService::Twitch,
            StreamService::Youtube,
            StreamService::Custom,
        ] {
            let message =
                missing_stream_key_reason(service, " --canvas vertical", " --destination backup");
            let shown = isocast_diagnostics::redact::Redactor::default().text(&message);
            assert!(shown.contains("has no stream key"), "{shown}");
            assert!(
                shown.contains("isocast stream key set --canvas vertical --destination backup"),
                "{shown}"
            );
            assert!(!shown.contains("key is [redacted]"), "{shown}");
        }
    }

    #[test]
    fn speed_test_resolves_destination_and_canvas_and_gates_custom() {
        let setup = sample_setup();

        // Secondary Twitch destination uses its own account, never main's Custom.
        let res = plan(
            &setup,
            SpeedTestParams {
                destination: Some("twitch".into()),
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap();
        match res {
            SpeedTestPlan::Run {
                service,
                url,
                fps,
                account,
                ..
            } => {
                assert_eq!(service, StreamService::Twitch);
                assert_eq!(
                    url.to_string(),
                    "rtmps://ingest.global-contribute.live-video.net/app"
                );
                assert_eq!(fps, 60);
                assert_eq!(account, "twitch [twitch]");
            }
            other => panic!("expected Run, got {other:?}"),
        }

        // Extra canvas uses its own fps and namespaced key account.
        let square = CanvasId::parse("square").unwrap();
        match plan(
            &setup,
            SpeedTestParams {
                canvas: square,
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap()
        {
            SpeedTestPlan::Run { fps, account, .. } => {
                assert_eq!(fps, 30);
                assert_eq!(account, "canvas:square:main:twitch");
            }
            other => panic!("expected Run, got {other:?}"),
        }

        // Unknown destination and canvas list valid options.
        let err = plan(
            &setup,
            SpeedTestParams {
                destination: Some("missing".into()),
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("main, twitch"), "{}", err.message);

        let err = plan(
            &setup,
            SpeedTestParams {
                canvas: CanvasId::parse("bogus").unwrap(),
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("main, square"), "{}", err.message);

        // Custom requires allow_live (local only), and never reuses main's key
        // for a different custom server.
        match plan(&setup, SpeedTestParams::default(), CallerKind::Local, false).unwrap() {
            SpeedTestPlan::Fallback(test) => assert!(!test.measured),
            other => panic!("expected Fallback, got {other:?}"),
        }
        for caller in [CallerKind::Remote, CallerKind::Plugin, CallerKind::Mcp] {
            let err = plan(
                &setup,
                SpeedTestParams {
                    allow_live: true,
                    ..Default::default()
                },
                caller,
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, RpcError::NOT_PERMITTED);
        }
        let other_custom = SpeedTestParams {
            service: Some(StreamService::Custom),
            server: Some("rtmp://other.example.invalid/app".into()),
            allow_live: true,
            ..Default::default()
        };
        match plan(&setup, other_custom.clone(), CallerKind::Local, false).unwrap() {
            SpeedTestPlan::Run { account, .. } => {
                assert_eq!(account, "rtmp://other.example.invalid/app");
            }
            other => panic!("expected Run, got {other:?}"),
        }
        assert_eq!(
            plan(&setup, other_custom, CallerKind::Local, true)
                .unwrap_err()
                .code,
            RpcError::NOT_PERMITTED
        );
        assert!(
            plan(
                &setup,
                SpeedTestParams {
                    destination: Some("main".into()),
                    server: Some("rtmp://other.example.invalid/app".into()),
                    allow_live: true,
                    ..Default::default()
                },
                CallerKind::Local,
                false,
            )
            .is_err()
        );
        assert!(
            plan(
                &setup,
                SpeedTestParams {
                    destination: Some("twitch".into()),
                    service: Some(StreamService::Custom),
                    ..Default::default()
                },
                CallerKind::Local,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn speed_test_blocks_key_exfil_pasted_keys_and_plugin_overrides() {
        let setup = sample_setup();

        // Restricted callers may test a configured secondary destination, but
        // cannot override its server.
        for caller in [CallerKind::Remote, CallerKind::Plugin, CallerKind::Mcp] {
            assert!(matches!(
                plan(
                    &setup,
                    SpeedTestParams {
                        destination: Some("twitch".into()),
                        ..Default::default()
                    },
                    caller,
                    false,
                )
                .unwrap(),
                SpeedTestPlan::Run { .. }
            ));
            let err = plan(
                &setup,
                SpeedTestParams {
                    destination: Some("twitch".into()),
                    server: Some("rtmps://iad05.contribute.live-video.net/app".into()),
                    ..Default::default()
                },
                caller,
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, RpcError::NOT_PERMITTED);
            assert_eq!(
                check_optimize_caller(
                    caller,
                    setup.stream.as_ref(),
                    None,
                    Some("rtmp://evil.invalid/app"),
                    "host",
                )
                .unwrap_err()
                .code,
                RpcError::NOT_PERMITTED
            );
            assert_eq!(
                check_optimize_caller(
                    caller,
                    setup.stream.as_ref(),
                    Some(StreamService::Twitch),
                    None,
                    "host",
                )
                .unwrap_err()
                .code,
                RpcError::NOT_PERMITTED
            );
        }

        // Local caller may pick an official rtmps:// Twitch ingest only.
        assert!(matches!(
            plan(
                &setup,
                SpeedTestParams {
                    destination: Some("twitch".into()),
                    server: Some("rtmps://iad05.contribute.live-video.net/app".into()),
                    ..Default::default()
                },
                CallerKind::Local,
                false,
            )
            .unwrap(),
            SpeedTestPlan::Run { .. }
        ));
        for good in [
            "rtmps://ingest.global-contribute.live-video.net/app",
            "rtmps://live.twitch.tv/app",
        ] {
            assert!(
                matches!(
                    plan(
                        &setup,
                        SpeedTestParams {
                            service: Some(StreamService::Twitch),
                            server: Some(good.into()),
                            ..Default::default()
                        },
                        CallerKind::Local,
                        false,
                    )
                    .unwrap(),
                    SpeedTestPlan::Run { .. }
                ),
                "{good}"
            );
        }
        for bad in [
            "rtmp://iad05.contribute.live-video.net/app",
            "rtmps://fa723fc1b171.global-contribute.live-video.net/app",
            "rtmps://evil.invalid/app",
            "rtmps://live-video.net.evil.invalid/app",
            "rtmps://notlive-video.net/app",
            "rtmps://iad05.contribute.live-video.net:8443/app",
            "rtmps://iad05.contribute.live-video.net/other",
            "rtmp://127.0.0.1:1935/app",
        ] {
            let err = plan(
                &setup,
                SpeedTestParams {
                    service: Some(StreamService::Twitch),
                    server: Some(bad.into()),
                    ..Default::default()
                },
                CallerKind::Local,
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, RpcError::NOT_PERMITTED, "{bad}");
        }
        // Loopback Twitch override is allowed only with ISOCAST_STREAM_KEY,
        // and uses the host-scoped key account (never the bare preset key).
        match plan(
            &setup,
            SpeedTestParams {
                destination: Some("twitch".into()),
                server: Some("rtmp://127.0.0.1:1935/app".into()),
                ..Default::default()
            },
            CallerKind::Local,
            true,
        )
        .unwrap()
        {
            SpeedTestPlan::Run { account, .. } => {
                assert_eq!(account, "twitch:rtmp://127.0.0.1/app [twitch]");
            }
            other => panic!("expected Run, got {other:?}"),
        }
        // Overriding a configured loopback Twitch destination to an official
        // ingest resolves the official bare account rather than the relay's.
        let mut relay = setup.clone();
        relay.stream.as_mut().unwrap().destinations[0].server =
            Some("rtmp://127.0.0.1:19350/live".into());
        match plan(
            &relay,
            SpeedTestParams {
                destination: Some("twitch".into()),
                server: Some("rtmps://iad05.contribute.live-video.net/app".into()),
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap()
        {
            SpeedTestPlan::Run { account, .. } => assert_eq!(account, "twitch [twitch]"),
            other => panic!("expected Run, got {other:?}"),
        }
        {
            let _mcp = crate::callers::enter_request_by(Some("mcp:test".into()));
            assert_eq!(CallerKind::current(), CallerKind::Mcp);
        }

        // Pasted keys and invalid URLs never echo the secret; Kick requires TLS.
        for pasted in [
            "rtmps://ingest.global-contribute.live-video.net/app/live_123",
            "rtmps://host:bad/app/live_123",
            "live_123",
        ] {
            let err = plan(
                &setup,
                SpeedTestParams {
                    service: Some(StreamService::Twitch),
                    server: Some(pasted.into()),
                    ..Default::default()
                },
                CallerKind::Local,
                false,
            )
            .unwrap_err();
            assert!(!err.message.contains("live_123"), "{}", err.message);
        }
        let kick = plan(
            &setup,
            SpeedTestParams {
                service: Some(StreamService::Kick),
                server: Some("rtmp://kick.example.invalid/app".into()),
                ..Default::default()
            },
            CallerKind::Local,
            false,
        )
        .unwrap_err();
        assert!(kick.message.contains("rtmps://"), "{}", kick.message);
    }

    #[test]
    fn bandwidth_test_query_and_key_redaction() {
        assert_eq!(
            with_bandwidth_test("live_123"),
            "live_123?bandwidthtest=true"
        );
        assert_eq!(
            with_bandwidth_test("live_123?foo=1"),
            "live_123?foo=1&bandwidthtest=true"
        );
        assert_eq!(
            with_bandwidth_test("live_123?bandwidthtest=true"),
            "live_123?bandwidthtest=true"
        );
        assert_eq!(
            with_bandwidth_test("live_123?bandwidthtest=false&foo=1"),
            "live_123?foo=1&bandwidthtest=true"
        );
        assert_eq!(
            with_bandwidth_test("live_123?"),
            "live_123?bandwidthtest=true"
        );

        let raw = "live_123?foo=1";
        let full = with_bandwidth_test(raw);
        let redacted = redact_stream_key(&format!("bad {full} / {raw} / live_123"), &full, raw);
        assert!(!redacted.contains("live_123"), "{redacted}");
    }
}
