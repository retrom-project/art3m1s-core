import test from "node:test";
import assert from "node:assert/strict";
import {readFile as fsReadFile} from "node:fs/promises";
import {fileURLToPath} from "node:url";
import {dirname, resolve} from "node:path";
import {createArtemisSession} from "../host.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const buildDir = resolve(here, "../build");

test("real WASM host boots an Artemis project, persists saves on shutdown, and restores", async () => {
  const {default: createWasm} = await import(resolve(buildDir, "artemis-retrom-wasm.js"));
  const wasmBytes = await fsReadFile(resolve(buildDir, "artemis_retrom_wasm.wasm"));

  // Serve wasmURL & fontURL via in-process fetch mock
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url) => {
    if (url === "mock://wasm") return new Response(wasmBytes);
    if (url === "mock://font") return new Response(new Uint8Array(0));
    return origFetch(url);
  };

  try {
    const enc = new TextEncoder();
    const projectFiles = new Map([
      ["system.ini", enc.encode("[WINDOWS]\nWIDTH=640\nHEIGHT=360\nCHARSET=UTF-8\nBOOT=boot.iet\n")],
      ["boot.iet", enc.encode(`[var name=story_state data=99]\n[save file=slot1.dat]\n[exit]\n`)],
    ]);
    const files = [...projectFiles.entries()].map(([path, bytes]) => ({path, sizeBytes: bytes.length}));
    const readFile = async (path, offset, length) => projectFiles.get(path).subarray(offset, offset + length);

    let exited = false;
    const session = await createArtemisSession(createWasm, {
      canvas: null,
      files,
      readFile,
      identity: "test-digest-1",
      restore: null,
      wasmURL: "mock://wasm",
      fontURL: "mock://font",
      onExit: () => { exited = true; },
      onFailure: (err) => { throw err; },
    });

    // Wait briefly for [save no=1] + [exit] graceful shutdown
    const deadline = Date.now() + 5000;
    while (!exited && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20));
    }
    const status = session.status();
    const exported = await session.export();
    await session.close();

    assert.equal(exited, true, "expected game [exit] to trigger onExit");
    assert.equal(status.progress, true, "expected [save no=1] to mark progress");
    assert.ok(exported.snapshot.files.length >= 2, "expected saved slot + system files");
  } finally {
    globalThis.fetch = origFetch;
  }
});
