import test from "node:test";
import assert from "node:assert/strict";
import {
  applyVideoAlphaMask,
  buildProvenanceIndex,
  deriveMaskVideoKey,
  resolvePlayableVideo,
} from "../video.mjs";

function makeVfs(paths) {
  const set = new Set(paths.map((p) => p.toLowerCase()));
  return {
    stat(key) {
      return {found: set.has(String(key).toLowerCase())};
    },
  };
}

test("resolvePlayableVideo prefers _retrom/artemis-media MP4 sidecar for WMV .dat and OGV entries", () => {
  const provenance = buildProvenanceIndex({
    schemaVersion: 1,
    records: [
      {
        key: "movie/logo.dat",
        output: "_retrom/artemis-media/clip-0001-abcdef123456.mp4",
        mime: "video/mp4",
      },
      {
        key: "image/cg/effects_no01.ogv",
        output: "_retrom/artemis-media/clip-0002-123456abcdef.mp4",
        mime: "video/mp4",
      },
    ],
  });
  const vfs = makeVfs([
    "movie/logo.dat",
    "image/cg/effects_no01.ogv",
    "_retrom/artemis-media/clip-0001-abcdef123456.mp4",
    "_retrom/artemis-media/clip-0002-123456abcdef.mp4",
  ]);
  const modernChrome = (mime) => mime === "video/mp4" || mime === "video/webm";

  assert.deepEqual(
    resolvePlayableVideo("movie/logo.dat", provenance, vfs, modernChrome),
    {key: "_retrom/artemis-media/clip-0001-abcdef123456.mp4", mime: "video/mp4"},
  );
  assert.deepEqual(
    resolvePlayableVideo("movie/logo", provenance, vfs, modernChrome),
    {key: "_retrom/artemis-media/clip-0001-abcdef123456.mp4", mime: "video/mp4"},
  );
  assert.deepEqual(
    resolvePlayableVideo("image/cg/effects_no01.ogv", provenance, vfs, modernChrome),
    {key: "_retrom/artemis-media/clip-0002-123456abcdef.mp4", mime: "video/mp4"},
  );
  assert.equal(
    resolvePlayableVideo("movie/missing.wmv", provenance, vfs, modernChrome),
    null,
  );
});

test("resolvePlayableVideo falls back to direct MP4/WebM and safely skips unsupported OGV/WMV without sidecar", () => {
  const vfs = makeVfs(["movie/op.mp4", "movie/legacy.wmv", "image/fx.ogv"]);
  const modernChrome = (mime) => mime === "video/mp4" || mime === "video/webm";

  assert.deepEqual(
    resolvePlayableVideo("movie/op", null, vfs, modernChrome),
    {key: "movie/op.mp4", mime: "video/mp4"},
  );
  assert.equal(resolvePlayableVideo("movie/legacy.wmv", null, vfs, modernChrome), null);
  assert.equal(resolvePlayableVideo("image/fx.ogv", null, vfs, modernChrome), null);
});

test("deriveMaskVideoKey derives companion _m alpha-mask paths and skips already-masked stems", () => {
  assert.equal(deriveMaskVideoKey("movie/sakura.ogv"), "movie/sakura_m.ogv");
  assert.equal(deriveMaskVideoKey("image\\anime\\雪2.ogv"), "image/anime/雪2_m.ogv");
  assert.equal(deriveMaskVideoKey("movie/sakura"), "movie/sakura_m");
  assert.equal(deriveMaskVideoKey("movie/sakura_m.ogv"), null);
  assert.equal(deriveMaskVideoKey(""), null);
});

test("resolvePlayableVideo resolves companion _m mask sidecar via provenance and applyVideoAlphaMask sets luma alpha", () => {
  const provenance = buildProvenanceIndex({
    schemaVersion: 1,
    records: [
      {
        key: "movie/sakura.ogv",
        output: "_retrom/artemis-media/clip-0001-aaa.mp4",
        mime: "video/mp4",
      },
      {
        key: "movie/sakura_m.ogv",
        output: "_retrom/artemis-media/clip-0002-bbb.mp4",
        mime: "video/mp4",
      },
    ],
  });
  const vfs = makeVfs([
    "movie/sakura.ogv",
    "movie/sakura_m.ogv",
    "_retrom/artemis-media/clip-0001-aaa.mp4",
    "_retrom/artemis-media/clip-0002-bbb.mp4",
  ]);
  const modernChrome = (mime) => mime === "video/mp4";

  const maskKey = deriveMaskVideoKey("movie/sakura.ogv");
  assert.deepEqual(resolvePlayableVideo(maskKey, provenance, vfs, modernChrome), {
    key: "_retrom/artemis-media/clip-0002-bbb.mp4",
    mime: "video/mp4",
  });

  const rgba = new Uint8Array([
    0, 0, 0, 255,       // black background pixel
    255, 220, 100, 255, // golden petal pixel
    200, 180, 90, 255,  // semi-transparent edge pixel
  ]);
  const maskRgba = new Uint8Array([
    0, 0, 0, 255,       // transparent in mask
    255, 255, 255, 255, // opaque in mask
    128, 128, 128, 255, // half alpha in mask
  ]);
  applyVideoAlphaMask(rgba, maskRgba);
  assert.equal(rgba[3], 0);
  assert.equal(rgba[7], 255);
  assert.equal(rgba[11], 128);
  // RGB channels remain unpremultiplied
  assert.deepEqual([...rgba.slice(4, 7)], [255, 220, 100]);
});
