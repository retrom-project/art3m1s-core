# Retrom Artemis Core Fork

This fork tracks `Alphaly2K/art3m1s-core` at `9c5670d45e993f4633a33132adb633cc5e1e4d3e` (`host-abi-v2`) and packages the Artemis Engine WebAssembly core for `@xxxsen/retrom-runtime` under the `artemis-host-v1` adapter ABI.

## Design

- The Emscripten WebAssembly binary wraps `art3m1s_core::api` via `platform/retrom/wasm/`; upstream deltas under `crates/` and `src/` are strictly limited to generic Artemis compatibility fixes:
  - Lua 5.1 `collectgarbage` compatibility shim in `crates/asb-interpreter/src/luau_polyfill.rs` so commercial scripts calling `collectgarbage("collect" | "step" | "stop" | "restart" | "setpause" | "setstepmul" | "isrunning")` do not fault under Luau.
  - Synchronous `e:tag({"call", ...})` / `e:tag({"return"})` script-stack, local-scope (`writelocal=1`), and per-frame `e:enqueueTag` (`reservedCommands`) isolation in `crates/asb-interpreter/src/lua_engine.rs` and `crates/asb-interpreter/src/interpreter.rs`, matching official Artemis `CScriptContext` semantics.
  - One-shot `allow_helper_return` disarming on `Call`/`Return`/consumed `Jump` in `crates/asb-interpreter/src/interpreter.rs` so callee `return` + `jump` flows (such as confirmation-dialog close animations exiting a `[stop]` wait) are not trapped back into the old parked wait.
  - `e:saveToMemory()` and `e:loadFromMemory(data)` in `crates/asb-interpreter/src/lua_engine.rs` for official Artemis in-memory save/load macros (`memsave` / `memload` / backlog jump).
  - Strict `<` threshold comparison (`hit_alpha < threshold`) for `clickablethreshold` in `src/compositor/reduce/hit_test.rs` so `clickablethreshold="255"` matches opaque (`alpha == 255`) pixels and `clickablethreshold="0"` keeps the full rect clickable.
  - Non-blocking control and diagnostic tags (`[autosave]`, `[debugprint]`, `[keyconfig]`, `[skip]`, `[automode]`, etc.) emitted inside `onSave` hooks are applied cleanly in `crates/asb-interpreter/src/interpreter.rs` and `src/host/script_io.rs` instead of aborting saves, while scenario-interrupting tags (`[jump]`, `[wait]`, etc.) are still rejected.
  - `getScriptStatus()` / `setScriptStatus()` synchronization and `lytween` completion handler routing through `eventFilter("lytween", params)` in `src/host/script_io.rs` and `src/host/script_io/scene.rs` (including custom `handler="forcedcalllua"` callbacks).
  - Top-down pointer event dispatch order in `src/script_handler.rs` so foreground layers with `penetration="1"` enter `eventFilter` and claim single-click-per-frame guards before penetrated background layers.
  - Exact post-`[save]` PC/call-stack preservation with `parked_input_waits` in `crates/asb-interpreter/src/interpreter.rs`, `src/save/mod.rs`, and `src/host/script_io.rs` so `iescript` menu/save flows (`system/menu.iet`, `system/save.iet`) resume right after `[save]` with cleared `t.*` temporaries, clear their `onLoad` curtain layers (`zzzzzzzz`), run transition/cleanup, and return cleanly to the exact saved line.
  - Numeric-string coercion for `+` and unary `-` on variables/expressions (while preserving string concatenation for explicit string literals and non-numeric strings) in `crates/asb-interpreter/src/expression.rs` so CSV/exploded coordinate values (e.g. `varcsv` + `imgsize`) add arithmetically instead of concatenating digits off-screen.
  - `Event::Reset` (`[reset]`) engine-reboot handling in `src/host/script_io/lifecycle.rs`, `scene.rs`, `audio.rs`, and `control.rs` so scripts returning to the title screen via `[reset]` stop active media, reset scene/control/local state while preserving Lua globals, `g.*`/`s.*` variables, default font, and read history, and reboot the configured `BOOT` script.
  - Restoring `s.current_message_layer` alongside `scene.restore_text(save.message_text)` in `src/host/script_io.rs` (`restore_numbered_load`) so post-`[load]` menu-exit scripts checking `s.current_message_layer == "adv"` reliably re-activate and redraw the dialogue window.
  - Synchronous Lua `e:tag(...)` layer-state preview (`lyc`/`lyc2`/`lydel`/`lyprop`/`lyrename`/`lytween`/`lytweendel`/`tweenset`/`anime`) with on-demand resumable texture dimension lookup for `var system="get_layer_info"` in `crates/asb-interpreter/src/{lua_engine.rs,interpreter.rs,io_continuation.rs,io_continuation.luau,tags/mod.rs}`, `src/host/script_io/scene.rs`, and `src/runtime/{layer_info.rs,callbacks.rs}`, so scripts creating and querying layers within the same `calllua` invocation (e.g. `btn` + `btn_on`, slider layout, slot number alignment) immediately observe the new layer state and texture dimensions.
  - Bare scenario text (`__text`) routing through `tagFilters.print` (with literal-data preservation and empty/data-less `[print]` suppression) in `crates/asb-interpreter/src/{interpreter.rs,lua_engine.rs,tags/scenario.rs}` so multi-language `[lang ...]` scripts display only the active language, plus whitespace advance preservation for outline-less glyphs (`' '`, U+3000, etc.) in `src/text/glyph.rs`.
  - Unified pre-dispatch `$` / `$$` multi-indirection parameter resolution (with expression-error-to-empty semantics and non-double-evaluation) across tag filters, built-in handlers, `[calllua]`, `[var]`, and macros in `crates/asb-interpreter/src/{expression.rs,interpreter.rs,lua_engine.rs,tags/*.rs}`, plus `[lytween]` `call`/`msec`/`repeat` support through `src/compositor/{events,anim,reduce}.rs`.
  - Native Lua engine bindings (`e:initNis`, `e:callOeAPI`, `e:getEmoteVersion`, `e:setEventHandler` `onClickWait` alias, `e:debugSkip` `line`/`label` support), initial system defaults (`s.windowsfeaturelevel`, `s.overflowed`, `s.builddate`, `s.windowstouch`, `s.llp64`, `s.lp64`, `s.enterbuttonassign`), and `var system="get_message_layer_indent_nest"` in `crates/asb-interpreter/` and `src/text/`.
  - Host v2 runtime parity in `src/host/script_io/`: wiring `HostQueryHooks` (`get_sound_info`, `get_backlog_size`, `get_backlog_tags`, `get_message_tags`, `get_message_layer_width`/`height`/`line_width`/`indent_nest`) and lifecycle event dispatch (`onClickWaitIn`/`onClickWait`, `onClickWaitOut`, `onDebugSkipOut`, and `e:debugSkip` fast-skip + `Stop:exskip`).
