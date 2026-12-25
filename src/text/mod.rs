//! 字体渲染子系统。
//!
//! 消费解释器发出的文本相关事件（[`ScenarioText`]、[`FontSettings`]、
//! [`MessageLayerSwitch`] 等），维护字体状态，并为每一段文本产出可加入绘制列表
//! 的字形四边形（[`DrawCommand`]）。
//!
//! ## 模块
//! - [`render`]：`TextRenderer` trait、字体状态、字形生成。
//! - [`inject`]：文本注入 trait，供汉化补丁等外部系统替换或修改文本内容。
//!
//! ## 典型接入方式
//! 1. 后端实现 [`render::TextRenderer`]。
//! 2. 在帧循环中把解释器的文本事件转发给 `TextRenderer` 对应方法。
//! 3. 每帧调用 `TextRenderer::build_draw_commands()` 获取文本层字形并注入绘制列表。
//!
//! [`ScenarioText`]: asb_interpreter::event::Event::ScenarioText
//! [`FontSettings`]: asb_interpreter::event::Event::FontSettings
//! [`MessageLayerSwitch`]: asb_interpreter::event::Event::MessageLayerSwitch
//! [`DrawCommand`]: crate::render_pipeline::draw::DrawCommand

pub mod backlog;
pub mod glyph;
pub mod hook;
pub mod inject;
pub mod render;

pub use backlog::{Backlog, BacklogPage, BacklogSettings, BacklogTag};
pub use glyph::GlyphTextRenderer;
pub use hook::{TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION, TextHook};
#[cfg(feature = "legacy")]
pub use inject::FfiTextInject;
pub use inject::{InjectionChain, TextInject};
pub use render::{
    FontDesc, FontMetrics, FontState, GlyphInfo, GlyphStyle, LinkHitArea, LinkRange, MessageLayer,
    RubyRange, ScetweenConfig, ScetweenMode, ScetweenSetMode, TextAlignment, TextRenderer,
    TextSpanToken,
};

pub(crate) fn message_layer_scene_id(message_id: &str, layered: bool) -> String {
    if layered {
        return message_id.to_string();
    }
    use std::fmt::Write;
    let mut encoded = String::from(crate::compositor::scene::MESSAGE_LAYER_OVERLAY_PREFIX);
    for byte in message_id.as_bytes() {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

pub(crate) fn font_fallback_candidates(face: &str) -> Vec<String> {
    let (stem, extension) = face.rsplit_once('.').unwrap_or((face, ""));
    let lower = stem.to_ascii_lowercase();
    for separator in ['-', '_'] {
        let suffix = format!("{separator}medium");
        if lower.ends_with(&suffix) {
            let family = &stem[..stem.len() - suffix.len()];
            let extension = if extension.is_empty() {
                String::new()
            } else {
                format!(".{extension}")
            };
            return ["regular", "bold"]
                .into_iter()
                .map(|weight| format!("{family}{separator}{weight}{extension}"))
                .collect();
        }
    }
    Vec::new()
}

pub(crate) fn capture_message_text(state: &FontState) -> Option<crate::save::MessageTextSnapshot> {
    use crate::save::{MessageLayerTextSnapshot, MessageTextSnapshot};

    let format_box = |value: f32| {
        if value.fract().abs() < 1e-4 {
            format!("{}", value.round() as i64)
        } else {
            value.to_string()
        }
    };
    let mut layers: Vec<_> = state
        .layers
        .iter()
        .filter_map(|(id, layer)| {
            let has_box = layer.left != 0.0
                || layer.top != 0.0
                || layer.width != 0.0
                || layer.height != 0.0;
            let raw_font = if layer.page_tags.is_empty() && layer.page_font.is_empty() {
                layer.font.to_raw()
            } else {
                std::collections::HashMap::new()
            };
            if layer.page_tags.is_empty()
                && layer.page_font.is_empty()
                && !has_box
                && raw_font.is_empty()
            {
                return None;
            }
            let mut page_font = if layer.page_tags.is_empty() && layer.page_font.is_empty() {
                raw_font
            } else {
                layer.page_font.clone()
            };
            let tag_sets = |key: &str| {
                layer.page_tags.iter().any(|tag| match tag {
                    BacklogTag::Font(settings) => settings.contains_key(key),
                    _ => false,
                })
            };
            for (key, value) in [
                ("left", layer.left),
                ("top", layer.top),
                ("width", layer.width),
                ("height", layer.height),
            ] {
                if value != 0.0 && !page_font.contains_key(key) && !tag_sets(key) {
                    page_font.insert(key.to_string(), format_box(value));
                }
            }
            Some(MessageLayerTextSnapshot {
                id: id.clone(),
                page_font,
                tags: layer.page_tags.clone(),
            })
        })
        .collect();
    if layers.is_empty() && state.glyph_config.is_empty() {
        return None;
    }
    layers.sort_by(|a, b| a.id.cmp(&b.id));
    Some(MessageTextSnapshot {
        active_layer: state.active_layer.clone(),
        layers,
        glyph_config: state.glyph_config.clone(),
    })
}
