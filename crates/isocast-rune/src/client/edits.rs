//! Optimistic edits use the same session queue as the other desktop
//! client. The call worker replies in order, including pipelined steps.

use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use isocast_protocol::api::{Applied, ApplyParams, EngineState, Live, Method};
use isocast_protocol::change::{Change, merge_patch};
use isocast_protocol::replay::{ReplayState, ReplayStatus};
use serde_json::{Value, json};

use crate::daemon::{CallError, Link};
use crate::session::{Edit, EditChange, EditOptions, Session, UndoRecord};
use crate::{App, model};

const PIPELINE: usize = 2;

impl App {
    pub fn reload(&mut self) {
        if self.client.reading_setup {
            // A change may have happened after the outstanding read.
            self.client.reload_at = Some(self.now);
            return;
        }
        self.client.reload_at = None;
        self.client.reading_setup = true;
        self.call_as::<Live>(Method::Get(None), |app, result| {
            app.client.reading_setup = false;
            if app.session.link != Some(Link::Connected) {
                return;
            }
            match result {
                Ok(live) => {
                    app.requeue_stale();
                    app.install_setup(live);
                }
                Err(error) => {
                    app.error(format!("Couldn’t read the live setup: {error}"));
                    // Without a fresh base, don't send the same stale request.
                    let mut stale = std::mem::take(&mut app.session.retry);
                    if !stale.is_empty() {
                        app.session.last_refusal = Some(error.message);
                        drop_queued_setups(&mut app.session, |_| true);
                    }
                    for edit in stale.iter_mut().rev() {
                        if let Some(record) = edit.undo.take() {
                            app.session.rollback_undo(record, edit.key.as_deref());
                        }
                    }
                    app.recompute();
                    for edit in stale {
                        app.complete(&edit, false);
                    }
                    if app.session.confirmed_gap {
                        // Keep blocking sends until a fresh setup succeeds,
                        // without spinning on immediate retries.
                        app.client.reload_at = Some(app.now + 0.5);
                        return;
                    }
                }
            }
            app.pump();
        });
    }

    pub(super) fn install_setup(&mut self, live: Live) {
        let s = &mut self.session;
        if s.loaded && live.revision < s.revision {
            return;
        }
        let had_gap = std::mem::take(&mut s.confirmed_gap);
        let (typed, setup) = match live.setup {
            Some(setup) => match isocast_protocol::to_json(&setup) {
                Ok(value) => (Some(Rc::new(setup)), Some(value)),
                Err(_) => (None, None),
            },
            None => (None, None),
        };
        let pair = (live.collection.map(|c| c.id), live.profile.map(|p| p.id));
        let previous = std::mem::replace(&mut self.client.library, pair);
        let switched =
            (previous.0.is_some() || previous.1.is_some()) && previous != self.client.library;
        if switched || (!s.loaded && s.confirmed != setup) {
            s.forget_undo();
        }
        if switched {
            // The Get is serialized after old applies. Nothing queued for
            // the previous library should reach the new one, even if it
            // happens to use the same source ids.
            s.forget();
            s.selection = None;
            self.client.edit_at = None;
        }
        let was_loaded = s.loaded;
        // This window's own edits are shown already, so what is new here was
        // done elsewhere. Another collection is another show: it just opens.
        self.animate |= was_loaded && !switched && s.confirmed != setup;
        let before = (s.revision, s.confirmed_setup());
        s.confirm_typed(setup, typed, live.revision);
        let confirmed_changed = before.1 != s.confirmed_setup();
        // Drop any queued whole-setup edit built before this reload changed
        // the revision or confirmed setup, instead of letting `pump()`
        // re-stamp it onto the newer revision and wipe external edits.
        let dropped_setup = was_loaded
            && !switched
            && drop_queued_setups(s, |base| {
                had_gap || confirmed_changed || base != live.revision
            });
        s.loaded = true;
        self.recompute();
        if had_gap || confirmed_changed {
            if !had_gap && before.0 == self.session.revision {
                self.session.completed();
            } else {
                self.session.changed_elsewhere();
            }
        }
        if dropped_setup {
            self.error("The setup changed elsewhere. Your change wasn’t applied; try again.");
        }
        if switched {
            for done in std::mem::take(&mut self.client.completions) {
                done(self, false);
            }
            crate::history::reload(self);
        }

        // Removing the scene on air can put another up without a scene event.
        let s = &self.session;
        let gone = |id: &String| {
            s.setup
                .as_ref()
                .is_none_or(|x| model::find_scene(x, id).is_none())
        };
        if was_loaded
            && (s.scene.iter().chain(&s.preview).any(gone)
                || (s.scene.is_none() && s.setup.as_ref().is_some_and(|x| !x.scenes.is_empty())))
        {
            self.session.switched_at = None;
            self.read_status(true);
        }
    }

