//! `isocast template …`: a whole stream setup from a template and this
//! machine's devices, in one `template_apply` call.

use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Subcommand};
use isocast_protocol::api::Method;
use isocast_protocol::template::{
    TemplateApplied, TemplateApplyParams, TemplateId, TemplateOptions, TemplateTarget, Templates,
};

use crate::client::Client;

#[derive(Subcommand)]
pub enum TemplateCommand {
    /// List the templates, with their scenes and options.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Make a stream setup: `isocast template apply stream-starter`. It
    /// becomes a new scene collection and leaves the current one alone,
    /// unless --merge adds it there. A missing device never stops it.
    Apply(Box<ApplyArgs>),
}

#[derive(Args)]
pub struct ApplyArgs {
    /// The template: stream-starter.
    #[arg(value_parser = parse_template)]
    template: TemplateId,
    /// What the stream is about, shown under your handle.
    #[arg(long)]
    title: Option<String>,
    /// Your name or handle, as viewers should read it.
    #[arg(long)]
    handle: Option<String>,
    /// The channel's colour, #rgb or #rrggbb: it fills Starting soon, Be
    /// right back and Ending, near-black without.
    #[arg(long)]
    accent: Option<String>,
    /// The display: "main" (the default), or an id or name from
    /// `isocast devices`.
    #[arg(long)]
    screen: Option<String>,
    /// The camera: an id, a name or part of one, or "none". The best
    /// real camera if absent.
    #[arg(long)]
    camera: Option<String>,
    /// The microphone: "default" (the default), an id, a name or part
    /// of one, or "none".
    #[arg(long)]
    microphone: Option<String>,
    /// A Twitch channel whose chat to show, as in twitch.tv/NAME.
    #[arg(long, value_name = "CHANNEL")]
    chat: Option<String>,
    /// A music file that loops while you are away.
    #[arg(long, value_name = "FILE")]
    music: Option<String>,
    /// Count down this many minutes in Starting soon.
    #[arg(long, value_name = "MINUTES")]
    countdown: Option<u32>,
    /// The new collection's canvas, WIDTHxHEIGHT; the current one's if
    /// absent.
    #[arg(long, value_name = "WxH", conflicts_with = "merge")]
    canvas: Option<String>,
    /// The new collection's name; "Stream" if absent.
    #[arg(long, conflicts_with = "merge")]
    name: Option<String>,
    /// Add the scenes to the current collection instead, changing
    /// nothing there.
    #[arg(long)]
    merge: bool,
    /// Switch to the new collection.
    #[arg(long, conflicts_with = "merge")]
    switch: bool,
    /// Change nothing; print what it would make (with --json, the whole
    /// setup).
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

fn parse_template(value: &str) -> Result<TemplateId, String> {
    serde_json::from_value(serde_json::Value::String(value.into())).map_err(|_| {
        format!(
            "there is no template {value:?}; templates: {}",
            TemplateId::NAMES.join(", ")
        )
    })
}

pub fn run(command: TemplateCommand) -> Result<ExitCode> {
    match command {
        TemplateCommand::List { json } => {
            let list: Templates = Client::connect_or_launch()?.call(Method::TemplateList)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(ExitCode::SUCCESS);
            }
            for template in list.templates {
                let id = serde_json::to_value(template.id)?;
                println!("{} ({})", id.as_str().unwrap_or_default(), template.name);
                println!("  {}", template.description);
                let scenes: Vec<_> = template.scenes.into_iter().map(|s| s.name).collect();
                println!("  Scenes: {}", scenes.join(", "));
                println!("  Options:");
                for option in template.options {
                    println!("    {}: {}", option.name, one_line(&option.description));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        TemplateCommand::Apply(args) => {
            let ApplyArgs {
                template,
                title,
                handle,
                accent,
                screen,
                camera,
                microphone,
                chat,
                music,
                countdown,
                canvas,
                name,
                merge,
                switch,
                dry_run,
                json,
            } = *args;
            let (width, height, _) = crate::parse_canvas_size(canvas.as_deref())?;
            // isocastd may run in another folder (or on another machine).
            let music = match music {
                Some(file) if !file.trim().is_empty() => {
                    Some(crate::client::engine_path(&file)?.display().to_string())
                }
                other => other,
            };
            let params = TemplateApplyParams {
                template,
                options: TemplateOptions {
                    title,
                    handle,
                    accent: accent.map(isocast_protocol::Color),
                    screen,
                    camera,
                    microphone,
                    chat,
                    music,
                    countdown_minutes: countdown,
                    width,
                    height,
                },
                target: if merge {
                    TemplateTarget::Merge
                } else {
                    TemplateTarget::NewCollection
                },
                name,
                switch: switch.then_some(true),
                dry_run,
            };
            let made: TemplateApplied =
                Client::connect_or_launch()?.call(Method::TemplateApply(Box::new(params)))?;
            let code = if made.problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&made)?);
            } else {
                print(&made);
            }
            Ok(code)
        }
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn print(made: &TemplateApplied) {
    let size = format!("{}×{}", made.canvas.width, made.canvas.height);
    match (made.applied, &made.collection) {
        (false, _) => println!("Would make ({size}):"),
        (true, Some(id)) => println!("Made scene collection {id} ({size}):"),
        (true, None) => println!("Added to the current collection ({size}):"),
    }
    println!("Scenes");
    for scene in &made.scenes {
        println!("  {}  {}", scene.id, scene.name);
    }
    println!("Sources");
    for source in &made.sources {
        println!(
            "  {}  {}{}",
            source.id,
            source.what,
            if source.existing {
                " (already in the setup)"
            } else {
                ""
            }
        );
    }
    for missing in &made.missing {
        println!(
            "Missing {}: {}{}",
            missing.source,
            missing.why,
            if missing.placeholder {
                " (a placeholder stands in)"
            } else {
                " (left out)"
            }
        );
    }
    for renamed in &made.renamed {
        println!(
            "Renamed {} {} to {} ({})",
            renamed.what, renamed.from, renamed.to, renamed.name
        );
    }
    for note in &made.notes {
        println!("{note}");
    }
    for problem in &made.problems {
        println!("Problem at {}: {}", problem.path, problem.message);
    }
}
