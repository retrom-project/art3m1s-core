// Retrom WASM host bridge for art3m1s-core v2 (MPL-2.0).
// Exposes the queued Host ABI v2 runtime over flat C exports for Emscripten ES6.

use art3m1s_core::api::{
    HostFrame, HostInput, InputBatch, MessageBody, PlaybackStatus, ProjectInfo, Runtime,
    RuntimeEvent, RuntimeOptions, RuntimePhase, RuntimeState, TouchPhase, VideoFrame,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::slice;

struct SessionSlot {
    runtime: Runtime,
    last_event: Option<RuntimeEvent>,
    pending_events: HashMap<u64, RuntimeEvent>,
    last_packet: Vec<u8>,
    last_frame_id: u64,
    scratch_texture: Vec<u8>,
    last_error: String,
    last_stage_size: [u32; 2],
    last_latest_render_frame_id: u64,
}

thread_local! {
    static NEXT_ID: RefCell<u32> = const { RefCell::new(1) };
    static SESSIONS: RefCell<HashMap<u32, SessionSlot>> = RefCell::new(HashMap::new());
}

fn with_session<R>(id: u32, default: R, f: impl FnOnce(&mut SessionSlot) -> R) -> R {
    SESSIONS.with(|map| {
        let mut map = map.borrow_mut();
        match map.get_mut(&id) {
            Some(slot) => f(slot),
            None => default,
        }
    })
}

fn read_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr, len) }
    }
}

fn event_request_id(ev: &RuntimeEvent) -> u64 {
    ev.reply(MessageBody::default())
        .map_or(0, |reply| reply.identity.request_id)
}

fn pack_step_flags(state: RuntimeState, backpressured: bool) -> i32 {
    let phase_bits = match state.phase {
        RuntimePhase::Created => 0,
        RuntimePhase::Loading => 1,
        RuntimePhase::Running => 2,
        RuntimePhase::Closing => 3,
        RuntimePhase::Closed => 4,
        RuntimePhase::Faulted => 5,
    };
    (state.waiting_for_io as i32)
        | ((backpressured as i32) << 1)
        | ((state.waiting_for_ui as i32) << 2)
        | ((state.waiting_for_render as i32) << 3)
        | ((state.waiting_for_scenario as i32) << 4)
        | ((state.exit_requested as i32) << 5)
        | ((state.scenario_finished as i32) << 6)
        | (phase_bits << 8)
}

