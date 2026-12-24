// `npm test`: the worker under `wrangler dev` (local R2 and rate limits)
// against a fake GitHub API.

import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { connect } from "node:net";
import { after, before, test } from "node:test";
import { crc32, deflateRawSync } from "node:zlib";
import { StreamScan, findSecret } from "../src/scan.ts";
import { accessJwt, makeZip, start } from "./harness.mjs";

let h;
before(async () => {
  h = await start({ port: 8797 });
});
after(async () => {
  await h?.stop();
});

let ipCounter = 0;
const newIp = () => `198.51.100.${++ipCounter}`;
const newInstall = () => randomBytes(16).toString("hex");

function issueText({ panic = null, description = "The program froze when I pressed Stop." } = {}) {
  const triage = {
    schema: 1,
    versions: { version: "0.0.1", commit: "abc1234", profile: "release", arch: "aarch64" },
    hardware: { chip: "Apple M4", model: "Mac16,1" },
    crash_signature: panic ? { launch: "isocastd-20261014T0900-123", panic, thread: "recording writer" } : null,
    stream: { key: "[redacted]", url: "rtmps://live.example.com/[redacted]" },
  };
  return `# Isocast bug report\n\nState: "idle". 0 prior abnormal launch(es); 0 recent warning/error entries.\n\n## Description\n\n> ${description}\n\n## Agent triage\n\n\`\`\`json\n${JSON.stringify(triage)}\n\`\`\`\n\nReview metrics.jsonl, logs/, status.json, manifests/ and crash reports in the report's zip. No media is included.\n`;
}

function report({ issue = issueText(), files = {}, fields = {}, zipIssue } = {}) {
  const zip = makeZip({
    "ISSUE.md": zipIssue ?? issue,
    "status.json": JSON.stringify({ state: "idle", stream: { stream_key: "[redacted]", url: "https://a.example/[redacted]" } }, null, 2),
    "logs/isocastd-1.jsonl": '{"level":"info","message":"token: [redacted] Bearer [redacted]","fields":{"password":"[redacted]"}}\n',
    ...files,
  });
  return {
    zip,
    fields: { schema: 1, title: "The program froze when I pressed Stop.", issue, version: "0.0.1 (abc1234)", mac: "Apple M4 (Mac16,1), macOS 26.1 (25B78)", ...fields },
  };
}

async function post({ zip, fields, ip = newIp(), install = newInstall(), extra, target = h }) {
  const form = new FormData();
  form.set("fields", JSON.stringify(fields));
  form.set("zip", new Blob([zip], { type: "application/zip" }), "report.zip");
  if (extra) form.set(extra, "x");
  const response = await fetch(`${target.workerUrl}/reports`, {
    method: "POST",
    headers: { "CF-Connecting-IP": ip, "Isocast-Install-Id": install },
    body: form,
  });
  return { status: response.status, body: await response.json() };
}

async function getZip(id, headers = {}) {
  return fetch(`${h.workerUrl}/reports/${id}/zip`, { headers });
}

test("happy path: issue filed with the previewed text, zip kept privately", async () => {
  const r = report();
  const { status, body } = await post(r);
  assert.equal(status, 201, JSON.stringify(body));
  assert.match(body.report_id, /^[0-9a-f]{32}$/);
  assert.equal(body.deduplicated, false);
  const state = await h.state();
  const issue = state.issues.at(-1);
  assert.equal(body.issue_url, issue.html_url);
  assert.equal(issue.title, r.fields.title);
  assert.deepEqual(issue.labels, ["bug", "from-app"]);
  assert.ok(issue.body.startsWith(r.fields.issue), "issue body starts with exactly the previewed ISSUE.md");
  const footer = issue.body.slice(r.fields.issue.length);
  assert.ok(footer.includes(`Report \`${body.report_id}\``));
  assert.ok(footer.includes("0.0.1 (abc1234)") && footer.includes("Apple M4 (Mac16,1)"));
  assert.ok(!issue.body.includes(h.workerUrl), "never a link to the zip");
  const zip = await getZip(body.report_id, { Authorization: `Bearer ${h.maintainerToken}` });
  assert.equal(zip.status, 200);
  assert.deepEqual(Buffer.from(await zip.arrayBuffer()), r.zip);
  assert.ok((await h.objects()).includes(`reports/${body.report_id}.zip`), "zip in local R2");
});

