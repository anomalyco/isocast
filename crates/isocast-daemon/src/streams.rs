//! Streaming the program to the live setup's destinations at once (#73):
//! `stream_start`, `stream_stop`, the destination list's methods, and what
//! `status` says about each destination.
//!
//! Every destination is its own [`Stream`] (its own key, connection, send
//! queue, reconnects and counters), so one failing never stops another or
//! the recording. Destinations sending the same format subscribe to one
//! shared program encoder (`isocast_engine::stream::encoder`); one with its
//! own bitrate or size gets an encoder of its own only if this Mac's
//! encoders have room (#66's estimate), else the start is refused.
//!
//! The vertical canvas (#86) streams its own program to its own
//! `[vertical.stream]` destinations: their ids, keys and states are its
//! own. The daemon keeps every canvas's streams in one list, a vertical
//! destination under `vertical:<id>` (ids have no colons, so never a main
//! one's), and each call picks one canvas's.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, SecondsFormat};
use isocast_engine::capacity;
use isocast_engine::stream::{KEY_ENV, OnChange, PeerActive, Stream};
use isocast_protocol::api::{
    ApplyParams, Capacity, DESTINATION_CLEARABLE, Event, RpcError, SourceRun, SourceStatus,
    StreamDestinationParams, StreamDestinations, StreamStartParams, Streaming,
};
use isocast_protocol::change::Change;
use isocast_protocol::stream::{
    Destination, InterruptedStream, MAIN_DESTINATION, MAX_DESTINATIONS, StreamDestination,
    StreamEncode, StreamService, StreamSettings, StreamState, StreamStatus,
};
use isocast_protocol::{CanvasId, Scene, SceneItem, Setup, counted};
use serde::{Deserialize, Serialize};

use crate::{
    Daemon, LiveEngine, STREAM_START_TIMEOUT, State, has_stream_key, key_label, key_problem,
    key_service, stream_key, stream_settings,
};

fn failed(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::FAILED,
        message: message.into(),
    }
}

fn wrong(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::WRONG_STATE,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

/// Where `canvas`'s destination `id` is kept in the daemon's state: the
/// id for the main canvas, `<canvas>:<id>` for the others (`vertical:…`;
/// ids have no colons, so never a main one's).
pub(crate) fn slot(canvas: CanvasId, id: &str) -> String {
    if canvas.is_main() {
        id.to_string()
    } else {
        format!("{canvas}:{id}")
    }
}

/// The canvas and destination id a state slot holds.
pub(crate) fn slot_canvas(slot: &str) -> (CanvasId, &str) {
    match slot
        .split_once(':')
        .and_then(|(canvas, id)| Some((CanvasId::parse(canvas).ok()?, id)))
    {
        Some((canvas, id)) => (canvas, id),
        None => (CanvasId::Main, slot),
    }
}

/// "vertical " for the vertical canvas, "canvas \"x\" " for another, else
/// nothing, before "stream".
fn canvas_words(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => String::new(),
        CanvasId::Vertical => "vertical ".into(),
        other => format!("{other} "),
    }
}

/// ` --canvas <id>` for commands about a canvas other than the main one.
fn canvas_flag(canvas: CanvasId) -> String {
    if canvas.is_main() {
        String::new()
    } else {
        format!(" --canvas {canvas}")
    }
}

/// The live setup's stream settings for `canvas`: `[stream]`, the
/// vertical canvas's `[vertical.stream]` or a `[[canvases]]` entry's.
pub(crate) fn canvas_stream_settings(state: &State, canvas: CanvasId) -> Option<StreamSettings> {
    if canvas.is_main() {
        stream_settings(state)
    } else {
        state.setup.as_ref()?.stream_of(canvas).cloned()
    }
}

/// A slot's status, saying its canvas (the engine's streams may not).
fn slot_status(slot: &str, output: &Output) -> StreamStatus {
    let mut status = output.status();
    status.canvas = slot_canvas(slot).0;
    status
}

/// A destination's stream in the daemon's state.
pub(crate) enum Output {
    /// Running, or ended (kept for its final status until the next start).
    Running(Stream),
    /// Its stream couldn't be created (its encoder didn't start).
    Failed(Box<StreamStatus>),
    /// Test-only stand-in whose `Drop` joins a sender thread, mirroring
    /// `Stream::halt`.
    #[cfg(test)]
    TestJoin {
        status: Box<StreamStatus>,
        _join: tests::JoinOnDrop,
    },
}

/// Remove every entry for `slot_id` from `streams` without dropping the
/// removed `Output`s, so the caller can drop them after releasing `state`.
fn take_slot(streams: &mut Vec<(String, Output)>, slot_id: &str) -> Vec<Output> {
    let mut removed = Vec::new();
    let mut i = 0;
    while i < streams.len() {
        if streams[i].0 == slot_id {
            removed.push(streams.remove(i).1);
        } else {
            i += 1;
        }
    }
    removed
}

/// Remove every inactive entry for `slot_id` from `streams` without dropping
/// them, so the caller can drop them after releasing `state`.
fn take_inactive_slot(streams: &mut Vec<(String, Output)>, slot_id: &str) -> Vec<Output> {
    let mut removed = Vec::new();
    let mut i = 0;
    while i < streams.len() {
        if streams[i].0 == slot_id && !streams[i].1.is_active() {
            removed.push(streams.remove(i).1);
        } else {
            i += 1;
        }
    }
    removed
}

impl Output {
    pub(crate) fn status(&self) -> StreamStatus {
        match self {
            Self::Running(stream) => stream.status(),
            Self::Failed(status) => (**status).clone(),
            #[cfg(test)]
            Self::TestJoin { status, .. } => (**status).clone(),
        }
    }

    pub(crate) fn state(&self) -> StreamState {
        match self {
            Self::Running(stream) => stream.governor_state(),
            Self::Failed(status) => status.state,
            #[cfg(test)]
            Self::TestJoin { status, .. } => status.state,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        match self {
            Self::Running(stream) => stream.status().is_active(),
            Self::Failed(_) => false,
            #[cfg(test)]
            Self::TestJoin { status, .. } => status.is_active(),
        }
    }

    fn has_been_live(&self) -> bool {
        matches!(
            self,
            Self::Running(stream)
                if stream.has_been_live() || stream.governor_state() == StreamState::Live
        )
    }
}

/// Use the running destination's actual service and connection layout:
/// an edit to the setup's stream settings only applies on the next start.
pub(crate) fn vod_notes(state: &State, setup: &isocast_protocol::Setup, notes: &mut Vec<String>) {
    if setup.wants_vod_audio() {
        for (id, output) in &state.streams {
            if let Output::Running(stream) = output
                && let Some(note) = stream.vod_note()
            {
                notes.push(format!("{id}: {note}"));
            }
        }
    }
}

/// Losses already warned about, per destination.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Reported {
    frames: crate::diagnostics::DropWarnGate,
    audio: crate::diagnostics::DropWarnGate,
    bitrate: bool,
    reconnects: u32,
    /// Back since the last look, and maybe still waiting for a keyframe.
    recovering: bool,
}

/// "the stream", or "the stream to youtube" when the canvas has more
/// than one destination ("the vertical stream…" for the vertical canvas).
fn label(state: &State, slot: &str) -> String {
    let (canvas, id) = slot_canvas(slot);
    let several = canvas_stream_settings(state, canvas).is_some_and(|s| !s.destinations.is_empty())
        || state
            .streams
            .iter()
            .filter(|(other, _)| slot_canvas(other).0 == canvas)
            .count()
            > 1;
    let what = canvas_words(canvas);
    if several {
        format!("the {what}stream to {id}")
    } else {
        format!("the {what}stream")
    }
}

/// Sentinel stored in `crate::KEY_CHECKED` so `forget_key_problem()` (called
/// whenever a stream key is set or cleared) advances the offline key cache
/// epoch without requiring a separate hook in `main.rs`.
const KEY_EPOCH_SENTINEL: &str = "\0isocast.key_epoch";
const KEY_STATUS_CACHE_LIMIT: usize = 128;

static KEY_EPOCH: AtomicU64 = AtomicU64::new(0);
static KEY_STATUS_CACHE: parking_lot::Mutex<KeyStatusCache> =
    parking_lot::Mutex::new(KeyStatusCache::new());

struct CachedKeyStatus {
    at: Instant,
    revision: u64,
    key_set: bool,
    problem: Option<String>,
}

struct KeyStatusCache {
    epoch: u64,
    entries: BTreeMap<String, CachedKeyStatus>,
}

impl KeyStatusCache {
    const fn new() -> Self {
        Self {
            epoch: 0,
            entries: BTreeMap::new(),
        }
    }

    fn get(
        &mut self,
        account: &str,
        epoch: u64,
        revision: u64,
        now: Instant,
    ) -> Option<(bool, Option<String>)> {
        if epoch > self.epoch {
            self.epoch = epoch;
            self.entries.clear();
            return None;
        }
        if epoch < self.epoch {
            return None;
        }
        let entry = self.entries.get(account)?;
        (entry.revision == revision && now.saturating_duration_since(entry.at) < crate::KEY_RECHECK)
            .then(|| (entry.key_set, entry.problem.clone()))
    }

    fn insert(
        &mut self,
        account: &str,
        epoch: u64,
        revision: u64,
        now: Instant,
        value: (bool, Option<String>),
    ) {
        if epoch < self.epoch {
            return;
        }
        if epoch > self.epoch {
            self.epoch = epoch;
            self.entries.clear();
        }
        if self.entries.len() >= KEY_STATUS_CACHE_LIMIT && !self.entries.contains_key(account) {
            self.entries
                .retain(|_, entry| now.saturating_duration_since(entry.at) < crate::KEY_RECHECK);
            if self.entries.len() >= KEY_STATUS_CACHE_LIMIT
                && let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            account.to_string(),
            CachedKeyStatus {
                at: now,
                revision,
                key_set: value.0,
                problem: value.1,
            },
        );
    }
}

pub(crate) fn current_key_epoch() -> u64 {
    let mut checked = crate::KEY_CHECKED.lock();
    let map = checked.get_or_insert_with(HashMap::new);
    if let Some((_, Some(tag))) = map.get(KEY_EPOCH_SENTINEL)
        && let Ok(epoch) = tag.parse::<u64>()
    {
        return epoch;
    }
    let epoch = KEY_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
    map.insert(
        KEY_EPOCH_SENTINEL.to_string(),
        (Instant::now(), Some(epoch.to_string())),
    );
    epoch
}

/// Cached `(key_set, key_problem)` for an offline destination. Still calls
/// [`has_stream_key`] under `state` on a miss so legacy-key migration stays
/// serialized with destination changes (decision 26), and skips
/// [`key_problem`]'s `secret()` read off macOS where it always returns `None`.
fn offline_key_status(state: &State, account: &str) -> (bool, Option<String>) {
    let epoch = current_key_epoch();
    let now = Instant::now();
    if let Some(cached) = KEY_STATUS_CACHE
        .lock()
        .get(account, epoch, state.revision, now)
    {
        return cached;
    }
    let value = match has_stream_key(state, account) {
        Ok(true) => (
            true,
            if cfg!(target_os = "macos") {
                key_problem(account)
            } else {
                None
            },
        ),
        Err(_) if cfg!(target_os = "macos") => {
            (false, Some(crate::KEYCHAIN_UNAVAILABLE.to_owned()))
        }
        _ => (false, None),
    };
    KEY_STATUS_CACHE.lock().insert(
        account,
        epoch,
        state.revision,
        Instant::now(),
        value.clone(),
    );
    value
}

/// Every main-canvas destination's status (see [`canvas_statuses`]).
pub(crate) fn stream_statuses(state: &State) -> Vec<StreamStatus> {
    canvas_statuses(state, CanvasId::Main)
}

/// Offline key/destination status for every canvas's stream destinations on an
/// arbitrary `setup` (used by `doctor` so it agrees with `overview` and
/// `stream_start`).
pub(crate) fn stream_statuses_for_setup(
    state: &State,
    setup: &isocast_protocol::Setup,
) -> Vec<StreamStatus> {
    let mut out = Vec::new();
    let from_env = std::env::var(KEY_ENV).is_ok_and(|key| !key.trim().is_empty());
    for canvas in setup.canvas_ids() {
        let Some(settings) = setup.stream_of(canvas) else {
            continue;
        };
        for destination in settings.resolve_canvas(canvas) {
            let account = &destination.key_account;
            let (key_set, problem) = if from_env {
                (true, None)
            } else {
                offline_key_status(state, account)
            };
            let mut status = StreamStatus::offline_destination(&destination, key_set);
            status.canvas = canvas;
            status.key_problem = problem;
            out.push(status);
        }
    }
    out
}

/// Every destination's status on `canvas`, the main one first: the
/// running (or ended) stream's own, else the live setup's destination,
/// offline. A stream still running for a destination the setup no longer
/// has comes last.
pub(crate) fn canvas_statuses(state: &State, canvas: CanvasId) -> Vec<StreamStatus> {
    let mut out = Vec::new();
    let from_env = std::env::var(KEY_ENV).is_ok_and(|key| !key.trim().is_empty());
    if let Some(settings) = canvas_stream_settings(state, canvas) {
        for destination in settings.resolve_canvas(canvas) {
            let key = slot(canvas, &destination.id);
            let known = state
                .streams
                .iter()
                .find(|(other, _)| *other == key)
                .map(|(other, output)| slot_status(other, output));
            if let Some(mut status) = known.clone().filter(StreamStatus::is_active) {
                status.enabled = destination.enabled;
                out.push(status);
                continue;
            }
            // An ended stream keeps its state, error and counts, but the
            // service, server and key are the setup's: what a new stream
            // would use (#59).
            let account = &destination.key_account;
            let (key_set, problem) = if from_env {
                (true, None)
            } else {
                offline_key_status(state, account)
            };
            let mut offline = StreamStatus::offline_destination(&destination, key_set);
            offline.canvas = canvas;
            let mut status = match known {
                Some(ended) => StreamStatus {
                    service: offline.service,
                    server: offline.server,
                    enabled: offline.enabled,
                    key_set,
                    key_problem: None,
                    ..ended
                },
                None => offline,
            };
            status.key_problem = problem;
            out.push(status);
        }
    }
    for (key, output) in &state.streams {
        let (other, id) = slot_canvas(key);
        if other == canvas && !out.iter().any(|status| status.id == id) {
            out.push(slot_status(key, output));
        }
    }
    out
}

/// What `status.stream` says, given `stream_statuses(state)`: the main
/// destination's status (or, with no `[stream]` left in the setup, the first
/// stream still known).
pub(crate) fn stream_status(statuses: &[StreamStatus]) -> Option<StreamStatus> {
    statuses
        .iter()
        .find(|status| status.id == MAIN_DESTINATION)
        .or_else(|| statuses.first())
        .cloned()
}

impl State {
    /// A stream is running (or reconnecting) to any destination, so the
    /// engine is needed.
    pub(crate) fn streaming(&self) -> bool {
        self.streams.iter().any(|(_, output)| output.is_active())
    }

    /// A canvas other than the main one streams, the first such.
    pub(crate) fn streaming_canvas(&self) -> Option<CanvasId> {
        self.streams
            .iter()
            .find(|(key, output)| !slot_canvas(key).0.is_main() && output.is_active())
            .map(|(key, _)| slot_canvas(key).0)
    }

    /// Any canvas other than the main one streams.
    pub(crate) fn streaming_extra(&self) -> bool {
        self.streaming_canvas().is_some()
    }

    /// A stream of `canvas` is running (or reconnecting).
    pub(crate) fn streaming_on(&self, canvas: CanvasId) -> bool {
        self.streams
            .iter()
            .any(|(key, output)| slot_canvas(key).0 == canvas && output.is_active())
    }

    /// An active stream on any canvas has reached `StreamState::Live` (flipped
    /// atomically with `output_run` / `stream_starts` under `state`).
    pub(crate) fn streaming_started(&self) -> bool {
        self.streams
            .iter()
            .any(|(key, output)| output.is_active() && self.stream_reported.is_cue_started(key))
    }