- All game bytes flow through Retrom's bounded async Content I/O (`readFile(path, offset, length)`), supporting loose files, PF2/PF6/PF8 base + patch archives, and raw split-volume continuations.
- Rendering implements ARFP v1 over WebGL2:
  - Phase 1: Sprites, crossfade/rule transitions, and save thumbnails/screenshots (`CAP_SPRITES | CAP_TRANSITIONS | CAP_SCREENSHOTS`).
  - Phase 2: Offscreen composite groups, E-mote meshes/materials, and stencil mask groups (`CAP_GROUPS | CAP_EMOTE`).
  - Phase 3: Runtime GLSL ES 1.00 / ES 3.00 fragment effects (`CAP_GLSL`).
- Audio uses WebAudio (`AudioContext`) with master/BGM/SE/voice/video mixing, A-B looping, fades, panning, and crossfade.
- Video playback (`platform/retrom/video.mjs`) resolves import-transcoded H.264/AAC MP4 sidecars from `_retrom/artemis-media/provenance.json` first (covering legacy WMV/ASF/MPEG/OGV loose and `.pfs`-embedded videos), supports fullscreen and concurrent layer tracks with mobile `playsinline` / autoplay fallback, and safely skips unplayable streams when no sidecar is present.
- Saves use Retrom's `FileSaveSnapshot` (`artemis-save-files`) contract for `GAME_SAVE` checkpoints.

## Building a Reproducible Candidate

```bash
.github/rpg-runtime/build-candidate.sh /tmp/artemis-candidate
```
