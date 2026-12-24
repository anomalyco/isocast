//! The data store, the daemon's side (docs/scenes-as-code.md, 5.5): it
//! answers `data_get`, `data_set` and `data_delete`, saves kept keys beside
//! the scene collection's file (`collections/<id>.data.json`, debounced
//! and atomic, as setups are saved), loads them at start and when another
//! collection is switched to, and announces changes as `data_changed`
//! events, at most 20 a second however often keys change.

use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_engine::data::{Changed, DataStore, Listening, Refused};
use isocast_protocol::api::Event;
use isocast_protocol::data::DataStatus;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// At most one `data_changed` event this often.
const EVENT_INTERVAL: Duration = Duration::from_millis(50);
/// Kept keys are saved once no change has come for this long, or at the
/// latest this long after the first unsaved one.
const SAVE_QUIET: Duration = Duration::from_millis(300);
const SAVE_AT_MOST: Duration = Duration::from_secs(1);

/// The file kept keys of the scene collection whose file is `collection`
/// are saved in: beside it (`<id>.toml` → `<id>.data.json`).
pub fn data_path(collection: &Path) -> PathBuf {
    collection.with_extension("data.json")
}

/// What a data file holds.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DataFile {
    version: u32,
    /// The kept keys and their values.
    #[serde(default)]
    values: BTreeMap<String, Value>,
}

/// The data store and what the daemon does around it.
pub struct Data {
    pub store: Arc<DataStore>,
    events: Arc<Events>,
    saving: Arc<Saving>,
    _listening: Listening,
}

/// Keys changed and not yet announced.
#[derive(Default)]
struct Events {
    pending: Mutex<BTreeSet<Arc<str>>>,
    wake: Condvar,
    sent: AtomicU64,
}

/// Kept keys waiting to be saved, and where.
#[derive(Default)]
struct Saving {
    state: Mutex<SaveState>,
    wake: Condvar,
}

#[derive(Default)]
struct SaveState {
    /// Kept keys changed since they were last saved.
    dirty: bool,
    /// A write is currently running outside `saving.state`.
    writing: bool,
    /// Bumped whenever `path` switches, so a failed write of collection A
    /// never re-dirties collection B.
    generation: u64,
    /// Where they go: beside the scene collection in use (none before
    /// there is one; they are saved once there is).
    path: Option<PathBuf>,
    /// Why the last save failed.
    error: Option<String>,
}

struct Writing<'a> {
    saving: &'a Saving,
    active: bool,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if self.active {
            self.saving.state.lock().writing = false;
            self.saving.wake.notify_all();
        }
    }
}

impl Default for Data {
    fn default() -> Self {
        let store = DataStore::new();
        let events = Arc::new(Events::default());
        let listening = store.listen({
            let events = events.clone();
            Arc::new(move |keys: &[Arc<str>]| {
                events.pending.lock().extend(keys.iter().cloned());
                events.wake.notify_all();
            })
        });
        Self {
            store,
            events,
            saving: Arc::default(),
            _listening: listening,
        }
    }
}

impl Data {
    /// Start announcing changes with `publish` and saving kept keys.
    pub fn start(&self, publish: Box<dyn Fn(Event) + Send>) {
        let (events, store) = (self.events.clone(), self.store.clone());
        std::thread::Builder::new()
            .name("data events".into())
            .spawn(move || announce(&events, &store, &*publish))
            .expect("could not start the data events thread");
        let (saving, store) = (self.saving.clone(), self.store.clone());
        std::thread::Builder::new()
            .name("data saver".into())
            .spawn(move || save_when_quiet(&saving, &store))
            .expect("could not start the data saver thread");
    }

    /// Where kept keys are saved, once there is a scene collection.
    pub fn path(&self) -> Option<PathBuf> {
        self.saving.state.lock().path.clone()
    }

    /// Set keys and mark kept keys dirty atomically with collection switches
    /// and save snapshots (disk writes run outside this lock).
    pub fn set(
        &self,
        values: BTreeMap<String, Value>,
        persist: Option<bool>,
    ) -> std::result::Result<Changed, Refused> {
        let mut state = self.saving.state.lock();
        let changed = self.store.set(values, persist)?;
        if changed.persisted {
            state.dirty = true;
            self.saving.wake.notify_all();
        }
        Ok(changed)
    }

    /// Delete keys and mark kept keys dirty atomically with collection
    /// switches and save snapshots.
    pub fn delete(&self, keys: &[String]) -> std::result::Result<Changed, Refused> {
        let mut state = self.saving.state.lock();
        let changed = self.store.delete(keys)?;
        if changed.persisted {
            state.dirty = true;
            self.saving.wake.notify_all();
        }
        Ok(changed)
    }