    /// An active stream on `canvas` has reached `StreamState::Live`.
    pub(crate) fn streaming_started_on(&self, canvas: CanvasId) -> bool {
        self.streams.iter().any(|(key, output)| {
            slot_canvas(key).0 == canvas
                && output.is_active()
                && self.stream_reported.is_cue_started(key)
        })
    }

    /// Advance cue-binding counters the first time an installed, still-active
    /// stream generation reaches `StreamState::Live`. Destinations from the
    /// same `stream_start` batch share one bump while the canvas stays live.
    fn note_stream_live(&mut self, canvas: CanvasId, slot_id: &str, generation: u64) -> bool {
        if self.stream_reported.is_cue_started_gen(slot_id, generation) {
            return true;
        }
        if !self
            .streams
            .iter()
            .any(|(key, output)| key == slot_id && output.is_active())
        {
            return false;
        }
        let Some(batch) = self.stream_reported.pending_cue_batch(slot_id, generation) else {
            return false;
        };
        let show = self.cue_show();
        let was_started_on_canvas = self.streaming_started_on(canvas);
        self.stream_reported.mark_cue_started(slot_id, generation);
        let already_counted = batch.swap(true, Ordering::Relaxed);
        self.output_run = show;
        if !already_counted || !was_started_on_canvas {
            *self.stream_starts.entry(canvas).or_default() += 1;
        }
        true
    }

    fn note_stream_live_current(&mut self, canvas: CanvasId, slot_id: &str) {
        if let Some(generation) = self.stream_reported.cue_slot_generation(slot_id) {
            self.note_stream_live(canvas, slot_id, generation);
        }
    }
}

