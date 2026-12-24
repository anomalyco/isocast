//! Talking to the daemon (the shared `isocast-client` crate), and the CLI's
//! and MCP's helpers on top of it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use isocast_protocol::api::{Applied, ApplyParams, Live, Method};
use isocast_protocol::change::Change;

pub use isocast_client::Client;

/// Change audio source `source`'s program mix settings in the live setup
/// (a running recording's mix follows gain and mute at once): a merge patch
/// applied at the live revision.
/// A change to an audio source's mix settings; absent fields stay as they
/// are.
#[derive(Debug, Default, serde::Serialize)]
pub struct AudioChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mono: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leave_out_of_vod: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor: Option<isocast_protocol::Monitoring>,
}

impl AudioChange {
    /// Serialize the requested mix edits, failing if no field was set.
    pub fn to_settings(&self) -> Result<serde_json::Value> {
        let settings = serde_json::to_value(self)?;
        if settings.as_object().is_none_or(|fields| fields.is_empty()) {
            bail!(
                "nothing to change: give mono/stereo, a gain, mute or unmute, an offset, a \
                 balance, a monitoring type or a Twitch VOD setting"
            );
        }
        Ok(settings)
    }
}

pub fn set_audio(client: &mut Client, source: &str, change: &AudioChange) -> Result<Applied> {
    let settings = change.to_settings()?;
    let live: Live = client.call(Method::Get(None))?;
    let Some(setup) = live.setup else {
        bail!("there is no live setup; apply one first");
    };
    let audio: Vec<&str> = setup
        .sources
        .iter()
        .filter(|s| s.kind.has_audio())
        .map(|s| s.id.as_str())
        .collect();
    if !audio.contains(&source) {
        bail!(
            "no audio source {source:?}; audio sources: {}",
            audio.join(", ")
        );
    }
    let patch = serde_json::json!({ "sources": [{ "id": source, "audio": settings }] });
    let by = client.by().map(str::to_string);
    client.call(Method::Apply(Box::new(ApplyParams {
        message: None,
        by,
        revision: live.revision,
        change: Change::Patch(patch),
        live: false,
    })))
}

/// Warn on stderr when the engine that answered (`status`'s `daemon`) is
/// older than the one this distribution bundles: left running from before
/// an update, it would otherwise keep serving this newer isocast silently.
/// Restarting it is left to the person (`isocast restart`, refused while
/// it records or streams).
pub fn warn_if_stale(daemon: Option<&isocast_protocol::api::DaemonBuild>) {
    if isocast_client::Engine::selected().is_ok_and(|engine| !engine.is_local()) {
        return;
    }
    if let Some(stale) = isocast_client::stale_engine(daemon) {
        let pid = stale
            .pid
            .map(|pid| format!(", pid {pid}"))
            .unwrap_or_default();
        isocast_diagnostics::diagnostic!("warn";
            "warning: the running isocastd {}{pid} is older than this isocast (build {}); \
             run `isocast restart` once nothing is recording or streaming to use this version's \
             engine",
            stale.running, stale.expected);
    }
}

/// [`warn_if_stale`] for a command that doesn't otherwise read `status`:
/// asks for it only in a distribution, where there is a bundled engine to
/// compare with.
pub fn check_engine(client: &mut Client) {
    if client.handoff_warning().is_some() || isocast_client::bundled_build().is_none() {
        return;
    }
    if let Ok(status) = client.call::<isocast_protocol::api::Status>(Method::Status) {
        warn_if_stale(status.daemon.as_ref());
    }
}

/// Where an ISO file's audio tracks come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IsoAudioFrom {
    /// Its own list, `recording.iso.source_audio.<source>`.
    SourceAudio,
    /// The shared `recording.iso.audio`.
    Shared,
    /// Neither is set: the source's own sound.
    Own,
}

