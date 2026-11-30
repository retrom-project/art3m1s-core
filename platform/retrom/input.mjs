// Retrom Artemis DOM Input Adapter (MPL-2.0).
// Translates pointer, mouse wheel, touch, keyboard, and focus events into
// Artemis key codes (Windows VK space + wheel 136/137) and stage coordinates.

const KEY_CODE_MAP = {
  Backspace: 8,
  Tab: 9,
  Enter: 13,
  NumpadEnter: 13,
  ShiftLeft: 16,
  ShiftRight: 16,
  ControlLeft: 17,
  ControlRight: 17,
  AltLeft: 18,
  AltRight: 18,
  Pause: 19,
  CapsLock: 20,
  Escape: 27,
  Space: 32,
  PageUp: 33,
  PageDown: 34,
  End: 35,
  Home: 36,
  ArrowLeft: 37,
  ArrowUp: 38,
  ArrowRight: 39,
  ArrowDown: 40,
  Insert: 45,
  Delete: 46,
  Numpad0: 96,
  Numpad1: 97,
  Numpad2: 98,
  Numpad3: 99,
  Numpad4: 100,
  Numpad5: 101,
  Numpad6: 102,
  Numpad7: 103,
  Numpad8: 104,
  Numpad9: 105,
  F1: 112,
  F2: 113,
  F3: 114,
  F4: 115,
  F5: 116,
  F6: 117,
  F7: 118,
  F8: 119,
  F9: 120,
  F10: 121,
  F11: 122,
  F12: 123,
};

export function domCodeToArtemisKey(event) {
  const code = event.code;
  if (Object.hasOwn(KEY_CODE_MAP, code)) return KEY_CODE_MAP[code];
  if (code?.startsWith("Key") && code.length === 4) {
    return code.charCodeAt(3);
  }
  if (code?.startsWith("Digit") && code.length === 6) {
    return code.charCodeAt(5);
  }
  const key = event.key;
  if (key === "Enter") return 13;
  if (key === "Escape") return 27;
  if (key === " ") return 32;
  if (key === "ArrowLeft") return 37;
  if (key === "ArrowUp") return 38;
  if (key === "ArrowRight") return 39;
  if (key === "ArrowDown") return 40;
  if (key === "Control") return 17;
  if (key === "Shift") return 16;
  if (key && key.length === 1) {
    const ch = key.toUpperCase().charCodeAt(0);
    if ((ch >= 48 && ch <= 57) || (ch >= 65 && ch <= 90)) return ch;
  }
  return 0;
}

function mouseButtonToArtemisKey(button) {
  if (button === 0) return 1;
  if (button === 2) return 2;
  if (button === 1) return 4;
  return 0;
}

export function attachInput(canvas, getStageSize, sink, onUserGesture) {
  const win = canvas.ownerDocument.defaultView;
  const pressedKeys = new Set();
  const wheelPulseTimers = new Set();

  const toStage = (clientX, clientY) => {
    const rect = canvas.getBoundingClientRect();
    const {width, height} = getStageSize();
    if (rect.width <= 0 || rect.height <= 0 || width <= 0 || height <= 0) {
      return {x: 0, y: 0};
    }
    const x = Math.round(((clientX - rect.left) / rect.width) * width);
    const y = Math.round(((clientY - rect.top) / rect.height) * height);
    return {x, y};
  };

  const sendKeyDown = (vk) => {
    if (vk < 1 || vk > 255) return;
    pressedKeys.add(vk);
    sink.key(vk, true);
  };

  const sendKeyUp = (vk) => {
    if (vk < 1 || vk > 255) return;
    pressedKeys.delete(vk);
    sink.key(vk, false);
  };

  const onPointerMove = (e) => {
    const {x, y} = toStage(e.clientX, e.clientY);
    sink.pointer(x, y);
    if (e.pointerType === "touch") {
      sink.touch(e.pointerId >>> 0, 1, x, y);
    }
  };

  const onPointerDown = (e) => {
    onUserGesture?.();
    if (canvas.ownerDocument.activeElement !== canvas) {
      try { canvas.focus({preventScroll: true}); } catch {}
    }
    const {x, y} = toStage(e.clientX, e.clientY);
    sink.pointer(x, y);
    if (e.pointerType === "touch") {
      sink.touch(e.pointerId >>> 0, 0, x, y);
      sendKeyDown(1);
    } else {
      const vk = mouseButtonToArtemisKey(e.button);
      if (vk) sendKeyDown(vk);
    }
  };

  const onPointerUp = (e) => {
    const {x, y} = toStage(e.clientX, e.clientY);
    sink.pointer(x, y);
    if (e.pointerType === "touch") {
      sink.touch(e.pointerId >>> 0, 2, x, y);
      sendKeyUp(1);
    } else {
      const vk = mouseButtonToArtemisKey(e.button);
      if (vk) sendKeyUp(vk);
    }
  };

  const onContextMenu = (e) => {
    e.preventDefault();
  };

  const onWheel = (e) => {
    onUserGesture?.();
    if (e.deltaY === 0) return;
    e.preventDefault();
    const vk = e.deltaY < 0 ? 136 : 137;
    sink.key(vk, true);
    const timer = setTimeout(() => {
      wheelPulseTimers.delete(timer);
      sink.key(vk, false);
    }, 32);
    wheelPulseTimers.add(timer);
  };

  const onKeyDown = (e) => {
    if (e.target && (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA")) return;
    onUserGesture?.();
    const vk = domCodeToArtemisKey(e);
    if (!vk) return;
    if ([32, 37, 38, 39, 40, 33, 34].includes(vk)) e.preventDefault();
    if (!e.repeat) sendKeyDown(vk);
  };

  const onKeyUp = (e) => {
    const vk = domCodeToArtemisKey(e);
    if (vk) sendKeyUp(vk);
  };

  const releaseAll = () => {
    for (const timer of wheelPulseTimers) clearTimeout(timer);
    wheelPulseTimers.clear();
    for (const vk of [...pressedKeys]) sendKeyUp(vk);
    sink.focusLost();
  };

  canvas.addEventListener("pointermove", onPointerMove);
  canvas.addEventListener("pointerdown", onPointerDown);
  win?.addEventListener("pointerup", onPointerUp);
  canvas.addEventListener("contextmenu", onContextMenu);
  canvas.addEventListener("wheel", onWheel, {passive: false});
  win?.addEventListener("keydown", onKeyDown);
  win?.addEventListener("keyup", onKeyUp);
  win?.addEventListener("blur", releaseAll);

  const dispose = () => {
    releaseAll();
    canvas.removeEventListener("pointermove", onPointerMove);
    canvas.removeEventListener("pointerdown", onPointerDown);
    win?.removeEventListener("pointerup", onPointerUp);
    canvas.removeEventListener("contextmenu", onContextMenu);
    canvas.removeEventListener("wheel", onWheel);
    win?.removeEventListener("keydown", onKeyDown);
    win?.removeEventListener("keyup", onKeyUp);
    win?.removeEventListener("blur", releaseAll);
  };
  dispose.release = releaseAll;
  return dispose;
}
