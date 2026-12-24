//! What was on air and in preview when the engine crashed, for the one
//! started in its place. Kept beside the setup while the engine runs: a
//! file found at start means the last one didn't stop as it should. What it
//! was recording or streaming is never started again from here, nor is what
//! crashed the engine twice in a row.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

use isocast_protocol::CanvasId;
use isocast_protocol::api::Event;

use crate::store::CollectionView;
use crate::{Daemon, State, canvas_link, canvas_links, sync_canvases};

/// A crash this soon after scenes were put back may be their doing.
const SETTLED: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct OnAir {
    /// The scene collection the scenes are in.
    collection: Option<String>,
    main: CollectionView,
    /// The canvases that don't follow the main one.
    #[serde(default)]
    canvases: BTreeMap<String, CollectionView>,
    /// Put back after a crash, less than `SETTLED` ago.
    #[serde(default)]
    unsettled: bool,
}

#[derive(Clone, Copy, Default)]
enum Settle {
    #[default]
    Settled,
    /// Scenes were put back after a crash; the settle timer waits until the
    /// live engine actually starts running.
    WaitingForEngine,
    /// The live engine started running at this instant.
    Running(Instant),
}

#[derive(Default)]
pub(crate) struct Runtime {
    /// Where it is kept, from the start until the engine stops.
    file: Mutex<Option<PathBuf>>,
    /// Whether scenes put back after a crash have settled on a running engine.
    resumed: Mutex<Settle>,
    changed: Mutex<bool>,
    wake: Condvar,
    stopped: AtomicBool,
}

pub(crate) fn path() -> PathBuf {
    isocast_protocol::api::setup_path().with_extension("on-air.json")
}

impl OnAir {
    fn of(state: &State) -> Self {
        Self {
            collection: state.file.current().map(|c| c.collection.clone()),
            main: CollectionView {
                scene: state.scene.clone(),
                preview: state.preview.clone(),
            },
            canvases: canvas_links(state)
                .into_iter()
                .filter(|(_, follows)| !follows)
                .map(|(canvas, _)| {
                    let view = CollectionView {
                        scene: state.canvas_scenes.get(&canvas).cloned(),
                        preview: state.canvas_previews.get(&canvas).cloned(),
                    };
                    (canvas.to_string(), view)
                })
                .collect(),
            unsettled: false,
        }
    }

    fn read(path: &Path) -> Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Not flushed to the drive: it is for a crash of the engine, not of the
    /// computer.
    fn write(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let partial = path.with_added_extension("partial");
        std::fs::write(&partial, serde_json::to_vec(self)?)?;
        isocast_protocol::fs::replace(&partial, path)?;
        Ok(())
    }

    /// Put its scenes back on air in `state`, as far as they still exist.
    fn resume(self, state: &mut State) -> bool {
        let collection = state.file.current().map(|c| &c.collection);
        let Some(setup) = state.setup.clone() else {
            return false;
        };
        if collection != self.collection.as_ref() {
            return false;
        }
        let main = self.main.restore(&setup);
        state.scene = main.scene;
        state.preview = main.preview;
        // The other canvases start as the main one, then as they were.
        let _ = sync_canvases(state, &[], true);
        for (canvas, view) in self.canvases {
            let Ok(canvas) = CanvasId::parse(&canvas) else {
                continue;
            };
            if canvas_link(state, canvas) != Some(false) {
                continue;
            }
            let exists = |id: &String| setup.scenes.iter().any(|s| &s.id == id);
            let Some(scene) = view
                .scene
                .filter(exists)
                .or_else(|| state.canvas_scenes.get(&canvas).cloned())
            else {
                continue;
            };
            // As `CollectionView::restore`: Studio Mode stays.
            let preview = view.preview.map(|id| match exists(&id) {
                true => id,
                false => scene.clone(),
            });
            state.canvas_scenes.insert(canvas, scene);
            match preview {
                Some(preview) => state.canvas_previews.insert(canvas, preview),
                None => state.canvas_previews.remove(&canvas),
            };
        }
        true
    }
}

