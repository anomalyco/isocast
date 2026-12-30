//! What viewers miss and nobody would notice from here: something about the
//! sound, or a source on the program that stopped. The engine decides when
//! that begins and ends; until then it stays in sight under the program.
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Instant;

use isocast_protocol::api::{
    DISPLAY_ASLEEP, NO_VIDEO_FRAMES, SHOWING_BLACK, STILL_HOLDING_PICTURE, SourceRun, SourceStatus,
    Status,
};
use isocast_protocol::manifest::{VideoIncident, VideoRecoveryScope, VideoRecoveryState};
use isocast_protocol::mic_watch::{AudioAlert, AudioAlertKind, AudioAlertState};
use isocast_protocol::virtual_camera::{Target, VirtualCameraState};
use isocast_protocol::{CanvasId, Setup, Source, SourceKind};
use rune::{El, TextStyle, col, el, row};

use crate::controls::{programs, recording, stream_on, warning};
use crate::{App, clock, cover, kit, mixer, model};

const ROW: f32 = 36.;
/// The docks mark every source; this many fit under the program.
const MOST: usize = 3;

type Key = (AudioAlertKind, String, String);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum StopKind {
    Failed,
    Permission,
    NoFrames,
    Black,
    Frozen,
}

#[derive(Default)]
struct Ended {
    /// Outputs that ended without being asked to, until they are dismissed or
    /// on again: which one, and what there is to say.
    rows: Vec<(String, String)>,
    /// Recording session whose `video_recovery` incident ids are in `seen`.
    session: Option<String>,
    seen: HashSet<u64>,
}

#[derive(Default)]
pub struct State {
    /// By when each was raised, so the next one shows again.
    dismissed: HashSet<Key>,
    /// Stopped sources whose line was dismissed, keyed by why they stopped so
    /// a direct transition (such as frozen to failed) surfaces again.
    let_go: HashSet<(String, StopKind)>,
    /// When the last event came. A status asked for before that is older.
    heard: Option<Instant>,
    /// Synced from `live.video_recovery` in `tidy` and `rows` (since
    /// `Event::Status` updates `live` without calling `tidy`).
    ended: RefCell<Ended>,
}

/// The `ended` output that is every stream there was.
pub const STREAMS: &str = "streams";
pub const RECORDING: &str = "recording";
const FILE_PREFIX: &str = "recording:file:";

fn push_ended(rows: &mut Vec<(String, String)>, output: &str, what: &str, why: &str) {
    let at = chrono::Local::now().format("%H:%M");
    let mut text = format!("{what} ended at {at}");
    if !why.is_empty() {
        text.push_str(": ");
        text.push_str(&why.replace('\n', " "));
    }
    rows.retain(|(id, _)| id != output);
    rows.push((output.to_owned(), text));
}

/// `output` (`what` in words) ended though nobody ended it.
pub fn ended(s: &mut App, output: &str, what: &str, why: &str) {
    push_ended(&mut s.alerts.ended.get_mut().rows, output, what, why);
    s.animate = true;
}

/// `output` is on again, or about to be.
pub fn began(s: &mut App, output: &str) {
    let idle = s
        .session
        .status
        .as_ref()
        .is_none_or(|status| status.live.is_none());
    let ended = s.alerts.ended.get_mut();
    ended
        .rows
        .retain(|(id, _)| id != output && !(output == RECORDING && id.starts_with(FILE_PREFIX)));
    if output == RECORDING && idle {
        ended.session = None;
        ended.seen.clear();
    }
}

pub(crate) fn output_label(s: &App, id: &str) -> String {
    if id == isocast_protocol::PROGRAM {
        return "Program file".into();
    }
    let name = s
        .session
        .setup
        .as_deref()
        .and_then(|setup| model::find_source(setup, id))
        .map(model::source_name)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    format!("{name} file")
}

/// Live recording outputs whose writer stopped early, one per owner id. Never
/// inferred from `LiveFile::output_active`, which is false before packet 1.
pub(crate) fn ended_outputs(s: &App) -> Vec<&VideoIncident> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for incident in s
        .session
        .status
        .as_ref()
        .and_then(|st| st.live.as_ref())
        .and_then(|live| live.video_recovery.as_ref())
        .into_iter()
        .flat_map(|recovery| &recovery.incidents)
    {
        if incident.scope == VideoRecoveryScope::Output
            && matches!(
                incident.state,
                VideoRecoveryState::EndedEarly | VideoRecoveryState::Stopped
            )
            && !seen.contains(&incident.owner_id.as_str())
        {
            seen.push(incident.owner_id.as_str());
            out.push(incident);
        }
    }
    out
}

