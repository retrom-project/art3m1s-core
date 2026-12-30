import test from "node:test";
import assert from "node:assert/strict";
import {createArtemisSession} from "../host.mjs";

function createMockWasmFactory({withTextHook = true, textHookRc = 0, fontFailures = 0, fontFailureMessage = "operation is not valid in the current session state"} = {}) {
  const calls = [];
  const factory = async () => {
    const memory = new Uint8Array(65536);
    let nextPtr = 16;
    let shutdownRequested = false;
    let remainingFontFailures = fontFailures;
    let lastErrorPtr = 0;
    let lastErrorLen = 0;
    const setLastError = (msg) => {
      const encoded = new TextEncoder().encode(msg);
      lastErrorPtr = nextPtr;
      nextPtr += Math.max(1, encoded.length);
      memory.set(encoded, lastErrorPtr);
      lastErrorLen = encoded.length;
    };
    const wasm = {
      HEAPU8: memory,
      _artemis_alloc(len) {
        const ptr = nextPtr;
        nextPtr += Math.max(1, len);
        return ptr;
      },
      _artemis_free() {},
      _artemis_create() { return 1; },
      _artemis_destroy() { calls.push({fn: "destroy"}); },
      _artemis_last_error_len() { return lastErrorLen; },
      _artemis_last_error_ptr() { return lastErrorPtr; },
      _artemis_stage_width() { return 640; },
      _artemis_stage_height() { return 360; },
      _artemis_open_project() {
        calls.push({fn: "open_project"});
        return 7;
      },
      _artemis_set_default_font(sid, epoch, ptr, len) {
        calls.push({fn: "set_default_font", sid, epoch, bytes: memory.slice(ptr, ptr + len)});
        if (remainingFontFailures > 0) {
          remainingFontFailures--;
          setLastError(fontFailureMessage);
          return -1;
        }
        lastErrorLen = 0;
        return 0;
      },
      _artemis_step() {
        // PHASE_CLOSED (4) << 8 after shutdown, else PHASE_RUNNING (2) << 8
        return (shutdownRequested ? 4 : 2) << 8;
      },
      _artemis_poll_event() { return 0; },
      _artemis_request_shutdown() {
        shutdownRequested = true;
        return 0;
      },
    };
    if (withTextHook) {
      wasm._artemis_set_text_hook = (sid, epoch, ptr, len) => {
        calls.push({
          fn: "set_text_hook",
          sid,
          epoch,
          ptr,
          len,
          bytes: len > 0 ? memory.slice(ptr, ptr + len) : new Uint8Array(0),
        });
        return textHookRc;
      };
    }
    return wasm;
  };
  return {factory, calls};
}

function makeProjectOptions(extra = {}) {
  const enc = new TextEncoder();
  const ini = enc.encode("[WINDOWS]\nWIDTH=640\nHEIGHT=360\nBOOT=boot.iet\n");
  return {
    canvas: null,
    files: [{path: "system.ini", sizeBytes: ini.length}],
    readFile: async (_path, offset, length) => ini.subarray(offset, offset + length),
    identity: "mock-text-hook",
    restore: null,
    wasmURL: "mock://wasm",
    fontURL: "mock://font",
    ...extra,
  };
}

async function withMockFetch(fn) {
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url) => {
    if (url === "mock://wasm") return new Response(new Uint8Array([0, 97, 115, 109]));
    if (url === "mock://font") return new Response(new Uint8Array([1, 2, 3, 4]));
    return origFetch(url);
  };
  try {
    return await fn();
  } finally {
    globalThis.fetch = origFetch;
  }
}

test("createArtemisSession forwards Uint8Array and ArrayBuffer textHook after set_default_font", async () => {
  const sample = new Uint8Array([0x52, 0x54, 0x58, 0x54, 0x54, 0x48, 0x4b, 0x31]);

  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory();
    const session = await createArtemisSession(factory, makeProjectOptions({textHook: sample}));
    await session.close();

    const order = calls.map((c) => c.fn);
    assert.deepEqual(order.slice(0, 3), ["open_project", "set_default_font", "set_text_hook"]);
    const hookCall = calls.find((c) => c.fn === "set_text_hook");
    assert.equal(hookCall.sid, 1);
    assert.equal(hookCall.epoch, 7);
    assert.deepEqual(hookCall.bytes, sample);
  });

  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory();
    const session = await createArtemisSession(factory, makeProjectOptions({textHook: sample.buffer.slice(0)}));
    await session.close();

    const hookCall = calls.find((c) => c.fn === "set_text_hook");
    assert.deepEqual(hookCall.bytes, sample);
  });
});

