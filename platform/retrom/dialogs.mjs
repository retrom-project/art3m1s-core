// Retrom Artemis UI Dialog Overlay (MPL-2.0).
// Renders lightweight accessible confirmation / text-input dialogs inside the canvas parent.

export function showArtemisDialog(canvas, meta) {
  const doc = canvas?.ownerDocument;
  const host = canvas?.parentElement;
  if (!doc || !host) {
    return Promise.resolve({status: "ok", accepted: true});
  }

  return new Promise((resolve) => {
    const backdrop = doc.createElement("div");
    backdrop.style.cssText =
      "position:absolute;inset:0;z-index:10;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.62);font:14px/1.5 system-ui,sans-serif;color:#f4f4f5;";
    const box = doc.createElement("div");
    box.style.cssText =
      "min-width:280px;max-width:440px;padding:18px 20px;border-radius:10px;background:#18181b;border:1px solid rgba(255,255,255,0.16);box-shadow:0 16px 40px rgba(0,0,0,0.45);";

    if (meta.title) {
      const title = doc.createElement("div");
      title.textContent = String(meta.title);
      title.style.cssText = "font-weight:600;margin-bottom:8px;font-size:15px;";
      box.appendChild(title);
    }

    const hasInput = meta.initial_text !== null && meta.initial_text !== undefined;
    const messageText = String(meta.message ?? "");
    const showMessage = messageText.length > 0 && (!hasInput || messageText !== String(meta.initial_text));
    if (showMessage) {
      const msg = doc.createElement("div");
      msg.textContent = messageText;
      msg.style.cssText = "white-space:pre-wrap;margin-bottom:14px;color:#d4d4d8;";
      box.appendChild(msg);
    }

    let input = null;
    if (hasInput) {
      input = doc.createElement("input");
      input.type = "text";
      input.value = String(meta.initial_text);
      if (meta.max_characters) {
        const max = Number.parseInt(String(meta.max_characters), 10);
        if (Number.isSafeInteger(max) && max > 0) input.maxLength = max;
      }
      input.style.cssText =
        "width:100%;box-sizing:border-box;padding:8px 10px;margin-bottom:14px;border-radius:6px;border:1px solid rgba(255,255,255,0.2);background:#09090b;color:#fff;";
      box.appendChild(input);
    }

    const actions = doc.createElement("div");
    actions.style.cssText = "display:flex;justify-content:flex-end;gap:8px;";

    const finish = (accepted) => {
      backdrop.remove();
      const reply = {status: "ok", accepted};
      if (input && accepted) reply.text = input.value;
      resolve(reply);
    };

    if (input) {
      input.addEventListener("keydown", (event) => {
        if (event.key === "Enter") {
          event.preventDefault();
          finish(true);
        }
      });
    }

    if (meta.allow_cancel) {
      const cancelBtn = doc.createElement("button");
      cancelBtn.type = "button";
      cancelBtn.textContent = "Cancel";
      cancelBtn.style.cssText =
        "padding:6px 14px;border-radius:6px;border:1px solid rgba(255,255,255,0.2);background:transparent;color:#e4e4e7;cursor:pointer;";
      cancelBtn.onclick = () => finish(false);
      actions.appendChild(cancelBtn);
    }

    const okBtn = doc.createElement("button");
    okBtn.type = "button";
    okBtn.textContent = "OK";
    okBtn.style.cssText =
      "padding:6px 14px;border-radius:6px;border:0;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer;";
    okBtn.onclick = () => finish(true);
    actions.appendChild(okBtn);

    box.appendChild(actions);
    backdrop.appendChild(box);
    host.appendChild(backdrop);
    (input ?? okBtn).focus();
  });
}
