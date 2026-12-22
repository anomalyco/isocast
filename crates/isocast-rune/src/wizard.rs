//! First launch, capture access and auto-configuration. The only changes to
//! the live setup are explicit Create, Open, Import and Apply actions.
mod access;
mod guide;
mod import;
mod optimize;

use isocast_protocol::Setup;
use isocast_protocol::api::{Applied, ApplyParams, EngineState, Method};
use isocast_protocol::change::Change;
use rune::{El, Tx, col, el, row, task};
use serde::de::DeserializeOwned;

use crate::{App, daemon, engine, kit};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Welcome,
    Permissions(access::From),
    Devices,
    Layout,
    Import,
    Goal,
    Summary,
}

type Completion = Box<dyn FnOnce(&mut App) + Send>;

#[derive(Default)]
pub struct State {
    page: Page,
    // Reopening the same sheet must not revive callbacks from its last run.
    run: u64,
    first_revision: u64,
    busy: Option<&'static str>,
    job: Option<task::Reply<anyhow::Result<Completion>>>,
    error: String,
    access: access::State,
    guide: guide::Choices,
    import: import::State,
    optimize: optimize::State,
    notes: Vec<String>,
}

fn reset(s: &mut App) {
    s.wizard = State {
        run: s.wizard.run.wrapping_add(1),
        first_revision: s.session.revision,
        ..Default::default()
    };
}

pub fn open(s: &mut App) {
    reset(s);
    if s.session.setup.is_some() {
        optimize::open(s);
    } else {
        go(s, Page::Welcome);
        #[cfg(target_os = "linux")]
        if access::can_download_codec() {
            access::linux_checks(s);
        }
    }
}

fn go(s: &mut App, page: Page) {
    s.wizard.page = page;
    s.wizard.error.clear();
    s.open_dialog("wizard", "");
}

fn current(s: &App, run: u64) -> bool {
    s.dialog == "wizard" && s.wizard.run == run
}

fn begin(s: &mut App, label: &'static str) -> bool {
    if s.wizard.busy.is_some() || s.dialog != "wizard" {
        return false;
    }
    if !s.connected() {
        s.wizard.error = "Waiting for the engine to reconnect.".into();
        return false;
    }
    s.wizard.busy = Some(label);
    s.wizard.error.clear();
    true
}

fn call<T: DeserializeOwned + 'static>(
    s: &mut App,
    label: &'static str,
    method: Method,
    done: impl FnOnce(&mut App, T) + 'static,
) {
    if !begin(s, label) {
        return;
    }
    let run = s.wizard.run;
    s.call(method, move |s, reply| {
        if !current(s, run) {
            return;
        }
        s.wizard.busy = None;
        match reply {
            Ok(value) => match serde_json::from_value(value) {
                Ok(result) => done(s, result),
                Err(e) => s.wizard.error = format!("Couldn’t read the engine’s reply: {e}"),
            },
            Err(e) => s.wizard.error = e.message,
        }
    });
}

// Native prompts, upload tests and benchmarks can wait minutes. Keep them
// off the serial control connection so Stop and status still work.
fn background<T: Send + 'static>(
    s: &mut App,
    label: &'static str,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    done: impl FnOnce(&mut App, T) + Send + 'static,
) {
    if !begin(s, label) {
        return;
    }
    let job = task::spawn_reply("Isocast setup", s.waker.clone(), move || {
        let result = work()?;
        Ok(Box::new(move |s: &mut App| done(s, result)) as Completion)
    });
    match job {
        Ok(job) => s.wizard.job = Some(job),
        Err(e) => {
            s.wizard.busy = None;
            s.wizard.error = e.to_string();
        }
    }
}

fn separate_call<T: DeserializeOwned + Send + 'static>(
    s: &mut App,
    label: &'static str,
    method: Method,
    done: impl FnOnce(&mut App, T) + Send + 'static,
) {
    background(s, label, move || daemon::connect()?.call(method), done);
}

/// Called from the window poll alongside the client. A closed sheet drops
/// its reply; a late file read cannot apply a setup after cancellation.
pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    if s.dialog != "wizard" {
        s.wizard.job = None;
        return false;
    }
    let mut changed = false;
    if let Some(result) = s.wizard.job.as_mut().and_then(task::Reply::take) {
        s.wizard.job = None;
        s.wizard.busy = None;
        match result {
            Ok(Ok(done)) => done(s),
            Ok(Err(e)) => s.wizard.error = format!("{e:#}"),
            Err(e) => s.wizard.error = e.to_string(),
        }
        changed = true;
    }
    if s.dialog == "wizard" && matches!(s.wizard.page, Page::Permissions(_)) {
        access::poll(s, now, tx);
    }
    if s.dialog == "wizard" && s.wizard.page == Page::Goal {
        changed |= optimize::prime(s);
    }
    changed
}

