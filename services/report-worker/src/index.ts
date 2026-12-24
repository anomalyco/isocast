// Isocast bug reports, filed in one click: POST /reports takes the report's
// public issue text and its private zip, refuses anything that looks like a
// secret, keeps the zip in a private R2 bucket and files (or adds to) a
// GitHub issue. GET /reports/:id/zip hands a zip to maintainers.

import { maintainer } from "./access";
import { GitHub, GitHubError } from "./github";
import { StreamScan, findSecret } from "./scan";
import { ZipError, entries, readText, text } from "./zip";

export interface Env {
  REPORTS: R2Bucket;
  IP_LIMIT: RateLimit;
  INSTALL_LIMIT: RateLimit;
  GITHUB_API: string;
  GITHUB_REPO: string;
  GITHUB_APP_ID: string;
  GITHUB_APP_PRIVATE_KEY?: string;
  MAINTAINER_TOKEN?: string;
  ACCESS_TEAM_DOMAIN: string;
  ACCESS_AUD: string;
  DAILY_REPORT_LIMIT?: string;
  DAILY_BYTE_LIMIT?: string;
}

const MAX_ZIP = 50 << 20;
const MAX_FIELDS = 128 << 10;
const MAX_ISSUE_BYTES = 256 << 10;
const MAX_ISSUE_BODY = 65000;
const MAX_BODY = MAX_ZIP + MAX_FIELDS + (64 << 10);
const DEFAULT_DAILY_REPORTS = 200;
const DEFAULT_DAILY_BYTES = 2 * 1024 * 1024 * 1024;
const QUOTA_RETRIES = 6;
const EXHAUSTED_TTL_MS = 60_000;
const FOOTER_NOTE = "Filed from Isocast. The diagnostics zip is private; maintainers fetch it by report id.";
const TRAILING_SIGNATURE =
  /\n---\n\nReport `[0-9a-f]{32}` · Isocast [^\r\n]+\nCrash signature: `([0-9a-f]{16})`\nFiled from Isocast\. The diagnostics zip is private; maintainers fetch it by report id\.\s*$/;

interface Quota {
  count: number;
  bytes: number;
}

interface QuotaLimits {
  reports: number;
  bytes: number;
}

let exhaustedCache: { key: string; until: number } | null = null;

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** The JSON fields part: every field required, nothing else accepted. */
const FIELDS: Record<string, { min: number; max: number }> = {
  title: { min: 1, max: 200 },
  issue: { min: 1, max: 60000 },
  version: { min: 1, max: 64 },
  mac: { min: 0, max: 200 },
};

interface Fields {
  schema: 1;
  title: string;
  issue: string;
  version: string;
  mac: string;
}

class Refused extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
  }
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json", "Cache-Control": "no-store" },
  });
}

function parseFields(raw: string): Fields {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    throw new Refused(400, "fields: not valid JSON");
  }
  if (!isPlainObject(value)) {
    throw new Refused(400, "fields: expected a JSON object");
  }
  const object = value;
  const valid = ["schema", ...Object.keys(FIELDS)];
  for (const key of Object.keys(object)) {
    if (!valid.includes(key)) throw new Refused(400, `fields.${key}: unknown field; valid fields: ${valid.join(", ")}`);
  }
  if (object.schema !== 1) throw new Refused(400, "fields.schema: must be 1");
  for (const [key, { min, max }] of Object.entries(FIELDS)) {
    const v = object[key];
    if (typeof v !== "string") throw new Refused(400, `fields.${key}: required string`);
    const n = [...v].length;
    if (n < min || n > max) throw new Refused(400, `fields.${key}: length must be ${min}..${max} characters`);
  }
  return object as unknown as Fields;
}

