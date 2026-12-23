//! Read the feed, or change the profile's channels through apply.

use std::io::{self, Write};
use std::process::ExitCode;

use anyhow::{Result, anyhow, bail};
use clap::{Args, Subcommand};
use isocast_protocol::api::{Applied, ApplyParams, Live, Method};
use isocast_protocol::change::Change;
use isocast_protocol::chat::{Channel, Item, Read, ReadParams};

use crate::client::Client;

#[derive(Args)]
pub struct Chat {
    #[command(subcommand)]
    command: Option<Edit>,
    /// Keep reading. With --json, print one entry per line, and
    /// {"type":"missed"} when older messages must be dropped.
    #[arg(long)]
    follow: bool,
    /// Only read this site (twitch).
    #[arg(long)]
    site: Option<String>,
    /// Resume from a previous reply's next, or an entry's seq.
    #[arg(long, value_name = "SEQ")]
    after: Option<u64>,
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Edit {
    /// Read a public Twitch channel without signing in.
    Add {
        /// twitch
        site: String,
        /// Twitch login or channel URL.
        channel: String,
    },
    /// Stop reading a channel and clear its messages.
    Remove {
        /// twitch
        site: String,
        /// Twitch login or channel URL.
        channel: String,
    },
}

pub fn run(args: Chat) -> Result<ExitCode> {
    let mut client = Client::connect_or_launch()?;
    if let Some(command) = args.command {
        let (site, name, add) = match command {
            Edit::Add { site, channel } => (site, channel, true),
            Edit::Remove { site, channel } => (site, channel, false),
        };
        if site != "twitch" {
            bail!("site: choose twitch");
        }
        let channel = isocast_protocol::ChatSource::new(name)
            .login()
            .map_err(|e| anyhow!("channel: {e}"))?;
        let live: Live = client.call(Method::Get(None))?;
        let Some(setup) = live.setup else {
            bail!("there is no live setup; apply one first")
        };
        let mut chat = setup.chat;
        let existing = chat
            .channels
            .iter()
            .position(|c| c.site == site && c.channel.eq_ignore_ascii_case(&channel));
        match (existing, add) {
            (Some(_), true) => bail!("chat.channels: already reading {site} {channel}"),
            (None, false) => bail!("chat.channels: {site} {channel} isn't listed"),
            (Some(i), false) => {
                chat.channels.remove(i);
            }
            (None, true) => chat.channels.push(Channel { site, channel }),
        }
        let applied: Applied = client.call(Method::Apply(Box::new(ApplyParams {
            revision: live.revision,
            message: None,
            by: Some("cli".into()),
            change: Change::Patch(serde_json::json!({"chat": chat})),
            live: false,
        })))?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&applied)?);
        } else {
            println!("Updated chat channels at revision {}.", applied.revision);
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut params = ReadParams {
        sites: args.site.into_iter().collect(),
        after: args.after,
        ..Default::default()
    };
    let mut output = io::stdout().lock();
    loop {
        let read: Read = client
            .call(Method::ChatRead(Some(params.clone())))
            .map_err(|err| {
                // It can quote the value it stumbled on, and errors are logged.
                if err.is::<serde_json::Error>() {
                    anyhow!("the engine sent chat this isocast can't read; update the older one")
                } else {
                    err
                }
            })?;
        if args.json && !args.follow {
            writeln!(output, "{}", serde_json::to_string_pretty(&read)?)?;
            break;
        }
        if read.missed {
            if args.json {
                // On stdout: whoever keeps the entries has to hear it.
                writeln!(output, "{}", serde_json::json!({"type": "missed"}))?;
            } else {
                eprintln!("Some chat was missed. Clear older messages.");
            }
        }
        if !args.follow && read.entries.is_empty() {
            if read.sites.is_empty() {
                writeln!(output, "No channels. Use isocast chat add twitch CHANNEL.")?;
            }
            for site in &read.sites {
                let state = serde_json::to_value(site.state)?;
                writeln!(
                    output,
                    "{} {}: {}",
                    site.site,
                    site.channel,
                    site.last_error
                        .as_deref()
                        .or(state.as_str())
                        .unwrap_or_default()
                )?;
            }
        }
        for e in read.entries {
            if args.json {
                writeln!(output, "{}", serde_json::to_string(&e)?)?;
                continue;
            }
            write!(output, "{} {} ", e.site, e.channel)?;
            match e.item {
                Item::Message(m) => {
                    if let Some(notice) = m.notice {
                        write!(output, "{notice} ")?;
                    }
                    writeln!(output, "{}: {}", m.author.name, m.text)?;
                }
                Item::Removed(r) => {
                    let what = if r.all {
                        "all messages".into()
                    } else if let Some(author) = r.author {
                        format!("messages by {author}")
                    } else {
                        r.ids.join(", ")
                    };
                    writeln!(output, "removed {what} ({})", r.why)?;
                }
            }
        }
        if !args.follow {
            break;
        }
        output.flush()?;
        params.after = Some(read.next);
        params.limit = Some(1000);
        params.wait_seconds = 30.;
    }
    Ok(ExitCode::SUCCESS)
}
