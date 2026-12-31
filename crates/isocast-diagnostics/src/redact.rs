//! Redaction before persistence and again with current credentials at export.
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

pub(crate) const SENSITIVE_WORD_RE: &str =
    "(?:key|sdp|token|password|passwd|passphrase|secret|authorization|cookie|credential|streamid)";
pub(crate) const SENSITIVE_EXACT_RE: &str = "(?:apikey|accesstoken|refreshtoken|clientsecret|streamkey|privatekey|authtoken|sessiontoken|bearertoken|oauthtoken|crashreporterkey|ice-pwd|ice_pwd)";

const SENSITIVE_WORDS: &[&str] = &[
    "key",
    "sdp",
    "token",
    "password",
    "passwd",
    "passphrase",
    "secret",
    "authorization",
    "cookie",
    "credential",
    "streamid",
];

#[derive(Default)]
struct Secrets {
    values: Arc<Vec<String>>,
    pinned: Arc<Vec<String>>,
    /// `pinned` and `values` merged, deduplicated and sorted longest-first so a
    /// shorter secret can never split a longer one and expose its suffix.
    ordered: Arc<Vec<String>>,
    owners: BTreeMap<(String, String), Vec<String>>,
}
impl Secrets {
    fn rebuild_ordered(&mut self) {
        let mut ordered = Vec::with_capacity(self.pinned.len() + self.values.len());
        ordered.extend(self.pinned.iter().cloned());
        ordered.extend(self.values.iter().cloned());
        sort_longest_first(&mut ordered);
        self.ordered = Arc::new(ordered);
    }
}
static SECRETS: OnceLock<Mutex<Secrets>> = OnceLock::new();
static REVISION: AtomicU64 = AtomicU64::new(1);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);
static PINNED_COUNT: AtomicUsize = AtomicUsize::new(0);
fn registry() -> &'static Mutex<Secrets> {
    SECRETS.get_or_init(Mutex::default)
}

fn sort_longest_first(values: &mut Vec<String>) {
    values.retain(|s| !s.is_empty() && s != "[redacted]");
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
}

/// Explicit credentials never compete with inferred API values. Keep only
/// the current value and two previous values for each service/account.
/// Call only after a successful credential read/write (or for the env key).
pub fn remember_secret(service: &str, account: &str, secret: &str) {
    if secret.is_empty() || secret == "[redacted]" {
        return;
    }
    let mut state = registry().lock().unwrap_or_else(|p| p.into_inner());
    let values = state
        .owners
        .entry((service.into(), account.into()))
        .or_default();
    if values.last().is_some_and(|s| s == secret) {
        return;
    }
    values.retain(|s| s != secret);
    if values.len() == 3 {
        values.remove(0);
    }
    values.push(secret.into());
    let mut pinned = state.owners.values().flatten().cloned().collect::<Vec<_>>();
    sort_longest_first(&mut pinned);
    PINNED_COUNT.store(pinned.len(), Ordering::Relaxed);
    state.pinned = Arc::new(pinned);
    state.rebuild_ordered();
    REVISION.fetch_add(1, Ordering::Release);
    drop(state);
    crate::native::seed(secret, Some((service, account)));
}

/// Only API-learned values are bounded/evictable. Oversized structured values
/// are scrubbed in place without poisoning diagnostics or populating the cache.
pub(crate) fn learn_secret(secret: &str) {
    if !cacheable(secret) {
        return;
    }
    let mut state = registry().lock().unwrap_or_else(|p| p.into_inner());
    if state.pinned.iter().any(|s| s == secret) {
        return;
    }
    let (added, evicted) = insert(&mut state.values, secret);
    if !added {
        return;
    }
    if evicted {
        EVICTIONS.fetch_add(1, Ordering::Relaxed);
    }
    state.rebuild_ordered();
    REVISION.fetch_add(1, Ordering::Release);
    drop(state);
    crate::native::seed(secret, None);
}
fn cacheable(secret: &str) -> bool {
    !secret.is_empty() && secret.len() <= 4096 && secret != "[redacted]"
}
/// Returns `(added, evicted)`. Existing entries only move to the MRU tail.
fn insert(values: &mut Arc<Vec<String>>, secret: &str) -> (bool, bool) {
    if !cacheable(secret) {
        return (false, false);
    }
    if let Some(at) = values.iter().position(|s| s == secret) {
        if at + 1 != values.len() {
            let values = Arc::make_mut(values);
            let existing = values.remove(at);
            values.push(existing);
        }
        return (false, false);
    }
    let values = Arc::make_mut(values);
    let mut evicted = false;
    if values.len() == 512 {
        values.remove(0);
        evicted = true;
    }
    values.push(secret.into());
    (true, evicted)
}
pub fn cache_evictions() -> u64 {
    EVICTIONS.load(Ordering::Relaxed)
}
pub fn pinned_count() -> usize {
    PINNED_COUNT.load(Ordering::Relaxed)
}