test("maintainer fetch: bearer token or Access JWT only", async () => {
  const { body } = await post(report());
  const id = body.report_id;
  assert.equal((await getZip(id)).status, 401);
  assert.equal((await getZip(id, { Authorization: "Bearer wrong" })).status, 401);
  assert.equal((await getZip(id, { "Cf-Access-Jwt-Assertion": accessJwt(h) })).status, 200);
  assert.equal((await getZip(id, { "Cf-Access-Jwt-Assertion": accessJwt(h, { aud: "other" }) })).status, 401);
  assert.equal((await getZip(id, { "Cf-Access-Jwt-Assertion": accessJwt(h, { exp: 1 }) })).status, 401);
  assert.equal((await getZip("0".repeat(32), { Authorization: `Bearer ${h.maintainerToken}` })).status, 404);
});

test("oversize zip refused before storing", async () => {
  const before = (await h.state()).issues.length;
  const stored = (await h.objects()).length;
  const big = report();
  big.zip = Buffer.concat([randomBytes((50 << 20) + 1), big.zip]);
  const { status, body } = await post(big);
  assert.equal(status, 413, JSON.stringify(body));
  assert.match(body.error, /^zip: larger than 50 MB/);
  assert.equal((await h.state()).issues.length, before);
  assert.equal((await h.objects()).length, stored);
});

test("planted secrets refused, nothing stored", async () => {
  const before = await h.state();
  const stored = (await h.objects()).length;
  const cases = [
    [{ files: { "logs/isocastd-2.jsonl": '{"message":"pushed with ghp_' + "a".repeat(36) + '"}\n' } }, /zip: logs\/isocastd-2\.jsonl contains a GitHub token/],
    [{ files: { "setup.json": '{\n  "stream_key": "live_abcdef0123456789"\n}' } }, /zip: setup\.json contains a credential field/],
    [{ files: { "bootstrap.log": "connecting to rtmp://live.twitch.tv/app/" + "live_123456789_abcdefghijkl\n" } }, /bootstrap\.log contains a stream URL with a key/],
    [{ files: { "bootstrap.log": "GET https://hooks.example.com/services/T000/B000/XXXX\n" } }, /contains a URL with a path/],
    [{ fields: { title: "my password: hunter2" } }, /^fields\.title contains a credential in text/],
  ];
  for (const [options, error] of cases) {
    const { status, body } = await post(report(options));
    assert.equal(status, 422, JSON.stringify(body));
    assert.match(body.error, error);
    assert.ok(!JSON.stringify(body).includes("hunter2") && !JSON.stringify(body).includes("ghp_"), "the error never repeats the secret");
  }
  const after = await h.state();
  assert.equal(after.issues.length, before.issues.length);
  assert.equal((await h.objects()).length, stored);
});

