//! Chat sources: a page of Isocast's own (`chat/chat.js`) that reads the
//! channel's chat and draws it, rendered by the platform's browser machinery.
//!
//! The page and what runs in it are fixed: the channel's settings are the
//! only thing put into it, as escaped JSON. Its content policy lets it load
//! nothing but Twitch's chat socket and emote pictures, and run no script but
//! its own, so nothing a viewer writes can become more than text and emotes.
//! It is written to a private folder for as long as the source runs; messages
//! never touch the disk.
//!
//! The page posts what the engine needs to know: when to take pictures (a
//! still chat costs nothing), that it has joined, that it is trying again,
//! or why it can't work.

use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use isocast_protocol::ChatSource;

use crate::record::Lock;

/// Twitch's chat servers, over a WebSocket.
const TWITCH: &str = "wss://irc-ws.chat.twitch.tv";
/// Where Twitch keeps emotes.
const EMOTES: &str = "https://static-cdn.jtvnw.net";

/// The chat page's file, removed with its folder when dropped.
pub(crate) struct Page {
    folder: tempfile::TempDir,
}

impl Page {
    pub(crate) fn write(chat: &ChatSource) -> Result<Self> {
        let channel = chat
            .login()
            .map_err(|problem| anyhow!("channel: {problem}"))?;
        let mut folder = tempfile::Builder::new();
        folder.prefix("isocast-chat-");
        // Temporary folders are shared on some systems.
        #[cfg(unix)]
        folder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let folder = folder
            .tempdir()
            .context("making a folder for the chat's page")?;
        let page = Self { folder };
        std::fs::write(page.path(), html(chat, &channel, &socket()))
            .context("writing the chat's page")?;
        Ok(page)
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.folder.path().join("chat.html")
    }
}

/// Twitch's address, or a stand-in on this machine for tests
/// (`ISOCAST_TEST_TWITCH_CHAT=ws://127.0.0.1:PORT`; nothing else is taken).
fn socket() -> String {
    std::env::var("ISOCAST_TEST_TWITCH_CHAT")
        .ok()
        .filter(|address| {
            address
                .strip_prefix("ws://127.0.0.1:")
                .is_some_and(|port| port.parse::<u16>().is_ok())
        })
        .unwrap_or_else(|| TWITCH.into())
}

fn html(chat: &ChatSource, channel: &str, socket: &str) -> String {
    let nonce = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let settings = serde_json::json!({
        "socket": socket,
        "channel": channel,
        "text_size": chat.text_size,
        "max_messages": chat.max_messages,
        "name_colors": chat.name_colors,
        "hide_commands": chat.hide_commands,
        "align": chat.align,
    });
    // Inside a script element only `<` could end it.
    let settings = settings.to_string().replace('<', "\\u003c");
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         script-src 'nonce-{nonce:x}'; style-src 'nonce-{nonce:x}'; img-src {EMOTES}; \
         connect-src {socket}; base-uri 'none'; form-action 'none'\">\n\
         <title>Chat</title>\n<style nonce=\"{nonce:x}\">\n{css}</style>\n\
         <div id=\"chat\"></div>\n\
         <script type=\"application/json\" id=\"settings\" nonce=\"{nonce:x}\">{settings}</script>\n\
         <script nonce=\"{nonce:x}\">\n{js}</script>\n</html>\n",
        css = include_str!("chat/chat.css"),
        js = include_str!("chat/chat.js"),
    )
}

/// What the page has said, shared with the source's status.
#[derive(Default)]
pub(crate) struct Said {
    state: Lock<State>,
}

#[derive(Default)]
struct State {
    joined: bool,
    warning: Option<String>,
}

impl Said {
    /// Hear one of the page's messages. Returns why it can't work, if that
    /// is what it says.
    pub(crate) fn hear(&self, message: &str) -> Option<String> {
        let (word, rest) = message.split_once(' ').unwrap_or((message, ""));
        let rest = rest.trim();
        let mut state = self.state.lock();
        match word {
            "ready" => state.joined = true,
            "warn" => state.warning = (!rest.is_empty()).then(|| rest.to_string()),
            "fail" => return Some(rest.to_string()),
            _ => {}
        }
        None
    }

    /// Only ROOMSTATE confirms the channel. Once joined, losing the
    /// connection is a warning while the same page reconnects.
    pub(crate) fn joined(&self) -> bool {
        self.state.lock().joined
    }

    /// What isn't right with the connection.
    pub(crate) fn warning(&self) -> Option<String> {
        self.state.lock().warning.clone()
    }
}

#[cfg(test)]
mod tests;