#[cfg(unix)]
pub(crate) fn owner_count() -> usize {
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .owners
        .len()
}

// A reseed spans multiple bounded batches. Do not clone the entire registry
// or resume by index in a different revision (owners can sort before it).
// The visitor only queues bytes; socket I/O happens after releasing the lock.
#[cfg(unix)]
pub(crate) fn visit_seeds(
    cursor: &mut (u64, usize),
    mut enqueue: impl FnMut(&str, Option<(&str, &str)>) -> bool,
) -> bool {
    let state = registry().lock().unwrap_or_else(|p| p.into_inner());
    let revision = REVISION.load(Ordering::Relaxed);
    if cursor.0 != revision {
        *cursor = (revision, 0);
    }
    let learned = state.values.iter().map(|s| (s.as_str(), None));
    let owned = state
        .owners
        .iter()
        .flat_map(|((service, account), values)| {
            values
                .iter()
                .map(move |s| (s.as_str(), Some((service.as_str(), account.as_str()))))
        });
    for (secret, owner) in learned.chain(owned).skip(cursor.1) {
        if !enqueue(secret, owner) {
            return false;
        }
        cursor.1 += 1;
    }
    true
}

pub fn sensitive(key: &str) -> bool {
    let lower;
    let key = if key.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = key.to_ascii_lowercase();
        lower.as_str()
    } else {
        key
    };
    SENSITIVE_WORDS.contains(&key)
        || matches!(
            key,
            "apikey"
                | "accesstoken"
                | "refreshtoken"
                | "clientsecret"
                | "streamkey"
                | "privatekey"
                | "authtoken"
                | "sessiontoken"
                | "bearertoken"
                | "oauthtoken"
                | "crashreporterkey"
                | "ice-pwd"
                | "ice_pwd"
        )
        || key
            .rsplit_once(['_', '-', '.'])
            .is_some_and(|(_, tail)| SENSITIVE_WORDS.contains(&tail))
}

/// Whether a JSON object key holds an encoded image/binary payload that must
/// never be written to diagnostic logs or bug-report archives.
pub fn is_base64_payload(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() <= 6 || !bytes[bytes.len() - 6..].eq_ignore_ascii_case(b"base64") {
        return false;
    }
    let prefix = &key[..bytes.len() - 6];
    prefix.ends_with(['_', '-'])
        || matches!(
            prefix.to_ascii_lowercase().as_str(),
            "png"
                | "jpeg"
                | "jpg"
                | "webp"
                | "gif"
                | "bmp"
                | "image"
                | "frame"
                | "thumbnail"
                | "screenshot"
                | "icon"
                | "data"
        )
}

fn hmac_token_prefix_len(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("[hmac:")?;
    let hex_len = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    (hex_len == 64 && rest.as_bytes().get(64) == Some(&b']')).then_some(6 + 64 + 1)
}

fn is_hmac_token(text: &str) -> bool {
    hmac_token_prefix_len(text) == Some(text.len())
}

fn has_ascii_word_is(bytes: &[u8]) -> bool {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    bytes.windows(2).enumerate().any(|(i, w)| {
        w.eq_ignore_ascii_case(b"is")
            && (i == 0 || !is_word(bytes[i - 1]))
            && (i + 2 == bytes.len() || !is_word(bytes[i + 2]))
    })
}

#[cfg(test)]
mod sdp_tests {
    #[test]
    fn sdp_credentials_are_not_retained_in_diagnostics() {
        let input = serde_json::json!({"method":"whep_offer","params":{"sdp":"v=0\r\na=ice-pwd:example-only\r\n"}});
        let redacted = super::Redactor::default().value(&input);
        assert_eq!(redacted["params"]["sdp"], "[redacted]");
        assert_eq!(redacted["method"], "whep_offer");
    }
}

