import test from "node:test";
import assert from "node:assert/strict";
import {
  applySpriteAlphaMask,
  computeCompositeGroupQuad,
  decodeArfpPacket,
  normalizeGroupMaskRgba,
} from "../arfp-webgl2.mjs";

function writePacket(textures, records) {
  const recBytes = records.reduce((sum, r) => sum + r.byteLength, 0);
  const total = 56 + textures.length * 24 + recBytes;
  const buf = new Uint8Array(total);
  const dv = new DataView(buf.buffer);
  buf.set([0x41, 0x52, 0x46, 0x50], 0); // ARFP
  dv.setUint16(4, 1, true);
  dv.setUint16(6, 56, true);
  dv.setUint32(8, total, true);
  dv.setUint32(12, textures.length, true);
  dv.setUint32(16, records.length, true);
  dv.setUint32(20, 0, true);
  dv.setBigUint64(24, 1n, true);
  dv.setBigUint64(32, 7n, true);
  dv.setBigUint64(40, 9n, true);
  dv.setUint32(48, 1280, true);
  dv.setUint32(52, 720, true);
  let pos = 56;
  for (const t of textures) {
    dv.setBigUint64(pos, t.rev, true);
    dv.setUint32(pos + 8, t.w, true);
    dv.setUint32(pos + 12, t.h, true);
    dv.setUint32(pos + 16, t.w * 4, true);
    dv.setUint16(pos + 20, 1, true);
    dv.setUint16(pos + 22, 0, true);
    pos += 24;
  }
  for (const r of records) {
    buf.set(r, pos);
    pos += r.byteLength;
  }
  return buf;
}

function spriteRecord(layerId, texIdx) {
  const idBytes = new TextEncoder().encode(layerId);
  const rec = new Uint8Array(104 + idBytes.length);
  const dv = new DataView(rec.buffer);
  dv.setUint32(0, rec.length, true);
  dv.setUint16(4, 1, true);
  dv.setUint16(6, 0, true);
  dv.setUint32(8, texIdx, true);
  dv.setUint32(12, 0xffffffff, true);
  dv.setUint32(16, 0, true);
  dv.setUint32(20, idBytes.length, true);
  dv.setFloat32(24, 1, true);
  dv.setFloat32(36, 1, true);
  dv.setFloat32(48, 64, true);
  dv.setFloat32(52, 64, true);
  dv.setFloat32(64, 1, true);
  dv.setFloat32(68, 1, true);
  dv.setFloat32(88, 1, true);
  dv.setFloat32(92, 1, true);
  dv.setFloat32(96, 1, true);
  dv.setFloat32(100, 1, true);
  rec.set(idBytes, 104);
  return rec;
}

test("decodeArfpPacket decodes sprites, groups, GLSL shader source, and shader effect bindings", () => {
  const glsl = new TextEncoder().encode("void main(){gl_FragColor=vec4(1.0);}");
  const shaderRec = new Uint8Array(16 + glsl.length);
  const sdv = new DataView(shaderRec.buffer);
  sdv.setUint32(0, shaderRec.length, true);
  sdv.setUint16(4, 6, true);
  sdv.setUint16(6, 1, true); // GLSL
  sdv.setBigUint64(8, 42n, true);
  shaderRec.set(glsl, 16);

  const uName = new TextEncoder().encode("strength");
  const effectRec = new Uint8Array(52 + 4 + uName.length + 4);
  const edv = new DataView(effectRec.buffer);
  edv.setUint32(0, effectRec.length, true);
  edv.setUint16(4, 7, true);
  edv.setUint16(6, 0, true); // single-sprite effect
  edv.setBigUint64(8, 42n, true);
  edv.setUint32(16, 0, true);
  edv.setUint32(20, 1, true);
  edv.setUint32(24, 0xffffffff, true);
  edv.setUint32(28, 0xffffffff, true);
  edv.setUint32(32, 1, true); // 1 uniform
  edv.setUint16(52, uName.length, true);
  edv.setUint16(54, 1, true);
  effectRec.set(uName, 56);
  edv.setFloat32(56 + uName.length, 0.75, true);

  const groupRec = new Uint8Array(56);
  const gdv = new DataView(groupRec.buffer);
  gdv.setUint32(0, 56, true);
  gdv.setUint16(4, 3, true);
  gdv.setUint16(6, 2, true); // grayscale
  gdv.setUint32(8, 0, true);
  gdv.setUint32(12, 1, true);
  gdv.setUint32(16, 0xffffffff, true);
  gdv.setUint32(20, 0, true);
  gdv.setFloat32(24, 0.5, true);
  gdv.setFloat32(28, 1, true);
  gdv.setFloat32(32, 1, true);
  gdv.setFloat32(36, 1, true);

  const pkt = decodeArfpPacket(writePacket(
    [{rev: 100n, w: 64, h: 64}],
    [spriteRecord("1.0", 0), shaderRec, effectRec, groupRec],
  ));
  assert.equal(pkt.stageWidth, 1280);
  assert.equal(pkt.stageHeight, 720);
  assert.equal(pkt.sprites.length, 1);
  assert.equal(pkt.sprites[0].layerId, "1.0");
  assert.equal(pkt.sprites[0].shader.shader.revision, 42n);
  assert.equal(pkt.sprites[0].shader.uniforms.get("strength")[0], 0.75);
  assert.equal(pkt.groups.length, 1);
  assert.equal(pkt.groups[0].kind, "composite");
  assert.equal(pkt.groups[0].grayscale, true);
  assert.equal(pkt.groups[0].opacity, 0.5);
});

