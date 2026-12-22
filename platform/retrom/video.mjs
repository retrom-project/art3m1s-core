// Retrom Artemis Video Host (MPL-2.0).
// Handles Media domain kind=2 video commands (fullscreen overlay or concurrent layer frame upload).
// Resolves optional import-normalized H.264/AAC MP4 sidecars under _retrom/artemis-media/provenance.json
// first, then falls back to native browser-playable assets, and safely reports terminal status
// when no playable stream is available so scenario execution never stalls.

import {normalizeVfsKey} from "./pfs-vfs.mjs";

const STATUS_STARTED = 0;
const STATUS_ENDED = 1;
const STATUS_FAILED = 2;
const STATUS_CANCELLED = 3;

const PROVENANCE_KEY = "_retrom/artemis-media/provenance.json";
const MAX_PROVENANCE_BYTES = 2 * 1024 * 1024;
const MAX_VIDEO_BYTES = 256 * 1024 * 1024;
const EXTENSION_PROBES = [".mp4", ".webm", ".dat", ".wmv", ".ogv", ".mpg", ".mpeg", ".avi"];
const MASK_SYNC_TOLERANCE_S = 0.016;
const MASK_RATE_THRESHOLD_S = 0.04;
const MASK_PAUSE_THRESHOLD_S = 0.12;
const MASK_HARD_RESET_S = 1.5;
const MASK_STALE_FRAME_S = 0.028;
const MAX_MASK_BUFFER_FRAMES = 6;
const MASK_READY_TIMEOUT_MS = 4000;

export function guessVideoMime(key) {
  const lower = String(key ?? "").toLowerCase();
  if (lower.endsWith(".mp4") || lower.endsWith(".m4v")) return "video/mp4";
  if (lower.endsWith(".webm")) return "video/webm";
  if (lower.endsWith(".ogv") || lower.endsWith(".ogg")) return "video/ogg";
  return "";
}

function stripExtension(key) {
  const slash = key.lastIndexOf("/");
  const dot = key.lastIndexOf(".");
  return dot > slash ? key.slice(0, dot) : key;
}

export function deriveMaskVideoKey(rawKey) {
  const norm = normalizeVfsKey(rawKey);
  if (!norm) return null;
  const stem = stripExtension(norm);
  if (!stem || stem.endsWith("_m")) return null;
  const ext = norm.slice(stem.length);
  return `${stem}_m${ext}`;
}

export function applyVideoAlphaMask(rgba, maskRgba) {
  const len = Math.min(rgba.length, maskRgba.length);
  for (let i = 0; i + 3 < len; i += 4) {
    rgba[i + 3] = (77 * maskRgba[i] + 150 * maskRgba[i + 1] + 29 * maskRgba[i + 2]) >> 8;
  }
}

// Selects the newest frame pair whose presentation timestamps match within maxDeltaS.
export function selectSyncedFramePair(videoFrames, maskFrames, maxDeltaS = MASK_SYNC_TOLERANCE_S) {
  let best = null;
  for (let vi = videoFrames.length - 1; vi >= 0; vi--) {
    const vt = videoFrames[vi].t;
    for (let mi = maskFrames.length - 1; mi >= 0; mi--) {
      const absDelta = Math.abs(vt - maskFrames[mi].t);
      if (absDelta <= maxDeltaS) {
        if (
          !best ||
          vt > best.vt + 1e-6 ||
          (Math.abs(vt - best.vt) <= 1e-6 && absDelta < best.absDelta)
        ) {
          best = {vIndex: vi, mIndex: mi, vt, absDelta};
        }
      }
    }
    if (best && vt < best.vt - maxDeltaS) break;
  }
  return best ? {vIndex: best.vIndex, mIndex: best.mIndex, delta: best.absDelta} : null;
}

