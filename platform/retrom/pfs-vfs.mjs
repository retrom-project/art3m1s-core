// Retrom Artemis PFS VFS (MPL-2.0).
// Generic on-demand reader for loose files, PF2/PF6/PF8 base + patch archives,
// and sequential raw split-volume continuations over Retrom's bounded readFile().

const utf8Fatal = new TextDecoder("utf-8", {fatal: true});
const shiftJis = new TextDecoder("shift-jis");
const gbk = new TextDecoder("gbk");

const MAX_READ_CHUNK = 4 * 1024 * 1024;
const MAX_INDEX_BYTES = 64 * 1024 * 1024;

export function normalizeVfsKey(raw) {
  let key = String(raw ?? "").replace(/\\/g, "/").replace(/^\/+/, "");
  while (key.startsWith("./")) key = key.slice(2);
  key = key.replace(/\/+/g, "/");
  return key.toLowerCase();
}

export function sha1(bytes) {
  const len = bytes.length;
  const bitLenHi = Math.floor((len * 8) / 0x100000000);
  const bitLenLo = (len * 8) >>> 0;
  const paddedLen = ((len + 9 + 63) & ~63);
  const buf = new Uint8Array(paddedLen);
  buf.set(bytes);
  buf[len] = 0x80;
  const dv = new DataView(buf.buffer);
  dv.setUint32(paddedLen - 8, bitLenHi, false);
  dv.setUint32(paddedLen - 4, bitLenLo, false);

  let h0 = 0x67452301;
  let h1 = 0xefcdab89;
  let h2 = 0x98badcfe;
  let h3 = 0x10325476;
  let h4 = 0xc3d2e1f0;
  const w = new Int32Array(80);

  for (let off = 0; off < paddedLen; off += 64) {
    for (let i = 0; i < 16; i++) w[i] = dv.getInt32(off + i * 4, false);
    for (let i = 16; i < 80; i++) {
      const t = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16];
      w[i] = (t << 1) | (t >>> 31);
    }
    let a = h0, b = h1, c = h2, d = h3, e = h4;
    for (let i = 0; i < 80; i++) {
      let f, k;
      if (i < 20) {
        f = (b & c) | (~b & d);
        k = 0x5a827999;
      } else if (i < 40) {
        f = b ^ c ^ d;
        k = 0x6ed9eba1;
      } else if (i < 60) {
        f = (b & c) | (b & d) | (c & d);
        k = 0x8f1bbcdc;
      } else {
        f = b ^ c ^ d;
        k = 0xca62c1d6;
      }
      const temp = (((a << 5) | (a >>> 27)) + f + e + k + w[i]) | 0;
      e = d;
      d = c;
      c = (b << 30) | (b >>> 2);
      b = a;
      a = temp;
    }
    h0 = (h0 + a) | 0;
    h1 = (h1 + b) | 0;
    h2 = (h2 + c) | 0;
    h3 = (h3 + d) | 0;
    h4 = (h4 + e) | 0;
  }

  const out = new Uint8Array(20);
  const outDv = new DataView(out.buffer);
  outDv.setUint32(0, h0 >>> 0, false);
  outDv.setUint32(4, h1 >>> 0, false);
  outDv.setUint32(8, h2 >>> 0, false);
  outDv.setUint32(12, h3 >>> 0, false);
  outDv.setUint32(16, h4 >>> 0, false);
  return out;
}

function decodeEntryName(bytes) {
  let end = bytes.length;
  while (end > 0 && bytes[end - 1] === 0) end--;
  const slice = end === bytes.length ? bytes : bytes.subarray(0, end);
  try {
    return utf8Fatal.decode(slice);
  } catch {
    const sjis = shiftJis.decode(slice);
    if (!sjis.includes("\ufffd")) return sjis;
    const alt = gbk.decode(slice);
    return alt.includes("\ufffd") ? sjis : alt;
  }
}

function parsePfsMagic(header) {
  if (header.length < 7 || header[0] !== 0x70 || header[1] !== 0x66) return null;
  if (header[2] === 0x38) return "pf8";
  if (header[2] === 0x36) return "pf6";
  if (header[2] === 0x32) return "pf2";
  return null;
}

function classifyArchiveFile(path) {
  const norm = path.replace(/\\/g, "/");
  if (norm.includes("/")) return null;
  const lower = norm.toLowerCase();
  if (lower.endsWith(".pfs")) {
    return {kind: "base", stem: lower.slice(0, -4), suffix: -1, path};
  }
  const match = lower.match(/^(.+)\.pfs\.(\d+)$/);
  if (match) {
    return {kind: "numbered", stem: match[1], suffix: Number.parseInt(match[2], 10), path};
  }
  return null;
}