#[derive(Default)]
pub struct Redactor {
    pub hash_paths: bool,
    pub counts: BTreeMap<String, u64>,
    secrets: Arc<Vec<String>>,
    pinned: Arc<Vec<String>>,
    ordered: Arc<Vec<String>>,
    revision: u64,
    /// Report seeds are independent of the live cache and cannot be evicted
    /// by credential-shaped fields in retained logs.
    report_seeds: Vec<String>,
    salt: Option<[u8; 32]>,
    identities: Arc<Vec<String>>,
}
impl Redactor {
    pub fn report(strict: bool, devices: &Value, credentials: Vec<String>) -> Self {
        let state = registry().lock().unwrap_or_else(|p| p.into_inner());
        let mut this = Self {
            hash_paths: strict,
            revision: u64::MAX,
            report_seeds: credentials
                .into_iter()
                .filter(|s| !s.is_empty() && s != "[redacted]")
                .collect(),
            // A snapshot of this process's recent credentials; learning while
            // building the report updates only this copy.
            secrets: state.values.clone(),
            pinned: state.pinned.clone(),
            ..Default::default()
        };
        drop(state);
        this.rebuild_ordered();
        let mut identities = Vec::new();
        for list in [
            "displays",
            "cameras",
            "microphones",
            "audio_outputs",
            "windows",
        ] {
            for device in devices[list].as_array().into_iter().flatten() {
                for field in ["id", "name", "model"] {
                    if let Some(s) = device[field]
                        .as_str()
                        .filter(|s| !s.is_empty() && !is_hmac_token(s))
                    {
                        identities.push(s.to_owned());
                    }
                }
            }
        }
        sort_longest_first(&mut identities);
        this.identities = Arc::new(identities);
        this
    }
    fn rebuild_ordered(&mut self) {
        let mut ordered =
            Vec::with_capacity(self.report_seeds.len() + self.pinned.len() + self.secrets.len());
        ordered.extend(self.report_seeds.iter().cloned());
        ordered.extend(self.pinned.iter().cloned());
        ordered.extend(self.secrets.iter().cloned());
        sort_longest_first(&mut ordered);
        self.ordered = Arc::new(ordered);
    }
    fn removed(&mut self, what: &str) {
        *self.counts.entry(what.into()).or_default() += 1;
    }
    fn refresh(&mut self) {
        if self.revision == u64::MAX {
            return;
        }
        if self.revision != REVISION.load(Ordering::Acquire) {
            let state = registry().lock().unwrap_or_else(|p| p.into_inner());
            self.ordered = state.ordered.clone();
            self.revision = REVISION.load(Ordering::Relaxed);
        }
    }
    fn fingerprint(&mut self, text: &str) -> String {
        if self.salt.is_none() {
            let mut salt = [0; 32];
            if getrandom::fill(&mut salt).is_err() {
                self.removed("random source unavailable; identifier withheld");
                return "[private]".into();
            }
            self.salt = Some(salt);
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(self.salt.as_ref().unwrap())
            .expect("fixed HMAC key size");
        mac.update(text.as_bytes());
        format!("[hmac:{:x}]", mac.finalize().into_bytes())
    }
    pub fn value(&mut self, value: &Value) -> Value {
        if self.hash_paths {
            self.include_devices(value);
        }
        if self.revision == u64::MAX {
            let mut changed = false;
            learn(value, &mut |s| {
                if insert(&mut self.secrets, s).0 {
                    changed = true;
                }
            });
            if changed {
                self.rebuild_ordered();
            }
        } else {
            learn(value, &mut learn_secret);
        }
        self.refresh();
        self.scrub(value)
    }

    /// Include identities from retained inventories too, not just devices
    /// currently connected when a report is generated.
    pub fn include_devices(&mut self, value: &Value) {
        fn gather(value: &Value, out: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    for (key, value) in map {
                        if matches!(
                            key.as_str(),
                            "displays" | "cameras" | "microphones" | "audio_outputs" | "windows"
                        ) {
                            for device in value.as_array().into_iter().flatten() {
                                for field in ["id", "name", "model"] {
                                    if let Some(s) = device[field]
                                        .as_str()
                                        .filter(|s| !s.is_empty() && !is_hmac_token(s))
                                    {
                                        out.push(s.into());
                                    }
                                }
                            }
                        }
                        gather(value, out);
                    }
                }
                Value::Array(values) => {
                    for value in values {
                        gather(value, out);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        gather(value, &mut found);
        found.retain(|s| !self.identities.contains(s));
        if !found.is_empty() {
            let identities = Arc::make_mut(&mut self.identities);
            identities.extend(found);
            sort_longest_first(identities);
        }
    }
    fn scrub_hidden_apps(&mut self, value: &Value) -> Value {
        match value {
            Value::Array(apps) if apps.is_empty() => Value::Array(Vec::new()),
            Value::Array(apps) => {
                self.removed("hidden app entries");
                Value::Array(
                    apps.iter()
                        .map(|app| match app {
                            Value::Object(map) => Value::Object(
                                map.iter()
                                    .map(|(k, v)| {
                                        let masked = if self.hash_paths {
                                            let raw = v
                                                .as_str()
                                                .map_or_else(|| v.to_string(), str::to_owned);
                                            if raw.is_empty() || is_hmac_token(&raw) {
                                                raw
                                            } else {
                                                self.fingerprint(&raw)
                                            }
                                        } else {
                                            "[app omitted]".into()
                                        };
                                        (k.clone(), json!(masked))
                                    })
                                    .collect(),
                            ),
                            other if self.hash_paths => {
                                json!(self.fingerprint(&other.to_string()))
                            }
                            _ => json!("[app omitted]"),
                        })
                        .collect(),
                )
            }
            Value::Null => Value::Null,
            other => {
                self.removed("hidden app entries");
                if self.hash_paths {
                    json!(self.fingerprint(&other.to_string()))
                } else {
                    json!("[app omitted]")
                }
            }
        }
    }
    fn scrub(&mut self, value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter_map(|(key, value)| {
                        if key
                            .as_bytes()
                            .windows(6)
                            .any(|w| w.eq_ignore_ascii_case(b"serial"))
                        {
                            self.removed("serial-number fields");
                            return None;
                        }
                        let value = if sensitive(key)
                            || (key.eq_ignore_ascii_case("authentication")
                                && !value.is_boolean()
                                && !value.is_null())
                        {
                            self.removed("credential fields");
                            json!("[redacted]")
                        } else if is_base64_payload(key) && !value.is_null() {
                            self.removed("base64 image payloads");
                            json!("[image omitted]")
                        } else if key.eq_ignore_ascii_case("hidden_apps") {
                            self.scrub_hidden_apps(value)
                        } else if key.eq_ignore_ascii_case("title")
                            || key.eq_ignore_ascii_case("window_title")
                        {
                            self.removed("window titles");
                            json!(if self.hash_paths {
                                self.fingerprint(&value.to_string())
                            } else {
                                "[title omitted]".into()
                            })
                        } else {
                            self.scrub(value)
                        };
                        Some((key.clone(), value))
                    })
                    .collect(),
            ),
            Value::Array(values) => Value::Array(values.iter().map(|v| self.scrub(v)).collect()),
            Value::String(text) => json!(self.text(text)),
            other => other.clone(),
        }
    }
    /// Remove credentials (including URL capabilities) without rewriting local
    /// file paths, device identifiers or window names needed to restore a setup.
    pub fn credentials(&mut self, text: &str) -> String {
        self.redact_credentials(text.to_owned())
    }

    fn redact_credentials(&mut self, mut text: String) -> String {
        self.refresh();
        static URL: OnceLock<Regex> = OnceLock::new();
        static ASSIGN: OnceLock<Regex> = OnceLock::new();
        if !self.ordered.is_empty() {
            let ordered = self.ordered.clone();
            for secret in ordered.iter() {
                if (secret.len() >= 4 || text == *secret) && text.contains(secret.as_str()) {
                    let replaced =
                        if "[redacted]".contains(secret.as_str()) && text.contains("[redacted]") {
                            text.split("[redacted]")
                                .map(|part| part.replace(secret.as_str(), "[redacted]"))
                                .collect::<Vec<_>>()
                                .join("[redacted]")
                        } else {
                            text.replace(secret.as_str(), "[redacted]")
                        };
                    if replaced != text {
                        self.removed("known credentials");
                        text = replaced;
                    }
                }
            }
        }
        if text.contains("://") {
            let url = URL
                .get_or_init(|| Regex::new(r#"[a-zA-Z][a-zA-Z0-9+.-]*://[^\s"'<>\\]+"#).unwrap());
            if let std::borrow::Cow::Owned(scrubbed) =
                url.replace_all(&text, |c: &regex::Captures<'_>| {
                    let (scheme, rest) = c[0].split_once("://").unwrap();
                    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
                    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
                    let authority = authority.rsplit('@').next().unwrap_or(authority);
                    let private_path = matches!(
                        scheme.to_ascii_lowercase().as_str(),
                        "http"
                            | "https"
                            | "rtmp"
                            | "rtmps"
                            | "ws"
                            | "wss"
                            | "rtsp"
                            | "rtsps"
                            | "srt"
                    ) && !path.is_empty();
                    let out = format!(
                        "{scheme}://{authority}{}{}",
                        if rest.contains('/') { "/" } else { "" },
                        if private_path { "[redacted]" } else { path }
                    );
                    if out != c[0] {
                        self.removed("URL credentials, query, fragment and capability paths");
                    }
                    out
                })
            {
                text = scrubbed;
            }
        }
        if text.contains([':', '='])
            || has_ascii_word_is(text.as_bytes())
            || text
                .as_bytes()
                .windows(6)
                .any(|w| w.eq_ignore_ascii_case(b"bearer"))
        {
            let assignment = ASSIGN.get_or_init(|| {
                Regex::new(&format!(
                    r#"(?i)(\b(?:(?:[\w.-]+[_.-])?{SENSITIVE_WORD_RE}|{SENSITIVE_EXACT_RE})(?:\\?["'])?\s*(?:[:=]|\bis\b)\s*|\bBearer\s+)(?:(?:Bearer|Basic)\s+)?(?:\\"(?:\\\\\\"|\\\\|\\[^"\\]|[^"\\])*\\"|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s,;}}]+)"#
                ))
                .unwrap()
            });
            if let std::borrow::Cow::Owned(scrubbed) =
                assignment.replace_all(&text, |c: &regex::Captures<'_>| {
                    if &c[0][c[1].len()..] != "[redacted]" {
                        self.removed("credentials in text");
                    }
                    format!("{}[redacted]", &c[1])
                })
            {
                text = scrubbed;
            }
        }
        text
    }
    pub fn text(&mut self, text: &str) -> String {
        self.refresh();
        static HOME: OnceLock<Option<String>> = OnceLock::new();
        static TITLES: OnceLock<Regex> = OnceLock::new();
        static QUOTED_PATH: OnceLock<Regex> = OnceLock::new();
        static HOME_PATH: OnceLock<Regex> = OnceLock::new();
        static PATH: OnceLock<Regex> = OnceLock::new();
        static USB_ID: OnceLock<Regex> = OnceLock::new();
        static BLUETOOTH_ID: OnceLock<Regex> = OnceLock::new();
        let mut text = text.to_owned();
        if let Some(at) = text.find("; windows: ") {
            text.truncate(at);
            text.push_str("; windows: [titles omitted]");
            self.removed("window lists");
        }
        if let Some(at) = text.find("; apps: ") {
            text.truncate(at);
            text.push_str("; apps: [apps omitted]");
            self.removed("app lists");
        }
        if text.contains(" titled \"") {
            text = TITLES
                .get_or_init(|| Regex::new(r#" titled "(?:[^"\\]|\\.)*""#).unwrap())
                .replace_all(&text, |c: &regex::Captures<'_>| {
                    self.removed("window titles");
                    format!(
                        " titled {}",
                        if self.hash_paths {
                            self.fingerprint(c[0].trim_start_matches(" titled "))
                        } else {
                            "[title omitted]".into()
                        }
                    )
                })
                .into_owned();
        }
        text = self.redact_credentials(text);
        if let Some(home) = HOME.get_or_init(|| {
            isocast_protocol::api::home_folder()
                .into_os_string()
                .into_string()
                .ok()
        }) && !home.is_empty()
            && text.contains(home)
        {
            text = text.replace(home, "~");
            self.removed("home directory");
        }
        #[cfg(windows)]
        if let Some(home) = HOME
            .get()
            .and_then(Option::as_ref)
            .filter(|home| !home.is_empty())
        {
            let forward = home.replace('\\', "/");
            if text.contains(&forward) {
                text = text.replace(&forward, "~");
                self.removed("home directory");
            }
        }
        // Device IDs can contain a USB serial without a serial-number key.
        if text.starts_with("AppleUSBAudioEngine:")
            || text.starts_with("/dev/v4l/by-id/")
            || text
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case(r"\\?\usb#"))
            || text.starts_with("alsa_input.usb-")
            || text.starts_with("alsa_output.usb-")
        {
            self.removed("serial-bearing device identifiers");
            return self.fingerprint(&text);
        }
        if text.contains("AppleUSBAudioEngine:")
            || text.contains("/dev/v4l/by-id/")
            || text.contains("alsa_input.usb-")
            || text.contains("alsa_output.usb-")
            || text
                .as_bytes()
                .windows(8)
                .any(|w| w.eq_ignore_ascii_case(br"\\?\usb#"))
        {
            let usb = USB_ID.get_or_init(|| {
                Regex::new(r#"(?i)(?:AppleUSBAudioEngine:(?:[^:"'<>\r\n]+:){1,3}[^\s"'<>,;)]+|AppleUSBAudioEngine:[^\s"'<>,;)]+|/dev/v4l/by-id/[^\s"'<>,;)]+|\\\\\?\\usb#[^\s"'<>,;)]+|alsa_(?:input|output)\.usb-[^\s"'<>,;)]+)"#).unwrap()
            });
            if let std::borrow::Cow::Owned(scrubbed) =
                usb.replace_all(&text, |c: &regex::Captures<'_>| {
                    self.removed("serial-bearing device identifiers");
                    self.fingerprint(&c[0])
                })
            {
                text = scrubbed;
            }
        }
        // PipeWire node names and Core Audio UIDs can expose the Bluetooth
        // address even in ordinary diagnostics, including in error messages.
        if text.len() >= 17 && text.contains(['-', '_', ':']) {
            let id = BLUETOOTH_ID.get_or_init(|| Regex::new(r"(?i)\b(?:bluez_[a-z_]+\.)?(?:(?:[0-9a-f]{2}_){5}|(?:[0-9a-f]{2}-){5}|(?:[0-9a-f]{2}:){5})[0-9a-f]{2}(?:[.:](?:input|output|[0-9]+))?\b").unwrap());
            if let std::borrow::Cow::Owned(scrubbed) =
                id.replace_all(&text, |c: &regex::Captures<'_>| {
                    self.removed("Bluetooth device identifiers");
                    self.fingerprint(&c[0])
                })
            {
                text = scrubbed;
            }
        }
        if self.hash_paths {
            if !self.identities.is_empty() {
                if !is_hmac_token(&text) && self.identities.iter().any(|id| id == &text) {
                    self.removed("device names and IDs");
                    return self.fingerprint(&text);
                }
                text = self.replace_identities(text);
            }
            if text.starts_with('/')
                || text.starts_with("~/")
                || (cfg!(windows)
                    && (std::path::Path::new(&text).is_absolute() || text.starts_with(r"~\")))
            {
                self.removed("private paths");
                return self.fingerprint(&text);
            }
            if text.contains(['"', '\'']) {
                let quoted = QUOTED_PATH.get_or_init(|| {
                    let pattern = if cfg!(windows) {
                        r#""((?:[a-zA-Z]:[\\/]|\\\\|~[\\/]|/)[^"\r\n]+)"|'((?:[a-zA-Z]:[\\/]|\\\\|~[\\/]|/)[^'\r\n]+)'"#
                    } else {
                        r#""((?:~/|/)[^"\r\n]+)"|'((?:~/|/)[^'\r\n]+)'"#
                    };
                    Regex::new(pattern).unwrap()
                });
                if let std::borrow::Cow::Owned(scrubbed) =
                    quoted.replace_all(&text, |c: &regex::Captures<'_>| {
                        let (quote, inner) = match c.get(1) {
                            Some(m) => ('"', m.as_str()),
                            None => ('\'', &c[2]),
                        };
                        self.removed("private paths");
                        format!("{quote}{}{quote}", self.fingerprint(inner))
                    })
                {
                    text = scrubbed;
                }
            }
            if text.contains('~') {
                let home_path = HOME_PATH.get_or_init(|| {
                    let pattern = if cfg!(windows) {
                        r#"~[\\/][^"'<>:,;()\r\n]+"#
                    } else {
                        r#"~/[^"'<>:,;()\r\n]+"#
                    };
                    Regex::new(pattern).unwrap()
                });
                if let std::borrow::Cow::Owned(scrubbed) =
                    home_path.replace_all(&text, |c: &regex::Captures<'_>| {
                        let trimmed = c[0].trim_end();
                        let tail = &c[0][trimmed.len()..];
                        self.removed("private paths");
                        format!("{}{tail}", self.fingerprint(trimmed))
                    })
                {
                    text = scrubbed;
                }
            }
            if text.contains('/') || (cfg!(windows) && text.contains('\\')) {
                let path = PATH.get_or_init(|| {
                    let pattern = if cfg!(windows) {
                        r#"(?:[a-zA-Z]:[\\/]|\\\\|~[\\/]|/)[^\s"'<>]+"#
                    } else {
                        r#"(?:~/|/)[^\s"'<>]+"#
                    };
                    Regex::new(pattern).unwrap()
                });
                if let std::borrow::Cow::Owned(scrubbed) =
                    path.replace_all(&text, |c: &regex::Captures<'_>| {
                        self.removed("private paths");
                        self.fingerprint(&c[0])
                    })
                {
                    text = scrubbed;
                }
            }
        }
        text
    }

