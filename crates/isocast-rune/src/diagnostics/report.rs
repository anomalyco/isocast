//! A preview is in memory. Save ZIP requests a fresh private snapshot:
//! the wire API can reuse a preview id for submission only, never a local
//! save. No action here submits a report or opens a public issue.

use isocast_diagnostics::{redact::Redactor, scan};
use isocast_protocol::api::Method;
use isocast_protocol::diagnostics::{BugReport, BugReportParams, ReportFile, ReportFileParams};
use rune::{El, col, row};

use super::{App, REPORT, call, detail, engine, kit, location, problem, section};

#[derive(Default)]
pub(super) struct State {
    description: String,
    shown: Option<BugReport>,
    busy: Option<&'static str>,
    error: Option<String>,
    withheld: bool,
    devices_checked: bool,
    triage: bool,
    page: Option<Page>,
}

struct Page {
    data: ReportFile,
    offset: usize,
    // Pages can end early at a UTF-8 boundary. Never guess byte offsets.
    previous: Vec<usize>,
}

impl State {
    pub(super) fn scroll_key(&self) -> String {
        if self.error.is_some() {
            return "diagnostics/report/error".into();
        }
        match &self.page {
            Some(page) => format!("diagnostics/report/page/{}", page.offset),
            None if self.shown.as_ref().is_some_and(|r| r.archive.is_some()) => {
                "diagnostics/report/saved".into()
            }
            None => "diagnostics/report".into(),
        }
    }

    fn has_preview(&self) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|r| r.preview_id.is_some() && r.archive.is_none())
    }
}

fn preview(s: &mut App) {
    collect(s, true);
}

fn save(s: &mut App) {
    let state = &s.diagnostics.report;
    if !state.has_preview() || state.page.is_some() || state.busy.is_some() {
        return;
    }
    // A disconnected preview omits historical logs and live settings.
    // Reconnecting or disconnecting changes the scope of the next collection.
    let from_engine = state.shown.as_ref().and_then(engine_preview).is_some();
    let connected = s.connected();
    if connected && !from_engine {
        s.diagnostics.report.shown = None;
        s.diagnostics.report.error =
            Some("The engine reconnected. Preview the full report before saving.".into());
        return;
    }
    if !connected && from_engine {
        s.diagnostics.report.shown = None;
        s.diagnostics.report.error =
            Some("The engine disconnected. Preview the offline report before saving.".into());
        return;
    }
    collect(s, false);
}

fn collect(s: &mut App, preview: bool) {
    let connected = s.connected();
    let has_devices = s.session.devices.is_some();
    let state = &mut s.diagnostics.report;
    if s.dialog != REPORT || state.busy.is_some() {
        return;
    }
    let text = state.description.trim();
    if text.chars().count() > 8000 {
        state.error = Some("Shorten the description to 8,000 characters or fewer.".into());
        return;
    }
    // The daemon logs API requests. Reject sensitive prose before it gets
    // there; never attach a toast, log line, path or setup from the client.
    if !text.is_empty() {
        if !has_devices && connected && !state.devices_checked {
            state.busy = Some("Checking description…");
            state.error = None;
            call(
                s,
                Method::Devices,
                move |s, result: Result<isocast_protocol::devices::Devices, _>| {
                    s.diagnostics.report.busy = None;
                    s.diagnostics.report.devices_checked = true;
                    if let Ok(devices) = result {
                        s.session.devices = Some(devices);
                    }
                    collect(s, preview);
                },
            );
            return;
        }
        let devices = serde_json::to_value(&s.session.devices).unwrap_or_default();
        if scan::find(text).is_some()
            || Redactor::report(true, &devices, Vec::new()).text(text) != text
        {
            state.error = Some(
                "Remove credentials, links, paths and device names from the description.".into(),
            );
            return;
        }
    }
    let params = BugReportParams {
        describe: (!text.is_empty()).then(|| text.to_owned()),
        preview,
        hash_paths: true,
        submit: false,
        ..Default::default()
    };
    state.error = None;
    if preview {
        state.shown = None;
        state.withheld = false;
    }
    state.busy = Some(if preview {
        "Preparing preview…"
    } else {
        "Saving ZIP…"
    });
    call(
        s,
        Method::BugReport(params),
        move |s, result: Result<BugReport, _>| {
            let state = &mut s.diagnostics.report;
            state.busy = None;
            match result {
                Err(error) => state.error = Some(error),
                Ok(report) if preview && report.preview_id.is_none() => {
                    state.error = Some("The engine couldn’t prepare a preview.".into());
                }
                Ok(report) if !preview && report.archive.is_none() => {
                    state.error = Some("The engine didn’t return a saved ZIP location.".into());
                }
                Ok(mut report) => {
                    if report.redaction["hash_paths"].as_bool() != Some(true)
                        || scan::find(&report.issue_body).is_some()
                    {
                        // A save recollects current data. If the result changed,
                        // keep its location visible (never unlink a remote path)
                        // with a do-not-share warning, and withhold contents.
                        let message = if preview {
                            "The report didn’t pass the privacy check. Its contents are hidden."
                        } else {
                            "The saved ZIP didn’t pass the privacy check. Do not share it; delete or inspect it privately."
                        };
                        state.error = Some(message.into());
                        report.issue_body.clear();
                        report.files.clear();
                        report.file_sizes.clear();
                        state.withheld = !preview;
                        state.shown = (!preview).then_some(report);
                        state.page = None;
                        if !preview && s.dialog != REPORT {
                            s.error(message);
                        }
                        return;
                    }
                    state.withheld = false;
                    state.shown = Some(report);
                    state.triage = false;
                    state.page = None;
                    if !preview && s.dialog != REPORT {
                        s.toast("Diagnostic ZIP saved. See Diagnostics › Report a Bug.");
                    }
                }
            }
        },
    );
}

