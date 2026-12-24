use isocast_protocol::SourceKind;
use isocast_protocol::api::{Capacity, ScreenPickParams, ScreenPicked};
use isocast_protocol::change::Difference;
use isocast_protocol::hello::EngineOs;
use isocast_protocol::optimize::{
    Goal, OptimizeParams, Optimized, SpeedTest, SpeedTestParams, mbps,
};
use isocast_protocol::stream::StreamService;
use serde_json::Value;

use super::{
    App, Applied, ApplyParams, Change, El, Method, Page, access, actions, available, call, choice,
    col, el, engine, go, heading, in_use, kit, note, row, segments, separate_call,
};

pub(super) struct State {
    ready: bool,
    goal: Goal,
    service: StreamService,
    server: String,
    speed: Option<SpeedTest>,
    revision: u64,
    result: Option<Box<Optimized>>,
    details: bool,
    picked: Option<ScreenPicked>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            ready: false,
            goal: Goal::Recording,
            service: StreamService::Twitch,
            server: String::new(),
            speed: None,
            revision: 0,
            result: None,
            details: false,
            picked: None,
        }
    }
}

pub(super) fn open(s: &mut App) {
    go(s, Page::Goal);
    prime(s);
}

// A first setup can still be on its way back through App::reload. Read
// stream defaults once, so later status updates don't reset the form.
pub(super) fn prime(s: &mut App) -> bool {
    let opt = &mut s.wizard.optimize;
    if opt.ready {
        return false;
    }
    let Some(setup) = &s.session.setup else {
        return false;
    };
    if let Some(stream) = &setup.stream {
        opt.goal = Goal::Both;
        opt.service = stream.service;
        opt.server = stream.server.clone().unwrap_or_default();
    }
    opt.ready = true;
    true
}

const SERVICES: &[(StreamService, &str)] = &[
    (StreamService::Twitch, "Twitch"),
    (StreamService::Youtube, "YouTube"),
    (StreamService::Facebook, "Facebook"),
    (StreamService::Kick, "Kick"),
    (StreamService::Custom, "Custom"),
];

fn service_name(service: StreamService) -> &'static str {
    SERVICES
        .iter()
        .find(|(id, _)| *id == service)
        .map_or("Custom", |(_, label)| *label)
}

fn service_changed(s: &mut App, service: StreamService) {
    let opt = &mut s.wizard.optimize;
    if opt.service != service {
        opt.service = service;
        opt.speed = None;
        opt.server = s
            .session
            .setup
            .as_ref()
            .and_then(|setup| setup.stream.as_ref())
            .filter(|stream| stream.service == service)
            .and_then(|stream| stream.server.clone())
            .unwrap_or_default();
        s.wizard.error.clear();
    }
}

fn server(opt: &State) -> Option<String> {
    let url = opt.server.trim();
    (!url.is_empty()).then(|| url.to_owned())
}

fn ready(s: &App) -> bool {
    let opt = &s.wizard.optimize;
    if !s.connected() || s.session.setup.is_none() || s.session.editing() || in_use(s) || !opt.ready
    {
        return false;
    }
    if !opt.goal.streams() {
        return true;
    }
    if !engine::is_local() {
        return s
            .session
            .setup
            .as_ref()
            .and_then(|setup| setup.stream.as_ref())
            .is_some_and(|stream| stream.service == opt.service && stream.server == server(opt));
    }
    opt.service.default_server().is_some() || !opt.server.trim().is_empty()
}

fn test_upload(s: &mut App) {
    if !ready(s) {
        return;
    }
    if s.wizard.optimize.service == StreamService::Custom {
        s.confirm("Test this server?", "Isocast will send a few seconds of filler video. Viewers may see it if your server relays to a live service.", test);
    } else {
        test(s);
    }
}

fn test(s: &mut App) {
    if !ready(s) {
        return;
    }
    let opt = &s.wizard.optimize;
    let params = SpeedTestParams {
        service: Some(opt.service),
        server: server(opt),
        seconds: None,
        // `test_upload` confirms with the user before calling `test` for Custom.
        allow_live: opt.service == StreamService::Custom,
        ..Default::default()
    };
    s.wizard.optimize.speed = None;
    let revision = s.session.revision;
    separate_call(
        s,
        "Testing upload speed…",
        Method::SpeedTest(Box::new(params)),
        move |s, speed: SpeedTest| {
            if s.session.revision == revision {
                s.wizard.optimize.speed = Some(speed);
            } else {
                s.wizard.error = "The stream settings changed. Test again.".into();
            }
        },
    );
}