// Computes non-destructive PLL / pause-leader sync action between paired RGB and _m videos.
export function computeMaskSyncAction(
  videoTime,
  maskTime,
  {
    toleranceS = MASK_SYNC_TOLERANCE_S,
    rateThresholdS = MASK_RATE_THRESHOLD_S,
    pauseThresholdS = MASK_PAUSE_THRESHOLD_S,
    hardResetS = MASK_HARD_RESET_S,
  } = {},
) {
  const delta = videoTime - maskTime;
  const abs = Math.abs(delta);
  if (abs <= toleranceS) {
    return {mode: "locked", videoRate: 1, maskRate: 1, pauseVideo: false, pauseMask: false, hardReset: false};
  }
  if (abs > hardResetS) {
    return {mode: "reset", videoRate: 1, maskRate: 1, pauseVideo: false, pauseMask: false, hardReset: true};
  }
  if (delta > pauseThresholdS) {
    return {mode: "pause_video", videoRate: 1, maskRate: 1, pauseVideo: true, pauseMask: false, hardReset: false};
  }
  if (delta < -pauseThresholdS) {
    return {mode: "pause_mask", videoRate: 1, maskRate: 1, pauseVideo: false, pauseMask: true, hardReset: false};
  }
  if (abs > rateThresholdS) {
    return delta > 0
      ? {mode: "nudge", videoRate: 0.9, maskRate: 1.1, pauseVideo: false, pauseMask: false, hardReset: false}
      : {mode: "nudge", videoRate: 1.1, maskRate: 0.9, pauseVideo: false, pauseMask: false, hardReset: false};
  }
  return delta > 0
    ? {mode: "nudge", videoRate: 0.96, maskRate: 1.04, pauseVideo: false, pauseMask: false, hardReset: false}
    : {mode: "nudge", videoRate: 1.04, maskRate: 0.96, pauseVideo: false, pauseMask: false, hardReset: false};
}

function waitVideoReady(video, timeoutMs = MASK_READY_TIMEOUT_MS) {
  if (video.readyState >= 2) return Promise.resolve(true);
  return new Promise((resolve) => {
    let done = false;
    let timer = null;
    const finish = (ok) => {
      if (done) return;
      done = true;
      if (timer !== null) clearTimeout(timer);
      video.removeEventListener("loadeddata", onReady);
      video.removeEventListener("canplay", onReady);
      video.removeEventListener("error", onError);
      resolve(ok);
    };
    const onReady = () => finish(true);
    const onError = () => finish(false);
    video.addEventListener("loadeddata", onReady);
    video.addEventListener("canplay", onReady);
    video.addEventListener("error", onError);
    timer = setTimeout(() => finish(video.readyState >= 2), timeoutMs);
  });
}

function seekVideoToZero(video, timeoutMs = MASK_READY_TIMEOUT_MS) {
  return new Promise((resolve) => {
    let done = false;
    let timer = null;
    const finish = (ok) => {
      if (done) return;
      done = true;
      if (timer !== null) clearTimeout(timer);
      video.removeEventListener("seeked", onSeeked);
      video.removeEventListener("error", onError);
      resolve(ok);
    };
    const onSeeked = () => finish(true);
    const onError = () => finish(false);
    if (Math.abs(video.currentTime) <= 0.001 && !video.seeking) {
      finish(true);
      return;
    }
    video.addEventListener("seeked", onSeeked);
    video.addEventListener("error", onError);
    timer = setTimeout(() => finish(!video.seeking), timeoutMs);
    try {
      video.currentTime = 0;
    } catch {
      finish(false);
    }
  });
}

function clearBufferedFrames(list, pool) {
  while (list.length > 0) {
    const item = list.pop();
    if (item?.slot && pool) pool.push(item.slot);
  }
}

export function buildProvenanceIndex(json) {
  const exact = new Map();
  const byStem = new Map();
  if (!json || typeof json !== "object" || !Array.isArray(json.records)) {
    return {exact, byStem};
  }
  for (const rec of json.records) {
    if (!rec || typeof rec.key !== "string" || typeof rec.output !== "string") continue;
    const normKey = normalizeVfsKey(rec.key);
    const normOut = normalizeVfsKey(rec.output);
    const mime = typeof rec.mime === "string" && rec.mime ? rec.mime : guessVideoMime(normOut);
    if (!normKey || !normOut || !mime) continue;
    const entry = {key: normOut, mime};
    exact.set(normKey, entry);
    const stem = stripExtension(normKey);
    if (stem && !byStem.has(stem)) byStem.set(stem, entry);
  }
  return {exact, byStem};
}

