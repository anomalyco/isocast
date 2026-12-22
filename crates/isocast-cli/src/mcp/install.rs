//! `isocast mcp install opencode|claude|cursor|codex [--print] [--no-skill]`
//! and `isocast mcp uninstall`.
//!
//! Writes (or prints) the Isocast MCP server config entry with the absolute
//! path of this `isocast` binary, preserving all comments, trailing commas,
//! formatting, and unrelated keys in JSON, JSONC, and TOML files. For clients
//! that have skills it adds the scene design guide as one, and only ever
//! replaces or removes a skill file it wrote and nobody changed.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde_json::{Value, json};

/// Supported MCP clients for `isocast mcp install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpClient {
    Opencode,
    Claude,
    Cursor,
    Codex,
}

impl McpClient {
    pub fn label(self) -> &'static str {
        match self {
            Self::Opencode => "OpenCode",
            Self::Claude => "Claude Code",
            Self::Cursor => "Cursor",
            Self::Codex => "Codex",
        }
    }
}

/// Outcome of an install or `--print` run.
#[derive(Debug, Clone)]
pub struct InstallOutcome {
    pub client: McpClient,
    pub path: PathBuf,
    pub snippet: String,
    #[cfg_attr(not(test), expect(dead_code))]
    pub written: bool,
    /// The skill, for a client that has them.
    pub skill: Option<Skill>,
}

/// What became of the skill file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skill {
    Written(PathBuf),
    /// Somebody's own or changed file is there, so it stays as it is.
    Kept(PathBuf),
    Removed(PathBuf),
}

/// Outcome of an uninstall.
#[derive(Debug, Clone)]
pub struct UninstallOutcome {
    pub client: McpClient,
    pub path: PathBuf,
    /// The entry was there, and isn't any more.
    pub removed: bool,
    pub skill: Option<Skill>,
}

/// Resolve the current `isocast` binary's absolute canonical path.
pub fn current_binary_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("could not locate the running isocast binary")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// The real user's folders.
struct Folders {
    home: PathBuf,
    xdg_config: Option<PathBuf>,
    codex_home: Option<PathBuf>,
}

impl Folders {
    fn new() -> Self {
        let folder = |name| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            home: isocast_protocol::api::home_folder(),
            xdg_config: folder("XDG_CONFIG_HOME").filter(|p| p.is_absolute()),
            codex_home: folder("CODEX_HOME"),
        }
    }
}

/// Run `isocast mcp install` against the real user home directory (or print
/// only when `print_only` is true), with the skill if `skill`.
pub fn run(client: McpClient, print_only: bool, skill: bool) -> Result<InstallOutcome> {
    let binary = current_binary_path()?;
    let folders = Folders::new();
    let mut outcome = install_in(
        client,
        &binary,
        &folders.home,
        folders.xdg_config.as_deref(),
        folders.codex_home.as_deref(),
        print_only,
    )?;
    if skill && !print_only {
        outcome.skill = skill_path(client, &folders.home, folders.xdg_config.as_deref())
            .map(|path| write_skill(&path))
            .transpose()?;
    }
    Ok(outcome)
}

/// Run `isocast mcp uninstall` against the real user home directory.
pub fn uninstall(client: McpClient) -> Result<UninstallOutcome> {
    let folders = Folders::new();
    uninstall_in(
        client,
        &folders.home,
        folders.xdg_config.as_deref(),
        folders.codex_home.as_deref(),
    )
}

pub fn uninstall_in(
    client: McpClient,
    home: &Path,
    xdg_config: Option<&Path>,
    codex_home: Option<&Path>,
) -> Result<UninstallOutcome> {
    let path = config_path(client, home, xdg_config, codex_home);
    let rest = match read_if_there(&path)? {
        None => None,
        Some(text) => match client {
            McpClient::Opencode => remove_json_nested(&text, "mcp", "isocast", true)?,
            McpClient::Claude | McpClient::Cursor => {
                remove_json_nested(&text, "mcpServers", "isocast", false)?
            }
            McpClient::Codex => remove_codex_toml(&text)?,
        },
    };
    if let Some(rest) = &rest {
        write_atomic(&path, rest)?;
    }
    Ok(UninstallOutcome {
        client,
        path,
        removed: rest.is_some(),
        skill: match skill_path(client, home, xdg_config) {
            Some(path) => remove_skill(&path)?,
            None => None,
        },
    })
}