test("schema: unknown fields and parts, mismatched ISSUE.md", async () => {
  let r = await post(report({ fields: { email: "a@b.c" } }));
  assert.equal(r.status, 400);
  assert.match(r.body.error, /^fields\.email: unknown field; valid fields: schema, title, issue, version, mac/);
  r = await post({ ...report(), extra: "screenshot" });
  assert.equal(r.status, 400);
  assert.match(r.body.error, /^screenshot: unknown part/);
  r = await post(report({ zipIssue: issueText({ description: "something else" }) }));
  assert.equal(r.status, 400);
  assert.match(r.body.error, /differs from the zip's ISSUE\.md/);
  r = await post({ ...report(), install: "not-an-id" });
  assert.equal(r.status, 400);
  assert.match(r.body.error, /^headers\.Isocast-Install-Id/);
});

test("dedupe: the same crash adds a comment to the open issue", async () => {
  const first = await post(report({ issue: issueText({ panic: "index 5 out of range at crates/x/src/a.rs:10:4" }) }));
  assert.equal(first.status, 201);
  const second = await post(report({ issue: issueText({ panic: "index 9 out of range at crates/x/src/a.rs:12:4", description: "Again" }) }));
  assert.equal(second.status, 201, JSON.stringify(second.body));
  assert.equal(second.body.deduplicated, true);
  const state = await h.state();
  const issue = state.issues.find((i) => i.html_url === first.body.issue_url);
  assert.ok(second.body.issue_url.startsWith(issue.html_url + "#issuecomment-"));
  const comment = state.comments.at(-1);
  assert.equal(comment.issue, issue.number);
  assert.ok(comment.body.includes(second.body.report_id) && comment.body.includes("> Again"));
  const other = await post(report({ issue: issueText({ panic: "a different panic" }) }));
  assert.equal(other.body.deduplicated, false);
});

test("GitHub failure: 502, zip removed again", async () => {
  const reportKeys = async () => (await h.objects()).filter((k) => k.startsWith("reports/"));
  const stored = (await reportKeys()).length;
  await h.failNext();
  const { status, body } = await post(report());
  assert.equal((await reportKeys()).length, stored);
  assert.equal(status, 502);
  assert.match(body.error, /503 Service Unavailable; nothing was stored/);
});

test("rate limits: per install id and per IP", async () => {
  const install = newInstall();
  const statuses = [];
  for (let i = 0; i < 4; i++) statuses.push((await post({ ...report(), install })).status);
  assert.deepEqual(statuses, [201, 201, 201, 429]);
  const ip = newIp();
  const byIp = [];
  for (let i = 0; i < 11; i++) {
    const r = await fetch(`${h.workerUrl}/reports`, { method: "POST", headers: { "CF-Connecting-IP": ip, "Isocast-Install-Id": newInstall() } });
    byIp.push(r.status);
  }
  assert.deepEqual(byIp, [...Array(10).fill(415), 429]);
});

test("scan: linear-time on adversarial ReDoS inputs", () => {
  // Warm up regex compilation before timing.
  findSecret("a- rtmp:// BEGIN ");
  const cases = [
    ["64K a-", "a-".repeat(65_536), null],
    ["200K a-", "a-".repeat(200_000), null],
    ["50K rtmp://", "rtmp://".repeat(50_000), "a URL with a path (capability URLs must be redacted)"],
    ["50K BEGIN ", "BEGIN ".repeat(50_000), null],
    ["50K key ", "key ".repeat(50_000), null],
    ["50K quoted a_", '"' + "a_".repeat(50_000), null],
  ];
  for (const [label, input, expected] of cases) {
    const t0 = performance.now();
    const got = findSecret(input);
    const ms = performance.now() - t0;
    assert.equal(got, expected, label);
    assert.ok(ms < 50, `${label} took ${ms.toFixed(1)} ms (expected < 50 ms)`);
  }
});

test("scan: exact [redacted] termination, escaped JSON keys, and parity", async () => {
  const clean = [
    '{"stream_key": "[redacted]", "url": "rtmps://live.example.com/[redacted]", "hotkey": "cmd+k"}',
    '{"msg":"{\\"stream_key\\": \\"[redacted]\\"}","x":1}',
    '{"msg":"\\"apikey\\": \\"[redacted]\\""}',
    '{"msg":"token: [redacted] Bearer [redacted]","fields":{"password":"[redacted]"}}',
    '{"msg":"token: [redacted]\\nnext line"}',
    "password='[redacted]' (token: [redacted]) see https://example.com/ and git+https://host/repo",
    '{"stream_key": [redacted]}',
  ];
  for (const text of clean) {
    assert.equal(findSecret(text), null, `expected clean: ${text}`);
  }
  const leaks = [
    ["password: [redacted]SECRET", /credential in text/],
    ['{"stream_key": "[redacted]SECRET"}', /credential field/],
    ['{"stream_key": "[redacted] SECRET"}', /credential field/],
    ['{"stream_key": "[redacted]\nSECRET"}', /credential field/],
    ["password='[redacted]SECRET'", /credential in text/],
    ['password: [redacted]"SECRET"', /credential in text/],
    ['password: "[redacted]""SECRET"', /credential in text/],
    ["password: [redacted])SECRET", /credential in text/],
    ["password: [redacted]\\SECRET", /credential in text/],
    ["https://h.example/[redacted]/SECRET", /URL with a path/],
    ["https://h.example/[redacted]SECRET", /URL with a path/],
    ["https://h.example/[redacted]?x=1", /URL with a path/],
    ['{"msg":"{\\"stream_key\\": \\"SECRET\\"}"}', /credential field/],
    ['{"msg":"{\\"stream_key\\": \\"[redacted]SECRET\\"}"}', /credential field/],
    ['{"msg":"{\\"apikey\\": \\"SECRET\\"}"}', /credential field/],
    ['{"outer":"{\\\\\\"password\\\\\\": \\\\\\"SECRET\\\\\\"}"}', /credential field/],
    ["foo.key: SECRET", /credential in text/],
    ["-----BEGIN " + "RSA PRIVATE KEY-----", /private key/],
    [["abcd", "efgh", "ijkl", "mnop"].join("-"), /Apple app-specific password/],
  ];
  for (const [text, pattern] of leaks) {
    const got = findSecret(text);
    assert.ok(got && pattern.test(got), `expected ${pattern} for ${text}, got ${got}`);
  }
  for (const payload of [
    "password: [redacted]SECRET\n",
    "https://h.example/[redacted]/SECRET\n",
    '{"msg":"{\\"stream_key\\": \\"SECRET\\"}"}\n',
    "password:\nSECRET\n",
    "Bearer\nSECRET\n",
  ]) {
    const r = await post(report({ files: { "logs/leak.log": payload } }));
    assert.equal(r.status, 422, `${payload} -> ${JSON.stringify(r.body)}`);
    assert.ok(!JSON.stringify(r.body).includes("SECRET"));
  }
});

test("scan: StreamScan catches newline-split and chunk-boundary secrets without false positives", async () => {
  const run = (chunks) => {
    const s = new StreamScan();
    for (const c of chunks) s.push(c);
    return s.end();
  };
  const ghp = "ghp_" + "a".repeat(36);
  const bad = [
    [["password:\n", "SECRET\n"], /credential in text/],
    [["Bearer\n", "SECRET\n"], /credential in text/],
    [['"stream_key":\n', '"SECRET"\n'], /credential field/],
    [["password:\n", " ".repeat(70_000), "SECRET"], /credential in text/],
    [["password", " ".repeat(70_000), "i", "s SECRET"], /credential in text/],
    [['"stream_key":', " ".repeat(70_000), '"[red', 'SECRET"'], /credential field/],
    [["x".repeat((64 << 10) - 6) + ghp.slice(0, 6), ghp.slice(6)], /GitHub token/],
    [["x".repeat((512 << 10) - 10) + ghp.slice(0, 10), ghp.slice(10)], /GitHub token/],
    [["x".repeat((8 << 20) - 10) + ghp.slice(0, 10), ghp.slice(10)], /GitHub token/],
    [["x".repeat((64 << 10) - 20) + " password: [redacted]", "SECRET"], /credential in text/],
    [["x".repeat((64 << 10) - 2000) + " https://" + "a".repeat(2000), "/secret"], /URL with a path/],
    [["x".repeat((64 << 10) - 2000) + " git+rtmp://" + "a".repeat(2000) + "/app/live_1234", "567890123456"], /stream URL/],
  ];
  for (const [chunks, pattern] of bad) {
    const got = run(chunks);
    assert.ok(got && pattern.test(got), `expected ${pattern}, got ${got}`);
  }
  const good = [
    ["x".repeat((64 << 10) - 18) + '"stream_key": "[red', 'acted]"'],
    ["x".repeat((64 << 10) - 22) + " https://a.example/[red", "acted]"],
    ["x".repeat((64 << 10) - 3) + "hot", "key: cmd+k"],
    ["x".repeat((64 << 10) - 4) + "git+", "https://host/repo"],
    ["x".repeat((64 << 10) - 10) + '"stream_key":' + " ".repeat(5000) + '"[red', 'acted]"'],
    ["x".repeat((64 << 10) - 2000) + " https://" + "a".repeat(2000) + "/[red", "acted]"],
    ["x".repeat((64 << 10) - 19) + " " + ["abcd", "efgh", "ijkl", "mnop"].join("-"), "z"],
  ];
  for (const chunks of good) {
    assert.equal(run(chunks), null);
  }
  // End-to-end through the worker with a single-line >512 KiB deflated entry.
  const longLine = "x".repeat((512 << 10) - 8) + ghp + "y".repeat(1024);
  const r = await post(report({ files: { "logs/long.log": longLine } }));
  assert.equal(r.status, 422, JSON.stringify(r.body));
  assert.match(r.body.error, /GitHub token/);
});

function buildRawZip(items, { comment = Buffer.alloc(0), eocdPatch, cdTrailing = Buffer.alloc(0), prefix = Buffer.alloc(0) } = {}) {
  const locals = [prefix];
  const central = [];
  let offset = prefix.length;
  for (const item of items) {
    const data = Buffer.isBuffer(item.data) ? item.data : Buffer.from(item.data ?? "");
    const method = item.method ?? 8;
    const packed = item.packed ?? (method === 8 ? deflateRawSync(data) : data);
    const crc = item.crc ?? crc32(data);
    const nameBytes = Buffer.isBuffer(item.name) ? item.name : Buffer.from(item.name);
    const localNameBytes = item.localName !== undefined ? Buffer.from(item.localName) : nameBytes;
    const flags = item.flags ?? 0;
    const localFlags = item.localFlags ?? flags;
    const localMethod = item.localMethod ?? method;
    const size = item.size ?? data.length;
    const compressed = item.compressed ?? packed.length;
    const localSize = item.localSize ?? (flags & 8 ? 0 : size);
    const localCompressed = item.localCompressed ?? (flags & 8 ? 0 : compressed);
    const localCrc = item.localCrc ?? (flags & 8 ? 0 : crc);
    const entryOffset = item.offset ?? offset;
    if (!item.skipLocal) {
      const local = Buffer.alloc(30);
      local.writeUInt32LE(0x04034b50, 0);
      local.writeUInt16LE(20, 4);
      local.writeUInt16LE(localFlags, 6);
      local.writeUInt16LE(localMethod, 8);
      local.writeUInt32LE(localCrc, 14);
      local.writeUInt32LE(localCompressed, 18);
      local.writeUInt32LE(localSize, 22);
      local.writeUInt16LE(localNameBytes.length, 26);
      locals.push(local, localNameBytes, packed);
      offset += 30 + localNameBytes.length + packed.length;
      if (flags & 8) {
        const desc = Buffer.alloc(16);
        desc.writeUInt32LE(0x08074b50, 0);
        desc.writeUInt32LE(crc, 4);
        desc.writeUInt32LE(compressed, 8);
        desc.writeUInt32LE(size, 12);
        locals.push(desc);
        offset += 16;
      }
    }
    const cd = Buffer.alloc(46);
    cd.writeUInt32LE(0x02014b50, 0);
    cd.writeUInt16LE(item.madeBy ?? 20, 4);
    cd.writeUInt16LE(20, 6);
    cd.writeUInt16LE(flags, 8);
    cd.writeUInt16LE(method, 10);
    cd.writeUInt32LE(crc, 16);
    cd.writeUInt32LE(item.cdCompressed ?? compressed, 20);
    cd.writeUInt32LE(item.cdSize ?? size, 24);
    cd.writeUInt16LE(nameBytes.length, 28);
    cd.writeUInt16LE(item.cdExtraLen ?? 0, 30);
    cd.writeUInt16LE(item.cdCommentLen ?? 0, 32);
    cd.writeUInt16LE(item.diskStart ?? 0, 34);
    cd.writeUInt32LE(item.externalAttr ?? 0, 38);
    cd.writeUInt32LE(item.cdOffset ?? entryOffset, 42);
    central.push(cd, nameBytes);
  }
  const cdBytes = Buffer.concat([...central, cdTrailing]);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(items.length, 8);
  end.writeUInt16LE(items.length, 10);
  end.writeUInt32LE(cdBytes.length, 12);
  end.writeUInt32LE(offset, 16);
  end.writeUInt16LE(comment.length, 20);
  if (eocdPatch) eocdPatch(end, offset, cdBytes.length);
  return Buffer.concat([...locals, cdBytes, end, comment]);
}

test("zip: accepts Unix regular file (0600) and data-descriptor entries", async () => {
  const issue = issueText();
  const base = report({ issue });
  const unixZip = buildRawZip([
    { name: "ISSUE.md", data: issue, madeBy: (3 << 8) | 20, externalAttr: (0o100600 << 16) >>> 0 },
    { name: "logs/a.log", data: "ok\n", flags: 0x0808, madeBy: (3 << 8) | 20, externalAttr: (0o100600 << 16) >>> 0 },
  ]);
  const r = await post({ zip: unixZip, fields: base.fields });
  assert.equal(r.status, 201, JSON.stringify(r.body));
});

test("zip: rejects EOCD tricks, multi-disk, zip64, bad CD bounds, and oversized CD", async () => {
  const issue = issueText();
  const { fields } = report({ issue });
  const clean = buildRawZip([{ name: "ISSUE.md", data: issue }]);
  // Fake EOCD embedded inside the real EOCD's comment (both mid-comment and at EOF).
  const fakeEocd = Buffer.from(clean.subarray(clean.length - 22));
  const midComment = buildRawZip([{ name: "ISSUE.md", data: issue }], {
    comment: Buffer.concat([fakeEocd, Buffer.from("tail")]),
  });
  const eofComment = buildRawZip([{ name: "ISSUE.md", data: issue }], { comment: fakeEocd });
  const badCommentLen = Buffer.from(clean);
  badCommentLen.writeUInt16LE(5, badCommentLen.length - 2);
  const trailingJunk = Buffer.concat([clean, Buffer.from("junk")]);
  const plainComment = buildRawZip([{ name: "ISSUE.md", data: issue }], { comment: Buffer.from("hi") });
  const cases = [
    ["fake EOCD mid-comment", midComment, /archive comments/],
    ["fake EOCD at EOF", eofComment, /ambiguous/],
    ["wrong commentLen", badCommentLen, /no valid end of central directory/],
    ["trailing bytes", trailingJunk, /no valid end of central directory/],
    ["non-empty comment", plainComment, /archive comments/],
    ["disk=1", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt16LE(1, 4) }), /multi-disk/],
    ["cdDisk=1", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt16LE(1, 6) }), /multi-disk/],
    ["diskCount mismatch", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt16LE(0, 8) }), /multi-disk/],
    ["cd diskStart=1", buildRawZip([{ name: "ISSUE.md", data: issue, diskStart: 1 }]), /multi-disk/],
    ["zip64 count", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt16LE(0xffff, 10) }), /zip64/],
    ["zip64 cdSize", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt32LE(0xffffffff, 12) }), /zip64/],
    ["zip64 cdOffset", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt32LE(0xffffffff, 16) }), /zip64/],
    ["zip64 entry compressed", buildRawZip([{ name: "ISSUE.md", data: issue, cdCompressed: 0xffffffff }]), /zip64/],
    ["zip64 entry size", buildRawZip([{ name: "ISSUE.md", data: issue, cdSize: 0xffffffff }]), /zip64/],
    ["zip64 entry offset", buildRawZip([{ name: "ISSUE.md", data: issue, cdOffset: 0xffffffff }]), /zip64/],
    ["zip64 diskStart", buildRawZip([{ name: "ISSUE.md", data: issue, diskStart: 0xffff }]), /zip64/],
    ["cdOffset+cdSize mismatch", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e, off) => e.writeUInt32LE(off - 1, 16) }), /out of range/],
    ["cdSize > 2 MiB", buildRawZip([{ name: "ISSUE.md", data: issue }], { eocdPatch: (e) => e.writeUInt32LE((2 << 20) + 1, 12) }), /larger than 2 MiB/],
    ["truncated CD extra", buildRawZip([{ name: "ISSUE.md", data: issue, cdExtraLen: 99 }]), /malformed central directory/],
    ["trailing CD bytes", buildRawZip([{ name: "ISSUE.md", data: issue }], { cdTrailing: Buffer.from([0, 0]) }), /malformed central directory/],
  ];
  for (const [label, zip, pattern] of cases) {
    const r = await post({ zip, fields });
    assert.equal(r.status, 400, `${label}: ${JSON.stringify(r.body)}`);
    assert.match(r.body.error, pattern, label);
  }
});

