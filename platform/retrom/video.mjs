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

    const blob = new Blob([bytes], {type: source.mime});
    const objectUrl = URL.createObjectURL(blob);
    const video = doc.createElement("video");
    video.src = objectUrl;
    video.loop = Boolean(cmd.loop);
    video.playsInline = true;
    video.setAttribute("playsinline", "");
    video.setAttribute("webkit-playsinline", "");
    video.preload = "auto";
    video.muted = isLayer;
    video.volume = hostVolume;

    let maskObjectUrl = null;
    let maskVideo = null;
    if (maskBytes && maskSource) {
      maskObjectUrl = URL.createObjectURL(new Blob([maskBytes], {type: maskSource.mime}));
      maskVideo = doc.createElement("video");
      maskVideo.src = maskObjectUrl;
      maskVideo.loop = Boolean(cmd.loop);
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
      skip: Number(cmd.skip) || 0,
      video,
      objectUrl,
      maskVideo,
      maskObjectUrl,
      maskFailed: false,
      win: doc.defaultView,
      keyListener: null,
      rafId: null,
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

    const pumpLayerFrame = () => {
      if (entry.stopped || active.get(idKey) !== entry) return;
      if (!paused && video.readyState >= 2 && video.videoWidth > 0 && video.videoHeight > 0) {
        const useMask = Boolean(entry.maskVideo && !entry.maskFailed);
        if (useMask && entry.maskVideo.readyState < 2) {
          entry.rafId = requestAnimationFrame(pumpLayerFrame);
          return;
        }
        const curTime = video.currentTime;
        if (curTime !== entry.lastSubmittedTime) {
          if (useMask && Math.abs(entry.maskVideo.currentTime - curTime) > 0.1) {
            try { entry.maskVideo.currentTime = curTime; } catch {}
          }
          const w = video.videoWidth;
          const h = video.videoHeight;
          if (!entry.scratchCanvas) {
            entry.scratchCanvas = doc.createElement("canvas");
            entry.scratchCtx = entry.scratchCanvas.getContext("2d", {willReadFrequently: true});
          }
          if (entry.scratchCanvas.width !== w || entry.scratchCanvas.height !== h) {
            entry.scratchCanvas.width = w;
            entry.scratchCanvas.height = h;
          }
          entry.scratchCtx.drawImage(video, 0, 0, w, h);
          const img = entry.scratchCtx.getImageData(0, 0, w, h);
          if (useMask && entry.maskVideo.videoWidth > 0 && entry.maskVideo.videoHeight > 0) {
            if (!entry.maskCanvas) {
              entry.maskCanvas = doc.createElement("canvas");
              entry.maskCtx = entry.maskCanvas.getContext("2d", {willReadFrequently: true});
            }
            if (entry.maskCanvas.width !== w || entry.maskCanvas.height !== h) {
              entry.maskCanvas.width = w;
              entry.maskCanvas.height = h;
            }
            entry.maskCtx.drawImage(entry.maskVideo, 0, 0, w, h);
            const maskImg = entry.maskCtx.getImageData(0, 0, w, h);
            applyVideoAlphaMask(img.data, maskImg.data);
          }
          entry.lastSubmittedTime = curTime;
          entry.frameId++;
          submitVideoFrame(epoch, playbackId, entry.frameId, w, h, new Uint8Array(img.data.buffer));
        }
      }
      entry.rafId = requestAnimationFrame(pumpLayerFrame);
    };

    if (entry.maskVideo) {
      entry.maskVideo.onerror = () => { entry.maskFailed = true; };
    }
    video.onplaying = () => {
      if (entry.stopped) return;
      reportStatus(epoch, playbackId, STATUS_STARTED);
      if (entry.isLayer && entry.rafId === null) {
        entry.rafId = requestAnimationFrame(pumpLayerFrame);
      }
    };
    video.onended = () => {
      if (!entry.stopped && !video.loop) cleanupEntry(idKey, STATUS_ENDED);
    };
    video.onerror = () => {
      if (!entry.stopped) cleanupEntry(idKey, STATUS_FAILED);
    };

    if (entry.maskVideo) {
      void entry.maskVideo.play().catch(() => { entry.maskFailed = true; });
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
      if (entry.video) {
        void entry.video.play().catch(() => {});
      }
      if (entry.maskVideo && !entry.maskFailed) {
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