export function resolvePlayableVideo(rawKey, provenance, vfs, canPlayType) {
  const norm = normalizeVfsKey(rawKey);
  if (!norm) return null;
  const stem = stripExtension(norm);

  // 1. Prefer import-normalized sidecar MP4s recorded in provenance.json.
  if (provenance) {
    const candidates = [provenance.exact.get(norm)];
    for (const ext of EXTENSION_PROBES) {
      candidates.push(provenance.exact.get(norm + ext));
      if (stem !== norm) candidates.push(provenance.exact.get(stem + ext));
    }
    candidates.push(provenance.byStem.get(norm));
    if (stem !== norm) candidates.push(provenance.byStem.get(stem));
    for (const hit of candidates) {
      if (hit && canPlayType(hit.mime) && vfs.stat(hit.key).found) {
        return hit;
      }
    }
  }

  // 2. Fallback to directly mounted native browser-playable files (MP4 / WebM / supported OGV).
  const directKeys = [norm];
  if (stem === norm) {
    for (const ext of [".mp4", ".webm", ".ogv"]) directKeys.push(norm + ext);
  }
  for (const key of directKeys) {
    const mime = guessVideoMime(key);
    if (mime && canPlayType(mime) && vfs.stat(key).found) {
      return {key, mime};
    }
  }
  return null;
}

