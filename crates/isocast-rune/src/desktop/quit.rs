//! Closing a viewer never silently stops or abandons an active take. A stop
//! must be acknowledged on each active canvas before we may close the app.
use isocast_protocol::{
    CanvasId,
    api::{EngineState, Method, StopParams, StreamStartParams},
    stream::StreamState,
};
use rune::{El, Tx, WakeKey, row};
use std::collections::BTreeSet;

use crate::{App, kit, projectors};

/// How long to wait on in-flight stop RPCs before offering an escape.
pub(super) const STALL_SECONDS: f64 = 10.;
const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"isoquit1"));

#[derive(Default, PartialEq, Eq)]
pub enum Quit {
    #[default]
    Idle,
    Asking,
    Stopping,
}

#[derive(Default)]
pub(super) struct Attempt {
    generation: u64,
    started_at: Option<f64>,
    remaining: usize,
    errors: Vec<String>,
}

impl App {
    fn active_outputs(&self) -> (bool, BTreeSet<CanvasId>) {
        let recording = self
            .session
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.state, EngineState::Starting | EngineState::Recording));
        let streams = self
            .session
            .stream
            .iter()
            .chain(&self.session.vertical_streams)
            .chain(self.session.canvases.iter().flat_map(|c| &c.streams))
            .filter(|x| {
                matches!(
                    x.state,
                    StreamState::Live | StreamState::Connecting | StreamState::Reconnecting
                )
            })
            .map(|x| x.canvas)
            .collect();
        (recording, streams)
    }

    pub fn can_leave(&mut self) -> bool {
        if self.exit || projectors::active(self) {
            return true;
        }
        if self.quit != Quit::Idle {
            return false;
        }
        let (recording, streams) = self.active_outputs();
        if self.session.busy_record || self.session.busy_stream || self.session.busy_canvas_stream {
            self.toast("Wait for the engine to finish, then close Isocast.");
            return false;
        }
        if !recording && streams.is_empty() {
            return true;
        }
        self.quit = Quit::Asking;
        self.menu = None;
        false
    }

    fn cancel_quit(&mut self) {
        let generation = self.layout.quit.generation.wrapping_add(1);
        self.layout.quit = Attempt {
            generation,
            ..Attempt::default()
        };
        self.quit = Quit::Idle;
    }

    fn stop_and_quit(&mut self) {
        let (recording, streams) = self.active_outputs();
        let mut stops = Vec::new();
        // End live streams alongside recording so a slow or failing Stop never
        // leaves viewers watching. Each runs on its own worker thread.
        for canvas in streams {
            stops.push(Method::StreamStop(Some(StreamStartParams {
                canvas,
                ..Default::default()
            })));
        }
        if recording {
            let params = self
                .session
                .status
                .as_ref()
                .and_then(|s| s.session.clone())
                .map(|session| StopParams {
                    session: Some(session),
                });
            stops.push(Method::Stop(params));
        }
        if stops.is_empty() {
            self.exit = true;
            return;
        }
        let generation = self.layout.quit.generation.wrapping_add(1);
        self.layout.quit = Attempt {
            generation,
            started_at: Some(self.now),
            remaining: stops.len(),
            errors: Vec::new(),
        };
        self.quit = Quit::Stopping;
        for method in stops {
            let recording = matches!(method, Method::Stop(_));
            self.call(method, move |s, result| {
                if s.quit != Quit::Stopping || s.layout.quit.generation != generation {
                    return;
                }
                match result {
                    Ok(report) if recording => {
                        if let Some(list) = report["errors"].as_array() {
                            let msgs: Vec<_> = list.iter().filter_map(|v| v.as_str()).collect();
                            if !msgs.is_empty() {
                                s.layout.quit.errors.push(format!(
                                    "Recording finished with errors: {}",
                                    msgs.join("; ")
                                ));
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => s.layout.quit.errors.push(e.to_string()),
                }
                s.layout.quit.remaining = s.layout.quit.remaining.saturating_sub(1);
                if s.layout.quit.remaining > 0 {
                    return;
                }
                let errors = std::mem::take(&mut s.layout.quit.errors);
                s.layout.quit.started_at = None;
                if errors.is_empty() {
                    s.exit = true;
                    return;
                }
                s.quit = Quit::Idle;
                let message = if errors.len() == 1
                    && errors[0].starts_with("Recording finished with errors:")
                {
                    errors[0].clone()
                } else {
                    format!(
                        "Couldn’t stop, so Isocast stayed open: {}",
                        errors.join("; ")
                    )
                };
                s.error(message);
                s.refresh_status();
            });
        }
    }
}

pub fn prompt(s: &App) -> El {
    let (recording, streams) = s.active_outputs();
    let (heading, keep) = match (recording, streams.is_empty()) {
        (true, true) => ("You’re recording", "Keep Recording"),
        (true, false) => ("You’re recording and streaming", "Keep Both Going"),
        (false, false) => ("You’re streaming", "Keep Streaming"),
        (false, true) => ("Close Isocast?", "Quit"),
    };
    let buttons = if s.quit == Quit::Stopping {
        let stalled = s
            .layout
            .quit
            .started_at
            .is_some_and(|at| s.now - at >= STALL_SECONDS);
        if stalled {
            row()
                .gap(8.)
                .center_y()
                .justify_end()
                .child(kit::muted("Still stopping…"))
                .child(kit::button("quit-stay", "Stay Open", App::cancel_quit))
                .child(kit::button("quit-anyway", "Close Window Anyway", |s| {
                    s.exit = true;
                }))
        } else {
            row().child(kit::muted("Stopping…"))
        }
    } else {
        row()
            .gap(8.)
            .justify_end()
            .child(kit::button("cancel", "Cancel", App::close_dialog))
            .child(kit::button("keep-going", keep, |s| s.exit = true))
            .child(kit::primary("stop-quit", "Stop and Quit", |_| {}).on_press(
                |s: &mut App, tx: &mut Tx| {
                    s.stop_and_quit();
                    if s.quit == Quit::Stopping {
                        tx.wake_at_key(WAKE, tx.clock() + STALL_SECONDS);
                    }
                },
            ))
    };
    kit::sheet(
        heading,
        480.,
        kit::label(if crate::update::staged() {
            "The update installs when Isocast closes. If you keep going, the engine updates after you stop it."
        } else {
            "If you keep going, reopen Isocast to stop the engine."
        }).wrap(),
        buttons,
    )
}