/** The top-level fenced JSON triage block in ISSUE.md (linear-time scan). */
function triage(issue: string): Record<string, unknown> {
  let start = -1;
  if (issue.startsWith("```json\n")) {
    start = 8;
  } else {
    const open = issue.indexOf("\n```json\n");
    if (open >= 0) start = open + 9;
  }
  let close = start < 0 ? -1 : issue.indexOf("\n```", start);
  while (close >= 0) {
    const after = issue[close + 4];
    if (after === undefined || after === "\n" || after === "\r") break;
    close = issue.indexOf("\n```", close + 4);
  }
  if (start < 0 || close < 0) throw new Refused(400, "fields.issue: no triage block (```json … ```)");
  let parsed: unknown;
  try {
    parsed = JSON.parse(issue.slice(start, close));
  } catch {
    throw new Refused(400, "fields.issue: the triage block is not valid JSON");
  }
  if (!isPlainObject(parsed)) {
    throw new Refused(400, "fields.issue: the triage block must be a JSON object");
  }
  return parsed;
}

/**
 * A crash's identity across launches and versions: its panic message and
 * thread with numbers (line numbers, ids, indexes) folded away.
 */
async function crashSignature(triageBlock: Record<string, unknown>): Promise<string | null> {
  const crash = Object.hasOwn(triageBlock, "crash_signature") ? triageBlock.crash_signature : null;
  if (!isPlainObject(crash) || typeof crash.panic !== "string" || !crash.panic) return null;
  const thread = Object.hasOwn(crash, "thread") ? crash.thread : "";
  const fold = (s: unknown) => (typeof s === "string" ? s : JSON.stringify(s ?? "")).replace(/[0-9]+/g, "#");
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`${fold(crash.panic)}|${fold(thread)}`));
  return [...new Uint8Array(digest).slice(0, 8)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

async function scanZip(zip: Blob, issue: string): Promise<void> {
  let list;
  try {
    list = await entries(zip);
  } catch (e) {
    throw new Refused(400, e instanceof ZipError ? e.message : "zip: unreadable");
  }
  const issueEntry = list.find((e) => e.name === "ISSUE.md");
  if (!issueEntry) throw new Refused(400, "zip: no ISSUE.md");
  if (issueEntry.size > MAX_ISSUE_BYTES) {
    throw new Refused(400, `zip: ISSUE.md is larger than ${MAX_ISSUE_BYTES >> 10} KiB`);
  }
  try {
    if ((await readText(zip, issueEntry, MAX_ISSUE_BYTES)) !== issue) {
      throw new Refused(400, "fields.issue: differs from the zip's ISSUE.md (send the issue text the user previewed)");
    }
    for (const entry of list) {
      const scan = new StreamScan();
      const reader = (await text(zip, entry)).getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        scan.push(value);
        if (scan.finding) {
          await reader.cancel();
          break;
        }
      }
      const finding = scan.end();
      if (finding) {
        throw new Refused(422, `zip: ${entry.name} contains ${finding}; nothing was stored. Remove it and make the report again`);
      }
    }
  } catch (e) {
    if (e instanceof Refused) throw e;
    throw new Refused(400, e instanceof ZipError ? e.message : "zip: unreadable");
  }
}

function sanitizeMeta(s: string): string {
  return s.replace(/[^A-Za-z0-9 .,()_+\-/]/g, " ").replace(/\s+/g, " ").trim();
}

function sanitizeTitle(s: string): string {
  return s.replace(/[\x00-\x1f\x7f]/g, " ").trim() || "Bug report";
}

/**
 * Neutralizes @mentions, Markdown/HTML tracking images, HTML comments, forged
 * footer lines and unclosed code fences before posting as the GitHub App.
 * Ordinary previewed ISSUE.md text passes through unchanged.
 */
