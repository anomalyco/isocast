use super::*;
use isocast_protocol::virtual_camera::{VirtualCameraRemoval, VirtualCameraStatus};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Start the live setup's virtual_camera selection.
    Start {
        #[arg(long)]
        json: bool,
    },
    /// Stop feeding the camera, restoring the Isocast waiting card.
    Stop {
        #[arg(long)]
        json: bool,
    },
    /// Output state, format, counters, enqueue latency and last error.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Install or repair the signed DirectShow camera for this Windows user.
    #[command(visible_alias = "repair")]
    Install {
        /// Print camera registration and readiness as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove this user's Windows camera registration or the macOS extension.
    Remove {
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: Command) -> Result<ExitCode> {
    if let Command::Remove { json } = command {
        if cfg!(not(any(target_os = "macos", windows))) && crate::client::is_local_engine()? {
            bail!("This engine does not manage virtual camera installation.");
        }
        if !json {
            println!(
                "{}",
                isocast_protocol::platform_text::select_linux(
                    "Removing Isocast Virtual Camera: enter an administrator password when macOS asks…",
                    "Removing Isocast Camera for this Windows user…",
                    "Isocast does not remove Linux v4l2loopback devices"
                )
            );
        }
        let removal: VirtualCameraRemoval =
            Client::connect_or_launch()?.call(Method::VirtualCameraRemove)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&removal)?);
        } else {
            println!("{}", removal.message);
        }
        return Ok(ExitCode::SUCCESS);
    }
    let (method, json) = match command {
        Command::Start { json } => (Method::VirtualCameraStart, json),
        Command::Stop { json } => (Method::VirtualCameraStop, json),
        Command::Status { json } => (Method::VirtualCameraStatus, json),
        Command::Install { json } => (Method::VirtualCameraInstall, json),
        Command::Remove { .. } => unreachable!("handled above"),
    };
    let installing = matches!(method, Method::VirtualCameraInstall);
    let mut client = if matches!(method, Method::VirtualCameraStop) {
        let Some(client) = Client::connect()? else {
            bail!("the virtual camera isn't running: isocastd isn't running");
        };
        client
    } else {
        Client::connect_or_launch()?
    };
    let status: VirtualCameraStatus = client.call(method)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if installing {
        println!(
            "Isocast Camera registered for this Windows user. Start it with `isocast vcam start`."
        );
    } else {
        print(&status);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn print(status: &VirtualCameraStatus) {
    if let Some(reason) = &status.unavailable_reason {
        println!("{reason}");
    }
    match status.governor_fps {
        Some(0) if status.frames_sent == 0 => println!(
            "Virtual camera waiting for its first picture: Automatic Quality paused live frames"
        ),
        Some(0) => println!("Virtual camera held: repeating the last picture to protect outputs"),
        Some(fps) => println!("Virtual camera reduced to {fps} fps to protect outputs"),
        None => (),
    }
    if status.fps == 0 {
        println!(
            "Virtual camera {:?}: no live setup ({})",
            status.state, status.transport
        );
        if let Some(error) = &status.last_error {
            println!("{error}");
        }
        return;
    }
    println!(
        "Virtual camera {:?}: {}x{} at {} fps ({}) — {} sent, {} dropped",
        status.state,
        status.width,
        status.height,
        status.fps,
        status.transport,
        status.frames_sent,
        status.frames_dropped
    );
    if let Some(error) = &status.last_error {
        println!("{error}");
    }
}
