//! Foreground recording through the same API as `start`, but with a private
//! daemon. Neither the running app's setup nor its active outputs are touched.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use isocast_client::{DaemonError, IsolatedDaemon};
use isocast_protocol::api::{
    Applied, ApplyParams, EngineInfo, EngineState, Event, EventKind, Live, Method, Report,
    RpcError, ScreenPickParams, ScreenPicked, StartParams, Started, Status, WatchParams,
};
use isocast_protocol::change::Change;
use isocast_protocol::hello::EngineOs;
use isocast_protocol::{Setup, SourceKind};

pub(super) fn run(
    setup: Setup,
    folder: PathBuf,
    seconds: Option<f64>,
    json: bool,
) -> Result<(Report, Option<anyhow::Error>)> {
    let signals = Arc::new(AtomicUsize::new(0));
    let flag = signals.clone();
    ctrlc::set_handler(move || {
        flag.fetch_add(1, Ordering::SeqCst);
    })
    .context("could not install the Ctrl-C handler")?;
    let owner = IsolatedDaemon::launch()?;
    let result = record(&owner, setup, folder, seconds, json, &signals);
    // All early errors close the lifetime pipe too. Never kill a child still
    // finalizing files; close reports a slow shutdown and preserves its logs.
    let closed = if result.is_ok() {
        owner.close()
    } else {
        owner.close_preserving()
    };
    match (result, closed) {
        // Never throw away a completed take's report because teardown failed.
        // The caller prints it, then reports the independent cleanup failure.
        (Ok(report), closed) => Ok((report, closed.err())),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close)) => {
            Err(error.context(format!("isolated daemon shutdown: {close:#}")))
        }
    }
}

/// On Linux, ask for each screen and window the setup records, one dialog at
/// a time: this private daemon has no saved choices. The live engine runs
/// first, so each source opens on its choice as soon as it is made.
fn pick_screens(
    owner: &IsolatedDaemon,
    control: &mut isocast_client::Client,
    setup: &Setup,
    signals: &AtomicUsize,
) -> Result<()> {
    if EngineOs::current() != EngineOs::Linux {
        return Ok(());
    }
    // Display sources giving the same display share one choice.
    let mut displays = HashSet::new();
    let screens: Vec<(&str, &str)> = setup
        .sources
        .iter()
        .filter_map(|source| match &source.kind {
            SourceKind::Display(display) if displays.insert(&display.display) => {
                Some((source.id.as_str(), "screen"))
            }
            SourceKind::Window(_) => Some((source.id.as_str(), "window")),
            _ => None,
        })
        .collect();
    if screens.is_empty() {
        return Ok(());
    }
    let live: Live = control.call(Method::Get(None))?;
    let _: Applied = control.call(Method::Apply(Box::new(ApplyParams {
        message: None,
        by: Some("cli".into()),
        revision: live.revision,
        change: Change::Setup(Box::new(setup.clone())),
        live: false,
    })))?;
    let _: Option<EngineInfo> = control.call(Method::Engine { running: true })?;
    for (source, what) in screens {
        isocast_diagnostics::diagnostic!(
            "Choose the {what} for source {source:?} in the desktop's sharing dialog"
        );
        // The dialog may wait minutes: pick on a thread of its own, so
        // Ctrl-C still stops (closing this daemon closes the dialog).
        let mut client = owner.connect()?;
        let source = source.to_string();
        let (picked_tx, picked_rx) = mpsc::channel();
        thread::Builder::new()
            .name("record pick".into())
            .spawn(move || {
                let picked: Result<ScreenPicked> =
                    client.call(Method::ScreenPick(ScreenPickParams { source }));
                let _ = picked_tx.send(picked);
            })?;
        loop {
            if signals.load(Ordering::SeqCst) > 0 {
                bail!("recording stopped before it started");
            }
            match picked_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(picked) => {
                    picked?;
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("the screen pick stopped"),
            }
        }
    }
    Ok(())
}

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const WAIT_SLICE: Duration = Duration::from_millis(50);

fn is_wrong_state(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<DaemonError>()
        .is_some_and(|error| error.code() == RpcError::WRONG_STATE)
}

fn status_on_fresh(owner: &IsolatedDaemon) -> Result<(isocast_client::Client, Status)> {
    let mut fresh = owner.connect()?;
    let status = fresh.call(Method::Status)?;
    Ok((fresh, status))
}