function sanitizeIssue(issue: string): string {
  let out = issue
    .replace(/(?<![A-Za-z0-9_])@(?=[A-Za-z0-9])/g, "@\u200b")
    .replace(/!\[/g, "! [")
    .replace(/<(?=\/?(?:img|picture|source|video|audio|input|svg|object|embed|iframe)\b|!--)/gi, "&lt;")
    .replace(/^(?=(?:Crash signature:|Report `[0-9a-f]{32}` · Isocast|Filed from Isocast\.))/gm, "> ");
  let fence: { ch: string; len: number } | null = null;
  for (const rawLine of out.split("\n")) {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    const m = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (!m) continue;
    const ch = m[1][0];
    const len = m[1].length;
    const rest = m[2];
    if (!fence) {
      if (ch === "`" && rest.includes("`")) continue;
      fence = { ch, len };
    } else if (ch === fence.ch && len >= fence.len && /^[ \t]*$/.test(rest)) {
      fence = null;
    }
  }
  if (fence) {
    out += `${out.endsWith("\n") ? "" : "\n"}${fence.ch.repeat(fence.len)}\n`;
  }
  return out;
}

function footer(id: string, version: string, mac: string, signature: string | null): string {
  return [
    "",
    "---",
    "",
    `Report \`${id}\` · Isocast ${version}${mac ? ` · ${mac}` : ""}`,
    ...(signature ? [`Crash signature: \`${signature}\``] : []),
    FOOTER_NOTE,
    "",
  ].join("\n");
}

/** Reads the crash signature only from the worker's own trailing footer. */
function footerSignature(body: string | null): string | null {
  if (!body) return null;
  const tail = body.slice(-1024).replace(/\r\n/g, "\n");
  return TRAILING_SIGNATURE.exec(tail)?.[1] ?? null;
}

function parseLimit(raw: string | undefined, fallback: number): number {
  if (raw !== undefined && /^\d+$/.test(raw)) {
    const n = Number(raw);
    if (Number.isSafeInteger(n)) return n;
  }
  return fallback;
}

function quotaLimits(env: Env): QuotaLimits {
  return {
    reports: parseLimit(env.DAILY_REPORT_LIMIT, DEFAULT_DAILY_REPORTS),
    bytes: parseLimit(env.DAILY_BYTE_LIMIT, DEFAULT_DAILY_BYTES),
  };
}

function quotaCacheKey(day: string, limits: QuotaLimits): string {
  return `${day}:${limits.reports}:${limits.bytes}`;
}

async function readQuota(bucket: R2Bucket, key: string): Promise<{ quota: Quota; etag: string | null }> {
  const obj = await bucket.get(key);
  if (!obj) return { quota: { count: 0, bytes: 0 }, etag: null };
  let parsed: unknown = null;
  try {
    parsed = JSON.parse(await obj.text());
  } catch {
    /* reset malformed counter on next conditional write */
  }
  if (
    isPlainObject(parsed) &&
    typeof parsed.count === "number" &&
    Number.isSafeInteger(parsed.count) &&
    parsed.count >= 0 &&
    typeof parsed.bytes === "number" &&
    Number.isSafeInteger(parsed.bytes) &&
    parsed.bytes >= 0
  ) {
    return { quota: { count: parsed.count, bytes: parsed.bytes }, etag: obj.etag };
  }
  return { quota: { count: 0, bytes: 0 }, etag: obj.etag };
}

/**
 * Global UTC-day report and byte cap backed by conditional writes to
 * `quota/YYYY-MM-DD.json` in the existing REPORTS bucket (no extra bindings).
 */
async function hasDailyQuota(bucket: R2Bucket, day: string, limits: QuotaLimits): Promise<boolean> {
  const cacheKey = quotaCacheKey(day, limits);
  if (exhaustedCache && exhaustedCache.key === cacheKey && Date.now() < exhaustedCache.until) {
    return false;
  }
  const { quota } = await readQuota(bucket, `quota/${day}.json`);
  if (quota.count >= limits.reports || quota.bytes >= limits.bytes) {
    exhaustedCache = { key: cacheKey, until: Date.now() + EXHAUSTED_TTL_MS };
    return false;
  }
  return true;
}

async function reserveDailyQuota(
  bucket: R2Bucket,
  day: string,
  limits: QuotaLimits,
  addBytes: number,
): Promise<"ok" | "exhausted" | "busy"> {
  const key = `quota/${day}.json`;
  const cacheKey = quotaCacheKey(day, limits);
  for (let attempt = 0; attempt < QUOTA_RETRIES; attempt++) {
    const { quota, etag } = await readQuota(bucket, key);
    if (quota.count + 1 > limits.reports || quota.bytes + addBytes > limits.bytes) {
      if (quota.count >= limits.reports || quota.bytes >= limits.bytes) {
        exhaustedCache = { key: cacheKey, until: Date.now() + EXHAUSTED_TTL_MS };
      }
      return "exhausted";
    }
    const next: Quota = { count: quota.count + 1, bytes: quota.bytes + addBytes };
    const onlyIf = etag === null ? new Headers({ "If-None-Match": "*" }) : { etagMatches: etag };
    const written = await bucket.put(key, JSON.stringify(next), {
      onlyIf,
      httpMetadata: { contentType: "application/json" },
    });
    if (written !== null) return "ok";
  }
  return "busy";
}

async function releaseDailyQuota(bucket: R2Bucket, day: string, subCount: number, subBytes: number): Promise<void> {
  const key = `quota/${day}.json`;
  try {
    for (let attempt = 0; attempt < 3; attempt++) {
      const { quota, etag } = await readQuota(bucket, key);
      if (etag === null) return;
      const next: Quota = {
        count: Math.max(0, quota.count - subCount),
        bytes: Math.max(0, quota.bytes - subBytes),
      };
      const written = await bucket.put(key, JSON.stringify(next), {
        onlyIf: { etagMatches: etag },
        httpMetadata: { contentType: "application/json" },
      });
      if (written !== null) {
        exhaustedCache = null;
        return;
      }
    }
  } catch (e) {
    console.error("report worker quota release failed", (e as Error)?.name);
  }
}

async function submit(request: Request, env: Env): Promise<Response> {
  const ip = request.headers.get("CF-Connecting-IP") ?? "unknown";
  if (!(await env.IP_LIMIT.limit({ key: `ip:${ip}` })).success) {
    return json(429, { error: "rate limited: too many reports from this network; try again in a minute" });
  }
  const install = request.headers.get("Isocast-Install-Id") ?? "";
  if (!/^[0-9a-f]{32}$/.test(install)) {
    return json(400, { error: "headers.Isocast-Install-Id: required, 32 lowercase hex characters" });
  }
  if (!(await env.INSTALL_LIMIT.limit({ key: `install:${install}` })).success) {
    return json(429, { error: "rate limited: too many reports from this Mac; try again in a minute" });
  }
  if (!(request.headers.get("Content-Type") ?? "").startsWith("multipart/form-data")) {
    return json(415, { error: "body: expected multipart/form-data with parts fields and zip" });
  }
  const rawLength = request.headers.get("Content-Length");
  if (rawLength === null || !/^\d+$/.test(rawLength)) {
    return json(411, { error: "headers.Content-Length: required non-negative integer" });
  }
  const length = Number(rawLength);
  if (!Number.isSafeInteger(length) || length > MAX_BODY) {
    return json(413, { error: `zip: larger than ${MAX_ZIP >> 20} MB` });
  }

  const day = new Date().toISOString().slice(0, 10);
  const limits = quotaLimits(env);
  if (!(await hasDailyQuota(env.REPORTS, day, limits))) {
    return json(429, { error: "rate limited: daily report limit reached; try again tomorrow or file the issue by hand" });
  }

  const form = await request.formData().catch(() => null);
  if (!form) return json(400, { error: "body: malformed multipart" });
  const names = [...form.keys()];
  for (const name of names) {
    if (name !== "fields" && name !== "zip") return json(400, { error: `${name}: unknown part; valid parts: fields, zip` });
  }
  if (names.length !== new Set(names).size) return json(400, { error: "body: each part only once" });
  const rawFields = form.get("fields");
  const zip = form.get("zip");
  if (rawFields === null) return json(400, { error: "fields: required" });
  if (zip === null || typeof zip === "string") return json(400, { error: "zip: required file part" });
  if (typeof rawFields !== "string" && rawFields.size > MAX_FIELDS) {
    return json(413, { error: `fields: larger than ${MAX_FIELDS >> 10} KiB` });
  }
  const fieldsText = typeof rawFields === "string" ? rawFields : await rawFields.text();
  if (fieldsText.length > MAX_FIELDS) return json(413, { error: `fields: larger than ${MAX_FIELDS >> 10} KiB` });
  if (zip.size === 0) return json(400, { error: "zip: empty" });
  if (zip.size > MAX_ZIP) return json(413, { error: `zip: larger than ${MAX_ZIP >> 20} MB` });

  const fields = parseFields(fieldsText);
  for (const key of Object.keys(FIELDS) as (keyof typeof FIELDS)[]) {
    const finding = findSecret((fields as unknown as Record<string, string>)[key]);
    if (finding) throw new Refused(422, `fields.${key} contains ${finding}; nothing was stored`);
  }
  const signature = await crashSignature(triage(fields.issue));
  await scanZip(zip, fields.issue);

  const id = [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, "0")).join("");
  const safeVersion = sanitizeMeta(fields.version) || "unknown";
  const safeMac = sanitizeMeta(fields.mac);
  const body = sanitizeIssue(fields.issue) + footer(id, safeVersion, safeMac, signature);
  if (body.length > MAX_ISSUE_BODY) {
    throw new Refused(400, "fields.issue: exceeds GitHub's issue body limit after sanitization");
  }

  const reserved = await reserveDailyQuota(env.REPORTS, day, limits, zip.size);
  if (reserved === "exhausted") {
    return json(429, { error: "rate limited: daily report limit reached; try again tomorrow or file the issue by hand" });
  }
  if (reserved === "busy") {
    return json(429, { error: "rate limited: too many concurrent reports; try again shortly" });
  }

  const key = `reports/${id}.zip`;
  try {
    await env.REPORTS.put(key, zip, {
      httpMetadata: { contentType: "application/zip" },
      customMetadata: { created: new Date().toISOString(), version: safeVersion, ...(signature ? { signature } : {}) },
    });
  } catch (e) {
    await releaseDailyQuota(env.REPORTS, day, 1, zip.size);
    throw e;
  }
  try {
    const github = await GitHub.connect(env);
    if (signature) {
      const existing = (await github.openReports()).find((i) => footerSignature(i.body) === signature);
      if (existing) {
        const comment = await github.comment(existing.number, `Another report with the same crash.\n\n${body}`);
        return json(201, { issue_url: comment.html_url, report_id: id, deduplicated: true });
      }
    }
    const issue = await github.createIssue(sanitizeTitle(fields.title), body, ["bug", "from-app"]);
    return json(201, { issue_url: issue.html_url, report_id: id, deduplicated: false });
  } catch (e) {
    let deleted = false;
    try {
      await env.REPORTS.delete(key);
      deleted = true;
    } catch (delErr) {
      console.error("report worker cleanup failed", id, (delErr as Error)?.name);
    }
    if (deleted) {
      // Refund stored bytes while keeping the attempt counted against GitHub abuse.
      await releaseDailyQuota(env.REPORTS, day, 0, zip.size);
    }
    const message = e instanceof GitHubError ? e.message : "GitHub is unreachable";
    const statusNote = deleted ? "nothing was stored" : `cleanup of report ${id} failed`;
    return json(502, { error: `${message}; ${statusNote}. Keep the zip and file the issue by hand` });
  }
}

