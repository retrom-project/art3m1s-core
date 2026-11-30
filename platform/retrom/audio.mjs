// Retrom Artemis WebAudio Mixer (MPL-2.0).
// Handles Media domain kind=1 audio commands (play, stop, gain, pan, volume,
// stop_all, restore) with A-B looping, fades, stereo panning, pause/resume,
// and playback status callbacks.

const STATUS_STARTED = 0;
const STATUS_ENDED = 1;
const STATUS_FAILED = 2;
const STATUS_CANCELLED = 3;

function clamp(value, min, max) {
  return Math.max(min, Math.min(max, value));
}

function gainFromPermille(val) {
  if (val === null || val === undefined) return 1;
  if (val <= 0) return 0;
  return clamp(val / 1000, 0, 2);
}

function panFromPermille(val) {
  if (val === null || val === undefined) return 0;
  return clamp(val / 1000, -1, 1);
}

export function createAudioHost(vfs, reportStatus) {
  let ctx = null;
  let hostGain = null;
  let scriptMasterGain = null;
  const channelGains = new Map(); // bgm|se|voice|video -> GainNode
  const channelLevels = {master: 1, bgm: 1, se: 1, voice: 1, video: 1};
  let hostVolume = 1;
  let avoidMuted = false;
  let paused = false;
  let closed = false;
  let sessionToken = 0;

  const active = new Map(); // playbackIdStr -> Track
  const decodedCache = new Map(); // normalizedKey -> AudioBuffer (bounded LRU)
  const MAX_DECODED_CACHE = 48;

  const ensureContext = () => {
    if (closed) return null;
    if (ctx) return ctx;
    const AudioCtx = globalThis.AudioContext ?? globalThis.webkitAudioContext;
    if (!AudioCtx) return null;
    ctx = new AudioCtx();
    hostGain = ctx.createGain();
    hostGain.gain.value = avoidMuted ? 0 : hostVolume;
    hostGain.connect(ctx.destination);

    scriptMasterGain = ctx.createGain();
    scriptMasterGain.gain.value = channelLevels.master;
    scriptMasterGain.connect(hostGain);

    for (const ch of ["bgm", "se", "voice", "video"]) {
      const node = ctx.createGain();
      node.gain.value = channelLevels[ch];
      node.connect(scriptMasterGain);
      channelGains.set(ch, node);
    }
    return ctx;
  };

  const unlock = () => {
    const c = ensureContext();
    if (c && c.state === "suspended" && !paused) {
      void c.resume().catch(() => {});
    }
  };

const AUDIO_EXTENSIONS = [".ogg", ".opus", ".wav", ".mp3", ".m4a", ".flac"];

  const resolveAssetKey = (rawKey) => {
    const key = String(rawKey ?? "");
    if (!key) return null;
    if (vfs.stat(key).found) return key;
    const slash = key.lastIndexOf("/");
    const dot = key.lastIndexOf(".");
    if (dot <= slash) {
      for (const ext of AUDIO_EXTENSIONS) {
        const candidate = `${key}${ext}`;
        if (vfs.stat(candidate).found) return candidate;
      }
    }
    return null;
  };

  const decodeAsset = async (key) => {
    const resolved = resolveAssetKey(key);
    if (!resolved) return null;
    const norm = resolved.toLowerCase();
    const cached = decodedCache.get(norm);
    if (cached) {
      decodedCache.delete(norm);
      decodedCache.set(norm, cached);
      return cached;
    }
    const bytes = await vfs.readAll(resolved, 64 * 1024 * 1024);
    if (!bytes || !bytes.byteLength) return null;
    const c = ensureContext();
    if (!c) return null;
    const copy = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    const buffer = await c.decodeAudioData(copy);
    decodedCache.set(norm, buffer);
    if (decodedCache.size > MAX_DECODED_CACHE) {
      decodedCache.delete(decodedCache.keys().next().value);
    }
    return buffer;
  };

  const clearFallbackTimer = (track) => {
    if (track.fallbackTimer !== null) {
      clearTimeout(track.fallbackTimer);
      track.fallbackTimer = null;
    }
  };

  const armFallbackTimer = (idStr, track) => {
    clearFallbackTimer(track);
    if (paused || closed || track.stopped || !track.finite) return;
    track.fallbackStartedAt = Date.now();
    track.fallbackTimer = setTimeout(() => {
      track.fallbackTimer = null;
      if (!paused && !closed && !track.stopped) {
        finishTrack(idStr, STATUS_ENDED);
      }
    }, Math.max(50, track.remainingMs));
  };

  const finishTrack = (idStr, status) => {
    const track = active.get(idStr);
    if (!track) return;
    active.delete(idStr);
    track.stopped = true;
    clearFallbackTimer(track);
    if (track.stopTimer !== null) {
      clearTimeout(track.stopTimer);
      track.stopTimer = null;
    }
    for (const src of track.sources) {
      try { src.onended = null; src.stop(); } catch {}
      try { src.disconnect(); } catch {}
    }
    track.sources.length = 0;
    try { track.gainNode?.disconnect(); } catch {}
    try { track.panNode?.disconnect(); } catch {}
    if (!track.terminalSent) {
      track.terminalSent = true;
      reportStatus(track.epoch, track.playbackId, status);
    }
  };

  const stopTrack = (idStr, fadeMs, status = STATUS_CANCELLED) => {
    const track = active.get(idStr);
    if (!track) return;
    const ms = Math.max(0, Number(fadeMs) || 0);
    if (ms <= 0 || !ctx || !track.gainNode) {
      finishTrack(idStr, status);
      return;
    }
    if (track.stopTimer !== null) {
      clearTimeout(track.stopTimer);
      track.stopTimer = null;
    }
    const now = ctx.currentTime;
    const g = track.gainNode.gain;
    g.cancelScheduledValues(now);
    g.setValueAtTime(g.value, now);
    g.linearRampToValueAtTime(0, now + ms / 1000);
    track.stopTimer = setTimeout(() => finishTrack(idStr, status), ms + 25);
  };

  const startPlay = async (epoch, cmd, token) => {
    const idStr = String(cmd.playback_id);
    const playbackId = BigInt(idStr);
    const fadeMs = Number(cmd.fade_ms) || 0;
    if (cmd.replaces) {
      stopTrack(String(cmd.replaces), cmd.crossfade ? fadeMs : 0, STATUS_CANCELLED);
    }

    const track = {
      epoch,
      playbackId,
      channel: cmd.channel || "se",
      sources: [],
      gainNode: null,
      panNode: null,
      stopTimer: null,
      fallbackTimer: null,
      fallbackStartedAt: 0,
      remainingMs: 0,
      finite: false,
      stopped: false,
      terminalSent: false,
    };
    active.set(idStr, track);

    const c = ensureContext();
    if (!c) {
      finishTrack(idStr, STATUS_FAILED);
      return;
    }

    try {
      const mainBuf = await decodeAsset(cmd.key);
      if (closed || token !== sessionToken || track.stopped) return;
      if (!mainBuf) {
        finishTrack(idStr, STATUS_FAILED);
        return;
      }
      let loopBuf = null;
      if (cmd.loop && cmd.loop_key) {
        try { loopBuf = await decodeAsset(cmd.loop_key); } catch {}
      }
      if (closed || token !== sessionToken || track.stopped) return;

      const targetGain = gainFromPermille(cmd.gain);
      const gainNode = c.createGain();
      const now = c.currentTime;
      if (fadeMs > 0) {
        gainNode.gain.setValueAtTime(0.0001, now);
        gainNode.gain.linearRampToValueAtTime(targetGain, now + fadeMs / 1000);
      } else {
        gainNode.gain.setValueAtTime(targetGain, now);
      }

      const chOut = channelGains.get(track.channel) ?? scriptMasterGain;
      let panNode = null;
      if (typeof c.createStereoPanner === "function") {
        panNode = c.createStereoPanner();
        panNode.pan.setValueAtTime(panFromPermille(cmd.pan), now);
        gainNode.connect(panNode);
        panNode.connect(chOut);
      } else {
        gainNode.connect(chOut);
      }
      track.gainNode = gainNode;
      track.panNode = panNode;

      const src = c.createBufferSource();
      src.buffer = mainBuf;
      src.loop = Boolean(cmd.loop && !loopBuf);
      src.connect(gainNode);
      track.sources.push(src);

      if (cmd.loop && loopBuf) {
        const loopSrc = c.createBufferSource();
        loopSrc.buffer = loopBuf;
        loopSrc.loop = true;
        loopSrc.connect(gainNode);
        track.sources.push(loopSrc);
        src.start(now);
        loopSrc.start(now + mainBuf.duration);
      } else {
        src.onended = () => {
          if (!track.stopped && !src.loop) {
            finishTrack(idStr, STATUS_ENDED);
          }
        };
        src.start(now);
        if (!src.loop) {
          track.finite = true;
          track.remainingMs = Math.max(50, Math.ceil((Number(mainBuf.duration) || 0) * 1000) + 250);
          armFallbackTimer(idStr, track);
        }
      }
      reportStatus(epoch, playbackId, STATUS_STARTED);
    } catch {
      if (!track.stopped && token === sessionToken) {
        finishTrack(idStr, STATUS_FAILED);
      }
    }
  };

  const handleCommand = (epoch, cmd) => {
    if (closed || !cmd) return;
    const token = sessionToken;
    switch (cmd.op) {
      case "play":
        void startPlay(epoch, cmd, token);
        break;
      case "stop":
        for (const id of cmd.playback_ids ?? []) {
          stopTrack(String(id), cmd.time_ms, STATUS_CANCELLED);
        }
        break;
      case "gain":
        if (ctx) {
          const now = ctx.currentTime;
          const ms = Math.max(0, Number(cmd.time_ms) || 0);
          const target = gainFromPermille(cmd.value);
          for (const id of cmd.playback_ids ?? []) {
            const track = active.get(String(id));
            if (!track?.gainNode) continue;
            const g = track.gainNode.gain;
            g.cancelScheduledValues(now);
            g.setValueAtTime(g.value, now);
            if (ms > 0) g.linearRampToValueAtTime(target, now + ms / 1000);
            else g.setValueAtTime(target, now);
          }
        }
        break;
      case "pan":
        if (ctx) {
          const now = ctx.currentTime;
          const ms = Math.max(0, Number(cmd.time_ms) || 0);
          const target = panFromPermille(cmd.value);
          for (const id of cmd.playback_ids ?? []) {
            const track = active.get(String(id));
            if (!track?.panNode) continue;
            const p = track.panNode.pan;
            p.cancelScheduledValues(now);
            p.setValueAtTime(p.value, now);
            if (ms > 0) p.linearRampToValueAtTime(target, now + ms / 1000);
            else p.setValueAtTime(target, now);
          }
        }
        break;
      case "volume": {
        const ch = cmd.channel;
        const level = clamp((Number(cmd.level) || 0) / 1000, 0, 2);
        if (Object.hasOwn(channelLevels, ch)) {
          channelLevels[ch] = level;
          if (ch === "master" && scriptMasterGain && ctx) {
            scriptMasterGain.gain.setValueAtTime(level, ctx.currentTime);
          } else if (channelGains.has(ch) && ctx) {
            channelGains.get(ch).gain.setValueAtTime(level, ctx.currentTime);
          }
        }
        break;
      }
      case "stop_all":
        for (const idStr of [...active.keys()]) {
          stopTrack(idStr, cmd.fade_ms, STATUS_CANCELLED);
        }
        break;
      case "restore":
        for (const idStr of [...active.keys()]) {
          finishTrack(idStr, STATUS_CANCELLED);
        }
        for (const item of cmd.plays ?? []) {
          void startPlay(epoch, item, token);
        }
        break;
    }
  };

  const resetSession = () => {
    sessionToken++;
    for (const idStr of [...active.keys()]) {
      const track = active.get(idStr);
      if (track) track.terminalSent = true; // Old epoch; do not send stale statuses
      finishTrack(idStr, STATUS_CANCELLED);
    }
    avoidMuted = false;
    for (const key of Object.keys(channelLevels)) channelLevels[key] = 1;
    if (ctx && hostGain && scriptMasterGain) {
      hostGain.gain.setValueAtTime(hostVolume, ctx.currentTime);
      scriptMasterGain.gain.setValueAtTime(1, ctx.currentTime);
      for (const node of channelGains.values()) node.gain.setValueAtTime(1, ctx.currentTime);
    }
  };

  const setHostVolume = (value) => {
    hostVolume = clamp(Number(value) || 0, 0, 1);
    if (ctx && hostGain) {
      hostGain.gain.setValueAtTime(avoidMuted ? 0 : hostVolume, ctx.currentTime);
    }
  };

  const setAvoidMute = (muted) => {
    avoidMuted = Boolean(muted);
    if (ctx && hostGain) {
      hostGain.gain.setValueAtTime(avoidMuted ? 0 : hostVolume, ctx.currentTime);
    }
  };

  const pause = async () => {
    paused = true;
    const now = Date.now();
    for (const track of active.values()) {
      if (track.fallbackTimer !== null) {
        clearFallbackTimer(track);
        const elapsed = Math.max(0, now - track.fallbackStartedAt);
        track.remainingMs = Math.max(50, track.remainingMs - elapsed);
      }
    }
    if (ctx && ctx.state === "running") {
      await ctx.suspend().catch(() => {});
    }
  };

  const resume = async () => {
    paused = false;
    if (ctx && ctx.state === "suspended") {
      await ctx.resume().catch(() => {});
    }
    for (const [idStr, track] of active.entries()) {
      if (track.finite && !track.stopped) {
        armFallbackTimer(idStr, track);
      }
    }
  };

  const close = async () => {
    closed = true;
    resetSession();
    decodedCache.clear();
    if (ctx) {
      const c = ctx;
      ctx = null;
      await c.close().catch(() => {});
    }
  };

  return {
    unlock,
    handleCommand,
    resetSession,
    setHostVolume,
    setAvoidMute,
    pause,
    resume,
    close,
  };
}