test("zip: rejects unsafe paths, symlinks, duplicates, overlaps, header mismatches, and oversized ISSUE.md", async () => {
  const issue = issueText();
  const { fields } = report({ issue });
  const badNames = ["../x", "logs/../../x", "/etc/passwd", "logs\\x", "logs/a\0b", "logs/a\nb", "logs//x", "./x", "logs/", "C:x", "\uFEFFISSUE.md"];
  for (const name of badNames) {
    const zip = buildRawZip([{ name: "ISSUE.md", data: issue }, { name, data: "x" }]);
    const r = await post({ zip, fields });
    assert.equal(r.status, 400, `${JSON.stringify(name)}: ${JSON.stringify(r.body)}`);
    assert.match(r.body.error, /unsafe entry path/);
  }
  // Build a genuine overlapping archive where entry "b" sits inside stored entry "a".
  const innerData = Buffer.from("hi");
  const innerName = Buffer.from("b");
  const innerLocal = Buffer.alloc(30);
  innerLocal.writeUInt32LE(0x04034b50, 0);
  innerLocal.writeUInt16LE(20, 4);
  innerLocal.writeUInt32LE(crc32(innerData), 14);
  innerLocal.writeUInt32LE(innerData.length, 18);
  innerLocal.writeUInt32LE(innerData.length, 22);
  innerLocal.writeUInt16LE(innerName.length, 26);
  const outerPayload = Buffer.concat([innerLocal, innerName, innerData]);
  const issuePacked = deflateRawSync(Buffer.from(issue));
  const aOffset = 30 + Buffer.byteLength("ISSUE.md") + issuePacked.length;
  const bOffset = aOffset + 30 + 1;
  const overlapping = buildRawZip([
    { name: "ISSUE.md", data: issue, packed: issuePacked },
    { name: "a", method: 0, data: outerPayload },
    { name: "b", method: 0, data: innerData, offset: bOffset, skipLocal: true },
  ]);
  const bomb64m = deflateRawSync(Buffer.alloc(64 << 20));
  const bomb300k = deflateRawSync(Buffer.alloc(300 << 10, 0x41));
  const cases = [
    ["unix symlink", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "link", data: "/etc/passwd", madeBy: (3 << 8) | 20, externalAttr: (0o120777 << 16) >>> 0 }]), /symlink/],
    ["dos-tagged symlink", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "link", data: "/etc/passwd", externalAttr: (0o120777 << 16) >>> 0 }]), /symlink/],
    ["unix dir mode", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "dir", data: "", externalAttr: (0o040755 << 16) >>> 0 }]), /not a regular file/],
    ["dos dir attr", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "dir", data: "", externalAttr: 0x10 }]), /not a regular file/],
    ["unix fifo", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "pipe", data: "", externalAttr: (0o010644 << 16) >>> 0 }]), /not a regular file/],
    ["dup ISSUE.md", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "ISSUE.md", data: issue }]), /duplicate entry/],
    ["case dup issue.md", buildRawZip([{ name: "ISSUE.md", data: issue }, { name: "issue.md", data: "x" }]), /duplicate entry/],
    ["overlapping entries", overlapping, /overlaps/],
    ["shared local offset", buildRawZip([{ name: "ISSUE.md", data: issue, packed: issuePacked }, { name: "other.md", data: issue, packed: issuePacked, offset: 0, skipLocal: true }]), /local header does not match/],
    ["leading gap bytes", buildRawZip([{ name: "ISSUE.md", data: issue }], { prefix: Buffer.from("PAD") }), /unexpected bytes/],
    ["local method mismatch", buildRawZip([{ name: "ISSUE.md", data: issue, localMethod: 0 }]), /local header does not match/],
    ["local flags mismatch", buildRawZip([{ name: "ISSUE.md", data: issue, localFlags: 0x0800 }]), /local header does not match/],
    ["local name mismatch", buildRawZip([{ name: "ISSUE.md", data: issue, localName: "OTHER.md" }]), /local header does not match/],
    ["local size mismatch", buildRawZip([{ name: "ISSUE.md", data: issue, localSize: 1 }]), /local header does not match/],
    ["ISSUE.md 64 MiB declared", buildRawZip([{ name: "ISSUE.md", packed: bomb64m, size: 64 << 20, crc: 0 }]), /ISSUE\.md is larger than 256 KiB/],
    ["ISSUE.md undeclared >256 KiB", buildRawZip([{ name: "ISSUE.md", packed: bomb300k, size: 100, crc: 0 }]), /expands past its declared size/],
    ["ISSUE.md shorter than declared", buildRawZip([{ name: "ISSUE.md", data: issue, size: Buffer.byteLength(issue) + 10 }]), /does not match its declared size/],
  ];
  for (const [label, zip, pattern] of cases) {
    const r = await post({ zip, fields });
    assert.equal(r.status, 400, `${label}: ${JSON.stringify(r.body)}`);
    assert.match(r.body.error, pattern, label);
  }
});