    fn recompute(&mut self) {
        self.session.recompute();
        self.prune_selection();
    }

    pub fn edit(&mut self, patch: Value) {
        self.edit_then(patch, |_, _| {});
    }

    pub fn edit_then(&mut self, patch: Value, done: impl FnOnce(&mut App, bool) + 'static) {
        if !self.connected() {
            done(self, false);
            return;
        }
        self.client.completions.push_back(Box::new(done));
        self.enqueue(EditChange::Patch(patch), EditOptions::default(), None);
    }

    pub fn edit_live(&mut self, patch: Value, key: impl Into<String>) {
        if !self.connected() {
            return;
        }
        let key = key.into();
        let ms = if key.starts_with("audio:") { 50 } else { 16 };
        self.enqueue(
            EditChange::Patch(patch),
            EditOptions {
                interval: Duration::from_millis(ms),
                ..EditOptions::live(key)
            },
            None,
        );
    }

    pub fn replace_setup(&mut self, setup: Value) {
        if !self.connected() {
            return;
        }
        if self.session.confirmed_gap || !self.session.retry.is_empty() {
            // A whole-setup replace built before the reload finishes would
            // overwrite the unseen external revision (such as a hotkey mute).
            self.reload_for_gap();
            self.error("The setup changed elsewhere. Your change wasn’t applied; try again.");
            return;
        }
        let base = self.session.revision;
        self.enqueue(
            EditChange::Setup { setup, base },
            EditOptions::default(),
            None,
        );
    }

    fn reload_for_gap(&mut self) {
        if self.session.inflight.is_empty() && !self.client.reading_setup {
            self.reload();
        }
    }

    fn enqueue(&mut self, change: EditChange, options: EditOptions, undo: Option<UndoRecord>) {
        let s = &mut self.session;
        let change = match (change, s.setup_json()) {
            (EditChange::Patch(patch), Some(shown)) if !s.edit_canvas().is_main() => {
                EditChange::Patch(model::route_canvas(shown, s.edit_canvas(), patch))
            }
            (change, _) => change,
        };
        if !s.confirmed_gap {
            self.client.reload_at = None;
        }
        s.last_refusal = None;
        let undoable = !options.not_undoable;
        let undo = if undoable {
            s.remember_edit(options.key.as_deref())
                .map(UndoRecord::Created)
        } else {
            undo
        };
        if options.key.is_some()
            && let Some(last) = s.queue.back_mut()
            && last.key == options.key
            && let (EditChange::Patch(old), EditChange::Patch(new)) = (&mut last.change, &change)
        {
            *old = merge_patch(old, new);
            if last.undo.is_none() {
                last.undo = undo;
            }
        } else {
            s.queue.push_back(Edit {
                change,
                key: options.key,
                interval: options.interval,
                retried: false,
                undo,
                // The shared EditDone expects an Rc<App>. Rune completions
                // instead run on the mutable state in `complete`.
                done: Vec::new(),
            });
        }
        self.recompute();
        if undoable {
            self.session.remembered();
        }
        self.pump();
    }

    pub fn undo(&mut self) {
        self.step_history(false);
    }

    pub fn redo(&mut self) {
        self.step_history(true);
    }