fn in_use(s: &App) -> bool {
    let session = &s.session;
    session.record_busy()
        || session.busy_stream
        || session.busy_canvas_stream
        || session
            .status
            .as_ref()
            .is_some_and(|v| v.state != EngineState::Idle)
        || session
            .stream
            .iter()
            .chain(&session.streams)
            .chain(&session.vertical_streams)
            .chain(session.canvases.iter().flat_map(|c| &c.streams))
            .any(|stream| stream.is_active())
}

fn first_run(s: &mut App) -> bool {
    if s.session.setup.is_some()
        || s.session.revision != s.wizard.first_revision
        || s.session.editing()
        || !s.session.loaded
    {
        s.wizard.error = "The live setup changed. Close the wizard and reopen it.".into();
        return false;
    }
    true
}

/// `init_setup(apply: true)` takes whatever revision is current when it
/// finishes enumerating devices. Use Apply with the original revision
/// instead, just as when opening a file or starting with an empty scene.
fn install(s: &mut App, setup: Setup, done: impl FnOnce(&mut App) + 'static) {
    if !first_run(s) {
        return;
    }
    let params = ApplyParams {
        message: None,
        by: Some("app".into()),
        revision: s.wizard.first_revision,
        change: Change::Setup(Box::new(setup)),
        live: false,
    };
    call(
        s,
        "Opening setup…",
        Method::Apply(Box::new(params)),
        move |s, applied: Applied| {
            s.history.made(applied.version.as_deref(), applied.revision);
            s.wizard.notes.extend(applied.notes);
            s.reload();
            s.refresh_status();
            done(s);
            if s.dialog.is_empty() && !s.wizard.notes.is_empty() {
                s.toast(s.wizard.notes.join("\n"));
            }
        },
    );
}

fn welcome() -> (El, El) {
    let start = if engine::is_local() {
        format!("Start with this {}", engine::words().machine)
    } else {
        "Choose devices".into()
    };
    let option = |button: El, detail: &str| {
        row()
            .center_y()
            .gap(16.0)
            .py(6.0)
            .child(button.w(182.0).h(32.0).description(detail))
            .child(note(detail).grow(1.0))
    };
    let mut body = col().gap(6.0)
        .child(heading("Set up your first scene").pb(8.0))
        .child(option(kit::primary("wizard/start", start, guide::start),
            "Pick a screen, camera and microphone. Record the program and individual sources together."))
        .child(option(kit::button("wizard/blank", "Start blank", guide::blank),
            "Create one empty scene and add your own sources."))
        .child(option(kit::button("wizard/obs", "Import from OBS…", import::open),
            "Bring over scene collections and their profile settings."));
    if engine::is_local() {
        body = body.child(option(
            import::file_button(false),
            "Open an Isocast setup file (.toml or .json).",
        ));
    } else {
        body = body.child(note(
            "Choose devices and collections on the recording computer.",
        ));
    }
    let footer = row()
        .w_full()
        .center_y()
        .child(kit::quiet("wizard/access", "Permissions…", |s| {
            access::open(s, access::From::Welcome)
        }))
        .child(el().grow(1.0))
        .child(kit::button("wizard/later", "Not now", App::close_dialog));
    (body, footer)
}

