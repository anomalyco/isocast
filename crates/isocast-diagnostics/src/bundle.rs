//! Build the complete sanitized preview in memory before writing any archive.
use crate::{files, logs_folder, private_file, redact::Redactor};
use isocast_protocol::diagnostics::{
    BugReport, BugReportParams, ISSUE_REPOSITORY_URL, Logs, LogsParams,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Above `SEGMENT_BYTES` (4 MiB) so a panic record appended near rotation
/// when a fresh segment could not be opened is still included in reports.
const MAX_FILE: u64 = 5 << 20;
const MAX_DEVELOPER_PER_LAUNCH: u64 = 4 << 20;
const MAX_BUNDLE: usize = 32 << 20;
const MAX_METRICS: usize = 4 << 20;
const METRICS_RESERVE: usize = 128 << 10;
const LOGS_MAX_BYTES: usize = 32768;
const LOGS_TAIL_BYTES: u64 = 512 << 10;

fn level_rank(s: &str) -> i32 {
    match s {
        "debug" => 0,
        "info" => 1,
        "warn" => 2,
        "error" => 3,
        _ => -1,
    }
}

fn parse_log_record(line: &[u8], min_rank: i32, component: Option<&str>) -> Option<(Value, usize)> {
    let mut record = serde_json::from_slice::<Value>(line).ok()?;
    if level_rank(record["level"].as_str().unwrap_or("info")) < min_rank {
        return None;
    }
    if let Some(c) = component
        && !record["component"].as_str().unwrap_or("").contains(c)
    {
        return None;
    }
    let size = line.len();
    let cost = if size > 4096 {
        record = json!({"time":record["time"],"level":record["level"],"process":record["process"],"component":record["component"],
            "message":record["message"].as_str().unwrap_or("").chars().take(300).collect::<String>(),
            "fields":{"method":record["fields"]["request"]["method"],"original_bytes":size,"detail":"large record; read the report file for full contents"}});
        record.to_string().len()
    } else {
        size.saturating_sub(1)
    };
    Some((record, cost))
}

fn trim_newest(records: &mut Vec<(Value, usize)>, limit: usize) {
    records.sort_by(|a, b| a.0["time"].as_str().cmp(&b.0["time"].as_str()));
    if records.len() > limit {
        records.drain(..records.len() - limit);
    }
    let mut bytes: usize = records.iter().map(|(_, c)| *c).sum();
    let mut drop_n = 0;
    while bytes > LOGS_MAX_BYTES && records.len() - drop_n > 1 {
        bytes -= records[drop_n].1;
        drop_n += 1;
    }
    if drop_n > 0 {
        records.drain(..drop_n);
    }
}

fn scan_log_range(
    reader: &mut BufReader<std::fs::File>,
    start: u64,
    end: Option<u64>,
    min_rank: i32,
    component: Option<&str>,
    limit: usize,
    out: &mut Vec<(Value, usize)>,
) -> Result<u64, String> {
    reader
        .seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut offset = start;
    let mut line = Vec::new();
    loop {
        if end.is_some_and(|e| offset >= e) {
            break;
        }
        line.clear();
        let cap = end.map_or(MAX_FILE + 1, |e| (e - offset).min(MAX_FILE + 1));
        let size = (&mut *reader)
            .take(cap)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if size == 0 || !line.ends_with(b"\n") {
            break;
        }
        if let Some(item) = parse_log_record(&line, min_rank, component) {
            out.push(item);
            if out.len() > limit * 2 {
                out.sort_by(|a, b| a.0["time"].as_str().cmp(&b.0["time"].as_str()));
                out.drain(..out.len() - limit);
            }
        }
        offset += size as u64;
    }
    Ok(offset)
}

pub fn logs(params: &LogsParams) -> Result<Logs, String> {
    logs_in(&logs_folder(), params)
}

fn logs_in(folder: &Path, params: &LogsParams) -> Result<Logs, String> {
    let level = params.level.as_deref().unwrap_or("debug");
    let min_rank = level_rank(level);
    if min_rank < 0 {
        return Err("params.level: valid options: debug, info, warn, error".into());
    }
    let limit = params.limit.unwrap_or(200);
    if !(1..=1000).contains(&limit) {
        return Err("params.limit: valid range: 1..1000".into());
    }
    let component = params.component.as_deref();
    // Retire offsets for files removed by retention, too: a long-lived follower
    // must not accumulate an unbounded history of launch filenames.
    let mut cursor = BTreeMap::new();
    let Some(prev_cursor) = params.cursor.as_ref() else {
        // Tail-scan newest files first so an uncursored read doesn't parse the
        // entire 240+ MiB ring just to return 32 KiB.
        let mut jsonl: Vec<_> = files(folder)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .map(|p| {
                let mtime = p.symlink_metadata().ok().and_then(|m| m.modified().ok());
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                (mtime, name, p)
            })
            .collect();
        jsonl.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let mut records = Vec::new();
        let mut satisfied = false;
        let mut cutoff: Option<std::time::SystemTime> = None;
        let filtered = min_rank > 1 || component.is_some();
        for (mtime, name, path) in jsonl {
            let Ok(file) = crate::open_regular_read(&path) else {
                continue;
            };
            let len = file.metadata().map_err(|e| e.to_string())?.len();
            if satisfied
                && let (Some(mt), Some(cut)) = (mtime, cutoff)
                && mt < cut
            {
                cursor.insert(name, len);
                continue;
            }
            let mut reader = BufReader::new(file);
            let offset = if len > LOGS_TAIL_BYTES {
                let seek_to = len - LOGS_TAIL_BYTES;
                reader
                    .seek(SeekFrom::Start(seek_to))
                    .map_err(|e| e.to_string())?;
                let mut skip = Vec::new();
                let skipped = (&mut reader)
                    .take(MAX_FILE + 1)
                    .read_until(b'\n', &mut skip)
                    .map_err(|e| e.to_string())?;
                let tail_start = seek_to + skipped as u64;
                if skip.ends_with(b"\n") && tail_start < len {
                    let end_offset = scan_log_range(
                        &mut reader,
                        tail_start,
                        None,
                        min_rank,
                        component,
                        limit,
                        &mut records,
                    )?;
                    let total: usize = records.iter().map(|(_, c)| *c).sum();
                    if filtered || (records.len() < limit && total <= LOGS_MAX_BYTES) {
                        let _ = scan_log_range(
                            &mut reader,
                            0,
                            Some(tail_start),
                            min_rank,
                            component,
                            limit,
                            &mut records,
                        )?;
                    }
                    end_offset
                } else {
                    scan_log_range(
                        &mut reader,
                        0,
                        None,
                        min_rank,
                        component,
                        limit,
                        &mut records,
                    )?
                }
            } else {
                scan_log_range(
                    &mut reader,
                    0,
                    None,
                    min_rank,
                    component,
                    limit,
                    &mut records,
                )?
            };
            cursor.insert(name, offset);
            let pre_len = records.len();
            let pre_bytes: usize = records.iter().map(|(_, c)| *c).sum();
            trim_newest(&mut records, limit);
            if pre_len >= limit || pre_bytes > LOGS_MAX_BYTES {
                satisfied = true;
            }
            if satisfied {
                cutoff = records
                    .first()
                    .and_then(|(r, _)| r["time"].as_str())
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .and_then(|dt| {
                        std::time::SystemTime::from(dt)
                            .checked_sub(std::time::Duration::from_secs(2))
                    });
            }
        }
        let records = records.into_iter().map(|(r, _)| r).collect();
        return Ok(Logs { records, cursor });
    };
    let mut records = Vec::new();
    let mut returned_bytes = 0;
    let mut full = false;
    for path in files(folder) {
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let Ok(file) = crate::open_regular_read(&path) else {
            continue;
        };
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut reader = BufReader::new(file);
        let at = prev_cursor.get(&name).copied().unwrap_or(0).min(len);
        reader
            .seek(SeekFrom::Start(at))
            .map_err(|e| e.to_string())?;
        let mut offset = at;
        let mut line = Vec::new();
        loop {
            if records.len() >= limit || full {
                break;
            }
            line.clear();
            let size = (&mut reader)
                .take(MAX_FILE + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if size == 0 || !line.ends_with(b"\n") {
                break;
            }
            if let Some((record, cost)) = parse_log_record(&line, min_rank, component) {
                if returned_bytes + cost > LOGS_MAX_BYTES && !records.is_empty() {
                    full = true;
                    break;
                }
                returned_bytes += cost;
                records.push(record);
            }
            offset += size as u64;
        }
        cursor.insert(name, offset);
    }
    records.sort_by(|a, b| a["time"].as_str().cmp(&b["time"].as_str()));
    if records.len() > limit {
        records.drain(..records.len() - limit);
    }
    Ok(Logs { records, cursor })
}

/// Snapshot is already typed/structured by the daemon; only selected manifests
/// and Isocast crash reports are opened. Never recurse into a media directory.
pub fn generate(
    params: &BugReportParams,
    snapshot: Value,
    manifest_folders: &[PathBuf],
    credentials: Vec<String>,
) -> Result<BugReport, String> {
    collect_report(params, snapshot, manifest_folders, credentials, true)
}

/// The daemon owns stream-key seeding, so a disconnected app must not export
/// historical free text (including bootstrap stderr). Keep typed launch
/// evidence and the user's description, through the normal preview/zip path.
pub fn disconnected(params: &BugReportParams) -> Result<BugReport, String> {
    if params.preview_id.is_some() {
        return from_preview(params);
    }
    let snapshot = json!({"environment":{"os":std::env::consts::OS}, "status":{"state":"engine unavailable"}, "build":{"version":env!("CARGO_PKG_VERSION"),"arch":std::env::consts::ARCH,"process":"app"}, "diagnostics":{"note":"The local engine could not be reached. Only launch markers are included; full logs and live checks need the engine."}});
    collect_report(
        params,
        snapshot,
        &[],
        [
            std::env::var("ISOCAST_STREAM_KEY")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            std::env::var("ISOCAST_WEBSOCKET_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty()),
        ]
        .into_iter()
        .flatten()
        .collect(),
        false,
    )
}

fn collect_report(
    params: &BugReportParams,
    snapshot: Value,
    manifest_folders: &[PathBuf],
    credentials: Vec<String>,
    live: bool,
) -> Result<BugReport, String> {
    check(params)?;
    let n = params.launches.unwrap_or(3);
    if !(1..=10).contains(&n) {
        return Err("params.launches: valid range: 1..10".into());
    }
    if params
        .describe
        .as_ref()
        .is_some_and(|d| d.chars().count() > 8000)
    {
        return Err("params.describe: maximum 8000 characters".into());
    }
    let plugin_logs = snapshot["plugins"]["plugins"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                p["id"].as_str()?.to_owned(),
                PathBuf::from(p["log"].as_str()?),
            ))
        })
        .take(30)
        .collect::<Vec<_>>();
    let mut redactor = Redactor::report(params.hash_paths, &snapshot["devices"], credentials);
    let mut contents = BTreeMap::new();
    let mut omitted = Vec::new();
    let all = files(&logs_folder());
    let mut counts = HashMap::<String, usize>::new();
    let mut launches = HashSet::new();
    for path in all
        .iter()
        .rev()
        .filter(|p| p.extension().is_some_and(|e| e == "run"))
    {
        // Windows byte-range locks prevent even reading an active .run file.
        // Its JSONL segments aren't locked; identify them from our filename.
        #[cfg(windows)]
        if let Some((launch, process, pid)) = marker_name(path)
            && std::fs::File::open(path)
                .and_then(|mut f| f.read(&mut [0u8; 1]))
                .is_err_and(|e| e.raw_os_error() == Some(33))
        {
            let count = counts.entry(process.into()).or_default();
            if *count < n {
                if live {
                    launches.insert(launch.into());
                } else {
                    contents.insert(
                        format!("logs/{process}-{count}.json"),
                        json!({"process":process,"pid":pid,"marker_locked":true}).to_string(),
                    );
                }
                *count += 1;
            }
            continue;
        }
        if let Ok(text) = read_bounded(path, false)
            && let Some(first) = text.lines().next()
            && let Ok(value) = serde_json::from_str::<Value>(first)
            && let (Some(process), Some(launch)) =
                (value["process"].as_str(), value["launch"].as_str())
        {
            let count = counts.entry(process.into()).or_default();
            if *count < n {
                if live {
                    launches.insert(launch.to_owned());
                } else if report_process(process) {
                    let summary = json!({"process":process,"pid":value["pid"].as_u64(),"ready_marker":text.lines().any(|l|l=="{\"ready\":true}"),"clean_exit_marker":text.lines().any(|l|l=="{\"clean\":true}")});
                    contents.insert(format!("logs/{process}-{count}.json"), summary.to_string());
                }
                *count += 1;
            }
        }
    }
    // Newest segments win the bounded collection budget; reserve room for
    // crash reports and manifests instead of filling the zip with old logs.
    // Developer mode's segments (verbose records and traces) can fill the
    // report on their own: each launch's newest ones come along, up to one
    // full segment's worth, so a newest segment left tiny by a toggle or a
    // rotation brings the one before it too (#55).
    let mut developer: HashMap<String, u64> = HashMap::new();
    let mut selected_logs = Vec::new();
    for path in all.iter().rev() {
        let name = path.file_name().unwrap().to_string_lossy();
        if !safe_entry_name(&name) || !launches.iter().any(|launch| name.starts_with(launch)) {
            continue;
        }
        if let Some(at) = name.find("-developer-") {
            let size = path.symlink_metadata().map_or(0, |m| m.len());
            let taken = developer.entry(name[..at].to_string()).or_insert(0);
            if *taken > 0 && *taken + size > MAX_DEVELOPER_PER_LAUNCH {
                omitted.push(format!(
                    "logs/{name}: older developer-mode segment omitted (isocast logs reads it)"
                ));
                continue;
            }
            *taken += size.max(1);
        }
        selected_logs.push(path);
    }
    if params.hash_paths {
        // Establish the report-wide pseudonym dictionary before redacting
        // snapshot, plugin logs, or newer prose referencing disconnected
        // devices; skip excluded developer-mode segments.
        redactor.include_devices(&snapshot);
        for path in selected_logs.iter().rev() {
            if path.extension().is_some_and(|e| e == "jsonl")
                && let Ok(text) = read_bounded(path, true)
            {
                for line in text.lines() {
                    if [
                        "\"displays\"",
                        "\"cameras\"",
                        "\"microphones\"",
                        "\"audio_outputs\"",
                        "\"windows\"",
                    ]
                    .into_iter()
                    .any(|key| line.contains(key))
                        && let Ok(value) = serde_json::from_str::<Value>(line)
                    {
                        redactor.include_devices(&value);
                    }
                }
            }
        }
    }
    let snapshot = redactor.value(&snapshot);
    contents.insert(
        "environment.json".into(),
        serde_json::to_string_pretty(&snapshot["environment"]).unwrap(),
    );
    for key in [
        "status",
        "setup",
        "library",
        "profile",
        "plugins",
        "permissions",
        "devices",
        "build",
        "diagnostics",
    ] {
        if !live && snapshot.get(key).is_none() {
            continue;
        }
        contents.insert(
            format!("{key}.json"),
            serde_json::to_string_pretty(&snapshot[key]).unwrap(),
        );
    }
    if let Some(doctor) = snapshot.get("doctor") {
        contents.insert(
            "doctor.json".into(),
            serde_json::to_string_pretty(doctor).unwrap(),
        );
    }
    for (id, path) in plugin_logs {
        if !safe_plugin_id(&id) {
            omitted.push("plugins/: skipped plugin log with invalid id".into());
            continue;
        }
        collect(
            &path,
            format!("plugins/{id}.log"),
            &mut contents,
            &mut redactor,
            &mut omitted,
        );
        let previous = path.with_extension("previous");
        if previous.symlink_metadata().is_ok_and(|m| m.is_file()) {
            collect(
                &previous,
                format!("plugins/{id}-previous.log"),
                &mut contents,
                &mut redactor,
                &mut omitted,
            );
        }
    }
    let mut manifest_folders = manifest_folders.to_vec();
    for path in selected_logs {
        let name = path.file_name().unwrap().to_string_lossy();
        let is_jsonl = path.extension().is_some_and(|e| e == "jsonl");
        if is_jsonl && contents.values().map(String::len).sum::<usize>() >= (24 << 20) {
            omitted.push(format!(
                "logs/{name}: older log segment omitted to reserve crash/manifest space"
            ));
            continue;
        }
        collect_with_manifests(
            path,
            format!("logs/{name}"),
            &mut contents,
            &mut redactor,
            &mut omitted,
            is_jsonl.then_some(&mut manifest_folders),
        );
    }
    let home = isocast_protocol::api::home_folder();
    let bootstrap = isocast_protocol::api::daemon_file("log");
    if live && bootstrap.exists() {
        collect(
            &bootstrap,
            "bootstrap.log".into(),
            &mut contents,
            &mut redactor,
            &mut omitted,
        );
    }
    let mut macos_crashes = Vec::new();
    // Isolated scratch engines must not pull unrelated host crash reports.
    if live && cfg!(target_os = "macos") && !crate::isolated() {
        macos_crashes = files(&home.join("Library/Logs/DiagnosticReports"));
        macos_crashes.extend(files(Path::new("/Library/Logs/DiagnosticReports")));
    }
    macos_crashes.sort_by_key(|p| p.symlink_metadata().ok().and_then(|m| m.modified().ok()));
    for path in macos_crashes
        .iter()
        .rev()
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            safe_entry_name(&name) && is_crash_report_name(&name)
        })
        .take(10)
    {
        collect(
            path,
            format!(
                "macos-crashes/{}-{}",
                if path.starts_with(&home) {
                    "user"
                } else {
                    "system"
                },
                path.file_name().unwrap().to_string_lossy()
            ),
            &mut contents,
            &mut redactor,
            &mut omitted,
        );
    }
    // As on macOS: the disconnected report exports no free text.
    #[cfg(target_os = "linux")]
    if live && !crate::isolated() {
        collect_coredumps(&mut contents, &mut redactor, &mut omitted);
    }
    let mut manifests = manifest_folders
        .iter()
        .flat_map(|dir| files(dir))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".session.json"))
        })
        .collect::<Vec<_>>();
    manifests.sort_by_key(|p| p.metadata().ok().and_then(|m| m.modified().ok()));
    manifests.dedup();
    for (i, path) in manifests.iter().rev().take(10).enumerate() {
        collect(
            path,
            format!("manifests/{i:02}.session.json"),
            &mut contents,
            &mut redactor,
            &mut omitted,
        );
    }
    let mut metric_lines: Vec<&str> = Vec::new();
    let mut last_metrics = Value::Null;
    let mut last_recording_metrics = Value::Null;
    let latest_abnormal = &snapshot["diagnostics"]["previous_abnormal"][0]["launch"];
    let mut last_abnormal_metrics = Value::Null;
    let mut last_panic_metrics = Value::Null;
    let last_panic = &snapshot["diagnostics"]["last_panic"];
    let mut warnings = Vec::new();
    for failure in snapshot["diagnostics"]["previous_logging_failure"]["events"]
        .as_array()
        .into_iter()
        .flatten()
    {
        warnings.push(json!({"time":failure["time"],"level":"warn","component":"logger","message":"diagnostic writes were unavailable","fields":failure}));
    }
    let mut crashes = Vec::new();
    let mut native_crashes = Vec::new();
    for (name, text) in &contents {
        if name.starts_with("macos-crashes/") && name.ends_with(".ips") {
            for value in serde_json::Deserializer::from_str(text)
                .into_iter::<Value>()
                .flatten()
            {
                if value["pid"].is_number() {
                    let mut summary = json!({"file":name,"pid":value["pid"],"process":value["procName"],"capture_time":value["captureTime"],"exception":value["exception"],"termination":value["termination"]});
                    if summary.to_string().len() > 2500 {
                        summary = json!({"file":name,"pid":value["pid"],"detail":"see native crash file"});
                    }
                    native_crashes.push(summary);
                }
            }
        }
        if name.starts_with("linux-crashes/") {
            native_crashes.push(coredump_summary(name, text));
        }
        if name.ends_with(".crash.json") {
            let mut crash =
                serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({"panic":text}));
            if crash["launch"].is_null() {
                crash["launch"] = json!(
                    name.trim_start_matches("logs/")
                        .trim_end_matches(".crash.json")
                );
            }
            crashes.push(crash);
        }
        if !name.ends_with(".jsonl") {
            continue;
        }
        for line in text.lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if value["component"] == "metrics" {
                if value["fields"]["recording"].is_object() {
                    last_recording_metrics = json!({"time":value["time"],"launch":value["launch"],"recording":value["fields"]["recording"]});
                }
                metric_lines.push(line);
                if last_metrics.is_null() || value["time"].as_str() > last_metrics["time"].as_str()
                {
                    last_metrics = value.clone();
                }
                if !latest_abnormal.is_null() && value["launch"] == *latest_abnormal {
                    last_abnormal_metrics = value.clone();
                }
                if !last_panic["launch"].is_null()
                    && value["launch"] == last_panic["launch"]
                    && value["time"].as_str() <= last_panic["time"].as_str()
                {
                    last_panic_metrics = value.clone();
                }
            }
            if matches!(value["level"].as_str(), Some("warn" | "error")) {
                warnings.push(value);
            }
        }
    }
    let used: usize = contents.values().map(String::len).sum();
    let metrics_budget = MAX_BUNDLE
        .saturating_sub(used.saturating_add(METRICS_RESERVE))
        .min(MAX_METRICS);
    let mut keep_from = metric_lines.len();
    let mut kept_bytes = 0usize;
    while keep_from > 0 {
        let need = metric_lines[keep_from - 1].len() + 1;
        if kept_bytes.saturating_add(need) > metrics_budget {
            break;
        }
        kept_bytes += need;
        keep_from -= 1;
    }
    if keep_from > 0 {
        omitted.push(format!(
            "metrics.jsonl: {keep_from} older metric row(s) omitted to stay within bundle budget (full rows remain in logs/)"
        ));
    }
    let mut metrics = String::with_capacity(kept_bytes);
    for line in &metric_lines[keep_from..] {
        metrics.push_str(line);
        metrics.push('\n');
    }
    drop(metric_lines);
    warnings.sort_by(|a, b| a["time"].as_str().cmp(&b["time"].as_str()));
    if warnings.len() > 20 {
        warnings.drain(..warnings.len() - 20);
    }
    // Cap individual triage entries, not the final JSON string: it must parse.
    for value in &mut warnings {
        if value.to_string().chars().count() > 1200 {
            let fields = &value["fields"];
            let cause = fields["response"]["error"]["message"]
                .as_str()
                .or_else(|| fields["error"].as_str())
                .or_else(|| fields["status"]["error"].as_str())
                .or_else(|| fields["report"]["errors"][0].as_str());
            *value = json!({"time":value["time"],"component":value["component"],"level":value["level"],
                "message":value["message"].as_str().unwrap_or("").chars().take(200).collect::<String>(),
                "method":fields["request"]["method"].as_str().map(|s|s.chars().take(100).collect::<String>()),
                "error":cause.map(|s|s.chars().take(600).collect::<String>()),"detail":"see logs in archive"});
        }
    }
    let abnormal_crash = (!latest_abnormal.is_null())
        .then(|| crashes.iter().find(|c| c["launch"] == *latest_abnormal))
        .flatten();
    let crash = abnormal_crash.or_else(|| last_panic.is_object().then_some(last_panic));
    let signature = |c: &Value| json!({"launch":c["launch"],"panic":c["panic"].as_str().map(|s|s.chars().take(2000).collect::<String>()),"thread":c["thread"]});
    let triage = json!({"schema":1,"versions":snapshot["build"],"hardware":snapshot["environment"]["hardware"],
        "crash_signature":crash.map(signature),
        "retained_rust_crashes":crashes.iter().rev().take(3).map(signature).collect::<Vec<_>>(),
        "native_crashes":native_crashes.iter().rev().take(3).collect::<Vec<_>>(),
        "abnormal_cause":if latest_abnormal.is_null() {Value::Null} else if abnormal_crash.is_some() {json!("Rust panic; see matching launch crash file")} else {json!("No clean-exit marker or matching Rust crash file; SIGKILL, power loss or a native crash are possible. See macos-crashes or linux-crashes and that launch's final log records.")},
        "last_error":snapshot["status"]["last_error"].as_str().map(|s|s.chars().take(2000).collect::<String>()),"last_warning_or_error":warnings.last(),
        "timeline":warnings,"previous_abnormal":snapshot["diagnostics"]["previous_abnormal"],
        "what_was_running":{"state":snapshot["status"]["state"],"scene":snapshot["status"]["scene"],"stream":snapshot["status"]["stream"]},
        "outputs":snapshot["status"]["live"],"last_recording":snapshot["status"]["last"]});
    let mut triage = triage;
    triage["machine_summary"] = json!(crate::submit::machine_summary(
        &contents["environment.json"]
    ));
    if !latest_abnormal.is_null() && !last_abnormal_metrics.is_null() {
        triage["what_was_running"] = incident_summary(&last_abnormal_metrics);
        triage["current_state"] = json!({"state":snapshot["status"]["state"],"stream":snapshot["status"]["stream"]["state"]});
    } else if !last_panic_metrics.is_null() {
        triage["what_was_running"] = incident_summary(&last_panic_metrics);
        triage["what_was_running"]["observed_at"] = json!("last sample before contained panic");
        triage["current_state"] = json!({"state":snapshot["status"]["state"],"stream":snapshot["status"]["stream"]["state"]});
    } else {
        triage["what_was_running"]["observed_at"] = json!("report time");
    }
    triage["interrupted_recordings"]=json!(snapshot["status"]["interrupted"].as_array().into_iter().flatten().take(10).map(|r|json!({"manifest":r["manifest"],"started_at":r["recording"]["started_at"],"duration_seconds":r["recording"]["duration_seconds"],"files":r["recording"]["files"].as_array().map(|v|v.iter().take(10).map(|f|json!({"path":f["path"],"source":f["source"],"duration_seconds":f["duration_seconds"],"frames":f["frames"]})).collect::<Vec<_>>())})).collect::<Vec<_>>());
    triage["logging_failures"] = snapshot["diagnostics"]["previous_logging_failure"].clone();
    if triage["what_was_running"]["stream"].to_string().len() > 4096 {
        triage["what_was_running"]["stream"] = json!({"state":snapshot["status"]["stream"]["state"],"detail":"see status.json for complete stream state"});
    }
    triage["last_logged_metrics"] = last_metrics;
    triage["last_recording_metrics"] = last_recording_metrics;
    triage["last_abnormal_metrics"] = incident_summary(&last_abnormal_metrics);
    compact_triage(&mut triage, &snapshot["status"]["state"]);
    let description = redactor.text(
        params
            .describe
            .as_deref()
            .unwrap_or("No description supplied."),
    );
    let description = description
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let guide = if live {
        "Review metrics.jsonl, logs/, status.json, manifests/ and crash reports in the report's zip."
    } else {
        "The engine was unavailable. This reduced app report includes build information and any available launch markers, not full logs or live checks."
    };
    let issue = format!(
        "# Isocast bug report\n\nState: {}. {} prior abnormal launch(es); {} recent warning/error entries.\n\n## Description\n\n{}\n\n## Agent triage\n\n```json\n{}\n```\n\n{guide} No media is included.\n",
        snapshot["status"]["state"],
        snapshot["diagnostics"]["previous_abnormal"]
            .as_array()
            .map_or(0, Vec::len),
        warnings.len(),
        description,
        serde_json::to_string(&triage).unwrap()
    );
    if issue.chars().count() >= 60000 {
        return Err(
            "issue body exceeds 60,000 characters; inspect report preview with fewer launches"
                .into(),
        );
    }
    contents.insert("ISSUE.md".into(), issue.clone());
    contents.insert("metrics.jsonl".into(), metrics);
    let redaction = json!({"policy":"credential fields/text, base64 image payloads, hidden app entries, and all HTTP/RTMP/WS/RTSP/SRT capability paths removed; serial fields omitted; home abbreviated; no environment dump or media. Text-source content and data-store values are retained unless credential-like. Default device names may contain owner names; strict mode pseudonymizes known device names/IDs/models and paths/titles with a fresh per-report HMAC key, never exported. Report credentials are seeded independently from configured Keychain accounts. Linux core dump records keep only the process, signal, time, command line, executable, size and package lines and the message, without the user id.", "hash_paths":params.hash_paths,"pseudonyms":"HMAC-SHA256 with independent random per-report key","counts":redactor.counts,"omitted":omitted});
    contents.insert(
        "REDACTION.json".into(),
        serde_json::to_string_pretty(&redaction).unwrap(),
    );
    build(params, contents, redaction)
}