/// One ISO file's audio tracks, as the live setup chooses them.
#[derive(Debug, Clone, serde::Serialize)]
pub struct IsoAudio {
    pub source: String,
    /// Whether the file is recorded (`recording.iso.sources` lists it).
    pub recorded: bool,
    /// Its audio tracks in order, if the source has the sound its kind
    /// can have (a media file without audio adds no own track).
    pub audio: Vec<String>,
    pub from: IsoAudioFrom,
}

/// Every video source's ISO tracks in `setup`, ISO sources first.
pub fn iso_audio(setup: &isocast_protocol::Setup) -> Vec<IsoAudio> {
    let iso = &setup.recording.iso;
    let mut rows: Vec<IsoAudio> = setup
        .sources
        .iter()
        .filter(|s| s.kind.has_video())
        .map(|source| IsoAudio {
            source: source.id.clone(),
            recorded: iso.sources.contains(&source.id),
            audio: iso.audio_for(source, source.kind.has_audio()),
            from: match (iso.source_audio.contains_key(&source.id), &iso.audio) {
                (true, _) => IsoAudioFrom::SourceAudio,
                (false, Some(_)) => IsoAudioFrom::Shared,
                (false, None) => IsoAudioFrom::Own,
            },
        })
        .collect();
    rows.sort_by_key(|row| !row.recorded);
    rows
}

/// Choose the audio tracks of video source `source`'s ISO file in the live
/// setup: `Some(ids)` exactly those (`[]`: no audio), `None` back to
/// `recording.iso.audio`'s choice. A merge patch at the live revision.
pub fn set_iso_audio(
    client: &mut Client,
    source: &str,
    audio: Option<&[String]>,
) -> Result<Applied> {
    let live: Live = client.call(Method::Get(None))?;
    let Some(setup) = live.setup else {
        bail!("there is no live setup; apply one first");
    };
    let video: Vec<&str> = setup
        .sources
        .iter()
        .filter(|s| s.kind.has_video())
        .map(|s| s.id.as_str())
        .collect();
    if !video.contains(&source) {
        bail!(
            "source: no video source {source:?}; video sources: {}",
            video.join(", ")
        );
    }
    let patch = serde_json::json!({
        "recording": { "iso": { "source_audio": { source: audio } } }
    });
    let by = client.by().map(str::to_string);
    client.call(Method::Apply(Box::new(ApplyParams {
        message: None,
        by,
        revision: live.revision,
        change: Change::Patch(patch),
        live: false,
    })))
}

