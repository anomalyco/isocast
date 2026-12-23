//! Private live chat for readers. Independent of the chat video source.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ChatSettings")]
pub struct Settings {
    /// Up to eight public Twitch channels.
    #[serde(default)]
    #[schemars(length(max = 8))]
    pub channels: Vec<Channel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ChatChannel")]
pub struct Channel {
    /// twitch
    pub site: String,
    /// Twitch login, without the #.
    pub channel: String,
}

impl Settings {
    pub fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    pub(crate) fn check(&self, issues: &mut crate::Issues) {
        if self.channels.len() > 8 {
            issues.add("chat.channels", "at most 8 channels");
        }
        let mut seen = std::collections::HashSet::new();
        for (i, channel) in self.channels.iter().enumerate() {
            if channel.site != "twitch" {
                issues.add(format!("chat.channels[{i}].site"), "choose twitch");
            }
            let name = &channel.channel;
            let field = format!("chat.channels[{i}].channel");
            if name.is_empty()
                || name.len() > 25
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                issues.add(
                    field,
                    "give a Twitch login: 1 to 25 letters, digits or underscores",
                );
            } else if !seen.insert(name.to_ascii_lowercase()) {
                issues.add(field, "list each channel just once");
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ChatReadParams")]
pub struct ReadParams {
    /// Previous `next`. Omit for the newest entries.
    pub after: Option<u64>,
    /// Maximum entries, 1 to 1000 (default 100).
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<usize>,
    /// Wait for new entries for up to 30 seconds (default 0).
    #[serde(default)]
    #[schemars(range(min = 0, max = 30))]
    pub wait_seconds: f64,
    /// Sites to include. Empty means all. Available: twitch.
    #[serde(default)]
    pub sites: Vec<String>,
    /// Include text and emote pieces for drawing.
    #[serde(default)]
    pub parts: bool,
}

impl ReadParams {
    pub fn check(&self) -> Result<(), &'static str> {
        if !(1..=1000).contains(&self.limit.unwrap_or(100)) {
            return Err("limit: give 1 to 1000");
        }
        if !(0.0..=30.0).contains(&self.wait_seconds) {
            return Err("wait_seconds: give 0 to 30");
        }
        if self.sites.iter().any(|site| site != "twitch") {
            return Err("sites: choose twitch or leave empty for all");
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatRead")]
pub struct Read {
    pub note: String,
    /// Pass as `after` on the next read.
    pub next: u64,
    /// More entries match than fit in this reply.
    pub more: bool,
    /// The cursor predates the retained feed or belongs to another engine.
    pub missed: bool,
    pub sites: Vec<SiteStatus>,
    pub entries: Vec<Entry>,
}

/// Bounded feed storage and connection state. No viewer content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatStatus")]
pub struct Status {
    pub sites: Vec<SiteStatus>,
    pub entries: usize,
    /// Retained entries, metadata and ring slots, in bytes.
    pub bytes: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatSiteStatus")]
pub struct SiteStatus {
    pub site: String,
    pub channel: String,
    pub state: SiteState,
    pub messages_per_second: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ChatSiteState")]
pub enum SiteState {
    Idle,
    Connecting,
    Reading,
    Retrying,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatEntry")]
pub struct Entry {
    pub seq: u64,
    pub site: String,
    pub channel: String,
    #[serde(flatten)]
    pub item: Item,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    Message(Box<Message>),
    Removed(Removed),
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatMessage")]
pub struct Message {
    pub id: String,
    pub at: String,
    pub author: Author,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Reply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_from: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatAuthor")]
pub struct Author {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub badges: Vec<String>,
    pub roles: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatReply")]
pub struct Reply {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(rename = "ChatPart")]
pub enum Part {
    Text { text: String },
    Emote { emote: String, url: String },
}

/// Drop matching older messages from this site and channel.
#[derive(Clone, Default, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ChatRemoved")]
pub struct Removed {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    pub why: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_bad_channels_at_the_configuration_field() {
        for (site, channel, suffix) in [
            ("elsewhere", "test", "site"),
            ("twitch", "One", "channel"),
            ("twitch", "bad\r\nJOIN #two", "channel"),
            ("twitch", "not.a.login", "channel"),
            ("twitch", "", "channel"),
            ("twitch", "abcdefghijklmnopqrstuvwxyz", "channel"),
        ] {
            let mut issues = crate::Issues::default();
            Settings {
                channels: vec![
                    Channel {
                        site: "twitch".into(),
                        channel: "one".into(),
                    },
                    Channel {
                        site: site.into(),
                        channel: channel.into(),
                    },
                ],
            }
            .check(&mut issues);
            assert_eq!(issues.0[0].path, format!("chat.channels[1].{suffix}"));
        }
    }
}