/// Checks what every `bug_report` call must satisfy before collecting.
pub fn check(params: &BugReportParams) -> Result<(), String> {
    if params.submit && params.preview {
        return Err(
            "params.submit: preview first (preview: true), then submit with its preview_id".into(),
        );
    }
    if params.preview_id.is_some() && !params.submit {
        return Err("params.preview_id: only used with submit: true".into());
    }
    Ok(())
}

/// `submit` with a `preview_id`: write and send exactly that preview.
pub fn from_preview(params: &BugReportParams) -> Result<BugReport, String> {
    check(params)?;
    let id = params.preview_id.as_deref().unwrap_or_default();
    let contents = crate::preview::contents(id)?;
    let redaction = contents
        .get("REDACTION.json")
        .and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or(Value::Null);
    build(params, contents, redaction)
}

fn build(
    params: &BugReportParams,
    contents: BTreeMap<String, String>,
    redaction: Value,
) -> Result<BugReport, String> {
    let names = contents.keys().cloned().collect();
    let mut report = BugReport {
        preview_id: None,
        file_sizes: contents.iter().map(|(n, s)| (n.clone(), s.len())).collect(),
        archive: None,
        issue_body: contents.get("ISSUE.md").cloned().unwrap_or_default(),
        repository_url: ISSUE_REPOSITORY_URL.map(String::from),
        files: names,
        redaction,
        submitted: None,
        submit_error: None,
    };
    if params.preview {
        report.preview_id = Some(crate::preview::save(contents)?);
        return Ok(report);
    }
    let home = isocast_protocol::api::home_folder();
    let out = params.out.clone().unwrap_or_else(default_out);
    let out = out
        .strip_prefix("~")
        .map_or_else(|_| out.clone(), |rest| home.join(rest));
    if !out.is_absolute() {
        return Err("params.out: use an absolute path or ~/...".into());
    }
    std::fs::create_dir_all(&out).map_err(|e| format!("params.out: {e}"))?;
    let name = format!(
        "isocast-report-{}-{}.zip",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
        std::process::id()
    );
    let path = out.join(name);
    let file = private_file(&path).map_err(|e| e.to_string())?;
    let written = (|| -> Result<(), String> {
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o600);
        for (name, text) in &contents {
            archive
                .start_file(name, options)
                .map_err(|e| e.to_string())?;
            archive
                .write_all(text.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        archive
            .finish()
            .map_err(|e| e.to_string())?
            .sync_all()
            .map_err(|e| e.to_string())
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    report.archive = Some(path);
    if params.submit {
        crate::submit::send(&mut report, &contents);
    }
    Ok(report)
}

fn incident_summary(record: &Value) -> Value {
    if record.is_null() {
        return Value::Null;
    }
    let fields = &record["fields"];
    json!({"observed_at":"last sample before unclean exit","time":record["time"],"launch":record["launch"],
        "recording_active":fields["recording"].is_object(),"paused":fields["recording"]["paused"],"recording_elapsed_seconds":fields["recording"]["elapsed_seconds"],
        "outputs":fields["recording"]["files"],"stream_state":fields["stream"]["state"],"stream_elapsed_seconds":fields["stream"]["elapsed_seconds"],
        "stream_dropped_frames":fields["stream"]["dropped_frames"],"stream_audio_dropouts":fields["stream"]["audio_dropouts"],"process":fields["system"]["process"]})
}

fn compact_triage(triage: &mut Value, state: &Value) {
    if triage.to_string().chars().count() > 42000 {
        triage["last_recording"] = json!("see status.json");
        triage["outputs"] = json!("see status.json and metrics.jsonl");
        triage["hardware"] = json!("see environment.json");
        triage["last_logged_metrics"] = json!("see metrics.jsonl");
        triage["last_recording_metrics"] =
            json!("see metrics.jsonl for most recent recording counters");
        // The compact incident summary survives the first compaction pass.
    }
    if triage.to_string().chars().count() > 42000 {
        triage["interrupted_recordings"] = json!("see status.json");
        triage["logging_failures"] = json!("see diagnostics.json");
        triage["native_crashes"] = json!("see crash files in archive");
        triage["retained_rust_crashes"] = json!("see logs/*.crash.json");
        if let Some(items) = triage["timeline"].as_array_mut()
            && items.len() > 5
        {
            items.drain(..items.len() - 5);
        }
    }
    if triage.to_string().chars().count() > 42000 {
        triage["timeline"] = json!("see logs in archive");
        triage["previous_abnormal"] = json!("see diagnostics.json");
        triage["last_abnormal_metrics"] = json!("see metrics.jsonl");
        if triage["what_was_running"].to_string().len() > 4096 {
            triage["what_was_running"] = json!({"state": state, "detail": "see status.json"});
        }
    }
}

/// File-name prefixes of Isocast's own crash reports (matched lowercased).
const CRASH_PREFIXES: &[&str] = &[
    "isocastd-",
    "isocast-",
    "isocast-app-",
    "isocast-ui-",
    "isocast-rune-",
    "isocast engine-",
    "isocast engine_",
    "isocastcamera-",
    "isocastcamera_",
    "isocast_",
    "isocastd_",
];

fn is_crash_report_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    CRASH_PREFIXES.iter().any(|p| lower.starts_with(p))
}

fn safe_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

fn safe_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Isocast's executable names on Linux.
#[cfg(target_os = "linux")]
const LINUX_EXECUTABLES: &[&str] = &[
    "isocastd",
    "isocast",
    "isocast-app",
    "isocast-ui",
    "isocast-rune",
    "isocast-browser",
    "isocast-media",
    "isocast-vst2",
    "isocast-vst3",
];

/// `coredumpctl info` fields kept before `Message:`, which comes last and is
/// kept with everything after it. Other fields stay out, including the user,
/// host, machine, boot, storage and session-unit ones and any systemd adds.
#[cfg(target_os = "linux")]
const COREDUMP_FIELDS: [&str; 9] = [
    "PID",
    "TID",
    "Signal",
    "Timestamp",
    "Command Line",
    "Executable",
    "Disk Size",
    "Size on Disk",
    "Package",
];

/// This user's Isocast core dump records under `linux-crashes/`, as
/// `coredumpctl info` prints them.
#[cfg(target_os = "linux")]
fn collect_coredumps(
    contents: &mut BTreeMap<String, String>,
    redactor: &mut Redactor,
    omitted: &mut Vec<String>,
) {
    use std::time::{Duration, Instant};
    // A large journal or a stuck D-Bus call must not stall the report.
    let deadline = Instant::now() + Duration::from_secs(10);
    let limit = |most: Duration| most.min(deadline.saturating_duration_since(Instant::now()));
    let list_limit = limit(Duration::from_secs(5));
    let list = match run_until(
        "coredumpctl",
        &["list", "--no-pager", "--json=short"],
        list_limit,
    ) {
        Ran::Done(list) => list,
        Ran::Failed => {
            // Even a supported list exits 1 on an empty journal. Only note a
            // missing or unsupported tool, not an ordinary lack of crashes.
            let version = run_until("coredumpctl", &["--version"], limit(Duration::from_secs(1)));
            if let Some(reason) = coredump_tool_omission(version) {
                omitted.push(reason.into());
            }
            return;
        }
        Ran::TimedOut => {
            omitted.push(format!(
                "linux-crashes/: coredumpctl list gave no answer within {list_limit:.1?}"
            ));
            return;
        }
    };
    let Some(entries) = coredump_list(&list) else {
        return;
    };
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = u64::from(unsafe { libc::getuid() });
    for (time, pid, exe, path) in coredump_entries(&entries, uid) {
        let name = format!("linux-crashes/{time}-{pid}-{exe}.txt");
        let current: usize = contents.values().map(String::len).sum();
        // A bare PID matches records of any boot, program or user.
        let since = time / 1_000_000;
        let info_limit = limit(Duration::from_secs(2));
        if info_limit.is_zero() {
            omitted.push(format!("{name}: core dump time limit reached"));
            continue;
        }
        let info = match run_until(
            "coredumpctl",
            &[
                "info",
                "--no-pager",
                "-1",
                &format!("--since=@{since}"),
                &format!("--until=@{}", since + 1),
                &format!("COREDUMP_PID={pid}"),
                &format!("COREDUMP_UID={uid}"),
                &format!("COREDUMP_EXE={path}"),
            ],
            info_limit,
        ) {
            Ran::Done(info) => info,
            Ran::Failed => {
                omitted.push(format!("{name}: coredumpctl info failed"));
                continue;
            }
            Ran::TimedOut => {
                omitted.push(format!(
                    "{name}: coredumpctl info gave no answer within {info_limit:.1?}"
                ));
                continue;
            }
        };
        if info.len() as u64 > MAX_FILE || current.saturating_add(info.len()) > MAX_BUNDLE {
            omitted.push(format!("{name}: size/type limit"));
            continue;
        }
        contents.insert(name, coredump_text(&info, redactor));
    }
}

/// How [`run_until`] ended.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum Ran {
    /// Exited successfully, or wrote more than `MAX_FILE`: at most
    /// `MAX_FILE + 1` bytes of its stdout.
    Done(String),
    /// Couldn't start or exited unsuccessfully.
    Failed,
    /// Killed at the time limit.
    TimedOut,
}

#[cfg(target_os = "linux")]
fn coredump_tool_omission(version: Ran) -> Option<&'static str> {
    match version {
        Ran::Failed => Some("linux-crashes/: coredumpctl unavailable"),
        Ran::Done(text) if text.split_whitespace().nth(1)?.parse::<u32>().ok()? < 248 => {
            Some("linux-crashes/: coredumpctl requires systemd 248 or later")
        }
        _ => None,
    }
}