fn handle_event(
    item: Result<Event>,
    seconds: Option<f64>,
    json: bool,
    events_open: &mut bool,
    polling: &mut bool,
    remember_once: &mut impl FnMut(),
) -> Result<Option<Report>> {
    match item {
        Ok(Event::Started { files, .. }) => {
            remember_once();
            if !json {
                match seconds {
                    Some(seconds) => {
                        isocast_diagnostics::diagnostic!("Recording for {seconds} s:");
                    }
                    None => {
                        isocast_diagnostics::diagnostic!("Recording, press Ctrl-C to stop:");
                    }
                }
                for path in files {
                    isocast_diagnostics::diagnostic!("  {}", path.display());
                }
            }
            Ok(None)
        }
        Ok(Event::Warning { message }) => {
            if !json {
                isocast_diagnostics::diagnostic!("warn"; "warning: {message}");
            }
            Ok(None)
        }
        Ok(Event::Stopped { report, error, .. }) => {
            if let Some(error) = error {
                bail!("{error}");
            }
            let report = report
                .map(|report| *report)
                .context("recording stopped without a report")?;
            remember_once();
            Ok(Some(report))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            isocast_diagnostics::diagnostic!(
                "warn";
                "recording events lost ({error:#}); following status instead"
            );
            *events_open = false;
            *polling = true;
            Ok(None)
        }
    }
}

