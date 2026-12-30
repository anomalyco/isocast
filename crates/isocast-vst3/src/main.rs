#![cfg_attr(windows, windows_subsystem = "windows")]

mod buses;
mod callbacks;
mod com;
mod dsp;
mod editor;
mod factory;
mod host;
mod module;
mod params;
mod state;

use std::io::{self, BufReader, Read};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use isocast_vst3_protocol::transport::{Channel, Role};
use isocast_vst3_protocol::{
    CtrlCommand, CtrlMessage, CtrlRequest, CtrlResult, InitMode, ProbeResult, read_init_line,
    read_json_frame, write_json_frame,
};
use vst3::Steinberg::{kResultOk, tresult};

use crate::editor::{Pump, Wake};
use crate::factory::Factory;
use crate::host::Host;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn check(result: tresult, method: &str) -> Result<()> {
    ensure!(result == kResultOk, "VST3 {method} failed ({result})");
    Ok(())
}

fn watchdog(
    mut stdin: BufReader<io::Stdin>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<Wake>,
) -> Result<()> {
    thread::Builder::new()
        .name("vst3-watchdog".into())
        .spawn(move || {
            let mut bytes = [0; 1024];
            while let Ok(1..) = stdin.read(&mut bytes) {}
            shutdown.store(true, Ordering::Release);
            wake.signal();
            // A wedged plugin can prevent both the main loop and Drop from running.
            thread::sleep(Duration::from_secs(2));
            std::process::exit(0);
        })?;
    Ok(())
}

fn init_failed(ctrl: &mut Channel, err: &anyhow::Error) {
    let _ = write_json_frame(
        ctrl,
        &CtrlMessage::InitFailed {
            message: format!("{err:#}"),
        },
    );
}

fn serve(
    host: &mut Host,
    ctrl: &mut Channel,
    audio: Channel,
    pump: &mut Pump,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    let prepare = || -> Result<_> {
        let mut reader = ctrl.try_clone()?;
        let worker_channel = audio.try_clone()?;
        let (tx, rx) = mpsc::sync_channel::<CtrlRequest>(32);
        let wake = pump.wake.clone();
        let read_thread = thread::Builder::new()
            .name("vst3-control".into())
            .spawn(move || {
                while let Ok(request) = read_json_frame(&mut reader) {
                    if tx.send(request).is_err() {
                        break;
                    }
                    wake.signal();
                }
                drop(tx);
                wake.signal();
            })?;
        Ok((worker_channel, rx, read_thread))
    };
    let (worker_channel, rx, read_thread) = prepare().inspect_err(|e| init_failed(ctrl, e))?;
    let dsp = host.audio.clone();
    let worker = thread::Builder::new()
        .name("vst3-audio".into())
        .spawn(move || dsp.run(worker_channel));
    let result = (|| -> Result<()> {
        if let Err(err) = &worker {
            let err = anyhow::anyhow!("starting VST3 audio worker: {err}");
            init_failed(ctrl, &err);
            return Err(err);
        }
        write_json_frame(ctrl, &host.ready())?;
        while !shutdown.load(Ordering::Acquire) {
            let keep_running = editor::autorelease(|| -> Result<bool> {
                match rx.try_recv() {
                    Ok(request) => {
                        let done = matches!(request.cmd, CtrlCommand::Shutdown);
                        let result = host.command(request.cmd, ctrl, pump).unwrap_or_else(|err| {
                            CtrlResult::Err {
                                message: format!("{err:#}"),
                            }
                        });
                        let reply = CtrlMessage::Reply {
                            id: request.id,
                            result,
                        };
                        if let Err(err) = write_json_frame(ctrl, &reply) {
                            if err.kind() != io::ErrorKind::InvalidData {
                                return Err(err.into());
                            }
                            write_json_frame(
                                ctrl,
                                &CtrlMessage::Reply {
                                    id: request.id,
                                    result: CtrlResult::Err {
                                        message: err.to_string(),
                                    },
                                },
                            )?;
                        }
                        if done {
                            return Ok(false);
                        }
                        host.tick(ctrl)?;
                        pump.wait(Duration::ZERO, host.editor.as_ref())?;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        let timeout = host.tick(ctrl)?;
                        pump.wait(timeout, host.editor.as_ref())?;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(false),
                }
                Ok(true)
            })?;
            if !keep_running {
                break;
            }
        }
        Ok(())
    })();
    drop(rx);
    audio.shutdown();
    if let Ok(worker) = worker {
        let _ = worker.join();
    }
    ctrl.shutdown();
    let _ = read_thread.join();
    result
}

fn run() -> Result<()> {
    let mut stdin = BufReader::new(io::stdin());
    let init = read_init_line(&mut stdin)?;
    let mut ctrl = Channel::connect(
        &init.ctrl_endpoint,
        Role::Control,
        &init.token,
        CONNECT_TIMEOUT,
    )?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let setup = || -> Result<_> {
        let pump = Pump::new()?;
        watchdog(stdin, shutdown.clone(), pump.wake.clone())?;
        Ok(pump)
    };
    match init.mode {
        InitMode::Probe { bundle_path } => {
            // Release the factory before uninitializing the platform event loop.
            let probe = setup().and_then(|pump| Ok((Factory::load(&bundle_path)?, pump)));
            let result = match &probe {
                Ok((f, _)) => ProbeResult::Ok { classes: f.probe() },
                Err(err) => ProbeResult::Err {
                    message: format!("{err:#}"),
                },
            };
            write_json_frame(&mut ctrl, &result)?;
            Ok(())
        }
        InitMode::Host(cfg) => {
            let start = || -> Result<_> {
                let endpoint = init
                    .audio_endpoint
                    .as_deref()
                    .context("missing VST3 audio_endpoint")?;
                let audio = Channel::connect(endpoint, Role::Audio, &init.token, CONNECT_TIMEOUT)?;
                let pump = setup()?;
                let host = Host::load(cfg, pump.wake.clone())?;
                Ok((pump, host, audio))
            };
            let (mut pump, mut host, audio) =
                start().inspect_err(|err| init_failed(&mut ctrl, err))?;
            serve(&mut host, &mut ctrl, audio, &mut pump, shutdown)
        }
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    unsafe {
        // If the parent died before prctl, the stdin pipe already has EOF.
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }
    if std::env::args_os().skip(1).eq(["--version"]) {
        println!("isocast-vst3 {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    match editor::autorelease(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
