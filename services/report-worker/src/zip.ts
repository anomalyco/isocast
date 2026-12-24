// Just enough of the zip format to read an Isocast report: the central
// directory, stored and deflated entries, no encryption, no zip64, no
// multi-disk archives, no archive comments, and only unique safe relative
// regular files covering [0, cdOffset) without overlaps or gaps. Entries are
// streamed one at a time from the uploaded Blob with a strict bound on
// expanded bytes.

export interface Entry {
  name: string;
  method: number;
  compressed: number;
  size: number;
  offset: number;
  dataStart: number;
}

export const MAX_ENTRIES = 2000;
export const MAX_CD_BYTES = 2 << 20;
export const MAX_ENTRY_BYTES = 64 << 20;
export const MAX_TOTAL_BYTES = 160 << 20;
const MAX_NAME_BYTES = 1024;

export class ZipError extends Error {}

async function bytes(blob: Blob, start: number, end: number): Promise<DataView> {
  return new DataView(await blob.slice(start, end).arrayBuffer());
}

function isSafePath(name: string): boolean {
  if (!name || name.includes("\\") || name.includes("\uFEFF")) return false;
  if (/[\x00-\x1f\x7f]/.test(name) || /^[A-Za-z]:/.test(name)) return false;
  for (const part of name.split("/")) {
    if (part === "" || part === "." || part === "..") return false;
  }
  return true;
}