async function readChunked(readFile, path, offset, length) {
  if (length <= 0) return new Uint8Array(0);
  if (length <= MAX_READ_CHUNK) return readFile(path, offset, length);
  const out = new Uint8Array(length);
  let pos = 0;
  while (pos < length) {
    const take = Math.min(MAX_READ_CHUNK, length - pos);
    const chunk = await readFile(path, offset + pos, take);
    out.set(chunk, pos);
    pos += chunk.length;
    if (chunk.length < take) return out.subarray(0, pos);
  }
  return out;
}

async function readSegments(readFile, segments, offset, length) {
  if (length <= 0) return new Uint8Array(0);
  const out = new Uint8Array(length);
  let written = 0;
  let cur = offset;
  while (written < length) {
    let seg = null;
    for (const candidate of segments) {
      if (cur >= candidate.start && cur < candidate.end) {
        seg = candidate;
        break;
      }
    }
    if (!seg) break;
    const avail = seg.end - cur;
    const take = Math.min(length - written, avail);
    const chunk = await readChunked(readFile, seg.path, cur - seg.start, take);
    out.set(chunk, written);
    written += chunk.length;
    cur += chunk.length;
    if (chunk.length < take) break;
  }
  return written === length ? out : out.subarray(0, written);
}

function parsePfsIndex(indexBytes, magic) {
  if (indexBytes.length < 4) throw new Error("ARTEMIS_PFS_INDEX_TRUNCATED");
  const dv = new DataView(indexBytes.buffer, indexBytes.byteOffset, indexBytes.byteLength);
  const count = dv.getUint32(0, true);
  let pos = 4;
  const entries = [];
  for (let i = 0; i < count; i++) {
    if (pos + 4 > indexBytes.length) throw new Error("ARTEMIS_PFS_INDEX_TRUNCATED");
    const nameLen = dv.getUint32(pos, true);
    pos += 4;
    if (pos + nameLen + 12 > indexBytes.length) throw new Error("ARTEMIS_PFS_INDEX_TRUNCATED");
    const name = decodeEntryName(indexBytes.subarray(pos, pos + nameLen));
    pos += nameLen + 4;
    const offset = dv.getUint32(pos, true);
    const size = dv.getUint32(pos + 4, true);
    pos += 8;
    entries.push({name, offset, size});
  }
  const key = magic === "pf8" ? sha1(indexBytes) : null;
  return {entries, key};
}