/// App-only previews are cached by the offline worker, not by the daemon.
/// They still return the complete issue text and file index.
fn engine_preview(report: &BugReport) -> Option<&str> {
    report
        .preview_id
        .as_deref()
        .filter(|id| !id.starts_with("app-"))
}

const SCAN_OVERLAP: usize = 512;

fn utf8_tail(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    if start > 0 {
        // Avoid slicing inside a word or scheme prefix (e.g. `hotkey` -> `key`,
        // `git+https://` -> `https://`), while keeping most of the overlap.
        let limit = (start + 64).min(text.len());
        let word = |c: char| c.is_ascii_alphanumeric() || "+.-_".contains(c);
        while start < limit && text[..start].chars().next_back().is_some_and(word) {
            let Some(ch) = text[start..].chars().next() else {
                break;
            };
            start += ch.len_utf8();
        }
    }
    &text[start..]
}

fn opening_quote(before: &str) -> &'static str {
    if before.ends_with("\\\"") {
        "\\\""
    } else if before.ends_with('"') {
        "\""
    } else if before.ends_with('\'') {
        "'"
    } else {
        ""
    }
}

fn page_leaks(tail: &str, content: &str, has_more: bool) -> bool {
    const REDACTED: &str = "[redacted]";
    let mut sample = String::with_capacity(tail.len() + content.len() + REDACTED.len() + 3);
    sample.push_str(tail);
    sample.push_str(content);
    if has_more {
        // Defer a trailing `[redacted]` marker and its matching closing quote
        // (required by exact-marker scanning) across the 8 KiB page boundary
        // until the next page arrives with `tail` prepended.
        if let Some(before) = sample.strip_suffix("[redacted]\\") {
            let quote = opening_quote(before);
            if quote == "\\\"" {
                sample.push('"');
            } else if quote.is_empty() {
                sample.push('n');
            }
        } else if let Some(n) = (1..=REDACTED.len())
            .rev()
            .find(|&n| sample.ends_with(&REDACTED[..n]))
        {
            let quote = opening_quote(&sample[..sample.len() - n]);
            sample.push_str(&REDACTED[n..]);
            sample.push_str(quote);
        } else {
            let (before, close) = if let Some(b) = sample.strip_suffix("\\\"") {
                (b, "\\\"")
            } else if let Some(b) = sample.strip_suffix('"') {
                (b, "\"")
            } else if let Some(b) = sample.strip_suffix('\'') {
                (b, "'")
            } else {
                (sample.as_str(), "")
            };
            let is_assign = before.trim_end().ends_with([':', '=']);
            if is_assign {
                sample.push_str(REDACTED);
                sample.push_str(close);
            } else if sample
                .strip_suffix('\\')
                .is_some_and(|b| b.trim_end().ends_with([':', '=']))
            {
                sample.push('"');
                sample.push_str(REDACTED);
                sample.push_str("\\\"");
            }
        }
    }
    scan::find(&sample).is_some()
}