fn update_cached_state(slot: &mut SessionSlot, state: RuntimeState) {
    if let Some(size) = state.stage_size {
        slot.last_stage_size = size;
    }
    if let Some(frame_id) = state.latest_render_frame_id {
        slot.last_latest_render_frame_id = frame_id;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len.max(1));
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        unsafe {
            let _ = Vec::from_raw_parts(ptr, 0, len.max(1));
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_create(host_caps: u32, renderer_caps: u32, seed: u32) -> u32 {
    let runtime = match Runtime::new(RuntimeOptions {
        random_seed: seed as u64,
        host_capabilities: host_caps as u64,
        renderer_capabilities: renderer_caps as u64,
    }) {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    let id = NEXT_ID.with(|next| {
        let mut n = next.borrow_mut();
        let cur = *n;
        *n = cur.wrapping_add(1).max(1);
        cur
    });
    SESSIONS.with(|map| {
        map.borrow_mut().insert(
            id,
            SessionSlot {
                runtime,
                last_event: None,
                pending_events: HashMap::new(),
                last_packet: Vec::new(),
                last_frame_id: 0,
                scratch_texture: Vec::new(),
                last_error: String::new(),
                last_stage_size: [0, 0],
                last_latest_render_frame_id: 0,
            },
        );
    });
    id
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_destroy(id: u32) {
    SESSIONS.with(|map| {
        map.borrow_mut().remove(&id);
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_last_error_ptr(id: u32) -> *const u8 {
    with_session(id, std::ptr::null(), |s| s.last_error.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_last_error_len(id: u32) -> usize {
    with_session(id, 0, |s| s.last_error.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_stage_width(id: u32) -> u32 {
    with_session(id, 0, |s| s.last_stage_size[0])
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_stage_height(id: u32) -> u32 {
    with_session(id, 0, |s| s.last_stage_size[1])
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_latest_render_frame_id(id: u32) -> f64 {
    with_session(id, 0.0, |s| s.last_latest_render_frame_id as f64)
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_open_project(
    id: u32,
    ini_ptr: *const u8,
    ini_len: usize,
    plat_ptr: *const u8,
    plat_len: usize,
    os_ptr: *const u8,
    os_len: usize,
) -> f64 {
    with_session(id, -1.0, |s| {
        s.pending_events.clear();
        s.last_event = None;
        s.last_packet.clear();
        s.last_frame_id = 0;
        s.scratch_texture.clear();
        let ini = read_bytes(ini_ptr, ini_len);
        let plat = match std::str::from_utf8(read_bytes(plat_ptr, plat_len)) {
            Ok(p) => p,
            Err(e) => {
                s.last_error = e.to_string();
                return -1.0;
            }
        };
        let reported_os = if os_len == 0 || os_ptr.is_null() {
            None
        } else {
            match std::str::from_utf8(read_bytes(os_ptr, os_len)) {
                Ok(os) if !os.is_empty() => Some(os),
                Ok(_) => None,
                Err(e) => {
                    s.last_error = e.to_string();
                    return -1.0;
                }
            }
        };
        match s.runtime.open_project(ProjectInfo {
            ini,
            platform: plat,
            reported_os,
        }) {
            Ok(epoch) => {
                s.last_error.clear();
                epoch as f64
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1.0
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_set_default_font(
    id: u32,
    epoch: f64,
    font_ptr: *const u8,
    font_len: usize,
) -> i32 {
    with_session(id, -1, |s| {
        let bytes = read_bytes(font_ptr, font_len);
        match s.runtime.set_default_font(epoch as u64, bytes) {
            Ok(()) => {
                s.last_error.clear();
                0
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_set_text_hook(
    id: u32,
    epoch: f64,
    ptr: *const u8,
    len: usize,
) -> i32 {
    with_session(id, -1, |s| {
        let bytes = read_bytes(ptr, len);
        match s.runtime.set_text_hook(epoch as u64, bytes) {
            Ok(()) => {
                s.last_error.clear();
                0
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_step(
    id: u32,
    frame_id: f64,
    monotonic_ns: f64,
    utc_unix_ms: f64,
    utc_offset_minutes: i32,
) -> i32 {
    with_session(id, -1, |s| {
        let frame = HostFrame {
            id: frame_id as u64,
            monotonic_ns: monotonic_ns as u64,
            utc_unix_ms: utc_unix_ms as i64,
            utc_offset_minutes,
        };
        match s.runtime.step(frame) {
            Ok(res) => {
                s.last_error.clear();
                update_cached_state(s, res.state);
                pack_step_flags(res.state, res.backpressured)
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_step_background_autosave(id: u32) -> i32 {
    with_session(id, -1, |s| match s.runtime.step_background_autosave() {
        Ok(res) => {
            s.last_error.clear();
            update_cached_state(s, res.state);
            pack_step_flags(res.state, res.backpressured)
        }
        Err(e) => {
            s.last_error = e.to_string();
            -1
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_poll_event(id: u32) -> i32 {
    with_session(id, -1, |s| {
        if let Some(prev) = s.last_event.take() {
            let req_id = event_request_id(&prev);
            if req_id != 0 {
                s.pending_events.insert(req_id, prev);
            }
        }
        match s.runtime.poll_event() {
            Ok(Some(ev)) => {
                s.last_event = Some(ev);
                s.last_error.clear();
                1
            }
            Ok(None) => {
                s.last_error.clear();
                0
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_domain(id: u32) -> u32 {
    with_session(id, 0, |s| {
        s.last_event.as_ref().map_or(0, |e| e.kind.domain as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_kind(id: u32) -> u32 {
    with_session(id, 0, |s| s.last_event.as_ref().map_or(0, |e| e.kind.kind))
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_epoch(id: u32) -> f64 {
    with_session(id, 0.0, |s| {
        s.last_event.as_ref().map_or(0.0, |e| e.epoch as f64)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_request_id(id: u32) -> f64 {
    with_session(id, 0.0, |s| {
        s.last_event
            .as_ref()
            .map_or(0.0, |e| event_request_id(e) as f64)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_requires_reply(id: u32) -> u32 {
    with_session(id, 0, |s| {
        s.last_event
            .as_ref()
            .map_or(0, |e| u32::from(e.requires_reply()))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_meta_ptr(id: u32) -> *const u8 {
    with_session(id, std::ptr::null(), |s| {
        s.last_event
            .as_ref()
            .map_or(std::ptr::null(), |e| e.body.metadata().as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_meta_len(id: u32) -> usize {
    with_session(id, 0, |s| {
        s.last_event
            .as_ref()
            .map_or(0, |e| e.body.metadata().len())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_blob_ptr(id: u32) -> *const u8 {
    with_session(id, std::ptr::null(), |s| {
        s.last_event
            .as_ref()
            .map_or(std::ptr::null(), |e| e.body.blob().as_ptr())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_event_blob_len(id: u32) -> usize {
    with_session(id, 0, |s| {
        s.last_event.as_ref().map_or(0, |e| e.body.blob().len())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_reply(
    id: u32,
    request_id: f64,
    meta_ptr: *const u8,
    meta_len: usize,
    blob_ptr: *const u8,
    blob_len: usize,
) -> i32 {
    let req_id = request_id as u64;
    with_session(id, -1, |s| {
        let ev = if s
            .last_event
            .as_ref()
            .is_some_and(|e| event_request_id(e) == req_id && e.requires_reply())
        {
            s.last_event.take().unwrap()
        } else if let Some(parked) = s.pending_events.remove(&req_id) {
            parked
        } else {
            s.last_error = format!("no pending event for request_id={req_id}");
            return -1;
        };

        let meta = match std::str::from_utf8(read_bytes(meta_ptr, meta_len)) {
            Ok(m) => m.to_owned(),
            Err(e) => {
                s.last_error = e.to_string();
                return -1;
            }
        };
        let blob = read_bytes(blob_ptr, blob_len).to_vec();
        let body = match MessageBody::new(meta, blob) {
            Ok(b) => b,
            Err(e) => {
                s.last_error = e.to_string();
                return -1;
            }
        };
        let Some(reply) = ev.reply(body) else {
            s.last_error = "event does not accept a reply".into();
            return -1;
        };
        match s.runtime.submit_replies(&[reply]) {
            Ok(()) => {
                s.last_error.clear();
                0
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_cancel_io(id: u32, epoch: f64, request_id: f64) -> i32 {
    let req_id = request_id as u64;
    with_session(id, -1, |s| {
        s.pending_events.remove(&req_id);
        match s.runtime.cancel_io(epoch as u64, req_id) {
            Ok(()) => {
                s.last_error.clear();
                0
            }
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_key(id: u32, epoch: f64, code: u32, down: u32) -> i32 {
    with_session(id, -1, |s| {
        let ev = [HostInput::Key {
            code,
            down: down != 0,
        }];
        match s.runtime.submit_input(InputBatch {
            epoch: epoch as u64,
            events: &ev,
        }) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_pointer(id: u32, epoch: f64, x: i32, y: i32) -> i32 {
    with_session(id, -1, |s| {
        let ev = [HostInput::Pointer { x, y }];
        match s.runtime.submit_input(InputBatch {
            epoch: epoch as u64,
            events: &ev,
        }) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_touch(
    id: u32,
    epoch: f64,
    touch_id: u32,
    phase: u32,
    x: i32,
    y: i32,
) -> i32 {
    with_session(id, -1, |s| {
        let phase = match phase {
            0 => TouchPhase::Down,
            1 => TouchPhase::Move,
            _ => TouchPhase::Up,
        };
        let ev = [HostInput::Touch {
            id: touch_id,
            phase,
            x,
            y,
        }];
        match s.runtime.submit_input(InputBatch {
            epoch: epoch as u64,
            events: &ev,
        }) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_focus_lost(id: u32, epoch: f64) -> i32 {
    with_session(id, -1, |s| {
        let ev = [HostInput::FocusLost];
        match s.runtime.submit_input(InputBatch {
            epoch: epoch as u64,
            events: &ev,
        }) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_window_state(
    id: u32,
    epoch: f64,
    fullscreen: u32,
    minimized: u32,
) -> i32 {
    with_session(id, -1, |s| {
        let ev = [HostInput::WindowState {
            fullscreen: fullscreen != 0,
            minimized: minimized != 0,
        }];
        match s.runtime.submit_input(InputBatch {
            epoch: epoch as u64,
            events: &ev,
        }) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_playback_status(
    id: u32,
    epoch: f64,
    playback_id_lo: u32,
    playback_id_hi: u32,
    status: u32,
) -> i32 {
    let playback_id = (u64::from(playback_id_hi) << 32) | u64::from(playback_id_lo);
    with_session(id, -1, |s| {
        let st = match status {
            0 => PlaybackStatus::Started,
            1 => PlaybackStatus::Ended,
            2 => PlaybackStatus::Failed,
            _ => PlaybackStatus::Cancelled,
        };
        match s
            .runtime
            .submit_playback_status(epoch as u64, playback_id, st)
        {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_submit_video_frame(
    id: u32,
    epoch: f64,
    playback_id_lo: u32,
    playback_id_hi: u32,
    frame_id: f64,
    width: u32,
    height: u32,
    rgba_ptr: *const u8,
    rgba_len: usize,
) -> i32 {
    let playback_id = (u64::from(playback_id_hi) << 32) | u64::from(playback_id_lo);
    with_session(id, -1, |s| {
        let rgba = read_bytes(rgba_ptr, rgba_len);
        match s.runtime.submit_video_frame(
            epoch as u64,
            VideoFrame {
                playback_id,
                frame_id: frame_id as u64,
                width,
                height,
                rgba,
            },
        ) {
            Ok(()) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_request_shutdown(id: u32, epoch: f64) -> i32 {
    with_session(id, -1, |s| match s.runtime.request_shutdown(epoch as u64) {
        Ok(()) => 0,
        Err(e) => {
            s.last_error = e.to_string();
            -1
        }
    })
}

/// Copies only the compact ARFP packet if a newer frame than `after_frame_id` is available.
/// Returns new `render_frame_id` (>0), 0 if unchanged, or -1 on error.
#[unsafe(no_mangle)]
pub extern "C" fn artemis_acquire_frame(id: u32, after_frame_id: f64) -> f64 {
    with_session(id, -1.0, |s| {
        let res = s.runtime.with_latest_frame(after_frame_id as u64, |snap| {
            (snap.render_frame_id(), snap.packet().to_vec())
        });
        match res {
            Ok(Some((frame_id, packet))) => {
                s.last_frame_id = frame_id;
                s.last_packet = packet;
                s.last_error.clear();
                frame_id as f64
            }
            Ok(None) => 0.0,
            Err(e) => {
                s.last_error = e.to_string();
                -1.0
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_frame_packet_ptr(id: u32) -> *const u8 {
    with_session(id, std::ptr::null(), |s| s.last_packet.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_frame_packet_len(id: u32) -> usize {
    with_session(id, 0, |s| s.last_packet.len())
}

/// Copies a single cache-miss texture's RGBA8 bytes from `render_frame_id` into the scratch buffer.
/// Returns byte length (>0) on success, or 0 if unavailable.
#[unsafe(no_mangle)]
pub extern "C" fn artemis_copy_frame_texture(
    id: u32,
    render_frame_id: f64,
    index: usize,
) -> usize {
    let target_id = render_frame_id as u64;
    if target_id == 0 {
        return 0;
    }
    with_session(id, 0, |s| {
        let res = s.runtime.with_latest_frame(target_id - 1, |snap| {
            if snap.render_frame_id() != target_id {
                return None;
            }
            snap.texture(index).map(|tex| tex.rgba().to_vec())
        });
        match res {
            Ok(Some(Some(rgba))) => {
                let len = rgba.len();
                s.scratch_texture = rgba;
                len
            }
            Ok(_) => 0,
            Err(e) => {
                s.last_error = e.to_string();
                0
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_scratch_texture_ptr(id: u32) -> *const u8 {
    with_session(id, std::ptr::null(), |s| s.scratch_texture.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_release_scratch_texture(id: u32) {
    with_session(id, (), |s| {
        s.scratch_texture.clear();
        if s.scratch_texture.capacity() > 16 * 1024 * 1024 {
            s.scratch_texture.shrink_to_fit();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn artemis_release_frame(id: u32) {
    with_session(id, (), |s| {
        s.last_packet.clear();
        s.last_frame_id = 0;
        s.scratch_texture.clear();
    });
}

fn main() {}
