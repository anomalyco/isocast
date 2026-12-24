//! The pre-upload secret check, the same rules as the report service's
//! (services/report-worker/src/scan.ts): scripts/publish-snapshot.sh's secret
//! patterns, plus anything [`crate::redact::Redactor`] would have replaced
//! but did not. Findings name the rule, never the text.
use crate::redact::{SENSITIVE_EXACT_RE, SENSITIVE_WORD_RE};
use regex::Regex;
use std::sync::OnceLock;

struct Rules {
    fixed: Vec<(&'static str, Regex)>,
    field: Regex,
    assign: Regex,
    value: Regex,
    url: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| Rules {
        fixed: [
            (
                "an Apple app-specific password",
                r"(?:^|[^a-z-])[a-z]{4}-[a-z]{4}-[a-z]{4}-[a-z]{4}(?:[^a-z-]|$)",
            ),
            ("an AWS access key", r"(?:AKIA|ASIA)[0-9A-Z]{16}"),
            ("a GitHub token", r"gh[pousr]_[A-Za-z0-9]{30,}"),
            ("a GitHub token", r"github_pat_[A-Za-z0-9_]{30,}"),
            ("an API key", r"sk-[A-Za-z0-9_-]{30,}"),
            ("a Slack token", r"xox[bp]-[0-9A-Za-z-]{20,}"),
            (
                "a JSON web token",
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            ),
            ("a Twitch stream key", r"\blive_[0-9]+_[A-Za-z0-9]{16,}\b"),
            ("a private key", r"BEGIN [A-Z ]*PRIVATE KEY"),
            (
                "a stream URL with a key",
                r#"rtmps?://[^ "]*/(?:live|x|app)/[A-Za-z0-9_-]{16,}"#,
            ),
        ]
        .into_iter()
        .map(|(rule, re)| (rule, Regex::new(&format!("(?m){re}")).unwrap()))
        .collect(),
        field: Regex::new(&format!(
            r#"(?i)\\?"((?:[A-Za-z0-9]+[_.-])*{SENSITIVE_WORD_RE}|{SENSITIVE_EXACT_RE}|authentication)\\?"\s*:\s*"#
        ))
        .unwrap(),
        assign: Regex::new(&format!(
            r#"(?i)(?:\b(?:(?:[\w.-]+[_.-])?{SENSITIVE_WORD_RE}|{SENSITIVE_EXACT_RE})(?:\\?["'])?\s*(?::|=|\bis\b)\s*|\bBearer\s+)(?:(?:Bearer|Basic)\s+)?"#
        ))
        .unwrap(),
        value: Regex::new(r#"^(?:"[^"]*"|'[^']*'|[^\s,;}]+)"#).unwrap(),
        url: Regex::new(r#"(?i)(?:https?|rtmps?|wss?|rtsps?|srt)://[^\s"'<>\\]+"#).unwrap(),
    })
}

fn is_value_end(after: &str) -> bool {
    match after.as_bytes().first() {
        None => true,
        Some(b) if b.is_ascii_whitespace() => true,
        Some(b',' | b';' | b'}' | b']' | b'"' | b'\'') => true,
        Some(b'\\') => matches!(
            after.as_bytes().get(1),
            Some(b'n' | b'r' | b't' | b'"' | b'\'')
        ),
        _ => false,
    }
}

fn is_exact_redacted(rest: &str) -> bool {
    for (open, close) in [(r#"\""#, r#"\""#), ("\"", "\""), ("'", "'"), ("", "")] {
        if let Some(inner) = rest.strip_prefix(open)
            && let Some(after) = inner.strip_prefix("[redacted]")
            && let Some(tail) = after.strip_prefix(close)
        {
            return is_value_end(tail);
        }
        if !open.is_empty() && rest.starts_with(open) {
            return false;
        }
    }
    false
}

fn leaks(rest: &str, field: bool) -> bool {
    if is_exact_redacted(rest) {
        return false;
    }
    if field {
        return true;
    }
    let mut unquoted = rest;
    while let Some(next) = unquoted
        .strip_prefix(r#"\""#)
        .or_else(|| unquoted.strip_prefix(['"', '\'']))
    {
        unquoted = next;
    }
    rules().value.is_match(unquoted)
}

fn slice_after(text: &str, start: usize) -> &str {
    let mut end = (start + 256).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[start..end]
}

/// Why `text` must not be uploaded, or None.
pub fn find(text: &str) -> Option<&'static str> {
    let r = rules();
    for (rule, re) in &r.fixed {
        if re.is_match(text) {
            return Some(rule);
        }
    }
    for c in r.field.captures_iter(text) {
        let m = c.get(0).unwrap();
        let rest = slice_after(text, m.end());
        // `WebsocketSettings`/`WebsocketStatus` expose `authentication` as a bool.
        if c[1].eq_ignore_ascii_case("authentication")
            && ["true", "false", "null"]
                .into_iter()
                .any(|lit| rest.strip_prefix(lit).is_some_and(is_value_end))
        {
            continue;
        }
        let escaped = m.as_str().starts_with('\\');
        if leaks(rest, !escaped) {
            return Some("a credential field that is not redacted");
        }
    }
    for m in r.assign.find_iter(text) {
        if leaks(slice_after(text, m.end()), false) {
            return Some("a credential in text");
        }
    }
    for m in r.url.find_iter(text) {
        // A compound scheme (git+https://) keeps its repo path, never userinfo/query/fragment.
        let compound = text[..m.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
        let rest = &m.as_str()[m.as_str().find("://").unwrap() + 3..];
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.contains(['@', '?', '#']) || path.contains(['?', '#']) {
            return Some("a URL with a user name, query or fragment");
        }
        if !compound
            && !path.is_empty()
            && path.trim_end_matches([',', '.', ';', ':', ')']) != "[redacted]"
        {
            return Some("a URL with a path (capability URLs must be redacted)");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn redacted_text_passes_and_planted_secrets_do_not() {
        let clean = "{\n  \"stream_key\": \"[redacted]\",\n  \"url\": \"rtmps://live.example.com/[redacted]\",\n  \"hotkey\": \"cmd+k\"\n}\ntoken: [redacted] Bearer [redacted] see https://example.com/ and git+https://host/repo";
        assert_eq!(find(clean), None);
        for (text, rule) in [
            (
                "{\"stream_key\": \"abc\"}",
                "a credential field that is not redacted",
            ),
            ("password is hunter2", "a credential in text"),
            (
                "GET https://hooks.example.com/services/T0",
                "a URL with a path (capability URLs must be redacted)",
            ),
            (
                "https://user:pw@host",
                "a URL with a user name, query or fragment",
            ),
            (&format!("ghp_{}", "a".repeat(36)), "a GitHub token"),
            (&format!("ASIA{}", "A".repeat(16)), "an AWS access key"),
            (&format!("xoxb-{}", "1".repeat(24)), "a Slack token"),
            (
                &format!("eyJ{0}.eyJ{0}.{0}", "a".repeat(12)),
                "a JSON web token",
            ),
            (
                &format!("live_123456_{}", "aB1".repeat(8)),
                "a Twitch stream key",
            ),
            (
                r#"{"stream_key": "[redacted]_12345_secret"}"#,
                "a credential field that is not redacted",
            ),
            (
                r#"{"message": "{\"stream_key\": \"abc\"}"}"#,
                "a credential field that is not redacted",
            ),
            (
                r#"{"sdp": "v=0\r\n"}"#,
                "a credential field that is not redacted",
            ),
            (
                r#"{"authentication": "secret-hash"}"#,
                "a credential field that is not redacted",
            ),
            (
                r#"{"crashReporterKey": "00000000-1111"}"#,
                "a credential field that is not redacted",
            ),
            ("token: [redacted]tail", "a credential in text"),
            ("a=ice-pwd:example-only", "a credential in text"),
            ("srt://host:9000?passphrase=pw", "a credential in text"),
            (
                "srt://host:9000?mode=caller",
                "a URL with a user name, query or fragment",
            ),
            (
                "https://h.example/[redacted]/secret",
                "a URL with a path (capability URLs must be redacted)",
            ),
            (
                "https://h.example/[redacted]?x=1",
                "a URL with a user name, query or fragment",
            ),
            (
                "wss://u:p@h.example",
                "a URL with a user name, query or fragment",
            ),
            (
                "wss://h.example/tok",
                "a URL with a path (capability URLs must be redacted)",
            ),
            (
                "rtsp://cam.local/live",
                "a URL with a path (capability URLs must be redacted)",
            ),
            (
                "git+https://u:p@host/repo",
                "a URL with a user name, query or fragment",
            ),
        ] {
            assert_eq!(find(text), Some(rule), "{text}");
        }
        for ok in [
            r#"{"authentication": true, "stream_id": "live_1_cam", "url": "ws://127.0.0.1:4455"}"#,
            r#"{"message": "token: [redacted]\nnext", "sdp": "[redacted]"}"#,
            r#"{"message": "{\"stream_key\": [redacted]}"}"#,
            r#"{"message": "{\"stream_key\": \"[redacted]\"}"}"#,
            "wss://h.example/[redacted] rtsp://cam.local/[redacted] srt://h.example:9000 live_2026_01",
            "a=ice-pwd:[redacted] authentication is enabled",
        ] {
            assert_eq!(find(ok), None, "{ok}");
        }
        #[cfg(windows)]
        {
            let mut redactor =
                crate::redact::Redactor::report(true, &serde_json::Value::Null, vec![]);
            for path in [
                r"C:\Users\runner\Private Talk\take.mov",
                "C:/Users/runner/take.mov",
                r"\\server\share\Private Talk\take.mov",
                r"~\Private Talk\take.mov",
            ] {
                let redacted = redactor.text(path);
                assert!(!redacted.contains("take.mov"), "{redacted}");
                assert!(!redacted.contains("Private Talk"), "{redacted}");
            }
            let text = redactor.text(r"failed to open C:\recordings\take.mov");
            assert!(!text.contains("take.mov"), "{text}");
            let home = isocast_protocol::api::home_folder()
                .to_string_lossy()
                .into_owned();
            if !home.is_empty() {
                let mut redactor = crate::redact::Redactor::default();
                assert_eq!(redactor.text(&home), "~");
                assert_eq!(redactor.text(&home.replace('\\', "/")), "~");
            }
        }
    }
}
