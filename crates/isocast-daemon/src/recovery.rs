//! Failure boundaries and orderly shutdown after broken shared state.
use crate::Daemon;
use isocast_protocol::api::{Event, socket_path};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use std::time::{Duration, Instant};

impl Daemon {
    pub(crate) fn contain(self: &Arc<Self>, name: &str, run: impl FnOnce()) {
        if let Err(message) = isocast_diagnostics::contain(name, run) {
            self.worker_failed(message);
        }
    }

    pub(crate) fn worker_failed(self: &Arc<Self>, message: String) {
        isocast_diagnostics::emit(
            "error",
            "recovery",
            "worker panic contained",
            serde_json::json!({"error":message}),
        );
        // Only a panic that cut a change to the control state short leaves
        // it possibly inconsistent; one that only read it (housekeeping)
        // leaves recordings and the stream running.
        if self.state.is_broken() {
            self.emergency_stop(message);
        } else {
            self.publish(Event::Warning { message });
        }
    }

    /// Never unwind through the recorder's ownership. Extract only stop
    /// handles from broken state, finalize outside it, and then terminate.
    pub(crate) fn emergency_stop(self: &Arc<Self>, why: String) {
        if self.emergency.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shutting_down.store(true, Ordering::SeqCst);
        self.engine_ready.notify_all();
        let why = isocast_diagnostics::redact::Redactor::default().text(&why);
        let daemon = self.clone();
        std::thread::spawn(move || {
            let finished = Arc::new(AtomicBool::new(false));
            let watchdog = finished.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(10));
                if !watchdog.load(Ordering::SeqCst) {
                    isocast_diagnostics::emit(
                        "error",
                        "recovery",
                        "emergency finalization timed out; durable fragments retained",
                        serde_json::Value::Null,
                    );
                    // Do not run destructors of broken state or manufacture
                    // SIGABRT. No clean marker: startup will repair manifests.
                    std::process::exit(70);
                }
            });
            isocast_diagnostics::emit(
                "error",
                "recovery",
                "emergency stop: finalizing recording and stream",
                serde_json::json!({"reason":why}),
            );
            let (done, stream, engine) = {
                let mut state = daemon.state.lock();
                let done = state.session.as_ref().map(|s| {
                    s.stop.store(true, Ordering::SeqCst);
                    s.done.clone()
                });
                #[cfg(windows)]
                if let Some(control) = state.control() {
                    control.shutdown_metadata();
                    if done.is_some() {
                        control.wake_recording();
                    }
                }
                (
                    done,
                    std::mem::take(&mut state.streams),
                    state.engine.clone(),
                )
            };
            let deadline = Instant::now() + Duration::from_secs(9);
            // Stop the streams concurrently within the same deadline, while
            // their sources still run, so one stalled stream cannot starve
            // recording finalization.
            let (stream_tx, stream_rx) = std::sync::mpsc::channel();
            let mut stopping_streams = 0usize;
            for (_, output) in stream {
                if let crate::streams::Output::Running(stream) = output {
                    let tx = stream_tx.clone();
                    if std::thread::Builder::new()
                        .name("emergency stream stop".into())
                        .spawn(move || {
                            let _ = isocast_diagnostics::contain("emergency stream stop", || {
                                stream.stop()
                            });
                            let _ = tx.send(());
                        })
                        .is_ok()
                    {
                        stopping_streams += 1;
                    }
                }
            }
            drop(stream_tx);
            // Wait only on the active session's own outcome so an idle stop or
            // a failed session never marks a prior clean `state.last` take.
            let report = done.and_then(|done| {
                let (outcome, ended) = &*done;
                let mut outcome = outcome.lock();
                while outcome.is_none() {
                    if ended.wait_until(&mut outcome, deadline).timed_out() {
                        break;
                    }
                }
                outcome.clone().and_then(Result::ok)
            });
            while stopping_streams > 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || stream_rx.recv_timeout(remaining).is_err() {
                    break;
                }
                stopping_streams -= 1;
            }
            if let Some(report) = &report {
                isocast_engine::record::mark_interrupted(report, &why);
            }
            // Persist an explicit emergency reason independent of the log disk,
            // before engine teardown in case a driver stalls until the watchdog.
            let path = isocast_protocol::api::setup_path().with_extension("emergency.json");
            let safe = isocast_diagnostics::redact::Redactor::default().value(
                &serde_json::json!({"reason":why,"recording":report,"at":crate::now().as_nanos()}),
            );
            write_emergency_file(&path, &safe.to_string());
            if let Some(engine) = engine {
                let _ = isocast_diagnostics::contain("emergency engine stop", || engine.stop());
            }
            isocast_diagnostics::emit(
                "error",
                "recovery",
                "emergency finalization finished",
                serde_json::json!({"reason":why,"recording_finalized":report.is_some()}),
            );
            let _ = std::fs::remove_file(socket_path());
            finished.store(true, Ordering::SeqCst);
            // This was orderly media finalization, but an abnormal daemon exit.
            std::process::exit(70);
        });
    }

    /// The recordings folders recordings were made in lately (newest
    /// last), as `remember_recording_folder` keeps them.
    pub(crate) fn remembered_recording_folders(&self) -> Vec<PathBuf> {
        isocast_protocol::project::remembered_roots()
    }

    /// Remember a recordings folder (a failure is logged: the folder's
    /// projects are then listed only while it is the setup's).
    pub(crate) fn remember_recording_folder(&self, folder: &std::path::Path) {
        if let Err(err) = isocast_protocol::project::remember_root(folder) {
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: could not remember the recordings folder {}: {err}",
                folder.display()
            );
        }
    }

    pub(crate) fn recover_recordings(&self) {
        // Each recordings folder, and every project folder in it.
        let mut folders: Vec<PathBuf> = self
            .recording_roots()
            .iter()
            .flat_map(|root| isocast_protocol::project::recording_folders(root, 50))
            .collect();
        folders.sort();
        folders.dedup();
        let mut recovered = folders
            .iter()
            .flat_map(|p| isocast_engine::record::recover_interrupted(crate::platform::native(), p))
            .collect::<Vec<_>>();
        recovered.sort_by(|a, b| b.recording.started_at.cmp(&a.recording.started_at));
        recovered.truncate(20);
        for take in recovered.iter().filter(|r| r.newly_detected) {
            #[cfg(any(windows, target_os = "linux"))]
            self.publish(Event::Warning {
                message: format!(
                    "recording recovery inspected {}; see the manifest and status.interrupted for each file's verified media, unknown counts and any persistence errors",
                    take.manifest.display(),
                ),
            });
            #[cfg(not(any(windows, target_os = "linux")))]
            {
                // Files a crash-safe writer left were finished from their
                // fragments just now; the manifest's errors say what each holds.
                let finished = take.recording.errors.iter().any(|e| {
                    e.contains("crash-safe fragments that reached the disk")
                        || e.contains("completed at launch")
                });
                self.publish(Event::Warning {
                message: if finished {
                    format!(
                        "recording interrupted: {}; its files were finished from what reached the disk (see the manifest's errors and status.interrupted)",
                        take.manifest.display(),
                    )
                } else {
                    format!(
                        "recording interrupted: {}; recoverable duration unknown; inspect status.interrupted or bug_report",
                        take.manifest.display(),
                    )
                },
            });
            }
        }
        *self.interrupted_unnoted.lock() = recovered
            .iter()
            .filter(|r| r.newly_detected)
            .map(|take| take.manifest.clone())
            .collect();
        *self.interrupted.lock() = recovered;
    }
}

fn write_emergency_file(path: &std::path::Path, body: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let partial = path.with_added_extension("partial");
    let _ = std::fs::remove_file(&partial);
    if let Ok(mut file) = isocast_diagnostics::private_file(&partial) {
        let ok = file.write_all(body.as_bytes()).is_ok()
            && file.flush().is_ok()
            && file.sync_all().is_ok();
        drop(file);
        if ok {
            let _ = isocast_protocol::fs::replace(&partial, path);
        } else {
            let _ = std::fs::remove_file(&partial);
        }
    }
}