    /// Single-pass leftmost-longest replacement for device identities of at
    /// least 4 bytes, skipping existing `[hmac:...]` tokens so short or
    /// hex-like names never corrupt prose or earlier pseudonyms.
    fn replace_identities(&mut self, text: String) -> String {
        let identities = self.identities.clone();
        let mut out = String::new();
        let mut cursor = 0;
        let mut replaced = false;
        while cursor < text.len() {
            let rest = &text[cursor..];
            if let Some(tok_len) = hmac_token_prefix_len(rest) {
                if replaced {
                    out.push_str(&rest[..tok_len]);
                }
                cursor += tok_len;
                continue;
            }
            let mut best: Option<(usize, &str)> = None;
            for id in identities.iter() {
                if id.len() < 4 {
                    break;
                }
                if let Some(pos) = rest.find(id.as_str())
                    && best.is_none_or(|(bp, _)| pos < bp)
                {
                    best = Some((pos, id.as_str()));
                    if pos == 0 {
                        break;
                    }
                }
            }
            let Some((pos, id)) = best else {
                if replaced {
                    out.push_str(rest);
                }
                break;
            };
            if let Some((hpos, tok_len)) = rest
                .match_indices("[hmac:")
                .take_while(|(h, _)| *h <= pos)
                .find_map(|(h, _)| {
                    hmac_token_prefix_len(&rest[h..])
                        .filter(|len| h + len > pos)
                        .map(|len| (h, len))
                })
            {
                if replaced {
                    out.push_str(&rest[..hpos + tok_len]);
                }
                cursor += hpos + tok_len;
                continue;
            }
            if !replaced {
                out.reserve(text.len());
                out.push_str(&text[..cursor]);
                replaced = true;
            }
            out.push_str(&rest[..pos]);
            let alias = self.fingerprint(id);
            out.push_str(&alias);
            self.removed("device names and IDs");
            cursor += pos + id.len();
        }
        if replaced { out } else { text }
    }
}