/// Stop isocastd and start it again (after permissions change, it only
/// sees them once restarted). The daemon refuses, atomically, while it
/// records, streams, exports or feeds the virtual camera
/// (`shutdown_if_idle`), so a start racing the restart is never cut short.
pub fn restart() -> Result<()> {
    const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
    // Match isocast-client's 45 s handoff wait: isocastd runs graceful teardown
    // before replying, so a short timeout would drop the socket mid-shutdown.
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(45);
    const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

    if !is_local_engine()? {
        bail!("restart is local-only; run it on the engine machine");
    }
    let mut old_pid = None;
    if let Some(mut client) = Client::connect()? {
        old_pid = daemon_pid(&mut client, Instant::now() + STATUS_TIMEOUT);
        if old_pid.is_none() {
            // A timed-out `status` on a local socket may still deliver a late
            // reply; send `shutdown_if_idle` on a fresh connection.
            let Some(fresh) = Client::connect()? else {
                Client::connect_or_launch()?;
                return Ok(());
            };
            client = fresh;
        }
        let _: serde_json::Value =
            client.call_value_until("shutdown_if_idle", None, Instant::now() + SHUTDOWN_TIMEOUT)?;
        drop(client);
        // Wait for the old daemon to release the endpoint, or for a concurrent
        // client's replacement with a different PID to take it over.
        let exit_deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match Client::connect()? {
                None => break,
                Some(mut probe) => {
                    if let Some(prev) = old_pid {
                        let probe_deadline = (Instant::now() + STATUS_TIMEOUT).min(exit_deadline);
                        if daemon_pid(&mut probe, probe_deadline).is_some_and(|pid| pid != prev) {
                            break;
                        }
                    }
                    if Instant::now() >= exit_deadline {
                        bail!(
                            "isocastd{} did not exit after accepting idle shutdown",
                            old_pid.map_or_else(String::new, |pid| format!(" (pid {pid})"))
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    let mut restarted = Client::connect_or_launch()?;
    if let Some(prev) = old_pid {
        let new_pid = daemon_pid(&mut restarted, Instant::now() + STATUS_TIMEOUT)
            .ok_or_else(|| anyhow::anyhow!("could not verify the restarted isocastd PID"))?;
        if new_pid == prev {
            bail!("isocastd did not restart: still connected to pid {prev}");
        }
    }
    Ok(())
}

fn daemon_pid(client: &mut Client, deadline: Instant) -> Option<u32> {
    let status = client.call_value_until("status", None, deadline).ok()?;
    status
        .get("daemon")
        .and_then(|d| d.get("pid"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
}

/// Whether the selected engine runs on this computer.
pub fn is_local_engine() -> Result<bool> {
    Ok(isocast_client::Engine::selected()?.is_local())
}

/// Expand a leading `~` (or `~/`, and `~\` on Windows) in `folder`.
///
/// Mirrors `isocast_engine::record::expand_home` so the CLI does not depend on
/// `isocast-engine`; can move into `isocast-protocol` to deduplicate later.
pub fn expand_home(folder: &str) -> PathBuf {
    #[cfg(windows)]
    let home =
        Some(isocast_protocol::api::home_folder()).filter(|home| !home.as_os_str().is_empty());
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (folder.strip_prefix('~'), home) {
        (Some(rest), Some(home))
            if rest.is_empty()
                || rest.starts_with('/')
                || (cfg!(windows) && rest.starts_with('\\')) =>
        {
            let rest = rest.trim_start_matches(|c| c == '/' || (cfg!(windows) && c == '\\'));
            if cfg!(windows) {
                // `~/Videos/Isocast` is the Videos known folder on Windows,
                // wherever it was moved (another drive, OneDrive).
                isocast_protocol::api::home_join(rest)
            } else {
                home.join(rest)
            }
        }
        _ => PathBuf::from(folder),
    }
}

/// Expand a leading `~` (or `~/`, and `~\` on Windows) on this computer.
pub fn expand_local_home(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) => expand_home(text),
        None => path.to_path_buf(),
    }
}

/// Prepare a filesystem path for the selected engine: leave it verbatim for a
/// remote engine (whose OS, home and working folder differ), or expand `~` and
/// make it absolute locally (isocastd may run in another folder).
pub fn engine_path(path: impl AsRef<Path>) -> Result<PathBuf> {
    engine_path_for(path.as_ref(), is_local_engine()?)
}

pub(crate) fn engine_path_for(path: &Path, local: bool) -> Result<PathBuf> {
    if !local {
        return Ok(path.to_path_buf());
    }
    Ok(std::path::absolute(expand_local_home(path))?)
}

/// An OBS collection or profile name or path for the selected engine: verbatim
/// when remote or a bare name; expanded and absolute when local and path-like.
pub fn obs_path(given: String) -> Result<String> {
    obs_path_for(given, is_local_engine()?)
}

pub(crate) fn obs_path_for(given: String, local: bool) -> Result<String> {
    if !local {
        return Ok(given);
    }
    let is_home = given == "~"
        || given
            .strip_prefix('~')
            .is_some_and(|rest| rest.starts_with(std::path::is_separator));
    let path_like = is_home || given.contains(std::path::is_separator);
    let expanded = if is_home {
        expand_home(&given)
    } else {
        PathBuf::from(&given)
    };
    Ok(if path_like || expanded.exists() {
        std::path::absolute(&expanded)?.display().to_string()
    } else {
        given
    })
}