test("triage and Content-Length: non-object triage returns 400, empty Content-Length refused", async () => {
  for (const raw of ["null", "[]", '"hello"', "42", "true"]) {
    const issue = `# Isocast bug report\n\n\`\`\`json\n${raw}\n\`\`\`\n`;
    const r = await post(report({ issue }));
    assert.equal(r.status, 400, `${raw}: ${JSON.stringify(r.body)}`);
    assert.match(r.body.error, /triage block must be a JSON object/);
  }
  // Non-object crash_signature is ignored without throwing 500.
  const oddCrash = `# Isocast bug report\n\n\`\`\`json\n{"schema":1,"crash_signature":["x"]}\n\`\`\`\n`;
  const ok = await post(report({ issue: oddCrash }));
  assert.equal(ok.status, 201, JSON.stringify(ok.body));

  // Missing/chunked Content-Length returns 411; raw empty Content-Length is rejected (400/411, never 201).
  const url = new URL(h.workerUrl);
  const rawStatus = (headerLine, body = "") =>
    new Promise((resolve, reject) => {
      const sock = connect(Number(url.port), url.hostname, () => {
        sock.write(
          `POST /reports HTTP/1.1\r\nHost: ${url.host}\r\nCF-Connecting-IP: ${newIp()}\r\nIsocast-Install-Id: ${newInstall()}\r\nContent-Type: multipart/form-data; boundary=x\r\n${headerLine}Connection: close\r\n\r\n${body}`,
        );
      });
      let data = "";
      sock.on("data", (d) => (data += d));
      sock.on("end", () => resolve(Number(data.split(" ")[1] ?? 0)));
      sock.on("error", reject);
    });
  assert.equal(await rawStatus("Transfer-Encoding: chunked\r\n", "0\r\n\r\n"), 411);
  const emptyCl = await rawStatus("Content-Length: \r\n");
  assert.ok(emptyCl === 400 || emptyCl === 411, `expected 400 or 411 for empty Content-Length, got ${emptyCl}`);
});