test("createArtemisSession skips textHook when null/undefined and destroys session on invalid textHook", async () => {
  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory();
    const session = await createArtemisSession(factory, makeProjectOptions({textHook: null}));
    await session.close();
    assert.equal(calls.some((c) => c.fn === "set_text_hook"), false);
  });

  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory({textHookRc: -1});
    await assert.rejects(
      () => createArtemisSession(factory, makeProjectOptions({textHook: new Uint8Array([1, 2, 3])})),
      /ARTEMIS_SET_TEXT_HOOK_FAILED/,
    );
    assert.equal(calls.some((c) => c.fn === "destroy"), true);
  });

  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory();
    await assert.rejects(
      () => createArtemisSession(factory, makeProjectOptions({textHook: "not-binary"})),
      /ARTEMIS_TEXT_HOOK_INVALID/,
    );
    assert.equal(calls.some((c) => c.fn === "destroy"), true);
  });
});

test("createArtemisSession boots without waiting for loadFont and applies default font when ready", async () => {
  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory();
    let resolveFont;
    const fontPromise = new Promise((resolve) => { resolveFont = resolve; });
    const session = await createArtemisSession(factory, makeProjectOptions({
      fontURL: undefined,
      loadFont: () => fontPromise,
    }));
    assert.equal(calls.some((c) => c.fn === "set_default_font"), false);
    const deferred = new Uint8Array([9, 8, 7, 6]);
    resolveFont(deferred);
    await new Promise((resolve) => setTimeout(resolve, 25));
    await session.close();
    const fontCall = calls.find((c) => c.fn === "set_default_font");
    assert.ok(fontCall);
    assert.deepEqual(fontCall.bytes, deferred);
  });
});

test("createArtemisSession retries deferred default font after transient session state errors", async () => {
  await withMockFetch(async () => {
    const {factory, calls} = createMockWasmFactory({fontFailures: 2});
    let resolveFont;
    const fontPromise = new Promise((resolve) => { resolveFont = resolve; });
    const session = await createArtemisSession(factory, makeProjectOptions({
      fontURL: undefined,
      loadFont: () => fontPromise,
    }));
    const deferred = new Uint8Array([4, 3, 2, 1]);
    resolveFont(deferred);
    await new Promise((resolve) => setTimeout(resolve, 60));
    await session.close();
    const fontCalls = calls.filter((c) => c.fn === "set_default_font");
    assert.equal(fontCalls.length, 3);
    assert.deepEqual(fontCalls[2].bytes, deferred);
  });
});

test("createArtemisSession retries deferred loadFont after transient network failure", async () => {
  await withMockFetch(async () => {
    const events = new EventTarget();
    const prevAdd = globalThis.addEventListener;
    const prevRemove = globalThis.removeEventListener;
    globalThis.addEventListener = events.addEventListener.bind(events);
    globalThis.removeEventListener = events.removeEventListener.bind(events);
    try {
      const {factory, calls} = createMockWasmFactory();
      let attempts = 0;
      const deferred = new Uint8Array([7, 7, 7, 7]);
      const session = await createArtemisSession(factory, makeProjectOptions({
        fontURL: undefined,
        loadFont: async () => {
          attempts += 1;
          if (attempts === 1) {
            throw new Error("CONTENT_IO_NETWORK_FAILED");
          }
          return deferred;
        },
      }));
      await new Promise((resolve) => setTimeout(resolve, 25));
      assert.equal(attempts, 1);
      events.dispatchEvent(new Event("online"));
      await new Promise((resolve) => setTimeout(resolve, 40));
      await session.close();
      assert.equal(attempts, 2);
      const fontCall = calls.find((c) => c.fn === "set_default_font");
      assert.ok(fontCall, "expected set_default_font after loadFont retry succeeded");
      assert.deepEqual(fontCall.bytes, deferred);
    } finally {
      globalThis.addEventListener = prevAdd;
      globalThis.removeEventListener = prevRemove;
    }
  });
});