export function createVideoHost(vfs, canvas, reportStatus, submitVideoFrame) {
  const active = new Map();
  let provenancePromise = null;
  let hostVolume = 1;
  let closed = false;
  let paused = false;

  const loadProvenance = () => {
    if (provenancePromise) return provenancePromise;
    provenancePromise = (async () => {
      try {
        if (!vfs.stat(PROVENANCE_KEY).found) return null;
        const bytes = await vfs.readAll(PROVENANCE_KEY, MAX_PROVENANCE_BYTES);
        if (!bytes || !bytes.byteLength) return null;
        const parsed = JSON.parse(new TextDecoder("utf-8").decode(bytes));
        return buildProvenanceIndex(parsed);
      } catch {
        return null;
      }
    })();
    return provenancePromise;
  };

  const cleanupEntry = (idKey, status = null) => {
    const entry = active.get(idKey);
    if (!entry) return;
    active.delete(idKey);
    entry.stopped = true;
    if (entry.rafId !== null) cancelAnimationFrame(entry.rafId);
    if (entry.videoRvfcId !== null && entry.video?.cancelVideoFrameCallback) {
      try { entry.video.cancelVideoFrameCallback(entry.videoRvfcId); } catch {}
      entry.videoRvfcId = null;
    }
    if (entry.maskRvfcId !== null && entry.maskVideo?.cancelVideoFrameCallback) {
      try { entry.maskVideo.cancelVideoFrameCallback(entry.maskRvfcId); } catch {}
      entry.maskRvfcId = null;
    }
    clearBufferedFrames(entry.videoBuf, entry.videoSlotPool);
    clearBufferedFrames(entry.maskBuf, entry.maskSlotPool);
    entry.videoSlotPool.length = 0;
    entry.maskSlotPool.length = 0;
    if (entry.keyListener && entry.win) {
      entry.win.removeEventListener("keydown", entry.keyListener, true);
    }
    if (entry.video) {
      try { entry.video.pause(); } catch {}
      entry.video.src = "";
      entry.video.remove();
    }
    if (entry.maskVideo) {
      try { entry.maskVideo.pause(); } catch {}
      entry.maskVideo.src = "";
      entry.maskVideo.remove();
    }
    if (entry.objectUrl) URL.revokeObjectURL(entry.objectUrl);
    if (entry.maskObjectUrl) URL.revokeObjectURL(entry.maskObjectUrl);
    if (status !== null && !entry.terminalSent) {
      entry.terminalSent = true;
      reportStatus(entry.epoch, entry.playbackId, status);
    }
  };

  const cleanupAll = (status = null) => {
    for (const idKey of [...active.keys()]) {
      cleanupEntry(idKey, status);
    }
  };

  const startPlay = async (epoch, cmd) => {
    const playbackId = BigInt(String(cmd.playback_id));
    const idKey = String(playbackId);
    const isLayer = cmd.layer !== null && cmd.layer !== undefined;

    if (cmd.replaces) {
      cleanupEntry(String(cmd.replaces), STATUS_CANCELLED);
    }
    if (!isLayer) {
      for (const [existingKey, existing] of [...active.entries()]) {
        if (!existing.isLayer) cleanupEntry(existingKey, STATUS_CANCELLED);
      }
    }

    const doc = canvas?.ownerDocument;
    if (closed || !doc) {
      reportStatus(epoch, playbackId, STATUS_FAILED);
      return;
    }

    const probe = doc.createElement("video");
    const canPlayType = (mime) => Boolean(probe.canPlayType(mime));
    const provenance = await loadProvenance();
    if (closed) {
      reportStatus(epoch, playbackId, STATUS_FAILED);
      return;
    }

    const source = resolvePlayableVideo(cmd.key, provenance, vfs, canPlayType);
    if (!source) {
      reportStatus(epoch, playbackId, STATUS_FAILED);
      return;
    }

    const maskKey = isLayer ? deriveMaskVideoKey(cmd.key) : null;
    const maskSource = maskKey ? resolvePlayableVideo(maskKey, provenance, vfs, canPlayType) : null;

    let bytes;
    let maskBytes = null;
    try {
      const [mainData, maskData] = await Promise.all([
        vfs.readAll(source.key, MAX_VIDEO_BYTES),
        maskSource ? vfs.readAll(maskSource.key, MAX_VIDEO_BYTES).catch(() => null) : Promise.resolve(null),
      ]);
      bytes = mainData;
      maskBytes = maskData && maskData.byteLength ? maskData : null;
    } catch {
      reportStatus(epoch, playbackId, STATUS_FAILED);
      return;
    }
    if (closed || !bytes || !bytes.byteLength) {
      reportStatus(epoch, playbackId, STATUS_FAILED);
      return;
    }

    const hasMask = Boolean(maskBytes && maskSource);
    const loopRequested = Boolean(cmd.loop);

    const blob = new Blob([bytes], {type: source.mime});
    const objectUrl = URL.createObjectURL(blob);
    const video = doc.createElement("video");
    video.src = objectUrl;
    // When paired with a companion _m mask video, manage loop restarts jointly in JS so
    // the two elements never wrap around independently out of phase.
    video.loop = hasMask ? false : loopRequested;
    video.playsInline = true;
    video.setAttribute("playsinline", "");
    video.setAttribute("webkit-playsinline", "");
    video.preload = "auto";
    video.muted = isLayer;
    video.volume = hostVolume;

    let maskObjectUrl = null;
    let maskVideo = null;
    if (hasMask) {
      maskObjectUrl = URL.createObjectURL(new Blob([maskBytes], {type: maskSource.mime}));
      maskVideo = doc.createElement("video");
      maskVideo.src = maskObjectUrl;
      maskVideo.loop = false;
      maskVideo.playsInline = true;
      maskVideo.setAttribute("playsinline", "");
      maskVideo.setAttribute("webkit-playsinline", "");
      maskVideo.preload = "auto";
      maskVideo.muted = true;
    }

    const entry = {
      epoch,
      playbackId,
      idKey,
      isLayer,
      loop: loopRequested,
      skip: Number(cmd.skip) || 0,
      video,
      objectUrl,
      maskVideo,
      maskObjectUrl,
      maskFailed: false,
      win: doc.defaultView,
      keyListener: null,
      rafId: null,
      videoRvfcId: null,
      maskRvfcId: null,
      videoMediaTime: null,
      maskMediaTime: null,
      videoBuf: [],
      maskBuf: [],
      videoSlotPool: [],
      maskSlotPool: [],
      syncPausedVideo: false,
      syncPausedMask: false,
      restarting: false,
      startedSent: false,
      frameId: 0,
      lastSubmittedTime: -1,
      stopped: false,
      terminalSent: false,
      scratchCanvas: null,
      scratchCtx: null,
      maskCanvas: null,
      maskCtx: null,
    };
    active.set(idKey, entry);

    if (!entry.isLayer && canvas.parentElement) {
      video.style.position = "absolute";
      video.style.inset = "0";
      video.style.width = "100%";
      video.style.height = "100%";
      video.style.objectFit = "contain";
      video.style.background = "#000";
      video.style.zIndex = "2";
      video.addEventListener("pointerdown", () => {
        if (entry.skip === 1) {
          cleanupEntry(idKey, STATUS_CANCELLED);
        } else if (video.muted) {
          video.muted = false;
        }
      });
      if (entry.skip === 1 && entry.win) {
        entry.keyListener = (e) => {
          if (e.code === "Escape" || e.code === "Enter" || e.code === "Space" || e.code === "NumpadEnter") {
            e.preventDefault();
            cleanupEntry(idKey, STATUS_CANCELLED);
          }
        };
        entry.win.addEventListener("keydown", entry.keyListener, true);
      }
      canvas.parentElement.appendChild(video);
    }

    const useMaskPair = () => Boolean(entry.maskVideo && !entry.maskFailed);
    const supportsRvfcPair = Boolean(
      entry.isLayer &&
      entry.maskVideo &&
      typeof video.requestVideoFrameCallback === "function" &&
      typeof entry.maskVideo.requestVideoFrameCallback === "function",
    );

    const acquireFrameSlot = (pool, w, h) => {
      let slot = pool.pop();
      if (!slot) {
        const c = doc.createElement("canvas");
        const ctx = c.getContext("2d", {willReadFrequently: true});
        slot = {canvas: c, ctx};
      }
      if (slot.canvas.width !== w || slot.canvas.height !== h) {
        slot.canvas.width = w;
        slot.canvas.height = h;
      }
      return slot;
    };

    const ensureScratch = (w, h, withMask) => {
      if (!entry.scratchCanvas) {
        entry.scratchCanvas = doc.createElement("canvas");
        entry.scratchCtx = entry.scratchCanvas.getContext("2d", {willReadFrequently: true});
      }
      if (entry.scratchCanvas.width !== w || entry.scratchCanvas.height !== h) {
        entry.scratchCanvas.width = w;
        entry.scratchCanvas.height = h;
      }
      if (withMask) {
        if (!entry.maskCanvas) {
          entry.maskCanvas = doc.createElement("canvas");
          entry.maskCtx = entry.maskCanvas.getContext("2d", {willReadFrequently: true});
        }
        if (entry.maskCanvas.width !== w || entry.maskCanvas.height !== h) {
          entry.maskCanvas.width = w;
          entry.maskCanvas.height = h;
        }
      }
    };

    const uploadFrameSources = (videoSrc, maskSrc, timestamp, preCaptured = false) => {
      const w = video.videoWidth;
      const h = video.videoHeight;
      if (w <= 0 || h <= 0) return;
      let img;
      if (preCaptured) {
        img = videoSrc.ctx.getImageData(0, 0, w, h);
        if (maskSrc) {
          const maskImg = maskSrc.ctx.getImageData(0, 0, w, h);
          applyVideoAlphaMask(img.data, maskImg.data);
        }
      } else {
        ensureScratch(w, h, Boolean(maskSrc));
        entry.scratchCtx.drawImage(videoSrc, 0, 0, w, h);
        img = entry.scratchCtx.getImageData(0, 0, w, h);
        if (maskSrc) {
          entry.maskCtx.drawImage(maskSrc, 0, 0, w, h);
          const maskImg = entry.maskCtx.getImageData(0, 0, w, h);
          applyVideoAlphaMask(img.data, maskImg.data);
        }
      }
      entry.lastSubmittedTime = timestamp;
      entry.frameId++;
      submitVideoFrame(epoch, playbackId, entry.frameId, w, h, new Uint8Array(img.data.buffer));
    };

    const restartPairedLoop = async () => {
      if (entry.stopped || entry.restarting || !useMaskPair()) return;
      entry.restarting = true;
      entry.syncPausedVideo = false;
      entry.syncPausedMask = false;
      try { video.pause(); } catch {}
      try { entry.maskVideo.pause(); } catch {}
      video.playbackRate = 1;
      entry.maskVideo.playbackRate = 1;
      clearBufferedFrames(entry.videoBuf, entry.videoSlotPool);
      clearBufferedFrames(entry.maskBuf, entry.maskSlotPool);
      entry.videoMediaTime = null;
      entry.maskMediaTime = null;
      entry.lastSubmittedTime = -1;
      await Promise.all([seekVideoToZero(video), seekVideoToZero(entry.maskVideo)]);
      entry.restarting = false;
      if (entry.stopped || paused || active.get(idKey) !== entry) return;
      await Promise.allSettled([video.play(), entry.maskVideo.play()]);
    };

    const applyDriftControl = (vTime, mTime) => {
      if (!useMaskPair() || entry.restarting || paused) return null;
      if (!entry.loop && (entry.maskVideo.ended || video.ended)) {
        // Never keep the remaining stream sync-paused once its companion has ended on a
        // one-shot video, otherwise WaitReason::VideoLayer can stall forever.
        video.playbackRate = 1;
        entry.maskVideo.playbackRate = 1;
        if (entry.syncPausedVideo && !video.ended) {
          entry.syncPausedVideo = false;
          if (video.paused) void video.play().catch(() => {});
        }
        if (entry.syncPausedMask && !entry.maskVideo.ended) {
          entry.syncPausedMask = false;
          if (entry.maskVideo.paused) {
            void entry.maskVideo.play().catch(() => { entry.maskFailed = true; });
          }
        }
        return {mode: "locked", videoRate: 1, maskRate: 1, pauseVideo: false, pauseMask: false, hardReset: false};
      }
      const action = computeMaskSyncAction(vTime, mTime);
      if (action.hardReset) {
        if (entry.loop) {
          void restartPairedLoop();
        } else {
          // Single-play large skew: pause leader and let follower catch up via one seek.
          if (vTime > mTime) {
            entry.syncPausedVideo = true;
            try { video.pause(); } catch {}
            try { entry.maskVideo.currentTime = vTime; } catch {}
          } else {
            entry.syncPausedMask = true;
            try { entry.maskVideo.pause(); } catch {}
            try { video.currentTime = mTime; } catch {}
          }
        }
        return action;
      }
      video.playbackRate = action.videoRate;
      entry.maskVideo.playbackRate = action.maskRate;
      if (action.pauseVideo) {
        entry.syncPausedVideo = true;
        if (!video.paused) {
          try { video.pause(); } catch {}
        }
        entry.syncPausedMask = false;
        if (entry.maskVideo.paused && !entry.maskVideo.ended) {
          void entry.maskVideo.play().catch(() => { entry.maskFailed = true; });
        }
      } else if (action.pauseMask) {
        entry.syncPausedMask = true;
        if (!entry.maskVideo.paused) {
          try { entry.maskVideo.pause(); } catch {}
        }
        entry.syncPausedVideo = false;
        if (video.paused && !video.ended) {
          void video.play().catch(() => {});
        }
      } else {
        if (entry.syncPausedVideo) {
          entry.syncPausedVideo = false;
          if (video.paused && !video.ended) void video.play().catch(() => {});
        }
        if (entry.syncPausedMask) {
          entry.syncPausedMask = false;
          if (entry.maskVideo.paused && !entry.maskVideo.ended) {
            void entry.maskVideo.play().catch(() => { entry.maskFailed = true; });
          }
        }
      }
      return action;
    };

    const flushMatchedPair = () => {
      if (entry.stopped || paused || entry.restarting || !useMaskPair()) return;
      const match = selectSyncedFramePair(entry.videoBuf, entry.maskBuf, MASK_SYNC_TOLERANCE_S);
      if (!match) return;
      const vItem = entry.videoBuf[match.vIndex];
      const mItem = entry.maskBuf[match.mIndex];
      if (vItem.t !== entry.lastSubmittedTime) {
        uploadFrameSources(vItem.slot, mItem.slot, vItem.t, true);
      }
      for (let i = 0; i <= match.vIndex; i++) {
        entry.videoSlotPool.push(entry.videoBuf[i].slot);
      }
      entry.videoBuf.splice(0, match.vIndex + 1);
      for (let i = 0; i <= match.mIndex; i++) {
        entry.maskSlotPool.push(entry.maskBuf[i].slot);
      }
      entry.maskBuf.splice(0, match.mIndex + 1);
    };

    const pushBufferedFrame = (list, pool, item) => {
      list.push(item);
      while (list.length > MAX_MASK_BUFFER_FRAMES) {
        const dropped = list.shift();
        if (dropped?.slot) pool.push(dropped.slot);
      }
    };

    const scheduleVideoRvfc = () => {
      if (entry.stopped || !supportsRvfcPair) return;
      entry.videoRvfcId = video.requestVideoFrameCallback((_now, meta) => {
        entry.videoRvfcId = null;
        if (entry.stopped || active.get(idKey) !== entry) return;
        const t = meta.mediaTime;
        entry.videoMediaTime = t;
        const w = video.videoWidth;
        const h = video.videoHeight;
        if (useMaskPair() && !entry.restarting && !paused && !video.seeking && w > 0 && h > 0) {
          // Only snapshot if the decoder surface has not already moved past meta.mediaTime
          // during a long main-thread stall; capture BEFORE any playbackRate/pause adjustment.
          if (video.currentTime - t <= MASK_STALE_FRAME_S) {
            const slot = acquireFrameSlot(entry.videoSlotPool, w, h);
            slot.ctx.drawImage(video, 0, 0, w, h);
            pushBufferedFrame(entry.videoBuf, entry.videoSlotPool, {t, slot});
            flushMatchedPair();
          }
          applyDriftControl(video.currentTime, entry.maskVideo.currentTime);
        }
        scheduleVideoRvfc();
      });
    };

    const scheduleMaskRvfc = () => {
      if (entry.stopped || !supportsRvfcPair || !useMaskPair()) return;
      entry.maskRvfcId = entry.maskVideo.requestVideoFrameCallback((_now, meta) => {
        entry.maskRvfcId = null;
        if (entry.stopped || active.get(idKey) !== entry || !useMaskPair()) return;
        const t = meta.mediaTime;
        entry.maskMediaTime = t;
        const w = video.videoWidth || entry.maskVideo.videoWidth;
        const h = video.videoHeight || entry.maskVideo.videoHeight;
        if (
          !entry.restarting &&
          !paused &&
          !entry.maskVideo.seeking &&
          w > 0 &&
          h > 0 &&
          entry.maskVideo.videoWidth > 0 &&
          entry.maskVideo.videoHeight > 0
        ) {
          if (entry.maskVideo.currentTime - t <= MASK_STALE_FRAME_S) {
            const slot = acquireFrameSlot(entry.maskSlotPool, w, h);
            slot.ctx.drawImage(entry.maskVideo, 0, 0, w, h);
            pushBufferedFrame(entry.maskBuf, entry.maskSlotPool, {t, slot});
            flushMatchedPair();
          }
          applyDriftControl(video.currentTime, entry.maskVideo.currentTime);
        }
        scheduleMaskRvfc();
      });
    };

    const pumpLayerFrame = () => {
      if (entry.stopped || active.get(idKey) !== entry) return;
      if (!paused && !entry.restarting && video.readyState >= 2 && video.videoWidth > 0 && video.videoHeight > 0) {
        const useMask = useMaskPair();
        if (useMask && supportsRvfcPair) {
          // rVFC drives frame-exact paired uploads; rAF keeps drift recovery responsive using live clocks.
          if (entry.maskVideo.readyState >= 2 && !video.seeking && !entry.maskVideo.seeking) {
            applyDriftControl(video.currentTime, entry.maskVideo.currentTime);
          }
          flushMatchedPair();
        } else if (useMask) {
          if (
            entry.maskVideo.readyState >= 2 &&
            !video.seeking &&
            !entry.maskVideo.seeking &&
            entry.maskVideo.videoWidth > 0 &&
            entry.maskVideo.videoHeight > 0
          ) {
            const vTime = video.currentTime;
            const mTime = entry.maskVideo.currentTime;
            const action = applyDriftControl(vTime, mTime);
            if (action && action.mode === "locked" && vTime !== entry.lastSubmittedTime) {
              uploadFrameSources(video, entry.maskVideo, vTime);
            }
          }
        } else {
          const curTime = video.currentTime;
          if (curTime !== entry.lastSubmittedTime) {
            uploadFrameSources(video, null, curTime);
          }
        }
      }
      entry.rafId = requestAnimationFrame(pumpLayerFrame);
    };

    if (entry.maskVideo) {
      entry.maskVideo.onerror = () => {
        entry.maskFailed = true;
        clearBufferedFrames(entry.videoBuf, entry.videoSlotPool);
        clearBufferedFrames(entry.maskBuf, entry.maskSlotPool);
        video.loop = entry.loop;
        video.playbackRate = 1;
        if (entry.syncPausedVideo) {
          entry.syncPausedVideo = false;
          if (!paused && !entry.stopped) void video.play().catch(() => {});
        }
      };
      entry.maskVideo.onended = () => {
        if (entry.stopped || !useMaskPair() || entry.restarting) return;
        if (entry.loop) {
          void restartPairedLoop();
        } else if (entry.syncPausedVideo && !video.ended) {
          entry.syncPausedVideo = false;
          video.playbackRate = 1;
          if (!paused && video.paused) void video.play().catch(() => {});
        }
      };
    }
    video.onplaying = () => {
      if (entry.stopped) return;
      if (!entry.startedSent) {
        entry.startedSent = true;
        reportStatus(epoch, playbackId, STATUS_STARTED);
      }
      if (entry.isLayer && entry.rafId === null) {
        entry.rafId = requestAnimationFrame(pumpLayerFrame);
      }
    };
    video.onended = () => {
      if (entry.stopped) return;
      if (entry.loop && useMaskPair()) {
        void restartPairedLoop();
        return;
      }
      if (!video.loop) cleanupEntry(idKey, STATUS_ENDED);
    };
    video.onerror = () => {
      if (!entry.stopped) cleanupEntry(idKey, STATUS_FAILED);
    };

    if (entry.maskVideo) {
      // Wait until both decoders have frame 0 ready so they start in lockstep at t = 0.
      const [mainReady, maskReady] = await Promise.all([
        waitVideoReady(video),
        waitVideoReady(entry.maskVideo),
      ]);
      if (entry.stopped || active.get(idKey) !== entry) return;
      if (!mainReady) {
        cleanupEntry(idKey, STATUS_FAILED);
        return;
      }
      if (!maskReady) {
        entry.maskFailed = true;
        video.loop = entry.loop;
      } else if (supportsRvfcPair) {
        scheduleVideoRvfc();
        scheduleMaskRvfc();
      }
    }

    if (entry.maskVideo && !entry.maskFailed) {
      const [mainPlay, maskPlay] = await Promise.allSettled([video.play(), entry.maskVideo.play()]);
      if (entry.stopped || active.get(idKey) !== entry) return;
      if (maskPlay.status === "rejected") {
        entry.maskFailed = true;
        video.loop = entry.loop;
      }
      if (mainPlay.status === "rejected") {
        cleanupEntry(idKey, STATUS_FAILED);
      }
      return;
    }

    try {
      await video.play();
    } catch {
      // Browser autoplay policy may reject unmuted startup videos before first user gesture.
      // Retry muted so startup logo/OP videos still play smoothly on desktop and mobile.
      if (!entry.stopped && !entry.isLayer && !video.muted) {
        video.muted = true;
        try {
          await video.play();
          return;
        } catch {}
      }
      if (!entry.stopped) cleanupEntry(idKey, STATUS_FAILED);
    }
  };

  const handleCommand = (epoch, cmd) => {
    if (closed || !cmd) return;
    if (cmd.op === "play") {
      void startPlay(epoch, cmd);
    } else if (cmd.op === "stop") {
      if (cmd.playback_id) cleanupEntry(String(cmd.playback_id), STATUS_CANCELLED);
      for (const id of cmd.playback_ids ?? []) cleanupEntry(String(id), STATUS_CANCELLED);
    } else if (cmd.op === "stop_all") {
      cleanupAll(STATUS_CANCELLED);
    }
  };

  const resetSession = () => {
    for (const entry of active.values()) entry.terminalSent = true;
    cleanupAll(null);
  };

  const setHostVolume = (val) => {
    hostVolume = Math.max(0, Math.min(1, Number(val) || 0));
    for (const entry of active.values()) {
      if (entry.video) entry.video.volume = hostVolume;
    }
  };

  const pause = () => {
    paused = true;
    for (const entry of active.values()) {
      if (entry.video) {
        try { entry.video.pause(); } catch {}
      }
      if (entry.maskVideo) {
        try { entry.maskVideo.pause(); } catch {}
      }
    }
  };

  const resume = () => {
    paused = false;
    for (const entry of active.values()) {
      if (entry.restarting) continue;
      if (entry.video && !entry.syncPausedVideo) {
        void entry.video.play().catch(() => {});
      }
      if (entry.maskVideo && !entry.maskFailed && !entry.syncPausedMask) {
        void entry.maskVideo.play().catch(() => { entry.maskFailed = true; });
      }
    }
  };

  const close = () => {
    closed = true;
    provenancePromise = null;
    resetSession();
  };

  return {handleCommand, resetSession, setHostVolume, pause, resume, close};
}
