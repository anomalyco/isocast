//! `isocast vst3 …`: list installed native VST3 audio effects, inspect or
//! change a filter's parameters, and open or close its native editor window.
//! Each subcommand is one `vst3_*` call on the engine method table.

use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;
use isocast_protocol::api::Method;
use isocast_protocol::vst3::{
    Vst3EditorStatus, Vst3ListParams, Vst3ParamInfo, Vst3ParamsInfo, Vst3Plugins,
    Vst3SetParamParams, Vst3Target,
};

use crate::client::Client;

#[derive(Subcommand)]
pub enum Vst3Command {
    /// List installed native VST3 audio effects in the standard VST3 folders
    /// (or ISOCAST_VST3_PATH), probed in an isolated helper process.
    List {
        /// Ignore cached probe results (including failed bundles) and probe
        /// every `.vst3` bundle again.
        #[arg(long)]
        rescan: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show a `kind = "vst3"` audio filter's parameters, latency and editor
    /// window state.
    Params {
        /// The audio source's id.
        source: String,
        /// The filter's `id` (defaults to `vst3` when omitted).
        #[arg(default_value = "vst3")]
        filter: String,
        /// Include parameters the plugin marks hidden.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Set one normalized parameter (`0.0` to `1.0`) on a `kind = "vst3"`
    /// audio filter and save the updated plugin state to the live setup.
    SetParam {
        /// The audio source's id.
        source: String,
        /// The filter's `id` (or `vst3` when the filter has no explicit `id`).
        filter: String,
        /// VST3 parameter id from `isocast vst3 params`.
        param_id: u32,
        /// Normalized value from `0.0` to `1.0`.
        value: f64,
        #[arg(long)]
        json: bool,
    },
    /// Open (or focus) a `kind = "vst3"` audio filter's native plugin window
    /// on the engine's display.
    Open {
        /// The audio source's id.
        source: String,
        /// The filter's `id` (defaults to `vst3` when omitted).
        #[arg(default_value = "vst3")]
        filter: String,
        #[arg(long)]
        json: bool,
    },
    /// Close a `kind = "vst3"` audio filter's native plugin window while
    /// keeping audio processing running.
    Close {
        /// The audio source's id.
        source: String,
        /// The filter's `id` (defaults to `vst3` when omitted).
        #[arg(default_value = "vst3")]
        filter: String,
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: Vst3Command) -> Result<ExitCode> {
    let mut client = Client::connect_or_launch()?;
    match command {
        Vst3Command::List { rescan, json } => {
            let params = rescan.then_some(Vst3ListParams { rescan: true });
            let list: Vst3Plugins = client.call(Method::Vst3List(params))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                print_list(&list);
            }
        }
        Vst3Command::Params {
            source,
            filter,
            all,
            json,
        } => {
            let info: Vst3ParamsInfo =
                client.call(Method::Vst3Params(Vst3Target { source, filter }))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                print_params(&info, all);
            }
        }
        Vst3Command::SetParam {
            source,
            filter,
            param_id,
            value,
            json,
        } => {
            let param: Vst3ParamInfo = client.call(Method::Vst3SetParam(Vst3SetParamParams {
                source,
                filter,
                param_id,
                value,
            }))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&param)?);
            } else {
                println!(
                    "{} ({}): {} [{:.4}]",
                    param.title,
                    param.id,
                    format_value(&param),
                    param.value
                );
            }
        }
        Vst3Command::Open {
            source,
            filter,
            json,
        } => {
            let status: Vst3EditorStatus =
                client.call(Method::Vst3OpenEditor(Vst3Target { source, filter }))?;
            print_editor(&status, json)?;
        }
        Vst3Command::Close {
            source,
            filter,
            json,
        } => {
            let status: Vst3EditorStatus =
                client.call(Method::Vst3CloseEditor(Vst3Target { source, filter }))?;
            print_editor(&status, json)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn format_value(param: &Vst3ParamInfo) -> String {
    let display = param.display.trim();
    let units = param.units.trim();
    if display.is_empty() {
        format!("{:.4}", param.value)
    } else if units.is_empty() || display.ends_with(units) {
        display.to_string()
    } else {
        format!("{display} {units}")
    }
}

fn print_list(list: &Vst3Plugins) {
    if !list.available {
        println!("isocast-vst3 helper is not installed beside isocastd.");
    }
    if list.plugins.is_empty() {
        println!("No VST3 audio effects found.");
        for folder in &list.folders {
            println!("  scanned: {}", folder.display());
        }
    } else {
        for plugin in &list.plugins {
            let vendor = if plugin.vendor.is_empty() {
                String::new()
            } else {
                format!(" ({})", plugin.vendor)
            };
            let sc = if plugin.has_sidechain {
                format!(", sidechain {}ch", plugin.sidechain_inputs)
            } else {
                String::new()
            };
            println!(
                "{}{vendor}  {}in/{}out{sc}  {}",
                plugin.name, plugin.main_inputs, plugin.main_outputs, plugin.class_id
            );
            println!("  {}", plugin.path);
        }
    }
    for failure in &list.failed {
        println!("failed: {}: {}", failure.path, failure.error);
    }
}

fn print_params(info: &Vst3ParamsInfo, all: bool) {
    let latency_ms = f64::from(info.latency_samples) / 48.0;
    println!(
        "{} ({}) on {}/{} — {}, editor {}, latency {} samples ({latency_ms:.1} ms){}",
        info.plugin_name,
        info.class_id,
        info.source,
        info.filter,
        if info.running { "running" } else { "stopped" },
        if info.editor_open { "open" } else { "closed" },
        info.latency_samples,
        if info.has_sidechain {
            ", sidechain"
        } else {
            ""
        },
    );
    let mut hidden = 0usize;
    for param in &info.params {
        if param.hidden && !all {
            hidden += 1;
            continue;
        }
        let mut tags = Vec::new();
        if param.read_only {
            tags.push("read-only");
        }
        if param.is_bypass {
            tags.push("bypass");
        }
        if param.hidden {
            tags.push("hidden");
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" ({})", tags.join(", "))
        };
        println!(
            "  {:>10}  {} = {} [{:.4}]{suffix}",
            param.id,
            param.title,
            format_value(param),
            param.value
        );
    }
    if hidden > 0 {
        println!("  ({hidden} hidden; pass --all to show)");
    }
}

fn print_editor(status: &Vst3EditorStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(status)?);
    } else if status.open {
        match (status.width, status.height) {
            (Some(w), Some(h)) => {
                println!(
                    "editor open for {}/{} ({w}x{h})",
                    status.source, status.filter
                );
            }
            _ => println!("editor open for {}/{}", status.source, status.filter),
        }
    } else {
        println!("editor closed for {}/{}", status.source, status.filter);
    }
    Ok(())
}