test("normalizeGroupMaskRgba derives alpha from luminance for opaque grayscale masks and preserves RGBA alpha masks", () => {
  const grayMask = new Uint8Array([
    0, 0, 0, 255,
    128, 128, 128, 255,
    255, 255, 255, 255,
  ]);
  const normGray = normalizeGroupMaskRgba(grayMask);
  assert.notEqual(normGray, grayMask);
  assert.equal(normGray[3], 0);
  assert.equal(normGray[7], 128);
  assert.equal(normGray[11], 255);

  const rgbaMask = new Uint8Array([
    160, 160, 160, 255,
    255, 200, 220, 64,
    255, 255, 255, 0,
  ]);
  const normRgba = normalizeGroupMaskRgba(rgbaMask);
  assert.equal(normRgba, rgbaMask);
  assert.equal(normRgba[3], 255);
  assert.equal(normRgba[7], 64);
  assert.equal(normRgba[11], 0);
});

test("computeCompositeGroupQuad localizes masked composite groups to clipBounds", () => {
  const masked = computeCompositeGroupQuad(
    {kind: "composite", mask: 2, clipBounds: [80, 365, 420, 280]},
    1920,
    1080,
  );
  assert.deepEqual(masked.transform, [1, 0, 0, 1, 80, 365]);
  assert.deepEqual(masked.quadSize, [420, 280]);
  assert.ok(Math.abs(masked.uvOffset[0] - 80 / 1920) < 1e-6);
  assert.ok(Math.abs(masked.uvOffset[1] - 365 / 1080) < 1e-6);
  assert.ok(Math.abs(masked.uvScale[0] - 420 / 1920) < 1e-6);
  assert.ok(Math.abs(masked.uvScale[1] - 280 / 1080) < 1e-6);

  const unmasked = computeCompositeGroupQuad(
    {kind: "composite", mask: null, clipBounds: [80, 365, 420, 280]},
    1920,
    1080,
  );
  assert.deepEqual(unmasked.transform, [1, 0, 0, 1, 0, 0]);
  assert.deepEqual(unmasked.quadSize, [1920, 1080]);
  assert.equal(unmasked.uvOffset[0], 0);
  assert.equal(unmasked.uvOffset[1], 0);
  assert.deepEqual(unmasked.uvScale, [1, 1]);
});

test("applySpriteAlphaMask supports both opaque grayscale masks and RGBA alpha masks", () => {
  const sprite = new Uint8Array([
    100, 150, 200, 255,
    100, 150, 200, 200,
    100, 150, 200, 255,
  ]);
  const grayMask = new Uint8Array([
    0, 0, 0, 255,
    128, 128, 128, 255,
    255, 255, 255, 255,
  ]);
  const resGray = applySpriteAlphaMask(sprite, grayMask);
  assert.equal(resGray[3], 0);
  assert.equal(resGray[7], (200 * 128 / 255) | 0);
  assert.equal(resGray[11], 255);

  // RGBA alpha mask with white RGB everywhere: must read A, not R!
  const rgbaMask = new Uint8Array([
    255, 255, 255, 0,
    255, 255, 255, 128,
    255, 255, 255, 255,
  ]);
  const resRgba = applySpriteAlphaMask(sprite, rgbaMask);
  assert.equal(resRgba[3], 0);
  assert.equal(resRgba[7], (200 * 128 / 255) | 0);
  assert.equal(resRgba[11], 255);
});