fn sync_outputs(s: &App) {
    let Some(status) = s.session.status.as_ref() else {
        return;
    };
    let mut ended = s.alerts.ended.borrow_mut();
    if status.live.is_none() && status.session.is_none() {
        ended.session = None;
        ended.seen.clear();
        return;
    }
    if let Some(id) = &status.session
        && ended.session.as_ref() != Some(id)
        && (ended.session.replace(id.clone()).is_some() || ended.seen.is_empty())
    {
        ended.seen.clear();
        ended.rows.retain(|(key, _)| !key.starts_with(FILE_PREFIX));
    }
    let Some(recovery) = status.live.as_ref().and_then(|l| l.video_recovery.as_ref()) else {
        return;
    };
    for incident in &recovery.incidents {
        if incident.scope != VideoRecoveryScope::Output
            || !matches!(
                incident.state,
                VideoRecoveryState::EndedEarly | VideoRecoveryState::Stopped
            )
            || !ended.seen.insert(incident.incident_id)
        {
            continue;
        }
        let what = output_label(s, &incident.owner_id);
        let why = if incident.reason.is_empty() {
            match incident.state {
                VideoRecoveryState::EndedEarly => "stopped early",
                _ => "stopped during recovery",
            }
        } else {
            incident.reason.as_str()
        };
        let output = format!("{FILE_PREFIX}{}", incident.owner_id);
        push_ended(&mut ended.rows, &output, &what, why);
    }
}

fn key(alert: &AudioAlert) -> Key {
    (alert.kind, alert.source.clone(), alert.since.clone())
}

/// An `audio_alert` event.
pub fn changed(s: &mut App, alert: AudioAlert, state: AudioAlertState) {
    s.alerts.heard = Some(clock::now());
    let Some(status) = s.session.status.as_mut() else {
        return;
    };
    let list = &mut status.audio_alerts;
    list.retain(|x| x.kind != alert.kind || x.source != alert.source);
    if state == AudioAlertState::Raised {
        list.push(alert);
    }
    tidy(s);
}

/// `status` was asked for at `asked`; an event since then knows better.
pub fn read(state: &State, old: Option<&Status>, status: &mut Status, asked: Instant) {
    if state.heard.is_some_and(|at| at >= asked)
        && let Some(old) = old
    {
        status.audio_alerts = old.audio_alerts.clone();
    }
}

pub fn tidy(s: &mut App) {
    let list = s.session.status.as_ref().map(|x| &x.audio_alerts);
    let now: HashSet<_> = list.into_iter().flatten().map(key).collect();
    s.alerts.dismissed.retain(|old| now.contains(old));
    let running = &s.session.running;
    s.alerts
        .let_go
        .retain(|(id, kind)| running.get(id).and_then(stop_kind) == Some(*kind));
    sync_outputs(s);
}

/// What a screen shows that can't leave a hidden app out.
fn holding(run: &SourceStatus) -> Option<&'static str> {
    let warning = (run.warning.as_deref()).filter(|_| run.state == SourceRun::Running)?;
    if warning.starts_with(SHOWING_BLACK) {
        return Some("is black until a hidden app can be left out");
    }
    (warning.starts_with(STILL_HOLDING_PICTURE))
        .then_some("is frozen until a hidden app can be left out")
}

fn stop_kind(run: &SourceStatus) -> Option<StopKind> {
    match run.state {
        SourceRun::Failed => Some(StopKind::Failed),
        SourceRun::WaitingForPermission => Some(StopKind::Permission),
        SourceRun::Running => {
            let warning = run.warning.as_deref()?;
            if warning == NO_VIDEO_FRAMES {
                Some(StopKind::NoFrames)
            } else if warning.starts_with(SHOWING_BLACK) {
                Some(StopKind::Black)
            } else if warning.starts_with(STILL_HOLDING_PICTURE) {
                Some(StopKind::Frozen)
            } else {
                None
            }
        }
        SourceRun::Opening | SourceRun::Paused | SourceRun::Off => None,
    }
}

/// What the outputs running now show, and what is placed where a program can
/// hear it (which only matters for sound that follows the scene).
#[derive(Default)]
struct Air<'a> {
    seen: Vec<&'a str>,
    heard: Vec<&'a str>,
    /// Whether a program goes out or is kept: a virtual camera has no sound.
    sound: bool,
}