#[cfg(test)]
mod device_id_tests {
    use super::*;

    #[test]
    fn hardware_identifiers_are_hidden_without_strict_mode() {
        let mut report = Redactor::report(false, &Value::Null, Vec::new());
        for id in [
            "bluez_input.AA_Bb_Cc_00_11_22.0",
            "bluez_output.aa_bb_cc_33_44_55.1",
            "AA-BB-CC-00-11-22:output",
            "aa:bb:cc:33:44:55",
            "/dev/v4l/by-id/usb-Camera-private123-video-index0",
            r"\\?\USB#VID_1234&PID_1111#Private123",
            "alsa_input.usb-Interface_PRIVATE123-00.analog-stereo",
            "alsa_output.usb-Interface_PRIVATE123-00.analog-stereo",
        ] {
            let device = report.value(&json!({"id":id}));
            let alias = device["id"].as_str().unwrap();
            assert!(alias.starts_with("[hmac:") && alias.ends_with(']'), "{id}");
            assert_eq!(report.text(id), alias);
            if id.starts_with("bluez_") || id.starts_with("AA-") {
                assert_eq!(
                    report.text(&format!("device {id} unavailable")),
                    format!("device {alias} unavailable")
                );
            }
        }
        assert_eq!(
            report.text("bluez_output.headphones"),
            "bluez_output.headphones"
        );
        let inline_usb = report.text("open /dev/v4l/by-id/usb-Cam-SN999-video-index0 failed");
        assert!(!inline_usb.contains("SN999"), "{inline_usb}");
        let inline_apple =
            report.text("mic AppleUSBAudioEngine:Vendor Inc:My Mic:SN777:1 disappeared");
        assert!(!inline_apple.contains("SN777"), "{inline_apple}");
    }

