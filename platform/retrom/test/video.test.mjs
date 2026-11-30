import test from "node:test";
import assert from "node:assert/strict";
import {buildProvenanceIndex, resolvePlayableVideo} from "../video.mjs";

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
