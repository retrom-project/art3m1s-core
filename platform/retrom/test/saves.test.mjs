import test from "node:test";
import assert from "node:assert/strict";
import {createSaveStore, SYSTEM_SYNC_DELAY_MS, WRITE_QUIET_MS} from "../saves.mjs";

test("save store ignores global-only files for progress until a slot save exists", () => {
  let now = 1_000_000;
  const store = createSaveStore("digest-abc", null, {now: () => now});
  assert.deepEqual(store.status(), {progress: false, revision: "0", changed: false});

  store.writeAtomic("saveg.dat", new Uint8Array([1, 2, 3]));
  store.writeAtomic("system.dat", new Uint8Array([4, 5, 6]));
  store.writeAtomic("aread.dat", new Uint8Array([7, 8, 9]));
  assert.equal(store.status().progress, false);
  assert.equal(store.status().changed, false);

  store.writeAtomic("Save001.DAT", new Uint8Array([10, 20, 30, 40]));
  assert.equal(store.status().progress, true);
  // Coalesced during the 250ms burst window while playing, visible immediately when paused.
  assert.equal(store.status().changed, false);
  assert.equal(store.status({paused: true}).changed, true);

  now += WRITE_QUIET_MS;
  assert.equal(store.status().changed, true);

  const exported = store.exportSnapshot();
  assert.equal(exported.screenshotUnchanged, false);
  assert.equal(exported.snapshot.format, "artemis-save-files");
  assert.equal(exported.snapshot.scope, "digest-abc");
  assert.deepEqual(exported.snapshot.files.map((f) => f.path), [
    "aread.dat",
    "save001.dat",
    "saveg.dat",
    "system.dat",
  ]);

  store.acknowledge(exported.revision);
  assert.equal(store.status().changed, false);

  // Restore into a fresh store
  const restored = createSaveStore("digest-abc", exported.snapshot, {now: () => now});
  assert.equal(restored.status().progress, true);
  assert.equal(restored.status().changed, false);
  const r = restored.read("save001.dat", null, 0, 10);
  assert.equal(r.ok, true);
  assert.deepEqual([...r.bytes], [10, 20, 30, 40]);
});

test("save store throttles frequent system/autosave writes to 30s and marks screenshot UNCHANGED", () => {
  let now = 2_000_000;
  const store = createSaveStore("digest-throttle", null, {now: () => now});

  // Initial explicit player save slot
  store.writeAtomic("save0001.dat", new Uint8Array([1, 2, 3, 4]));
  now += WRITE_QUIET_MS;
  const first = store.exportSnapshot();
  assert.equal(first.screenshotUnchanged, false);
  store.acknowledge(first.revision);

  // Rewriting identical bytes does not bump revision or mark changed
  store.writeAtomic("save0001.dat", new Uint8Array([1, 2, 3, 4]));
  now += SYSTEM_SYNC_DELAY_MS + 1000;
  assert.equal(store.status().revision, first.revision);
  assert.equal(store.status().changed, false);

  // Frequent global / read-history / __autosave writes stay throttled for 30s
  store.writeAtomic("aread.dat", new Uint8Array([9, 8]));
  store.writeAtomic("saveg.dat", new Uint8Array([7, 6]));
  store.writeAtomic("__autosave.dat", new Uint8Array([5, 4]));
  now += WRITE_QUIET_MS;
  assert.equal(store.status().changed, false);
  // Pause/exit still sees pending writes immediately so nothing is lost on exit
  assert.equal(store.status({paused: true}).changed, true);

  now += SYSTEM_SYNC_DELAY_MS - WRITE_QUIET_MS - 1;
  assert.equal(store.status().changed, false);

  now += 1;
  assert.equal(store.status().changed, true);
  const bgExport = store.exportSnapshot();
  assert.equal(bgExport.screenshotUnchanged, true);
  store.acknowledge(bgExport.revision);
  assert.equal(store.status().changed, false);

  // A new explicit player save slot bypasses the 30s delay (only 250ms quiet window) and refreshes screenshot
  store.writeAtomic("save0002.dat", new Uint8Array([11, 22, 33]));
  now += WRITE_QUIET_MS;
  assert.equal(store.status().changed, true);
  const second = store.exportSnapshot();
  assert.equal(second.screenshotUnchanged, false);
});

test("save store handles chunked atomic writes and abort", () => {
  const store = createSaveStore("digest-xyz");
  const c1 = store.writeChunk("tx-1", "slot1.dat", 6, 0, new Uint8Array([1, 2, 3]));
  assert.deepEqual(c1, {ok: true, status: "staged", nextOffset: 3});
  assert.equal(store.stat("slot1.dat").found, false);

  const c2 = store.writeChunk("tx-1", "slot1.dat", 6, 3, new Uint8Array([4, 5, 6]));
  assert.deepEqual(c2, {ok: true, status: "ok", nextOffset: 6});
  assert.equal(store.stat("slot1.dat").size, 6);

  store.writeChunk("tx-2", "slot2.dat", 4, 0, new Uint8Array([9, 9]));
  store.abortTransaction("tx-2");
  assert.equal(store.stat("slot2.dat").found, false);
});
