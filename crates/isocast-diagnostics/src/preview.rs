//! Short-lived redacted snapshots. A file read never touches an arbitrary path.
use isocast_protocol::diagnostics::{ReportFile, ReportFileParams};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MAX_PREVIEWS: usize = 2;
const MAX_BYTES: usize = 64 << 20;
const IDLE: Duration = Duration::from_secs(300);

type Files = BTreeMap<String, Arc<str>>;
struct Preview {
    id: String,
    expires: Instant,
    files: Arc<Files>,
}

static PREVIEWS: Mutex<Vec<Preview>> = Mutex::new(Vec::new());

fn previews() -> MutexGuard<'static, Vec<Preview>> {
    PREVIEWS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Maintenance releases idle snapshots even if nobody requests another report.
pub(super) fn expire(now: Instant) {
    previews().retain(|p| p.expires > now);
}

pub fn save(files: BTreeMap<String, String>) -> Result<String, String> {
    if files.values().map(String::len).sum::<usize>() > MAX_BYTES {
        return Err("preview exceeds 64 MiB; request fewer launches".into());
    }
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let id = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut cache = previews();
    let now = Instant::now();
    cache.retain(|p| p.expires > now);
    while cache.len() >= MAX_PREVIEWS {
        cache.remove(0);
    }
    // Rotated logs often account for most of both previews. Share only exact
    // redacted matches; Arc<str> also drops the spare capacity of log buffers.
    let previous = cache.last();
    let files = files
        .into_iter()
        .map(|(name, text)| {
            let body = previous
                .and_then(|p| p.files.get(&name))
                .filter(|old| old.as_ref() == text.as_str())
                .cloned()
                .unwrap_or_else(|| Arc::from(text));
            (name, body)
        })
        .collect();
    cache.push(Preview {
        id: id.clone(),
        expires: Instant::now() + IDLE,
        files: Arc::new(files),
    });
    Ok(id)
}

pub(super) fn snapshot(id: &str) -> Result<Arc<Files>, String> {
    let mut cache = previews();
    let now = Instant::now();
    let p = cache
        .iter_mut()
        .find(|p| p.id == id && p.expires > now)
        .ok_or("params.preview_id: expired or unknown; create a new bug_report preview")?;
    p.expires = now + IDLE;
    Ok(Arc::clone(&p.files))
}

/// A preview's files, exactly as shown, to write and send.
pub fn contents(id: &str) -> Result<BTreeMap<String, String>, String> {
    Ok(snapshot(id)?
        .iter()
        .map(|(name, body)| (name.clone(), body.to_string()))
        .collect())
}

pub fn read(params: &ReportFileParams) -> Result<ReportFile, String> {
    let limit = params.limit.unwrap_or(4096);
    if !(1..=16384).contains(&limit) {
        return Err("params.limit: valid range 1..16384 bytes".into());
    }
    let files = snapshot(&params.preview_id)?;
    let text = files
        .get(&params.file)
        .ok_or("params.file: choose a name from the preview file index")?;
    if params.offset > text.len() || !text.is_char_boundary(params.offset) {
        return Err("params.offset: must be a UTF-8 byte boundary within this file".into());
    }
    let mut end = params.offset.saturating_add(limit).min(text.len());
    while end > params.offset && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == params.offset && end < text.len() {
        return Err("params.limit: too small for the next UTF-8 character".into());
    }
    Ok(ReportFile {
        file: params.file.clone(),
        content: text[params.offset..end].to_owned(),
        next_offset: (end < text.len()).then_some(end),
        total_bytes: text.len(),
    })
}
