//! Setup versions. Enqueue in the same critical section as the revision
//! increment. One writer handles disk I/O, retention and reads in that order;
//! a history request sees prior edits even if their normal saves raced.

mod document;
mod journal;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use chrono::{SecondsFormat, Utc};
use isocast_protocol::Setup;
use isocast_protocol::api::{ApplyParams, Event, RpcError};
use isocast_protocol::caller::Origin;
use isocast_protocol::change::Change;
use isocast_protocol::history::*;

use crate::{Daemon, SAVE_QUIET, State, callers, failed};
use journal::Journal;

#[derive(Default)]
pub(super) struct History {
    tx: OnceLock<mpsc::SyncSender<Command>>,
    error: parking_lot::Mutex<Option<String>>,
    // Checkpoints and protected no-op undos advance the history head
    // without incrementing the setup revision. Serialize these with restore.
    restoring: parking_lot::Mutex<()>,
}

const BACKLOG: usize = 256;
pub(super) type Receipt = mpsc::Receiver<Result<String, String>>;
type Query = Box<dyn FnOnce(&mut Writer) + Send>;

enum Command {
    Record(Box<Snapshot>),
    Query { settle: bool, run: Query },
    Stop(mpsc::Sender<()>),
}

struct Snapshot {
    version: HistoryVersion,
    profile: String,
    setup: Arc<Setup>,
    startup: bool,
    reply: Option<mpsc::Sender<Result<String, String>>>,
    gap_before: bool,
    undo: bool,
    live: bool,
    when: Instant,
    peer: Option<String>,
}

fn collection(state: &State) -> String {
    state
        .file
        .current()
        .map_or_else(|| "default".into(), |f| f.collection.clone())
}

fn profile(state: &State) -> String {
    state
        .file
        .current()
        .map_or_else(|| "default".into(), |f| f.profile.clone())
}