/// Runs `program`, killing it after `limit`.
#[cfg(target_os = "linux")]
fn run_until(program: &str, args: &[&str], limit: std::time::Duration) -> Ran {
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + limit;
    let Ok(mut child) = Command::new(program)
        .args(args)
        .env("SYSTEMD_COLORS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Ran::Failed;
    };
    // Read while waiting: a full pipe would hold the child until the limit.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (send, received) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stdout).take(MAX_FILE + 1).read_to_end(&mut text);
        let _ = send.send(text);
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => break None,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ran::Failed;
            }
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Ran::TimedOut;
    };
    // A subprocess can inherit stdout and keep the pipe open after the
    // command exits. Wait for the reader only within the same deadline.
    let text = match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(text) => text,
        Err(mpsc::RecvTimeoutError::Timeout) => return Ran::TimedOut,
        Err(mpsc::RecvTimeoutError::Disconnected) => return Ran::Failed,
    };
    // Output over the cap ends the command with SIGPIPE; the caller reports
    // the size limit.
    if status.success() || text.len() as u64 > MAX_FILE {
        Ran::Done(String::from_utf8_lossy(&text).into_owned())
    } else {
        Ran::Failed
    }
}

/// The entries of `coredumpctl list --json=short`. While a systemd-coredump
/// unit is still running, coredumpctl prints `-- Notice: …` after the JSON.
#[cfg(target_os = "linux")]
fn coredump_list(list: &str) -> Option<Vec<Value>> {
    match serde_json::Deserializer::from_str(list)
        .into_iter::<Value>()
        .next()?
    {
        Ok(Value::Array(entries)) => Some(entries),
        _ => None,
    }
}