    /// The scene collection in use has its file at `collection` (or there
    /// is none yet): save kept keys beside it from now on. Kept keys
    /// waiting to be saved go to the file before, first.
    pub fn use_collection(&self, collection: Option<&Path>) {
        let mut state = self.flush_locked(self.saving.state.lock());
        let next = collection.map(data_path);
        if state.path != next {
            let had_path = state.path.is_some();
            state.path = next;
            state.generation += 1;
            if had_path {
                state.dirty = false;
            }
        }
        if state.dirty && state.path.is_some() {
            self.saving.wake.notify_all();
        }
    }

    /// Load the kept keys of the scene collection whose file is
    /// `collection` (replacing the kept keys in the store), and save beside
    /// it from now on. Returns notes on what couldn't be loaded.
    pub fn load_collection(&self, collection: &Path) -> Vec<String> {
        self.flush();
        let path = data_path(collection);
        let mut notes = Vec::new();
        let values = match read(&path) {
            Ok(values) => values,
            Err(err) => {
                // Kept, never overwritten: moved aside for kept keys set
                // from now on.
                let aside = path.with_extension("broken.json");
                let moved = match aside.exists() {
                    true => Err(std::io::Error::other("one is already there")),
                    false => std::fs::rename(&path, &aside),
                };
                notes.push(match moved {
                    Ok(()) => format!(
                        "the kept data keys in {} couldn't be loaded ({err:#}); the file was moved \
                         to {}",
                        path.display(),
                        aside.display()
                    ),
                    Err(move_err) => format!(
                        "the kept data keys in {} couldn't be loaded ({err:#}), nor the file moved \
                         to {} ({move_err}); kept keys set now will replace it",
                        path.display(),
                        aside.display()
                    ),
                });
                BTreeMap::new()
            }
        };
        // Wait for any in-flight save and flush edits made while reading,
        // then swap the store and target path under the same lock so the
        // saver can never write B's keys into A's file or drop a dirty flag.
        let mut state = self.flush_locked(self.saving.state.lock());
        let (_, skipped) = self.store.replace_persisted(values);
        state.path = Some(path.clone());
        state.generation += 1;
        state.dirty = false;
        state.error = None;
        self.saving.wake.notify_all();
        drop(state);
        for skipped in skipped {
            notes.push(format!("{}: skipped {skipped}", path.display()));
        }
        notes
    }

    /// Save kept keys now if any wait to be saved (before exiting, or
    /// before another collection's are loaded), waiting for any write
    /// already in flight.
    pub fn flush(&self) {
        drop(self.flush_locked(self.saving.state.lock()));
    }

    fn flush_locked<'a>(
        &'a self,
        mut state: parking_lot::MutexGuard<'a, SaveState>,
    ) -> parking_lot::MutexGuard<'a, SaveState> {
        loop {
            while state.writing {
                self.saving.wake.wait(&mut state);
            }
            let Some(path) = state.path.clone().filter(|_| state.dirty) else {
                return state;
            };
            let generation = state.generation;
            let values = self.store.persisted();
            state.dirty = false;
            state.writing = true;
            drop(state);
            let mut guard = Writing {
                saving: &self.saving,
                active: true,
            };
            let result = write(&path, values);
            state = self.saving.state.lock();
            state.writing = false;
            guard.active = false;
            let failed = finish_write(&mut state, generation, result);
            self.saving.wake.notify_all();
            if failed {
                return state;
            }
        }
    }

    /// The store's counters, events and file, for `status`.
    pub fn status(&self) -> DataStatus {
        let mut status = self.store.status();
        status.events = self.events.sent.load(Ordering::Relaxed);
        let state = self.saving.state.lock();
        status.file = state.path.clone();
        status.save_error = state.error.clone();
        status
    }
}

/// Announce changed keys as `data_changed` events, at most one every
/// [`EVENT_INTERVAL`]: a lone change at once, a flood in batches.
fn announce(events: &Events, store: &DataStore, publish: &dyn Fn(Event)) {
    let mut last: Option<Instant> = None;
    loop {
        let keys = {
            let mut pending = events.pending.lock();
            while pending.is_empty() {
                events.wake.wait(&mut pending);
            }
            if let Some(last) = last {
                let due = last + EVENT_INTERVAL;
                loop {
                    let now = Instant::now();
                    if now >= due {
                        break;
                    }
                    events.wake.wait_for(&mut pending, due - now);
                }
            }
            std::mem::take(&mut *pending)
        };
        last = Some(Instant::now());
        publish(Event::DataChanged {
            revision: store.revision(),
            keys: keys.iter().map(|key| key.to_string()).collect(),
        });
        events.sent.fetch_add(1, Ordering::Relaxed);
    }
}

