//! Single-writer journal. Publish and sync a private immutable object before
//! appending its index line. Compaction publishes the surviving index before
//! collecting objects, so a crash can leave extra objects but no lost links.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Days, SecondsFormat, Utc};
use isocast_diagnostics::redact::Redactor;
use isocast_protocol::history::{HistoryList, HistoryListParams, HistoryVersion};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Snapshot, document};

const LIMIT: usize = 2_000;
/// Checkpoints are never pruned, so their number is bounded instead.
const CHECKPOINTS: usize = 500;
const LOG: &str = "versions.jsonl";

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    version: HistoryVersion,
    object: String,
    #[serde(default)]
    undo: bool,
    /// Never step over edits lost during a prolonged storage outage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gap_before: bool,
}

pub(super) struct Journal {
    dir: PathBuf,
    entries: Vec<Entry>,
    /// Removed from the in-memory index; compact in batches or when idle.
    stale: usize,
    /// Complete lines already written, awaiting a group sync.
    unsynced: usize,
}

fn address(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn is_address(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if !path.try_exists()? {
        builder.recursive(true).create(path)?;
    }
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "{} must be a directory, not a file or link",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Restrict sharing without granting write access to a read-only folder.
        let mode = path.metadata()?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o700))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
use isocast_platform_macos::journal_barrier as barrier;