fn benchmark(s: &mut App) {
    if !ready(s) {
        return;
    }
    let opt = &s.wizard.optimize;
    let streams = opt.goal.streams();
    let params = OptimizeParams {
        goal: opt.goal,
        service: streams.then_some(opt.service),
        server: if streams { server(opt) } else { None },
        upload_kbps: opt
            .speed
            .as_ref()
            .filter(|_| streams)
            .and_then(|speed| speed.upload_kbps),
        folder: None,
        apply: false,
    };
    let revision = s.session.revision;
    separate_call(
        s,
        "Testing encoders and recording speed…",
        Method::Optimize(Box::new(params)),
        move |s, result: Optimized| {
            if s.session.revision != revision || s.session.editing() {
                s.wizard.error = "The setup changed during the test. Run it again.".into();
                return;
            }
            let opt = &mut s.wizard.optimize;
            if let Some(speed) = &result.speed {
                opt.speed = Some(speed.clone());
            }
            opt.revision = revision;
            opt.result = Some(Box::new(result));
            go(s, Page::Summary);
        },
    );
}

fn apply(s: &mut App) {
    let opt = &s.wizard.optimize;
    let Some(result) = &opt.result else { return };
    if !ready(s) || opt.revision != s.session.revision || result.differences.is_empty() {
        return;
    }
    // Keep the revision used by the benchmark. Never rebase a complete
    // recommended setup onto a newer edit, even during a pending reload.
    let revision = opt.revision;
    let params = ApplyParams {
        message: None,
        by: Some("app".into()),
        revision,
        change: Change::Setup(Box::new(result.setup.clone())),
        live: false,
    };
    call(
        s,
        "Applying settings…",
        Method::Apply(Box::new(params)),
        move |s, applied: Applied| {
            s.history.made(applied.version.as_deref(), applied.revision);
            // `wizard::call` skips this closure on error or when the wizard is
            // closed; also skip no-op or gapped applies so `remember(None)`
            // never leaves a dangling step to capture a later external edit.
            if revision.checked_add(1) == Some(applied.revision)
                && !applied.changes.is_empty()
                && s.session.revision == revision
                && !s.session.editing()
                && !s.session.confirmed_gap
            {
                s.session.remember(None);
            }
            s.reload();
            s.refresh_status();
            s.close_dialog();
            s.toast("Applied the recommended settings.");
        },
    );
}

fn speed_line(speed: &SpeedTest) -> El {
    let measured = match speed.upload_kbps {
        Some(kbps) => format!(
            "{}{} up",
            if speed.capped { "At least " } else { "" },
            mbps(kbps)
        ),
        None => "Not measured".into(),
    };
    col()
        .gap(3.)
        .child(
            kit::label(format!(
                "{measured} · Stream at {}",
                mbps(speed.recommended_kbps)
            ))
            .wrap(),
        )
        .children(speed.reason.iter().map(note))
}

fn stream_options(s: &App) -> El {
    let opt = &s.wizard.optimize;
    let mut body = col().gap(8.).child(kit::title("Streaming service"));
    if engine::is_local() {
        for services in SERVICES.chunks(if s.width < 542. { 3 } else { 5 }) {
            body = body.child(segments(
                services[0].0.id(),
                "Service",
                opt.service,
                services,
                service_changed,
            ));
        }
        if opt.service.default_server().is_none() {
            body = body.child(
                kit::field(
                    "wizard/server",
                    &opt.server,
                    "rtmps://host/app",
                    |s, value| {
                        s.wizard.optimize.server = value;
                        s.wizard.optimize.speed = None;
                    },
                )
                .label("Stream server URL"),
            );
        }
    } else if s
        .session
        .setup
        .as_ref()
        .is_some_and(|setup| setup.stream.is_some())
    {
        body = body.child(kit::label(format!(
            "{} · Configured on the recording computer",
            service_name(opt.service)
        )));
    } else {
        return body.child(note(
            "Set up a streaming service on the recording computer first.",
        ));
    }
    let mut line = row().gap(12.).center_y().child(available(
        kit::button("wizard/test", "Test Upload", test_upload),
        ready(s),
    ));
    if let Some(speed) = &opt.speed {
        line = line.child(speed_line(speed).grow(1.).min_w(0.));
    } else {
        line = line.child(
            note(match opt.service {
                StreamService::Custom => "Only Test Upload sends video to a custom server.",
                StreamService::Twitch => {
                    "Optimization can test the upload in Twitch’s bandwidth test mode."
                }
                _ => "This service has no test mode. Isocast will use a conservative bitrate.",
            })
            .grow(1.)
            .min_w(0.),
        );
    }
    body.child(line)
}