/// The ten newest `coredumpctl list` entries of `uid` for
/// [`LINUX_EXECUTABLES`]: (time, pid, executable name, path).
#[cfg(target_os = "linux")]
fn coredump_entries(entries: &[Value], uid: u64) -> Vec<(u64, u64, &str, &str)> {
    let mut ours =
        entries
            .iter()
            .filter_map(|entry| {
                let path = entry["exe"].as_str()?;
                let exe = Path::new(path).file_name()?.to_str()?;
                (entry["uid"].as_u64() == Some(uid) && LINUX_EXECUTABLES.contains(&exe))
                    .then_some((entry["time"].as_u64()?, entry["pid"].as_u64()?, exe, path))
            })
            .collect::<Vec<_>>();
    ours.sort();
    ours.reverse();
    ours.truncate(10);
    ours
}

/// `coredumpctl info` output, redacted: the [`COREDUMP_FIELDS`] and the
/// message, without coredumpctl's notices, the message's UID or the
/// timestamp's age.
#[cfg(target_os = "linux")]
fn coredump_text(info: &str, redactor: &mut Redactor) -> String {
    let mut in_message = false;
    // Whether the current field is kept; its continuation lines follow it.
    let mut keep = false;
    let mut text = Vec::new();
    for line in info.lines() {
        let key = line.trim_start();
        if key.starts_with("-- Notice:") {
            continue;
        }
        if !in_message {
            if let Some((field, _)) = key.split_once(':')
                && !field.is_empty()
                && field.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
            {
                in_message = field == "Message";
                keep = in_message || COREDUMP_FIELDS.contains(&field);
            }
            if !keep {
                continue;
            }
        }
        let mut line = line.to_owned();
        if key.starts_with("Timestamp:")
            && line.ends_with(" ago)")
            && let Some(at) = line.rfind(" (")
        {
            line.truncate(at);
        } else if key.starts_with("Message:")
            && let Some(at) = line.find(" of user ")
        {
            let digits = line[at + 9..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            if digits > 0 {
                line.replace_range(at..at + 9 + digits, "");
            }
        }
        text.push(redactor.text(&line));
    }
    text.join("\n") + "\n"
}

/// A `linux-crashes/` record's triage entry. The process name comes from
/// the `PID:` line: strict mode fingerprints the `Executable:` path.
fn coredump_summary(name: &str, text: &str) -> Value {
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.trim_start().strip_prefix(key))
            .map(str::trim)
    };
    let pid_line = field("PID:").unwrap_or_default();
    let (pid, process) = match pid_line.split_once(' ') {
        Some((pid, process)) => (
            pid,
            process
                .trim()
                .strip_prefix('(')
                .and_then(|p| p.strip_suffix(')')),
        ),
        None => (pid_line, None),
    };
    json!({"file":name,"pid":pid.parse::<u64>().ok(),"process":process,"capture_time":field("Timestamp:"),"signal":field("Signal:")})
}

