// The server-side secret scan. The same rules as the engine's pre-upload
// check (crates/isocast-diagnostics/src/scan.rs): scripts/publish-snapshot.sh's
// secret patterns, plus anything the engine's redactor would have replaced
// but did not (a credential field, a credential in text, a URL with a path,
// query or user name). Findings name the file and rule, never the text.
//
// Every pattern here is linear-time in V8 (no overlapping unbounded prefixes
// before a failing suffix), and input is scanned in bounded windows.

const APPLE_PASSWORD = /(?<![a-z-])[a-z]{4}-[a-z]{4}-[a-z]{4}-[a-z]{4}(?![a-z-])/g;
const FIXED: [string, RegExp][] = [
  ["an AWS access key", /AKIA[0-9A-Z]{16}/],
  ["a GitHub token", /gh[pousr]_[A-Za-z0-9]{30}/],
  ["a GitHub token", /github_pat_[A-Za-z0-9_]{30}/],
  ["an API key", /sk-[A-Za-z0-9_-]{30}/],
];
// Greedy runs with no trailing token never backtrack on repeated prefixes.
const PEM_RUN = /BEGIN [A-Z ]*/g;
const STREAM_RUN = /rtmps?:\/\/[^\s"'<>\\]*/gi;
const STREAM_PATH = /\/(?:live|x|app)\/[A-Za-z0-9_-]{16}/;

const WORD = "(?:key|token|password|passwd|secret|authorization|cookie|credential)";
// 0, 1, 3, 5 or 7 backslashes: an unescaped quote or a JSON-escaped quote
// (up to 4 levels of JSON-in-JSON nesting), bounded to keep matching O(n).
const QUOTE_ESC = String.raw`(?:\\(?:\\\\){0,3})?`;
// A JSON field the redactor treats as a credential (redact.rs `sensitive`),
// including JSON-escaped keys inside stringified JSON.
const FIELD = new RegExp(
  `"(?:(?:[A-Za-z0-9]+[_.-])*${WORD}|apikey|accesstoken|refreshtoken|clientsecret|streamkey)${QUOTE_ESC}"\\s*:\\s*`,
  "gi",
);
// A credential in text (redact.rs ASSIGN). A 1-char lookbehind replaces
// `\b(?:[\w.-]+[_-])?`, which backtracks quadratically in V8 on repeated `a-`.
const ASSIGN = new RegExp(
  `(?:(?<![A-Za-z0-9])${WORD}(?:${QUOTE_ESC}["'])?\\s*(?::|=|\\bis\\b)\\s*|\\bBearer\\s+)(?:(?:Bearer|Basic)\\s+)?`,
  "gi",
);
const URL_RE = /(?<![A-Za-z0-9+.-])(?:https?|rtmps?):\/\/[^\s"'<>\\]+/gi;
// The start of a value the redactor would have replaced (redact.rs ASSIGN's tail).
const VALUE = /^[^\s,;}]/;
// Exact `[redacted]` termination so `[redacted]SECRET` and `"[redacted]SECRET"`
// are refused while JSON-string endings (`"[redacted]"}`, `Bearer [redacted]",`)
// and escaped newlines (`[redacted]\n`) remain clean.
const END_DELIM = String.raw`(?=$|[\s,;}]|[\])](?=$|[\s,;}\])"'])|\\[rnt]|${QUOTE_ESC}["'](?=$|[\s,;}\])"'\\]))`;
const REDACTED_QUOTED = new RegExp(`^(${QUOTE_ESC})(["'])\\[redacted\\]\\1\\2${END_DELIM}`);
const REDACTED_BARE = new RegExp(`^\\[redacted\\]${END_DELIM}`);
const REDACTED = "[redacted]";

const SCAN_CHUNK = 64 << 10;
const MAX_WINDOW = 512 << 10;
const OVERLAP = 1024;
const TAIL_GUARD = 64;

function leaks(rest: string, field: boolean): boolean {
  if (REDACTED_QUOTED.test(rest) || REDACTED_BARE.test(rest)) return false;
  // A JSON field's whole value is replaced; text needs a value to replace.
  return field || VALUE.test(rest);
}

function isSpace(code: number): boolean {
  return (
    code === 32 ||
    (code >= 9 && code <= 13) ||
    code === 0xa0 ||
    code === 0xfeff ||
    (code >= 0x1680 && /\s/.test(String.fromCharCode(code)))
  );
}

interface OpenUrl {
  index: number;
  prefix: string;
  scheme: string;
}

interface WindowResult {
  finding: string | null;
  openUrl: OpenUrl | null;
  deferredField: { index: number; end: number } | null;
}

function scanWindow(text: string, hasPrev: boolean, isEnd: boolean): WindowResult {
  const startAt = hasPrev ? 1 : 0;
  let openUrl: OpenUrl | null = null;
  let deferredField: { index: number; end: number } | null = null;

  APPLE_PASSWORD.lastIndex = startAt;
  let m: RegExpExecArray | null;
  while ((m = APPLE_PASSWORD.exec(text))) {
    if (!isEnd && m.index + m[0].length === text.length) continue;
    return { finding: "an Apple app-specific password", openUrl, deferredField };
  }
  for (const [rule, re] of FIXED) {
    if (re.test(text)) return { finding: rule, openUrl, deferredField };
  }
  PEM_RUN.lastIndex = 0;
  while ((m = PEM_RUN.exec(text))) {
    if (m[0].includes("PRIVATE KEY")) return { finding: "a private key", openUrl, deferredField };
  }
  STREAM_RUN.lastIndex = startAt;
  while ((m = STREAM_RUN.exec(text))) {
    const schemeEnd = m[0].indexOf("://") + 3;
    if (STREAM_PATH.test(m[0].slice(schemeEnd))) {
      return { finding: "a stream URL with a key", openUrl, deferredField };
    }
    if (!isEnd && m.index + m[0].length === text.length) {
      const prev = m.index > 0 ? text[m.index - 1] : "";
      openUrl = {
        index: m.index,
        prefix: /[A-Za-z0-9+.-]/.test(prev) ? "+" : " ",
        scheme: m[0].slice(0, schemeEnd),
      };
    }
  }
  for (const re of [FIELD, ASSIGN]) {
    re.lastIndex = startAt;
    while ((m = re.exec(text))) {
      if (m[0].length === 0) {
        re.lastIndex++;
        continue;
      }
      const end = m.index + m[0].length;
      if (!isEnd && end > text.length - TAIL_GUARD) {
        if (re === FIELD && !deferredField) deferredField = { index: m.index, end };
        continue;
      }
      const rest = text.slice(end, end + TAIL_GUARD);
      if (leaks(rest, re === FIELD)) {
        return {
          finding: re === FIELD ? "a credential field that is not redacted" : "a credential in text",
          openUrl,
          deferredField,
        };
      }
    }
  }
  URL_RE.lastIndex = startAt;
  while ((m = URL_RE.exec(text))) {
    const end = m.index + m[0].length;
    const atEnd = !isEnd && end === text.length;
    const schemeEnd = m[0].indexOf("://") + 3;
    if (atEnd) {
      openUrl = { index: m.index, prefix: " ", scheme: m[0].slice(0, schemeEnd) };
      if (m[0].length < OVERLAP / 2) continue;
    }
    const rest = m[0].slice(schemeEnd);
    const slash = rest.indexOf("/");
    const authority = slash < 0 ? rest : rest.slice(0, slash);
    const path = slash < 0 ? "" : rest.slice(slash + 1);
    if (authority.includes("@") || authority.includes("?") || authority.includes("#")) {
      return { finding: "a URL with a user name, query or fragment", openUrl, deferredField };
    }
    if (path !== "" && path !== REDACTED) {
      if (atEnd && REDACTED.startsWith(path)) continue;
      return { finding: "a URL with a path (capability URLs must be redacted)", openUrl, deferredField };
    }
  }
  return { finding: null, openUrl, deferredField };
}

/**
 * Retains up to OVERLAP trailing characters for the next window, collapsing
 * runs of whitespace to one character (keeping `\n` if any non-space whitespace
 * appeared) so a credential header followed by arbitrarily many spaces or
 * newlines cannot push itself out of the overlap.
 */
function makeCarry(
  text: string,
  prevHasPrev: boolean,
  openUrl: OpenUrl | null,
  deferredField: { index: number; end: number } | null,
): { carry: string; hasPrev: boolean } {
  const pieces: string[] = [];
  let kept = 0;
  let i = text.length;
  while (i > 0 && kept < OVERLAP) {
    if (isSpace(text.charCodeAt(i - 1))) {
      let hasBreak = false;
      while (i > 0 && isSpace(text.charCodeAt(i - 1))) {
        if (text.charCodeAt(i - 1) !== 32) hasBreak = true;
        i--;
      }
      pieces.push(hasBreak ? "\n" : " ");
      kept += 1;
    } else {
      const end = i;
      const floor = Math.max(0, end - (OVERLAP - kept));
      while (i > floor && !isSpace(text.charCodeAt(i - 1))) i--;
      pieces.push(text.slice(i, end));
      kept += end - i;
    }
  }
  if (i > 0 && openUrl && openUrl.index <= i) {
    return { carry: `${openUrl.prefix}${openUrl.scheme}aaaaa${text.slice(text.length - OVERLAP / 2)}`, hasPrev: true };
  }
  if (i > 0 && deferredField && deferredField.index <= i) {
    return { carry: ` "key": ${text.slice(deferredField.end)}`, hasPrev: true };
  }
  pieces.reverse();
  return { carry: pieces.join(""), hasPrev: i > 0 || prevHasPrev };
}

/** Why `text` can't be stored, or null. */
export function findSecret(text: string): string | null {
  if (text.length <= MAX_WINDOW) return scanWindow(text, false, true).finding;
  const scan = new StreamScan();
  scan.push(text);
  return scan.end();
}

/**
 * Scans a stream of text in bounded overlapping windows so secrets split
 * across chunks, newlines, long whitespace runs or multi-megabyte lines are
 * still caught without quadratic buffering or backtracking.
 */
export class StreamScan {
  private carry = "";
  private hasPrev = false;
  private parts: string[] = [];
  private pendingLen = 0;
  finding: string | null = null;

  push(chunk: string): void {
    if (this.finding || chunk.length === 0) return;
    let offset = 0;
    while (offset < chunk.length && !this.finding) {
      const step = Math.min(chunk.length - offset, MAX_WINDOW - this.pendingLen);
      this.parts.push(offset === 0 && step === chunk.length ? chunk : chunk.slice(offset, offset + step));
      this.pendingLen += step;
      offset += step;
      if (this.pendingLen >= SCAN_CHUNK) this.flush(false);
    }
  }

  end(): string | null {
    if (!this.finding && (this.pendingLen > 0 || this.carry.length > 0)) {
      this.flush(true);
    }
    this.carry = "";
    this.hasPrev = false;
    this.parts = [];
    this.pendingLen = 0;
    return this.finding;
  }

  private flush(isEnd: boolean): void {
    const body = this.parts.length === 0 ? "" : this.parts.length === 1 ? this.parts[0] : this.parts.join("");
    const text = this.carry ? this.carry + body : body;
    this.parts = [];
    this.pendingLen = 0;
    const result = scanWindow(text, this.hasPrev, isEnd);
    if (result.finding) {
      this.finding = result.finding;
      this.carry = "";
      return;
    }
    if (!isEnd) {
      const next = makeCarry(text, this.hasPrev, result.openUrl, result.deferredField);
      this.carry = next.carry;
      this.hasPrev = next.hasPrev;
    }
  }
}