impl Daemon {
    fn stream_start_gate(&self, state: &State) -> Option<RpcError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Some(wrong("the daemon is shutting down"));
        }
        if state.tuning {
            return Some(wrong("wait for tune to finish before starting a stream"));
        }
        if isocast_engine::Platform::retiring_video(crate::native()) {
            return Some(wrong("wait for GPU recovery before starting a stream"));
        }
        None
    }

    fn stream_start_block(
        &self,
        state: &State,
        canvas: CanvasId,
        token: &StopToken,
        engine: &Arc<dyn LiveEngine>,
    ) -> Option<RpcError> {
        if let Some(err) = self.stream_start_gate(state) {
            return Some(err);
        }
        if state.stream_reported.is_canvas_cancelled(token) {
            return Some(failed("the stream was stopped before it went live"));
        }
        if !same_engine(state, engine) {
            return Some(wrong(
                "the live engine stopped before the stream could start",
            ));
        }
        engine
            .canvas_stopped(canvas)
            .map(|reason| canvas_stopped_error(canvas, &reason))
    }

    fn discard_streams(&self, discarded: Vec<(String, u64, Stream)>) {
        if discarded.is_empty() {
            return;
        }
        let mut gens = Vec::with_capacity(discarded.len());
        thread::scope(|scope| {
            let handles: Vec<_> = discarded
                .into_iter()
                .map(|(slot_id, generation, stream)| {
                    gens.push((slot_id, generation));
                    scope.spawn(move || stream.stop())
                })
                .collect();
            for handle in handles {
                let _ = handle.join();
            }
        });
        let mut flush_seq = 0u64;
        for (slot_id, generation) in gens {
            flush_seq = flush_seq.max(self.clear_live_stream(&slot_id, generation));
        }
        if flush_seq > 0 {
            self.flush_live_streams(flush_seq);
        }
    }

    fn open_stream_destination(
        self: &Arc<Self>,
        engine: &Arc<dyn LiveEngine>,
        canvas: CanvasId,
        destination: &Destination,
        slot_id: &str,
        generation: u64,
        key: String,
    ) -> anyhow::Result<Stream> {
        let daemon = Arc::downgrade(self);
        let attributed = slot_id.to_string();
        let last_vod = parking_lot::Mutex::new(None);
        let cue_noted = AtomicBool::new(false);
        let on_change: OnChange = Box::new(move |status| {
            if let Some(daemon) = daemon.upgrade() {
                let mut stream = status.clone();
                stream.canvas = canvas;
                match stream.state {
                    StreamState::Live => {
                        daemon.record_live_stream(&attributed, generation, &stream);
                        // Called after `record_live_stream` drops `live_streams`
                        // to preserve the `state` -> `live_streams` lock order.
                        if !cue_noted.load(Ordering::Relaxed)
                            && daemon.note_stream_cue_live(canvas, &attributed, generation)
                        {
                            cue_noted.store(true, Ordering::Relaxed);
                        }
                    }
                    StreamState::Reconnecting => {
                        daemon.mark_reconnecting_live_stream(&attributed, generation);
                        daemon.show_log.record_stream(generation, &stream);
                    }
                    StreamState::Offline | StreamState::Failed => {
                        daemon.clear_live_stream(&attributed, generation);
                        daemon.show_log.record_stream(generation, &stream);
                    }
                    StreamState::Connecting => {}
                }
                let by = daemon.stream_by.lock().get(&attributed).cloned().flatten();
                let changed = {
                    let mut last = last_vod.lock();
                    let changed = *last != stream.vod_warning;
                    *last = stream.vod_warning.clone();
                    changed
                };
                if changed && let Some(warning) = &stream.vod_warning {
                    daemon.publish(Event::Warning {
                        message: format!("{attributed}: {warning}"),
                    });
                }
                daemon.publish(Event::Stream { stream, by });
            }
        });
        let daemon_for_peer = Arc::downgrade(self);
        let own_slot = slot_id.to_string();
        let peer_active: PeerActive = Arc::new(move || {
            let Some(daemon) = daemon_for_peer.upgrade() else {
                return false;
            };
            let state = daemon.state.read();
            state.stream_reported.has_other_starting(&own_slot)
                || state.streams.iter().any(|(other, output)| {
                    other != &own_slot
                        && matches!(output.state(), StreamState::Live | StreamState::Connecting)
                })
        });
        engine.stream_canvas_with_peers(
            canvas,
            &destination.id,
            destination.settings.clone(),
            key,
            on_change,
            Some(peer_active),
        )
    }

    /// Start streaming the live engine's program to the live setup's
    /// enabled destinations (or `only` those), starting the engine if
    /// needed. Destinations already streaming are left alone.
    pub(crate) fn stream_start(
        self: &Arc<Self>,
        params: StreamStartParams,
    ) -> Result<Streaming, RpcError> {
        let canvas = params.canvas;
        let caller_by = crate::callers::by();
        let stop_deadline = Instant::now() + STREAM_START_TIMEOUT;
        let (
            starting,
            keys,
            slot_ids,
            token,
            start_id,
            key_epoch,
            revision,
            was_recording,
            capacity,
        ) = loop {
            let mut state = self.state.lock();
            if let Some(err) = self.stream_start_gate(&state) {
                return Err(err);
            }
            let settings = require_canvas_settings(&state, canvas)?;
            let chosen = choose(&settings, canvas, &params.only)?;
            // This canvas's destinations already streaming or starting, by id.
            let mut busy = active_ids(&state, canvas);
            for destination in &chosen {
                if state
                    .stream_reported
                    .is_starting(&slot(canvas, &destination.id))
                    && !busy.contains(&destination.id)
                {
                    busy.push(destination.id.clone());
                }
            }
            let starting: Vec<Destination> = chosen
                .into_iter()
                .filter(|d| !busy.contains(&d.id))
                .collect();
            if starting.is_empty() {
                return Err(wrong(format!(
                    "already streaming {}to {}; stop it first (`isocast stream stop{}`, or call \
                     `stream_stop`)",
                    canvas_words(canvas),
                    busy.join(", "),
                    canvas_flag(canvas),
                )));
            }
            let slot_ids: Vec<String> = starting.iter().map(|d| slot(canvas, &d.id)).collect();
            let waits = state.stream_reported.stopping_waits(&slot_ids);
            if !waits.is_empty() {
                let wait_token = state.stream_reported.stop_token(canvas, &slot_ids);
                drop(state);
                for wait in waits {
                    wait.wait_until(stop_deadline, &self.shutting_down)?;
                }
                let all_cancelled = {
                    let state = self.state.read();
                    slot_ids
                        .iter()
                        .all(|s| state.stream_reported.is_slot_cancelled(s, &wait_token))
                };
                if all_cancelled {
                    return Err(failed("the stream was stopped before it went live"));
                }
                continue;
            }
            // Every destination must be ready before any starts: nothing
            // half-starts on a setup problem.
            let key_epoch = current_key_epoch();
            let keys = resolve_destination_keys(&state, canvas, &starting)?;
            let revision = state.revision;
            let was_recording = state.session.is_some();
            let capacity = prepare_stream_capacity(&state, canvas, &starting);
            let token = state.stream_reported.stop_token(canvas, &slot_ids);
            let start_id = state.stream_reported.reserve_starting(&slot_ids);
            // Capacity, engine start and encoder init happen outside the lock;
            // until the streams are in `state`, this keeps the engine alive.
            state.streams_starting += 1;
            break (
                starting,
                keys,
                slot_ids,
                token,
                start_id,
                key_epoch,
                revision,
                was_recording,
                capacity,
            );
        };
        let mut guard = StartingGuard {
            daemon: self,
            start_id,
            slots: slot_ids.clone(),
            active: true,
        };
        if let Some(check) = capacity {
            check.run(canvas, &starting)?;
        }
        for (destination, key) in starting.iter().zip(&keys) {
            isocast_diagnostics::redact::remember_secret(
                key_service(),
                &destination.key_account,
                key,
            );
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(wrong("the daemon is shutting down"));
        }
        let engine = self.ensure_engine()?;
        let mut cancelled_any = false;
        let (pairs, recheck_capacity, refreshed_keys) = {
            let mut state = self.state.lock();
            if let Some(err) = self.stream_start_block(&state, canvas, &token, &engine) {
                guard.finish(&mut state);
                return Err(err);
            }
            let changed = state.revision != revision || current_key_epoch() != key_epoch;
            let pairs: Vec<(Destination, String)> = if changed {
                let settings = match require_canvas_settings(&state, canvas) {
                    Ok(settings) => settings,
                    Err(err) => {
                        guard.finish(&mut state);
                        return Err(err);
                    }
                };
                let chosen = match choose(&settings, canvas, &params.only) {
                    Ok(chosen) => chosen,
                    Err(err) => {
                        guard.finish(&mut state);
                        return Err(err);
                    }
                };
                let mut fresh = Vec::new();
                for destination in chosen {
                    let slot_id = slot(canvas, &destination.id);
                    if !slot_ids.contains(&slot_id) {
                        continue;
                    }
                    if state.stream_reported.is_slot_cancelled(&slot_id, &token) {
                        cancelled_any = true;
                        continue;
                    }
                    if state
                        .streams
                        .iter()
                        .any(|(other, output)| *other == slot_id && output.is_active())
                    {
                        continue;
                    }
                    fresh.push(destination);
                }
                if fresh.is_empty() {
                    guard.finish(&mut state);
                    return Err(if cancelled_any {
                        failed("the stream was stopped before it went live")
                    } else {
                        wrong("the stream destination changed before it could start; try again")
                    });
                }
                let fresh_keys = match resolve_destination_keys(&state, canvas, &fresh) {
                    Ok(keys) => keys,
                    Err(err) => {
                        guard.finish(&mut state);
                        return Err(err);
                    }
                };
                fresh.into_iter().zip(fresh_keys).collect()
            } else {
                let mut kept = Vec::new();
                for (destination, key) in starting.into_iter().zip(keys) {
                    let slot_id = slot(canvas, &destination.id);
                    if state.stream_reported.is_slot_cancelled(&slot_id, &token) {
                        cancelled_any = true;
                        continue;
                    }
                    if state
                        .streams
                        .iter()
                        .any(|(other, output)| *other == slot_id && output.is_active())
                    {
                        continue;
                    }
                    kept.push((destination, key));
                }
                if kept.is_empty() {
                    guard.finish(&mut state);
                    return Err(if cancelled_any {
                        failed("the stream was stopped before it went live")
                    } else {
                        wrong("already streaming to every destination asked for; stop it first")
                    });
                }
                kept
            };
            let dropped_slots: Vec<String> = slot_ids
                .iter()
                .filter(|s| !pairs.iter().any(|(d, _)| slot(canvas, &d.id) == **s))
                .cloned()
                .collect();
            if !dropped_slots.is_empty() {
                state
                    .stream_reported
                    .release_starting(start_id, &dropped_slots);
            }
            let recheck = (state.revision != revision || state.session.is_some() != was_recording)
                .then(|| {
                    let dests: Vec<Destination> = pairs.iter().map(|(d, _)| d.clone()).collect();
                    prepare_stream_capacity(&state, canvas, &dests).map(|check| (check, dests))
                })
                .flatten();
            (pairs, recheck, changed)
        };
        if refreshed_keys {
            for (destination, key) in &pairs {
                isocast_diagnostics::redact::remember_secret(
                    key_service(),
                    &destination.key_account,
                    key,
                );
            }
        }
        if let Some((check, dests)) = recheck_capacity {
            check.run(canvas, &dests)?;
        }
        let mut opened = Vec::new();
        let mut abort = None;
        for (destination, key) in pairs {
            let slot_id = slot(canvas, &destination.id);
            let generation = {
                let state = self.state.lock();
                if let Some(err) = self.stream_start_block(&state, canvas, &token, &engine) {
                    abort = Some(err);
                    break;
                }
                if state.stream_reported.is_slot_cancelled(&slot_id, &token) {
                    cancelled_any = true;
                    continue;
                }
                if state
                    .streams
                    .iter()
                    .any(|(other, output)| *other == slot_id && output.is_active())
                {
                    continue;
                }
                self.stream_by
                    .lock()
                    .insert(slot_id.clone(), caller_by.clone());
                self.register_live_stream_generation(&slot_id)
            };
            let made = self.open_stream_destination(
                &engine,
                canvas,
                &destination,
                &slot_id,
                generation,
                key,
            );
            opened.push((destination, slot_id, generation, made));
        }
        if let Some(err) = abort {
            let discarded = opened
                .into_iter()
                .filter_map(|(_, slot_id, generation, made)| {
                    made.ok().map(|stream| (slot_id, generation, stream))
                })
                .collect();
            self.discard_streams(discarded);
            drop(guard);
            return Err(err);
        }
        // Hold superseded outputs outside `state` so dropping a finished
        // `Stream` (which joins its sender thread) never happens under the
        // daemon state lock (the sender may acquire `state.read()` for
        // `PeerActive`).
        let mut replaced: Vec<Output> = Vec::new();
        let mut discarded = Vec::new();
        let mut failed_events = Vec::new();
        let (started, started_gens, discard_stop) = {
            let mut state = self.state.lock();
            if let Some(err) = self.stream_start_block(&state, canvas, &token, &engine) {
                drop(state);
                let discarded = opened
                    .into_iter()
                    .filter_map(|(_, slot_id, generation, made)| {
                        made.ok().map(|stream| (slot_id, generation, stream))
                    })
                    .collect();
                self.discard_streams(discarded);
                drop(guard);
                return Err(err);
            }
            let cue_batch = Arc::new(AtomicBool::new(false));
            let mut started = Vec::new();
            let mut started_gens = Vec::new();
            for (destination, slot_id, generation, made) in opened {
                if state.stream_reported.is_slot_cancelled(&slot_id, &token) {
                    cancelled_any = true;
                    if let Ok(stream) = made {
                        discarded.push((slot_id, generation, stream));
                    }
                    continue;
                }
                if state
                    .streams
                    .iter()
                    .any(|(other, output)| *other == slot_id && output.is_active())
                {
                    if let Ok(stream) = made {
                        discarded.push((slot_id, generation, stream));
                    }
                    continue;
                }
                replaced.extend(take_slot(&mut state.streams, &slot_id));
                state.stream_reported.remove(&slot_id);
                let output = match made {
                    Ok(stream) => {
                        let daemon = Arc::downgrade(self);
                        let clock_id = slot_id.clone();
                        stream.on_media_base(Box::new(move |base| {
                            if let Some(daemon) = daemon.upgrade() {
                                daemon
                                    .show_log
                                    .record_stream_media_base(&clock_id, generation, base);
                            }
                        }));
                        Output::Running(stream)
                    }
                    Err(err) => {
                        let mut status = StreamStatus::offline_destination(&destination, true);
                        status.canvas = canvas;
                        status.state = StreamState::Failed;
                        status.last_error = Some(format!("{err:#}"));
                        failed_events.push(status.clone());
                        Output::Failed(Box::new(status))
                    }
                };
                let running_live =
                    matches!(output, Output::Running(_)).then(|| output.has_been_live());
                state.streams.push((slot_id.clone(), output));
                if let Some(already_live) = running_live {
                    state.stream_reported.install_cue_slot(
                        slot_id.clone(),
                        generation,
                        cue_batch.clone(),
                    );
                    started_gens.push((slot_id.clone(), generation));
                    if already_live {
                        state.note_stream_live(canvas, &slot_id, generation);
                    }
                }
                started.push(slot_id);
            }
            let canvases = state
                .setup
                .as_ref()
                .map(|setup| setup.canvas_ids())
                .unwrap_or_else(|| vec![CanvasId::Main]);
            let orders: Vec<Vec<String>> = canvases
                .iter()
                .map(|&canvas| {
                    canvas_stream_settings(&state, canvas)
                        .map(|s| s.destination_ids())
                        .unwrap_or_default()
                })
                .collect();
            state.streams.sort_by_key(|(key, _)| {
                let (other, id) = slot_canvas(key);
                let place = canvases
                    .iter()
                    .position(|c| *c == other)
                    .unwrap_or(usize::MAX);
                let order = orders.get(place).map_or(&[][..], |o| &o[..]);
                (
                    place,
                    order.iter().position(|o| o == id).unwrap_or(usize::MAX),
                )
            });
            guard.finish(&mut state);
            let discard_stop = (!discarded.is_empty()).then(|| {
                let slots: Vec<String> = discarded.iter().map(|(s, _, _)| s.clone()).collect();
                let wait = state.stream_reported.begin_stopping(&slots);
                (slots, wait)
            });
            (started, started_gens, discard_stop)
        };
        let discard_guard = discard_stop.map(|(slots, wait)| StoppingGuard {
            daemon: self,
            slots,
            wait,
        });
        drop(replaced);
        for status in failed_events {
            self.publish(Event::Stream {
                stream: status,
                by: caller_by.clone(),
            });
        }
        if discard_guard.is_some() {
            self.discard_streams(discarded);
            drop(discard_guard);
        }
        if started.is_empty() {
            return Err(if cancelled_any {
                failed("the stream was stopped before it went live")
            } else {
                wrong("already streaming to every destination asked for; stop it first")
            });
        }
        let deadline = Instant::now() + STREAM_START_TIMEOUT;
        let finals = loop {
            let state = self.state.read();
            let statuses: Vec<StreamStatus> = started
                .iter()
                .filter(|key| !state.stream_reported.is_slot_cancelled(key, &token))
                .filter_map(|key| {
                    state
                        .streams
                        .iter()
                        .find(|(other, _)| other == key)
                        .map(|(other, output)| slot_status(other, output))
                })
                .collect();
            drop(state);
            if statuses.is_empty() {
                return Err(failed("the stream was stopped before it went live"));
            }
            let connecting = statuses
                .iter()
                .any(|status| status.state == StreamState::Connecting);
            if !connecting || Instant::now() >= deadline {
                break statuses;
            }
            thread::sleep(Duration::from_millis(20));
        };
        // If no destination on any canvas is live or still connecting, any
        // newly-started destination that only entered Reconnecting while a
        // sibling was Connecting should fail now instead of retrying alone.
        let finals = {
            let state = self.state.read();
            let any_live_or_connecting = state.streams.iter().any(|(_, output)| {
                matches!(output.state(), StreamState::Live | StreamState::Connecting)
            });
            if !any_live_or_connecting {
                let mut failed_initial = false;
                for key in &started {
                    if state.stream_reported.is_slot_cancelled(key, &token) {
                        continue;
                    }
                    if let Some((_, Output::Running(stream))) =
                        state.streams.iter().find(|(other, _)| other == key)
                        && !stream.has_been_live()
                        && stream.governor_state() == StreamState::Reconnecting
                    {
                        let why = stream
                            .status()
                            .last_error
                            .unwrap_or_else(|| "could not connect to the stream server".into());
                        stream.fail(why);
                        failed_initial = true;
                    }
                }
                if failed_initial {
                    started
                        .iter()
                        .filter(|key| !state.stream_reported.is_slot_cancelled(key, &token))
                        .filter_map(|key| {
                            state
                                .streams
                                .iter()
                                .find(|(other, _)| other == key)
                                .map(|(other, output)| slot_status(other, output))
                        })
                        .collect()
                } else {
                    finals
                }
            } else {
                finals
            }
        };
        let ended = |status: &StreamStatus| {
            matches!(status.state, StreamState::Failed | StreamState::Offline)
        };
        if finals.iter().all(ended) {
            let why = |status: &StreamStatus| {
                status
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "the stream stopped".into())
            };
            return Err(failed(match finals.as_slice() {
                [only] => why(only),
                all => format!(
                    "no destination went live: {}",
                    all.iter()
                        .map(|status| format!("{}: {}", status.id, why(status)))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            }));
        }
        // Synchronize cue-binding counters before returning in case polling
        // observed `Live` before the sender's `on_change` acquired `state`.
        if !started_gens.is_empty() {
            let mut state = self.state.lock();
            for (key, generation) in &started_gens {
                if state
                    .streams
                    .iter()
                    .any(|(other, output)| other == key && output.has_been_live())
                {
                    state.note_stream_live(canvas, key, *generation);
                }
            }
        }
        // A new stream start clears any prior engine-crash stream notice.
        self.interrupted_streams.lock().clear();
        let mut failed_ids = Vec::new();
        let mut notes = Vec::new();
        let mut warnings = Vec::new();
        let (destinations, on_air_notes, setup, silent) = {
            let state = self.state.read();
            for status in &finals {
                let slot_id = slot(canvas, &status.id);
                let what = label(&state, &slot_id);
                if status.state == StreamState::Failed {
                    let why = status
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "the stream failed to start".into());
                    failed_ids.push(status.id.clone());
                    notes.push(format!("{what} failed: {why}"));
                    // Only the immediate caller gets transport details. A
                    // warning is broadcast and can live in a saved show.
                    warnings.push(format!(
                        "the stream to {slot_id} failed to start: stream_failed"
                    ));
                } else if status.state == StreamState::Reconnecting {
                    let why = status
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "connection error".into());
                    notes.push(format!(
                        "{what} could not connect yet and is reconnecting: {why}"
                    ));
                }
            }
            let destinations = canvas_statuses(&state, canvas);
            let on_air = match &state.setup {
                Some(setup) => {
                    let scene = if canvas.is_main() {
                        state.scene.as_deref()
                    } else {
                        state
                            .setup
                            .as_ref()
                            .and_then(|s| s.extra_canvas(canvas))
                            .and_then(|extra| {
                                if extra.follow_main {
                                    state.scene.as_deref()
                                } else {
                                    state
                                        .canvas_scenes
                                        .get(&canvas)
                                        .map(String::as_str)
                                        .or(state.scene.as_deref())
                                }
                            })
                    };
                    let info = engine.info();
                    on_air_stream_notes(setup, canvas, scene, &info.sources)
                }
                None => Vec::new(),
            };
            let silent = engine.silent_sources();
            (destinations, on_air, state.setup.clone(), silent)
        };
        if self.cover.on() {
            notes.push("the program is covered, so viewers don't see the scene yet".into());
        } else {
            notes.extend(on_air_notes);
        }
        if let Some(setup) = &setup {
            notes.extend(crate::agent::stream_readiness_notes(
                setup,
                &silent,
                &destinations,
            ));
        }
        for message in warnings {
            self.publish(Event::Warning { message });
        }
        let first = finals
            .iter()
            .find(|status| status.id == MAIN_DESTINATION)
            .unwrap_or(&finals[0])
            .clone();
        Ok(Streaming {
            stream: first,
            destinations,
            failed: failed_ids,
            notes,
        })
    }

    /// Stop streaming to every destination (or `only` those); the others
    /// keep going.
    pub(crate) fn stream_stop(&self, params: StreamStartParams) -> Result<Streaming, RpcError> {
        let canvas = params.canvas;
        let mut stopping = Vec::new();
        let mut state = self.state.lock();
        self.claim_cue(&state)?;
        // This canvas's streams, by destination id; the other canvas's are
        // left alone.
        let mine = |key: &str| {
            let (other, id) = slot_canvas(key);
            (other == canvas).then(|| id.to_string())
        };
        if !params.only.is_empty() {
            let known: Vec<String> = canvas_stream_settings(&state, canvas)
                .map(|s| s.destination_ids())
                .unwrap_or_default()
                .into_iter()
                .chain(state.streams.iter().filter_map(|(key, _)| mine(key)))
                .collect();
            for id in &params.only {
                if !known.contains(id) {
                    return Err(invalid(format!(
                        "only: no destination {id:?}; destinations: {}",
                        known.join(", ")
                    )));
                }
            }
        }
        let wanted = |key: &str| {
            mine(key).is_some_and(|id| params.only.is_empty() || params.only.contains(&id))
        };
        let cancelled_starting = state.stream_reported.starting.keys().any(|key| wanted(key));
        let stopping_keys: Vec<String> = state
            .stream_reported
            .stopping
            .keys()
            .filter(|key| wanted(key))
            .cloned()
            .collect();
        let already_stopping = state.stream_reported.stopping_waits(&stopping_keys);
        state.stream_reported.bump_stop(canvas, &params.only);
        // Their slots.
        let active: Vec<String> = state
            .streams
            .iter()
            .filter(|(key, output)| wanted(key) && output.is_active())
            .map(|(key, _)| key.clone())
            .collect();
        if active.is_empty() {
            let waited_stopping = !already_stopping.is_empty();
            if waited_stopping {
                drop(state);
                let deadline = Instant::now() + STREAM_START_TIMEOUT;
                for wait in already_stopping {
                    let _ = wait.wait_until(deadline, &self.shutting_down);
                }
                state = self.state.lock();
            }
            // A contained canvas failure, an in-flight start cancelled above,
            // or a concurrent stop already satisfied this stop.
            if cancelled_starting || waited_stopping || !canvas.is_main() {
                let destinations = canvas_statuses(&state, canvas);
                if let Some(stream) = destinations
                    .iter()
                    .find(|s| params.only.is_empty() || params.only.contains(&s.id))
                    .cloned()
                {
                    return Ok(Streaming {
                        stream,
                        destinations,
                        failed: Vec::new(),
                        notes: Vec::new(),
                    });
                }
            }
            // A stream that failed stays in the status until the next
            // start; say so rather than only "not streaming".
            let several = state
                .streams
                .iter()
                .filter(|(key, _)| mine(key).is_some())
                .count()
                > 1;
            let failures: Vec<String> = state
                .streams
                .iter()
                .filter(|(key, _)| wanted(key))
                .map(|(key, output)| (slot_canvas(key).1, output.status()))
                .filter(|(_, status)| status.state == StreamState::Failed)
                .map(|(id, status)| {
                    let why = status.last_error.as_deref().unwrap_or("no reason given");
                    if several {
                        format!("{id}: {why}")
                    } else {
                        why.to_string()
                    }
                })
                .collect();
            let what = canvas_words(canvas);
            let message = if failures.is_empty() {
                match params.only.as_slice() {
                    [] => format!(
                        "not streaming{}",
                        match canvas {
                            CanvasId::Main => String::new(),
                            CanvasId::Vertical => " the vertical canvas".into(),
                            other => format!(" canvas {other:?}"),
                        }
                    ),
                    only => format!("not streaming {what}to {}", only.join(", ")),
                }
            } else {
                format!(
                    "not streaming: the {what}stream already failed ({})",
                    failures.join("; ")
                )
            };
            return Err(wrong(message));
        }
        for id in &active {
            if state
                .streams
                .iter()
                .any(|(other, output)| other == id && output.has_been_live())
            {
                state.note_stream_live_current(canvas, id);
            }
        }
        let mut kept = Vec::new();
        for (id, output) in std::mem::take(&mut state.streams) {
            match output {
                Output::Running(stream) if active.contains(&id) => stopping.push((id, stream)),
                output => kept.push((id, output)),
            }
        }
        state.streams = kept;
        for (id, _) in &stopping {
            state.stream_reported.remove_cue_slot(id);
        }
        let stopped_gens: Vec<(String, Option<u64>)> = stopping
            .iter()
            .map(|(slot, stream)| {
                let generation = self.live_streams.lock().current_generation(slot);
                // Once state is released, show_get can only sample the
                // replacement. Preserve this run's progress until Stop returns.
                if let Some(generation) = generation
                    && stream.has_been_live()
                {
                    self.show_log
                        .record_stream_stopping(slot, generation, &stream.status());
                }
                (slot.clone(), generation)
            })
            .collect();
        {
            let by = crate::callers::by();
            let mut stream_by = self.stream_by.lock();
            for (slot, _) in &stopping {
                stream_by.insert(slot.clone(), by.clone());
            }
        }
        let stopping_slots: Vec<String> = stopping.iter().map(|(slot, _)| slot.clone()).collect();
        let stop_wait = state.stream_reported.begin_stopping(&stopping_slots);
        drop(state);
        let stopping_guard = StoppingGuard {
            daemon: self,
            slots: stopping_slots,
            wait: stop_wait,
        };
        self.mic_watch_sync();
        // Each says goodbye to its server at once, rather than one after
        // another's grace period.
        let finals: Vec<StreamStatus> = thread::scope(|scope| {
            let handles: Vec<_> = stopping
                .into_iter()
                .map(|(_, stream)| scope.spawn(move || stream.stop()))
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .map(|mut status| {
                    status.canvas = canvas;
                    status
                })
                .collect()
        });
        let mut flush_seq = 0u64;
        for (slot_id, generation) in &stopped_gens {
            if let Some(generation) = generation {
                flush_seq = flush_seq.max(self.clear_live_stream(slot_id, *generation));
            }
        }
        if flush_seq > 0 {
            self.flush_live_streams(flush_seq);
        }
        drop(stopping_guard);
        if !already_stopping.is_empty() {
            let deadline = Instant::now() + STREAM_START_TIMEOUT;
            for wait in already_stopping {
                let _ = wait.wait_until(deadline, &self.shutting_down);
            }
        }
        let mut destinations = canvas_statuses(&self.state.read(), canvas);
        // The stopped ones as they ended (their offline status from the
        // setup loses the counters).
        for status in &finals {
            match destinations.iter_mut().find(|d| d.id == status.id) {
                Some(slot) => {
                    let enabled = slot.enabled;
                    *slot = StreamStatus {
                        enabled,
                        ..status.clone()
                    };
                }
                None => destinations.push(status.clone()),
            }
        }
        let first = finals
            .iter()
            .find(|status| status.id == MAIN_DESTINATION)
            .or(finals.first())
            .cloned()
            .ok_or_else(|| failed("the stream stopped without a status"))?;
        Ok(Streaming {
            stream: first,
            destinations,
            failed: Vec::new(),
            notes: Vec::new(),
        })
    }

    /// Fail every running stream (the program stopped coming).
    pub(crate) fn fail_streams(&self, why: &str) {
        for (_, output) in &self.state.read().streams {
            if let Output::Running(stream) = output {
                stream.fail(why.to_string());
            }
        }
    }

    /// End `canvas`'s streams (and only those) with a failure, for
    /// example when only that canvas's compositor failed (#96).
    pub(crate) fn fail_canvas_streams(&self, canvas: CanvasId, why: &str) {
        for (key, output) in &self.state.read().streams {
            if slot_canvas(key).0 == canvas
                && let Output::Running(stream) = output
            {
                stream.fail(why.to_string());
            }
        }
    }

    /// Warn about each destination's stream-only losses and sustained
    /// bitrate overshoot (once per episode), checked every second even
    /// when encoding/sending stalls.
    pub(crate) fn warn_stream_drops(&self) {
        let mut state = self.state.lock();
        let statuses: Vec<(String, StreamStatus)> = state
            .streams
            .iter()
            .filter_map(|(key, output)| match output {
                Output::Running(stream) => Some((key.clone(), stream.status())),
                _ => None,
            })
            .collect();
        let mut warnings = Vec::new();
        for (key, status) in statuses {
            let what = label(&state, &key);
            let (canvas, _) = slot_canvas(&key);
            let reported = state.stream_reported.entry(key.clone()).or_default();
            // While reconnecting, the stream's state events say why frames
            // go. That covers what was lost since the last look, and audio
            // dropped until the new connection's first keyframe.
            let back = status.reconnects != reported.reconnects;
            if status.state != StreamState::Live || back || reported.recovering {
                *reported = Reported {
                    frames: crate::diagnostics::DropWarnGate::from_total(status.dropped_frames),
                    audio: crate::diagnostics::DropWarnGate::from_total(status.audio_dropouts),
                    bitrate: false,
                    reconnects: status.reconnects,
                    recovering: back,
                };
                continue;
            }
            let now = Instant::now();
            let (delta, warn) = reported.frames.observe(status.dropped_frames, now, false);
            if let Some(new) = warn {
                warnings.push(format!(
                    "{what} dropped {} ({} so far, congestion {:.0}%); the program and \
                     recordings are unaffected",
                    counted(new, "frame"),
                    status.dropped_frames,
                    status.congestion * 100.0
                ));
            } else if delta > 0 {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "{what} dropped {} ({} so far, congestion {:.0}%)",
                    counted(delta, "frame"),
                    status.dropped_frames,
                    status.congestion * 100.0
                );
            }
            let (delta, warn) = reported.audio.observe(status.audio_dropouts, now, true);
            if let Some(new) = warn {
                warnings.push(format!(
                    "{what} dropped {} ({} so far); the stream encoder or connection could not \
                     keep up",
                    counted(new, "audio chunk"),
                    status.audio_dropouts,
                ));
            } else if delta > 0 {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "{what} dropped {} ({} so far)",
                    counted(delta, "audio chunk"),
                    status.audio_dropouts
                );
            }
            if let Some(warning) = &status.bitrate_warning
                && !reported.bitrate
            {
                warnings.push(if status.id == MAIN_DESTINATION && canvas.is_main() {
                    warning.clone()
                } else {
                    format!("{}{}: {warning}", canvas_words(canvas), status.id)
                });
            }
            reported.bitrate = status.bitrate_warning.is_some();
        }
        drop(state);
        for message in warnings {
            self.publish(Event::Warning { message });
        }
        self.touch_live_streams();
    }

    /// Add a destination to the live setup's `[stream]` (making it, as the
    /// main destination, if there is none).
    pub(crate) fn stream_destination_add(
        &self,
        params: StreamDestinationParams,
    ) -> Result<StreamDestinations, RpcError> {
        let Some(service) = params.service else {
            let ids: Vec<&str> = isocast_protocol::stream::STREAM_SERVICES
                .iter()
                .map(|s| s.id())
                .collect();
            return Err(invalid(format!(
                "service: a destination needs a service ({})",
                ids.join(", ")
            )));
        };
        if !params.clear.is_empty() {
            return Err(invalid(
                "clear: only `stream_destination_set` clears fields; leave them out instead",
            ));
        }
        let canvas = params.canvas;
        let (revision, mut setup) = self.live_setup()?;
        let section = stream_section(&mut setup, canvas)?;
        let id = match section.as_mut() {
            None => {
                if params
                    .id
                    .as_deref()
                    .is_some_and(|id| id != MAIN_DESTINATION)
                {
                    return Err(invalid(format!(
                        "id: the {}canvas has no stream yet, so its first destination is the \
                         {} section itself, id \"main\"; leave the id out",
                        canvas_words(canvas),
                        section_name(canvas),
                    )));
                }
                let mut stream: StreamSettings =
                    serde_json::from_value(serde_json::json!({ "service": service }))
                        .map_err(|err| failed(err.to_string()))?;
                stream.server = params.server.clone();
                stream.enabled = params.enabled.unwrap_or(true);
                if let Some(kbps) = params.video_bitrate_kbps {
                    stream.video_bitrate_kbps = kbps;
                }
                (stream.width, stream.height) = (params.width, params.height);
                stream.rate_control = params.rate_control;
                if let Some(seconds) = params.keyframe_interval_seconds {
                    stream.keyframe_interval_seconds = seconds;
                }
                if let Some(kbps) = params.audio_bitrate_kbps {
                    stream.audio_bitrate_kbps = kbps;
                }
                *section = Some(stream);
                MAIN_DESTINATION.to_string()
            }
            Some(stream) => {
                if stream.destinations.len() + 1 >= MAX_DESTINATIONS {
                    return Err(failed(format!(
                        "the live setup's {} already has {} destinations, the most it may have",
                        section_name(canvas),
                        stream.destinations.len() + 1
                    )));
                }
                let taken = stream.destination_ids();
                let id = match &params.id {
                    Some(id) if taken.contains(id) => {
                        return Err(invalid(format!(
                            "id: {id:?} is taken; destinations: {}",
                            taken.join(", ")
                        )));
                    }
                    Some(id) => id.clone(),
                    None => {
                        let base = service.id();
                        (1..)
                            .map(|n| {
                                if n == 1 {
                                    base.to_string()
                                } else {
                                    format!("{base}-{n}")
                                }
                            })
                            .find(|id| !taken.contains(id))
                            .expect("a free id")
                    }
                };
                stream.destinations.push(StreamDestination {
                    id: id.clone(),
                    service,
                    server: params.server.clone(),
                    enabled: params.enabled.unwrap_or(true),
                    video_bitrate_kbps: params.video_bitrate_kbps,
                    width: params.width,
                    height: params.height,
                    rate_control: params.rate_control,
                    keyframe_interval_seconds: params.keyframe_interval_seconds,
                    audio_bitrate_kbps: params.audio_bitrate_kbps,
                });
                id
            }
        };
        self.apply_destinations(revision, setup, canvas, Some(id))
    }

    /// Remove `canvas`'s destination `id` from the live setup (not while
    /// it streams).
    pub(crate) fn stream_destination_remove(
        &self,
        id: String,
        canvas: CanvasId,
    ) -> Result<StreamDestinations, RpcError> {
        let (revision, mut setup) = self.live_setup()?;
        let Some(stream) = stream_section(&mut setup, canvas)?.as_mut() else {
            return Err(wrong(format!(
                "the {}canvas has no stream destinations",
                canvas_words(canvas)
            )));
        };
        if id == MAIN_DESTINATION {
            let flag = canvas_flag(canvas);
            return Err(invalid(if canvas.is_main() {
                "id: \"main\" is the [stream] section itself; turn it off instead (`isocast \
                 stream destination set main --enabled false`), or remove the whole stream with \
                 the patch {\"stream\": null}"
                    .to_string()
            } else if canvas.is_vertical() {
                format!(
                    "id: \"main\" is the [vertical.stream] section itself; turn it off instead \
                     (`isocast stream destination set main{flag} --enabled false`), or remove \
                     the vertical canvas's whole stream with the patch \
                     {{\"vertical\": {{\"stream\": null}}}}"
                )
            } else {
                format!(
                    "id: \"main\" is {} itself; turn it off instead (`isocast stream \
                     destination set main{flag} --enabled false`), or remove the canvas's whole \
                     stream with `isocast canvas set {canvas} --no-stream`",
                    section_name(canvas)
                )
            }));
        }
        let Some(index) = stream.destinations.iter().position(|d| d.id == id) else {
            return Err(invalid(format!(
                "id: no destination {id:?}; destinations: {}",
                stream.destination_ids().join(", ")
            )));
        };
        let key = slot(canvas, &id);
        if self
            .state
            .read()
            .streams
            .iter()
            .any(|(other, output)| *other == key && output.is_active())
        {
            return Err(wrong(format!(
                "streaming {}to {id}; stop it first (`isocast stream stop{} --only {id}`)",
                canvas_words(canvas),
                canvas_flag(canvas),
            )));
        }
        stream.destinations.remove(index);
        let removed = self.apply_destinations(revision, setup, canvas, None)?;
        // Its ended stream goes with it: no ghost in status or `stream stop`.
        // Take removed outputs out before dropping so `Stream::drop` never runs
        // under `state`.
        let mut removed_outputs = Vec::new();
        let destinations = {
            let mut state = self.state.lock();
            removed_outputs.extend(take_inactive_slot(&mut state.streams, &key));
            state.stream_reported.remove_destination(&key);
            if !state
                .streams
                .iter()
                .any(|(other, output)| other == &key && output.is_active())
            {
                state.stream_reported.remove_cue_slot(&key);
            }
            canvas_statuses(&state, canvas)
        };
        drop(removed_outputs);
        Ok(StreamDestinations {
            destinations,
            ..removed
        })
    }

    /// Change destination `params.id` (`main`: the `[stream]` section).
    pub(crate) fn stream_destination_set(
        &self,
        params: StreamDestinationParams,
    ) -> Result<StreamDestinations, RpcError> {
        let Some(id) = params.id.clone() else {
            return Err(invalid(
                "id: which destination? Give its id (main, or one of stream.destinations)",
            ));
        };
        for field in &params.clear {
            if !DESTINATION_CLEARABLE.contains(&field.as_str()) {
                return Err(invalid(format!(
                    "clear: {field:?} can't be cleared; fields: {}",
                    DESTINATION_CLEARABLE.join(", ")
                )));
            }
        }
        let clears = |field: &str| params.clear.iter().any(|c| c == field);
        let canvas = params.canvas;
        let (revision, mut setup) = self.live_setup()?;
        let Some(stream) = stream_section(&mut setup, canvas)?.as_mut() else {
            return Err(wrong(format!(
                "the {}canvas has no stream; add a destination first (`isocast stream \
                 destination add SERVICE{}`)",
                canvas_words(canvas),
                canvas_flag(canvas),
            )));
        };
        if id == MAIN_DESTINATION {
            if let Some(service) = params.service {
                stream.service = service;
            }
            if clears("server") {
                stream.server = None;
            }
            if params.server.is_some() {
                stream.server = params.server.clone();
            }
            if let Some(enabled) = params.enabled {
                stream.enabled = enabled;
            }
            if clears("video_bitrate_kbps") {
                stream.video_bitrate_kbps = 6000;
            }
            if let Some(kbps) = params.video_bitrate_kbps {
                stream.video_bitrate_kbps = kbps;
            }
            if clears("size") {
                (stream.width, stream.height) = (None, None);
            }
            if params.width.is_some() || params.height.is_some() {
                (stream.width, stream.height) = (params.width, params.height);
            }
            if clears("rate_control") {
                stream.rate_control = None;
            }
            if params.rate_control.is_some() {
                stream.rate_control = params.rate_control;
            }
            if clears("keyframe_interval_seconds") {
                stream.keyframe_interval_seconds = 2;
            }
            if let Some(seconds) = params.keyframe_interval_seconds {
                stream.keyframe_interval_seconds = seconds;
            }
            if clears("audio_bitrate_kbps") {
                stream.audio_bitrate_kbps = 160;
            }
            if let Some(kbps) = params.audio_bitrate_kbps {
                stream.audio_bitrate_kbps = kbps;
            }
        } else {
            let ids = stream.destination_ids();
            let Some(extra) = stream.destinations.iter_mut().find(|d| d.id == id) else {
                return Err(invalid(format!(
                    "id: no destination {id:?}; destinations: {}",
                    ids.join(", ")
                )));
            };
            if let Some(service) = params.service {
                extra.service = service;
            }
            if clears("server") {
                extra.server = None;
            }
            if params.server.is_some() {
                extra.server = params.server.clone();
            }
            if let Some(enabled) = params.enabled {
                extra.enabled = enabled;
            }
            if clears("video_bitrate_kbps") {
                extra.video_bitrate_kbps = None;
            }
            if params.video_bitrate_kbps.is_some() {
                extra.video_bitrate_kbps = params.video_bitrate_kbps;
            }
            if clears("size") {
                (extra.width, extra.height) = (None, None);
            }
            if params.width.is_some() || params.height.is_some() {
                (extra.width, extra.height) = (params.width, params.height);
            }
            if clears("rate_control") {
                extra.rate_control = None;
            }
            if params.rate_control.is_some() {
                extra.rate_control = params.rate_control;
            }
            if clears("keyframe_interval_seconds") {
                extra.keyframe_interval_seconds = None;
            }
            if params.keyframe_interval_seconds.is_some() {
                extra.keyframe_interval_seconds = params.keyframe_interval_seconds;
            }
            if clears("audio_bitrate_kbps") {
                extra.audio_bitrate_kbps = None;
            }
            if params.audio_bitrate_kbps.is_some() {
                extra.audio_bitrate_kbps = params.audio_bitrate_kbps;
            }
        }
        self.apply_destinations(revision, setup, canvas, Some(id))
    }

    /// The live setup and its revision, to change.
    fn live_setup(&self) -> Result<(u64, isocast_protocol::Setup), RpcError> {
        let state = self.state.read();
        match &state.setup {
            Some(setup) => Ok((state.revision, setup.clone())),
            None => Err(state.no_setup("no setup to add a stream destination to; make one first")),
        }
    }

    fn apply_destinations(
        &self,
        revision: u64,
        setup: isocast_protocol::Setup,
        canvas: CanvasId,
        id: Option<String>,
    ) -> Result<StreamDestinations, RpcError> {
        let applied = self.apply(ApplyParams {
            message: None,
            by: None,
            revision,
            change: Change::Setup(Box::new(setup)),
            live: false,
        })?;
        Ok(StreamDestinations {
            revision: applied.revision,
            id,
            destinations: canvas_statuses(&self.state.read(), canvas),
            notes: applied.notes,
        })
    }
}