function equalBytes(a: Uint8Array, b: Uint8Array): boolean {
  if (a.byteLength !== b.byteLength) return false;
  for (let i = 0; i < a.byteLength; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

interface CdRecord {
  name: string;
  nameBytes: Uint8Array;
  flags: number;
  method: number;
  crc: number;
  compressed: number;
  size: number;
  offset: number;
}

export async function entries(zip: Blob): Promise<Entry[]> {
  if (zip.size < 22) throw new ZipError("zip: not a zip archive (no end of central directory)");
  const tailStart = Math.max(0, zip.size - (22 + 0xffff));
  const tail = await bytes(zip, tailStart, zip.size);
  let eocd = -1;
  for (let i = tail.byteLength - 22; i >= 0; i--) {
    if (tail.getUint32(i, true) !== 0x06054b50) continue;
    const commentLen = tail.getUint16(i + 20, true);
    if (i + 22 + commentLen !== tail.byteLength) continue;
    if (eocd >= 0) throw new ZipError("zip: ambiguous end of central directory");
    eocd = i;
  }
  if (eocd < 0) throw new ZipError("zip: not a zip archive (no valid end of central directory at EOF)");
  if (tail.getUint16(eocd + 20, true) !== 0) {
    throw new ZipError("zip: archive comments are not accepted");
  }
  const disk = tail.getUint16(eocd + 4, true);
  const cdDisk = tail.getUint16(eocd + 6, true);
  const diskCount = tail.getUint16(eocd + 8, true);
  const count = tail.getUint16(eocd + 10, true);
  const cdSize = tail.getUint32(eocd + 12, true);
  const cdOffset = tail.getUint32(eocd + 16, true);
  if (
    disk === 0xffff ||
    cdDisk === 0xffff ||
    diskCount === 0xffff ||
    count === 0xffff ||
    cdSize === 0xffffffff ||
    cdOffset === 0xffffffff
  ) {
    throw new ZipError("zip: zip64 archives are not accepted");
  }
  if (disk !== 0 || cdDisk !== 0 || diskCount !== count) {
    throw new ZipError("zip: multi-disk archives are not accepted");
  }
  if (count > MAX_ENTRIES) throw new ZipError(`zip: more than ${MAX_ENTRIES} entries`);
  if (cdSize > MAX_CD_BYTES) throw new ZipError(`zip: central directory larger than ${MAX_CD_BYTES >> 20} MiB`);
  const eocdOffset = tailStart + eocd;
  if (cdOffset + cdSize !== eocdOffset) throw new ZipError("zip: central directory out of range");

  const cd = await bytes(zip, cdOffset, cdOffset + cdSize);
  // ignoreBOM: true preserves a leading U+FEFF so it cannot alias ISSUE.md.
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  const records: CdRecord[] = [];
  const seenNames = new Set<string>();
  let at = 0;
  let total = 0;
  for (let i = 0; i < count; i++) {
    if (at + 46 > cd.byteLength || cd.getUint32(at, true) !== 0x02014b50) {
      throw new ZipError("zip: malformed central directory");
    }
    const flags = cd.getUint16(at + 8, true);
    const method = cd.getUint16(at + 10, true);
    const crc = cd.getUint32(at + 16, true);
    const compressed = cd.getUint32(at + 20, true);
    const size = cd.getUint32(at + 24, true);
    const nameLength = cd.getUint16(at + 28, true);
    const extraLength = cd.getUint16(at + 30, true);
    const commentLength = cd.getUint16(at + 32, true);
    const diskStart = cd.getUint16(at + 34, true);
    const externalAttr = cd.getUint32(at + 38, true);
    const offset = cd.getUint32(at + 42, true);
    const nextAt = at + 46 + nameLength + extraLength + commentLength;
    if (nextAt > cd.byteLength) throw new ZipError("zip: malformed central directory");
    if (compressed === 0xffffffff || size === 0xffffffff || offset === 0xffffffff || diskStart === 0xffff) {
      throw new ZipError("zip: zip64 archives are not accepted");
    }
    if (diskStart !== 0) throw new ZipError("zip: multi-disk archives are not accepted");
    if (nameLength === 0 || nameLength > MAX_NAME_BYTES) throw new ZipError("zip: unsafe entry path");
    const nameBytes = new Uint8Array(cd.buffer, cd.byteOffset + at + 46, nameLength);
    let name: string;
    try {
      name = decoder.decode(nameBytes);
    } catch {
      throw new ZipError("zip: entry name is not valid UTF-8");
    }
    if (!isSafePath(name)) throw new ZipError("zip: unsafe entry path");
    // Case-insensitive uniqueness avoids collisions when extracted on macOS/Windows.
    const key = name.toLowerCase();
    if (seenNames.has(key)) throw new ZipError(`zip: duplicate entry ${name}`);
    seenNames.add(key);

    const fileType = (externalAttr >>> 16) & 0xf000;
    if (fileType === 0xa000) throw new ZipError(`zip: ${name} is a symlink`);
    if ((fileType !== 0 && fileType !== 0x8000) || (externalAttr & 0x10) !== 0) {
      throw new ZipError(`zip: ${name} is not a regular file`);
    }
    if (flags & 0x41) throw new ZipError(`zip: ${name} is encrypted`);
    if (method !== 0 && method !== 8) throw new ZipError(`zip: ${name} uses an unsupported compression method`);
    if (method === 0 && compressed !== size) throw new ZipError(`zip: ${name} stored size mismatch`);
    if (size > MAX_ENTRY_BYTES) throw new ZipError(`zip: ${name} expands past ${MAX_ENTRY_BYTES >> 20} MiB`);
    total += size;
    if (total > MAX_TOTAL_BYTES) throw new ZipError(`zip: contents expand past ${MAX_TOTAL_BYTES >> 20} MiB`);
    records.push({ name, nameBytes, flags, method, crc, compressed, size, offset });
    at = nextAt;
  }
  if (at !== cd.byteLength) throw new ZipError("zip: malformed central directory");

  const out: Entry[] = [];
  const ranges: { name: string; start: number; end: number }[] = [];
  for (const r of records) {
    const headerEnd = r.offset + 30 + r.nameBytes.byteLength;
    if (headerEnd > cdOffset) throw new ZipError(`zip: ${r.name} out of range`);
    const local = await bytes(zip, r.offset, headerEnd);
    if (local.byteLength < 30 + r.nameBytes.byteLength || local.getUint32(0, true) !== 0x04034b50) {
      throw new ZipError(`zip: ${r.name} has no local header`);
    }
    const localFlags = local.getUint16(6, true);
    const localMethod = local.getUint16(8, true);
    const localCrc = local.getUint32(14, true);
    const localCompressed = local.getUint32(18, true);
    const localSize = local.getUint32(22, true);
    const localNameLength = local.getUint16(26, true);
    const localExtraLength = local.getUint16(28, true);
    const localName = new Uint8Array(local.buffer, local.byteOffset + 30, r.nameBytes.byteLength);
    if (
      localFlags !== r.flags ||
      localMethod !== r.method ||
      localNameLength !== r.nameBytes.byteLength ||
      !equalBytes(localName, r.nameBytes)
    ) {
      throw new ZipError(`zip: ${r.name} local header does not match central directory`);
    }
    const dataStart = headerEnd + localExtraLength;
    const dataEnd = dataStart + r.compressed;
    if (dataEnd > cdOffset) throw new ZipError(`zip: ${r.name} out of range`);

    let recordEnd = dataEnd;
    if (r.flags & 0x08) {
      if (localCrc !== 0 || localCompressed !== 0 || localSize !== 0) {
        throw new ZipError(`zip: ${r.name} local header does not match central directory`);
      }
      const desc = await bytes(zip, dataEnd, Math.min(cdOffset, dataEnd + 16));
      if (
        desc.byteLength >= 16 &&
        desc.getUint32(0, true) === 0x08074b50 &&
        desc.getUint32(4, true) === r.crc &&
        desc.getUint32(8, true) === r.compressed &&
        desc.getUint32(12, true) === r.size
      ) {
        recordEnd = dataEnd + 16;
      } else if (
        desc.byteLength >= 12 &&
        desc.getUint32(0, true) === r.crc &&
        desc.getUint32(4, true) === r.compressed &&
        desc.getUint32(8, true) === r.size
      ) {
        recordEnd = dataEnd + 12;
      } else {
        throw new ZipError(`zip: ${r.name} data descriptor does not match central directory`);
      }
    } else {
      if (localCompressed === 0xffffffff || localSize === 0xffffffff) {
        throw new ZipError("zip: zip64 archives are not accepted");
      }
      if (localCrc !== r.crc || localCompressed !== r.compressed || localSize !== r.size) {
        throw new ZipError(`zip: ${r.name} local header does not match central directory`);
      }
    }
    ranges.push({ name: r.name, start: r.offset, end: recordEnd });
    out.push({ name: r.name, method: r.method, compressed: r.compressed, size: r.size, offset: r.offset, dataStart });
  }

  ranges.sort((a, b) => a.start - b.start || a.end - b.end);
  let cursor = 0;
  for (const r of ranges) {
    if (r.start < cursor) throw new ZipError(`zip: ${r.name} overlaps another entry`);
    if (r.start > cursor) throw new ZipError("zip: unexpected bytes outside entries");
    cursor = r.end;
  }
  if (cursor !== cdOffset) throw new ZipError("zip: unexpected bytes outside entries");
  return out;
}

/** The entry's contents as a stream of UTF-8 text, strictly matching its declared size. */
export async function text(zip: Blob, entry: Entry, maxBytes?: number): Promise<ReadableStream<string>> {
  if (maxBytes !== undefined && entry.size > maxBytes) {
    throw new ZipError(`zip: ${entry.name} is larger than ${maxBytes} bytes`);
  }
  const cap = maxBytes === undefined ? entry.size : Math.min(entry.size, maxBytes);
  if (entry.dataStart + entry.compressed > zip.size) throw new ZipError(`zip: ${entry.name} out of range`);
  let stream = zip.slice(entry.dataStart, entry.dataStart + entry.compressed).stream() as ReadableStream<Uint8Array>;
  if (entry.method === 8) {
    stream = stream.pipeThrough(new DecompressionStream("deflate-raw"));
  }
  let seen = 0;
  const limit = new TransformStream<Uint8Array, Uint8Array>({
    transform(chunk, controller) {
      seen += chunk.byteLength;
      if (seen > cap) {
        controller.error(new ZipError(`zip: ${entry.name} expands past its declared size`));
        return;
      }
      controller.enqueue(chunk);
    },
    flush(controller) {
      if (seen !== entry.size) {
        controller.error(new ZipError(`zip: ${entry.name} does not match its declared size`));
      }
    },
  });
  return stream.pipeThrough(limit).pipeThrough(new TextDecoderStream());
}

/** A whole (small) entry as text, capped at `maxBytes` uncompressed bytes. */
export async function readText(zip: Blob, entry: Entry, maxBytes: number): Promise<string> {
  const chunks: string[] = [];
  const reader = (await text(zip, entry, maxBytes)).getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return chunks.join("");
    chunks.push(value);
  }
}