async function fetchZip(request: Request, env: Env, id: string): Promise<Response> {
  if (!(await maintainer(env, request))) {
    return json(401, { error: "maintainers only: Authorization: Bearer <MAINTAINER_TOKEN> or Cloudflare Access" });
  }
  const object = await env.REPORTS.get(`reports/${id}.zip`);
  if (!object) return json(404, { error: `report ${id}: not found` });
  return new Response(object.body, {
    headers: {
      "Content-Type": "application/zip",
      "Content-Disposition": `attachment; filename="isocast-report-${id}.zip"`,
      "Cache-Control": "private, no-store",
    },
  });
}

export default {
  async fetch(request, env): Promise<Response> {
    const url = new URL(request.url);
    try {
      if (url.pathname === "/reports") {
        if (request.method !== "POST") return json(405, { error: "method: use POST" });
        return await submit(request, env);
      }
      const zip = /^\/reports\/([0-9a-f]{32})\/zip$/.exec(url.pathname);
      if (zip) {
        if (request.method !== "GET") return json(405, { error: "method: use GET" });
        return await fetchZip(request, env, zip[1]);
      }
      if (url.pathname === "/") return json(200, { service: "isocast-report-worker", ok: true });
      return json(404, { error: "path: valid paths: POST /reports, GET /reports/:id/zip" });
    } catch (e) {
      if (e instanceof Refused) return json(e.status, { error: e.message });
      console.error("report worker failed", (e as Error).name);
      return json(500, { error: "internal error; nothing was stored" });
    }
  },
} satisfies ExportedHandler<Env>;
