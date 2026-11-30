// Retrom Artemis Save Namespace Store (MPL-2.0).
// Manages the in-memory `save` namespace with atomic & chunked writes,
// case-insensitive lowercase POSIX keys, and Retrom FileSaveSnapshot export/restore.

const GLOBAL_ONLY_FILES = new Set(["saveg.dat", "system.dat", "aread.dat"]);
const AUTOSAVE_ONLY_FILES = new Set(["__autosave.dat"]);
const THUMBNAIL_EXTS = [".png", ".jpg", ".jpeg", ".bmp", ".webp"];
const MAX_SINGLE_FILE_BYTES = 64 * 1024 * 1024;
export const SYSTEM_SYNC_DELAY_MS = 30_000;
export const WRITE_QUIET_MS = 250;

function sameBytes(a, b) {
  if (a.byteLength !== b.byteLength) return false;
  for (let i = 0; i < a.byteLength; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

export function normalizeSaveKey(raw) {
  let key = String(raw ?? "").replace(/\\/g, "/").replace(/^\/+/, "");
  while (key.startsWith("./")) key = key.slice(2);
  key = key.replace(/\/+/g, "/").toLowerCase();
  if (!key || key.length > 4096 || key.includes(":")) return null;
  const parts = key.split("/");
  for (const part of parts) {
    if (!part || part === "." || part === "..") return null;
  }
  for (let i = 0; i < key.length; i++) {
    if (key.charCodeAt(i) < 32) return null;
  }
  return key;
}

export function isProgressSaveFile(path, sizeBytes) {
  if (!path || sizeBytes <= 0) return false;
  const base = path.split("/").pop() ?? "";
  if (!base || GLOBAL_ONLY_FILES.has(base)) return false;
  for (const ext of THUMBNAIL_EXTS) {
    if (base.endsWith(ext)) return false;
  }
  return true;
}

export function isExplicitSavePointFile(path, sizeBytes) {
  if (!isProgressSaveFile(path, sizeBytes)) return false;
  const base = path.split("/").pop() ?? "";
  return !AUTOSAVE_ONLY_FILES.has(base);
}

export function bytesToBase64(bytes) {
  if (typeof Buffer !== "undefined") {
    return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString("base64");
  }
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, Math.min(i + chunk, bytes.length)));
  }
  return btoa(binary);
}

export function base64ToBytes(b64) {
  if (typeof Buffer !== "undefined") {
    const buf = Buffer.from(b64, "base64");
    return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  }
  const binary = atob(b64);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
  return out;
}

