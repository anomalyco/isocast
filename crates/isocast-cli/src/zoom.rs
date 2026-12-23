//! `isocast zoom`: zoom a screen source to the mouse, and back.

use super::*;
use isocast_protocol::zoom::{MouseZoomParams, MouseZoomed};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum To {
    On,
    Off,
}

pub fn run(source: String, to: Option<To>, json: bool) -> Result<ExitCode> {
    let params = MouseZoomParams {
        source,
        on: to.map(|to| to == To::On),
    };
    let zoomed: MouseZoomed = Client::connect_or_launch()?.call(Method::MouseZoom(params))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&zoomed)?);
        return Ok(ExitCode::SUCCESS);
    }
    print(&zoomed.source, zoomed.on);
    if zoomed.on {
        let follows = if zoomed.zoom.follow {
            "following the mouse"
        } else {
            "staying put"
        };
        println!("  {}×, {follows}", zoomed.zoom.amount);
    }
    for warning in &zoomed.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(ExitCode::SUCCESS)
}

pub fn print(source: &str, on: bool) {
    println!("{source}: {}", if on { "zoomed in" } else { "zoomed out" });
}