impl Runtime {
    /// An event went out: it may have been about what is on air.
    pub(crate) fn on_event(&self, event: &Event) {
        if let Event::EngineChanged { running } = event {
            let mut resumed = self.resumed.lock();
            let updated = match (*resumed, *running) {
                (Settle::WaitingForEngine, true) => {
                    *resumed = Settle::Running(Instant::now());
                    true
                }
                (Settle::Running(at), false) => {
                    *resumed = if at.elapsed() >= SETTLED {
                        Settle::Settled
                    } else {
                        Settle::WaitingForEngine
                    };
                    true
                }
                _ => false,
            };
            drop(resumed);
            if updated {
                *self.changed.lock() = true;
                self.wake.notify_one();
            }
            return;
        }
        if matches!(
            event,
            Event::SceneChanged { .. }
                | Event::PreviewChanged { .. }
                | Event::PreviewCleared
                | Event::CanvasSceneChanged { .. }
                | Event::CanvasPreviewChanged { .. }
                | Event::SetupChanged { .. }
                | Event::LibraryChanged { .. }
        ) {
            *self.changed.lock() = true;
            self.wake.notify_one();
        }
    }

    /// The engine stops as it should: the next one starts afresh.
    pub(crate) fn stop(&self) {
        {
            let mut changed = self.changed.lock();
            self.stopped.store(true, Ordering::SeqCst);
            *changed = true;
        }
        if let Some(path) = self.file.lock().take() {
            let _ = std::fs::remove_file(path.with_added_extension("partial"));
            let _ = std::fs::remove_file(path);
        }
        self.wake.notify_all();
    }

    /// Whether the resumed scenes are still unsettled, and when they settle
    /// if the engine is currently running.
    fn settle_state(&self) -> (bool, Option<Instant>) {
        let mut resumed = self.resumed.lock();
        match *resumed {
            Settle::Settled => (false, None),
            Settle::WaitingForEngine => (true, None),
            Settle::Running(at) => {
                let due = at + SETTLED;
                if due > Instant::now() {
                    (true, Some(due))
                } else {
                    *resumed = Settle::Settled;
                    (false, None)
                }
            }
        }
    }

    fn keep(&self, state: &OnAir) -> Result<()> {
        match &*self.file.lock() {
            Some(path) => state
                .write(path)
                .with_context(|| format!("could not write {}", path.display())),
            None => Ok(()),
        }
    }
}