/// How the setup names `canvas`'s stream section.
fn section_name(canvas: CanvasId) -> String {
    match canvas {
        CanvasId::Main => "[stream]".into(),
        CanvasId::Vertical => "[vertical.stream]".into(),
        other => format!("canvas {other:?}'s stream"),
    }
}

/// `canvas`'s stream section of `setup`, to change: `[stream]`, or the
/// vertical canvas's `[vertical.stream]` (which needs a `[vertical]`).
fn stream_section(
    setup: &mut isocast_protocol::Setup,
    canvas: CanvasId,
) -> Result<&mut Option<StreamSettings>, RpcError> {
    if canvas.is_main() {
        return Ok(&mut setup.stream);
    }
    if !setup.has_canvas(canvas) {
        return Err(wrong(no_canvas(setup, canvas)));
    }
    Ok(&mut setup.extra_canvas_mut(canvas).expect("checked").stream)
}

/// Why `canvas` can't do something: the live setup doesn't have it.
pub(crate) fn no_canvas(setup: &isocast_protocol::Setup, canvas: CanvasId) -> String {
    if canvas.is_vertical() {
        NO_VERTICAL.to_string()
    } else {
        format!(
            "{}; add it with `isocast canvas add {canvas}` (or MCP's canvas_add)",
            setup.unknown_canvas("canvas", canvas)
        )
    }
}

/// Why the vertical canvas can't do something without a `[vertical]`.
pub(crate) const NO_VERTICAL: &str = "canvas: the live setup has no vertical canvas; add one with the \
     patch {\"vertical\": {}} (`isocast apply --patch`, or MCP's apply_change), then its \
     stream destinations with `isocast stream destination add SERVICE --canvas vertical`";

/// Why the vertical canvas can't stream: no `[vertical]`, or no
/// `[vertical.stream]` in it.
fn no_vertical_stream(state: &State, canvas: CanvasId) -> RpcError {
    if let Some(setup) = &state.setup
        && !setup.has_canvas(canvas)
    {
        return wrong(no_canvas(setup, canvas));
    }
    let whose = match canvas {
        CanvasId::Vertical => "the vertical canvas".to_string(),
        other => format!("canvas {other:?}"),
    };
    wrong(format!(
        "canvas: {whose} has no stream; add one (`isocast stream destination add twitch \
         --canvas {canvas}`, or MCP's stream_destination_add with canvas \"{canvas}\"), then \
         set its key (`isocast stream key set --canvas {canvas}`)"
    ))
}