/// The engine draws each canvas in its own arrangement. Covered, whatever an
/// output showed, it shows its canvas's cover.
fn on_air<'a>(s: &'a App, setup: &'a Setup) -> Air<'a> {
    let find = |id: Option<&'a String>| id.and_then(|id| model::find_scene(setup, id));
    let cover = cover::on(s);
    let program = |canvas| match cover {
        Some(cover) => find(cover.scene.as_ref()),
        None => find(s.session.scene_on(canvas)).or_else(|| setup.scenes.first()),
    };
    let mut air = Air::default();
    for canvas in programs(s) {
        air.sound = true;
        if let Some(scene) = program(canvas) {
            air.seen
                .extend(scene.video_sources_on(&setup.scenes, canvas));
            air.heard
                .extend(scene.shown_sources_on(&setup.scenes, canvas));
        }
    }
    let camera = s.session.vcam.as_ref();
    if let Some(camera) = camera.filter(|x| x.state == VirtualCameraState::Running) {
        let camera = &camera.settings;
        let canvas = camera.target_canvas().unwrap_or(CanvasId::Main);
        let scene = match camera.target {
            Target::Source if cover.is_none() => {
                air.seen.extend(camera.source.as_deref());
                None
            }
            Target::Scene if cover.is_none() => find(camera.scene.as_ref()),
            Target::Preview if cover.is_none() => find(s.session.preview_on(canvas)),
            _ => program(canvas),
        };
        if let Some(scene) = scene {
            air.seen
                .extend(scene.video_sources_on(&setup.scenes, canvas));
        }
    }
    if !air.sound
        && let Some(live) = s.session.status.as_ref().and_then(|x| x.live.as_ref())
    {
        // Nobody is watching and no program is kept: the sources' own files
        // are all there will be.
        air.seen
            .extend(live.files.iter().map(|x| x.source.as_str()));
    }
    air
}

/// The sources that have stopped where someone should see or hear them.
fn lost(s: &App) -> Vec<(&Source, StopKind, String)> {
    let Some(setup) = s.session.setup.as_deref() else {
        return Vec::new();
    };
    let air = on_air(s, setup);
    let mix = &setup.recording.program.audio;
    let mut lost = Vec::new();
    for src in &setup.sources {
        let id = src.id.as_str();
        let (wanted, stopped_what) = match src.kind {
            SourceKind::Camera(_)
            | SourceKind::Display(_)
            | SourceKind::Window(_)
            | SourceKind::Application(_)
            | SourceKind::Media(_)
            | SourceKind::Browser(_)
            | SourceKind::Chat(_)
            | SourceKind::TestPattern(_) => (air.seen.contains(&id), "stopped sending pictures"),
            SourceKind::Microphone(_)
            | SourceKind::SystemAudio(_)
            | SourceKind::ApplicationAudio(_) => (
                air.sound
                    && mix.contains(&src.id)
                    && src.audio.in_program()
                    && !src.audio.muted
                    && !cover::mutes(s, id)
                    && (!src.audio.follow_scene || air.heard.contains(&id))
                    && mark(s, id).is_none(),
                "stopped sending sound",
            ),
            _ => continue,
        };
        let Some((run, kind)) = s
            .session
            .running
            .get(id)
            .filter(|_| wanted)
            .and_then(|run| Some((run, stop_kind(run)?)))
        else {
            continue;
        };
        let why = run.error.as_deref().unwrap_or_default();
        let gone = ["disconnected", "no camera matches", "no microphone matches"]
            .iter()
            .any(|words| why.contains(words))
            && !why.contains("already used");
        let asleep = why.contains(DISPLAY_ASLEEP);
        let what = match run.state {
            SourceRun::WaitingForPermission if run.needs_pick => {
                "is waiting for you to choose a screen or window"
            }
            SourceRun::WaitingForPermission => "is waiting for permission",
            _ if gone => "is disconnected",
            _ if asleep => "is asleep",
            _ => holding(run).unwrap_or(stopped_what),
        };
        // The engine opens a failed source again every few seconds, but not a
        // screen or window that a recording is showing.
        let screen = matches!(
            src.kind,
            SourceKind::Display(_) | SourceKind::Window(_) | SourceKind::Application(_)
        );
        let retried = run.state == SourceRun::Failed && !(screen && recording(s));
        let more = match retried {
            true if asleep => ". It comes back by itself.",
            true => ". Trying again.",
            false => "",
        };
        lost.push((
            src,
            kind,
            format!("{} {what}{more}", model::source_name(src)),
        ));
    }
    lost
}

fn active(s: &App) -> impl Iterator<Item = &AudioAlert> {
    let status = s.session.status.as_ref();
    status.into_iter().flat_map(|x| &x.audio_alerts)
}