fn read_file(s: &mut App, file: &str, offset: usize, previous: Vec<usize>) {
    let state = &mut s.diagnostics.report;
    if s.dialog != REPORT || state.busy.is_some() {
        return;
    }
    let Some(report) = &state.shown else { return };
    let Some(id) = engine_preview(report) else {
        return;
    };
    if !report.file_sizes.contains_key(file) {
        return;
    }
    let tail = state
        .page
        .as_ref()
        .filter(|page| page.data.file == file && page.data.next_offset == Some(offset))
        .map(|page| utf8_tail(&page.data.content, SCAN_OVERLAP).to_owned())
        .unwrap_or_default();
    let params = ReportFileParams {
        preview_id: id.to_owned(),
        file: file.to_owned(),
        offset,
        limit: Some(8192),
    };
    state.busy = Some("Reading preview…");
    state.error = None;
    call(
        s,
        Method::ReportFile(params),
        move |s, result: Result<ReportFile, _>| {
            let state = &mut s.diagnostics.report;
            state.busy = None;
            match result {
                Ok(data) if page_leaks(&tail, &data.content, data.next_offset.is_some()) => {
                    state.page = None;
                    state.shown = None;
                    state.error = Some(
                        "The preview was discarded because a file may contain sensitive information.".into(),
                    );
                }
                Ok(data) => {
                    state.page = Some(Page {
                        data,
                        offset,
                        previous,
                    })
                }
                Err(error) => state.error = Some(error),
            }
        },
    );
}

fn turn_page(s: &mut App, forward: bool) {
    let Some(page) = &s.diagnostics.report.page else {
        return;
    };
    let file = page.data.file.clone();
    let mut previous = page.previous.clone();
    let offset = if forward {
        previous.push(page.offset);
        page.data.next_offset
    } else {
        previous.pop()
    };
    if let Some(offset) = offset {
        read_file(s, &file, offset, previous);
    }
}

fn page_view(state: &State, page: &Page) -> (El, El) {
    let data = &page.data;
    let mut body = section(&data.file).child(kit::muted(format!(
        "{} of {} bytes",
        page.offset.saturating_add(data.content.len()),
        data.total_bytes
    )));
    if let Some(error) = &state.error {
        body = body.child(problem(error));
    }
    body = body.child(detail(&data.content));
    if let Some(busy) = state.busy {
        return (body, kit::muted(busy));
    }
    let mut actions = row().gap(8.0).child(kit::button(
        "diagnostics/file/back",
        "Back to Report",
        |s| {
            s.diagnostics.report.page = None;
            s.diagnostics.report.error = None;
        },
    ));
    if !page.previous.is_empty() {
        actions = actions.child(kit::button("diagnostics/file/prev", "Previous", |s| {
            turn_page(s, false)
        }));
    }
    if data.next_offset.is_some() {
        actions = actions.child(kit::button("diagnostics/file/next", "Next", |s| {
            turn_page(s, true)
        }));
    }
    (body, actions)
}