/// `canvas`'s destinations streaming (or reconnecting), by id.
fn active_ids(state: &State, canvas: CanvasId) -> Vec<String> {
    state
        .streams
        .iter()
        .filter(|(_, output)| output.is_active())
        .map(|(key, _)| slot_canvas(key))
        .filter(|(other, _)| *other == canvas)
        .map(|(_, id)| id.to_string())
        .collect()
}

/// The destinations a start means: `only` (each must exist; a turned-off
/// one starts too), else every enabled one.
fn choose(
    settings: &StreamSettings,
    canvas: CanvasId,
    only: &[String],
) -> Result<Vec<Destination>, RpcError> {
    let all = settings.resolve_canvas(canvas);
    if only.is_empty() {
        let enabled: Vec<Destination> = all.into_iter().filter(|d| d.enabled).collect();
        if enabled.is_empty() {
            let flag = canvas_flag(canvas);
            return Err(wrong(format!(
                "every {}stream destination is turned off; turn one on (`isocast stream \
                 destination set ID{flag} --enabled true`) or name it (`isocast stream \
                 start{flag} --only ID`); destinations: {}",
                canvas_words(canvas),
                settings.destination_ids().join(", ")
            )));
        }
        return Ok(enabled);
    }
    let mut chosen = Vec::new();
    for id in only {
        match all.iter().find(|d| d.id == *id) {
            Some(destination) => {
                if !chosen.iter().any(|d: &Destination| d.id == *id) {
                    chosen.push(destination.clone());
                }
            }
            None => {
                return Err(invalid(format!(
                    "only: no destination {id:?}; destinations: {}",
                    settings.destination_ids().join(", ")
                )));
            }
        }
    }
    // In the setup's order, main first.
    chosen.sort_by_key(|d| all.iter().position(|a| a.id == d.id));
    Ok(chosen)
}

/// Missing-key errors avoid the prose "key is ..." so the diagnostic
/// credential scrubber (which redacts `key is <value>`) keeps them readable.
fn missing_key_main(label: &str) -> String {
    format!(
        "{label} has no stream key; run `isocast stream key set` (it reads the key from stdin), \
         or MCP's set_stream_key"
    )
}

fn missing_key_destination(id: &str, service: StreamService) -> String {
    format!(
        "destination {id} ({}) has no stream key; run `isocast stream key set --destination \
         {id}`, or MCP's set_stream_key with destination",
        service.id()
    )
}

fn missing_key_canvas(canvas: CanvasId, id: &str, service: StreamService, flag: &str) -> String {
    format!(
        "the {canvas} canvas's destination {id} ({}) has no stream key; its keys are its own, \
         not the main canvas's. Run `isocast stream key set{flag} --destination {id}`, or MCP's \
         set_stream_key with canvas \"{canvas}\"",
        service.id()
    )
}

/// The key `destination` streams with: `ISOCAST_STREAM_KEY` (local
/// testing), else its Keychain item. Says what to do when there is none.
/// Resolved under the state lock (`state`), as [`crate::stream_key`] needs.
fn destination_key(
    state: &State,
    destination: &Destination,
    canvas: CanvasId,
) -> Result<String, String> {
    if let Ok(key) = std::env::var(KEY_ENV)
        && !key.trim().is_empty()
    {
        return Ok(key.trim().to_string());
    }
    let account = &destination.key_account;
    let flag = canvas_flag(canvas);
    let resolved = stream_key(state, account);
    KEY_STATUS_CACHE.lock().entries.remove(account);
    match resolved {
        Ok(Some(key)) => Ok(key),
        Ok(None) if destination.id == MAIN_DESTINATION && canvas.is_main() => Err(
            missing_key_main(&key_label(destination.settings.service, account)),
        ),
        Ok(None) if canvas.is_main() => Err(missing_key_destination(
            &destination.id,
            destination.settings.service,
        )),
        Ok(None) => Err(missing_key_canvas(
            canvas,
            &destination.id,
            destination.settings.service,
            &flag,
        )),
        Err(err) => Err(format!("{err:#}")),
    }
}

#[derive(Default)]
struct StopWait {
    done: parking_lot::Mutex<bool>,
    ready: parking_lot::Condvar,
}

impl StopWait {
    fn finish(&self) {
        *self.done.lock() = true;
        self.ready.notify_all();
    }

    fn wait_until(&self, deadline: Instant, shutting_down: &AtomicBool) -> Result<(), RpcError> {
        let mut done = self.done.lock();
        while !*done {
            if shutting_down.load(Ordering::SeqCst) {
                return Err(wrong("the daemon is shutting down"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(wrong(
                    "the previous stream is still stopping; try again in a moment",
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(100));
            self.ready.wait_for(&mut done, slice);
        }
        Ok(())
    }
}

/// Snapshot of the stop generations observed when a `stream_start` reserves
/// its slots, so a concurrent `stream_stop` cancels it across unlocked work.
struct StopToken {
    canvas: CanvasId,
    canvas_gen: u64,
    slots: HashMap<String, u64>,
}

/// Losses warned about per destination plus per-canvas/slot start and stop
/// lifecycle state, kept in the daemon's `State`.
struct CueSlot {
    generation: u64,
    batch: Arc<AtomicBool>,
    started: bool,
}

#[derive(Default)]
pub(crate) struct ReportedMap {
    losses: HashMap<String, Reported>,
    canvas_stop_gen: BTreeMap<CanvasId, u64>,
    slot_stop_gen: HashMap<String, u64>,
    starting: HashMap<String, u64>,
    stopping: HashMap<String, Arc<StopWait>>,
    cue_slots: HashMap<String, CueSlot>,
    next_start_id: u64,
}

impl ReportedMap {
    fn remove(&mut self, slot: &str) {
        self.losses.remove(slot);
        self.cue_slots.remove(slot);
    }

    fn install_cue_slot(&mut self, slot: String, generation: u64, batch: Arc<AtomicBool>) {
        self.cue_slots.insert(
            slot,
            CueSlot {
                generation,
                batch,
                started: false,
            },
        );
    }

    fn remove_cue_slot(&mut self, slot: &str) {
        self.cue_slots.remove(slot);
    }

    fn is_cue_started(&self, slot: &str) -> bool {
        self.cue_slots.get(slot).is_some_and(|entry| entry.started)
    }

    fn is_cue_started_gen(&self, slot: &str, generation: u64) -> bool {
        self.cue_slots
            .get(slot)
            .is_some_and(|entry| entry.generation == generation && entry.started)
    }

    fn cue_slot_generation(&self, slot: &str) -> Option<u64> {
        self.cue_slots.get(slot).map(|entry| entry.generation)
    }

    fn pending_cue_batch(&self, slot: &str, generation: u64) -> Option<Arc<AtomicBool>> {
        self.cue_slots
            .get(slot)
            .filter(|entry| entry.generation == generation && !entry.started)
            .map(|entry| entry.batch.clone())
    }

    fn mark_cue_started(&mut self, slot: &str, generation: u64) {
        if let Some(entry) = self.cue_slots.get_mut(slot)
            && entry.generation == generation
        {
            entry.started = true;
        }
    }

    fn remove_destination(&mut self, slot: &str) {
        self.losses.remove(slot);
        if !self.starting.contains_key(slot) {
            self.slot_stop_gen.remove(slot);
        }
    }

    fn entry(&mut self, slot: String) -> std::collections::hash_map::Entry<'_, String, Reported> {
        self.losses.entry(slot)
    }

    fn stop_token(&self, canvas: CanvasId, slots: &[String]) -> StopToken {
        let canvas_gen = self.canvas_stop_gen.get(&canvas).copied().unwrap_or(0);
        let slots = slots
            .iter()
            .map(|s| (s.clone(), self.slot_stop_gen.get(s).copied().unwrap_or(0)))
            .collect();
        StopToken {
            canvas,
            canvas_gen,
            slots,
        }
    }

    fn bump_stop(&mut self, canvas: CanvasId, only: &[String]) {
        if only.is_empty() {
            *self.canvas_stop_gen.entry(canvas).or_default() += 1;
        } else {
            for id in only {
                *self.slot_stop_gen.entry(slot(canvas, id)).or_default() += 1;
            }
        }
    }

    fn is_canvas_cancelled(&self, token: &StopToken) -> bool {
        self.canvas_stop_gen
            .get(&token.canvas)
            .copied()
            .unwrap_or(0)
            != token.canvas_gen
    }

    fn is_slot_cancelled(&self, slot_id: &str, token: &StopToken) -> bool {
        if self.is_canvas_cancelled(token) {
            return true;
        }
        let expected = token.slots.get(slot_id).copied().unwrap_or(0);
        self.slot_stop_gen.get(slot_id).copied().unwrap_or(0) != expected
    }

    fn reserve_starting(&mut self, slots: &[String]) -> u64 {
        self.next_start_id += 1;
        let id = self.next_start_id;
        for slot_id in slots {
            self.starting.insert(slot_id.clone(), id);
        }
        id
    }

    fn release_starting(&mut self, start_id: u64, slots: &[String]) {
        for slot_id in slots {
            if self.starting.get(slot_id) == Some(&start_id) {
                self.starting.remove(slot_id);
            }
        }
    }

    fn is_starting(&self, slot_id: &str) -> bool {
        self.starting.contains_key(slot_id)
    }

    fn has_other_starting(&self, own_slot: &str) -> bool {
        self.starting.keys().any(|other| other != own_slot)
    }

    fn stopping_waits(&self, slots: &[String]) -> Vec<Arc<StopWait>> {
        let mut waits: Vec<Arc<StopWait>> = Vec::new();
        for slot_id in slots {
            if let Some(wait) = self.stopping.get(slot_id)
                && !waits.iter().any(|existing| Arc::ptr_eq(existing, wait))
            {
                waits.push(wait.clone());
            }
        }
        waits
    }

    fn begin_stopping(&mut self, slots: &[String]) -> Arc<StopWait> {
        let wait = Arc::new(StopWait::default());
        for slot_id in slots {
            self.stopping.insert(slot_id.clone(), wait.clone());
        }
        wait
    }

    fn finish_stopping(&mut self, slots: &[String], wait: &Arc<StopWait>) {
        for slot_id in slots {
            if self
                .stopping
                .get(slot_id)
                .is_some_and(|current| Arc::ptr_eq(current, wait))
            {
                self.stopping.remove(slot_id);
            }
        }
    }
}

struct StartingGuard<'a> {
    daemon: &'a Daemon,
    start_id: u64,
    slots: Vec<String>,
    active: bool,
}

impl StartingGuard<'_> {
    fn finish(&mut self, state: &mut State) {
        if self.active {
            self.active = false;
            state.streams_starting = state.streams_starting.saturating_sub(1);
            state
                .stream_reported
                .release_starting(self.start_id, &self.slots);
        }
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.daemon.state.lock();
            self.finish(&mut state);
        }
    }
}

struct StoppingGuard<'a> {
    daemon: &'a Daemon,
    slots: Vec<String>,
    wait: Arc<StopWait>,
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.daemon.state.lock();
            state
                .stream_reported
                .finish_stopping(&self.slots, &self.wait);
        }
        self.wait.finish();
    }
}

fn same_engine(state: &State, engine: &Arc<dyn LiveEngine>) -> bool {
    state.engine.as_ref().is_some_and(|current| {
        std::ptr::eq(
            Arc::as_ptr(current).cast::<()>(),
            Arc::as_ptr(engine).cast::<()>(),
        )
    })
}

fn canvas_stopped_error(canvas: CanvasId, reason: &str) -> RpcError {
    let recovery = if canvas.is_main()
        || reason.contains("scene state is broken")
        || reason.contains("scene worker has broken state")
    {
        "restart the engine once recording and streaming stop"
    } else if canvas.is_vertical() {
        "after recording stops, turn the vertical canvas off and on again (Settings › Video, \
         or apply {\"vertical\": null} and then its settings again), or restart the engine"
    } else {
        "after recording stops, turn the canvas off and on again (Settings › Canvases), \
         or restart the engine"
    };
    let whose = match canvas {
        CanvasId::Main => "the main canvas".to_string(),
        CanvasId::Vertical => "the vertical canvas".to_string(),
        other => format!("canvas {other:?}"),
    };
    wrong(format!(
        "{whose} stopped ({reason}), so it can't stream; {recovery}"
    ))
}

fn require_canvas_settings(state: &State, canvas: CanvasId) -> Result<StreamSettings, RpcError> {
    match canvas_stream_settings(state, canvas) {
        Some(settings) => Ok(settings),
        None if canvas.is_main() => Err(wrong(
            "the live setup has no stream; add one (for example the patch \
             {\"stream\": {\"service\": \"twitch\"}} with `isocast apply --patch` or \
             MCP's apply_change, or `isocast stream destination add twitch`), then set \
             the key (`isocast stream key set`, or MCP's set_stream_key)",
        )),
        None => Err(no_vertical_stream(state, canvas)),
    }
}

fn resolve_destination_keys(
    state: &State,
    canvas: CanvasId,
    starting: &[Destination],
) -> Result<Vec<String>, RpcError> {
    let mut keys = Vec::new();
    let mut problems = Vec::new();
    for destination in starting {
        if let Err(err) = destination.settings.server() {
            let prefix = match &state.setup {
                Some(setup) if !canvas.is_main() => format!("{}.", setup.canvas_field(canvas)),
                _ => String::new(),
            };
            problems.push(if destination.id == MAIN_DESTINATION {
                format!("{prefix}{err}")
            } else {
                format!(
                    "{prefix}stream.destinations ({}): {}",
                    destination.id,
                    err.trim_start_matches("stream.")
                )
            });
            continue;
        }
        match destination_key(state, destination, canvas) {
            Ok(key) => keys.push(key),
            Err(message) => problems.push(message),
        }
    }
    if !problems.is_empty() {
        return Err(failed(problems.join("; ")));
    }
    Ok(keys)
}

struct CapacityCheck {
    candidate: Setup,
    encodes: Vec<(CanvasId, StreamEncode)>,
    engine: Option<Arc<dyn LiveEngine>>,
    recording: bool,
    memory: PathBuf,
    backends: Vec<(isocast_protocol::Codec, Option<bool>)>,
}

/// Snapshot the live setup and active/starting destinations under `state` so
/// [`CapacityCheck::run`] can run `estimate_capacity` without holding it.
fn prepare_stream_capacity(
    state: &State,
    canvas: CanvasId,
    starting: &[Destination],
) -> Option<CapacityCheck> {
    let setup = state.setup.as_ref()?;
    let on = |other: CanvasId, id: &str| {
        let key = slot(other, id);
        state
            .streams
            .iter()
            .any(|(existing, output)| output.is_active() && *existing == key)
            || state.stream_reported.is_starting(&key)
            || (other == canvas && starting.iter().any(|d| d.id == id))
    };
    let switch = |stream: &mut StreamSettings, other: CanvasId| {
        stream.enabled = on(other, MAIN_DESTINATION);
        for extra in &mut stream.destinations {
            extra.enabled = on(other, &extra.id);
        }
    };
    let mut candidate = setup.clone();
    let mut encodes = Vec::new();
    let main_size = (setup.canvas.width, setup.canvas.height);
    if let Some(stream) = candidate.stream.as_mut() {
        switch(stream, CanvasId::Main);
        let made = stream.encodes(main_size);
        encodes.extend(made.into_iter().map(|e| (CanvasId::Main, e)));
    }
    if candidate
        .stream
        .as_ref()
        .is_some_and(|s| s.encodes(main_size).is_empty())
    {
        candidate.stream = None;
    }
    for other in setup.extra_canvas_ids() {
        let Some(extra) = candidate.extra_canvas_mut(other) else {
            continue;
        };
        let size = (extra.width, extra.height);
        if let Some(stream) = extra.stream.as_mut() {
            switch(stream, other);
            let made = stream.encodes(size);
            if made.is_empty() {
                extra.stream = None;
            }
            encodes.extend(made.into_iter().map(|e| (other, e)));
        }
    }
    if encodes.len() <= 1 {
        return None;
    }
    let recording = state.session.is_some();
    if !recording {
        candidate.recording.program.enabled = false;
        candidate.recording.iso.enabled = false;
        if let Some(vertical) = candidate.vertical.as_mut() {
            vertical.recording = None;
        }
        for extra in &mut candidate.canvases {
            extra.recording = None;
        }
    }
    Some(CapacityCheck {
        candidate,
        encodes,
        engine: state.engine.clone(),
        recording,
        memory: capacity::memory_path(state.file.legacy()),
        backends: crate::prores_backends(state),
    })
}