    fn step_history(&mut self, redo: bool) {
        if !self.connected() {
            return;
        }
        if self.session.confirmed_gap || !self.session.retry.is_empty() {
            // Wait for the fresh setup before computing a whole-setup undo,
            // so an unseen external revision cannot be overwritten.
            self.reload_for_gap();
            self.toast("The setup changed elsewhere; reading it before undoing.");
            return;
        }
        let Some((mut setup, moved)) = self.session.step(redo) else {
            return;
        };
        let kept = self.keep_muted(&mut setup);
        // A history step must never toggle developer mode.
        let now = self.session.setup_json();
        if let Some(map) = setup.as_object_mut() {
            if let Some(dev) = now.and_then(|v| v.get("developer")) {
                map.insert("developer".into(), dev.clone());
            } else {
                map.remove("developer");
            }
        }
        // "Restored…" with its own Undo is no longer so.
        if self.notice.as_ref().is_some_and(|n| n.offers()) {
            self.notice = None;
        }
        if self.session.is_same_setup(&setup) {
            self.session.drop_step(&moved);
        } else {
            self.session.set_step_after(&moved, setup.clone());
            let base = self.session.revision;
            self.enqueue(
                EditChange::Setup { setup, base },
                EditOptions {
                    not_undoable: true,
                    ..EditOptions::default()
                },
                Some(UndoRecord::Step(moved)),
            );
        }
        if !kept.is_empty() {
            self.toast(format!("{}.", kept.join(". ")));
        }
    }

    /// While people hear them (or an output or replay buffer is starting or
    /// running), a step in history never unmutes a source: the engine's own
    /// undo doesn't either. Returns what it says about each.
    fn keep_muted(&self, setup: &mut Value) -> Vec<String> {
        let replay_active = |r: &ReplayStatus| r.state == ReplayState::Running;
        let on_air = crate::controls::recording(self)
            || crate::controls::stream_on(self)
            || self
                .session
                .status
                .as_ref()
                .is_some_and(|x| x.state == EngineState::Starting)
            || self.session.busy_record
            || self.session.busy_stream
            || self.session.busy_canvas_stream
            || self.session.busy_replay
            || self.session.replay.as_ref().is_some_and(replay_active)
            || self
                .session
                .canvases
                .iter()
                .any(|c| c.replay.as_ref().is_some_and(replay_active));
        if !on_air {
            return Vec::new();
        }
        let (Some(now), Some(sources)) = (
            &self.session.setup,
            setup.get_mut("sources").and_then(Value::as_array_mut),
        ) else {
            return Vec::new();
        };
        let mut kept = Vec::new();
        for source in sources {
            let id = source["id"].as_str().unwrap_or_default();
            if let Some(muted) = now.source(id).filter(|src| src.audio.muted)
                && source["audio"]["muted"] != true
            {
                kept.push(format!("{} stays muted", model::source_name(muted)));
                *source = merge_patch(source, &json!({"audio": {"muted": true}}));
            }
        }
        kept
    }