fn hidden_in(setup: &Setup) -> Vec<isocast_protocol::HiddenApp> {
    setup
        .sources
        .iter()
        .filter_map(|source| match &source.kind {
            isocast_protocol::SourceKind::Display(display) => Some(&display.hidden_apps),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

impl Snapshot {
    fn new(state: &State, setup: Arc<Setup>, by: Option<String>, message: Option<String>) -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let caller = callers::current();
        let peer = caller.by();
        let origin = match caller.origin {
            Origin::Local => "local",
            Origin::Remote { .. } => "remote",
            Origin::ObsWebsocket { .. } => "obs-websocket",
        };
        Self {
            profile: profile(state),
            setup,
            version: HistoryVersion {
                id: callers::session_token(NUMBER.fetch_add(1, Ordering::Relaxed)),
                at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                by: by
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .or_else(callers::request_by)
                    // The engine's own label, not one a client or plugin may claim.
                    .filter(|v| callers::is_local_owner() || v != "engine")
                    .or_else(|| peer.clone())
                    .or_else(|| crate::PluginCaller::current().map(|id| format!("plugin {id}")))
                    .unwrap_or_else(|| "engine".into()),
                origin: origin.into(),
                message: message.unwrap_or_default(),
                name: None,
                summary: Vec::new(),
                revision: state.revision,
                collection: collection(state),
                restored_from: None,
            },
            startup: false,
            reply: None,
            gap_before: false,
            live: false,
            when: Instant::now(),
            undo: false,
            peer,
        }
    }

    fn event(&self) -> Event {
        Event::SetupChanged {
            revision: self.version.revision,
            by: self.peer.clone(),
            version: Some(self.version.id.clone()),
        }
    }
}

// A failed write never advances undo. Retry the exact edits in order, even
// if the directory couldn't be opened when the daemon started.
struct Writer {
    daemon: Weak<Daemon>,
    dir: PathBuf,
    journal: Option<Journal>,
    unsaved: VecDeque<Snapshot>,
    error: Option<String>,
}

impl Writer {
    fn report(&mut self, error: Option<anyhow::Error>) {
        let message = error.map(|error| {
            format!(
                "Cannot save setup history at {}: {error:#}",
                self.dir.display()
            )
        });
        if self.error == message {
            return;
        }
        self.error.clone_from(&message);
        if let Some(daemon) = self.daemon.upgrade() {
            *daemon.history.error.lock() = message.clone();
            if let Some(message) = message {
                isocast_diagnostics::diagnostic!("warn"; "{message}");
                daemon.send_event(Event::Warning { message });
            }
        }
    }

    fn drain(&mut self, flush: bool, compact_all: bool) -> Result<()> {
        let journal = match &mut self.journal {
            Some(journal) => journal,
            slot @ None => slot.insert(Journal::open(self.dir.clone())?),
        };
        while let Some(snapshot) = self.unsaved.front() {
            let added = journal.append(snapshot)?;
            // Confirm the last retried write before acknowledging recovery.
            if self.error.is_some() && self.unsaved.len() == 1 {
                journal.flush()?;
            }
            let snapshot = self.unsaved.pop_front().unwrap();
            if !added {
                continue;
            }
            // Live steps, startup and retries have no waiting apply. Send
            // just the version event, without refreshing the engine twice.
            let notified = snapshot
                .reply
                .as_ref()
                .is_some_and(|reply| reply.send(Ok(snapshot.version.id.clone())).is_ok());
            if !notified && let Some(daemon) = self.daemon.upgrade() {
                daemon.send_event(snapshot.event());
            }
        }
        if compact_all {
            journal.flush_all()?;
        } else if flush || self.error.is_some() {
            journal.flush()?;
        }
        Ok(())
    }

    fn retry(&mut self, flush: bool) {
        let result = self.drain(flush, false);
        self.report(result.err());
    }

    fn finish_and_compact(&mut self) {
        let result = self.drain(true, true);
        self.report(result.err());
    }

    fn record(&mut self, snapshot: Snapshot) {
        // Keep a bounded backlog during extended outages. Never let undo
        // step across an edit we could no longer hold in memory.
        if self.unsaved.len() == BACKLOG {
            self.unsaved.pop_front();
            if let Some(next) = self.unsaved.front_mut() {
                next.gap_before = true;
            }
        }
        self.unsaved.push_back(snapshot);
        self.retry(false);
        if let Some(error) = &self.error
            && let Some(reply) = self.unsaved.back_mut().and_then(|s| s.reply.take())
        {
            let _ = reply.send(Err(error.clone()));
        }
    }

    fn checkpoint(&mut self, snapshot: Snapshot) -> Result<bool> {
        self.journal(true)?.check_room_for_checkpoint()?;
        self.journal(true)?.append(&snapshot).map_err(|error| {
            let detail = format!(
                "Cannot save setup history at {}: {error:#}",
                self.dir.display()
            );
            self.report(Some(error));
            anyhow!(detail)
        })
    }

    fn journal(&mut self, require_saved: bool) -> Result<&mut Journal> {
        if let Some(error) = &self.error
            && (self.journal.is_none() || require_saved)
        {
            anyhow::bail!("{error}. Wait for unsaved changes to be saved, then retry.");
        }
        self.journal
            .as_mut()
            .ok_or_else(|| anyhow!("setup history is unavailable"))
    }
}

fn writer(mut worker: Writer, rx: mpsc::Receiver<Command>) {
    worker.retry(false);
    let mut pending: Option<Snapshot> = None;
    loop {
        // The regular saver has a one-second safety flush during long drags.
        // Here only *quiet* ends a gesture, even if the drag lasts minutes.
        let next = if let Some(last) = &pending {
            rx.recv_timeout(SAVE_QUIET.saturating_sub(last.when.elapsed()))
        } else if worker.error.is_some() {
            rx.recv_timeout(Duration::from_secs(1))
        } else if worker.journal.as_ref().is_some_and(Journal::dirty) {
            rx.recv_timeout(Duration::from_millis(250))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let settle = match &next {
            Ok(Command::Record(s)) => {
                !s.live
                    || pending.as_ref().is_some_and(|prev| {
                        prev.version.by != s.version.by
                            || prev.peer != s.peer
                            || prev.version.origin != s.version.origin
                            || prev.version.collection != s.version.collection
                            || prev.profile != s.profile
                            || s.when.duration_since(prev.when) >= SAVE_QUIET
                    })
            }
            Ok(Command::Query { settle, .. }) => {
                *settle
                    || pending
                        .as_ref()
                        .is_some_and(|s| s.when.elapsed() >= SAVE_QUIET)
            }
            _ => true,
        };
        if settle && let Some(s) = pending.take() {
            worker.record(s);
        }
        match next {
            Ok(Command::Record(s)) if s.live => pending = Some(*s),
            Ok(Command::Record(s)) => worker.record(*s),
            Ok(Command::Query { run, .. }) => {
                if worker.error.is_some() {
                    worker.retry(true);
                }
                run(&mut worker)
            }
            Ok(Command::Stop(done)) => {
                worker.finish_and_compact();
                let _ = done.send(());
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                worker.finish_and_compact();
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => worker.retry(true),
        }
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

fn check_length(field: &str, value: Option<&str>, max: usize) -> Result<(), RpcError> {
    if value.is_some_and(|v| v.chars().count() > max) {
        return Err(invalid(format!("{field}: at most {max} characters")));
    }
    Ok(())
}

pub(super) fn check_labels(by: Option<&str>, message: Option<&str>) -> Result<(), RpcError> {
    check_length("by", by, 80)?;
    check_length("message", message, 500)?;
    check_printable("by", by)?;
    check_printable("message", message)
}

/// These are printed in terminals: no escape sequences.
fn check_printable(field: &str, value: Option<&str>) -> Result<(), RpcError> {
    if value.is_some_and(|v| v.chars().any(|c| c.is_control() && c != '\n' && c != '\t')) {
        return Err(invalid(format!(
            "{field}: control characters aren't allowed"
        )));
    }
    Ok(())
}

fn receive<T>(rx: mpsc::Receiver<Result<T>>) -> Result<T, RpcError> {
    rx.recv()
        .map_err(|_| failed(anyhow!("setup history writer stopped")))?
        .map_err(failed)
}

impl History {
    pub(super) fn error(&self) -> Option<String> {
        self.error.lock().clone()
    }

    fn enqueue(&self, command: Command) -> Result<(), RpcError> {
        self.tx
            .get()
            .ok_or_else(|| failed(anyhow!("setup history unavailable")))?
            .try_send(command)
            .map_err(|err| {
                let reason = match err {
                    mpsc::TrySendError::Full(_) => {
                        "queue full; try again after pending changes have saved"
                    }
                    mpsc::TrySendError::Disconnected(_) => "writer stopped",
                };
                failed(anyhow!("setup history: {reason}"))
            })
    }

    fn query<T: Send + 'static>(
        &self,
        settle: bool,
        f: impl FnOnce(&mut Writer) -> Result<T> + Send + 'static,
    ) -> Result<mpsc::Receiver<Result<T>>, RpcError> {
        let (tx, rx) = mpsc::channel();
        self.enqueue(Command::Query {
            settle,
            run: Box::new(move |worker| {
                let _ = tx.send(f(worker));
            }),
        })?;
        Ok(rx)
    }

    pub(super) fn stop(&self) {
        if let Some(writer) = self.tx.get() {
            let (done, rx) = mpsc::channel();
            if writer.send(Command::Stop(done)).is_ok() {
                let _ = rx.recv();
            }
        }
    }

    // Recovery never waits under the daemon's state lock. The normal save
    // and the history append run concurrently; collect only this edit's result.
    pub(super) fn finish(
        &self,
        receipt: Option<Receipt>,
        notes: &mut Vec<String>,
    ) -> Option<String> {
        let result = receipt.map(|receipt| receipt.recv_timeout(Duration::from_millis(250)));
        let warning = match result {
            Some(Ok(Ok(id))) => return Some(id),
            Some(Ok(Err(error))) => Some(error),
            Some(Err(mpsc::RecvTimeoutError::Timeout)) => {
                Some("Setup history save is still pending.".to_owned())
            }
            Some(Err(_)) => Some("Setup history writer stopped.".to_owned()),
            None => self.error.lock().clone(),
        };
        if let Some(warning) = warning {
            notes.push(warning);
        }
        None
    }

    fn record(&self, mut snapshot: Snapshot, notes: &mut Vec<String>) -> Option<Receipt> {
        let receipt = (!snapshot.live).then(|| {
            let (tx, rx) = mpsc::channel();
            snapshot.reply = Some(tx);
            rx
        });
        if let Err(error) = self.enqueue(Command::Record(Box::new(snapshot))) {
            notes.push(format!(
                "Change is live but could not be added to history: {}",
                error.message
            ));
            return None;
        }
        receipt
    }

    pub(super) fn changed(
        &self,
        state: &State,
        setup: Arc<Setup>,
        params: Edit,
        notes: &mut Vec<String>,
    ) -> Option<Receipt> {
        let mut snapshot = Snapshot::new(state, setup, params.by, params.message);
        snapshot.live = params.live;
        if let Some(restore) = params.restore {
            snapshot.version.restored_from = Some(restore.from);
            snapshot.undo = restore.undo;
            snapshot.version.summary = restore.kept;
        }
        self.record(snapshot, notes)
    }

    pub(super) fn switched(&self, state: &State, notes: &mut Vec<String>) -> Option<Receipt> {
        let pair = state.file.current()?;
        let message = format!(
            "Switched to collection {} and profile {}",
            pair.collection, pair.profile
        );
        let snapshot = Snapshot::new(state, Arc::new(state.setup.clone()?), None, Some(message));
        self.record(snapshot, notes)
    }
}

pub(super) struct Edit {
    pub by: Option<String>,
    pub message: Option<String>,
    pub live: bool,
    pub restore: Option<Restore>,
}

pub(super) struct Restore {
    from: String,
    undo: bool,
    cover: Arc<isocast_engine::cover::Cover>,
    pub dry_run: bool,
    pub kept: Vec<String>,
}

impl Restore {
    /// Called with the same state lock as the final plan and engine update.
    /// A stream, recording, replay buffer or Cover may have started since the
    /// version was read.
    pub(super) fn protect_mutes(&mut self, state: &State, change: &mut Change) {
        let live_audio = state.on_air() || state.replay.active();
        let keep_cover_mute = live_audio || self.cover.is_on();
        if !keep_cover_mute {
            return;
        }
        let (Some(current), Change::Setup(target)) = (&state.setup, change) else {
            return;
        };
        if live_audio {
            for source in &mut target.sources {
                if !source.audio.muted
                    && let Some(old) = current.source(&source.id)
                    && old.audio.muted
                {
                    source.audio.muted = true;
                    let name = old.name.as_deref().unwrap_or(&old.id);
                    self.kept.push(format!("{name} stays muted"));
                }
            }
        }
        if current.cover.mute && !target.cover.mute {
            target.cover.mute = true;
            self.kept.push("Cover keeps muting microphones".into());
        }
    }

    /// The same for apps hidden in display sources.
    pub(super) fn keep_hidden(&mut self, state: &State, change: &mut Change) {
        if let Change::Setup(target) = change {
            self.kept.extend(crate::hidden_apps::keep(state, target));
        }
    }
}

impl Daemon {
    pub(super) fn start_history(self: &Arc<Self>) {
        let dir = self.state.read().file.root().join("history");
        let (tx, rx) = mpsc::sync_channel(BACKLOG);
        let worker = Writer {
            daemon: Arc::downgrade(self),
            dir: dir.clone(),
            journal: None,
            unsaved: VecDeque::new(),
            error: None,
        };
        let spawned = std::thread::Builder::new()
            .name("setup history".into())
            .spawn(move || writer(worker, rx));
        if let Err(error) = spawned {
            let message = format!("Cannot save setup history at {}: {error}", dir.display());
            *self.history.error.lock() = Some(message.clone());
            self.send_event(Event::Warning { message });
            return;
        }
        let _ = self.history.tx.set(tx);
        let state = self.state.read();
        if let Some(setup) = &state.setup {
            let mut initial = Snapshot::new(
                &state,
                Arc::new(setup.clone()),
                None,
                Some("Loaded setup from disk".into()),
            );
            initial.startup = true;
            if let Err(err) = self.history.enqueue(Command::Record(Box::new(initial))) {
                *self.history.error.lock() = Some(err.message);
            }
        }
    }

    pub(super) fn history_list(&self, params: HistoryListParams) -> Result<HistoryList, RpcError> {
        receive(
            self.history
                .query(false, move |worker| worker.journal(false)?.list(params))?,
        )
    }

    pub(super) fn history_diff(&self, params: HistoryDiffParams) -> Result<HistoryDiff, RpcError> {
        let live = if params.to.is_none() {
            let state = self.state.read();
            Some(
                state
                    .setup
                    .clone()
                    .ok_or_else(|| state.no_setup("nothing to compare with"))?,
            )
        } else {
            None
        };
        receive(self.history.query(false, move |worker| {
            let journal = worker.journal(false)?;
            let old = journal.document(&params.from)?;
            let new = match live {
                Some(live) => document::project(&live)?,
                None => journal.document(&params.to.unwrap_or_default())?,
            };
            Ok(document::compare(old, new))
        })?)
    }

    pub(super) fn history_checkpoint(
        &self,
        params: HistoryCheckpointParams,
    ) -> Result<HistoryCheckpoint, RpcError> {
        let _guard = self.history.restoring.lock();
        let name = params.name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(invalid("name: give 1 to 80 characters"));
        }
        check_length("note", params.note.as_deref(), 500)?;
        check_printable("name", Some(name))?;
        check_printable("note", params.note.as_deref())?;
        let state = self.state.read();
        let setup = state
            .setup
            .clone()
            .ok_or_else(|| state.no_setup("nothing to checkpoint"))?;
        let mut snapshot = Snapshot::new(&state, Arc::new(setup), None, params.note);
        snapshot.version.name = Some(name.into());
        let event = snapshot.event();
        let version = snapshot.version.id.clone();
        let response = self
            .history
            .query(true, move |worker| worker.checkpoint(snapshot))?;
        drop(state);
        receive(response)?;
        self.send_event(event);
        Ok(HistoryCheckpoint { version })
    }

    pub(super) fn history_undo(
        &self,
        params: HistoryUndoParams,
    ) -> Result<HistoryRestored, RpcError> {
        self.restore(None, params.steps.unwrap_or(1), params.expected)
    }

    pub(super) fn history_restore(
        &self,
        mut params: HistoryRestoreParams,
    ) -> Result<HistoryRestored, RpcError> {
        let expected = params.expected.take();
        self.restore(Some(params), 0, expected)
    }

    fn restore(
        &self,
        params: Option<HistoryRestoreParams>,
        steps: usize,
        expected: Option<String>,
    ) -> Result<HistoryRestored, RpcError> {
        let _guard = self.history.restoring.lock();
        let state = self.state.read();
        let revision = state.revision;
        let live = Arc::new(
            state
                .setup
                .clone()
                .ok_or_else(|| state.no_setup("nothing to restore over"))?,
        );
        let collection = collection(&state);
        let profile = profile(&state);
        let mut hidden_now = state.hidden_while_watched.clone();
        hidden_now.extend(hidden_in(&live));
        let undo = params.is_none();
        let dry_run = params.as_ref().is_some_and(|p| p.dry_run);
        let partial = params.as_ref().is_some_and(|p| p.only.is_some());
        let version = params.as_ref().map(|p| p.version.clone());
        let current = live.clone();
        let requested_head = expected.clone();
        let response = self
            .history
            .query(undo || expected.is_some(), move |worker| {
                let journal = worker.journal(undo || expected.is_some())?;
                if let Some(expected) = expected {
                    journal.check_expected(&expected)?;
                }
                journal.target(&collection, &profile, version, steps, partial, &current)
            })?;
        drop(state);
        let target = receive(response)?;
        let from = target.id;
        let requested = params.as_ref().and_then(|p| p.revision).unwrap_or(revision);
        if requested != revision {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: format!(
                    "revision: the live setup is at {revision}, not {requested}; plan the restore again"
                ),
            });
        }
        let setup = document::restore(&live, target.snapshot, params.and_then(|p| p.only))
            .map_err(failed)?;
        let message = if undo {
            format!("Undo to {from}")
        } else {
            format!("Restore {from}")
        };
        // Only a person (handled by `hidden_apps::by_person`) may freely bring
        // back a hidden app's window on air. Let a local non-plugin caller
        // bypass `revealed()` solely on a direct one-step undo of its own
        // edit when the target snapshot already hid every currently hidden app.
        let target_hidden = hidden_in(&setup);
        let allow_restoring = callers::is_local_owner()
            && undo
            && steps == 1
            && callers::request_by()
                .as_deref()
                .is_some_and(|by| by != "engine" && target.undone_by.as_deref() == Some(by))
            && hidden_now
                .iter()
                .all(|app| target_hidden.iter().any(|h| h.is(&app.id)));
        let _restoring = allow_restoring.then(crate::hidden_apps::Restoring::enter);
        let result = self.apply_inner(
            ApplyParams {
                revision,
                change: Change::Setup(Box::new(setup)),
                live: false,
                by: None,
                message: Some(message),
            },
            Some(Restore {
                from,
                undo,
                cover: self.cover.gate.clone(),
                dry_run,
                kept: Vec::new(),
            }),
        );
        // An ordinary edit can win between reading the version and taking
        // the apply lock. Its snapshot was queued under that lock. Explain
        // the conflict just as we would for an already stale request.
        if let Err(error) = &result
            && error.code == RpcError::WRONG_STATE
            && let Some(id) = requested_head
        {
            receive(self.history.query(true, move |worker| {
                worker.journal(true)?.check_expected(&id)
            })?)?;
        }
        let (applied, planned) = result?;
        // Report the exact normalized setup the planner accepted, including
        // any layout adjustments, without racing another apply or leaking URLs.
        let changes = match planned {
            Some(setup) => {
                document::compare(
                    document::project(&live).map_err(failed)?,
                    document::project(&setup).map_err(failed)?,
                )
                .changes
            }
            None => Vec::new(),
        };
        Ok(HistoryRestored {
            applied: !dry_run && !applied.changes.is_empty(),
            changes,
            version: applied.version,
            notes: applied.notes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::SourceKind;
    use isocast_protocol::caller::Caller;

    #[test]
    fn remote_restore_preview_and_undo_cannot_change_developer_mode() {
        let root =
            std::env::temp_dir().join(format!("isocast-restore-{}", callers::session_token(0)));
        let daemon = Arc::new(Daemon::default());
        let mut setup = Setup::quick(&["test-pattern".into(), "tone".into()]).unwrap();
        setup.developer.enabled = true;
        {
            let mut state = daemon.state.lock();
            state.file = crate::store::Store::new(root.join("setup.toml"));
            state.setup = Some(setup.clone());
        }
        daemon.start_history();
        let before = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        setup.developer.enabled = false;
        daemon.state.lock().setup = Some(setup);
        let _entered = callers::enter(Caller {
            origin: Origin::Remote {
                client_id: "controller".into(),
                name: "Desk".into(),
                addr: "127.0.0.1:9000".parse().unwrap(),
            },
        });
        daemon
            .history_checkpoint(HistoryCheckpointParams {
                name: "Safe".into(),
                note: None,
            })
            .unwrap();
        let latest = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(
            (latest.origin.as_str(), latest.by.as_str()),
            ("remote", "Desk")
        );
        for dry_run in [true, false] {
            let err = daemon
                .history_restore(HistoryRestoreParams {
                    version: before.id.clone(),
                    expected: None,
                    revision: None,
                    only: None,
                    dry_run,
                })
                .unwrap_err();
            assert_eq!(err.code, RpcError::NOT_PERMITTED);
            assert!(err.message.contains("developer"));
        }
        assert_eq!(
            daemon.history_undo(Default::default()).unwrap_err().code,
            RpcError::NOT_PERMITTED
        );
        assert_eq!(
            daemon
                .history_list(Default::default())
                .unwrap()
                .versions
                .len(),
            2
        );
        daemon.history.stop();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Two display sources that hide these apps.
    fn screens(desk: &[&str], side: &[&str]) -> Setup {
        let apps = |ids: &[&str]| -> Vec<serde_json::Value> {
            let app = |id: &&str| serde_json::json!({ "id": id, "name": id.replace("com.", "") });
            ids.iter().map(app).collect()
        };
        let mut setup = serde_json::to_value(Setup::quick(&["tone".into()]).unwrap()).unwrap();
        let sources = setup["sources"].as_array_mut().unwrap();
        for (id, ids) in [("desk", desk), ("side", side)] {
            sources.push(serde_json::json!({
                "id": id, "kind": "display", "display": id, "hidden_apps": apps(ids),
            }));
        }
        setup["recording"]["folder"] = "/tmp/isocast-hidden-apps-test".into();
        serde_json::from_value(setup).unwrap()
    }

    fn hides(setup: &Setup, id: &str) -> Vec<String> {
        match &setup.source(id).unwrap().kind {
            SourceKind::Display(d) => d.hidden_apps.iter().map(|app| app.id.clone()).collect(),
            _ => panic!("{id} is no display"),
        }
    }

    #[test]
    fn a_hidden_app_is_kept_refused_or_carried_along() {
        use crate::hidden_apps::{
            carry_hidden, check_unsupported, keep_hidden, revealed, uncovered,
        };
        let now = screens(&["com.chat", "com.mail"], &[]);

        // An older version that hid less, and one more.
        let mut older = screens(&["com.Mail", "com.notes"], &["com.notes"]);
        let kept = keep_hidden(Some(&now), &mut older);
        assert_eq!(kept, ["chat stays hidden in desk"]);
        assert_eq!(hides(&older, "desk"), ["com.Mail", "com.notes", "com.chat"]);
        assert_eq!(hides(&older, "side"), ["com.notes"]);
        assert!(keep_hidden(None, &mut screens(&[], &[])).is_empty());

        // A source of the app itself, by any of its names; the list's own
        // name for it may be anything.
        let with = |id: &str, kind: &str, app: &str| {
            let mut setup = now.clone();
            setup.sources.retain(|source| source.id != id);
            let source = serde_json::json!({ "id": id, "kind": kind, "app": app });
            setup.sources.push(serde_json::from_value(source).unwrap());
            setup
        };
        let hidden = || match &now.source("desk").unwrap().kind {
            SourceKind::Display(desk) => desk.hidden_apps.clone(),
            _ => panic!(),
        };
        let really = |app: &isocast_protocol::HiddenApp| {
            Some(isocast_protocol::HiddenApp {
                id: app.id.clone(),
                name: if app.is("com.chat") { "Talk" } else { "" }.into(),
            })
        };
        for (id, kind, app, refused) in [
            ("new", "window", "Chat", true),
            ("new", "window", "tal", true),
            ("new", "application", "COM.chat", true),
            ("new", "application", "com.chat.popup", true),
            ("desk", "window", "com.mail", true),
            ("new", "window", "com.chatter", false),
            ("new", "application", "Notes", false),
            ("new", "application_audio", "chat", false),
        ] {
            let issues = revealed(hidden(), really, &now, &with(id, kind, app));
            assert_eq!(issues.len(), usize::from(refused), "{kind} of {app}");
            assert!(issues.iter().all(|issue| {
                issue.path == format!("sources.{id}.app") && issue.message.contains("unhide_app")
            }));
        }
        // One that is there already can be edited, but not into another.
        let there = with("new", "window", "chat");
        for (app, refused) in [("com.chat", false), ("mail", true)] {
            let issues = revealed(hidden(), really, &there, &with("new", "window", app));
            assert_eq!(issues.len(), usize::from(refused), "chat to {app}");
        }

        // Adding is fine, taking one off isn't.
        assert!(
            uncovered(
                &now,
                &screens(&["com.chat", "com.mail", "com.x"], &["com.x"])
            )
            .is_empty()
        );
        let issues = uncovered(&now, &screens(&[], &[]));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "sources.desk.hidden_apps");
        assert!(issues[0].message.starts_with("chat and mail stays hidden"));

        // A source that is new, or was something else, starts with them.
        let mut before = now.clone();
        before.sources.retain(|source| source.id != "side");
        let mut after = now.clone();
        let mut notes = Vec::new();
        let SourceKind::Display(desk) = &now.source("desk").unwrap().kind else {
            panic!();
        };
        assert!(carry_hidden(
            &desk.hidden_apps,
            &before,
            &mut after,
            &mut notes
        ));
        assert_eq!(hides(&after, "side"), ["com.chat", "com.mail"]);
        assert_eq!(notes, ["chat and mail is hidden in side too"]);
        assert!(!carry_hidden(
            &desk.hidden_apps,
            &after.clone(),
            &mut after,
            &mut notes
        ));

        // Where nothing can be hidden: an edit is refused, a setup made on a
        // Mac opens with a note, and what it had stays as it was.
        let none = screens(&[], &[]);
        for (old, edited, problem, note) in [
            (Some(&none), true, 1, 0),
            (Some(&none), false, 0, 1),
            (None, false, 0, 1),
            (Some(&now), true, 0, 0),
        ] {
            let (mut problems, mut notes) = (Vec::new(), Vec::new());
            check_unsupported(old, &now, edited, &mut problems, &mut notes);
            assert_eq!((problems.len(), notes.len()), (problem, note));
        }
    }

    /// Through the real methods, while a stream starts.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_person_shows_a_hidden_app_again_on_air() {
        use isocast_protocol::api::{HideAppParams, UnhideAppParams};
        let root =
            std::env::temp_dir().join(format!("isocast-hidden-{}", callers::session_token(0)));
        let daemon = Arc::new(Daemon::default());
        daemon.roots.seed_for_test("/tmp/isocast-hidden-apps-test");
        {
            let mut state = daemon.state.lock();
            state.file = crate::store::Store::new(root.join("setup.toml"));
            state.setup = Some(screens(&[], &[]));
        }
        daemon.start_history();
        let live = || daemon.state.read().setup.clone().unwrap();
        let apply = |patch: serde_json::Value| {
            let revision = daemon.state.read().revision;
            daemon.apply(ApplyParams {
                message: None,
                by: None,
                revision,
                change: Change::Patch(patch),
                live: false,
            })
        };
        let hide = |app: &str, source: Option<&str>| {
            daemon.hide_app(HideAppParams {
                app: app.into(),
                source: source.map(Into::into),
            })
        };
        let unhide = |app: &str| {
            daemon.unhide_app(UnhideAppParams {
                app: app.into(),
                source: None,
            })
        };
        daemon.state.lock().streams_starting = 1;
        let hidden = hide("com.example.chat", None).unwrap();
        assert_eq!(hidden.sources.len(), 2);
        assert_eq!(hides(&live(), "side"), ["com.example.chat"]);
        hide("com.example.chat", Some("desk")).unwrap();
        assert_eq!(hides(&live(), "desk").len(), 1, "twice is once");
        let wrong = hide("com.example.chat", Some("tone")).unwrap_err();
        assert!(wrong.message.contains("desk, side"), "{}", wrong.message);

        // Any way around: a patch, a new list, an undo, and leaving the
        // source out and putting it back.
        for patch in [
            serde_json::json!({ "sources": [{ "id": "desk", "hidden_apps": [] }] }),
            serde_json::json!({ "sources": [{ "id": "desk", "hidden_apps": null }] }),
            serde_json::json!({ "sources": [{ "id": "desk", "hidden_apps":
                [{ "id": "com.example.chat", "remove": true }] }] }),
        ] {
            let refused = apply(patch).unwrap_err();
            assert!(
                refused.message.contains("unhide_app"),
                "{}",
                refused.message
            );
        }
        let undone = daemon.history_undo(Default::default()).unwrap();
        assert_eq!(
            undone.notes,
            [
                "com.example.chat stays hidden in desk",
                "com.example.chat stays hidden in side"
            ]
        );
        assert_eq!(hides(&live(), "desk"), ["com.example.chat"]);
        // The app's own undo is a whole setup.
        let before = daemon.state.read().revision;
        let kept = daemon.apply(ApplyParams {
            message: None,
            by: None,
            revision: before,
            change: Change::Setup(Box::new(screens(&["com.x"], &[]))),
            live: false,
        });
        assert_eq!(kept.unwrap().notes.len(), 2);
        assert_eq!(hides(&live(), "desk"), ["com.x", "com.example.chat"]);
        unhide("com.x").unwrap();

        // A window of it is another way to show it. A person may add one,
        // and what is there stays editable and comes back with an undo.
        let window = |id: &str| {
            serde_json::json!({ "sources": [
                { "id": id, "kind": "window", "app": "com.example.chat" },
            ] })
        };
        for by in [None, Some("mcp:desk"), Some("mcp")] {
            let _by = callers::enter_request_by(by.map(Into::into));
            for id in ["chat", "side"] {
                let refused = apply(window(id)).unwrap_err();
                assert!(
                    refused.message.contains("Show the app first"),
                    "{}",
                    refused.message
                );
            }
        }
        {
            let _by = callers::enter_request_by(Some("app".into()));
            apply(window("chat")).unwrap();
        }
        let _agent = callers::enter_request_by(Some("mcp:desk".into()));
        let title = serde_json::json!({ "sources": [{ "id": "chat", "title": "Inbox" }] });
        apply(title).unwrap();
        let with_chat = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0)
            .id;
        apply(serde_json::json!({ "sources": [{ "id": "chat", "remove": true }] })).unwrap();
        // An agent cannot use history_restore or undo a person's removal to
        // bring back a hidden app's window; only a direct one-step undo of the
        // agent's own edit (when the target already hid the app) passes.
        let restore_err = daemon
            .history_restore(HistoryRestoreParams {
                version: with_chat,
                expected: None,
                revision: None,
                only: None,
                dry_run: false,
            })
            .unwrap_err();
        assert!(
            restore_err.message.contains("Show the app first"),
            "{}",
            restore_err.message
        );
        daemon.history_undo(Default::default()).unwrap();
        assert!(live().source("chat").is_some(), "undo brings it back");
        {
            let _person = callers::enter_request_by(Some("app".into()));
            apply(serde_json::json!({ "sources": [{ "id": "chat", "remove": true }] })).unwrap();
        }
        let other_err = daemon.history_undo(Default::default()).unwrap_err();
        assert!(
            other_err.message.contains("Show the app first"),
            "{}",
            other_err.message
        );
        apply(serde_json::json!({ "sources": [
            { "id": "desk", "remove": true }, { "id": "side", "remove": true },
        ] }))
        .unwrap();
        apply(serde_json::json!({ "sources": [{ "id": "desk", "kind": "display" }] })).unwrap();
        assert_eq!(hides(&live(), "desk"), ["com.example.chat"]);

        assert_eq!(
            unhide("COM.example.chat").unwrap_err().code,
            RpcError::NOT_PERMITTED
        );
        {
            let _person = callers::enter_request_by(Some("app".into()));
            assert!(
                unhide("Mail")
                    .unwrap_err()
                    .message
                    .contains("com.example.chat")
            );
            unhide("COM.example.chat").unwrap();
        }
        assert!(hides(&live(), "desk").is_empty());
        apply(serde_json::json!({ "sources": [{ "id": "side", "kind": "display" }] })).unwrap();
        assert!(
            hides(&live(), "side").is_empty(),
            "nothing is hidden any more"
        );
        apply(window("chat")).unwrap();

        // Off air it is an ordinary setting.
        hide("com.example.chat", None).unwrap();
        daemon.state.lock().streams_starting = 0;
        apply(serde_json::json!({ "sources": [{ "id": "desk", "hidden_apps": [] }] })).unwrap();
        assert!(hides(&live(), "desk").is_empty());
        daemon.history.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn envelope_by_records_author_on_undo_restore_checkpoint_and_non_apply_changes() {
        use isocast_protocol::api::{CanvasParams, Method, Request};

        let root =
            std::env::temp_dir().join(format!("isocast-envelope-by-{}", callers::session_token(0)));
        let daemon = Arc::new(Daemon::default());
        let mut setup = Setup::quick(&["test-pattern".into(), "tone".into()]).unwrap();
        setup.recording.folder = "/tmp/isocast-envelope-by-test".into();
        daemon.roots.seed_for_test(&setup.recording.folder);
        {
            let mut state = daemon.state.lock();
            state.file = crate::store::Store::new(root.join("setup.toml"));
            state.setup = Some(setup);
        }
        daemon.start_history();

        // 1. Non-apply setup change (`canvas_add`) carries envelope `by`.
        let r_canvas = daemon.call(
            Request::new(
                1,
                Method::CanvasAdd(Box::new(CanvasParams {
                    canvas: isocast_protocol::CanvasId::Vertical,
                    ..CanvasParams::default()
                })),
            )
            .with_by(Some("mcp:opencode".into())),
        );
        assert!(r_canvas.error.is_none(), "{:?}", r_canvas.error);
        let after_canvas = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(after_canvas.by, "mcp:opencode");
        assert_eq!(after_canvas.origin, "local");

        // 2. Checkpoint carries envelope `by`.
        let r_cp = daemon.call(
            Request::new(
                2,
                Method::HistoryCheckpoint(HistoryCheckpointParams {
                    name: "After canvas".into(),
                    note: None,
                }),
            )
            .with_by(Some("cli".into())),
        );
        assert!(r_cp.error.is_none(), "{:?}", r_cp.error);
        let cp = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(cp.by, "cli");

        // 3. Undo carries envelope `by`.
        let r_undo = daemon
            .call(Request::new(3, Method::HistoryUndo(None)).with_by(Some("mcp:opencode".into())));
        assert!(r_undo.error.is_none(), "{:?}", r_undo.error);
        let undone = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(undone.by, "mcp:opencode");
        assert!(undone.message.starts_with("Undo to "), "{}", undone.message);

        // 4. Restore carries envelope `by`.
        let r_restore = daemon.call(
            Request::new(
                4,
                Method::HistoryRestore(HistoryRestoreParams {
                    version: after_canvas.id,
                    expected: None,
                    revision: None,
                    dry_run: false,
                    only: None,
                }),
            )
            .with_by(Some("mcp:claude".into())),
        );
        assert!(r_restore.error.is_none(), "{:?}", r_restore.error);
        let restored = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(restored.by, "mcp:claude");
        assert!(
            restored.message.starts_with("Restore "),
            "{}",
            restored.message
        );

        // 5. Coalesced live gesture carries the request's envelope `by` when
        //    flushed later on the history writer thread.
        let rev = daemon.state.read().revision;
        let r_live = daemon.call(
            Request::new(
                5,
                Method::Apply(Box::new(ApplyParams {
                    revision: rev,
                    change: Change::Patch(serde_json::json!({
                        "sources": [{ "id": "tone", "audio": { "gain_db": -3.0 } }]
                    })),
                    live: true,
                    by: None,
                    message: None,
                })),
            )
            .with_by(Some("mcp:drag".into())),
        );
        assert!(r_live.error.is_none(), "{:?}", r_live.error);
        // Checkpoint settles the pending live gesture on the writer thread.
        let _ = daemon.call(
            Request::new(
                6,
                Method::HistoryCheckpoint(HistoryCheckpointParams {
                    name: "After live".into(),
                    note: None,
                }),
            )
            .with_by(Some("cli".into())),
        );
        let versions = daemon.history_list(Default::default()).unwrap().versions;
        assert_eq!(versions[0].by, "cli");
        assert_eq!(versions[1].by, "mcp:drag");

        // 5b. Explicit `params.by` takes precedence over envelope `by`.
        let rev = daemon.state.read().revision;
        let r_explicit = daemon.call(
            Request::new(
                60,
                Method::Apply(Box::new(ApplyParams {
                    revision: rev,
                    change: Change::Patch(serde_json::json!({ "name": "Explicit Author" })),
                    live: false,
                    by: Some("explicit:author".into()),
                    message: Some("Explicit".into()),
                })),
            )
            .with_by(Some("cli".into())),
        );
        assert!(r_explicit.error.is_none(), "{:?}", r_explicit.error);
        let explicit_v = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0);
        assert_eq!(explicit_v.by, "explicit:author");

        // 6. Request thread-local resets on drop, and > 80 char envelope `by` is refused.
        assert_eq!(callers::request_by(), None);
        let r_long =
            daemon.call(Request::new(7, Method::HistoryUndo(None)).with_by(Some("x".repeat(81))));
        assert_eq!(r_long.error.unwrap().code, RpcError::INVALID_PARAMS);

        // 7. Remote caller keeps `origin: "remote"` and `Caller::by()` for events.
        {
            let _entered = callers::enter(Caller {
                origin: Origin::Remote {
                    client_id: "c1".into(),
                    name: "Desk".into(),
                    addr: "127.0.0.1:9001".parse().unwrap(),
                },
            });
            let r_rem = daemon.call(
                Request::new(
                    8,
                    Method::HistoryCheckpoint(HistoryCheckpointParams {
                        name: "Remote cp".into(),
                        note: None,
                    }),
                )
                .with_by(Some("mcp:remote-agent".into())),
            );
            assert!(r_rem.error.is_none(), "{:?}", r_rem.error);
            let v = daemon
                .history_list(Default::default())
                .unwrap()
                .versions
                .remove(0);
            assert_eq!(v.origin, "remote");
            assert_eq!(v.by, "mcp:remote-agent");
            assert_eq!(callers::by().as_deref(), Some("Desk"));
        }

        // 8. A local plugin cannot claim the reserved "engine" author label.
        {
            let scope = Arc::new(crate::plugins::Scope::new(
                "deck",
                &isocast_protocol::plugin::Permissions {
                    methods: vec!["history_checkpoint".into()],
                    ..Default::default()
                },
            ));
            let _plugin = crate::PluginCaller::set(&scope);
            let r_plug = daemon.call(
                Request::new(
                    9,
                    Method::HistoryCheckpoint(HistoryCheckpointParams {
                        name: "Plugin cp".into(),
                        note: None,
                    }),
                )
                .with_by(Some("engine".into())),
            );
            assert!(r_plug.error.is_none(), "{:?}", r_plug.error);
            let v = daemon
                .history_list(Default::default())
                .unwrap()
                .versions
                .remove(0);
            assert_eq!(v.by, "plugin deck");
        }

        daemon.history.stop();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn undo_and_full_restore_stop_at_profile_switch_and_cover_mute_stays_on() {
        let root = std::env::temp_dir().join(format!(
            "isocast-hist-profile-{}",
            callers::session_token(0)
        ));
        let daemon = Arc::new(Daemon::default());
        let mut setup = Setup::quick(&["test-pattern".into(), "tone".into()]).unwrap();
        setup.recording.folder = root.join("rec").to_string_lossy().into_owned();
        setup.cover.mute = false;
        daemon.roots.seed_for_test(&setup.recording.folder);
        {
            let mut state = daemon.state.lock();
            state.file = crate::store::Store::new(root.join("setup.toml"));
            state.file.set_current(("main", "p1"), ("Main", "P1"));
            state.setup = Some(setup.clone());
        }
        daemon.start_history();
        let p1_version = daemon
            .history_list(Default::default())
            .unwrap()
            .versions
            .remove(0)
            .id;

        // Switch to profile p2 with a different canvas fps and tone name.
        let mut p2_setup = setup.clone();
        p2_setup.canvas.fps = 60;
        p2_setup.cover.mute = true;
        p2_setup.sources[1].name = Some("Renamed".into());
        {
            let mut state = daemon.state.lock();
            state.setup = Some(p2_setup.clone());
            state.revision += 1;
            state.file.set_current(("main", "p2"), ("Main", "P2"));
            let mut notes = Vec::new();
            let receipt = daemon.history.switched(&state, &mut notes);
            drop(state);
            receipt.unwrap().recv().unwrap().unwrap();
        }

        // Undo stops at the p1 -> p2 boundary; full restore is refused; `only` passes.
        let undo_err = daemon.history_undo(Default::default()).unwrap_err();
        assert!(undo_err.message.contains("profile"), "{}", undo_err.message);
        let full_err = daemon
            .history_restore(HistoryRestoreParams {
                version: p1_version.clone(),
                expected: None,
                revision: None,
                only: None,
                dry_run: false,
            })
            .unwrap_err();
        assert!(full_err.message.contains("profile"), "{}", full_err.message);
        let partial = daemon
            .history_restore(HistoryRestoreParams {
                version: p1_version,
                expected: None,
                revision: None,
                only: Some(HistoryOnly {
                    sources: vec!["tone".into()],
                    scenes: vec![],
                }),
                dry_run: true,
            })
            .unwrap();
        assert!(!partial.changes.is_empty());

        // While Cover is on (even off air), protect_mutes keeps cover.mute = true.
        daemon
            .cover
            .gate
            .on(isocast_engine::Time::from_nanos(1), true);
        let mut restore = Restore {
            from: "v".into(),
            undo: false,
            cover: daemon.cover.gate.clone(),
            dry_run: false,
            kept: Vec::new(),
        };
        let mut change = Change::Setup(Box::new(setup));
        {
            let state = daemon.state.read();
            restore.protect_mutes(&state, &mut change);
        }
        let Change::Setup(after) = change else {
            unreachable!();
        };
        assert!(after.cover.mute);
        assert!(restore.kept.iter().any(|n| n.contains("Cover")));

        daemon.history.stop();
        let _ = std::fs::remove_dir_all(root);
    }
}