impl Daemon {
    /// Put what a crashed engine had on air back, before anything is drawn.
    pub(crate) fn resume_on_air(&self, path: PathBuf) {
        match OnAir::read(&path) {
            Ok(Some(kept)) if kept.unsettled => {
                isocast_diagnostics::diagnostic!("warn";
                    "isocastd: the engine crashed again soon after its scenes were put back; \
                     starting afresh"
                );
            }
            Ok(Some(mut kept)) => {
                // Written first: drawing them may be what crashes it.
                kept.unsettled = true;
                if let Err(error) = kept.write(&path) {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "isocastd: {}: {error:#}; starting afresh",
                        path.display()
                    );
                } else {
                    let mut state = self.state.lock();
                    if kept.resume(&mut state) {
                        *self.on_air.resumed.lock() = Settle::WaitingForEngine;
                        isocast_diagnostics::diagnostic!("warn";
                            "isocastd: the last engine didn't stop as it should; {:?} is on air again",
                            state.scene.as_deref().unwrap_or_default()
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                isocast_diagnostics::diagnostic!("warn"; "isocastd: {}: {error:#}", path.display());
            }
        }
        *self.on_air.file.lock() = Some(path);
    }

    /// Keep what is on air as it changes, until the engine stops.
    pub(crate) fn keep_on_air(self: &Arc<Self>) {
        let mut kept: Option<OnAir> = None;
        let mut retry_at: Option<Instant> = None;
        let mut backoff = Duration::from_secs(1);
        while !self.on_air.stopped.load(Ordering::SeqCst) {
            let mut now = OnAir::of(&self.state.read());
            let unsettled = self.on_air.settle_state().0;
            now.unsettled = unsettled;
            if kept.as_ref() == Some(&now) {
                retry_at = None;
                backoff = Duration::from_secs(1);
            } else if retry_at.is_none_or(|at| Instant::now() >= at) {
                match self.on_air.keep(&now) {
                    Ok(()) => {
                        kept = Some(now);
                        retry_at = None;
                        backoff = Duration::from_secs(1);
                    }
                    Err(error) => {
                        isocast_diagnostics::diagnostic!("warn"; "isocastd: {error:#}");
                        retry_at = Some(Instant::now() + backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
            let mut changed = self.on_air.changed.lock();
            while !*changed && !self.on_air.stopped.load(Ordering::SeqCst) {
                let (still_unsettled, settle_due) = self.on_air.settle_state();
                if still_unsettled != unsettled {
                    break;
                }
                let deadline = match (settle_due, retry_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                match deadline {
                    Some(at) => {
                        if self.on_air.wake.wait_until(&mut changed, at).timed_out() {
                            break;
                        }
                    }
                    None => self.on_air.wake.wait(&mut changed),
                }
            }
            *changed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::Setup;

    fn daemon() -> Arc<Daemon> {
        let daemon = Arc::new(Daemon::default());
        let setup = Setup::from_json(
            r#"{"version": 1, "name": "t", "canvas": {"width": 64, "height": 64, "fps": 30},
                "scenes": [{"id": "one"}, {"id": "two"}, {"id": "three"}],
                "vertical": {"follow_main": false},
                "recording": {"folder": "/tmp", "program": {"encoder": {"codec": "hevc"}}}}"#,
        )
        .unwrap();
        let mut state = daemon.state.lock();
        state.scene = Some("one".into());
        state.setup = Some(setup);
        drop(state);
        daemon
    }

    fn file(name: &str) -> PathBuf {
        let name = format!("isocast-on-air-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder.join("setup.on-air.json")
    }

    fn on_air(daemon: &Daemon) -> OnAir {
        OnAir::of(&daemon.state.read())
    }

    #[test]
    fn a_crashed_engines_scenes_are_on_air_again() {
        let path = file("crash");
        let crashed = daemon();
        crashed.resume_on_air(path.clone());
        let saver = crashed.clone();
        std::thread::spawn(move || saver.keep_on_air());
        crashed
            .switch_scene("two".into(), None, CanvasId::Main)
            .unwrap();
        crashed.preview("three".into(), CanvasId::Main).unwrap();
        crashed
            .switch_scene("three".into(), None, CanvasId::Vertical)
            .unwrap();
        let last = on_air(&crashed);
        assert_eq!(last.main.scene.as_deref(), Some("two"));
        assert_eq!(last.canvases["vertical"].scene.as_deref(), Some("three"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while OnAir::read(&path).ok().flatten().as_ref() != Some(&last) {
            assert!(std::time::Instant::now() < deadline, "never kept");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let next = daemon();
        next.resume_on_air(path.clone());
        assert_eq!(on_air(&next), last);
        // Only what was on air: nothing is recording or streaming.
        assert!(!next.state.read().on_air());

        // It crashes at once: that may be the scene's doing.
        let again = daemon();
        again.resume_on_air(path.clone());
        assert_eq!(on_air(&again).main.scene.as_deref(), Some("one"));

        // One that stops as it should leaves nothing behind.
        crashed.on_air.stop();
        crashed
            .switch_scene("one".into(), None, CanvasId::Main)
            .unwrap();
        assert!(!path.exists());
        let after = daemon();
        after.resume_on_air(path);
        assert_eq!(on_air(&after).main.scene.as_deref(), Some("one"));
    }

    #[test]
    fn a_scene_that_is_gone_or_a_file_that_is_broken_starts_afresh() {
        let path = file("gone");
        std::fs::write(
            &path,
            r#"{"collection": null, "main": {"scene": "old", "preview": "old"},
                "canvases": {"vertical": {"scene": "old", "preview": null}}}"#,
        )
        .unwrap();
        let next = daemon();
        next.resume_on_air(path.clone());
        let now = on_air(&next);
        assert_eq!(now.main.scene.as_deref(), Some("one"));
        assert_eq!(now.canvases["vertical"].scene.as_deref(), Some("one"));

        std::fs::write(&path, "{").unwrap();
        let next = daemon();
        next.state.lock().scene = Some("two".into());
        next.resume_on_air(path);
        assert_eq!(on_air(&next).main.scene.as_deref(), Some("two"));
    }

    #[test]
    fn deleted_extra_canvas_scene_keeps_preview_and_settle_waits_for_engine() {
        let path = file("preview-settle");
        std::fs::write(
            &path,
            r#"{"collection": null, "main": {"scene": "two", "preview": null},
                "canvases": {"vertical": {"scene": "gone", "preview": "three"}}}"#,
        )
        .unwrap();
        let next = daemon();
        next.resume_on_air(path.clone());
        let now = on_air(&next);
        assert_eq!(now.canvases["vertical"].scene.as_deref(), Some("two"));
        assert_eq!(now.canvases["vertical"].preview.as_deref(), Some("three"));
        assert_eq!(next.on_air.settle_state(), (true, None));
        next.on_air
            .on_event(&Event::EngineChanged { running: true });
        assert!(matches!(next.on_air.settle_state(), (true, Some(_))));
        next.on_air
            .on_event(&Event::EngineChanged { running: false });
        assert_eq!(next.on_air.settle_state(), (true, None));
        let partial = path.with_added_extension("partial");
        std::fs::write(&partial, b"{}").unwrap();
        next.on_air.stop();
        assert!(!path.exists() && !partial.exists());
    }
}