fn size(bytes: usize) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1000..=999_999 => format!("{:.1} kB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

fn index(report: &BugReport, state: &State) -> El {
    let bytes = report
        .file_sizes
        .values()
        .copied()
        .fold(0usize, usize::saturating_add);
    let readable = state.busy.is_none() && engine_preview(report).is_some();
    let title = format!(
        "{} · {} uncompressed",
        isocast_protocol::counted(report.files.len(), "file"),
        size(bytes)
    );
    section(title).child(col().w_full().gap(1.0).fill(kit::line()).children(
        report.files.iter().enumerate().map(|(index, file)| {
            let mut line = row()
                .w_full()
                .min_h(28.0)
                .center_y()
                .gap(8.0)
                .px(8.0)
                .fill(kit::panel())
                .child(detail(file).grow(1.0).shrink());
            if let Some(bytes) = report.file_sizes.get(file) {
                line = line.child(kit::mono(size(*bytes)).color(kit::dim()));
                if readable && *bytes > 0 {
                    let name = file.clone();
                    line = line.child(
                        kit::quiet(format!("diagnostics/file/{index}"), "View", move |s| {
                            read_file(s, &name, 0, Vec::new());
                        })
                        .label(format!("View {file}")),
                    );
                }
            }
            line
        }),
    ))
}

pub(super) fn view(s: &App) -> (El, El) {
    let state = &s.diagnostics.report;
    if let Some(page) = &state.page {
        return page_view(state, page);
    }
    let mut body = col().gap(12.0);
    let archive = state.shown.as_ref().and_then(|r| r.archive.as_deref());
    if let Some(path) = archive {
        let title = match (state.withheld, engine::is_local()) {
            (true, true) => "ZIP saved on this computer — do not share",
            (true, false) => "ZIP saved on the remote engine — do not share",
            (false, true) => "ZIP saved on this computer",
            (false, false) => "ZIP saved on the remote engine",
        };
        body = body.child(
            section(title)
                .key("diagnostics/report/archive")
                .child(location("diagnostics/report/show".into(), path)),
        );
    } else {
        let scope = if !engine::is_local() {
            "The remote engine collects the report and saves the ZIP on its computer."
        } else if !s.connected() {
            "If the engine is offline, the preview includes only app information and launch records."
        } else {
            "The private ZIP includes logs, settings and recent recording details. Text sources may include personal content."
        };
        body = body
            .child(
                kit::muted(scope)
                    .wrap_anywhere()
                    .key("diagnostics/report/scope"),
            )
            .child(
                kit::muted(
                    "Paths and known device names are hidden. No media is included or uploaded.",
                )
                .wrap_anywhere()
                .key("diagnostics/report/privacy"),
            );
        let field = if state.busy.is_some() {
            kit::muted(&state.description).wrap_anywhere()
        } else {
            kit::field(
                "diagnostics/describe",
                &state.description,
                "What did you expect, and what happened instead?",
                |s, text| {
                    let state = &mut s.diagnostics.report;
                    if state.busy.is_none() && text != state.description {
                        state.description = text;
                        state.shown = None;
                        state.withheld = false;
                        state.error = None;
                    }
                },
            )
            .label("What happened")
        };
        body = body.child(
            section("What happened (optional)")
                .key("diagnostics/report/describe-box")
                .child(row().w_full().child(field)),
        );
    }
    if let Some(error) = &state.error {
        body = body.child(problem(error).key("diagnostics/report/problem"));
    }
    if let Some(report) = state.shown.as_ref().filter(|r| !r.issue_body.is_empty()) {
        if archive.is_none() {
            body = body.child(
                kit::muted("Save ZIP collects a fresh snapshot on the engine’s computer. It doesn’t submit a report.")
                    .wrap_anywhere()
                    .key("diagnostics/report/save-note"),
            );
        }
        let summary = report.issue_body.split_once("\n## Agent triage");
        let mut heading = row()
            .w_full()
            .center_y()
            .justify_between()
            .child(kit::title("ISSUE.md"));
        if summary.is_some() {
            heading = heading.child(
                kit::quiet(
                    "diagnostics/triage",
                    if state.triage {
                        "Hide Triage"
                    } else {
                        "Show Triage"
                    },
                    |s| {
                        s.diagnostics.report.triage = !s.diagnostics.report.triage;
                    },
                )
                .expanded(state.triage),
            );
        }
        let issue = match summary {
            Some((short, _)) if !state.triage => short.trim_end(),
            _ => &report.issue_body,
        };
        body = body
            .child(heading.key("diagnostics/report/issue-head"))
            .child(
                col()
                    .key("diagnostics/report/issue-body")
                    .w_full()
                    .padding(10.0)
                    .fill(kit::inset())
                    .child(detail(issue)),
            )
            .child(index(report, state).key("diagnostics/report/files"));
    }
    let actions = if let Some(busy) = state.busy {
        kit::muted(busy)
    } else if archive.is_some() {
        kit::button("diagnostics/report/new", "New Report", |s| {
            s.diagnostics.report = State::default()
        })
    } else if state.has_preview() {
        row()
            .gap(8.0)
            .child(kit::button(
                "diagnostics/report/update",
                "Update Preview",
                preview,
            ))
            .child(kit::primary("diagnostics/report/save", "Save ZIP", save))
    } else {
        kit::primary("diagnostics/report/preview", "Preview Report", preview)
    };
    (body, actions)
}