    pub(super) fn pump(&mut self) {
        if self.client.reading_setup {
            return;
        }
        // Wait for all predictions to settle before reading the revision for a
        // retry or a revision gap. A new gesture step can't bypass this barrier.
        if !self.session.retry.is_empty() || self.session.confirmed_gap {
            if self.session.inflight.is_empty() {
                self.reload();
            }
            return;
        }
        loop {
            let s = &mut self.session;
            let Some(next) = s.queue.front() else { return };
            if !s.inflight.is_empty()
                && (!next.pipelines()
                    || s.inflight.len() >= PIPELINE
                    || !s.inflight.iter().all(|(edit, _)| edit.pipelines()))
            {
                return;
            }
            if let Some(due) = self
                .client
                .last_edit_at
                .map(|at| at + next.interval.as_secs_f64())
                && self.now < due
            {
                if self.client.edit_at != Some(due) {
                    self.client.edit_at = Some(due);
                    if let Some(wake) = &self.waker {
                        wake();
                    }
                }
                return;
            }
            self.client.edit_at = None;
            let edit = s.queue.pop_front().expect("queue has a front");
            let revision = s.inflight.back().map_or(s.revision, |(_, base)| base + 1);
            let change = match &edit.change {
                EditChange::Patch(patch) => Change::Patch(patch.clone()),
                EditChange::Setup { setup: value, base } => {
                    if *base != revision {
                        if let Some(record) = edit.undo {
                            self.session.rollback_undo(record, edit.key.as_deref());
                        }
                        self.recompute();
                        self.error(
                            "The setup changed elsewhere. Your change wasn’t applied; try again.",
                        );
                        continue;
                    }
                    match serde_json::from_value(value.clone()) {
                        Ok(setup) => Change::Setup(Box::new(setup)),
                        Err(error) => {
                            if let Some(record) = edit.undo {
                                self.session.rollback_undo(record, edit.key.as_deref());
                            }
                            self.recompute();
                            self.error(format!("The setup isn’t valid: {error}"));
                            continue;
                        }
                    }
                }
            };
            let params = ApplyParams {
                message: None,
                by: Some("app".into()),
                revision,
                change,
                live: edit.pipelines(),
            };
            s.inflight.push_back((edit, revision));
            s.applies_sent += 1;
            s.most_in_flight = s.most_in_flight.max(s.inflight.len());
            self.client.last_edit_at = Some(self.now);
            self.call_as(Method::Apply(Box::new(params)), Self::applied);
        }
    }

    fn applied(&mut self, result: Result<Applied, CallError>) {
        let s = &mut self.session;
        let Some((mut edit, base)) = s.inflight.pop_front() else {
            return;
        };
        let mut reload_now = false;
        match result {
            Ok(applied) => {
                let prev_rev = s.revision;
                let gap = base != prev_rev || applied.revision > prev_rev.saturating_add(1);
                self.history
                    .made(applied.version.as_deref(), applied.revision);
                let setup = match &edit.change {
                    EditChange::Setup { setup, .. } => Some(setup.clone()),
                    EditChange::Patch(patch) => {
                        s.confirmed.as_ref().map(|doc| merge_patch(doc, patch))
                    }
                };
                s.confirm(setup, applied.revision);
                if edit.pipelines() {
                    // A later absolute step already succeeded for this key.
                    s.retry.retain(|old| old.key != edit.key);
                }
                let dropped_setup = if gap {
                    // A pipelined edit matched an external revision we never
                    // read (e.g. a hotkey mute). Hold further sends behind an
                    // immediate reload and drop queued whole-setup writes
                    // built from the stale copy.
                    s.confirmed_gap = true;
                    drop_queued_setups(s, |_| true)
                } else {
                    // Queued whole-setup edits already include this window's
                    // own just-confirmed edit, so advance their base with it.
                    for queued in &mut s.queue {
                        if let EditChange::Setup {
                            base: setup_base, ..
                        } = &mut queued.change
                            && *setup_base == prev_rev
                        {
                            *setup_base = applied.revision;
                        }
                    }
                    false
                };
                self.recompute();
                if gap {
                    self.session.changed_elsewhere();
                }
                if dropped_setup {
                    self.error(
                        "The setup changed elsewhere. Your change wasn’t applied; try again.",
                    );
                }
                if !applied.notes.is_empty() && !edit.pipelines() {
                    // The daemon may have adjusted a whole-setup apply (for
                    // example keeping a hidden app); read it back promptly.
                    reload_now = matches!(edit.change, EditChange::Setup { .. });
                    let notes = applied.notes.join(". ");
                    if let Some(notice) = &self.notice
                        && !notice.error
                        && !notice.offers()
                        && matches!(edit.undo, Some(UndoRecord::Step(_)))
                    {
                        let joined = format!("{} {notes}", notice.message);
                        self.toast_long(joined);
                    } else {
                        self.toast_long(notes);
                    }
                }
                self.complete(&edit, true);
            }
            Err(error) => {
                if error.is_stale() {
                    s.applies_stale += 1;
                    if !edit.retried && matches!(edit.change, EditChange::Patch(_)) {
                        edit.retried = true;
                        s.retry.push_back(edit);
                        self.pump();
                        return;
                    }
                }
                // Any queued whole-setup edit was built assuming this failed
                // edit had landed; drop it (newest first) before rolling back
                // this edit's own undo record.
                drop_queued_setups(s, |_| true);
                if let Some(record) = edit.undo.take() {
                    s.rollback_undo(record, edit.key.as_deref());
                }
                let message = match &s.setup {
                    Some(setup) => named_paths(&error.message, setup),
                    None => error.message.clone(),
                };
                let title = if error.is_stale() {
                    "The setup changed elsewhere. Your change wasn’t applied"
                } else {
                    "Couldn’t apply the change"
                };
                s.last_refusal = Some(message.clone());
                self.recompute();
                self.error(format!("{title}: {message}"));
                self.complete(&edit, false);
                self.reload();
                return;
            }
        }
        if self.session.editing() || self.session.confirmed_gap {
            self.pump();
        } else if reload_now {
            self.reload();
        } else {
            // Read back defaults and any concurrent changes after a gesture.
            self.client.reload_at = Some(self.now + 0.5);
        }
    }