    #[test]
    fn longest_secret_wins_and_duplicate_learn_does_not_churn() {
        let mut report = Redactor::report(
            false,
            &Value::Null,
            vec!["live".into(), "live_12345_secret".into(), "redact".into()],
        );
        assert_eq!(
            report.text("key=live_12345_secret and raw live_12345_secret"),
            "key=[redacted] and raw [redacted]"
        );
        assert_eq!(
            report.text("already [redacted] ok"),
            "already [redacted] ok"
        );
        let mut cache = Arc::new(Vec::new());
        assert_eq!(insert(&mut cache, "first-secret-value"), (true, false));
        assert_eq!(insert(&mut cache, "first-secret-value"), (false, false));
        assert_eq!(insert(&mut cache, "second-secret-value"), (true, false));
        assert_eq!(insert(&mut cache, "first-secret-value"), (false, false));
        assert_eq!(cache.last().map(String::as_str), Some("first-secret-value"));
    }

    #[test]
    fn scrubs_base64_hidden_apps_app_lists_urls_and_extra_keys() {
        let mut r = Redactor::report(false, &Value::Null, Vec::new());
        let out = r.value(&json!({
            "contact_sheet": {"width": 640, "png_base64": "iVBORw0KGgoAAAANSUhEUg=="},
            "jpeg_base64": "/9j/4AAQ",
            "data_base64": "AAAA",
            "set-cookie": "sid=123",
            "proxy-authorization": "Basic abc",
            "db_passwd": "pw",
            "client-credential": "cred",
            "passphrase": "pp",
            "streamid": "sid",
            "stream_id": "main",
            "crashReporterKey": "00000000-1111-2222-3333-444444444444",
            "privateKey": "pk",
            "authentication": true,
            "nested": {"authentication": "hash-value"},
            "hidden_apps": [{"id": "com.example.private", "name": "Vault"}],
        }));
        assert_eq!(out["contact_sheet"]["png_base64"], "[image omitted]");
        assert_eq!(out["contact_sheet"]["width"], 640);
        assert_eq!(out["jpeg_base64"], "[image omitted]");
        assert_eq!(out["data_base64"], "[image omitted]");
        for field in [
            "set-cookie",
            "proxy-authorization",
            "db_passwd",
            "client-credential",
            "passphrase",
            "streamid",
            "crashReporterKey",
            "privateKey",
        ] {
            assert_eq!(out[field], "[redacted]", "{field}");
        }
        assert_eq!(out["stream_id"], "main");
        assert_eq!(out["authentication"], true);
        assert_eq!(out["nested"]["authentication"], "[redacted]");
        assert_eq!(out["hidden_apps"][0]["id"], "[app omitted]");
        assert_eq!(
            r.text("no running app matches \"X\"; apps: Finder, Vault"),
            "no running app matches \"X\"; apps: [apps omitted]"
        );
        assert_eq!(
            r.text("wss://u:p@h.example/tok?a=1"),
            "wss://h.example/[redacted]"
        );
        assert_eq!(
            r.text("rtsp://u:p@cam.local/live/1"),
            "rtsp://cam.local/[redacted]"
        );
        assert_eq!(
            r.text("srt://h.example:9000?passphrase=pw"),
            "srt://h.example:9000"
        );
        assert_eq!(r.text("key\tis\thunter2"), "key\tis\t[redacted]");
        assert_eq!(r.text("a=ice-pwd:abc+def/123"), "a=ice-pwd:[redacted]");
        assert_eq!(
            r.text(r#"{\"stream_key\": \"topsecret\"}"#),
            r#"{\"stream_key\": [redacted]}"#
        );
    }

    #[test]
    fn strict_mode_keeps_short_names_out_of_prose_and_masks_spaced_paths() {
        let devices = json!({"cameras": [{"id": "a1", "name": "hmac", "model": "Pro Cam"}]});
        let mut r = Redactor::report(true, &devices, Vec::new());
        let alias = r.text("Pro Cam");
        assert!(is_hmac_token(&alias));
        assert!(is_hmac_token(&r.text("a1")));
        assert_eq!(
            r.text(&format!("camera1 {alias} ok")),
            format!("camera1 {alias} ok")
        );
        let hidden = r.value(&json!({"hidden_apps": [{"id": "com.example.vault"}]}));
        assert!(is_hmac_token(
            hidden["hidden_apps"][0]["id"].as_str().unwrap()
        ));
        let spaced = r.text("failed to open ~/My Secret.mov: denied");
        assert!(!spaced.contains("Secret.mov"), "{spaced}");
        let quoted = r.text(r#"failed to open "/Volumes/Work/My Secret.mov""#);
        assert!(!quoted.contains("Secret.mov"), "{quoted}");
    }
}

pub fn panic_value(value: &Value) -> Value {
    if let Ok(state) = registry().try_lock() {
        let mut r = Redactor {
            ordered: state.ordered.clone(),
            revision: u64::MAX,
            ..Default::default()
        };
        drop(state);
        r.scrub(value)
    } else {
        let trace = value["backtrace"].as_str().unwrap_or("");
        let trace = isocast_protocol::api::home_folder()
            .into_os_string()
            .into_string()
            .ok()
            .filter(|s| !s.is_empty())
            .map_or_else(|| trace.into(), |home| trace.replace(&home, "~"));
        json!({"panic":"payload withheld: redactor busy","thread":value["thread_id"],"backtrace":trace,"launch":value["launch"],"sequence":value["sequence"],"time":value["time"]})
    }
}
fn learn(value: &Value, remember: &mut impl FnMut(&str)) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if sensitive(key) {
                    if let Some(s) = value.as_str().filter(|s| s.len() >= 8) {
                        remember(s);
                    }
                } else if !is_base64_payload(key) {
                    learn(value, remember);
                }
            }
        }
        Value::Array(values) => {
            for v in values {
                learn(v, remember);
            }
        }
        _ => {}
    }
}
