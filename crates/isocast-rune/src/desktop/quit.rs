//! Closing a viewer never silently stops or abandons an active take. A stop
//! must be acknowledged on each active canvas before we may close the app.
use isocast_protocol::{
    CanvasId,
    api::{EngineState, Method, StopParams, StreamStartParams},
    stream::StreamState,
};
use rune::{El, row};
use std::collections::BTreeSet;

use crate::{App, kit, projectors};

#[derive(Default, PartialEq, Eq)]
pub enum Quit {
    #[default]
    Idle,
    Asking,
    Stopping,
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

    fn stop_and_quit(&mut self) {
        let (recording, streams) = self.active_outputs();
        let mut stops = Vec::new();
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
        for canvas in streams {
            stops.push(Method::StreamStop(Some(StreamStartParams {
                canvas,
                ..Default::default()
            })));
        }
        self.quit = Quit::Stopping;
        self.next_stop(stops.into_iter());
    }

    fn next_stop(&mut self, mut stops: std::vec::IntoIter<Method>) {
        if let Some(method) = stops.next() {
            let recording = matches!(method, Method::Stop(_));
            self.call(method, move |s, result| match result {
                Ok(report) => {
                    if recording && let Some(error) = report["errors"][0].as_str() {
                        s.quit = Quit::Idle;
                        s.error(format!("Recording finished with errors: {error}"));
                        s.refresh_status();
                        return;
                    }
                    s.next_stop(stops);
                }
                Err(e) => {
                    s.quit = Quit::Idle;
                    s.error(format!("Couldn’t stop, so Isocast stayed open: {e}"));
                    s.refresh_status();
                }
            });
        } else {
            self.exit = true;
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
        row().child(kit::muted("Stopping…"))
    } else {
        row()
            .gap(8.)
            .justify_end()
            .child(kit::button("cancel", "Cancel", App::close_dialog))
            .child(kit::button("keep-going", keep, |s| s.exit = true))
            .child(kit::primary(
                "stop-quit",
                "Stop and Quit",
                App::stop_and_quit,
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