pub fn dialog(s: &App) -> Option<El> {
    // Also reachable directly from Settings and source permission warnings.
    if s.dialog == "wizard:permissions" {
        return Some(
            col()
                .key("wizard/review-access")
                .on_mount(|s: &mut App, _| {
                    reset(s);
                    access::open(s, access::From::Standalone);
                }),
        );
    }
    if s.dialog != "wizard" {
        return None;
    }

    let w = &s.wizard;
    let (title, width, height, (content, footer)) = match w.page {
        Page::Welcome => ("Welcome to Isocast", 620., 274., welcome()),
        Page::Permissions(from) => ("Permissions", 684., 390., access::view(s, from)),
        Page::Devices => ("Set up Isocast", 752., 390., guide::devices(s)),
        Page::Layout => ("Set up Isocast", 752., 390., guide::layout(s)),
        Page::Import => ("Import from OBS", 664., 384., import::view(s)),
        Page::Goal => ("Auto-Configuration Wizard", 664., 396., optimize::goal(s)),
        Page::Summary => (
            "Auto-Configuration Wizard",
            664.,
            396.,
            optimize::summary(s),
        ),
    };
    let mut body = col().w_full().gap(12.0);
    #[cfg(target_os = "linux")]
    let height = if w.access.offer_codec
        && matches!(w.page, Page::Welcome | Page::Permissions(_) | Page::Devices)
    {
        body = body.child(available(access::codec_offer(), w.busy.is_none()));
        height + 60.
    } else {
        height
    };
    if w.page == Page::Welcome
        && let Some(error) = s
            .session
            .status
            .as_ref()
            .and_then(|st| st.setup_file.as_ref())
            .and_then(|f| f.load_error.as_ref())
    {
        body = body.child(note(format!("Isocast couldn’t load the saved setup: {}. Starting a new setup moves the old file aside.", error.message)));
    }
    if !w.error.is_empty() {
        body = body.child(
            kit::label(w.error.clone())
                .color(kit::danger_color())
                .wrap_anywhere()
                .selectable(true),
        );
    }
    if !s.connected() {
        body = body.child(note("Waiting for the engine to reconnect…"));
    }
    let footer = if let Some(label) = w.busy {
        body = body.child(content.inert());
        row().w_full().center_y().child(kit::muted(label))
    } else {
        body = body.child(content);
        footer
    };
    let body = col()
        .key(format!("wizard/body/{:?}/{}", w.page, !w.error.is_empty()))
        .w_full()
        .h((s.height - 164.).clamp(112., height))
        .min_h(0.)
        .scroll(Default::default())
        .child(body.pr(4.0));
    Some(kit::sheet(
        title,
        (s.width - 36.).clamp(360., width),
        body,
        footer,
    ))
}

fn heading(value: impl Into<String>) -> El {
    kit::title(value)
        .font(
            rune::TextStyle::new(20., 500.)
                .family(rune::Family::Named("Hubot Sans"))
                .tracking(-0.35),
        )
        .wrap()
}

fn note(value: impl Into<String>) -> El {
    kit::muted(value).wrap_anywhere()
}

fn actions(left: El, right: El) -> El {
    row()
        .w_full()
        .center_y()
        .gap(8.)
        .child(left)
        .child(el().grow(1.))
        .child(right)
}

fn available(button: El, enabled: bool) -> El {
    if enabled {
        button
    } else {
        button.disabled(true).opacity(0.45).inert()
    }
}

fn radio(key: String, label: &str, selected: bool, action: impl Fn(&mut App) + 'static) -> El {
    row()
        .key(key)
        .role("radio")
        .label(label)
        .checked(selected)
        .focusable(true)
        .press_on_return()
        .tab_always(true)
        .cursor(rune::Cursor::Pointer)
        .focus_ring(1., 1., kit::accent())
        .center_y()
        .fill(if selected {
            kit::selected()
        } else {
            kit::inset()
        })
        .hover_fill(if selected {
            kit::selected()
        } else {
            kit::hover()
        })
        .on_press(action)
}

fn choice(
    key: String,
    name: &str,
    detail: &str,
    selected: bool,
    action: impl Fn(&mut App) + 'static,
) -> El {
    let mut text = col()
        .grow(1.)
        .min_w(0.)
        .gap(2.)
        .child(kit::label(name).truncate().help_when_truncated(name));
    if !detail.is_empty() {
        text = text.child(kit::muted(detail).truncate().help_when_truncated(detail));
    }
    let dot = el().size(12., 12.).radius(6.).border(
        if selected { 4. } else { 1. },
        if selected { kit::accent() } else { kit::dim() },
    );
    radio(key, name, selected, action)
        .description(detail)
        .gap(10.)
        .min_h(36.)
        .px(10.)
        .py(6.)
        .child(dot)
        .child(text)
}

fn segments<T: Copy + Eq + 'static>(
    key: &'static str,
    label: &'static str,
    selected: T,
    entries: &[(T, &'static str)],
    change: fn(&mut App, T),
) -> El {
    row()
        .gap(2.)
        .role("radiogroup")
        .label(label)
        .children(entries.iter().enumerate().map(|(i, &(value, text))| {
            let active = value == selected;
            radio(format!("wizard/{key}/{i}"), text, active, move |s| {
                change(s, value)
            })
            .px(11.)
            .h(28.)
            .radius(4.)
            .child(kit::label(text).color(if active {
                kit::accent()
            } else {
                kit::ink()
            }))
        }))
}