fn screen_picker(s: &App) -> Option<El> {
    if engine::os() != EngineOs::Linux || !engine::is_local() {
        return None;
    }
    let setup = s.session.setup.as_ref()?;
    let screen = setup
        .sources
        .iter()
        .find(|src| matches!(src.kind, SourceKind::Display(_) | SourceKind::Window(_)))?;
    let source = screen.id.clone();
    let mut line = row().gap(12.).center_y();
    if let Some(picked) = &s.wizard.optimize.picked {
        let text = if picked.width > 0 && picked.height > 0 {
            format!("Sharing {}×{}", picked.width, picked.height)
        } else {
            "Screen selected".into()
        };
        line = line.child(kit::label(text).grow(1.));
    } else {
        line = line.child(note("Choose what to share before testing screen capture.").grow(1.));
    }
    Some(line.child(available(
        kit::button("wizard/pick-screen", "Choose Screen…", move |s| {
            let pick = ScreenPickParams {
                source: source.clone(),
            };
            separate_call(
                s,
                "Waiting for a screen…",
                Method::ScreenPick(pick),
                |s, picked: ScreenPicked| {
                    s.wizard.optimize.picked = Some(picked);
                    s.refresh_status();
                },
            );
        }),
        !in_use(s),
    )))
}

pub(super) fn goal(s: &App) -> (El, El) {
    let opt = &s.wizard.optimize;
    let mut body = col()
        .gap(10.)
        .child(heading("What do you want to do?"))
        .children(screen_picker(s));
    let goals = [
        (
            Goal::Recording,
            "Record",
            "Prioritize quality and separate source files.",
        ),
        (
            Goal::Streaming,
            "Stream",
            "Use your upload speed to choose a bitrate and resolution.",
        ),
        (
            Goal::Both,
            "Record and stream",
            "Keep separate source files while streaming.",
        ),
    ];
    body = body.child(col().gap(2.).role("radiogroup").label("Goal").children(
        goals.into_iter().map(|(goal, name, detail)| {
            choice(
                format!("wizard/goal/{}", goal.id()),
                name,
                detail,
                opt.goal == goal,
                move |s| {
                    s.wizard.optimize.goal = goal;
                    s.wizard.error.clear();
                },
            )
        }),
    ));
    if opt.goal.streams() {
        body = body.child(stream_options(s));
    }
    if in_use(s) {
        body = body.child(note(
            "Stop recording and streaming before running the test.",
        ));
    } else if !opt.ready {
        body = body.child(note("Loading your setup…"));
    }
    if !s.wizard.notes.is_empty() {
        let label = if opt.details {
            "Hide setup notes"
        } else {
            "Show setup notes"
        };
        body = body.child(kit::quiet("wizard/notes", label, |s| {
            s.wizard.optimize.details ^= true
        }));
        if opt.details {
            body = body.children(s.wizard.notes.iter().map(note));
        }
    }
    let footer = row()
        .w_full()
        .gap(8.)
        .center_y()
        .child(kit::quiet("wizard/goal-access", "Permissions…", |s| {
            access::open(s, access::From::Goal)
        }))
        .child(el().grow(1.))
        .child(kit::button("wizard/skip", "Skip", App::close_dialog))
        .child(available(
            kit::primary("wizard/optimize", "Optimize", benchmark),
            ready(s),
        ));
    (body, footer)
}