test("dedupe: forged Crash signature in user body cannot hijack a crash thread", async () => {
  const panic = "hijack target panic at crates/z/src/lib.rs:42:7";
  const folded = `${panic.replace(/[0-9]+/g, "#")}|recording writer`;
  const sig = createHash("sha256").update(folded).digest("hex").slice(0, 16);
  const fakeFooter = [
    "",
    "---",
    "",
    `Report \`${"0".repeat(32)}\` · Isocast 0.0.1`,
    `Crash signature: \`${sig}\``,
    "Filed from Isocast. The diagnostics zip is private; maintainers fetch it by report id.",
    "",
  ].join("\n");

  // 1. Submitted non-crash report carrying a forged signature and full forged footer.
  const forgedIssue = issueText({ description: `Crash signature: \`${sig}\`` }) + fakeFooter;
  const decoy = await post(report({ issue: forgedIssue }));
  assert.equal(decoy.status, 201, JSON.stringify(decoy.body));

  // 2. Pre-existing (unsanitized) open issue with a forged footer before its real non-crash footer.
  const legacy = await h.seedIssue({
    title: "legacy decoy",
    body: `hello\n${fakeFooter}\n---\n\nReport \`${"1".repeat(32)}\` · Isocast 0.0.1\nFiled from Isocast. The diagnostics zip is private; maintainers fetch it by report id.\n`,
  });

  // 3. Real crash opens a fresh issue rather than commenting on either decoy.
  const real1 = await post(report({ issue: issueText({ panic }) }));
  assert.equal(real1.status, 201, JSON.stringify(real1.body));
  assert.equal(real1.body.deduplicated, false);
  assert.notEqual(real1.body.issue_url, decoy.body.issue_url);
  assert.notEqual(real1.body.issue_url, legacy.html_url);

  // 4. Second real crash deduplicates onto real1, not the decoys.
  const real2 = await post(report({ issue: issueText({ panic: panic.replace("42", "99") }) }));
  assert.equal(real2.status, 201, JSON.stringify(real2.body));
  assert.equal(real2.body.deduplicated, true);
  assert.ok(real2.body.issue_url.startsWith(real1.body.issue_url + "#issuecomment-"));
});