export async function openPfsVfs(files, readFile) {
  const baseArchives = [];
  const numberedCandidates = [];
  const looseFiles = [];

  for (const file of files) {
    if (!file || typeof file.path !== "string" || !Number.isSafeInteger(file.sizeBytes) || file.sizeBytes < 0) {
      continue;
    }
    const info = classifyArchiveFile(file.path);
    if (!info) {
      looseFiles.push(file);
    } else if (info.kind === "base") {
      baseArchives.push({...info, sizeBytes: file.sizeBytes});
    } else {
      numberedCandidates.push({...info, sizeBytes: file.sizeBytes});
    }
  }

  // Probe headers of numbered .pfs.<digits> files to separate independent patch archives
  // (which start with pf2/pf6/pf8) from raw split-volume continuations.
  const patchArchives = [];
  const rawSplitsByStem = new Map();
  for (const item of numberedCandidates) {
    let magic = null;
    let header = null;
    if (item.sizeBytes >= 7) {
      header = await readFile(item.path, 0, 7);
      magic = parsePfsMagic(header);
    }
    if (magic) {
      patchArchives.push({...item, magic, header});
    } else {
      const list = rawSplitsByStem.get(item.stem) ?? [];
      list.push(item);
      rawSplitsByStem.set(item.stem, list);
    }
  }

  // Sort base archives deterministically; build split-volume chains where raw continuations exist.
  baseArchives.sort((a, b) => a.path.toLowerCase().localeCompare(b.path.toLowerCase()));
  patchArchives.sort((a, b) => (a.suffix - b.suffix) || a.path.toLowerCase().localeCompare(b.path.toLowerCase()));

  const entries = new Map();
  let nextRevision = 1;

  const mountArchive = async (segments, header, magic, isOverlay) => {
    const dv = new DataView(header.buffer, header.byteOffset, header.byteLength);
    const indexSize = dv.getUint32(3, true);
    const totalSize = segments[segments.length - 1].end;
    if (indexSize < 4 || indexSize > MAX_INDEX_BYTES || 7 + indexSize > totalSize) {
      throw new Error(`ARTEMIS_PFS_HEADER_INVALID:${segments[0].path}`);
    }
    const indexBytes = await readSegments(readFile, segments, 7, indexSize);
    const {entries: parsed, key} = parsePfsIndex(indexBytes, magic);
    for (const entry of parsed) {
      if (entry.offset + entry.size > totalSize) continue;
      const normKey = normalizeVfsKey(entry.name);
      if (!normKey) continue;
      // Artemis patch archives use a 0-byte entry to delete (tombstone) an existing base file.
      if (isOverlay && entry.size === 0 && entries.has(normKey)) {
        entries.delete(normKey);
        continue;
      }
      entries.set(normKey, {
        kind: "pfs",
        segments,
        offset: entry.offset,
        size: entry.size,
        key,
        revision: nextRevision++,
      });
    }
  };

  for (const base of baseArchives) {
    if (base.sizeBytes < 7) continue;
    const header = await readFile(base.path, 0, 7);
    const magic = parsePfsMagic(header);
    if (!magic) continue;
    const segments = [{path: base.path, start: 0, end: base.sizeBytes}];
    const splits = (rawSplitsByStem.get(base.stem) ?? []).sort((a, b) => a.suffix - b.suffix);
    let expected = 0;
    let total = base.sizeBytes;
    for (const split of splits) {
      if (split.suffix !== expected) break;
      segments.push({path: split.path, start: total, end: total + split.sizeBytes});
      total += split.sizeBytes;
      expected++;
    }
    await mountArchive(segments, header, magic, false);
  }

  for (const patch of patchArchives) {
    const segments = [{path: patch.path, start: 0, end: patch.sizeBytes}];
    await mountArchive(segments, patch.header, patch.magic, true);
  }

  // Loose files always override PFS archives (matches Artemis engine behavior);
  // a 0-byte loose file shadowing an archive entry acts as a deletion tombstone.
  looseFiles.sort((a, b) => a.path.toLowerCase().localeCompare(b.path.toLowerCase()));
  for (const file of looseFiles) {
    const normKey = normalizeVfsKey(file.path);
    if (!normKey) continue;
    if (file.sizeBytes === 0 && entries.has(normKey)) {
      entries.delete(normKey);
      continue;
    }
    entries.set(normKey, {
      kind: "loose",
      path: file.path,
      size: file.sizeBytes,
      revision: nextRevision++,
    });
  }

  // Expose the archive containers themselves (e.g. root.pfs, root.pfs.000) as
  // fallback stat/read entries when no inner or loose file shares their path.
  // Scripts commonly probe `file_exists("root.pfs")` to distinguish full builds
  // from trial builds.
  for (const archive of [...baseArchives, ...numberedCandidates]) {
    const normKey = normalizeVfsKey(archive.path);
    if (!normKey || entries.has(normKey)) continue;
    entries.set(normKey, {
      kind: "loose",
      path: archive.path,
      size: archive.sizeBytes,
      revision: nextRevision++,
    });
  }

  const stat = (rawKey) => {
    const entry = entries.get(normalizeVfsKey(rawKey));
    if (!entry) return {found: false, size: 0, revision: 0};
    return {found: true, size: entry.size, revision: entry.revision};
  };

  const read = async (rawKey, offset, length) => {
    const entry = entries.get(normalizeVfsKey(rawKey));
    if (!entry) throw new Error(`ARTEMIS_VFS_NOT_FOUND:${rawKey}`);
    if (offset < 0 || offset >= entry.size || length <= 0) return new Uint8Array(0);
    const take = Math.min(length, entry.size - offset);
    if (entry.kind === "loose") {
      return readChunked(readFile, entry.path, offset, take);
    }
    const raw = await readSegments(readFile, entry.segments, entry.offset + offset, take);
    if (!entry.key) return raw;
    const out = new Uint8Array(raw.length);
    const key = entry.key;
    for (let i = 0; i < raw.length; i++) {
      out[i] = raw[i] ^ key[(offset + i) % 20];
    }
    return out;
  };

  const readAll = async (rawKey, maxBytes = 64 * 1024 * 1024) => {
    const info = stat(rawKey);
    if (!info.found) return null;
    if (info.size > maxBytes) throw new Error(`ARTEMIS_VFS_TOO_LARGE:${rawKey}`);
    return read(rawKey, 0, info.size);
  };

  return {
    stat,
    read,
    readAll,
    hasEntry: (key) => entries.has(normalizeVfsKey(key)),
    entryCount: () => entries.size,
    listKeys: () => [...entries.keys()],
  };
}
