//! Setup versions. Enqueue in the same critical section as the revision
//! increment. One writer handles disk I/O, retention and reads in that order;
//! a history request sees prior edits even if their normal saves raced.

mod document;
mod journal;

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
}

type Query = Box<dyn FnOnce(&mut Journal) + Send>;

enum Command {
    Record(Box<Snapshot>),
    Query { settle: bool, run: Query },
    Stop(mpsc::Sender<()>),
}

struct Snapshot {
    version: HistoryVersion,
    setup: Arc<Setup>,
    startup: bool,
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
            setup,
            version: HistoryVersion {
                id: callers::session_token(NUMBER.fetch_add(1, Ordering::Relaxed)),
                at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                by: by
                    .or_else(|| peer.clone())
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

fn warning(daemon: &Weak<Daemon>, error: anyhow::Error) {
    let message = format!("Setup history: {error:#}");
    isocast_diagnostics::diagnostic!("warn"; "{message}");
    if let Some(daemon) = daemon.upgrade() {
        daemon.send_event(Event::Warning { message });
    }
}

fn save(daemon: &Weak<Daemon>, journal: &mut Journal, snapshot: Snapshot) {
    let event = (snapshot.live || snapshot.startup).then(|| snapshot.event());
    match journal.append(snapshot) {
        Ok(true) => {
            if let (Some(daemon), Some(event)) = (daemon.upgrade(), event) {
                // Already applied. Notify watchers without reloading hotkeys,
                // plugins or debug state a second time.
                daemon.send_event(event);
            }
        }
        Ok(false) => {}
        Err(error) => warning(daemon, error),
    }
}

fn writer(daemon: Weak<Daemon>, mut journal: Journal, rx: mpsc::Receiver<Command>) {
    let mut pending: Option<Snapshot> = None;
    loop {
        // The regular saver has a one-second safety flush during long drags.
        // Here only *quiet* ends a gesture, even if the drag lasts minutes.
        let next = if let Some(last) = &pending {
            rx.recv_timeout(SAVE_QUIET.saturating_sub(last.when.elapsed()))
        } else if journal.dirty() {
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
            save(&daemon, &mut journal, s);
        }
        match next {
            Ok(Command::Record(s)) if s.live => pending = Some(*s),
            Ok(Command::Record(s)) => save(&daemon, &mut journal, *s),
            Ok(Command::Query { run, .. }) => run(&mut journal),
            other => {
                if let Err(error) = journal.flush() {
                    warning(&daemon, error);
                }
                match other {
                    Ok(Command::Stop(done)) => {
                        let _ = done.send(());
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    _ => {}
                }
            }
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
    check_length("message", message, 500)
}

fn receive<T>(rx: mpsc::Receiver<Result<T>>) -> Result<T, RpcError> {
    rx.recv()
        .map_err(|_| failed(anyhow!("setup history writer stopped")))?
        .map_err(failed)
}

impl History {
    fn enqueue(&self, command: Command) -> Result<(), RpcError> {
        self.tx
            .get()
            .ok_or_else(|| failed(anyhow!("setup history unavailable")))?
            .try_send(command)
            .map_err(|error| failed(anyhow!("setup history: {error}")))
    }

    fn query<T: Send + 'static>(
        &self,
        settle: bool,
        f: impl FnOnce(&mut Journal) -> Result<T> + Send + 'static,
    ) -> Result<mpsc::Receiver<Result<T>>, RpcError> {
        let (tx, rx) = mpsc::channel();
        self.enqueue(Command::Query {
            settle,
            run: Box::new(move |journal| {
                let _ = tx.send(f(journal));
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

    fn record(&self, snapshot: Snapshot, notes: &mut Vec<String>) -> Option<String> {
        let id = (!snapshot.live).then(|| snapshot.version.id.clone());
        if let Err(error) = self.enqueue(Command::Record(Box::new(snapshot))) {
            notes.push(format!(
                "Change is live but could not be added to history: {}",
                error.message
            ));
            return None;
        }
        id
    }

    pub(super) fn changed(
        &self,
        state: &State,
        setup: Arc<Setup>,
        params: Edit,
        notes: &mut Vec<String>,
    ) -> Option<String> {
        let mut snapshot = Snapshot::new(state, setup, params.by, params.message);
        snapshot.live = params.live;
        if let Some(restore) = params.restore {
            snapshot.version.restored_from = Some(restore.from);
            snapshot.undo = restore.undo;
        }
        self.record(snapshot, notes)
    }

    pub(super) fn switched(&self, state: &State, notes: &mut Vec<String>) -> Option<String> {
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
    pub dry_run: bool,
}

impl Daemon {
    pub(super) fn start_history(self: &Arc<Self>) {
        let dir = self.state.read().file.root().join("history");
        let weak = Arc::downgrade(self);
        let (tx, rx) = mpsc::sync_channel(256);
        let spawned = std::thread::Builder::new()
            .name("setup history".into())
            .spawn(move || match Journal::open(dir) {
                Ok(journal) => writer(weak, journal, rx),
                Err(error) => warning(&weak, error),
            });
        if let Err(error) = spawned {
            warning(&Arc::downgrade(self), error.into());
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
                warning(&Arc::downgrade(self), anyhow!(err.message));
            }
        }
    }

    pub(super) fn history_list(&self, params: HistoryListParams) -> Result<HistoryList, RpcError> {
        receive(
            self.history
                .query(false, move |journal| journal.list(params))?,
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
        receive(self.history.query(false, move |journal| {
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
        let name = params.name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(invalid("name: give 1 to 80 characters"));
        }
        check_length("note", params.note.as_deref(), 500)?;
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
            .query(true, move |journal| journal.append(snapshot))?;
        drop(state);
        receive(response)?;
        self.send_event(event);
        Ok(HistoryCheckpoint { version })
    }

    pub(super) fn history_undo(
        &self,
        params: HistoryUndoParams,
    ) -> Result<HistoryRestored, RpcError> {
        self.restore(None, params.steps.unwrap_or(1))
    }

    pub(super) fn history_restore(
        &self,
        params: HistoryRestoreParams,
    ) -> Result<HistoryRestored, RpcError> {
        self.restore(Some(params), 0)
    }

    fn restore(
        &self,
        params: Option<HistoryRestoreParams>,
        steps: usize,
    ) -> Result<HistoryRestored, RpcError> {
        let state = self.state.read();
        let revision = state.revision;
        let live = Arc::new(
            state
                .setup
                .clone()
                .ok_or_else(|| state.no_setup("nothing to restore over"))?,
        );
        let collection = collection(&state);
        let undo = params.is_none();
        let dry_run = params.as_ref().is_some_and(|p| p.dry_run);
        let version = params.as_ref().map(|p| p.version.clone());
        let current = live.clone();
        let response = self.history.query(undo, move |journal| {
            journal.target(&collection, version, steps, &current)
        })?;
        drop(state);
        let (from, snapshot) = receive(response)?;
        let requested = params.as_ref().and_then(|p| p.revision).unwrap_or(revision);
        if requested != revision {
            return Err(RpcError {
                code: RpcError::WRONG_STATE,
                message: format!(
                    "revision: the live setup is at {revision}, not {requested}; plan the restore again"
                ),
            });
        }
        let setup =
            document::restore(&live, snapshot, params.and_then(|p| p.only)).map_err(failed)?;
        let message = if undo {
            format!("Undo to {from}")
        } else {
            format!("Restore {from}")
        };
        let (applied, planned) = self.apply_inner(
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
                dry_run,
            }),
        )?;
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