#[cfg(not(target_os = "macos"))]
fn barrier(file: &File) -> std::io::Result<()> {
    file.sync_all()
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    barrier(&File::open(dir)?)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn publish(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("partial");
    if tmp.try_exists()? {
        fs::remove_file(&tmp)?;
    }
    let mut file = isocast_diagnostics::private_file(&tmp)?;
    file.write_all(data)?;
    barrier(&file)?;
    drop(file);
    isocast_protocol::fs::replace(&tmp, path)?;
    sync_dir(path.parent().context("no history directory")?)
}

impl Journal {
    pub(super) fn open(dir: PathBuf) -> Result<Self> {
        private_dir(&dir)?;
        private_dir(&dir.join("objects"))?;
        let mut journal = Self {
            dir,
            entries: Vec::new(),
            stale: 0,
            unsynced: 0,
        };
        let path = journal.dir.join(LOG);
        if path.try_exists()? {
            ensure!(path.symlink_metadata()?.is_file(), "invalid history log");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = path.metadata()?.permissions().mode();
                if mode & 0o177 != 0 {
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o600))?;
                }
            }
            let mut reader = BufReader::new(File::open(&path)?);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? != 0 {
                match serde_json::from_slice::<Entry>(&line) {
                    Ok(entry) if is_address(&entry.object) && line.ends_with(b"\n") => {
                        journal.entries.push(entry);
                    }
                    _ => journal.stale += 1,
                }
                line.clear();
            }
            if journal.stale != 0 {
                isocast_diagnostics::diagnostic!("warn"; "setup history: ignored {} incomplete or invalid log entries", journal.stale);
            }
        } else {
            publish(&path, b"")?;
        }
        journal.prune(Utc::now());
        if journal.dirty() {
            journal.flush()?;
        } else {
            journal.collect();
        }
        Ok(journal)
    }

    fn find(&self, id: &str) -> Result<usize> {
        self.entries
            .iter()
            .rposition(|e| e.version.id == id)
            .with_context(|| {
                format!("version: unknown id {id:?}; use history_list for available ids")
            })
    }

    pub(super) fn list(&self, params: HistoryListParams) -> Result<HistoryList> {
        let limit = params.limit.unwrap_or(50);
        ensure!((1..=LIMIT).contains(&limit), "limit: give 1 to {LIMIT}");
        let end = match params.before {
            Some(id) => self.find(&id)?,
            None => self.entries.len(),
        };
        let mut matches = self.entries[..end].iter().rev().filter(|entry| {
            params
                .collection
                .as_ref()
                .is_none_or(|id| *id == entry.version.collection)
        });
        let versions = matches
            .by_ref()
            .take(limit)
            .map(|e| e.version.clone())
            .collect();
        Ok(HistoryList {
            versions,
            more: matches.next().is_some(),
        })
    }

    fn read(&self, entry: &Entry) -> Result<Value> {
        let data = fs::read(self.dir.join("objects").join(&entry.object))
            .with_context(|| format!("version {}: setup object unavailable", entry.version.id))?;
        ensure!(
            address(&data) == entry.object,
            "version {}: damaged setup object",
            entry.version.id
        );
        Ok(serde_json::from_slice(&data)?)
    }

    pub(super) fn document(&self, id: &str) -> Result<Value> {
        self.read(&self.entries[self.find(id)?])
    }

    /// Compare the global head, including checkpoints, after settling any
    /// pending gesture. Use the redacted descriptions already in the log.
    pub(super) fn check_expected(&self, expected: &str) -> Result<()> {
        let Some(last) = self.entries.last() else {
            anyhow::bail!("expected {expected:?}, but setup history is empty");
        };
        if last.version.id == expected {
            return Ok(());
        }
        let mut changes = self
            .entries
            .iter()
            .rev()
            .map(|e| &e.version)
            .take_while(|v| v.id != expected);
        let mut details: Vec<_> = changes
            .by_ref()
            .take(5)
            .map(|v| format!("{}: {}", v.by, v.summary.join("; ")))
            .collect();
        if changes.next().is_some() {
            details.push("more changes in history_list".into());
        }
        anyhow::bail!(
            "expected version {expected:?}, but the newest is {}. Changes since then (newest first): {}. Review history before retrying",
            last.version.id,
            details.join(" | ")
        )
    }

    pub(super) fn target(
        &self,
        collection: &str,
        id: Option<String>,
        steps: usize,
        live: &isocast_protocol::Setup,
    ) -> Result<(String, Value)> {
        let index = match id {
            Some(id) => self.find(&id)?,
            None => self.undo(collection, steps, live)?,
        };
        let entry = &self.entries[index];
        ensure!(
            entry.version.collection == collection,
            "version {} belongs to collection {:?}; switch to it first (isocast collection switch {})",
            entry.version.id,
            entry.version.collection,
            entry.version.collection
        );
        Ok((entry.version.id.clone(), self.read(entry)?))
    }

    /// Follow an undo to the version it restored *before* stepping back.
    /// Explicit restores are edits and may themselves be undone.
    fn undo(
        &self,
        collection: &str,
        steps: usize,
        live: &isocast_protocol::Setup,
    ) -> Result<usize> {
        ensure!(steps > 0, "steps: give at least 1");
        let current = |e: &Entry| e.version.collection == collection;
        let mut index = self
            .entries
            .iter()
            .rposition(current)
            .context("no history for this collection")?;
        // A missing journal entry could represent any number of edits.
        let live_object = address(&serde_json::to_vec(&document::project(live)?)?);
        ensure!(
            self.entries[index].object == live_object,
            "cannot undo: the live setup has unsaved history changes; check status before retrying"
        );
        let head = index;
        for _ in 0..steps {
            loop {
                let entry = &self.entries[index];
                if entry.undo
                    && let Some(id) = &entry.version.restored_from
                {
                    index = self.entries[..index].iter().rposition(|e| current(e) && e.version.id == *id)
                        .context("the previous undo target has expired; select a version with history_restore")?;
                    continue;
                }
                let previous = self.entries[..index].iter().rposition(current)
                    .context("no earlier setup in this collection; use history_list to see available versions")?;
                index = previous;
                if self.entries[index].object != entry.object {
                    break;
                }
            }
        }
        // A collection switch or prior undo can skip several index lines.
        ensure!(
            !self.entries[index + 1..=head].iter().any(|e| e.gap_before),
            "cannot undo across missing history; select a version with history_restore"
        );
        Ok(index)
    }

    pub(super) fn check_room_for_checkpoint(&self) -> Result<()> {
        let named = self.entries.iter().filter(|e| e.version.name.is_some());
        anyhow::ensure!(
            named.count() < CHECKPOINTS,
            "there are already {CHECKPOINTS} checkpoints, the most Isocast keeps; recent \
             versions are kept without one"
        );
        Ok(())
    }

    pub(super) fn append(&mut self, snapshot: &Snapshot) -> Result<bool> {
        // A sync can fail after the line was appended. Retry only the sync.
        if self
            .entries
            .last()
            .is_some_and(|e| e.version.id == snapshot.version.id)
        {
            self.flush()?;
            return Ok(true);
        }
        let mut version = snapshot.version.clone();
        let setup = document::project(&snapshot.setup)?;
        let bytes = serde_json::to_vec(&setup)?;
        let object = address(&bytes);
        let path = self.dir.join("objects").join(&object);
        if !fs::read(&path).is_ok_and(|current| current == bytes) {
            publish(&path, &bytes)?;
        }
        if snapshot.startup
            && self.entries.last().is_some_and(|last| {
                last.version.collection == version.collection && last.object == object
            })
        {
            return Ok(false);
        }
        let mut redactor = Redactor::default();
        version.by = redactor.credentials(&version.by);
        version.message = redactor.credentials(&version.message);
        for note in &mut version.summary {
            *note = redactor.credentials(note);
        }
        version.name = version.name.map(|s| redactor.credentials(&s));
        let previous = self
            .entries
            .iter()
            .rev()
            .find(|e| e.version.collection == version.collection);
        if let Some(name) = &version.name {
            version.summary.push(format!("Checkpoint: {name}"));
        } else if let Some(previous) = previous {
            match self.read(previous) {
                Ok(old) => version
                    .summary
                    .extend(document::compare(old, setup).summary),
                Err(error) => isocast_diagnostics::diagnostic!("warn"; "setup history: {error:#}"),
            }
        } else {
            version.summary.push(format!(
                "Initial setup: {} source{}, {} scene{}",
                snapshot.setup.sources.len(),
                if snapshot.setup.sources.len() == 1 {
                    ""
                } else {
                    "s"
                },
                snapshot.setup.scenes.len(),
                if snapshot.setup.scenes.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        }
        if version.summary.is_empty() {
            version.summary.push(if version.message.is_empty() {
                "Setup updated".into()
            } else {
                version.message.clone()
            });
        }
        let entry = Entry {
            version,
            object,
            undo: snapshot.undo,
            gap_before: snapshot.gap_before,
        };
        let mut data = serde_json::to_vec(&entry)?;
        data.push(b'\n');
        let mut log = OpenOptions::new().append(true).open(self.dir.join(LOG))?;
        let length = log.metadata()?.len();
        if let Err(error) = log.write_all(&data) {
            // Keep the next append from joining a partial line on disk full.
            log.set_len(length)?;
            return Err(error.into());
        }
        let checkpoint = entry.version.name.is_some();
        self.unsynced += 1;
        self.entries.push(entry);
        self.prune(Utc::now());
        if checkpoint || self.unsynced >= 64 {
            self.flush()?;
        }
        Ok(true)
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        let since = (now - Days::new(30)).to_rfc3339_opts(SecondsFormat::Millis, true);
        if self.entries.len() <= LIMIT && self.entries.first().is_none_or(|e| e.version.at >= since)
        {
            return;
        }
        let mut days = HashSet::new();
        let mut recent = 0;
        let mut keep = Vec::with_capacity(self.entries.len());
        for e in self.entries.iter().rev() {
            let v = &e.version;
            let newest = days.insert((&v.collection, v.at.get(..10).unwrap_or_default()));
            let pinned = v.name.is_some();
            let in_window = !pinned && recent < LIMIT && v.at >= since;
            recent += usize::from(in_window);
            keep.push(pinned || in_window || newest);
        }
        let old = self.entries.len();
        self.entries.retain(|_| keep.pop().unwrap_or(true));
        self.stale += old - self.entries.len();
    }

    pub(super) fn dirty(&self) -> bool {
        self.stale != 0 || self.unsynced != 0
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        if self.stale != 0 {
            let mut data = Vec::new();
            for entry in &self.entries {
                serde_json::to_writer(&mut data, entry)?;
                data.push(b'\n');
            }
            publish(&self.dir.join(LOG), &data)?;
            self.stale = 0;
            self.collect();
        }
        if self.unsynced != 0 {
            OpenOptions::new()
                .write(true)
                .open(self.dir.join(LOG))?
                .sync_all()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    fn collect(&self) {
        // A stale object may be held open. Retry on the next compaction or
        // startup without disabling the journal or failing a checkpoint.
        if let Err(error) = self.collect_unused() {
            isocast_diagnostics::diagnostic!("warn"; "setup history: cannot collect unused objects: {error:#}");
        }
    }

    fn collect_unused(&self) -> Result<()> {
        let used: HashSet<&str> = self.entries.iter().map(|e| e.object.as_str()).collect();
        for child in fs::read_dir(self.dir.join("objects"))? {
            let child = child?;
            let name = child.file_name();
            let Some(name) = name.to_str() else { continue };
            if (is_address(name) && !used.contains(name))
                || name.strip_suffix(".partial").is_some_and(is_address)
            {
                fs::remove_file(child.path())?;
            }
        }
        if used
            .iter()
            .any(|name| !self.dir.join("objects").join(name).is_file())
        {
            isocast_diagnostics::diagnostic!("warn"; "setup history: some version objects are missing; other versions remain available");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_keeps_recent_daily_and_named_versions_and_collects_unreferenced_objects() {
        let dir = std::env::temp_dir().join(format!(
            "isocast-history-{}",
            crate::callers::session_token(0)
        ));
        let mut journal = Journal::open(dir.clone()).unwrap();
        let now = Utc::now();
        let old = now - Days::new(31);
        let path = |data: &[u8]| dir.join("objects").join(address(data));
        for bytes in [b"1", b"2", b"3", b"4"] {
            publish(&path(bytes), bytes).unwrap();
        }
        let mut push = |at: DateTime<Utc>, data: &[u8], name: Option<String>| {
            let revision = journal.entries.len() as u64;
            journal.entries.push(Entry {
                version: HistoryVersion {
                    id: revision.to_string(),
                    at: at.to_rfc3339_opts(SecondsFormat::Millis, true),
                    name,
                    message: String::new(),
                    summary: vec![],
                    by: "cli".into(),
                    origin: "local".into(),
                    revision,
                    collection: "main".into(),
                    restored_from: None,
                },
                object: address(data),
                undo: false,
                gap_before: false,
            });
        };
        push(old, b"1", Some("Keep forever".into()));
        push(old, b"2", None);
        push(old, b"3", None);
        for _ in 0..LIMIT + 5 {
            push(now, b"4", None);
        }
        journal.prune(now);
        journal.flush().unwrap();
        let reloaded = Journal::open(dir.clone()).unwrap();
        assert_eq!(reloaded.entries.len(), LIMIT + 2);
        assert_eq!(
            reloaded.entries[0].version.name.as_deref(),
            Some("Keep forever")
        );
        assert_eq!(reloaded.entries[1].version.revision, 2);
        assert_eq!(reloaded.entries[2].version.revision, 8);
        assert!(!path(b"2").exists());
        assert_eq!(reloaded.document("0").unwrap(), 1);
        assert_eq!(reloaded.document("2").unwrap(), 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