impl CapacityCheck {
    /// Refuse a start whose destinations need more H.264 encodes than this
    /// machine's encoders can take (#66's estimate).
    fn run(self, canvas: CanvasId, starting: &[Destination]) -> Result<(), RpcError> {
        let estimate = match crate::estimate_capacity(
            &self.candidate,
            self.engine.as_deref(),
            [true; 2],
            self.recording,
            &self.memory,
            None,
            &self.backends,
        ) {
            Ok(estimate) => estimate,
            Err(_) => return Ok(()),
        };
        if estimate.capacity != Capacity::CannotKeepUp {
            return Ok(());
        }
        let name = |other: CanvasId, id: &str| {
            if other.is_main() {
                id.to_string()
            } else {
                format!("{id} ({other})")
            }
        };
        let own: Vec<String> = self.encodes[1..]
            .iter()
            .flat_map(|(other, encode)| encode.ids.iter().map(move |id| (*other, id)))
            .filter(|(other, id)| *other == canvas && starting.iter().any(|d| d.id == **id))
            .map(|(other, id)| name(other, id))
            .collect();
        let (shared_canvas, shared) = &self.encodes[0];
        let one = own.len() <= 1;
        let flag = canvas_flag(canvas);
        Err(failed(format!(
            "not streaming: {} {} an H.264 encoder of {} own, as {} canvas, bitrate, size, \
             rate control, keyframe interval or audio bitrate differs from {}'s {}×{} at {} kb/s; \
             with {} encodes at once{}, {}. Give {} the same settings to share one encoder \
             (`isocast stream destination set ID{flag} --clear video_bitrate_kbps --clear size \
             --clear rate_control --clear keyframe_interval_seconds --clear audio_bitrate_kbps`), stop the other canvas's \
             streams, or start without {} (`isocast stream start{flag} --only …`)",
            if own.is_empty() {
                "these destinations".to_string()
            } else {
                own.join(", ")
            },
            if one { "needs" } else { "need" },
            if one { "its" } else { "their" },
            if one { "its" } else { "their" },
            name(*shared_canvas, &shared.ids[0]),
            shared.width,
            shared.height,
            shared.video_bitrate_kbps,
            self.encodes.len(),
            if self.recording {
                " beside the recording"
            } else {
                ""
            },
            estimate.summary,
            if one { "it" } else { "them" },
            if one { "it" } else { "them" },
        )))
    }
}

/// Non-blocking pre-flight notes for `stream_start`:
/// - visible on-air sources that have failed or are waiting,
/// - no audible source in the program mix (all muted or none),
/// - a program that is a single colour because nothing is on air.
pub(crate) fn on_air_stream_notes(
    setup: &Setup,
    canvas: CanvasId,
    scene_id: Option<&str>,
    sources: &[SourceStatus],
) -> Vec<String> {
    let mut notes = Vec::new();
    let scene = scene_id
        .and_then(|id| setup.scenes.iter().find(|s| s.id == id))
        .or_else(|| setup.scenes.first());

    let mut visible_sources: Vec<String> = Vec::new();
    let mut visible_video_sources: Vec<String> = Vec::new();
    let mut has_non_source_visual = false;

    if let Some(scene) = scene {
        let mut visited = Vec::new();
        collect_visible_on_air(
            scene,
            Some(canvas),
            &setup.scenes,
            &mut visited,
            0,
            &mut visible_sources,
            &mut visible_video_sources,
            &mut has_non_source_visual,
        );
    }

    // 1. Sources visible on air (plus unmuted always-on audio sources) that
    //    have failed or are waiting.
    let mut checked = Vec::new();
    for id in &visible_sources {
        checked.push(id.as_str());
        if let Some(status) = sources.iter().find(|s| s.source == *id)
            && let Some(note) = source_problem_note(id, status)
        {
            notes.push(note);
        }
    }
    // Also check always-on audio-only sources that are actually routed to the
    // program mix and not monitor-only or muted.
    let program_audio = &setup.recording.program.audio;
    for id in program_audio {
        let Some(source) = setup.source(id) else {
            continue;
        };
        if !source.kind.has_video()
            && source.kind.has_audio()
            && !source.audio.follow_scene
            && source.audio.in_program()
            && !source.audio.muted
            && !checked.contains(&source.id.as_str())
            && let Some(status) = sources.iter().find(|s| s.source == source.id)
            && let Some(note) = source_problem_note(&source.id, status)
        {
            notes.push(note);
        }
    }

    // 2. No audible source in the mix, matching the real mixer's routes
    //    (`recording.program.audio`, excluding monitor-only sources, obeying
    //    `follow_scene` visibility, and requiring a `Running` status).
    let mut routed_on_air = 0usize;
    let mut routed_in_program = 0usize;
    let mut routed_unmuted = 0usize;
    let mut routed_audible = 0usize;
    let mut routed_muted_running = 0usize;
    let mut seen_audio: Vec<&str> = Vec::new();
    for id in program_audio {
        if seen_audio.contains(&id.as_str()) {
            continue;
        }
        seen_audio.push(id.as_str());
        let Some(source) = setup.source(id) else {
            continue;
        };
        if !source.kind.has_audio() {
            continue;
        }
        let on_air =
            !source.audio.follow_scene || visible_sources.iter().any(|shown| shown == &source.id);
        if !on_air {
            continue;
        }
        routed_on_air += 1;
        if !source.audio.in_program() {
            continue;
        }
        routed_in_program += 1;
        let running = sources
            .iter()
            .find(|s| s.source == source.id)
            .is_some_and(|s| s.state == SourceRun::Running);
        if !source.audio.muted {
            routed_unmuted += 1;
            if running {
                routed_audible += 1;
            }
        } else if running {
            routed_muted_running += 1;
        }
    }
    if routed_on_air == 0 {
        notes.push(
            "no audible source in the program mix (none routed to the program for this scene)"
                .into(),
        );
    } else if routed_in_program == 0 {
        notes.push(
            "no audible source in the program mix (all routed audio sources are monitor-only)"
                .into(),
        );
    } else if routed_unmuted == 0 {
        notes.push(
            "no audible source in the program mix (all routed audio sources are muted)".into(),
        );
    } else if routed_audible == 0 {
        if routed_muted_running > 0 {
            notes.push(
                "no audible source in the program mix (running routed audio sources are muted)"
                    .into(),
            );
        } else {
            notes.push(
                "no audible source in the program mix (no routed audio source is running)".into(),
            );
        }
    }

    // 3. Program that is a single colour because nothing is on air.
    match scene {
        None => {
            notes.push("the program is a single colour because no scene is on air".into());
        }
        Some(scene) if !has_non_source_visual => {
            if visible_video_sources.is_empty() {
                notes.push(format!(
                    "the program is a single colour because nothing is visible on air in scene {:?}",
                    scene.id
                ));
            } else {
                let any_running = visible_video_sources.iter().any(|id| {
                    sources.iter().any(|s| {
                        s.source == *id && matches!(s.state, SourceRun::Running | SourceRun::Paused)
                    })
                });
                if !any_running {
                    notes.push(format!(
                        "the program is a single colour because no visual source on air in scene {:?} is running",
                        scene.id
                    ));
                }
            }
        }
        Some(_) => {}
    }

    notes
}

fn source_problem_note(id: &str, status: &SourceStatus) -> Option<String> {
    match status.state {
        SourceRun::Failed => Some(match &status.error {
            Some(err) => format!("source {id:?} on air has failed: {err}"),
            None => format!("source {id:?} on air has failed"),
        }),
        SourceRun::WaitingForPermission => Some(match &status.error {
            Some(err) => format!("source {id:?} on air is waiting for permission: {err}"),
            None => format!("source {id:?} on air is waiting for permission"),
        }),
        SourceRun::Opening => Some(match &status.detail {
            Some(detail) => format!("source {id:?} on air is still opening: {detail}"),
            None => format!("source {id:?} on air is still opening"),
        }),
        SourceRun::Off => Some(format!(
            "source {id:?} on air is {}",
            status.detail.as_deref().unwrap_or("off")
        )),
        SourceRun::Running | SourceRun::Paused => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_visible_on_air<'a>(
    scene: &'a Scene,
    canvas: Option<CanvasId>,
    scenes: &'a [Scene],
    visited: &mut Vec<&'a str>,
    depth: u32,
    visible_sources: &mut Vec<String>,
    visible_video_sources: &mut Vec<String>,
    has_non_source_visual: &mut bool,
) {
    if depth > 8 || visited.contains(&scene.id.as_str()) {
        return;
    }
    visited.push(scene.id.as_str());
    let items = canvas
        .and_then(|c| scene.arrangement(c))
        .map_or(scene.items.as_slice(), |a| a.items.as_slice());
    walk_visible_items(
        items,
        scenes,
        visited,
        depth,
        visible_sources,
        visible_video_sources,
        has_non_source_visual,
    );
}

#[allow(clippy::too_many_arguments)]
fn walk_visible_items<'a>(
    items: &'a [SceneItem],
    scenes: &'a [Scene],
    visited: &mut Vec<&'a str>,
    depth: u32,
    visible_sources: &mut Vec<String>,
    visible_video_sources: &mut Vec<String>,
    has_non_source_visual: &mut bool,
) {
    for item in items {
        if !item.visible || item.style.opacity <= 0.0 {
            continue;
        }
        if let Some(id) = item.source.as_deref()
            && !visible_sources.iter().any(|seen| seen == id)
        {
            visible_sources.push(id.to_string());
        }
        if let Some(id) = item.video_source() {
            if !visible_video_sources.iter().any(|seen| seen == id) {
                visible_video_sources.push(id.to_string());
            }
        } else if (item.rect.is_some() || item.layout.is_some())
            && (item.content.is_some()
                || item.style.background.is_some()
                || item.style.border.is_some())
        {
            *has_non_source_visual = true;
        }
        if let Some(nested_id) = item.scene.as_deref()
            && let Some(nested) = scenes.iter().find(|s| s.id == nested_id)
        {
            collect_visible_on_air(
                nested,
                None,
                scenes,
                visited,
                depth + 1,
                visible_sources,
                visible_video_sources,
                has_non_source_visual,
            );
        }
        walk_visible_items(
            &item.children,
            scenes,
            visited,
            depth,
            visible_sources,
            visible_video_sources,
            has_non_source_visual,
        );
    }
}