fn record(
    owner: &IsolatedDaemon,
    setup: Setup,
    folder: PathBuf,
    seconds: Option<f64>,
    json: bool,
    signals: &AtomicUsize,
) -> Result<Report> {
    let mut control = owner.connect()?;
    // Subscribe before Start: even a very short take must deliver its report.
    let (_, events) = owner.connect()?.watch_some(Some(WatchParams {
        kinds: Some(vec![
            EventKind::Started,
            EventKind::Warning,
            EventKind::Stopped,
        ]),
        except: Vec::new(),
    }))?;
    let (events_tx, events_rx) = mpsc::sync_channel(16);
    thread::Builder::new()
        .name("record events".into())
        .spawn(move || {
            for event in events {
                let finished = matches!(&event, Ok(Event::Stopped { .. }) | Err(_));
                if events_tx.send(event).is_err() || finished {
                    return;
                }
            }
            let _ = events_tx.send(Err(anyhow::anyhow!(
                "isolated daemon closed the recording event stream"
            )));
        })?;
    if signals.load(Ordering::SeqCst) > 0 {
        bail!("recording stopped before it started");
    }
    pick_screens(owner, &mut control, &setup, signals)?;
    // Keep the parent's recordings registry, not just the isolated daemon's
    // temporary one, but only once Start actually creates a recording.
    let remembered_root = if isocast_protocol::project::read(&folder).is_some() {
        folder.parent().unwrap_or(&folder).to_path_buf()
    } else {
        folder.clone()
    };
    let mut remembered = false;
    let mut remember_once = || {
        if remembered {
            return;
        }
        remembered = true;
        if let Err(err) = isocast_protocol::project::remember_root(&remembered_root) {
            isocast_diagnostics::diagnostic!("warn";
                "warning: could not add {} to the recordings folders isocastd lists ({err}); \
                 its projects show in list_projects while it is the setup's recording.folder",
                remembered_root.display()
            );
        }
    };
    let mut start = owner.connect()?;
    let (started_tx, started_rx) = mpsc::channel();
    // Start may wait on device initialization. Keep Ctrl-C responsive while
    // that request runs; it uses another connection to stop only this daemon.
    thread::Builder::new()
        .name("record start".into())
        .spawn(move || {
            let result: Result<Started> = start.call(Method::Start(Box::new(StartParams {
                setup: Some(setup),
                folder: Some(folder),
                seconds,
            })));
            let _ = started_tx.send(result);
        })?;
    let mut starting = true;
    let mut polling = false;
    let mut stopping = false;
    let mut events_open = true;
    let mut last_poll: Option<Instant> = None;
    let mut stop_rx: Option<mpsc::Receiver<Result<Report>>> = None;
    loop {
        if signals.load(Ordering::SeqCst) >= 2 {
            bail!("interrupted again while stopping; closing the isolated daemon");
        }
        if starting {
            match started_rx.try_recv() {
                Ok(Ok(_)) => {
                    starting = false;
                    remember_once();
                }
                Ok(Err(error)) => {
                    starting = false;
                    let status: Status = match control.call(Method::Status) {
                        Ok(status) => status,
                        Err(status_err) => {
                            return Err(error.context(format!(
                                "could not read recording status after start failed: {status_err:#}"
                            )));
                        }
                    };
                    last_poll = Some(Instant::now());
                    if status.state == EngineState::Idle {
                        if let Some(report) = status.last.filter(|_| status.last_error.is_none()) {
                            remember_once();
                            return Ok(report);
                        }
                        return Err(error);
                    }
                    // Start also has a bounded API wait. Its timeout is
                    // not a failed recording if the private session lives.
                    isocast_diagnostics::diagnostic!("warn"; "recording is still starting ({error:#}); following status");
                    polling = true;
                }
                Err(TryRecvError::Disconnected) => {
                    bail!("recording start worker exited without a result")
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &stop_rx {
            match rx.try_recv() {
                Ok(result) => {
                    stop_rx = None;
                    match result {
                        Ok(report) => {
                            remember_once();
                            return Ok(report);
                        }
                        Err(error) if is_wrong_state(&error) => {
                            // Auto-stop won the race. Status retains its report.
                            polling = true;
                            last_poll = None;
                            thread::sleep(WAIT_SLICE);
                        }
                        Err(error) => {
                            // Stop's bounded API wait can expire while durable
                            // finalization is still running. Check on a fresh
                            // connection and preserve the original Stop error.
                            let status = match status_on_fresh(owner) {
                                Ok((fresh, status)) => {
                                    control = fresh;
                                    status
                                }
                                Err(status_err) => {
                                    return Err(error.context(format!(
                                        "could not read recording status after stop failed: \
                                         {status_err:#}"
                                    )));
                                }
                            };
                            last_poll = Some(Instant::now());
                            if status.state == EngineState::Idle {
                                if let Some(report) =
                                    status.last.filter(|_| status.last_error.is_none())
                                {
                                    remember_once();
                                    return Ok(report);
                                }
                                return Err(error);
                            }
                            if status.finalizing {
                                isocast_diagnostics::diagnostic!("warn"; "recording is still finishing ({error:#}); waiting for its report");
                                stopping = true;
                            } else {
                                isocast_diagnostics::diagnostic!("warn"; "stop did not begin finalizing ({error:#}); retrying");
                            }
                            polling = true;
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    stop_rx = None;
                    polling = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let sigs = signals.load(Ordering::SeqCst);
        if sigs >= 2 {
            bail!("interrupted again while stopping; closing the isolated daemon");
        }
        let want_stop = sigs >= 1 && !stopping && stop_rx.is_none();
        let poll_due = last_poll.is_none_or(|at| at.elapsed() >= POLL_INTERVAL);
        let should_poll = if polling { poll_due } else { want_stop };
        if should_poll {
            let status: Status = control.call(Method::Status)?;
            last_poll = Some(Instant::now());
            if status.state == EngineState::Idle {
                if let Some(error) = status.last_error {
                    bail!("{error}");
                }
                if let Some(report) = status.last {
                    remember_once();
                    return Ok(report);
                }
                if !starting {
                    bail!("recording ended without a report");
                }
                // Ctrl-C may beat Start's session creation. Keep waiting and
                // cancel once it exists, rather than misreporting a finished
                // short take as one which never started.
            } else if want_stop {
                if status.finalizing {
                    stopping = true;
                    polling = true;
                } else {
                    match owner.connect() {
                        Ok(mut stop_client) => {
                            let (tx, rx) = mpsc::channel();
                            // Run Stop on a worker so a second Ctrl-C stays
                            // responsive while finalization is in flight.
                            thread::Builder::new()
                                .name("record stop".into())
                                .spawn(move || {
                                    let _ = tx.send(stop_client.call::<Report>(Method::Stop(None)));
                                })?;
                            stop_rx = Some(rx);
                        }
                        Err(error) => {
                            let status: Status = match control.call(Method::Status) {
                                Ok(status) => status,
                                Err(status_err) => {
                                    return Err(error.context(format!(
                                        "could not read recording status after stop connect \
                                         failed: {status_err:#}"
                                    )));
                                }
                            };
                            if status.state == EngineState::Idle
                                && let Some(report) =
                                    status.last.filter(|_| status.last_error.is_none())
                            {
                                remember_once();
                                return Ok(report);
                            }
                            return Err(error.context("could not connect to stop recording"));
                        }
                    }
                }
            }
        }
        // Drain queued events even while polling so the bounded channel never
        // stalls the event reader thread.
        while events_open {
            match events_rx.try_recv() {
                Ok(item) => {
                    if let Some(report) = handle_event(
                        item,
                        seconds,
                        json,
                        &mut events_open,
                        &mut polling,
                        &mut remember_once,
                    )? {
                        return Ok(report);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "recording events disconnected; following status instead"
                    );
                    events_open = false;
                    polling = true;
                }
            }
        }
        if events_open {
            match events_rx.recv_timeout(WAIT_SLICE) {
                Ok(item) => {
                    if let Some(report) = handle_event(
                        item,
                        seconds,
                        json,
                        &mut events_open,
                        &mut polling,
                        &mut remember_once,
                    )? {
                        return Ok(report);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "recording events disconnected; following status instead"
                    );
                    events_open = false;
                    polling = true;
                }
            }
        } else {
            thread::sleep(WAIT_SLICE);
        }
    }
}