    fn complete(&mut self, edit: &Edit, applied: bool) {
        if edit.key.is_none()
            && matches!(edit.change, EditChange::Patch(_))
            && let Some(done) = self.client.completions.pop_front()
        {
            done(self, applied);
        }
    }

    fn requeue_stale(&mut self) {
        let s = &mut self.session;
        while let Some(edit) = s.retry.pop_back() {
            if edit.key.is_some()
                && let Some(next) = s.queue.front_mut()
                && next.key == edit.key
                && let (EditChange::Patch(older), EditChange::Patch(newer)) =
                    (&edit.change, &mut next.change)
            {
                *newer = merge_patch(older, newer);
                next.retried = true;
                if next.undo.is_none() {
                    next.undo = edit.undo;
                }
            } else {
                s.queue.push_front(edit);
            }
        }
    }
}

/// Remove queued whole-setup edits captured before a revision gap, rolling
/// back their undo-stack changes newest first. Whole-setup edits never push to
/// `ClientState::completions`, so completion order stays intact.
fn drop_queued_setups(s: &mut Session, stale: impl Fn(u64) -> bool) -> bool {
    let mut kept = VecDeque::with_capacity(s.queue.len());
    let mut dropped = Vec::new();
    while let Some(edit) = s.queue.pop_front() {
        if let EditChange::Setup { base, .. } = &edit.change
            && stale(*base)
        {
            dropped.push(edit);
        } else {
            kept.push_back(edit);
        }
    }
    s.queue = kept;
    let any = !dropped.is_empty();
    for edit in dropped.into_iter().rev() {
        if let Some(record) = edit.undo {
            s.rollback_undo(record, edit.key.as_deref());
        }
    }
    any
}

// Give a refusal's numeric setup paths the source and scene names people see.
fn named_paths(message: &str, setup: &isocast_protocol::Setup) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(at) = [rest.find("sources["), rest.find("scenes[")]
        .into_iter()
        .flatten()
        .min()
    {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        let Some((path, after)) = tail.split_once(']') else {
            out.push_str(tail);
            return out;
        };
        let name = path.split_once('[').and_then(|(list, index)| {
            let index = index.parse::<usize>().ok()?;
            if list == "sources" {
                setup
                    .sources
                    .get(index)
                    .map(|s| format!("“{}”", model::source_name(s)))
            } else {
                setup
                    .scenes
                    .get(index)
                    .map(|s| format!("scene “{}”", model::scene_name(s)))
            }
        });
        if let Some(name) = name {
            out.push_str(&name);
            if let Some(field) = after.strip_prefix('.') {
                out.push(' ');
                rest = field;
                continue;
            }
        } else {
            out.push_str(path);
            out.push(']');
        }
        rest = after;
    }
    out.push_str(rest);
    out
}