/// Small state file beside the engine's setup file recording which stream
/// destinations are currently live; removed on clean stop so survival across
/// startup indicates an abnormal engine exit.
pub(crate) fn live_streams_path() -> PathBuf {
    isocast_protocol::api::setup_path().with_extension("live-streams.json")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedLiveStreams {
    destinations: Vec<PersistedDestination>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedDestination {
    slot: String,
    id: String,
    #[serde(default, skip_serializing_if = "CanvasId::is_main")]
    canvas: CanvasId,
    service: StreamService,
    server: String,
    at: String,
}

#[derive(Debug, Clone)]
struct TrackedDestination {
    generation: u64,
    /// True only while the destination is currently `StreamState::Live`.
    /// False while `Reconnecting` so `touch_if_due` keeps the last-live time.
    live: bool,
    dest: PersistedDestination,
}

#[cfg(test)]
type WriteHook = Arc<dyn Fn(&Path, Option<&[PersistedDestination]>) + Send + Sync>;

#[derive(Default)]
struct WriterState {
    desired_seq: u64,
    written_seq: u64,
    desired: Option<(PathBuf, Option<Vec<PersistedDestination>>)>,
    started: bool,
    #[cfg(test)]
    hook: Option<WriteHook>,
}

fn write_live_streams_file(path: &Path, destinations: Option<&[PersistedDestination]>) {
    let Some(destinations) = destinations else {
        let _ = std::fs::remove_file(path);
        return;
    };
    if destinations.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let payload = PersistedLiveStreams {
        destinations: destinations.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("live-streams.json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
}

#[derive(Default)]
pub(crate) struct LiveStreamsTracker {
    next_gen: u64,
    /// Minimum generation allowed globally (bumped by `clear_all`).
    min_global_gen: u64,
    /// Most recently registered generation per slot.
    current_gen: HashMap<String, u64>,
    /// Minimum generation allowed to write for each slot (prevents a stopped
    /// or superseded stream from resurrecting or overwriting a newer entry).
    min_gen: HashMap<String, u64>,
    entries: BTreeMap<String, TrackedDestination>,
    last_touch: Option<Instant>,
    writer: Arc<(parking_lot::Mutex<WriterState>, parking_lot::Condvar)>,
}

impl LiveStreamsTracker {
    fn register_generation(&mut self, slot: &str) -> u64 {
        self.next_gen += 1;
        let generation = self.next_gen;
        self.current_gen.insert(slot.to_string(), generation);
        let floor = self.min_gen.entry(slot.to_string()).or_insert(0);
        *floor = (*floor).max(generation);
        generation
    }

    pub(crate) fn current_generation(&self, slot: &str) -> Option<u64> {
        self.current_gen.get(slot).copied()
    }

    fn is_stale(&self, slot: &str, generation: u64) -> bool {
        generation < self.min_global_gen || generation < *self.min_gen.get(slot).unwrap_or(&0)
    }

    fn record_live_at(
        &mut self,
        slot: &str,
        generation: u64,
        status: &StreamStatus,
        now: String,
        path: &Path,
    ) -> u64 {
        if self.is_stale(slot, generation) {
            return self.writer.0.lock().desired_seq;
        }
        self.entries.insert(
            slot.to_string(),
            TrackedDestination {
                generation,
                live: true,
                dest: PersistedDestination {
                    slot: slot.to_string(),
                    id: status.id.clone(),
                    canvas: status.canvas,
                    service: status.service,
                    server: status.server.clone(),
                    at: now,
                },
            },
        );
        self.last_touch = Some(Instant::now());
        self.enqueue(path)
    }

    fn record_live(
        &mut self,
        slot: &str,
        generation: u64,
        status: &StreamStatus,
        path: &Path,
    ) -> u64 {
        let now = Local::now().to_rfc3339_opts(SecondsFormat::Secs, false);
        self.record_live_at(slot, generation, status, now, path)
    }

    fn mark_reconnecting(&mut self, slot: &str, generation: u64) {
        if let Some(entry) = self.entries.get_mut(slot)
            && entry.generation == generation
        {
            entry.live = false;
        }
    }

    fn remove(&mut self, slot: &str, generation: u64, path: &Path) -> u64 {
        let floor = self.min_gen.entry(slot.to_string()).or_insert(0);
        *floor = (*floor).max(generation.saturating_add(1));
        if self
            .entries
            .get(slot)
            .is_some_and(|entry| entry.generation == generation)
        {
            self.entries.remove(slot);
            if !self.entries.values().any(|entry| entry.live) {
                self.last_touch = None;
            }
            return self.enqueue(path);
        }
        self.writer.0.lock().desired_seq
    }

    fn clear_all(&mut self, path: &Path) -> u64 {
        self.next_gen += 1;
        self.min_global_gen = self.next_gen;
        self.entries.clear();
        self.last_touch = None;
        self.enqueue(path)
    }

    fn touch_live_at(&mut self, now: String, path: &Path) -> Option<u64> {
        let mut any_live = false;
        for entry in self.entries.values_mut() {
            if entry.live {
                entry.dest.at = now.clone();
                any_live = true;
            }
        }
        if !any_live {
            return None;
        }
        self.last_touch = Some(Instant::now());
        Some(self.enqueue(path))
    }

    fn touch_if_due(&mut self, path: &Path) {
        if !self.entries.values().any(|entry| entry.live) {
            return;
        }
        if self
            .last_touch
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        let now = Local::now().to_rfc3339_opts(SecondsFormat::Secs, false);
        let _ = self.touch_live_at(now, path);
    }

    fn writer_handle(&self) -> Arc<(parking_lot::Mutex<WriterState>, parking_lot::Condvar)> {
        self.writer.clone()
    }

    fn enqueue(&mut self, path: &Path) -> u64 {
        let snapshot = if self.entries.is_empty() {
            None
        } else {
            Some(
                self.entries
                    .values()
                    .map(|entry| entry.dest.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let mut state = self.writer.0.lock();
        state.desired_seq += 1;
        let seq = state.desired_seq;
        state.desired = Some((path.to_path_buf(), snapshot));
        if !state.started {
            state.started = true;
            let shared = self.writer.clone();
            let _ = thread::Builder::new()
                .name("live-streams-writer".into())
                .spawn(move || {
                    loop {
                        let (seq, path, snapshot, hook) = {
                            let mut guard = shared.0.lock();
                            while guard.written_seq >= guard.desired_seq {
                                shared.1.wait(&mut guard);
                            }
                            let seq = guard.desired_seq;
                            let (path, snapshot) = guard.desired.clone().expect("desired set");
                            #[cfg(test)]
                            let hook = guard.hook.clone();
                            #[cfg(not(test))]
                            let hook: Option<()> = None;
                            (seq, path, snapshot, hook)
                        };
                        #[cfg(test)]
                        if let Some(hook) = hook {
                            hook(&path, snapshot.as_deref());
                        } else {
                            write_live_streams_file(&path, snapshot.as_deref());
                        }
                        #[cfg(not(test))]
                        {
                            let _ = hook;
                            write_live_streams_file(&path, snapshot.as_deref());
                        }
                        let mut guard = shared.0.lock();
                        guard.written_seq = seq;
                        shared.1.notify_all();
                    }
                });
        }
        self.writer.1.notify_all();
        seq
    }
}

fn wait_writer_flushed(
    writer: &(parking_lot::Mutex<WriterState>, parking_lot::Condvar),
    target_seq: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut guard = writer.0.lock();
    while guard.written_seq < target_seq {
        if writer.1.wait_until(&mut guard, deadline).timed_out() {
            return guard.written_seq >= target_seq;
        }
    }
    true
}

/// Read and remove any leftover `live-streams.json` from an abnormal engine exit.
pub(crate) fn recover_interrupted_streams_from(path: &Path) -> Vec<InterruptedStream> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let _ = std::fs::remove_file(path);
    let Ok(persisted) = serde_json::from_slice::<PersistedLiveStreams>(&bytes) else {
        return Vec::new();
    };
    persisted
        .destinations
        .into_iter()
        .map(|entry| {
            let target = match (entry.id == MAIN_DESTINATION, entry.server.is_empty()) {
                (true, true) => entry.service.id().to_string(),
                (true, false) => format!("{} ({})", entry.service.id(), entry.server),
                (false, true) => format!("{} ({})", entry.id, entry.service.id()),
                (false, false) => {
                    format!("{} ({}, {})", entry.id, entry.service.id(), entry.server)
                }
            };
            let what = canvas_words(entry.canvas);
            let message = format!(
                "the {what}stream to {target} was cut off at {} by an engine crash",
                entry.at
            );
            InterruptedStream {
                id: entry.id,
                canvas: entry.canvas,
                service: entry.service,
                server: entry.server,
                cut_off_at: entry.at,
                message,
            }
        })
        .collect()
}

impl Daemon {
    pub(crate) fn register_live_stream_generation(&self, slot: &str) -> u64 {
        self.live_streams.lock().register_generation(slot)
    }

    /// Must not be called while holding `self.live_streams` (lock order is
    /// `state` -> `live_streams`).
    fn note_stream_cue_live(&self, canvas: CanvasId, slot_id: &str, generation: u64) -> bool {
        if self.emergency.load(Ordering::SeqCst) {
            return false;
        }
        self.state
            .lock()
            .note_stream_live(canvas, slot_id, generation)
    }

    pub(crate) fn record_live_stream(&self, slot: &str, generation: u64, status: &StreamStatus) {
        if self.emergency.load(Ordering::SeqCst) {
            return;
        }
        let mut tracker = self.live_streams.lock();
        // Order Live with registration so a superseded sender cannot
        // reopen a show even after its replacement has already finished.
        if !tracker.is_stale(slot, generation) {
            self.show_log.record_stream(generation, status);
            tracker.record_live(slot, generation, status, &live_streams_path());
        }
    }

    pub(crate) fn mark_reconnecting_live_stream(&self, slot: &str, generation: u64) {
        if self.emergency.load(Ordering::SeqCst) {
            return;
        }
        self.live_streams.lock().mark_reconnecting(slot, generation);
    }

    pub(crate) fn clear_live_stream(&self, slot: &str, generation: u64) -> u64 {
        if self.emergency.load(Ordering::SeqCst) {
            return 0;
        }
        self.live_streams
            .lock()
            .remove(slot, generation, &live_streams_path())
    }

    pub(crate) fn flush_live_streams(&self, target_seq: u64) {
        let writer = self.live_streams.lock().writer_handle();
        let _ = wait_writer_flushed(&writer, target_seq, Duration::from_secs(2));
    }

    pub(crate) fn clear_all_live_streams(&self) {
        let (seq, writer) = {
            let mut tracker = self.live_streams.lock();
            let seq = tracker.clear_all(&live_streams_path());
            (seq, tracker.writer_handle())
        };
        let _ = wait_writer_flushed(&writer, seq, Duration::from_secs(2));
    }

    pub(crate) fn touch_live_streams(&self) {
        if self.emergency.load(Ordering::SeqCst) {
            return;
        }
        self.live_streams.lock().touch_if_due(&live_streams_path());
    }

    pub(crate) fn recover_streams(&self) {
        let cut = recover_interrupted_streams_from(&live_streams_path());
        for stream in &cut {
            self.publish(Event::Warning {
                message: stream.message.clone(),
            });
        }
        *self.interrupted_streams.lock() = cut;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_key_messages_survive_diagnostic_redaction() {
        let main = missing_key_main(&crate::key_label(
            StreamService::Custom,
            "rtmp://127.0.0.1:1935/live",
        ));
        let destination = missing_key_destination("backup", StreamService::Custom);
        let canvas = missing_key_canvas(
            CanvasId::Vertical,
            "backup",
            StreamService::Twitch,
            " --canvas vertical",
        );
        for message in [main, destination, canvas] {
            let mut redactor = isocast_diagnostics::redact::Redactor::default();
            let shown = redactor.text(&message);
            assert!(shown.contains("has no stream key"), "{shown}");
            assert!(shown.contains("isocast stream key set"), "{shown}");
            assert!(!shown.contains("key is [redacted]"), "{shown}");
        }
        let mut redactor = isocast_diagnostics::redact::Redactor::default();
        let shown = redactor.text(&missing_key_main(&crate::key_label(
            StreamService::Custom,
            "rtmp://127.0.0.1:1935/live",
        )));
        assert!(
            shown.contains("custom server \"rtmp://127.0.0.1:1935/[redacted]\""),
            "{shown}"
        );
        assert!(!shown.contains("/live"), "{shown}");
    }

    fn status_of(source: &str, state: SourceRun, error: Option<&str>) -> SourceStatus {
        serde_json::from_value(serde_json::json!({
            "source": source,
            "state": state,
            "error": error
        }))
        .unwrap()
    }

    #[test]
    fn on_air_notes_flag_failed_source_muted_mix_and_single_colour_program() {
        let setup: Setup = serde_json::from_value(serde_json::json!({
            "version": 1,
            "name": "test",
            "canvas": { "width": 640, "height": 360, "fps": 30 },
            "recording": { "folder": "/tmp", "program": { "enabled": false, "encoder": { "codec": "h264" } } },
            "sources": [
                { "id": "cam", "kind": "media", "files": ["/nonexistent/missing.mp4"], "loop": true },
                { "id": "tone", "kind": "tone", "frequency_hz": 440, "audio": { "muted": true } }
            ],
            "scenes": [
                {
                    "id": "main",
                    "name": "Main",
                    "items": [
                        { "source": "cam", "rect": { "x": 0, "y": 0, "width": 640, "height": 360 } }
                    ]
                },
                { "id": "blank", "name": "Blank", "items": [] }
            ]
        }))
        .unwrap();

        let notes = on_air_stream_notes(
            &setup,
            CanvasId::Main,
            Some("main"),
            &[
                status_of("cam", SourceRun::Failed, Some("cannot open missing.mp4")),
                status_of("tone", SourceRun::Running, None),
            ],
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("cam") && n.contains("missing.mp4")),
            "expected failed source note: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("no audible source")),
            "expected no audible source note: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("single colour")),
            "expected single colour note: {notes:?}"
        );

        let blank_notes = on_air_stream_notes(
            &setup,
            CanvasId::Main,
            Some("blank"),
            &[
                status_of("cam", SourceRun::Running, None),
                status_of("tone", SourceRun::Running, None),
            ],
        );
        assert!(
            blank_notes
                .iter()
                .any(|n| n.contains("single colour") && n.contains("blank")),
            "expected blank scene note: {blank_notes:?}"
        );

        let waiting_notes = on_air_stream_notes(
            &setup,
            CanvasId::Main,
            Some("main"),
            &[
                status_of(
                    "cam",
                    SourceRun::WaitingForPermission,
                    Some("grant Screen Recording"),
                ),
                status_of("tone", SourceRun::Running, None),
            ],
        );
        assert!(
            waiting_notes
                .iter()
                .any(|n| n.contains("cam") && n.contains("waiting for permission")),
            "expected waiting source note: {waiting_notes:?}"
        );
    }

    #[test]
    fn on_air_notes_are_empty_when_picture_and_sound_are_healthy() {
        let setup: Setup = serde_json::from_value(serde_json::json!({
            "version": 1,
            "name": "healthy",
            "canvas": { "width": 640, "height": 360, "fps": 30 },
            "recording": {
                "folder": "/tmp",
                "program": {
                    "enabled": false,
                    "encoder": { "codec": "h264" },
                    "audio": ["tone"]
                }
            },
            "sources": [
                { "id": "bars", "kind": "test_pattern" },
                { "id": "tone", "kind": "tone", "frequency_hz": 440 }
            ],
            "scenes": [
                {
                    "id": "main",
                    "name": "Main",
                    "items": [
                        { "source": "bars", "rect": { "x": 0, "y": 0, "width": 640, "height": 360 } }
                    ]
                }
            ]
        }))
        .unwrap();
        let notes = on_air_stream_notes(
            &setup,
            CanvasId::Main,
            Some("main"),
            &[
                status_of("bars", SourceRun::Running, None),
                status_of("tone", SourceRun::Running, None),
            ],
        );
        assert!(notes.is_empty(), "expected no notes: {notes:?}");

        let mut muted = setup.clone();
        muted.sources[1].audio.muted = true;
        let muted_notes = on_air_stream_notes(
            &muted,
            CanvasId::Main,
            Some("main"),
            &[
                status_of("bars", SourceRun::Running, None),
                status_of("tone", SourceRun::Running, None),
            ],
        );
        assert!(
            muted_notes
                .iter()
                .any(|n| n.contains("all routed audio sources are muted")),
            "expected all-muted note: {muted_notes:?}"
        );
    }

    #[test]
    fn on_air_notes_follow_program_audio_routes_monitor_only_and_missing_status() {
        let base = |program_audio: serde_json::Value, audio_cfg: serde_json::Value| -> Setup {
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "name": "routes",
                "canvas": { "width": 640, "height": 360, "fps": 30 },
                "recording": {
                    "folder": "/tmp",
                    "program": {
                        "enabled": false,
                        "encoder": { "codec": "h264" },
                        "audio": program_audio
                    }
                },
                "sources": [
                    { "id": "bars", "kind": "test_pattern" },
                    { "id": "mic", "kind": "tone", "frequency_hz": 440, "audio": audio_cfg }
                ],
                "scenes": [
                    {
                        "id": "main",
                        "name": "Main",
                        "items": [
                            { "source": "bars", "rect": { "x": 0, "y": 0, "width": 640, "height": 360 } }
                        ]
                    }
                ]
            }))
            .unwrap()
        };
        let running = [
            status_of("bars", SourceRun::Running, None),
            status_of("mic", SourceRun::Running, None),
        ];

        // Unmuted mic NOT in recording.program.audio -> nothing can be heard.
        let unrouted = base(serde_json::json!([]), serde_json::json!({}));
        let notes = on_air_stream_notes(&unrouted, CanvasId::Main, Some("main"), &running);
        assert!(
            notes.iter().any(|n| n.contains("no audible source")),
            "unrouted mic must warn: {notes:?}"
        );

        // Unmuted mic in program.audio but monitor-only -> nothing can be heard.
        let mon_only = base(
            serde_json::json!(["mic"]),
            serde_json::json!({ "monitor": "monitor_only" }),
        );
        let notes = on_air_stream_notes(&mon_only, CanvasId::Main, Some("main"), &running);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("no audible source") && n.contains("monitor-only")),
            "monitor-only mic must warn: {notes:?}"
        );

        // Unmuted mic in program.audio with follow_scene=true and not visible on air -> nothing can be heard.
        let off_air = base(
            serde_json::json!(["mic"]),
            serde_json::json!({ "follow_scene": true }),
        );
        let notes = on_air_stream_notes(&off_air, CanvasId::Main, Some("main"), &running);
        assert!(
            notes.iter().any(|n| n.contains("no audible source")),
            "off-air follow_scene mic must warn: {notes:?}"
        );

        // Routed unmuted mic with MISSING SourceStatus must NOT count as running.
        let routed = base(serde_json::json!(["mic"]), serde_json::json!({}));
        let notes = on_air_stream_notes(
            &routed,
            CanvasId::Main,
            Some("main"),
            &[status_of("bars", SourceRun::Running, None)],
        );
        assert!(
            notes.iter().any(|n| n.contains("no audible source")
                && n.contains("no routed audio source is running")),
            "missing status must not count as running: {notes:?}"
        );

        // Normal routed unmuted running mic -> zero notes.
        let notes = on_air_stream_notes(&routed, CanvasId::Main, Some("main"), &running);
        assert!(
            notes.is_empty(),
            "healthy routed setup must have no notes: {notes:?}"
        );
    }

    #[test]
    fn live_streams_file_persists_crash_and_clears_on_clean_stop() {
        let dir =
            std::env::temp_dir().join(format!("isocast-live-streams-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.live-streams.json");
        let mut tracker = LiveStreamsTracker::default();
        let writer = tracker.writer_handle();
        let mut status: StreamStatus = serde_json::from_value(serde_json::json!({
            "id": "main",
            "state": "live",
            "service": "custom",
            "server": "rtmp://127.0.0.1:19350/live",
            "key_set": true
        }))
        .unwrap();
        let g1 = tracker.register_generation("main");
        let seq = tracker.record_live("main", g1, &status, &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        assert!(path.exists());

        // Simulate abnormal exit: file stays on disk and next startup recovers it.
        let recovered = recover_interrupted_streams_from(&path);
        assert_eq!(recovered.len(), 1);
        assert!(
            recovered[0].message.contains("was cut off at ")
                && recovered[0].message.contains("by an engine crash")
                && recovered[0].message.contains("rtmp://127.0.0.1:19350/live"),
            "{:?}",
            recovered[0]
        );
        assert!(!path.exists(), "recovery consumes the leftover file");

        // Clean stop removes the file so restart reports nothing.
        status.id = "yt".into();
        let g2 = tracker.register_generation("yt");
        let seq = tracker.record_live("yt", g2, &status, &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        let seq = tracker.remove("main", g1, &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        assert!(path.exists());
        let seq = tracker.remove("yt", g2, &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        assert!(!path.exists());
        assert!(recover_interrupted_streams_from(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_streams_writer_is_nonblocking_coalesces_and_never_resurrects() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-live-streams-coalesce-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.live-streams.json");

        let mut tracker = LiveStreamsTracker::default();
        let writer = tracker.writer_handle();
        let (first_started_tx, first_started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = parking_lot::Mutex::new(release_rx);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_hook = calls.clone();
        writer.0.lock().hook = Some(Arc::new(move |p, dests| {
            let n = calls_hook.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let _ = first_started_tx.send(());
                let _ = release_rx.lock().recv();
            }
            write_live_streams_file(p, dests);
        }));

        let status: StreamStatus = serde_json::from_value(serde_json::json!({
            "id": "main",
            "state": "live",
            "service": "custom",
            "server": "rtmp://127.0.0.1:19350/live",
            "key_set": true
        }))
        .unwrap();

        let g1 = tracker.register_generation("main");
        let t0 = Instant::now();
        let _ = tracker.record_live_at("main", g1, &status, "2026-12-22T00:00:01Z".into(), &path);
        // Must return immediately without waiting on disk I/O.
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "record_live blocked caller for {:?}",
            t0.elapsed()
        );
        first_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("writer entered first write");

        // Rapid updates while disk write 0 is stalled must coalesce and not block.
        let t1 = Instant::now();
        let _ = tracker.record_live_at("main", g1, &status, "2026-12-22T00:00:02Z".into(), &path);
        let _ = tracker.record_live_at("main", g1, &status, "2026-12-22T00:00:03Z".into(), &path);
        let stop_seq = tracker.remove("main", g1, &path);
        assert!(t1.elapsed() < Duration::from_millis(200));

        // Release stalled first write and wait for clean stop flush.
        let _ = release_tx.send(());
        assert!(wait_writer_flushed(
            &writer,
            stop_seq,
            Duration::from_secs(2)
        ));
        assert!(!path.exists(), "clean stop must clear file in order");
        // 4 updates coalesced into at most 2 disk operations (write 0 + final remove).
        assert!(
            calls.load(Ordering::SeqCst) <= 2,
            "expected coalesced writes, got {}",
            calls.load(Ordering::SeqCst)
        );

        // Late callback from stopped generation g1 must never resurrect the file.
        let stale_seq =
            tracker.record_live_at("main", g1, &status, "2026-12-22T00:00:09Z".into(), &path);
        assert!(wait_writer_flushed(
            &writer,
            stale_seq,
            Duration::from_secs(2)
        ));
        assert!(!path.exists(), "stale generation must not resurrect entry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_streams_refresh_only_while_live_and_isolate_generations() {
        let dir =
            std::env::temp_dir().join(format!("isocast-live-streams-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.live-streams.json");

        let mut tracker = LiveStreamsTracker::default();
        let writer = tracker.writer_handle();
        let main_status: StreamStatus = serde_json::from_value(serde_json::json!({
            "id": "main",
            "state": "live",
            "service": "custom",
            "server": "rtmp://127.0.0.1:19350/live",
            "key_set": true
        }))
        .unwrap();
        let yt_status: StreamStatus = serde_json::from_value(serde_json::json!({
            "id": "yt",
            "state": "live",
            "service": "youtube",
            "server": "rtmps://a.rtmps.youtube.com/live2",
            "key_set": true
        }))
        .unwrap();

        let g_main_1 = tracker.register_generation("main");
        let g_yt = tracker.register_generation("yt");
        let _ = tracker.record_live_at(
            "main",
            g_main_1,
            &main_status,
            "2026-12-22T00:00:10Z".into(),
            &path,
        );
        let seq =
            tracker.record_live_at("yt", g_yt, &yt_status, "2026-12-22T00:00:10Z".into(), &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));

        // yt drops into Reconnecting; main stays Live. Refresh must update ONLY main.
        tracker.mark_reconnecting("yt", g_yt);
        let seq = tracker
            .touch_live_at("2026-12-22T00:00:25Z".into(), &path)
            .expect("main is still live");
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        let persisted: PersistedLiveStreams =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let main_entry = persisted
            .destinations
            .iter()
            .find(|d| d.id == "main")
            .unwrap();
        let yt_entry = persisted
            .destinations
            .iter()
            .find(|d| d.id == "yt")
            .unwrap();
        assert_eq!(main_entry.at, "2026-12-22T00:00:25Z");
        assert_eq!(yt_entry.at, "2026-12-22T00:00:10Z");

        // When no destination is Live, touch_live_at does nothing.
        tracker.mark_reconnecting("main", g_main_1);
        assert!(
            tracker
                .touch_live_at("2026-12-22T00:00:40Z".into(), &path)
                .is_none()
        );

        // Replacement generation g_main_2 goes live; stopping old g_main_1 must NOT erase g_main_2.
        let g_main_2 = tracker.register_generation("main");
        let seq = tracker.record_live_at(
            "main",
            g_main_2,
            &main_status,
            "2026-12-22T00:01:00Z".into(),
            &path,
        );
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        let seq = tracker.remove("main", g_main_1, &path);
        assert!(wait_writer_flushed(&writer, seq, Duration::from_secs(2)));
        let persisted: PersistedLiveStreams =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let main_entry = persisted
            .destinations
            .iter()
            .find(|d| d.id == "main")
            .unwrap();
        assert_eq!(main_entry.at, "2026-12-22T00:01:00Z");

        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(crate) struct JoinOnDrop {
        on_drop: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Drop for JoinOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.on_drop.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn failed_test_output(daemon: &Arc<Daemon>, id: &str, server: &str) -> Output {
        let (on_drop_tx, on_drop_rx) = std::sync::mpsc::channel();
        let peer_daemon = daemon.clone();
        let sender = thread::spawn(move || {
            // Wait until `Output` begins dropping, then take `daemon.state.read()`
            // exactly as `PeerActive` does on the sender thread.
            let _ = on_drop_rx.recv();
            let _guard = peer_daemon.state.read();
        });
        let status: StreamStatus = serde_json::from_value(serde_json::json!({
            "id": id,
            "state": "failed",
            "service": "custom",
            "server": server,
            "key_set": true,
            "last_error": "connection refused"
        }))
        .unwrap();
        Output::TestJoin {
            status: Box::new(status),
            _join: JoinOnDrop {
                on_drop: Some(on_drop_tx),
                thread: Some(sender),
            },
        }
    }

    /// Reproduces the AB-BA deadlock where dropping a failed `Output` while
    /// holding `daemon.state` joins a sender thread waiting on
    /// `daemon.state.read()` (the `PeerActive` check).
    #[test]
    fn replacing_or_removing_failed_stream_does_not_deadlock_with_peer_check() {
        let dir =
            std::env::temp_dir().join(format!("isocast-deadlock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let daemon = Arc::new(Daemon::default());
        let setup: Setup = serde_json::from_value(serde_json::json!({
            "version": 1,
            "name": "deadlock",
            "canvas": { "width": 640, "height": 360, "fps": 30 },
            "recording": { "folder": "/tmp", "program": { "enabled": false, "encoder": { "codec": "h264" } } },
            "sources": [{ "id": "bars", "kind": "test_pattern" }],
            "scenes": [{ "id": "main", "name": "Main", "items": [{ "source": "bars", "rect": { "x": 0, "y": 0, "width": 640, "height": 360 } }] }],
            "stream": {
                "service": "custom",
                "server": "rtmp://127.0.0.1:19350/live",
                "destinations": [
                    { "id": "yt", "service": "custom", "server": "rtmp://127.0.0.1:19351/live" }
                ]
            }
        }))
        .unwrap();
        {
            let mut state = daemon.state.lock();
            state.file = crate::store::Store::new(dir.join("setup.toml"));
            state.setup = Some(setup);
            state.revision = 1;
            state.scene = Some("main".into());
            state.streams.push((
                "yt".into(),
                failed_test_output(&daemon, "yt", "rtmp://127.0.0.1:19351/live"),
            ));
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let rm_daemon = daemon.clone();
        thread::spawn(move || {
            let res = rm_daemon.stream_destination_remove("yt".into(), CanvasId::Main);
            let _ = done_tx.send(res);
        });

        let result = done_rx.recv_timeout(Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => panic!("stream_destination_remove failed: {err:?}"),
            Err(_) => panic!("deadlocked: stream was dropped while holding daemon.state"),
        }
    }

    #[test]
    fn stream_start_replacing_failed_stream_does_not_deadlock_with_peer_check() {
        let daemon = Arc::new(Daemon::default());
        daemon.state.lock().streams.push((
            "a".into(),
            failed_test_output(&daemon, "a", "rtmp://127.0.0.1:19350/live"),
        ));

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let start_daemon = daemon.clone();
        thread::spawn(move || {
            let mut replaced = Vec::new();
            {
                let mut state = start_daemon.state.lock();
                replaced.extend(take_slot(&mut state.streams, "a"));
            }
            drop(replaced);
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("deadlocked: superseded stream dropped while holding daemon.state");
        assert!(daemon.state.read().streams.is_empty());
    }

    #[test]
    fn key_status_cache_respects_ttl_epoch_revision_and_limit() {
        let mut cache = KeyStatusCache::new();
        let t0 = Instant::now();
        cache.insert("twitch", 1, 10, t0, (false, None));
        assert_eq!(cache.get("twitch", 1, 10, t0), Some((false, None)));
        assert_eq!(cache.get("twitch", 1, 11, t0), None);
        assert_eq!(cache.get("twitch", 1, 10, t0 + crate::KEY_RECHECK), None);
        cache.insert("twitch", 2, 10, t0, (true, None));
        cache.insert("twitch", 1, 10, t0, (false, None));
        assert_eq!(cache.get("twitch", 2, 10, t0), Some((true, None)));
        assert_eq!(cache.get("twitch", 3, 10, t0), None);

        for i in 0..(KEY_STATUS_CACHE_LIMIT + 8) {
            cache.insert(
                &format!("acct-{i}"),
                3,
                1,
                t0 + Duration::from_millis(i as u64),
                (false, None),
            );
        }
        assert_eq!(cache.entries.len(), KEY_STATUS_CACHE_LIMIT);
        assert!(
            cache
                .get("acct-0", 3, 1, t0 + Duration::from_secs(1))
                .is_none()
        );

        let before = current_key_epoch();
        crate::forget_key_problem();
        let after = current_key_epoch();
        assert!(after > before);
    }

    #[test]
    fn stream_stop_cancels_in_flight_start_and_stopping_guard_wakes_waiters() {
        let daemon = Daemon::default();
        let main_slots = vec!["main".to_string(), "yt".to_string()];
        let vert_slots = vec!["vertical:main".to_string()];
        let (main_token, vert_token, main_id, vert_id) = {
            let mut state = daemon.state.lock();
            let mt = state
                .stream_reported
                .stop_token(CanvasId::Main, &main_slots);
            let vt = state
                .stream_reported
                .stop_token(CanvasId::Vertical, &vert_slots);
            let mid = state.stream_reported.reserve_starting(&main_slots);
            let vid = state.stream_reported.reserve_starting(&vert_slots);
            state.streams_starting = 2;
            (mt, vt, mid, vid)
        };
        let main_guard = StartingGuard {
            daemon: &daemon,
            start_id: main_id,
            slots: main_slots,
            active: true,
        };
        let vert_guard = StartingGuard {
            daemon: &daemon,
            start_id: vert_id,
            slots: vert_slots,
            active: true,
        };
        {
            let mut state = daemon.state.lock();
            state
                .stream_reported
                .bump_stop(CanvasId::Main, &["yt".to_string()]);
            assert!(!state.stream_reported.is_slot_cancelled("main", &main_token));
            assert!(state.stream_reported.is_slot_cancelled("yt", &main_token));
            assert!(
                !state
                    .stream_reported
                    .is_slot_cancelled("vertical:main", &vert_token)
            );
        }
        let _ = daemon.stream_stop(StreamStartParams {
            only: Vec::new(),
            canvas: CanvasId::Vertical,
        });
        {
            let state = daemon.state.read();
            assert!(state.stream_reported.is_canvas_cancelled(&vert_token));
            assert!(!state.stream_reported.is_slot_cancelled("main", &main_token));
        }
        drop(main_guard);
        drop(vert_guard);
        assert_eq!(daemon.state.read().streams_starting, 0);
        assert!(!daemon.state.read().stream_reported.is_starting("main"));

        let wait = daemon
            .state
            .lock()
            .stream_reported
            .begin_stopping(&["main".to_string()]);
        let guard = StoppingGuard {
            daemon: &daemon,
            slots: vec!["main".to_string()],
            wait: wait.clone(),
        };
        drop(guard);
        assert!(
            wait.wait_until(
                Instant::now() + Duration::from_secs(1),
                &daemon.shutting_down,
            )
            .is_ok()
        );
        assert!(
            daemon
                .state
                .read()
                .stream_reported
                .stopping_waits(&["main".to_string()])
                .is_empty()
        );
    }

    #[test]
    fn stream_cue_counters_advance_only_on_first_live_per_batch() {
        let test_output = |id: &str, state: &str| -> Output {
            let status: StreamStatus = serde_json::from_value(serde_json::json!({
                "id": id,
                "state": state,
                "service": "custom",
                "server": "rtmp://127.0.0.1:1935/live",
                "key_set": true
            }))
            .unwrap();
            if state == "failed" {
                Output::Failed(Box::new(status))
            } else {
                Output::TestJoin {
                    status: Box::new(status),
                    _join: JoinOnDrop {
                        on_drop: None,
                        thread: None,
                    },
                }
            }
        };
        let mut state = State::default();
        let batch1 = Arc::new(AtomicBool::new(false));
        state
            .streams
            .push(("a".into(), test_output("a", "connecting")));
        state
            .streams
            .push(("b".into(), test_output("b", "connecting")));
        state
            .streams
            .push(("bad".into(), test_output("bad", "failed")));
        state
            .stream_reported
            .install_cue_slot("a".into(), 1, batch1.clone());
        state
            .stream_reported
            .install_cue_slot("b".into(), 2, batch1);

        // Connecting and failed outputs keep waiting cues bound to the first run.
        assert!(!state.streaming_started());
        assert!(!state.streaming_started_on(CanvasId::Main));
        assert_eq!(state.output_run, 0);
        assert_eq!(state.cue_show(), 1);
        assert!(!state.note_stream_live(CanvasId::Main, "a", 99));
        assert!(!state.note_stream_live(CanvasId::Main, "bad", 1));
        assert_eq!(state.stream_starts.get(&CanvasId::Main), None);

        // First Live in batch 1 starts the show and canvas batch once.
        state.streams[0].1 = test_output("a", "live");
        assert!(state.note_stream_live(CanvasId::Main, "a", 1));
        assert!(state.note_stream_live(CanvasId::Main, "a", 1));
        assert!(state.streaming_started_on(CanvasId::Main));
        assert_eq!(state.output_run, 1);
        assert_eq!(state.cue_show(), 1);
        assert_eq!(state.stream_starts.get(&CanvasId::Main), Some(&1));

        // A sibling in the same batch going Live shares the batch counter.
        state.streams[1].1 = test_output("b", "live");
        assert!(state.note_stream_live(CanvasId::Main, "b", 2));
        assert_eq!(state.stream_starts.get(&CanvasId::Main), Some(&1));

        // A second start's failed/connecting destination does not orphan batch 1;
        // reaching Live advances stream_starts while keeping the same show.
        let batch2 = Arc::new(AtomicBool::new(false));
        state.streams.push(("c".into(), test_output("c", "failed")));
        state
            .stream_reported
            .install_cue_slot("c".into(), 3, batch2);
        assert!(!state.note_stream_live(CanvasId::Main, "c", 3));
        assert_eq!(state.stream_starts.get(&CanvasId::Main), Some(&1));
        state.streams[3].1 = test_output("c", "live");
        assert!(state.note_stream_live(CanvasId::Main, "c", 3));
        assert_eq!(state.stream_starts.get(&CanvasId::Main), Some(&2));
        assert_eq!(state.output_run, 1);

        // Reconnecting after Live remains started; removing all streams ends the show.
        state.streams[0].1 = test_output("a", "reconnecting");
        state.streams.truncate(1);
        assert!(state.streaming_started_on(CanvasId::Main));
        assert_eq!(state.cue_show(), 1);
        state.streams.clear();
        state.stream_reported.remove_cue_slot("a");
        assert!(!state.streaming_started());
        assert_eq!(state.cue_show(), 2);
        assert!(!state.note_stream_live(CanvasId::Main, "a", 1));
    }
}
