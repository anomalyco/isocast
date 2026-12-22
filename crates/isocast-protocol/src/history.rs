//! Version history of the setup library. Ids are opaque; pages run newest first.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryListParams {
    /// Maximum versions to return (1–2000; default 50).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Continue before this version id, exclusive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// Only this collection id; defaults to the whole library.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryVersion {
    pub id: String,
    /// UTC, RFC 3339.
    pub at: String,
    /// Client label. Only `origin` is determined by the engine.
    pub by: String,
    /// local, remote or obs-websocket.
    pub origin: String,
    pub message: String,
    /// A named checkpoint, retained indefinitely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub summary: Vec<String>,
    pub revision: u64,
    pub collection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryList {
    pub versions: Vec<HistoryVersion>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryDiffParams {
    /// Starting version id.
    pub from: String,
    /// Ending version id; omit for the live setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryChange {
    /// Lists are addressed by id, e.g. scenes[live].items[cam].rect.x.
    pub path: String,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryDiff {
    pub changes: Vec<HistoryChange>,
    pub summary: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryOnly {
    pub sources: Vec<String>,
    pub scenes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryRestoreParams {
    /// Version id in the current collection.
    pub version: String,
    /// Newest id from history_list. Refuse if anyone has added a version since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Refuse if the live revision has changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Check the result and show changes without applying them.
    #[serde(default)]
    pub dry_run: bool,
    /// Restore just these ids, including their absence in that version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<HistoryOnly>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryUndoParams {
    /// How many changes to step back in this collection. Defaults to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<usize>,
    /// Newest id from history_list. Refuse if anyone has added a version since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryRestored {
    pub applied: bool,
    pub changes: Vec<HistoryChange>,
    /// Live safeguards and any problems saving the change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// New version id, including a protected undo that only advanced history.
    /// Null for previews, ordinary no-ops or unavailable history.
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryCheckpointParams {
    /// Label for the permanent checkpoint (1–80 characters).
    pub name: String,
    /// Why this setup is worth keeping (up to 500 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryCheckpoint {
    pub version: String,
}
