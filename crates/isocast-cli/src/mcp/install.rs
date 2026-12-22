//! `isocast mcp install opencode|claude|cursor|codex [--print]`
//!
//! Writes (or prints) the Isocast MCP server config entry with the absolute
//! path of this `isocast` binary, preserving all comments, trailing commas,
//! formatting, and unrelated keys in JSON, JSONC, and TOML files.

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
}

/// Resolve the current `isocast` binary's absolute canonical path.
pub fn current_binary_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("could not locate the running isocast binary")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Run `isocast mcp install` against the real user home directory (or print
/// only when `print_only` is true).
pub fn run(client: McpClient, print_only: bool) -> Result<InstallOutcome> {
    let binary = current_binary_path()?;
    let home = isocast_protocol::api::home_folder();
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    install_in(
        client,
        &binary,
        &home,
        xdg_config.as_deref(),
        codex_home.as_deref(),
        print_only,
    )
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
        });
    }

    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("could not read {}", path.display()));
        }
    };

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

fn is_isocast_mcp_header(header: &str) -> bool {
    let parts: Vec<&str> = header
        .split('.')
        .map(|p| p.trim().trim_matches('"').trim_matches('\''))
        .collect();
    parts == ["mcp_servers", "isocast"]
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
}
