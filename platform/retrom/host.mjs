// Retrom Artemis Host Session Driver (MPL-2.0).
// Drives art3m1s-core v2 WASM over async Retrom Content I/O, WebGL2 ARFP renderer,
// WebAudio mixer, video host, and native save store.

import {openPfsVfs} from "./pfs-vfs.mjs";
import {decodeArfpPacket, createArfpRenderer} from "./arfp-webgl2.mjs";
import {createSaveStore} from "./saves.mjs";
import {createAudioHost} from "./audio.mjs";
import {createVideoHost} from "./video.mjs";
import {attachInput} from "./input.mjs";
import {showArtemisDialog} from "./dialogs.mjs";

const DOMAIN_RUNTIME = 1;
const DOMAIN_IO = 3;
const DOMAIN_UI = 4;
const DOMAIN_MEDIA = 5;
const DOMAIN_RENDER = 6;
const DOMAIN_DIAGNOSTICS = 7;

const RUNTIME_SESSION_CHANGED = 1;
const RUNTIME_PROJECT_READY = 2;
const RUNTIME_EXIT_REQUESTED = 3;
const RUNTIME_CLOSED = 4;

const IO_STAT = 1;
const IO_READ = 2;
const IO_WRITE_ATOMIC = 4;
const IO_DELETE = 5;
const IO_WRITE_ABORT = 6;

const UI_DIALOG = 2;
const UI_AVOID = 4;

const MEDIA_AUDIO_COMMAND = 1;
const MEDIA_VIDEO_COMMAND = 2;

const RENDER_CAPTURE = 1;
const RENDER_SAVE_CAPTURE = 2;

const PHASE_LOADING = 1;
const PHASE_RUNNING = 2;
const PHASE_CLOSING = 3;
const PHASE_CLOSED = 4;
const PHASE_FAULTED = 5;

const HOST_CAPS = 1 | 2 | 4 | 32; // IO | UI | MEDIA | CHUNKED_WRITES
const RENDERER_CAPS = 1 | 2 | 4 | 8 | 16 | 64; // SPRITES | TRANSITIONS | SCREENSHOTS | GROUPS | EMOTE | GLSL

const utf8Encoder = new TextEncoder();
const utf8Decoder = new TextDecoder("utf-8", {fatal: false});

export function selectSystemIniPlatform(iniBytes) {
  const text = utf8Decoder.decode(iniBytes);
  const sections = [];
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    const match = line.match(/^\[([A-Za-z0-9_.-]+)\]$/);
    if (match) sections.push(match[1].toUpperCase());
  }
  if (sections.includes("WINDOWS")) return "WINDOWS";
  if (sections.includes("WIN32")) return "WIN32";
  return sections[0] ?? "WINDOWS";
}

function encodeRgbaToPngBytes(doc, capture, targetW, targetH) {
  const srcW = capture.width;
  const srcH = capture.height;
  const outW = targetW && targetW > 0 ? targetW : srcW;
  const outH = targetH && targetH > 0 ? targetH : srcH;
  const srcCanvas = doc.createElement("canvas");
  srcCanvas.width = srcW;
  srcCanvas.height = srcH;
  const srcCtx = srcCanvas.getContext("2d");
  const imgData = srcCtx.createImageData(srcW, srcH);
  imgData.data.set(capture.rgba);
  srcCtx.putImageData(imgData, 0, 0);

  let outCanvas = srcCanvas;
  if (outW !== srcW || outH !== srcH) {
    outCanvas = doc.createElement("canvas");
    outCanvas.width = outW;
    outCanvas.height = outH;
    const outCtx = outCanvas.getContext("2d");
    outCtx.imageSmoothingEnabled = true;
    outCtx.drawImage(srcCanvas, 0, 0, outW, outH);
  }
  return new Promise((resolve, reject) => {
    outCanvas.toBlob(async (blob) => {
      if (!blob) {
        reject(new Error("ARTEMIS_PNG_ENCODE_FAILED"));
        return;
      }
      resolve(new Uint8Array(await blob.arrayBuffer()));
    }, "image/png");
  });
}

