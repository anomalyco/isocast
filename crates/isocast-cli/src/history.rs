//! Thin history client. All comparisons and validation happen on the engine.
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use isocast_protocol::api::Method;
use isocast_protocol::history::*;

use crate::client::Client;

#[derive(Args)]
pub struct HistoryArgs {
    #[command(subcommand)]
    command: Option<HistoryCommand>,
    /// List at most this many versions (default 50).
    #[arg(long)]
    limit: Option<usize>,
    /// Continue the list before this version id.
    #[arg(long)]
    before: Option<String>,
    /// List versions of this collection id.
    #[arg(long)]
    collection: Option<String>,
    /// Print the engine's JSON result.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum HistoryCommand {
    /// Show a version's author, time, message and summary.
    Show {
        /// Version id from the history list.
        id: String,
    },
    /// Compare two versions, or one with the live setup.
    Diff {
        /// Starting version id.
        from: String,
        /// Ending version id (default: live setup).
        to: Option<String>,
    },
    /// Apply an old version as a new change in the current collection.
    Restore {
        /// Version id in this collection.
        id: String,
        /// Restore just source:ID or scene:ID. Repeat to select several.
        #[arg(long, value_name = "KIND:ID", value_delimiter = ',')]
        only: Vec<String>,
        /// Check the restore and show changes without applying them.
        #[arg(long)]
        dry_run: bool,
        /// Refuse if this is no longer the newest version id.
        #[arg(long)]
        expected: Option<String>,
        /// Refuse if the live revision has changed.
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Save a named version that will never be pruned.
    Checkpoint {
        /// Checkpoint name (1 to 80 characters).
        name: String,
        /// Why this setup is worth keeping.
        #[arg(long)]
        note: Option<String>,
    },
}

fn selection(values: Vec<String>) -> Result<Option<HistoryOnly>> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut selected = HistoryOnly::default();
    for value in values {
        match value.split_once(':') {
            Some(("source", id)) if !id.is_empty() => selected.sources.push(id.into()),
            Some(("scene", id)) if !id.is_empty() => selected.scenes.push(id.into()),
            _ => bail!("--only: expected source:ID or scene:ID, got {value:?}"),
        }
    }
    Ok(Some(selected))
}

fn print_version(v: &HistoryVersion, full: bool) {
    let label = v
        .name
        .as_ref()
        .map(|s| format!(" [{s}]"))
        .unwrap_or_default();
    println!(
        "{}  {}  {}  {} ({}){label}",
        v.id, v.at, v.collection, v.by, v.origin
    );
    if full {
        println!("  Revision {}", v.revision);
        if let Some(from) = &v.restored_from {
            println!("  Restored from {from}");
        }
    }
    if !v.message.is_empty() {
        println!("  {}", v.message);
    }
    for line in &v.summary {
        if *line != v.message {
            println!("  {line}");
        }
    }
}

pub fn run(args: HistoryArgs) -> Result<ExitCode> {
    match args.command {
        None => {
            let list: HistoryList = Client::connect_or_launch()?.call(Method::HistoryList(
                Some(HistoryListParams {
                    limit: args.limit,
                    before: args.before,
                    collection: args.collection,
                }),
            ))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                for v in &list.versions {
                    print_version(v, false);
                }
                if list.versions.is_empty() {
                    println!("No setup history.");
                }
                if list.more
                    && let Some(last) = list.versions.last()
                {
                    println!("More: isocast history --before {}", last.id);
                }
            }
        }
        Some(HistoryCommand::Show { id }) => {
            let mut client = Client::connect_or_launch()?;
            let mut page = HistoryListParams {
                limit: Some(200),
                ..Default::default()
            };
            loop {
                let list: HistoryList = client.call(Method::HistoryList(Some(page.clone())))?;
                if let Some(v) = list.versions.iter().find(|v| v.id == id) {
                    if args.json {
                        println!("{}", serde_json::to_string_pretty(v)?);
                    } else {
                        print_version(v, true);
                    }
                    break;
                }
                if !list.more || list.versions.is_empty() {
                    bail!("Unknown setup version {id:?}");
                }
                page.before = list.versions.last().map(|v| v.id.clone());
            }
        }
        Some(HistoryCommand::Diff { from, to }) => {
            let diff: HistoryDiff = Client::connect_or_launch()?
                .call(Method::HistoryDiff(HistoryDiffParams { from, to }))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&diff)?);
            } else {
                print_changes(&diff.changes);
            }
        }
        Some(HistoryCommand::Checkpoint { name, note }) => {
            let saved: HistoryCheckpoint = Client::connect_or_launch()?.call(
                Method::HistoryCheckpoint(HistoryCheckpointParams { name, note }),
            )?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&saved)?);
            } else {
                println!("Checkpoint saved: {}", saved.version);
            }
        }
        Some(HistoryCommand::Restore {
            id,
            only,
            dry_run,
            expected,
            revision,
        }) => {
            let only = selection(only)?;
            let result = Client::connect_or_launch()?.call(Method::HistoryRestore(
                HistoryRestoreParams {
                    version: id,
                    only,
                    dry_run,
                    expected,
                    revision,
                },
            ))?;
            print_restore(result, args.json)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn undo(steps: Option<usize>, expected: Option<String>, json: bool) -> Result<ExitCode> {
    let result =
        Client::connect_or_launch()?.call(Method::HistoryUndo(Some(HistoryUndoParams {
            steps,
            expected,
        })))?;
    print_restore(result, json)?;
    Ok(ExitCode::SUCCESS)
}

fn print_changes(changes: &[HistoryChange]) {
    if changes.is_empty() {
        println!("No changes.");
    }
    for change in changes {
        let path = &change.path;
        if change.before.is_null() {
            println!("+ {path}: {}", change.after);
        } else if change.after.is_null() {
            println!("- {path}: {}", change.before);
        } else {
            println!("  {path}: {} → {}", change.before, change.after);
        }
    }
}

fn print_restore(result: HistoryRestored, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    print_changes(&result.changes);
    for note in &result.notes {
        println!("Note: {note}");
    }
    if let Some(version) = result.version {
        if result.applied {
            println!("Restored as {version}.");
        } else {
            println!("Recorded in history as {version}.");
        }
    } else if result.applied {
        println!("Restored, but setup history is unavailable.");
    } else {
        println!("Nothing applied.");
    }
    Ok(())
}
