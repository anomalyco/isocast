//! `isocast app`: leave apps out of what a display source shows.

use super::*;
use isocast_protocol::SourceKind;
use isocast_protocol::api::{HiddenApps, HideAppParams, SourceHiddenApps, UnhideAppParams};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Leave an app out of a display source: you still see it, but preview,
    /// program, streams and recordings don't. Works while recording or
    /// streaming, and for an app that isn't open yet (macOS).
    Hide {
        /// Its name, bundle id (com.apple.MobileSMS) or the path of its .app.
        app: String,
        /// Only in this display source; in every one without it.
        #[arg(long)]
        source: Option<String>,
        #[arg(long, help = "Print JSON")]
        json: bool,
    },
    /// Show a hidden app in a display source again.
    Show {
        /// Its name or bundle id, as `isocast app list` prints it.
        app: String,
        /// Only in this display source; in every one without it.
        #[arg(long)]
        source: Option<String>,
        #[arg(long, help = "Print JSON")]
        json: bool,
    },
    /// What each display source leaves out.
    List {
        #[arg(long, help = "Print JSON")]
        json: bool,
    },
}

pub fn run(command: Command) -> Result<ExitCode> {
    let mut client = Client::connect_or_launch()?;
    let (hidden, json): (HiddenApps, bool) = match command {
        Command::Hide { app, source, json } => {
            let params = HideAppParams { app, source };
            (client.call(Method::HideApp(params))?, json)
        }
        Command::Show { app, source, json } => {
            let params = UnhideAppParams { app, source };
            (client.call(Method::UnhideApp(params))?, json)
        }
        Command::List { json } => {
            let live: Live = client.call(Method::Get(None))?;
            let sources = live.setup.iter().flat_map(|setup| &setup.sources);
            let sources = sources.filter_map(|source| match &source.kind {
                SourceKind::Display(display) => Some(SourceHiddenApps {
                    source: source.id.clone(),
                    hidden_apps: display.hidden_apps.clone(),
                }),
                _ => None,
            });
            let hidden = HiddenApps {
                revision: live.revision,
                sources: sources.collect(),
                notes: Vec::new(),
            };
            (hidden, json)
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&hidden)?);
        return Ok(ExitCode::SUCCESS);
    }
    if hidden.sources.is_empty() {
        println!("no display sources");
    }
    for source in &hidden.sources {
        if source.hidden_apps.is_empty() {
            println!("{}: hides nothing", source.source);
            continue;
        }
        println!("{} hides", source.source);
        for app in &source.hidden_apps {
            println!("  {}  {}", app.label(), app.id);
        }
    }
    for note in &hidden.notes {
        println!("note: {note}");
    }
    Ok(ExitCode::SUCCESS)
}