fn change_value(path: &str, value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "—".into(),
        Some(Value::Bool(on)) => if *on { "On" } else { "Off" }.into(),
        Some(Value::Number(n)) if path.ends_with("video_bitrate_kbps") => {
            mbps(n.as_u64().unwrap_or_default() as u32)
        }
        Some(Value::Number(n)) if path == "canvas.fps" => format!("{n} fps"),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(_)) if path.ends_with(".server") => "Configured".into(),
        Some(Value::String(text)) => match text.as_str() {
            "hevc" => "HEVC".into(),
            "h264" => "H.264".into(),
            "youtube" => "YouTube".into(),
            other => other.replace('_', " "),
        },
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        Some(Value::Object(item)) => {
            let service = item
                .get("service")
                .and_then(Value::as_str)
                .and_then(|id| StreamService::from_id(id).ok());
            let mut label = service.map_or("Configured", service_name).to_string();
            if let Some(kbps) = item.get("video_bitrate_kbps").and_then(Value::as_u64) {
                label.push_str(&format!(" · {}", mbps(kbps as u32)));
            }
            label
        }
    }
}

fn change(d: &Difference) -> El {
    let name = match d.path.as_str() {
        "canvas.fps" => "Frame rate",
        "recording.program.enabled" => "Program file",
        "recording.program.encoder.codec" => "Program codec",
        "recording.program.encoder.quality" => "Program quality",
        "recording.program.encoder.bit_depth" => "Program bit depth",
        "recording.program.width" => "Program width",
        "recording.program.height" => "Program height",
        "recording.iso.enabled" => "ISO files",
        "recording.iso.sources" => "ISO sources",
        "recording.iso.encoder.codec" => "ISO codec",
        "recording.iso.encoder.quality" => "ISO quality",
        "recording.iso.encoder.bit_depth" => "ISO bit depth",
        "stream" => "Stream",
        "stream.service" => "Service",
        "stream.server" => "Server",
        "stream.video_bitrate_kbps" => "Stream bitrate",
        "stream.width" => "Stream width",
        "stream.height" => "Stream height",
        path => path,
    };
    let before = change_value(&d.path, d.from.as_ref());
    let after = change_value(&d.path, d.to.as_ref());
    row()
        .center_y()
        .gap(8.)
        .px(10.)
        .py(6.)
        .fill(kit::inset())
        .child(kit::label(name).w(156.).wrap_anywhere())
        .child(note(before).grow(1.).min_w(0.))
        .child(kit::muted("→"))
        .child(
            kit::label(after)
                .grow(1.)
                .min_w(0.)
                .wrap_anywhere()
                .color(kit::accent()),
        )
}

pub(super) fn summary(s: &App) -> (El, El) {
    let back = kit::button("wizard/review-back", "Back", |s| go(s, Page::Goal));
    let opt = &s.wizard.optimize;
    let Some(result) = &opt.result else {
        return (note("No test result."), back);
    };
    let tuning = &result.tuning;
    let mut verdict = match tuning.capacity {
        Some(Capacity::Fits) => "The encoders have room to spare.",
        Some(Capacity::NoMargin) => "The encoders keep up with little room to spare.",
        Some(Capacity::CannotKeepUp) => "The original settings were too demanding.",
        None => "No capacity estimate.",
    }
    .to_string();
    if tuning.realtime_factor > 0. {
        verdict.push_str(&format!(" {:.1}× real time.", tuning.realtime_factor));
    }
    let mut body = col()
        .gap(10.)
        .child(heading(&result.summary))
        .child(note(verdict));
    if let Some(recommendation) = &tuning.recommendation {
        body = body.child(note(recommendation));
    }
    if result.goal.streams()
        && let Some(speed) = &opt.speed
    {
        body = body.child(speed_line(speed));
    }
    let stale = s.session.revision != opt.revision || s.session.editing();
    let ok = if stale {
        body = body.child(note("The setup has changed. Go back and optimize again."));
        kit::button("wizard/discard", "Close", App::close_dialog)
    } else if result.differences.is_empty() {
        body = body.child(note("Your settings already match the recommendation."));
        kit::primary("wizard/done", "Done", App::close_dialog)
    } else {
        if in_use(s) {
            body = body.child(note(
                "Stop recording and streaming to apply these settings.",
            ));
        }
        body = body.child(
            col()
                .gap(1.)
                .children(result.differences.iter().map(change)),
        );
        available(
            kit::primary("wizard/apply", "Apply Settings", apply),
            ready(s),
        )
    };
    body = body.children(
        result
            .notes
            .iter()
            .filter(|n| Some(*n) != opt.speed.as_ref().and_then(|t| t.reason.as_ref()))
            .map(note),
    );
    (body, actions(back, ok))
}