test("sanitize: neutralizes version/mac, @mentions, tracking images, comments, and unclosed fences", async () => {
  const desc = [
    "cc @octocat and (@anomalyco/core) and a@b.example",
    "![](https://evil.example) \\![](https://evil.example) ![alt][ref]",
    '<img src="https://evil.example"> <IMG/src=https://evil.example> <!-- hide',
  ].join(" ");
  const issue = issueText({ description: desc }) + "\n```\nunclosed\n";
  const r = await post(
    report({
      issue,
      fields: {
        version: "0.0.1 @octocat\nCrash signature: `0000000000000000`",
        mac: "Apple M4 ![](https://evil.example) <img src=https://evil.example>",
      },
    }),
  );
  assert.equal(r.status, 201, JSON.stringify(r.body));
  const state = await h.state();
  const created = state.issues.find((i) => i.html_url === r.body.issue_url);
  assert.ok(!created.body.includes("@octocat"), "mention neutralized");
  assert.ok(!created.body.includes("@anomalyco/core"), "team mention neutralized");
  assert.ok(created.body.includes("a@b.example"), "email-like token preserved");
  assert.ok(!created.body.includes("!["), "markdown image neutralized");
  assert.ok(!/<img\b/i.test(created.body), "HTML img neutralized");
  assert.ok(!created.body.includes("<!--"), "HTML comment neutralized");
  assert.ok(created.body.includes("unclosed\n```\n\n---\n\nReport `"), "unclosed fence closed before footer");
  const tail = created.body.slice(created.body.lastIndexOf("\n---\n\n"));
  assert.ok(!tail.includes("Crash signature:"), "version cannot inject a crash signature line");
  assert.ok(!tail.includes("https://"), "mac cannot inject a URL");
  assert.ok(!tail.includes("@"), "version/mac cannot inject @");
});