fn shown(s: &App) -> impl Iterator<Item = &AudioAlert> {
    active(s)
        .filter(|alert| !s.alerts.dismissed.contains(&key(alert)))
        .take(MOST)
}

/// The words on a source's mixer strip, and the short ones.
pub fn mark(s: &App, id: &str) -> Option<[&'static str; 2]> {
    active(s)
        .find(|alert| alert.source == id)
        .and_then(|alert| match alert.kind {
            AudioAlertKind::TalkingWhileMuted => Some(["You’re talking", "Talking"]),
            AudioAlertKind::DeadMic => Some(["No sound"; 2]),
            AudioAlertKind::SilentProgram => None,
        })
}

pub fn height(s: &App) -> f32 {
    rows(s).len() as f32 * ROW
}

/// A line with room for a button after `text`, and the cross that ends it.
fn line(id: &str, text: &str, button: Option<El>, dismiss: impl Fn(&mut App) + 'static) -> El {
    row()
        .key(id)
        .role("alert")
        .label(text)
        .w_full()
        .h(ROW)
        .px(14.)
        .gap(10.)
        .center_y()
        .fill(warning().alpha(0.14))
        .border_sides([1., 0., 0., 0.], kit::stage())
        .child(kit::glyph("warning", warning()))
        .child(
            kit::label(text)
                .font(TextStyle::new(13., 500.).lh(18.))
                .shrink()
                .min_w(0.)
                .truncate()
                .help_when_truncated(text)
                .a11y_hidden(),
        )
        .children(button)
        .child(el().grow(1.))
        .child(kit::icon(format!("{id}:dismiss"), "x", "Dismiss", dismiss).shrink_by(0.))
}

fn alert_row(s: &App, alert: &AudioAlert) -> El {
    let src = s
        .session
        .setup
        .as_deref()
        .and_then(|setup| setup.source(&alert.source));
    let name = src.map_or(alert.source.as_str(), model::source_name);
    let text = match alert.kind {
        AudioAlertKind::TalkingWhileMuted => format!("You’re talking, but {name} is muted"),
        AudioAlertKind::DeadMic => format!("No sound from {name}"),
        AudioAlertKind::SilentProgram if stream_on(s) => "Viewers hear nothing".into(),
        AudioAlertKind::SilentProgram => "The recording has no sound".into(),
    };
    let id = format!("alert:{}:{}", alert.kind.as_str(), alert.source);
    // Held muted by a key, or by the scene, there is no switch to press.
    let unmute = (alert.kind == AudioAlertKind::TalkingWhileMuted
        && src.is_some_and(|src| src.audio.muted))
    .then(|| {
        let source = alert.source.clone();
        kit::button(format!("{id}:unmute"), "Unmute", move |s| {
            mixer::unmute(s, &source)
        })
        .label(format!("Unmute {name}"))
        .h(26.)
        .shrink_by(0.)
    });
    let gone = key(alert);
    line(&id, &text, unmute, move |s| {
        s.alerts.dismissed.insert(gone.clone());
    })
}

fn rows(s: &App) -> Vec<El> {
    sync_outputs(s);
    let lost = lost(s)
        .into_iter()
        .filter(|(src, kind, _)| !s.alerts.let_go.contains(&(src.id.clone(), *kind)));
    let mut ended_rows: Vec<(usize, String, String)> = s
        .alerts
        .ended
        .borrow()
        .rows
        .iter()
        .enumerate()
        .map(|(i, (output, text))| (i, output.clone(), text.clone()))
        .collect();
    ended_rows.sort_by_key(|(i, output, _)| (output != RECORDING, Reverse(*i)));
    let ended = ended_rows.into_iter().map(|(_, output, text)| {
        let key = format!("alert:ended:{output}");
        line(&key, &text, None, move |s| {
            s.alerts
                .ended
                .get_mut()
                .rows
                .retain(|(id, _)| id != &output);
        })
    });
    ended
        .chain(shown(s).map(|alert| alert_row(s, alert)))
        .chain(lost.map(|(src, kind, text)| {
            let id = src.id.clone();
            line(&format!("alert:stopped:{id}"), &text, None, move |s| {
                s.alerts.let_go.insert((id.clone(), kind));
            })
        }))
        .take(MOST)
        .collect()
}

pub fn strip(s: &App) -> Option<El> {
    let rows = rows(s);
    (!rows.is_empty()).then(|| {
        col()
            .key("alerts")
            .w_full()
            .shrink_by(0.)
            .fill(kit::chrome())
            .children(rows)
    })
}