export async function createArtemisSession(wasmFactory, options) {
  const {canvas, files, readFile, identity, restore, wasmURL, fontURL, loadFont, textHook, onExit, onFailure} = options;
  const doc = canvas?.ownerDocument ?? null;

  const [wasmRes, fontRes, vfs] = await Promise.all([
    fetch(wasmURL).then((r) => {
      if (!r.ok) throw new Error("ARTEMIS_WASM_LOAD_FAILED");
      return r.arrayBuffer();
    }),
    !loadFont && fontURL
      ? fetch(fontURL).then((r) => {
          if (!r.ok) throw new Error("ARTEMIS_FONT_LOAD_FAILED");
          return r.arrayBuffer();
        })
      : Promise.resolve(null),
    openPfsVfs(files, readFile),
  ]);

  const iniBytes = await vfs.readAll("system.ini", 4 * 1024 * 1024);
  if (!iniBytes || !iniBytes.byteLength) {
    throw new Error("ARTEMIS_SYSTEM_INI_MISSING");
  }
  const platform = selectSystemIniPlatform(iniBytes);

  const wasmBytes = new Uint8Array(wasmRes);
  const wasm = await wasmFactory({
    instantiateWasm(imports, receiveInstance) {
      WebAssembly.instantiate(wasmBytes, imports)
        .then((result) => receiveInstance(result.instance, result.module))
        .catch((err) => {
          throw err;
        });
      return {};
    },
    print: () => {},
    printErr: () => {},
  });

  const allocCopy = (bytes) => {
    const ptr = wasm._artemis_alloc(bytes.byteLength);
    if (bytes.byteLength > 0) wasm.HEAPU8.set(bytes, ptr);
    return {ptr, len: bytes.byteLength};
  };

  const freeBuf = (buf) => {
    if (buf && buf.ptr) wasm._artemis_free(buf.ptr, buf.len);
  };

  const readLastError = (sid) => {
    const len = wasm._artemis_last_error_len(sid);
    if (!len) return "unknown error";
    const ptr = wasm._artemis_last_error_ptr(sid);
    return utf8Decoder.decode(wasm.HEAPU8.subarray(ptr, ptr + len));
  };

  const seed = (Date.now() ^ Math.floor(Math.random() * 0xffffffff)) >>> 0;
  const rendererCaps = canvas ? RENDERER_CAPS : 0;
  const sessionId = wasm._artemis_create(HOST_CAPS, rendererCaps, seed || 1);
  if (!sessionId) throw new Error("ARTEMIS_RUNTIME_CREATE_FAILED");

  const saveStore = createSaveStore(identity, restore ?? null);
  const renderer = canvas ? createArfpRenderer(canvas) : null;

  let currentEpoch = 0;
  let stopped = false;
  let faulted = false;
  let paused = false;
  let shutdownRequested = false;
  let exitNotified = false;
  let frames = 0;
  let lastRenderedFrameId = 0;
  let stageWidth = 1280;
  let stageHeight = 720;
  let lastPhase = PHASE_LOADING;

  let frameCounter = 0;
  let pendingFrame = null;
  let logicMs = 0;
  let lastWallMs = performance.now();
  let rafId = null;
  let pumpScheduled = false;
  let inflightAsync = 0;
  let shutdownWaiters = [];
  let startupResolve = null;
  let startupReject = null;
  let startupDone = false;

  const captures = new Map();
  let closing = null;
  let disposeInput = null;
  let pendingDefaultFont = null;
  let cancelFontRetry = null;

  const applyDefaultFont = (fontBytes) => {
    if (!fontBytes || fontBytes.byteLength === 0 || stopped || currentEpoch <= 0) return true;
    const fontBuf = allocCopy(fontBytes);
    try {
      return wasm._artemis_set_default_font(sessionId, currentEpoch, fontBuf.ptr, fontBuf.len) === 0;
    } finally {
      freeBuf(fontBuf);
    }
  };

  const fail = (err) => {
    if (stopped || faulted) return;
    faulted = true;
    stopped = true;
    cancelFontRetry?.();
    cancelFontRetry = null;
    if (rafId !== null) {
      if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(rafId);
      else clearInterval(rafId);
      rafId = null;
    }
    const error = err instanceof Error ? err : new Error(String(err));
    if (!startupDone && startupReject) {
      startupDone = true;
      startupReject(error);
      void close().catch(() => {});
      return;
    }
    onFailure?.(error);
    void close().catch(() => {});
  };

  const submitReply = (reqId, metaObj, blobBytes = null) => {
    if (stopped) return;
    const metaBytes = utf8Encoder.encode(JSON.stringify(metaObj));
    const metaBuf = allocCopy(metaBytes);
    const blobBuf = blobBytes && blobBytes.byteLength > 0 ? allocCopy(blobBytes) : {ptr: 0, len: 0};
    try {
      wasm._artemis_submit_reply(sessionId, reqId, metaBuf.ptr, metaBuf.len, blobBuf.ptr, blobBuf.len);
    } finally {
      freeBuf(metaBuf);
      freeBuf(blobBuf);
    }
  };

  const splitU64 = (value) => {
    const id = typeof value === "bigint" ? value : BigInt(String(value));
    return [Number(id & 0xffffffffn) >>> 0, Number((id >> 32n) & 0xffffffffn) >>> 0];
  };

  const reportPlaybackStatus = (epoch, playbackId, status) => {
    if (stopped || epoch !== currentEpoch) return;
    const [lo, hi] = splitU64(playbackId);
    wasm._artemis_submit_playback_status(sessionId, epoch, lo, hi, status);
  };

  const submitVideoFrame = (epoch, playbackId, frameId, width, height, rgba) => {
    if (stopped || epoch !== currentEpoch) return;
    const [lo, hi] = splitU64(playbackId);
    const buf = allocCopy(rgba);
    try {
      wasm._artemis_submit_video_frame(sessionId, epoch, lo, hi, frameId, width, height, buf.ptr, buf.len);
    } finally {
      freeBuf(buf);
    }
  };

  const audio = createAudioHost(vfs, reportPlaybackStatus);
  const video = createVideoHost(vfs, canvas, reportPlaybackStatus, submitVideoFrame);

  const schedulePump = () => {
    if (stopped || pumpScheduled) return;
    pumpScheduled = true;
    queueMicrotask(() => {
      pumpScheduled = false;
      if (!stopped && (!paused || shutdownRequested)) {
        stepAndDrain();
      }
    });
  };

  const getTextureRgbaForFrame = (frameId) => (index) => {
    const len = wasm._artemis_copy_frame_texture(sessionId, frameId, index);
    if (!len) return null;
    const ptr = wasm._artemis_scratch_texture_ptr(sessionId);
    const view = new Uint8Array(wasm.HEAPU8.subarray(ptr, ptr + len));
    wasm._artemis_release_scratch_texture(sessionId);
    return view;
  };

  const handleRenderCapture = (reqId, meta) => {
    const targetId = Number(meta.render_frame_id);
    if (!renderer || !Number.isSafeInteger(targetId) || targetId < 1) {
      submitReply(reqId, {status: "unsupported"});
      return;
    }
    const acquired = wasm._artemis_acquire_frame(sessionId, targetId - 1);
    if (acquired <= 0) {
      submitReply(reqId, {status: "io_error", message: "frame unavailable"});
      return;
    }
    try {
      const pLen = wasm._artemis_frame_packet_len(sessionId);
      const pPtr = wasm._artemis_frame_packet_ptr(sessionId);
      const packetBytes = wasm.HEAPU8.slice(pPtr, pPtr + pLen);
      const packet = decodeArfpPacket(packetBytes);
      const captured = renderer.capturePacketRgba(packet, getTextureRgbaForFrame(acquired));
      captures.clear();
      captures.set(String(reqId), captured);
      submitReply(reqId, {status: "ok"});
    } catch (err) {
      submitReply(reqId, {status: "io_error", message: String(err)});
    } finally {
      wasm._artemis_release_frame(sessionId);
    }
  };

  const handleRenderSaveCapture = (reqId, evEpoch, meta) => {
    const cap = captures.get(String(meta.capture_id));
    if (!cap || !doc) {
      submitReply(reqId, {status: "not_found"});
      return;
    }
    inflightAsync++;
    void encodeRgbaToPngBytes(doc, cap, meta.width, meta.height)
      .then((pngBytes) => {
        inflightAsync--;
        if (stopped || evEpoch !== currentEpoch) return;
        const res = saveStore.writeAtomic(meta.key, pngBytes);
        submitReply(reqId, res.ok ? {status: "ok"} : {status: res.status, message: res.message});
        schedulePump();
      })
      .catch((err) => {
        inflightAsync--;
        if (stopped || evEpoch !== currentEpoch) return;
        submitReply(reqId, {status: "io_error", message: String(err)});
        schedulePump();
      });
  };

  const drainEvents = () => {
    let processed = 0;
    while (!stopped && processed < 4096) {
      const has = wasm._artemis_poll_event(sessionId);
      if (has <= 0) break;
      processed++;
      const domain = wasm._artemis_event_domain(sessionId);
      const kind = wasm._artemis_event_kind(sessionId);
      const evEpoch = wasm._artemis_event_epoch(sessionId);
      const reqId = wasm._artemis_event_request_id(sessionId);
      const needsReply = wasm._artemis_event_requires_reply(sessionId) !== 0;

      const mLen = wasm._artemis_event_meta_len(sessionId);
      const mPtr = wasm._artemis_event_meta_ptr(sessionId);
      const metaStr = mLen ? utf8Decoder.decode(wasm.HEAPU8.subarray(mPtr, mPtr + mLen)) : "{}";
      let meta = {};
      try { meta = JSON.parse(metaStr); } catch {}

      const bLen = wasm._artemis_event_blob_len(sessionId);
      const bPtr = wasm._artemis_event_blob_ptr(sessionId);
      const blob = bLen ? wasm.HEAPU8.slice(bPtr, bPtr + bLen) : new Uint8Array(0);

      if (domain === DOMAIN_RUNTIME) {
        if (kind === RUNTIME_SESSION_CHANGED) {
          currentEpoch = evEpoch;
          saveStore.clearTransactions();
          captures.clear();
          audio.resetSession();
          video.resetSession();
        } else if (kind === RUNTIME_PROJECT_READY) {
          // Project finished boot and entered Running.
        } else if (kind === RUNTIME_EXIT_REQUESTED) {
          if (!shutdownRequested) {
            void beginGracefulShutdown(true);
          }
        } else if (kind === RUNTIME_CLOSED) {
          const waiters = shutdownWaiters;
          shutdownWaiters = [];
          for (const resolve of waiters) resolve();
        }
      } else if (domain === DOMAIN_IO) {
        if (kind === IO_STAT) {
          if (meta.namespace === "asset") {
            const info = vfs.stat(meta.key);
            submitReply(reqId, info.found
              ? {status: "ok", found: true, size: String(info.size), revision: String(info.revision)}
              : {status: "ok", found: false});
          } else if (meta.namespace === "save") {
            const info = saveStore.stat(meta.key);
            if (info.found) {
              const reply = {status: "ok", found: true, size: String(info.size), revision: String(info.revision)};
              if (info.modifiedUtcMs !== null) reply.modified_utc_ms = String(info.modifiedUtcMs);
              submitReply(reqId, reply);
            } else {
              submitReply(reqId, {status: "ok", found: false});
            }
          } else {
            submitReply(reqId, {status: "denied"});
          }
        } else if (kind === IO_READ) {
          const offset = Number.parseInt(String(meta.offset ?? "0"), 10);
          const length = Number.parseInt(String(meta.length ?? "0"), 10);
          if (meta.namespace === "save") {
            const res = saveStore.read(meta.key, meta.revision, offset, length);
            if (res.ok) {
              submitReply(reqId, {status: "ok", revision: String(res.revision), eof: res.eof}, res.bytes);
            } else {
              submitReply(reqId, {status: res.status, message: res.message});
            }
          } else if (meta.namespace === "asset") {
            const info = vfs.stat(meta.key);
            if (!info.found) {
              submitReply(reqId, {status: "not_found"});
            } else if (meta.revision && String(info.revision) !== String(meta.revision)) {
              submitReply(reqId, {status: "io_error", message: "revision changed"});
            } else {
              inflightAsync++;
              void vfs.read(meta.key, offset, length)
                .then((bytes) => {
                  inflightAsync--;
                  if (stopped || evEpoch !== currentEpoch) return;
                  const eof = offset + bytes.byteLength >= info.size;
                  submitReply(reqId, {status: "ok", revision: String(info.revision), eof}, bytes);
                  schedulePump();
                })
                .catch((err) => {
                  inflightAsync--;
                  if (stopped || evEpoch !== currentEpoch) return;
                  submitReply(reqId, {status: "io_error", message: String(err)});
                  schedulePump();
                });
            }
          } else {
            submitReply(reqId, {status: "denied"});
          }
        } else if (kind === IO_WRITE_ATOMIC) {
          if (meta.namespace !== "save") {
            submitReply(reqId, {status: "denied"});
          } else if (meta.transaction_id !== undefined && meta.transaction_id !== null) {
            const res = saveStore.writeChunk(
              String(meta.transaction_id),
              meta.key,
              Number.parseInt(String(meta.size), 10),
              Number.parseInt(String(meta.offset), 10),
              blob,
            );
            if (res.ok) {
              submitReply(reqId, {
                status: res.status,
                transaction_id: String(meta.transaction_id),
                next_offset: String(res.nextOffset),
              });
            } else {
              submitReply(reqId, {status: res.status, message: res.message});
            }
          } else {
            const res = saveStore.writeAtomic(meta.key, blob);
            submitReply(reqId, res.ok ? {status: "ok"} : {status: res.status, message: res.message});
          }
        } else if (kind === IO_DELETE) {
          if (meta.namespace !== "save") {
            submitReply(reqId, {status: "denied"});
          } else {
            const res = saveStore.remove(meta.key);
            submitReply(reqId, res.ok ? {status: "ok"} : {status: res.status});
          }
        } else if (kind === IO_WRITE_ABORT) {
          saveStore.abortTransaction(String(meta.transaction_id));
        } else if (needsReply) {
          submitReply(reqId, {status: "unsupported"});
        }
      } else if (domain === DOMAIN_UI) {
        if (kind === UI_DIALOG) {
          inflightAsync++;
          void showArtemisDialog(canvas, meta)
            .then((reply) => {
              inflightAsync--;
              if (stopped || evEpoch !== currentEpoch) return;
              submitReply(reqId, reply);
              schedulePump();
            })
            .catch(() => {
              inflightAsync--;
              if (stopped || evEpoch !== currentEpoch) return;
              submitReply(reqId, {status: "cancelled"});
              schedulePump();
            });
        } else if (kind === UI_AVOID) {
          audio.setAvoidMute(Boolean(meta.mute));
        } else if (needsReply) {
          submitReply(reqId, {status: "unsupported"});
        }
      } else if (domain === DOMAIN_MEDIA) {
        if (kind === MEDIA_AUDIO_COMMAND) {
          if (meta.op === "restore" && meta.stop_video) video.resetSession();
          audio.handleCommand(evEpoch, meta);
        } else if (kind === MEDIA_VIDEO_COMMAND) {
          video.handleCommand(evEpoch, meta);
        } else if (needsReply) {
          submitReply(reqId, {status: "unsupported"});
        }
      } else if (domain === DOMAIN_RENDER) {
        if (kind === RENDER_CAPTURE) {
          handleRenderCapture(reqId, meta);
        } else if (kind === RENDER_SAVE_CAPTURE) {
          handleRenderSaveCapture(reqId, evEpoch, meta);
        } else if (needsReply) {
          submitReply(reqId, {status: "unsupported"});
        }
      } else if (domain === DOMAIN_DIAGNOSTICS) {
        // Silently drained.
      } else if (needsReply) {
        submitReply(reqId, {status: "unsupported"});
      }
    }
  };

  const presentLatestFrame = () => {
    if (!renderer || stopped) return false;
    const fid = wasm._artemis_acquire_frame(sessionId, lastRenderedFrameId);
    if (fid <= 0) return false;
    try {
      const pLen = wasm._artemis_frame_packet_len(sessionId);
      const pPtr = wasm._artemis_frame_packet_ptr(sessionId);
      const packetBytes = wasm.HEAPU8.slice(pPtr, pPtr + pLen);
      const packet = decodeArfpPacket(packetBytes);
      if (packet.stageWidth !== stageWidth || packet.stageHeight !== stageHeight) {
        stageWidth = packet.stageWidth;
        stageHeight = packet.stageHeight;
        canvas.style.aspectRatio = `${stageWidth} / ${stageHeight}`;
      }
      renderer.renderPacket(packet, getTextureRgbaForFrame(fid));
      lastRenderedFrameId = fid;
      frames++;
      return true;
    } finally {
      wasm._artemis_release_frame(sessionId);
    }
  };

  const stepAndDrain = () => {
    if (stopped) return;
    // Allow rapid synchronous IO/stat continuation bursts within one tick,
    // bounded by a 12ms frame budget so heavy startup stat scans finish quickly
    // without blocking the browser UI thread.
    const burstStart = performance.now();
    for (let burst = 0; burst < 4096 && !stopped; burst++) {
      if (burst > 0 && performance.now() - burstStart >= 12) break;
      let frame = pendingFrame;
      if (!frame && pendingDefaultFont && currentEpoch > 0) {
        const fontBytes = pendingDefaultFont;
        if (applyDefaultFont(fontBytes)) {
          pendingDefaultFont = null;
        } else {
          const err = readLastError(sessionId);
          if (!err.includes("current session state")) {
            pendingDefaultFont = null;
            console.warn(`[artemis] deferred default font install failed: ${err}`);
          }
        }
      }
      if (!frame) {
        const now = performance.now();
        const dt = Math.min(Math.max(0, now - lastWallMs), 100);
        lastWallMs = now;
        if (!paused) logicMs += dt;
        frameCounter++;
        frame = {
          id: frameCounter,
          monotonicNs: Math.floor(logicMs * 1e6),
          utcMs: Date.now(),
          tzMin: -new Date().getTimezoneOffset(),
        };
      }

      const bits = wasm._artemis_step(
        sessionId,
        frame.id,
        frame.monotonicNs,
        frame.utcMs,
        frame.tzMin,
      );
      if (bits < 0) {
        fail(new Error(`ARTEMIS_STEP_FAILED:${readLastError(sessionId)}`));
        return;
      }

      const waitingIo = (bits & 1) !== 0;
      const backpressured = (bits & 2) !== 0;
      const waitingUi = (bits & 4) !== 0;
      const waitingRender = (bits & 8) !== 0;
      const phase = (bits >> 8) & 0x0f;
      lastPhase = phase;

      const sw = wasm._artemis_stage_width(sessionId);
      const sh = wasm._artemis_stage_height(sessionId);
      if (sw > 0 && sh > 0 && (sw !== stageWidth || sh !== stageHeight)) {
        stageWidth = sw;
        stageHeight = sh;
        if (canvas) canvas.style.aspectRatio = `${stageWidth} / ${stageHeight}`;
      }

      const frameBlocked = waitingIo || backpressured || waitingUi || waitingRender;
      pendingFrame = frameBlocked ? frame : null;

      const beforeAsync = inflightAsync;
      drainEvents();

      if (phase === PHASE_FAULTED) {
        fail(new Error(`ARTEMIS_RUNTIME_FAULTED:${readLastError(sessionId)}`));
        return;
      }

      presentLatestFrame();

      if (!startupDone && (frames > 0 || (!canvas && phase === PHASE_RUNNING) || phase === PHASE_CLOSED)) {
        startupDone = true;
        startupResolve?.();
      }

      if (phase === PHASE_CLOSED) {
        const waiters = shutdownWaiters;
        shutdownWaiters = [];
        for (const resolve of waiters) resolve();
        break;
      }

      // If this frame is still blocked and all replies were handled synchronously (no new async IO pending),
      // immediately continue the same frame in this burst. Otherwise yield to async IO or next animation frame.
      if (frameBlocked && inflightAsync === 0 && beforeAsync === 0) {
        continue;
      }
      break;
    }
  };

  const beginGracefulShutdown = async (notifyHostExit) => {
    if (stopped || shutdownRequested) return;
    shutdownRequested = true;
    disposeInput?.release();
    // Request shutdown; retry a few steps if core is mid-frame waiting on IO.
    for (let attempt = 0; attempt < 20 && !stopped && lastPhase !== PHASE_CLOSED; attempt++) {
      const rc = wasm._artemis_request_shutdown(sessionId, currentEpoch);
      if (rc === 0) break;
      stepAndDrain();
      await new Promise((r) => setTimeout(r, 16));
    }
    if (!stopped && lastPhase !== PHASE_CLOSED) {
      await new Promise((resolve) => {
        let done = false;
        let pumpTimer = null;
        const finish = () => {
          if (done) return;
          done = true;
          clearTimeout(timeoutId);
          if (pumpTimer !== null) clearTimeout(pumpTimer);
          resolve();
        };
        const timeoutId = setTimeout(finish, 2500);
        shutdownWaiters.push(finish);
        const pump = () => {
          if (done || stopped || lastPhase === PHASE_CLOSED) { finish(); return; }
          stepAndDrain();
          if (!done && lastPhase !== PHASE_CLOSED) pumpTimer = setTimeout(pump, 10);
        };
        pump();
      });
    }
    if (notifyHostExit && !exitNotified && !stopped) {
      exitNotified = true;
      onExit?.();
    }
  };

  const close = () => closing ??= (async () => {
    if (!stopped && !faulted && currentEpoch > 0 && lastPhase === PHASE_RUNNING && !shutdownRequested) {
      await beginGracefulShutdown(false).catch(() => {});
    }
    stopped = true;
    cancelFontRetry?.();
    cancelFontRetry = null;
    if (rafId !== null) {
      if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(rafId);
      else clearInterval(rafId);
      rafId = null;
    }
    disposeInput?.();
    disposeInput = null;
    video.close();
    await audio.close();
    renderer?.dispose();
    captures.clear();
    wasm._artemis_destroy(sessionId);
  })();

  // Open project & supply default fallback font.
  const reportedOs = platform === "WIN32" || platform === "WINDOWS" ? "windows" : platform.toLowerCase();
  const iniBuf = allocCopy(iniBytes);
  const platBuf = allocCopy(utf8Encoder.encode(platform));
  const osBuf = allocCopy(utf8Encoder.encode(reportedOs));
  let epoch;
  try {
    epoch = wasm._artemis_open_project(sessionId, iniBuf.ptr, iniBuf.len, platBuf.ptr, platBuf.len, osBuf.ptr, osBuf.len);
  } finally {
    freeBuf(iniBuf);
    freeBuf(platBuf);
    freeBuf(osBuf);
  }
  if (epoch < 0) {
    await close();
    throw new Error(`ARTEMIS_OPEN_PROJECT_FAILED:${readLastError(sessionId)}`);
  }
  currentEpoch = epoch;

  const fontBytes = fontRes ? new Uint8Array(fontRes) : null;
  if (fontBytes && fontBytes.byteLength > 0) {
    if (!applyDefaultFont(fontBytes)) {
      await close();
      throw new Error(`ARTEMIS_SET_FONT_FAILED:${readLastError(sessionId)}`);
    }
  } else if (typeof loadFont === "function") {
    const fontRetryDelaysMs = [2000, 5000, 10000, 20000];
    const startDeferredFontLoad = (attempt = 0) => {
      if (stopped) return;
      Promise.resolve()
        .then(() => loadFont())
        .then((loaded) => {
          if (stopped || !loaded) return;
          const bytes = loaded instanceof Uint8Array
            ? loaded
            : ArrayBuffer.isView(loaded)
              ? new Uint8Array(loaded.buffer, loaded.byteOffset, loaded.byteLength)
              : loaded instanceof ArrayBuffer
                ? new Uint8Array(loaded)
                : null;
          if (!bytes || bytes.byteLength === 0) return;
          if (!pendingFrame && currentEpoch > 0) {
            if (applyDefaultFont(bytes)) {
              schedulePump();
            } else {
              pendingDefaultFont = bytes;
            }
          } else {
            pendingDefaultFont = bytes;
          }
        })
        .catch((err) => {
          if (stopped) return;
          if (attempt === 0) {
            console.warn("[artemis] deferred default font load failed:", err);
          }
          const delayMs = fontRetryDelaysMs[Math.min(attempt, fontRetryDelaysMs.length - 1)];
          let retryTimer = null;
          const trigger = () => {
            cancelFontRetry?.();
            cancelFontRetry = null;
            if (!stopped) startDeferredFontLoad(attempt + 1);
          };
          const onlineTargets = [...new Set([doc?.defaultView, globalThis].filter(
            (t) => t && typeof t.addEventListener === "function" && typeof t.removeEventListener === "function",
          ))];
          const cleanup = () => {
            if (retryTimer !== null) {
              clearTimeout(retryTimer);
              retryTimer = null;
            }
            for (const target of onlineTargets) {
              target.removeEventListener("online", trigger);
            }
          };
          cancelFontRetry = cleanup;
          for (const target of onlineTargets) {
            target.addEventListener("online", trigger, {once: true});
          }
          retryTimer = setTimeout(trigger, delayMs);
        });
    };
    startDeferredFontLoad(0);
  }

  if (textHook != null) {
    const hookBytes = textHook instanceof Uint8Array
      ? textHook
      : ArrayBuffer.isView(textHook)
        ? new Uint8Array(textHook.buffer, textHook.byteOffset, textHook.byteLength)
        : textHook instanceof ArrayBuffer
          ? new Uint8Array(textHook)
          : null;
    if (!hookBytes) {
      await close();
      throw new Error("ARTEMIS_TEXT_HOOK_INVALID");
    }
    if (typeof wasm._artemis_set_text_hook === "function") {
      const hookBuf = hookBytes.byteLength > 0 ? allocCopy(hookBytes) : {ptr: 0, len: 0};
      try {
        const rc = wasm._artemis_set_text_hook(sessionId, currentEpoch, hookBuf.ptr, hookBuf.len);
        if (rc !== 0) {
          await close();
          throw new Error(`ARTEMIS_SET_TEXT_HOOK_FAILED:${readLastError(sessionId)}`);
        }
      } finally {
        freeBuf(hookBuf);
      }
    }
  }

  if (canvas) {
    disposeInput = attachInput(
      canvas,
      () => ({width: stageWidth, height: stageHeight}),
      {
        key: (code, down) => {
          if (!stopped && !paused && currentEpoch > 0) {
            wasm._artemis_submit_key(sessionId, currentEpoch, code, down ? 1 : 0);
          }
        },
        pointer: (x, y) => {
          if (!stopped && !paused && currentEpoch > 0) {
            wasm._artemis_submit_pointer(sessionId, currentEpoch, x, y);
          }
        },
        touch: (touchId, phase, x, y) => {
          if (!stopped && !paused && currentEpoch > 0) {
            wasm._artemis_submit_touch(sessionId, currentEpoch, touchId, phase, x, y);
          }
        },
        focusLost: () => {
          if (!stopped && currentEpoch > 0) {
            wasm._artemis_submit_focus_lost(sessionId, currentEpoch);
          }
        },
      },
      () => audio.unlock(),
    );
  }

  const loop = () => {
    if (stopped || faulted) return;
    if ((!paused || shutdownRequested) && !(pendingFrame && inflightAsync > 0)) {
      stepAndDrain();
    }
    if (!stopped && !faulted) {
      rafId = requestAnimationFrame(loop);
    }
  };

  // Start pumping and wait until first frame (or Running in headless mode) before returning.
  const startupReady = new Promise((resolve, reject) => {
    startupResolve = resolve;
    startupReject = reject;
  });

  const startupTimer = setTimeout(() => {
    if (!startupDone) {
      startupDone = true;
      if (lastPhase === PHASE_RUNNING || frames > 0) {
        startupResolve?.();
      } else {
        startupReject?.(new Error("ARTEMIS_STARTUP_TIMEOUT"));
      }
    }
  }, 30000);

  if (typeof requestAnimationFrame === "function") {
    lastWallMs = performance.now();
    stepAndDrain();
    rafId = requestAnimationFrame(loop);
  } else {
    // Headless Node host test mode: keep driving ticks until closed/faulted.
    rafId = setInterval(() => {
      if (stopped || faulted) {
        clearInterval(rafId);
        rafId = null;
        return;
      }
      if ((!paused || shutdownRequested) && !(pendingFrame && inflightAsync > 0)) {
        stepAndDrain();
      }
    }, 5);
    stepAndDrain();
  }

  try {
    await startupReady;
  } catch (err) {
    clearTimeout(startupTimer);
    await close();
    throw err;
  }
  clearTimeout(startupTimer);

  return {
    frames: () => frames,
    status: () => saveStore.status({paused: paused || shutdownRequested}),
    acknowledge: (revision) => saveStore.acknowledge(revision),
    export: async () => saveStore.exportSnapshot(),
    screenshot: () => new Promise((resolve, reject) => {
      if (!canvas) {
        reject(new Error("ARTEMIS_SCREENSHOT_UNAVAILABLE"));
        return;
      }
      canvas.toBlob(
        (blob) => (blob?.size ? resolve(blob) : reject(new Error("ARTEMIS_SCREENSHOT_UNAVAILABLE"))),
        "image/png",
      );
    }),
    pause: async () => {
      paused = true;
      disposeInput?.release();
      video.pause();
      await audio.pause();
    },
    resume: async () => {
      paused = false;
      lastWallMs = performance.now();
      video.resume();
      await audio.resume();
    },
    volume: (value) => {
      audio.setHostVolume(value);
      video.setHostVolume(value);
    },
    close,
  };
}