test("daily quota: caps global reports and bytes across IPs and install ids", async () => {
  const q = await start({ port: 8798, vars: { DAILY_REPORT_LIMIT: "2" } });
  try {
    // Fire 3 concurrently to exercise R2 conditional-write (If-None-Match / etagMatches).
    const results = await Promise.all([
      post({ ...report(), target: q }),
      post({ ...report(), target: q }),
      post({ ...report(), target: q }),
    ]);
    const ok = results.filter((r) => r.status === 201).length;
    const limited = results.filter((r) => r.status === 429).length;
    assert.equal(ok, 2, JSON.stringify(results));
    assert.equal(limited, 1, JSON.stringify(results));
    const fourth = await post({ ...report(), target: q });
    assert.equal(fourth.status, 429, JSON.stringify(fourth.body));
    assert.match(fourth.body.error, /daily report limit reached/);
    const zips = (await q.objects()).filter((k) => k.startsWith("reports/"));
    assert.equal(zips.length, 2);
  } finally {
    await q.stop();
  }

  const sample = report();
  const qb = await start({ port: 8799, vars: { DAILY_BYTE_LIMIT: String(sample.zip.length + 10) } });
  try {
    assert.equal((await post({ ...sample, target: qb })).status, 201);
    const second = await post({ ...sample, target: qb });
    assert.equal(second.status, 429, JSON.stringify(second.body));
    assert.match(second.body.error, /daily report limit reached/);
  } finally {
    await qb.stop();
  }
});