fn finish_write(state: &mut SaveState, generation: u64, result: Result<()>) -> bool {
    match result {
        Ok(()) => {
            if state.generation == generation {
                state.error = None;
            }
            false
        }
        Err(err) => {
            if state.generation == generation {
                state.error = Some(format!("{err:#}"));
                state.dirty = true;
            }
            true
        }
    }
}

/// Save kept keys once changes pause, where the collection in use keeps
/// them.
fn save_when_quiet(saving: &Saving, store: &DataStore) {
    loop {
        let mut state = saving.state.lock();
        while !(state.dirty && state.path.is_some()) || state.writing {
            saving.wake.wait(&mut state);
        }
        let first = Instant::now();
        loop {
            let wait = saving.wake.wait_for(&mut state, SAVE_QUIET);
            if wait.timed_out() || first.elapsed() >= SAVE_AT_MOST {
                break;
            }
        }
        // Flushed meanwhile, already writing, or the collection changed.
        if state.writing {
            continue;
        }
        let Some(path) = state.path.clone().filter(|_| state.dirty) else {
            continue;
        };
        let generation = state.generation;
        let values = store.persisted();
        state.dirty = false;
        state.writing = true;
        drop(state);
        let mut guard = Writing {
            saving,
            active: true,
        };
        // Written outside the lock: setting keys never waits for the disk.
        let result = write(&path, values);
        let error_text = result.as_ref().err().map(|err| format!("{err:#}"));
        let mut state = saving.state.lock();
        state.writing = false;
        guard.active = false;
        let failed = finish_write(&mut state, generation, result);
        saving.wake.notify_all();
        drop(state);
        if failed {
            if let Some(err) = error_text {
                isocast_diagnostics::diagnostic!("error"; "isocastd: {err}");
            }
            // Not again at once: tried again a second later.
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// The kept keys in `path`; none if it doesn't exist.
fn read(path: &Path) -> Result<BTreeMap<String, Value>> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
    };
    let file: DataFile = serde_json::from_slice(&text)
        .with_context(|| format!("{} isn't a data file", path.display()))?;
    if file.version != 1 {
        bail!("{} is version {}; expected 1", path.display(), file.version);
    }
    Ok(file.values)
}

/// Write `values` to `path` atomically (the file before kept as .bak).
fn write(path: &Path, values: BTreeMap<String, Value>) -> Result<()> {
    let mut text = serde_json::to_vec_pretty(&DataFile { version: 1, values })?;
    text.push(b'\n');
    if std::fs::read(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    crate::store::write_atomically(path, &text)
        .with_context(|| format!("could not save the kept data keys to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kept_keys_are_saved_beside_the_collection_and_loaded_back() {
        let folder = std::env::temp_dir().join(format!("isocast-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let collection = folder.join("collections/default.toml");
        let data = Data::default();
        data.use_collection(Some(&collection));
        let values = |pairs: &[(&str, Value)]| -> BTreeMap<String, Value> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect()
        };
        data.set(values(&[("kept", json!("yes"))]), Some(true))
            .unwrap();
        data.set(values(&[("gone", json!("no"))]), None).unwrap();
        data.flush();
        assert_eq!(
            read(&data_path(&collection)).unwrap(),
            values(&[("kept", json!("yes"))])
        );
        // As after a restart.
        let again = Data::default();
        assert!(again.load_collection(&collection).is_empty());
        assert_eq!(again.store.text("kept"), "yes");
        assert_eq!(again.store.text("gone"), "");
        assert_eq!(again.status().persisted, 1);
        // Another collection's kept keys replace these.
        let other = folder.join("collections/other.toml");
        again.load_collection(&other);
        assert_eq!(again.store.text("kept"), "");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn load_collection_waits_for_in_flight_write_and_ignores_stale_error() {
        let folder = std::env::temp_dir().join(format!("isocast-data-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let a = folder.join("collections/a.toml");
        let b = folder.join("collections/b.toml");
        let data = Arc::new(Data::default());
        data.use_collection(Some(&a));
        let old_gen = {
            let mut state = data.saving.state.lock();
            state.writing = true;
            state.generation
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let data = data.clone();
            let b = b.clone();
            std::thread::spawn(move || {
                data.load_collection(&b);
                let _ = tx.send(());
            })
        };
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        {
            let mut state = data.saving.state.lock();
            state.writing = false;
            data.saving.wake.notify_all();
        }
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        let mut state = data.saving.state.lock();
        assert_ne!(state.generation, old_gen);
        assert!(finish_write(
            &mut state,
            old_gen,
            Err(anyhow::anyhow!("stale"))
        ));
        assert!(!state.dirty && state.error.is_none());
        drop(state);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
