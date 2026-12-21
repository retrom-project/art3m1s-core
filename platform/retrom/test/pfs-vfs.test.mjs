import test from "node:test";
import assert from "node:assert/strict";
import {openPfsVfs, sha1} from "../pfs-vfs.mjs";

function buildPfs(magic, entries) {
  // entries: [{ name: string, bytes: Uint8Array }]
  const enc = new TextEncoder();
  const encoded = entries.map((e) => ({nameBytes: enc.encode(e.name), bytes: e.bytes}));
  let indexSize = 4;
  for (const e of encoded) indexSize += 4 + e.nameBytes.length + 4 + 8;
  // Footer table: filesize_count(4) + 8 + filesize_count_offset(4)
  const footerSize = 16;
  indexSize += footerSize;

  let dataOffset = 7 + indexSize;
  const index = new Uint8Array(indexSize);
  const dv = new DataView(index.buffer);
  dv.setUint32(0, encoded.length, true);
  let pos = 4;
  for (const e of encoded) {
    dv.setUint32(pos, e.nameBytes.length, true);
    pos += 4;
    index.set(e.nameBytes, pos);
    pos += e.nameBytes.length + 4;
    dv.setUint32(pos, dataOffset, true);
    dv.setUint32(pos + 4, e.bytes.length, true);
    pos += 8;
    dataOffset += e.bytes.length;
  }
  const key = magic === "pf8" ? sha1(index) : null;
  const out = new Uint8Array(dataOffset);
  out[0] = magic.charCodeAt(0);
  out[1] = magic.charCodeAt(1);
  out[2] = magic.charCodeAt(2);
  new DataView(out.buffer).setUint32(3, indexSize, true);
  out.set(index, 7);
  let writePos = 7 + indexSize;
  for (const e of encoded) {
    if (key) {
      for (let i = 0; i < e.bytes.length; i++) out[writePos + i] = e.bytes[i] ^ key[i % 20];
    } else {
      out.set(e.bytes, writePos);
    }
    writePos += e.bytes.length;
  }
  return out;
}

test("pfs-vfs resolves pf8 base + pf6/pf8 patch priority + loose overrides with bounded reads", async () => {
  const enc = new TextEncoder();
  const basePfs = buildPfs("pf8", [
    {name: "system.ini", bytes: enc.encode("[WINDOWS]\nWIDTH=1280\n")},
    {name: "script\\boot.iet", bytes: enc.encode("base-boot")},
    {name: "image\\bg.png", bytes: new Uint8Array(4096).fill(0x5a)},
  ]);
  const patch000 = buildPfs("pf8", [
    {name: "script/boot.iet", bytes: enc.encode("patch-000-boot")},
  ]);
  const patch025 = buildPfs("pf6", [
    {name: "script/boot.iet", bytes: enc.encode("patch-025-pf6-boot")},
  ]);
  const looseOverride = enc.encode("loose-override");

  const map = new Map([
    ["Game.pfs", basePfs],
    ["Game.pfs.000", patch000],
    ["Game_chs.pfs.025", patch025],
    ["system/extend/auth.lua", looseOverride],
  ]);

  let totalBytesRead = 0;
  const files = [...map.entries()].map(([path, bytes]) => ({path, sizeBytes: bytes.length}));
  const readFile = async (path, offset, length) => {
    const src = map.get(path);
    assert.ok(src, `unexpected path ${path}`);
    totalBytesRead += length;
    return src.subarray(offset, offset + length);
  };

  const vfs = await openPfsVfs(files, readFile);
  assert.equal(vfs.stat("SYSTEM.INI").found, true);
  assert.equal(new TextDecoder().decode(await vfs.readAll("script/boot.iet")), "patch-025-pf6-boot");
  assert.equal(new TextDecoder().decode(await vfs.readAll("SYSTEM\\EXTEND\\AUTH.LUA")), "loose-override");
  // Bounded read of a slice inside PF8 verifies XOR offset alignment
  const slice = await vfs.read("image/bg.png", 23, 19);
  assert.equal(slice.length, 19);
  assert.ok(slice.every((b) => b === 0x5a));
  // Never read the untouched 4096-byte bg.png payload in full
  assert.ok(totalBytesRead < 1024, `expected bounded reads, got ${totalBytesRead}`);
});

test("pfs-vfs supports raw split-volume continuations", async () => {
  const enc = new TextEncoder();
  const full = buildPfs("pf8", [
    {name: "a.txt", bytes: enc.encode("hello-across-split-boundary-world")},
  ]);
  const cut = Math.floor(full.length - 12);
  const part0 = full.subarray(0, cut);
  const part1 = full.subarray(cut);
  const map = new Map([
    ["root.pfs", part0],
    ["root.pfs.000", part1],
  ]);
  const files = [...map.entries()].map(([path, bytes]) => ({path, sizeBytes: bytes.length}));
  const vfs = await openPfsVfs(files, async (p, o, l) => map.get(p).subarray(o, o + l));
  assert.equal(new TextDecoder().decode(await vfs.readAll("a.txt")), "hello-across-split-boundary-world");
});

test("pfs-vfs treats 0-byte patch and loose overlays shadowing base entries as deletion tombstones", async () => {
  const enc = new TextEncoder();
  const base = buildPfs("pf8", [
    {name: "system/extend/auth.lua", bytes: enc.encode("function authentication() end")},
    {name: "system/extend/drm.lua", bytes: enc.encode("function drm() end")},
    {name: "keep.txt", bytes: enc.encode("keep")},
  ]);
  const patch = buildPfs("pf8", [
    {name: "system/extend/drm.lua", bytes: new Uint8Array(0)},
  ]);
  const map = new Map([
    ["root.pfs", base],
    ["root.pfs.000", patch],
    ["system/extend/auth.lua", new Uint8Array(0)],
  ]);
  const files = [...map.entries()].map(([path, bytes]) => ({path, sizeBytes: bytes.length}));
  const vfs = await openPfsVfs(files, async (p, o, l) => map.get(p).subarray(o, o + l));
  assert.equal(vfs.stat("system/extend/auth.lua").found, false);
  assert.equal(vfs.stat("system/extend/drm.lua").found, false);
  assert.equal(vfs.stat("keep.txt").found, true);
});

test("pfs-vfs exposes archive container files themselves for file_exists probes", async () => {
  const enc = new TextEncoder();
  const base = buildPfs("pf8", [
    {name: "scenario/main/a01.txt", bytes: enc.encode("main")},
  ]);
  const patch = buildPfs("pf8", [
    {name: "scenario/main/a01.txt", bytes: enc.encode("patched")},
  ]);
  const map = new Map([
    ["root.pfs", base],
    ["root.pfs.999", patch],
  ]);
  const files = [...map.entries()].map(([path, bytes]) => ({path, sizeBytes: bytes.length}));
  const vfs = await openPfsVfs(files, async (p, o, l) => map.get(p).subarray(o, o + l));
  assert.equal(vfs.stat("root.pfs").found, true);
  assert.equal(vfs.stat("ROOT.PFS").size, base.length);
  assert.equal(vfs.stat("root.pfs.999").found, true);
  assert.equal(vfs.stat("missing.pfs").found, false);
  assert.equal(new TextDecoder().decode(await vfs.readAll("scenario/main/a01.txt")), "patched");
});