fn read_bounded(path: &Path, lossy: bool) -> Result<String, &'static str> {
    let file = crate::open_regular_read(path).map_err(|_| "unreadable")?;
    let len = file.metadata().map_err(|_| "unreadable")?.len();
    if len > MAX_FILE {
        return Err("size/type limit");
    }
    let mut raw = Vec::with_capacity(len as usize);
    file.take(MAX_FILE + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "unreadable")?;
    if raw.len() as u64 > MAX_FILE {
        return Err("unreadable or too large");
    }
    if lossy {
        Ok(String::from_utf8_lossy(&raw).into_owned())
    } else {
        String::from_utf8(raw).map_err(|_| "unreadable or too large")
    }
}

fn redact_file_text(
    name: &str,
    text: &str,
    redactor: &mut Redactor,
    mut manifest_folders: Option<&mut Vec<PathBuf>>,
) -> String {
    let ips = if name.ends_with(".ips") {
        serde_json::Deserializer::from_str(text)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .ok()
    } else {
        None
    };
    if let Some(values) = ips {
        values
            .iter()
            .map(|v| serde_json::to_string_pretty(&redactor.value(v)).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    } else if !name.ends_with(".jsonl")
        && !name.ends_with(".run")
        && let Ok(value) = serde_json::from_str::<Value>(text)
    {
        serde_json::to_string_pretty(&redactor.value(&value)).unwrap()
    } else {
        text.lines()
            .map(|line| match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    if let Some(folders) = manifest_folders.as_deref_mut()
                        && line.contains("folder")
                    {
                        let folder = value["fields"]["recording_report"]["folder"]
                            .as_str()
                            .or_else(|| value["fields"]["report"]["folder"].as_str());
                        if let Some(folder) = folder {
                            let folder = if let Some(rest) = folder.strip_prefix("~/") {
                                isocast_protocol::api::home_folder().join(rest)
                            } else {
                                PathBuf::from(folder)
                            };
                            if folders.len() < 20 && !folders.contains(&folder) {
                                folders.push(folder);
                            }
                        }
                    }
                    redactor.value(&value).to_string()
                }
                Err(_) => redactor.text(line),
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }
}

fn collect(
    path: &Path,
    name: String,
    contents: &mut BTreeMap<String, String>,
    redactor: &mut Redactor,
    omitted: &mut Vec<String>,
) {
    collect_with_manifests(path, name, contents, redactor, omitted, None);
}

fn collect_with_manifests(
    path: &Path,
    name: String,
    contents: &mut BTreeMap<String, String>,
    redactor: &mut Redactor,
    omitted: &mut Vec<String>,
    manifest_folders: Option<&mut Vec<PathBuf>>,
) {
    let current: usize = contents.values().map(String::len).sum();
    let Ok(meta) = path.symlink_metadata() else {
        return;
    };
    if !meta.is_file()
        || meta.len() > MAX_FILE
        || current.saturating_add(meta.len() as usize) > MAX_BUNDLE
    {
        omitted.push(format!("{name}: size/type limit"));
        return;
    }
    let lossy = name.ends_with(".jsonl") || name.ends_with(".log");
    let text = match read_bounded(path, lossy) {
        Ok(text) => text,
        Err(reason) => {
            omitted.push(format!("{name}: {reason}"));
            return;
        }
    };
    let safe = redact_file_text(&name, &text, redactor, manifest_folders);
    if current.saturating_add(safe.len()) > MAX_BUNDLE {
        omitted.push(format!("{name}: size/type limit"));
        return;
    }
    contents.insert(name, safe);
}

#[cfg(any(windows, test))]
fn marker_name(path: &Path) -> Option<(&str, &str, u32)> {
    let launch = path.file_stem()?.to_str()?;
    let mut parts = launch.splitn(3, '-');
    chrono::NaiveDateTime::parse_from_str(parts.next()?, "%Y%m%dT%H%M%S%.9fZ").ok()?;
    let pid = parts.next()?.parse::<u32>().ok()?;
    let process = parts.next()?;
    report_process(process).then_some((launch, process, pid))
}

fn report_process(process: &str) -> bool {
    matches!(
        process,
        "isocastd" | "isocast" | "isocast-ui" | "isocast-rune" | "isocast-app" | "isocast-vst3"
    )
}

/// Where a report goes when `out` isn't given: beside an isolated engine's
/// logs, else `~/Downloads/Isocast Reports`.
pub fn default_out() -> PathBuf {
    if crate::isolated() {
        logs_folder().with_extension("reports")
    } else {
        isocast_protocol::api::home_folder().join("Downloads/Isocast Reports")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn report_previews_share_unchanged_logs_and_release_them_when_idle() {
        use crate::preview;
        use isocast_protocol::diagnostics::ReportFileParams;
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let save = |issue: &str| {
            preview::save(BTreeMap::from([
                ("ISSUE.md".into(), issue.into()),
                ("logs/a.jsonl".into(), "a✓b".into()),
            ]))
            .unwrap()
        };
        let first = save("one");
        let log = Arc::downgrade(&preview::snapshot(&first).unwrap()["logs/a.jsonl"]);
        let second = save("two");
        assert_eq!(log.strong_count(), 2);
        assert_eq!(preview::contents(&first).unwrap()["ISSUE.md"], "one");
        assert_eq!(preview::contents(&second).unwrap()["ISSUE.md"], "two");

        let third = save("new");
        assert!(
            preview::contents(&first)
                .unwrap_err()
                .starts_with("params.preview_id:")
        );
        let page = preview::read(&ReportFileParams {
            preview_id: second,
            file: "logs/a.jsonl".into(),
            offset: 1,
            limit: Some(3),
        })
        .unwrap();
        assert_eq!(page.content, "✓");
        assert_eq!(page.next_offset, Some(4));

        preview::expire(Instant::now() + Duration::from_secs(300));
        assert!(log.upgrade().is_none());
        assert!(preview::contents(&third).is_err());
    }

    #[test]
    fn locked_launch_names_match_only_our_processes() {
        let file = std::path::Path::new("20261101T035454.655409600Z-6700-isocast-ui.run");
        assert_eq!(
            super::marker_name(file).map(|(_, name, pid)| (name, pid)),
            Some(("isocast-ui", 6700))
        );
        assert!(
            super::marker_name(std::path::Path::new(
                "20261101T035454.655409600Z-6700-private-app.run"
            ))
            .is_none()
        );
    }

    #[test]
    fn coredump_summary_names_the_process_from_the_pid_line() {
        let text = "           PID: 4242 (isocastd)\n        Signal: 6 (ABRT)\n     Timestamp: Sun 2026-10-18 10:20:00 CEST\n    Executable: [hmac:0f]\n";
        assert_eq!(
            super::coredump_summary("linux-crashes/1-4242-isocastd.txt", text),
            serde_json::json!({"file":"linux-crashes/1-4242-isocastd.txt","pid":4242,"process":"isocastd","capture_time":"Sun 2026-10-18 10:20:00 CEST","signal":"6 (ABRT)"})
        );
        assert_eq!(
            super::coredump_summary("linux-crashes/x.txt", "")["pid"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn crash_report_names_markers_and_plugin_ids_match_safely() {
        for ours in [
            "Isocast Engine-2026-12-23-000000.ips",
            "Isocast Engine_2026-12-23.ips",
            "isocast-rune-2026-12-23.ips",
            "isocast-vst3-2026-12-23.ips",
            "IsocastCamera-2026-12-23.ips",
            "isocastd-2026-12-23.ips",
        ] {
            assert!(super::is_crash_report_name(ours), "{ours}");
        }
        for other in [
            "Safari-2026.ips",
            "Other Isocast Engine-1.ips",
            "isocast.txt",
        ] {
            assert!(!super::is_crash_report_name(other), "{other}");
        }
        let rune = std::path::Path::new("20261223T010203.000000000Z-42-isocast-rune.run");
        assert_eq!(
            super::marker_name(rune).map(|(_, name, pid)| (name, pid)),
            Some(("isocast-rune", 42))
        );
        let vst3 = std::path::Path::new("20261223T010203.000000000Z-43-isocast-vst3.run");
        assert_eq!(
            super::marker_name(vst3).map(|(_, name, pid)| (name, pid)),
            Some(("isocast-vst3", 43))
        );
        assert!(super::safe_plugin_id("my-plugin-1"));
        assert!(!super::safe_plugin_id("../escape"));
        assert!(!super::safe_plugin_id(""));
    }

    #[test]
    fn one_line_jsonl_stays_compact_and_triage_compacts_under_limit() {
        let mut r = crate::redact::Redactor::report(false, &serde_json::Value::Null, Vec::new());
        let line = "{\"component\":\"metrics\",\"level\":\"info\",\"x\":1}\n";
        let out = super::redact_file_text("logs/a.jsonl", line, &mut r, None);
        assert_eq!(out.lines().count(), 1, "{out}");
        let pretty = super::redact_file_text("status.json", line, &mut r, None);
        assert!(pretty.lines().count() > 1, "{pretty}");

        let big = "p".repeat(6000);
        let mut triage = serde_json::json!({
            "interrupted_recordings": (0..10).map(|i| serde_json::json!({"i": i, "manifest": big})).collect::<Vec<_>>(),
            "timeline": (0..20).map(|i| serde_json::json!({"i": i, "msg": "w".repeat(1000)})).collect::<Vec<_>>(),
            "what_was_running": {"state": "idle"},
        });
        super::compact_triage(&mut triage, &serde_json::json!("idle"));
        assert!(triage.to_string().chars().count() <= 42000);
    }

    #[test]
    fn logs_folder_poll_keys_contain_and_bad_utf8_logs() {
        use std::ffi::OsStr;
        use std::path::PathBuf;
        assert_eq!(
            crate::resolve_logs_folder(None, Some(OsStr::new("/tmp/custom-logs"))),
            PathBuf::from("/tmp/custom-logs")
        );
        assert_eq!(
            crate::resolve_logs_folder(Some(OsStr::new("")), Some(OsStr::new("/tmp/custom-logs"))),
            PathBuf::from("/tmp/custom-logs")
        );
        assert_eq!(
            crate::resolve_logs_folder(
                Some(OsStr::new("/tmp/d.sock")),
                Some(OsStr::new("/tmp/custom-logs"))
            ),
            PathBuf::from("/tmp/d.logs")
        );
        assert_eq!(
            crate::resolve_logs_folder(None, Some(OsStr::new(""))),
            crate::resolve_logs_folder(None, None)
        );
        assert!(crate::poll::is_poll("hello"));
        let a = crate::poll::peer_key(&serde_json::json!({"transport":"tls","client_id":"a"}));
        let b = crate::poll::peer_key(&serde_json::json!({"transport":"tls","client_id":"b"}));
        let ws = crate::poll::peer_key(
            &serde_json::json!({"transport":"obs-websocket","peer":"127.0.0.1:9"}),
        );
        assert_ne!(a, b);
        assert_ne!(a, ws);
        let err = crate::contain::<()>("worker", || panic!("boom password=hunter2")).unwrap_err();
        assert!(!err.contains("hunter2"), "{err}");
        assert!(err.contains("[redacted]"), "{err}");
        drop(crate::Guard(false));

        let mut rand = [0u8; 8];
        getrandom::fill(&mut rand).unwrap();
        let tag: String = rand.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("isocast-diag-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"{\"time\":\"2026-12-23T00:00:01Z\",\"level\":\"info\",\"message\":\"one\"}\n",
        );
        raw.extend_from_slice(b"\xff\xfe bad utf8\n");
        raw.extend_from_slice(
            b"{\"time\":\"2026-12-23T00:00:02Z\",\"level\":\"warn\",\"message\":\"two\"}\n",
        );
        std::fs::write(dir.join("a.jsonl"), &raw).unwrap();
        #[cfg(unix)]
        {
            let target = dir.join("secret.txt");
            std::fs::write(
                &target,
                b"{\"time\":\"2026-12-23T00:00:03Z\",\"level\":\"info\",\"message\":\"sym\"}\n",
            )
            .unwrap();
            std::os::unix::fs::symlink(&target, dir.join("link.jsonl")).unwrap();
            assert!(crate::open_regular_read(&dir.join("link.jsonl")).is_err());

            struct Flaky(u8);
            impl std::io::Read for Flaky {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    self.0 += 1;
                    match self.0 {
                        1 => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                        2 => {
                            let data = b"hello token=secret\n";
                            buf[..data.len()].copy_from_slice(data);
                            Ok(data.len())
                        }
                        _ => Ok(0),
                    }
                }
            }
            let plog = dir.join("plugin.log");
            crate::output::drain_plugin_output(Flaky(0), &plog);
            assert_eq!(
                std::fs::read_to_string(&plog).unwrap(),
                "hello token=[redacted]\n"
            );
        }
        let params: isocast_protocol::diagnostics::LogsParams =
            serde_json::from_value(serde_json::json!({})).unwrap();
        let page = super::logs_in(&dir, &params).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(page.records.len(), 2);
        assert_eq!(page.records[0]["message"], "one");
        assert_eq!(page.records[1]["message"], "two");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn coredump_entries_take_only_this_users_isocast_executables() {
        let entries = serde_json::json!([
            {"time":1,"pid":10,"uid":1000,"exe":"/usr/bin/isocastd"},
            {"time":2,"pid":11,"uid":1000,"exe":"/home/u/isocast/target/debug/isocast-platform-contracts"},
            {"time":3,"pid":12,"uid":1000,"exe":"/home/u/isocast/target/debug/deps/isocast_diagnostics-0f1e2d"},
            {"time":4,"pid":13,"uid":963,"exe":"/usr/bin/isocastd"},
            {"time":5,"pid":14,"uid":1000,"exe":"/usr/bin/python3"},
            {"time":6,"pid":15,"uid":1000,"exe":"/opt/isocast/isocast-ui"},
            {"time":7,"pid":16,"uid":1000,"exe":"/usr/bin/isocast-media"},
            {"time":8,"pid":17,"uid":1000,"exe":"/usr/bin/isocast-vst2"},
            {"time":9,"pid":18,"uid":1000,"exe":"/opt/isocast/isocast-rune"},
            {"time":10,"pid":19,"uid":1000,"exe":"/usr/bin/isocast-vst3"}
        ]);
        assert_eq!(
            coredump_entries(entries.as_array().unwrap(), 1000),
            vec![
                (10, 19, "isocast-vst3", "/usr/bin/isocast-vst3"),
                (9, 18, "isocast-rune", "/opt/isocast/isocast-rune"),
                (8, 17, "isocast-vst2", "/usr/bin/isocast-vst2"),
                (7, 16, "isocast-media", "/usr/bin/isocast-media"),
                (6, 15, "isocast-ui", "/opt/isocast/isocast-ui"),
                (1, 10, "isocastd", "/usr/bin/isocastd"),
            ]
        );
        let many = (0..12)
            .map(|i| serde_json::json!({"time":i,"pid":i,"uid":1000,"exe":"/usr/bin/isocastd"}))
            .collect::<Vec<_>>();
        let newest = coredump_entries(&many, 1000);
        assert_eq!(newest.len(), 10);
        assert_eq!((newest[0].0, newest[9].0), (11, 2));
    }

    #[test]
    fn run_until_kills_a_command_at_its_limit() {
        let started = std::time::Instant::now();
        assert_eq!(
            run_until("sleep", &["5"], std::time::Duration::from_millis(100)),
            Ran::TimedOut
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(
            run_until("false", &[], std::time::Duration::from_secs(5)),
            Ran::Failed
        );
        assert_eq!(
            run_until(
                "isocast-no-such-program",
                &[],
                std::time::Duration::from_secs(5)
            ),
            Ran::Failed
        );
    }

    #[test]
    fn run_until_times_out_when_a_subprocess_keeps_stdout_open() {
        let started = std::time::Instant::now();
        assert_eq!(
            run_until(
                "sh",
                &["-c", "sleep 5 & exit 0"],
                std::time::Duration::from_millis(100),
            ),
            Ran::TimedOut
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn run_until_reads_output_larger_than_a_pipe() {
        // 1 MiB fills a 64 KiB pipe many times over; without reading while
        // waiting the command would block until the limit.
        let Ran::Done(text) = run_until(
            "sh",
            &["-c", "head -c 1048576 /dev/zero | tr '\\0' x"],
            std::time::Duration::from_secs(5),
        ) else {
            panic!("sh did not finish");
        };
        assert_eq!(text.len(), 1 << 20);
        assert!(text.bytes().all(|b| b == b'x'));
    }

    #[test]
    fn coredump_list_reads_the_json_before_a_notice() {
        let list = "[{\"time\":1,\"pid\":10,\"uid\":1000,\"exe\":\"/usr/bin/isocastd\"}]\n-- Notice: 1 systemd-coredump@.service unit is running, output may be incomplete.\n";
        let entries = coredump_list(list).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["pid"], 10);
        assert!(coredump_list("-- Notice: no JSON").is_none());
        assert!(coredump_list("{\"not\":\"a list\"}").is_none());
    }

    #[test]
    fn only_missing_or_old_coredumpctl_explains_a_failed_list() {
        assert!(coredump_tool_omission(Ran::Failed).is_some());
        for (version, omitted) in [(247, true), (248, false), (255, false)] {
            let banner = format!("systemd {version} ({version}.1)");
            assert_eq!(coredump_tool_omission(Ran::Done(banner)).is_some(), omitted);
        }
    }

    #[test]
    fn coredump_text_keeps_only_known_fields_and_the_message() {
        let info = "\
           PID: 4242 (isocastd)
           TID: 4242 (isocastd)
           UID: 1000 (mat)
      Hostname: tanner
    Machine ID: 0123abcd
       Boot ID: 4567ef01
        Signal: 6 (ABRT)
     Timestamp: Wed 2026-10-28 20:22:16 CET (6 days ago)
  Command Line: /usr/bin/isocastd --flag
    Executable: /usr/bin/isocastd
 Control Group: /user.slice/user-1000.slice
                └─app-isocast.scope
          Unit: user@1000.service
     User Unit: app.slice
         Slice: user-1000.slice
   Disk Serial: WD-0042
       Storage: /var/lib/systemd/coredump/core.isocastd.zst (present)
  Size on Disk: 1.2M
       Message: Process 4242 (isocastd) of user 1000 dumped core.

                Stack trace of thread 4242:
                #0  0x00007f23564b6551 abort (libc.so.6 + 0x26551)
                ELF object binary architecture: AMD x86-64
-- Notice: 1 systemd-coredump@.service unit is running, output may be incomplete.
";
        let text = coredump_text(info, &mut Redactor::default());
        let older = info.replace("Size on Disk:", "Disk Size:");
        assert!(coredump_text(&older, &mut Redactor::default()).contains("Disk Size: 1.2M\n"));
        for kept in [
            "PID: 4242 (isocastd)\n",
            "TID: 4242 (isocastd)\n",
            "Signal: 6 (ABRT)\n",
            "Timestamp: Wed 2026-10-28 20:22:16 CET\n",
            "Command Line: /usr/bin/isocastd --flag\n",
            "Executable: /usr/bin/isocastd\n",
            "Size on Disk: 1.2M\n",
            "Message: Process 4242 (isocastd) dumped core.\n",
            "Stack trace of thread 4242:\n",
            "#0  0x00007f23564b6551 abort (libc.so.6 + 0x26551)\n",
            "ELF object binary architecture: AMD x86-64\n",
        ] {
            assert!(text.contains(kept), "{kept:?} missing from {text}");
        }
        for private in [
            "UID:",
            "Hostname:",
            "tanner",
            "Machine ID:",
            "Boot ID:",
            "Control Group:",
            "app-isocast.scope",
            "Unit:",
            "Slice:",
            "Disk Serial",
            "WD-0042",
            "Storage:",
            "of user",
            "ago)",
            "Notice",
        ] {
            assert!(!text.contains(private), "{private} left in {text}");
        }
    }
}