fn read_if_there(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("could not read {}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// The scene design skill
// ---------------------------------------------------------------------------

const SKILL: &str = "isocast-scenes";
const SKILL_ABOUT: &str = "Rules for building or changing Isocast scenes so they look designed, not \
    generated. Read it before making or editing any scene in Isocast: a starting soon or be right \
    back screen, a lower third or name plate, a camera, screen or chat layout, an overlay, or a \
    vertical (TikTok, Shorts, Reels) layout, even when nobody says how it should look.";
const SKILL_MARK: &str = "<!-- Written by `isocast mcp install`; `isocast mcp uninstall` removes it \
    unless you change it. ";

/// Where `client` looks for the skill, if it has skills.
fn skill_path(client: McpClient, home: &Path, xdg_config: Option<&Path>) -> Option<PathBuf> {
    let folder = match client {
        McpClient::Opencode => xdg_config
            .map_or_else(|| home.join(".config"), Path::to_path_buf)
            .join("opencode"),
        McpClient::Claude => home.join(".claude"),
        McpClient::Cursor | McpClient::Codex => return None,
    };
    Some(folder.join("skills").join(SKILL).join("SKILL.md"))
}

fn skill_text() -> String {
    let head = format!("---\nname: {SKILL}\ndescription: >-\n  {SKILL_ABOUT}\n---\n\n");
    let body = format!("\n{}", super::guide::SCENE_DESIGN);
    let mark = fingerprint(&[&head, &body]);
    format!("{head}{SKILL_MARK}{mark} -->\n{body}")
}

/// Whether `text` is a skill file this wrote (any version of it) and nobody
/// has changed since.
fn untouched(text: &str) -> bool {
    let Some((head, rest)) = text.split_once(SKILL_MARK) else {
        return false;
    };
    rest.split_once(" -->\n")
        .is_some_and(|(mark, body)| mark == fingerprint(&[head, body]))
}

/// FNV-1a: it only has to notice an edit.
fn fingerprint(parts: &[&str]) -> String {
    let bytes = parts.iter().flat_map(|part| part.bytes());
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn write_skill(path: &Path) -> Result<Skill> {
    if read_if_there(path)?.is_some_and(|text| !untouched(&text)) {
        return Ok(Skill::Kept(path.to_path_buf()));
    }
    write_atomic(path, &skill_text())?;
    Ok(Skill::Written(path.to_path_buf()))
}

fn remove_skill(path: &Path) -> Result<Option<Skill>> {
    let Some(text) = read_if_there(path)? else {
        return Ok(None);
    };
    if !untouched(&text) {
        return Ok(Some(Skill::Kept(path.to_path_buf())));
    }
    std::fs::remove_file(path).with_context(|| format!("could not remove {}", path.display()))?;
    // Its folder too, unless there is something else in it.
    if let Some(folder) = path.parent() {
        let _ = std::fs::remove_dir(folder);
    }
    Ok(Some(Skill::Removed(path.to_path_buf())))
}

/// Testable core: resolves config path relative to `home` (and optional
/// `xdg_config` / `codex_home`), updates or prints the config entry without
/// touching unrelated content or comments.
pub fn install_in(
    client: McpClient,
    binary: &Path,
    home: &Path,
    xdg_config: Option<&Path>,
    codex_home: Option<&Path>,
    print_only: bool,
) -> Result<InstallOutcome> {
    let binary_str = binary.to_string_lossy().into_owned();
    let path = config_path(client, home, xdg_config, codex_home);
    let snippet = format_snippet(client, &binary_str);

    if print_only {
        return Ok(InstallOutcome {
            client,
            path,
            snippet,
            written: false,
            skill: None,
        });
    }

    let existing = read_if_there(&path)?;

    let updated = match client {
        McpClient::Opencode => {
            let entry = opencode_entry(&binary_str);
            upsert_json_nested(existing.as_deref(), "mcp", "isocast", &entry, true)?
        }
        McpClient::Claude | McpClient::Cursor => {
            let entry = stdio_entry(&binary_str);
            upsert_json_nested(existing.as_deref(), "mcpServers", "isocast", &entry, false)?
        }
        McpClient::Codex => upsert_codex_toml(existing.as_deref(), &binary_str)?,
    };

    write_atomic(&path, &updated)?;
    Ok(InstallOutcome {
        client,
        path,
        snippet,
        written: true,
        skill: None,
    })
}

pub fn config_path(
    client: McpClient,
    home: &Path,
    xdg_config: Option<&Path>,
    codex_home: Option<&Path>,
) -> PathBuf {
    match client {
        McpClient::Opencode => {
            let dir = match xdg_config {
                Some(xdg) => xdg.join("opencode"),
                None => home.join(".config").join("opencode"),
            };
            let jsonc = dir.join("opencode.jsonc");
            if jsonc.exists() {
                jsonc
            } else {
                dir.join("opencode.json")
            }
        }
        McpClient::Claude => home.join(".claude.json"),
        McpClient::Cursor => home.join(".cursor").join("mcp.json"),
        McpClient::Codex => match codex_home {
            Some(dir) => dir.join("config.toml"),
            None => home.join(".codex").join("config.toml"),
        },
    }
}

fn opencode_entry(binary: &str) -> Value {
    json!({
        "type": "local",
        "command": [binary, "mcp"],
        "enabled": true
    })
}

fn stdio_entry(binary: &str) -> Value {
    json!({
        "type": "stdio",
        "command": binary,
        "args": ["mcp"]
    })
}

fn format_snippet(client: McpClient, binary: &str) -> String {
    match client {
        McpClient::Opencode => {
            let doc = json!({ "mcp": { "isocast": opencode_entry(binary) } });
            serde_json::to_string_pretty(&doc).expect("valid json")
        }
        McpClient::Claude | McpClient::Cursor => {
            let doc = json!({ "mcpServers": { "isocast": stdio_entry(binary) } });
            serde_json::to_string_pretty(&doc).expect("valid json")
        }
        McpClient::Codex => {
            format!(
                "[mcp_servers.isocast]\ncommand = {}\nargs = [\"mcp\"]",
                toml_quote(binary)
            )
        }
    }
}

fn toml_quote(s: &str) -> String {
    serde_json::to_string(s).expect("valid string literal")
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    // A dotfiles manager may link the config elsewhere: replace the file, not
    // the link.
    let resolved = path.canonicalize();
    let path = resolved.as_deref().unwrap_or(path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".into());
    let tmp = path.with_file_name(format!(".{file_name}.isocast-tmp-{}", std::process::id()));
    let written = write_private(&tmp, content).and_then(|()| match std::fs::metadata(path) {
        // These files can hold other servers' tokens: keep the owner's mode.
        Ok(existing) => std::fs::set_permissions(&tmp, existing.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    });
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("could not write temporary file {}", tmp.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("could not replace {}", path.display()));
    }
    Ok(())
}

fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(content.as_bytes())
}

// ---------------------------------------------------------------------------
// Surgical JSON / JSONC editor (preserves all comments and unrelated text)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum TokKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    String(String),
    Atom,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

fn lex_jsonc(src: &str, allow_comments: bool) -> Result<Vec<Tok>> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments (allowed in JSONC; also tolerate them gracefully if present
        // in existing files when allow_comments is true).
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            if !allow_comments {
                bail!("unexpected `//` comment in strict JSON file");
            }
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            if !allow_comments {
                bail!("unexpected `/*` comment in strict JSON file");
            }
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                bail!("unterminated `/*` block comment in JSONC");
            }
            continue;
        }
        match b {
            b'{' => {
                out.push(Tok {
                    kind: TokKind::LBrace,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'}' => {
                out.push(Tok {
                    kind: TokKind::RBrace,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'[' => {
                out.push(Tok {
                    kind: TokKind::LBracket,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b']' => {
                out.push(Tok {
                    kind: TokKind::RBracket,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b':' => {
                out.push(Tok {
                    kind: TokKind::Colon,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b',' => {
                out.push(Tok {
                    kind: TokKind::Comma,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                while i < len {
                    let c = bytes[i];
                    if escaped {
                        escaped = false;
                    } else if c == b'\\' {
                        escaped = true;
                    } else if c == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let raw = &src[start..i];
                let decoded: String = serde_json::from_str(raw)
                    .with_context(|| format!("invalid JSON string literal at byte {start}"))?;
                out.push(Tok {
                    kind: TokKind::String(decoded),
                    start,
                    end: i,
                });
            }
            _ => {
                let start = i;
                while i < len
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(
                        bytes[i],
                        b'{' | b'}' | b'[' | b']' | b':' | b',' | b'"' | b'/'
                    )
                {
                    i += 1;
                }
                if i == start {
                    bail!(
                        "unexpected character {:?} at byte {start}",
                        src[start..].chars().next()
                    );
                }
                out.push(Tok {
                    kind: TokKind::Atom,
                    start,
                    end: i,
                });
            }
        }
    }
    Ok(out)
}

/// Skip one JSON value starting at token index `pos`, returning the token index
/// right after the value.
fn skip_value(toks: &[Tok], pos: usize) -> Result<usize> {
    let Some(tok) = toks.get(pos) else {
        bail!("unexpected end of JSON");
    };
    match tok.kind {
        TokKind::String(_) | TokKind::Atom => Ok(pos + 1),
        TokKind::LBrace => {
            let mut i = pos + 1;
            let mut depth = 1usize;
            while i < toks.len() && depth > 0 {
                match toks[i].kind {
                    TokKind::LBrace => depth += 1,
                    TokKind::RBrace => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                bail!("unmatched `{{` in JSON");
            }
            Ok(i)
        }
        TokKind::LBracket => {
            let mut i = pos + 1;
            let mut depth = 1usize;
            while i < toks.len() && depth > 0 {
                match toks[i].kind {
                    TokKind::LBracket => depth += 1,
                    TokKind::RBracket => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                bail!("unmatched `[` in JSON");
            }
            Ok(i)
        }
        _ => bail!("expected JSON value at byte {}", tok.start),
    }
}

struct ObjectInfo {
    /// Index of the closing `}` token.
    rbrace_idx: usize,
    /// `(key, val_start_tok_idx, val_end_tok_idx_exclusive)` for each field.
    entries: Vec<(String, usize, usize)>,
    /// Whether there is a trailing comma right before `}`.
    has_trailing_comma: bool,
}

fn parse_object(toks: &[Tok], lbrace_idx: usize) -> Result<ObjectInfo> {
    if !matches!(toks.get(lbrace_idx).map(|t| &t.kind), Some(TokKind::LBrace)) {
        bail!("expected JSON object `{{`");
    }
    let mut i = lbrace_idx + 1;
    let mut entries = Vec::new();
    let mut has_trailing_comma = false;
    while i < toks.len() {
        match &toks[i].kind {
            TokKind::RBrace => {
                return Ok(ObjectInfo {
                    rbrace_idx: i,
                    entries,
                    has_trailing_comma,
                });
            }
            TokKind::String(key) => {
                let key = key.clone();
                if !matches!(toks.get(i + 1).map(|t| &t.kind), Some(TokKind::Colon)) {
                    bail!("expected `:` after key {key:?}");
                }
                let val_start = i + 2;
                let val_end = skip_value(toks, val_start)?;
                entries.push((key, val_start, val_end));
                i = val_end;
                if matches!(toks.get(i).map(|t| &t.kind), Some(TokKind::Comma)) {
                    i += 1;
                    has_trailing_comma =
                        matches!(toks.get(i).map(|t| &t.kind), Some(TokKind::RBrace));
                } else {
                    has_trailing_comma = false;
                }
            }
            _ => bail!("unexpected token in JSON object at byte {}", toks[i].start),
        }
    }
    bail!("unterminated JSON object");
}

fn indent_multiline(pretty: &str, indent: &str) -> String {
    let mut out = String::with_capacity(pretty.len() + indent.len() * 4);
    for (idx, line) in pretty.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
            out.push_str(indent);
        }
        out.push_str(line);
    }
    out
}

fn line_indent_at(src: &str, byte_offset: usize) -> String {
    let prefix = &src[..byte_offset];
    let line_start = prefix.rfind('\n').map_or(0, |p| p + 1);
    src[line_start..byte_offset]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn detect_child_indent(src: &str, toks: &[Tok], obj: &ObjectInfo, parent_indent: &str) -> String {
    if let Some((_, val_start, _)) = obj.entries.first() {
        // Key token is two tokens before val_start (`key`, `:`, `val`).
        let key_start = toks[val_start - 2].start;
        let detected = line_indent_at(src, key_start);
        if !detected.is_empty() {
            return detected;
        }
    }
    let step = if parent_indent.contains('\t') {
        "\t"
    } else {
        "  "
    };
    format!("{parent_indent}{step}")
}

/// Strip `//` and `/* */` comments and trailing commas so JSONC can be verified
/// by `serde_json::from_str`.
pub(crate) fn strip_jsonc(src: &str) -> Result<String> {
    let toks = lex_jsonc(src, true)?;
    let mut out = String::with_capacity(src.len());
    for (idx, tok) in toks.iter().enumerate() {
        if matches!(tok.kind, TokKind::Comma)
            && matches!(
                toks.get(idx + 1).map(|t| &t.kind),
                Some(TokKind::RBrace | TokKind::RBracket)
            )
        {
            continue;
        }
        out.push_str(&src[tok.start..tok.end]);
        out.push(' ');
    }
    Ok(out)
}

fn validate_json_output(text: &str, allow_jsonc: bool) -> Result<()> {
    if allow_jsonc {
        let stripped = strip_jsonc(text)?;
        let _: Value = serde_json::from_str(&stripped)
            .context("resulting JSONC did not parse as valid JSON")?;
    } else {
        let _: Value =
            serde_json::from_str(text).context("resulting file did not parse as valid JSON")?;
    }
    Ok(())
}

/// Surgically insert or replace `root[container_key][entry_key] = entry_value`
/// while preserving all comments, formatting, and unrelated keys.
pub(crate) fn upsert_json_nested(
    existing: Option<&str>,
    container_key: &str,
    entry_key: &str,
    entry_value: &Value,
    allow_jsonc: bool,
) -> Result<String> {
    let Some(src) = existing.filter(|s| !s.trim().is_empty()) else {
        let doc = json!({ container_key: { entry_key: entry_value } });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&doc)?));
    };

    let toks = lex_jsonc(src, allow_jsonc)?;
    if toks.is_empty() || !matches!(toks[0].kind, TokKind::LBrace) {
        bail!("config file must contain a JSON object at top level");
    }
    let root = parse_object(&toks, 0)?;

    let result = if let Some((_, c_start, _)) =
        root.entries.iter().find(|(k, _, _)| k == container_key)
    {
        if !matches!(toks[*c_start].kind, TokKind::LBrace) {
            bail!("existing `{container_key}` field is not a JSON object");
        }
        let container = parse_object(&toks, *c_start)?;
        let container_indent = line_indent_at(src, toks[c_start - 2].start);
        let entry_indent = detect_child_indent(src, &toks, &container, &container_indent);

        if let Some((_, v_start, v_end)) = container.entries.iter().find(|(k, _, _)| k == entry_key)
        {
            // Replace only the value byte span of `entry_key`.
            let byte_start = toks[*v_start].start;
            let byte_end = toks[*v_end - 1].end;
            let key_indent = line_indent_at(src, toks[*v_start - 2].start);
            let formatted =
                indent_multiline(&serde_json::to_string_pretty(entry_value)?, &key_indent);
            format!("{}{}{}", &src[..byte_start], formatted, &src[byte_end..])
        } else {
            insert_object_member(
                src,
                &toks,
                &container,
                entry_key,
                &serde_json::to_string_pretty(entry_value)?,
                &entry_indent,
                &container_indent,
            )
        }
    } else {
        // Insert new `container_key` object at the end of root.
        let root_indent = line_indent_at(src, toks[root.rbrace_idx].start);
        let child_indent = detect_child_indent(src, &toks, &root, &root_indent);
        let container_val = json!({ entry_key: entry_value });
        insert_object_member(
            src,
            &toks,
            &root,
            container_key,
            &serde_json::to_string_pretty(&container_val)?,
            &child_indent,
            &root_indent,
        )
    };

    validate_json_output(&result, allow_jsonc)?;
    Ok(result)
}

/// Surgically take `root[container_key][entry_key]` out, leaving everything
/// else as it is; None if it isn't there.
pub(crate) fn remove_json_nested(
    src: &str,
    container_key: &str,
    entry_key: &str,
    allow_jsonc: bool,
) -> Result<Option<String>> {
    if src.trim().is_empty() {
        return Ok(None);
    }
    let toks = lex_jsonc(src, allow_jsonc)?;
    let root = parse_object(&toks, 0)?;
    let Some((_, container, _)) = root.entries.iter().find(|(k, _, _)| k == container_key) else {
        return Ok(None);
    };
    if !matches!(toks[*container].kind, TokKind::LBrace) {
        return Ok(None);
    }
    let container = parse_object(&toks, *container)?;
    let Some((_, value, after)) = container.entries.iter().find(|(k, _, _)| k == entry_key) else {
        return Ok(None);
    };
    let key = value - 2;
    let comma = |at: usize| matches!(toks.get(at).map(|t| &t.kind), Some(TokKind::Comma));
    let mut out = src.to_string();
    // With its comma: the one after it, or for the last entry the one before.
    let mut end = toks[after - 1].end;
    if comma(*after) {
        end = toks[*after].end;
    }
    let mut start = toks[key].start;
    // And its whole line, where nothing else is on it.
    let line = src[..start].rfind('\n').map_or(0, |at| at + 1);
    let rest = src[end..].find('\n').map_or(src.len(), |at| end + at + 1);
    if src[line..start].trim().is_empty() && src[end..rest].trim().is_empty() {
        (start, end) = (line, rest);
    }
    out.replace_range(start..end, "");
    if !comma(*after) && comma(key - 1) {
        out.replace_range(toks[key - 1].start..toks[key - 1].end, "");
    }
    validate_json_output(&out, allow_jsonc)?;
    Ok(Some(out))
}

fn insert_object_member(
    src: &str,
    toks: &[Tok],
    obj: &ObjectInfo,
    key: &str,
    pretty_value: &str,
    entry_indent: &str,
    closing_indent: &str,
) -> String {
    let rbrace_start = toks[obj.rbrace_idx].start;
    let indented_val = indent_multiline(pretty_value, entry_indent);
    let key_json = serde_json::to_string(key).expect("valid string");
    let member = format!("{entry_indent}{key_json}: {indented_val}");

    if obj.entries.is_empty() {
        let lbrace_end = toks[obj.rbrace_idx - 1].end;
        let middle = &src[lbrace_end..rbrace_start];
        if middle.contains('\n') {
            // Preserve any comments inside the empty object before `}`.
            let line_start = src[..rbrace_start]
                .rfind('\n')
                .map_or(rbrace_start, |p| p + 1);
            return format!(
                "{}{member}\n{}{}",
                &src[..line_start],
                closing_indent,
                &src[rbrace_start..]
            );
        }
        return format!(
            "{}\n{member}\n{closing_indent}{}",
            &src[..lbrace_end],
            &src[rbrace_start..]
        );
    }

    let last_val_end_byte = toks[obj.entries.last().unwrap().2 - 1].end;
    // Where the closing brace's line starts, so comments above `}` remain intact.
    let close_line_start = src[..rbrace_start]
        .rfind('\n')
        .map_or(rbrace_start, |p| p + 1);
    let needs_comma = !obj.has_trailing_comma;

    if close_line_start <= last_val_end_byte {
        // Single-line object like `{ "a": 1 }`: expand cleanly before `}`.
        let comma = if needs_comma { "," } else { "" };
        return format!(
            "{}{comma}\n{member}\n{closing_indent}{}",
            &src[..last_val_end_byte],
            &src[rbrace_start..]
        );
    }

    let mut out = String::with_capacity(src.len() + member.len() + 16);
    if needs_comma {
        // Put the comma right after the last value token so any trailing `//`
        // comment on that line stays valid.
        out.push_str(&src[..last_val_end_byte]);
        out.push(',');
        out.push_str(&src[last_val_end_byte..close_line_start]);
    } else {
        out.push_str(&src[..close_line_start]);
    }
    out.push_str(&member);
    out.push('\n');
    out.push_str(&src[close_line_start..]);
    out
}

// ---------------------------------------------------------------------------
// Surgical TOML editor for Codex (~/.codex/config.toml)
// ---------------------------------------------------------------------------

pub(crate) fn upsert_codex_toml(existing: Option<&str>, binary: &str) -> Result<String> {
    let command_line = format!("command = {}", toml_quote(binary));
    let args_line = "args = [\"mcp\"]".to_string();

    let Some(src) = existing.filter(|s| !s.trim().is_empty()) else {
        let doc = format!("[mcp_servers.isocast]\n{command_line}\n{args_line}\n");
        let _: toml::Value = toml::from_str(&doc).context("invalid generated TOML")?;
        return Ok(doc);
    };

    // Locate `[mcp_servers.isocast]` section if present (leaving all comments
    // and every other table untouched).
    let lines: Vec<&str> = src.lines().collect();
    let mut section_start: Option<usize> = None;
    let mut section_end = lines.len();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = strip_toml_line_comment(line).trim();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") && trimmed.ends_with(']') {
            let header = trimmed[1..trimmed.len() - 1].trim();
            if section_start.is_some() {
                section_end = idx;
                break;
            }
            if is_isocast_mcp_header(header) {
                section_start = Some(idx);
            }
        }
    }

    let updated = if let Some(start) = section_start {
        let mut out_lines: Vec<String> = lines[..=start].iter().map(|s| (*s).to_string()).collect();
        let mut saw_command = false;
        let mut saw_args = false;
        for line in &lines[start + 1..section_end] {
            let code = strip_toml_line_comment(line).trim();
            if let Some((lhs, _)) = code.split_once('=') {
                let key = lhs.trim();
                if key == "command" {
                    out_lines.push(command_line.clone());
                    saw_command = true;
                    continue;
                }
                if key == "args" {
                    out_lines.push(args_line.clone());
                    saw_args = true;
                    continue;
                }
            }
            out_lines.push((*line).to_string());
        }
        // Insert missing command/args right after the header (before trailing blank lines).
        let mut insert_at = out_lines.len();
        while insert_at > start + 1 && out_lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }
        if !saw_args {
            out_lines.insert(insert_at, args_line);
        }
        if !saw_command {
            out_lines.insert(insert_at, command_line);
        }
        out_lines.extend(lines[section_end..].iter().map(|s| (*s).to_string()));
        let mut text = out_lines.join("\n");
        if src.ends_with('\n') || !text.ends_with('\n') {
            text.push('\n');
        }
        text
    } else {
        let mut text = src.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        if !text.ends_with("\n\n") {
            text.push('\n');
        }
        text.push_str(&format!(
            "[mcp_servers.isocast]\n{command_line}\n{args_line}\n"
        ));
        text
    };

    let _: toml::Value =
        toml::from_str(&updated).context("resulting Codex config.toml did not parse as TOML")?;
    Ok(updated)
}

/// Take `[mcp_servers.isocast]` and its own tables out, leaving everything
/// else as it is; None if it isn't there.
pub(crate) fn remove_codex_toml(src: &str) -> Result<Option<String>> {
    let mut out: Vec<&str> = Vec::new();
    // Blank lines and comments may belong to what comes next.
    let mut held: Vec<&str> = Vec::new();
    let mut inside = false;
    let mut found = false;
    for line in src.split_inclusive('\n') {
        let code = strip_toml_line_comment(line).trim();
        if code.starts_with('[') && code.ends_with(']') {
            let header = code.trim_start_matches('[').trim_end_matches(']').trim();
            inside = header_parts(header).starts_with(&["mcp_servers", "isocast"]);
            found |= inside;
        }
        match (inside, code.is_empty()) {
            (true, true) => held.push(line),
            (true, false) => held.clear(),
            (false, _) => {
                out.append(&mut held);
                out.push(line);
            }
        }
    }
    if !found {
        return Ok(None);
    }
    out.append(&mut held);
    let text = out.concat();
    let _: toml::Value =
        toml::from_str(&text).context("resulting Codex config.toml did not parse as TOML")?;
    Ok(Some(text))
}

fn header_parts(header: &str) -> Vec<&str> {
    header
        .split('.')
        .map(|p| p.trim().trim_matches('"').trim_matches('\''))
        .collect()
}

fn is_isocast_mcp_header(header: &str) -> bool {
    header_parts(header) == ["mcp_servers", "isocast"]
}

fn strip_toml_line_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "isocast-mcp-install-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn opencode_jsonc_preserves_comments_trailing_commas_and_other_entries() {
        let home = temp_home("opencode");
        let dir = home.join(".config").join("opencode");
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("opencode.jsonc");
        let original = r#"{
  // Top-level comment about user settings
  "model": "example/model",
  /* Block comment explaining MCP servers */
  "mcp": {
    // Keep this sibling server untouched
    "other": {
      "type": "local",
      "command": ["/usr/bin/other"],
      "enabled": true,
    } // inline comment after other
  }
}
"#;
        std::fs::write(&cfg, original).unwrap();

        let bin = Path::new("/opt/isocast/bin/isocast");
        let out = install_in(McpClient::Opencode, bin, &home, None, None, false).unwrap();
        assert!(out.written);
        assert_eq!(out.path, cfg);

        let after = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            after.contains("// Top-level comment about user settings"),
            "{after}"
        );
        assert!(
            after.contains("/* Block comment explaining MCP servers */"),
            "{after}"
        );
        assert!(
            after.contains("// Keep this sibling server untouched"),
            "{after}"
        );
        assert!(after.contains("// inline comment after other"), "{after}");
        assert!(after.contains("\"model\": \"example/model\""), "{after}");

        let parsed: Value = serde_json::from_str(&strip_jsonc(&after).unwrap()).unwrap();
        assert_eq!(parsed["mcp"]["other"]["command"][0], "/usr/bin/other");
        assert_eq!(parsed["mcp"]["isocast"]["type"], "local");
        assert_eq!(
            parsed["mcp"]["isocast"]["command"],
            json!(["/opt/isocast/bin/isocast", "mcp"])
        );
        assert_eq!(parsed["mcp"]["isocast"]["enabled"], true);

        // Updating an existing isocast entry replaces only its value and keeps comments.
        let bin2 = Path::new("/Applications/Isocast.app/Contents/MacOS/isocast");
        install_in(McpClient::Opencode, bin2, &home, None, None, false).unwrap();
        let after2 = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            after2.contains("// Top-level comment about user settings"),
            "{after2}"
        );
        assert!(after2.contains("// inline comment after other"), "{after2}");
        let parsed2: Value = serde_json::from_str(&strip_jsonc(&after2).unwrap()).unwrap();
        assert_eq!(
            parsed2["mcp"]["isocast"]["command"],
            json!(["/Applications/Isocast.app/Contents/MacOS/isocast", "mcp"])
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_and_cursor_write_strict_json_and_preserve_existing_fields() {
        let home = temp_home("claude-cursor");
        let claude_path = home.join(".claude.json");
        std::fs::write(
            &claude_path,
            "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"existing\": {\n      \"command\": \"/bin/echo\"\n    }\n  }\n}\n",
        )
        .unwrap();

        let bin = Path::new("/usr/local/bin/isocast");
        install_in(McpClient::Claude, bin, &home, None, None, false).unwrap();
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["existing"]["command"], "/bin/echo");
        assert_eq!(
            parsed["mcpServers"]["isocast"]["command"],
            "/usr/local/bin/isocast"
        );
        assert_eq!(parsed["mcpServers"]["isocast"]["args"], json!(["mcp"]));

        // Cursor file created from scratch.
        let cursor_out = install_in(McpClient::Cursor, bin, &home, None, None, false).unwrap();
        assert_eq!(cursor_out.path, home.join(".cursor/mcp.json"));
        let cursor_parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor_out.path).unwrap()).unwrap();
        assert_eq!(
            cursor_parsed["mcpServers"]["isocast"]["command"],
            "/usr/local/bin/isocast"
        );

        // --print writes nothing.
        let print_home = temp_home("print");
        let printed = install_in(McpClient::Claude, bin, &print_home, None, None, true).unwrap();
        assert!(!printed.written);
        assert!(!printed.path.exists());
        assert!(printed.snippet.contains("/usr/local/bin/isocast"));

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&print_home);
    }

    #[test]
    fn codex_toml_preserves_comments_and_other_tables() {
        let home = temp_home("codex");
        let dir = home.join(".codex");
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            "# Global codex config\nmodel = \"o3\"\n\n[mcp_servers.other]\n# keep this comment\ncommand = \"/usr/bin/other\"\nargs = [\"serve\"]\n",
        )
        .unwrap();

        let bin = Path::new("/opt/bin/isocast");
        install_in(McpClient::Codex, bin, &home, None, None, false).unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("# Global codex config"), "{text}");
        assert!(text.contains("# keep this comment"), "{text}");
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["model"].as_str(), Some("o3"));
        assert_eq!(
            parsed["mcp_servers"]["other"]["command"].as_str(),
            Some("/usr/bin/other")
        );
        assert_eq!(
            parsed["mcp_servers"]["isocast"]["command"].as_str(),
            Some("/opt/bin/isocast")
        );
        assert_eq!(
            parsed["mcp_servers"]["isocast"]["args"][0].as_str(),
            Some("mcp")
        );

        // Second install updates the existing section in place without duplicating it.
        let bin2 = Path::new("/opt/bin/isocast-v2");
        install_in(McpClient::Codex, bin2, &home, None, None, false).unwrap();
        let text2 = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(text2.matches("[mcp_servers.isocast]").count(), 1, "{text2}");
        assert!(text2.contains("# Global codex config"), "{text2}");
        let parsed2: toml::Value = toml::from_str(&text2).unwrap();
        assert_eq!(
            parsed2["mcp_servers"]["isocast"]["command"].as_str(),
            Some("/opt/bin/isocast-v2")
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn installing_keeps_a_private_config_private_and_a_linked_one_linked() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("isocast-mcp-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("dotfiles")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let real = home.join("dotfiles/config.toml");
        std::fs::write(&real, "model = \"o3\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = home.join(".codex/config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let bin = Path::new("/opt/bin/isocast");
        install_in(McpClient::Codex, bin, &home, None, None, false).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let text = std::fs::read_to_string(&real).unwrap();
        assert!(text.contains("mcp_servers.isocast"), "{text}");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn uninstalling_takes_out_only_our_entry() {
        let home = temp_home("uninstall");
        let bin = Path::new("/Applications/Isocast.app/Contents/MacOS/isocast");
        let opencode = home.join(".config/opencode/opencode.jsonc");
        std::fs::create_dir_all(opencode.parent().unwrap()).unwrap();
        let before = "{\n  // mine\n  \"theme\": \"dark\",\n  \"mcp\": {\n    \"other\": { \"type\": \"local\" } // keep\n  }\n}\n";
        std::fs::write(&opencode, before).unwrap();
        for client in [
            McpClient::Opencode,
            McpClient::Claude,
            McpClient::Cursor,
            McpClient::Codex,
        ] {
            let gone = uninstall_in(client, &home, None, None).unwrap();
            assert!(!gone.removed && gone.skill.is_none(), "{gone:?}");
            install_in(client, bin, &home, None, None, false).unwrap();
            assert!(uninstall_in(client, &home, None, None).unwrap().removed);
        }
        assert_eq!(std::fs::read_to_string(&opencode).unwrap(), before);

        // First, last and only entries, and one on the line of others.
        for (src, left) in [
            (
                r#"{"mcp":{"isocast":{"a":[1,2]},"b":1}}"#,
                r#"{"mcp":{"b":1}}"#,
            ),
            (r#"{"mcp":{"b":1,"isocast":{}}}"#, r#"{"mcp":{"b":1}}"#),
            (r#"{"mcp":{"isocast":{}}}"#, r#"{"mcp":{}}"#),
        ] {
            let out = remove_json_nested(src, "mcp", "isocast", false).unwrap();
            assert_eq!(out.as_deref(), Some(left));
        }
        let toml = "[a]\nx = 1\n\n[mcp_servers.isocast]\ncommand = \"i\"\n\n[mcp_servers.isocast.env]\nK = \"v\"\n\n# b's own\n[mcp_servers.b]\ncommand = \"b\"\n";
        assert_eq!(
            remove_codex_toml(toml).unwrap().unwrap(),
            "[a]\nx = 1\n\n\n# b's own\n[mcp_servers.b]\ncommand = \"b\"\n"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_skill_never_replaces_or_removes_a_file_someone_changed() {
        let home = temp_home("skill");
        let path = skill_path(McpClient::Claude, &home, None).unwrap();
        assert!(path.ends_with(".claude/skills/isocast-scenes/SKILL.md"));
        assert!(
            skill_path(McpClient::Opencode, &home, Some(Path::new("/x")))
                .unwrap()
                .starts_with("/x/opencode/skills")
        );
        assert_eq!(skill_path(McpClient::Cursor, &home, None), None);

        assert_eq!(write_skill(&path).unwrap(), Skill::Written(path.clone()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("---\nname: isocast-scenes\ndescription:"));
        assert!(text.ends_with(super::super::guide::SCENE_DESIGN));
        // Again, over an older version of ours too.
        let older = {
            let (head, body) = ("---\nname: isocast-scenes\n---\n", "\nOld rules\n");
            let mark = fingerprint(&[head, body]);
            format!("{head}{SKILL_MARK}{mark} -->\n{body}")
        };
        std::fs::write(&path, older).unwrap();
        assert_eq!(write_skill(&path).unwrap(), Skill::Written(path.clone()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        for theirs in [
            "# My own skill\n".to_string(),
            format!("{text}\nAnd use teal.\n"),
        ] {
            std::fs::write(&path, &theirs).unwrap();
            assert_eq!(write_skill(&path).unwrap(), Skill::Kept(path.clone()));
            assert_eq!(
                remove_skill(&path).unwrap(),
                Some(Skill::Kept(path.clone()))
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        }
        std::fs::write(&path, &text).unwrap();
        assert_eq!(
            remove_skill(&path).unwrap(),
            Some(Skill::Removed(path.clone()))
        );
        assert!(!path.parent().unwrap().exists());
        assert_eq!(remove_skill(&path).unwrap(), None);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