export function createSaveStore(identity, restoreSnapshot = null, options = {}) {
  const clock = typeof options.now === "function" ? options.now : () => Date.now();
  const files = new Map(); // normalizedKey -> { bytes: Uint8Array, revision: number, modifiedUtcMs: number }
  const transactions = new Map(); // txId -> { key, totalSize, offset, chunks: Uint8Array[] }
  const revisionSavePoints = new Map(); // storeRevision -> savePoint at export time
  let nextFileRev = 1;
  let storeRevision = 0;
  let acknowledgedRevision = 0;
  let savePoint = 0;
  let acknowledgedSavePoint = 0;
  let changedAt = 0;
  let lastWriteAt = 0;

  if (restoreSnapshot && Array.isArray(restoreSnapshot.files)) {
    const now = clock();
    for (const entry of restoreSnapshot.files) {
      if (!entry || typeof entry.path !== "string" || typeof entry.data !== "string") continue;
      const key = normalizeSaveKey(entry.path);
      if (!key) continue;
      const bytes = base64ToBytes(entry.data);
      files.set(key, {bytes, revision: nextFileRev++, modifiedUtcMs: now});
    }
    if (files.size > 0) {
      storeRevision = 1;
      acknowledgedRevision = 1;
    }
  }

  const hasProgress = () => {
    for (const [key, entry] of files) {
      if (isProgressSaveFile(key, entry.bytes.byteLength)) return true;
    }
    return false;
  };

  const noteMutation = (key, sizeBytes) => {
    const now = clock();
    storeRevision++;
    lastWriteAt = now;
    if (changedAt === 0) changedAt = now;
    if (isExplicitSavePointFile(key, sizeBytes)) {
      savePoint = storeRevision;
    }
  };

  const commitBytes = (rawKey, bytes) => {
    const key = normalizeSaveKey(rawKey);
    if (!key) return {ok: false, status: "denied", message: "invalid save key"};
    if (bytes.byteLength > MAX_SINGLE_FILE_BYTES) {
      return {ok: false, status: "io_error", message: "save file too large"};
    }
    const existing = files.get(key);
    if (existing && sameBytes(existing.bytes, bytes)) {
      return {ok: true};
    }
    const copy = new Uint8Array(bytes.byteLength);
    copy.set(bytes);
    files.set(key, {bytes: copy, revision: nextFileRev++, modifiedUtcMs: clock()});
    noteMutation(key, copy.byteLength);
    return {ok: true};
  };

  const stat = (rawKey) => {
    const key = normalizeSaveKey(rawKey);
    if (!key) return {found: false, size: 0, revision: 0, modifiedUtcMs: null};
    const entry = files.get(key);
    if (!entry) return {found: false, size: 0, revision: 0, modifiedUtcMs: null};
    return {
      found: true,
      size: entry.bytes.byteLength,
      revision: entry.revision,
      modifiedUtcMs: entry.modifiedUtcMs,
    };
  };

  const read = (rawKey, expectedRev, offset, length) => {
    const key = normalizeSaveKey(rawKey);
    if (!key) return {ok: false, status: "not_found"};
    const entry = files.get(key);
    if (!entry) return {ok: false, status: "not_found"};
    if (expectedRev && String(entry.revision) !== String(expectedRev)) {
      return {ok: false, status: "io_error", message: "revision mismatch"};
    }
    const end = Math.min(entry.bytes.byteLength, offset + length);
    const slice = offset >= entry.bytes.byteLength ? new Uint8Array(0) : entry.bytes.subarray(offset, end);
    return {
      ok: true,
      revision: entry.revision,
      bytes: slice,
      eof: end >= entry.bytes.byteLength,
    };
  };

  const writeAtomic = (rawKey, bytes) => commitBytes(rawKey, bytes);

  const writeChunk = (txId, rawKey, totalSize, offset, chunk) => {
    const key = normalizeSaveKey(rawKey);
    if (!key) return {ok: false, status: "denied", message: "invalid save key"};
    if (totalSize < 0 || totalSize > MAX_SINGLE_FILE_BYTES) {
      transactions.delete(txId);
      return {ok: false, status: "io_error", message: "invalid transaction size"};
    }
    let tx = transactions.get(txId);
    if (!tx) {
      if (offset !== 0) return {ok: false, status: "io_error", message: "expected offset 0"};
      tx = {key, totalSize, offset: 0, chunks: []};
      transactions.set(txId, tx);
    }
    if (tx.key !== key || tx.totalSize !== totalSize || tx.offset !== offset || offset + chunk.byteLength > totalSize) {
      transactions.delete(txId);
      return {ok: false, status: "io_error", message: "chunk offset mismatch"};
    }
    const copy = new Uint8Array(chunk.byteLength);
    copy.set(chunk);
    tx.chunks.push(copy);
    tx.offset += copy.byteLength;
    if (tx.offset < totalSize) {
      return {ok: true, status: "staged", nextOffset: tx.offset};
    }
    transactions.delete(txId);
    const merged = new Uint8Array(totalSize);
    let pos = 0;
    for (const part of tx.chunks) {
      merged.set(part, pos);
      pos += part.byteLength;
    }
    const committed = commitBytes(key, merged);
    if (!committed.ok) return committed;
    return {ok: true, status: "ok", nextOffset: totalSize};
  };

  const abortTransaction = (txId) => {
    transactions.delete(txId);
  };

  const remove = (rawKey) => {
    const key = normalizeSaveKey(rawKey);
    if (!key || !files.has(key)) return {ok: false, status: "not_found"};
    const previous = files.get(key);
    files.delete(key);
    noteMutation(key, previous?.bytes.byteLength ?? 0);
    return {ok: true};
  };

  const clearTransactions = () => {
    transactions.clear();
  };

  const status = (opts = {}) => {
    const paused = Boolean(opts.paused);
    const now = typeof opts.now === "number" ? opts.now : clock();
    const progress = hasProgress();
    const dirty = progress && storeRevision !== acknowledgedRevision;
    let changed = false;
    if (dirty) {
      if (paused) {
        // Paused menu or exit sees every pending write immediately without coalescing delay.
        changed = true;
      } else {
        const quiet = now - lastWriteAt >= WRITE_QUIET_MS;
        if (savePoint !== acknowledgedSavePoint) {
          changed = quiet;
        } else {
          // System/global/autosave-only churn publishes at most once every 30s.
          changed = quiet && now - changedAt >= SYSTEM_SYNC_DELAY_MS;
        }
      }
    }
    return {
      progress,
      revision: String(storeRevision),
      changed,
    };
  };

  const acknowledge = (rev) => {
    const parsed = Number.parseInt(String(rev), 10);
    if (Number.isSafeInteger(parsed) && parsed > acknowledgedRevision) {
      acknowledgedRevision = parsed;
      const sp = revisionSavePoints.get(parsed);
      if (sp !== undefined && sp > acknowledgedSavePoint) {
        acknowledgedSavePoint = sp;
      }
      for (const key of revisionSavePoints.keys()) {
        if (key <= parsed) revisionSavePoints.delete(key);
      }
      if (storeRevision === acknowledgedRevision) {
        changedAt = 0;
      } else {
        // Reset the 30s window for any subsequent writes that arrived while this export was in flight.
        changedAt = clock();
      }
    }
  };

  const exportSnapshot = () => {
    const sorted = [...files.entries()].sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    revisionSavePoints.set(storeRevision, savePoint);
    if (revisionSavePoints.size > 64) {
      revisionSavePoints.delete(revisionSavePoints.keys().next().value);
    }
    return {
      revision: String(storeRevision),
      screenshotUnchanged: savePoint === acknowledgedSavePoint,
      snapshot: {
        format: "artemis-save-files",
        version: 1,
        scope: identity,
        files: sorted.map(([path, entry]) => ({
          path,
          data: bytesToBase64(entry.bytes),
        })),
      },
    };
  };

  return {
    stat,
    read,
    writeAtomic,
    writeChunk,
    abortTransaction,
    remove,
    clearTransactions,
    status,
    acknowledge,
    exportSnapshot,
  };
}
