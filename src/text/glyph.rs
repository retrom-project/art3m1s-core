//! 基于 ab_glyph 的字形光栅化文本渲染器。

use crate::render_pipeline::draw::{
    BlendMode, ClipRect, ColorFilter, DrawCommand, TextureId, TextureInfo, TextureProvider,
};
use crate::text::backlog::{BacklogPage, BacklogTag};
use crate::text::render::{
    ClickWaitIconPlacement, FontDesc, FontState, GlyphIconConfig, GlyphInfo, GlyphStyle,
    LinkHitArea, LinkRange, MessageLayer, RubyRange, ScetweenConfig, TextAlignment,
    TextLayoutConfig, TextRenderer, TextSpanToken,
};
use ab_glyph::{Font, FontArc, FontVec, PxScale, PxScaleFont, ScaleFont, VariableFont};
use glam::{Affine2, Vec2};
use std::collections::HashMap;

const ATLAS_SZ: u32 = 1024;
/// 文本 atlas 的保留纹理名。runtime 的纹理保活名单也引用它，防止被 retain 驱逐。
pub const ATLAS_NAME: &str = ":text/atlas";
/// Artemis 消息层的缺省 id（脚本未显式切层时使用）。
pub(crate) const DEFAULT_MESSAGE_LAYER: &str = "adv01";
/// 未提供字号时的缺省字号（Artemis 默认值）。
const DEFAULT_FONT_SIZE: f32 = 40.0;
const MAX_OUTLINE_SIZE: f32 = 16.0;
/// 仅在 atlas 完全耗尽、无法分配膨胀描边槽位时退化使用的 8 方向圆环偏移。
const OUTLINE_FALLBACK_OFFSETS: [(f32, f32); 8] = [
    (-1.0, 0.0),
    (1.0, 0.0),
    (0.0, -1.0),
    (0.0, 1.0),
    (-0.70710677, -0.70710677),
    (0.70710677, -0.70710677),
    (-0.70710677, 0.70710677),
    (0.70710677, 0.70710677),
];

#[derive(Debug, Clone, Copy)]
struct OutlineGlyphSlot {
    page: usize,
    atlas_x: u32,
    atlas_y: u32,
    atlas_w: u32,
    atlas_h: u32,
    pad_logical_x: f32,
    pad_logical_y: f32,
}

struct Atlas {
    name: String,
    rows: Vec<(u32, u32)>,
    cur: Vec<u32>,
    px: Vec<u8>,
    dirty: bool,
}
impl Atlas {
    fn new(index: usize) -> Self {
        Self {
            name: if index == 0 {
                ATLAS_NAME.to_string()
            } else {
                format!("{ATLAS_NAME}/{index}")
            },
            rows: vec![],
            cur: vec![],
            px: vec![0; (ATLAS_SZ * ATLAS_SZ * 4) as usize],
            dirty: false,
        }
    }
    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        for (i, &(oy, oh)) in self.rows.iter().enumerate() {
            if oh >= h && self.cur[i] + w <= ATLAS_SZ {
                let x = self.cur[i];
                self.cur[i] += w;
                return Some((x, oy));
            }
        }
        let y: u32 = self.rows.last().map(|(y, h)| y + h).unwrap_or(0);
        if y + h > ATLAS_SZ {
            return None;
        }
        self.rows.push((y, h));
        self.cur.push(w);
        Some((0, y))
    }
    fn write(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: &[u8]) {
        self.dirty = true;
        for r in 0..h as usize {
            let doff = ((y as usize + r) * ATLAS_SZ as usize + x as usize) * 4;
            let soff = r * w as usize * 4;
            let len = (w as usize * 4)
                .min(rgba.len() - soff)
                .min(self.px.len() - doff);
            self.px[doff..doff + len].copy_from_slice(&rgba[soff..soff + len]);
        }
    }
    fn flush(&mut self, p: &mut dyn TextureProvider) -> Option<(TextureId, TextureInfo)> {
        // The atlas is generated, never a game asset. Before any glyph is
        // allocated there is no texture for the provider to resolve.
        if self.rows.is_empty() {
            return None;
        }
        if self.dirty {
            let uploaded = p.upload_rgba_render_only(&self.name, ATLAS_SZ, ATLAS_SZ, &self.px);
            if uploaded.is_some() {
                self.dirty = false;
            }
            return uploaded;
        }
        p.resolve(&self.name)
    }
}

pub struct GlyphTextRenderer {
    state: FontState,
    font: Option<FontArc>,
    font_generation: u64,
    next_font_generation: u64,
    fonts: HashMap<String, (FontArc, u64)>,
    fallback_face: Option<String>,
    atlases: Vec<Atlas>,
    atlas_limit: usize,
    raster_scale: u32,
    cache: HashMap<(u64, u16, u32), (usize, u32, u32, u32, u32)>,
    outline_cache: HashMap<(usize, u32, u32, u32, u32, u32), OutlineGlyphSlot>,
    /// atlas 里的纯白小块（link type=0 hover 强调的白色方形板用），惰性分配
    white_patch: Option<(usize, u32, u32)>,
}

fn replace_layer_span(
    layer: &mut crate::text::render::MessageLayer,
    span: &TextSpanToken,
    glyphs: Vec<GlyphInfo>,
    content: &str,
) -> Option<isize> {
    if layer.generation != span.generation
        || span.start > span.end
        || span.end > layer.text_buffer.len()
        || layer.font.face != span.font_face
    {
        return None;
    }

    let new_end = span.start + glyphs.len();
    let delta = glyphs.len() as isize - (span.end - span.start) as isize;
    let previous_reveal_index = layer.reveal_index;
    let reveal_was_pending = layer.reveal_pending;
    let shift = |index: usize| -> usize {
        if index <= span.start {
            index
        } else if index >= span.end {
            index.saturating_add_signed(delta)
        } else {
            new_end
        }
    };

    layer.text_buffer.splice(span.start..span.end, glyphs);
    if let Some(tag) = layer.page_tags.get_mut(span.page_tag_index) {
        *tag = BacklogTag::Text(content.to_string());
    }
    if layer.scetween.is_empty() {
        layer.reveal_index = layer.text_buffer.len();
        layer.reveal_pending = false;
    } else {
        // 异步译文替换必须保留已经揭示的字符数量。若把完成的原文 span
        // 按 delta 直接推进到新末尾，长译文会被标记为全部揭示，但动画时钟
        // 仍停在较短原文的结束时刻，新增字符会永久保持透明。
        layer.reveal_index = previous_reveal_index.min(layer.text_buffer.len());
        layer.reveal_pending = reveal_was_pending || layer.reveal_index < layer.text_buffer.len();
    }
    if let Some((start, _)) = layer.open_ruby.as_mut() {
        *start = shift(*start);
    }
    for ruby in &mut layer.rubies {
        ruby.start = shift(ruby.start);
        ruby.end = shift(ruby.end);
    }
    for link in &mut layer.links {
        link.start = shift(link.start);
        if let Some(end) = link.end.as_mut() {
            *end = shift(*end);
        }
    }
    Some(delta)
}

fn load_font_arc(bytes: Vec<u8>) -> Result<FontArc, String> {
    let mut font = FontVec::try_from_vec(bytes).map_err(|e| format!("{e}"))?;
    // Variable fonts (e.g. NotoSansSC[wght].ttf) may default to weight 100 (Thin).
    // Pin standard regular weight 400; static fonts have no `wght` axis and ignore this.
    let _ = font.set_variation(b"wght", 400.0);
    Ok(FontArc::from(font))
}

fn scaled(font: &Option<FontArc>, scale: PxScale) -> Option<PxScaleFont<&FontArc>> {
    font.as_ref().map(|f| f.as_scaled(scale))
}

fn parse(s: &str) -> [f32; 3] {
    let h = s.trim().trim_start_matches("0x").trim_start_matches('#');
    if h.len() >= 6 {
        [
            u8::from_str_radix(&h[0..2], 16).unwrap_or(255) as f32 / 255.0,
            u8::from_str_radix(&h[2..4], 16).unwrap_or(255) as f32 / 255.0,
            u8::from_str_radix(&h[4..6], 16).unwrap_or(255) as f32 / 255.0,
        ]
    } else {
        [1.0; 3]
    }
}

/// 单个字形的排版结果：行内 X 坐标与所在行号。
///
/// `x` 不含消息层 left 与字形自身 offset_x；`line` 从 0 起，
/// 行的 Y 坐标由调用方乘以行高得到。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LaidGlyph {
    pub x: f32,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TextLineMetrics {
    line_height: f32,
    body_top: f32,
    below_body_top: f32,
    ruby_top: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LineLayout {
    y: f32,
    line_height: f32,
    body_top: f32,
    ruby_top: f32,
    max_ascent: f32,
}

/// 有效描边半径（逻辑像素）。
///
/// Artemis 支持数值属性 `outline` 与旧版逗号分隔 `style="outline"`；
/// 显式 `outline=0` 关闭描边。
fn font_outline_size(font: &FontDesc) -> f32 {
    if let Some(size) = font.outline_size {
        return if size.is_finite() && size > 0.0 {
            size
        } else {
            0.0
        };
    }
    let style = font.style.as_deref().unwrap_or("");
    if style.contains("outline") { 1.0 } else { 0.0 }
}

/// 有效阴影偏移距离（逻辑像素）。显式 `shadow=0` 关闭阴影。
fn font_shadow_size(font: &FontDesc) -> f32 {
    if let Some(size) = font.shadow_size {
        return if size.is_finite() && size > 0.0 {
            size
        } else {
            0.0
        };
    }
    let style = font.style.as_deref().unwrap_or("");
    if style.contains("shadow") { 2.0 } else { 0.0 }
}

fn font_ruby_outline_size(font: &FontDesc) -> f32 {
    if let Some(size) = font.ruby_outline_size {
        return if size.is_finite() && size > 0.0 {
            size
        } else {
            0.0
        };
    }
    let style = font.style.as_deref().unwrap_or("");
    if style.contains("outline") { 1.0 } else { 0.0 }
}

fn font_ruby_shadow_size(font: &FontDesc) -> f32 {
    if let Some(size) = font.ruby_shadow_size {
        return if size.is_finite() && size > 0.0 {
            size
        } else {
            0.0
        };
    }
    let style = font.style.as_deref().unwrap_or("");
    if style.contains("shadow") { 2.0 } else { 0.0 }
}

/// Artemis 字形水平步进修正量：
/// 原版引擎的字形盒随描边（左右各扩 `outline`）与右下阴影（右扩 `shadow`）同步扩大，
/// 再叠加 `kerning`（因此脚本关闭描边/阴影时会通过 `kerning += 2*outline + shadow` 保持等宽，
/// 商业剧本也常用负 `kerning` 收紧带描边字符的间距）。
fn glyph_advance_extra(font: &FontDesc, has_ink: bool) -> f32 {
    let kerning = font
        .kerning
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let deco = if has_ink {
        font_outline_size(font) * 2.0 + font_shadow_size(font)
    } else {
        0.0
    };
    deco + kerning
}

fn ruby_advance_extra(font: &FontDesc, has_ink: bool) -> f32 {
    if has_ink {
        font_ruby_outline_size(font) * 2.0 + font_ruby_shadow_size(font)
    } else {
        0.0
    }
}

fn outline_cache_key(g: &GlyphInfo, outline_size: f32) -> Option<(usize, u32, u32, u32, u32, u32)> {
    if !outline_size.is_finite()
        || outline_size <= 0.0
        || g.atlas_w <= 0.0
        || g.atlas_h <= 0.0
        || g.width <= 0.0
        || g.height <= 0.0
    {
        return None;
    }
    let page = g.texture_id.0 as usize;
    let ax = g.atlas_x.round() as u32;
    let ay = g.atlas_y.round() as u32;
    let aw = g.atlas_w.round() as u32;
    let ah = g.atlas_h.round() as u32;
    if aw == 0 || ah == 0 || ax + aw > ATLAS_SZ || ay + ah > ATLAS_SZ {
        return None;
    }
    let clamped = outline_size.min(MAX_OUTLINE_SIZE);
    let quantized = (clamped * 16.0).round().max(1.0) as u32;
    Some((page, ax, ay, aw, ah, quantized))
}

/// 圆形抗锯齿形态学膨胀：在 `rx, ry`（atlas 像素半径）的圆形核内取加权最大覆盖率，
/// 生成无方向缺口、边缘平滑连续的 360° 描边 alpha 位图。
fn dilate_alpha_circular(src: &[u8], w: u32, h: u32, rx: f32, ry: f32) -> (u32, u32, u32, u32, Vec<u8>) {
    let rx = rx.max(0.5);
    let ry = ry.max(0.5);
    let pad_x = (rx + 0.5).ceil().max(1.0) as u32;
    let pad_y = (ry + 0.5).ceil().max(1.0) as u32;
    let ow = w + 2 * pad_x;
    let oh = h + 2 * pad_y;
    let r_ref = rx.max(ry);
    let mut kernel: Vec<(i32, i32, u16)> = Vec::new();
    for dy in -(pad_y as i32)..=(pad_y as i32) {
        let ny = dy as f32 / ry;
        for dx in -(pad_x as i32)..=(pad_x as i32) {
            let nx = dx as f32 / rx;
            let dist = (nx * nx + ny * ny).sqrt() * r_ref;
            let weight = (r_ref + 0.5 - dist).clamp(0.0, 1.0);
            if weight > 0.0 {
                kernel.push((dx, dy, (weight * 256.0).round() as u16));
            }
        }
    }
    let mut out = vec![0u8; (ow * oh) as usize];
    let ow_usize = ow as usize;
    let w_usize = w as usize;
    let px_i = pad_x as i32;
    let py_i = pad_y as i32;
    for y in 0..h as usize {
        let row = &src[y * w_usize..(y + 1) * w_usize];
        let by = y as i32 + py_i;
        for (x, &a) in row.iter().enumerate() {
            if a == 0 {
                continue;
            }
            let a_u32 = a as u32;
            let bx = x as i32 + px_i;
            for &(dx, dy, wq) in &kernel {
                let dst_idx = (by + dy) as usize * ow_usize + (bx + dx) as usize;
                let v = ((a_u32 * wq as u32 + 128) >> 8).min(255) as u8;
                if v > out[dst_idx] {
                    out[dst_idx] = v;
                }
            }
        }
    }
    (ow, oh, pad_x, pad_y, out)
}

fn downsample_alpha_2x(src: &[u8], w: u32, h: u32) -> (u32, u32, Vec<u8>) {
    let dw = w.div_ceil(2);
    let dh = h.div_ceil(2);
    let mut out = vec![0u8; (dw * dh) as usize];
    for y in 0..dh {
        for x in 0..dw {
            let mut sum = 0u32;
            let mut count = 0u32;
            for sy in (y * 2)..((y * 2 + 2).min(h)) {
                for sx in (x * 2)..((x * 2 + 2).min(w)) {
                    sum += src[(sy * w + sx) as usize] as u32;
                    count += 1;
                }
            }
            out[(y * dw + x) as usize] = (sum / count.max(1)) as u8;
        }
    }
    (dw, dh, out)
}

fn char_quad_transform(
    pos_x: f32,
    pos_y: f32,
    quad_w: f32,
    quad_h: f32,
    scale_x: f32,
    scale_y: f32,
    rotate_deg: f32,
) -> Affine2 {
    let translate = Affine2::from_translation(Vec2::new(pos_x, pos_y));
    if (scale_x - 1.0).abs() <= 1e-6
        && (scale_y - 1.0).abs() <= 1e-6
        && rotate_deg.abs() <= 1e-6
    {
        return translate;
    }
    let cx = quad_w * 0.5;
    let cy = quad_h * 0.5;
    translate
        * Affine2::from_translation(Vec2::new(cx, cy))
        * Affine2::from_angle(rotate_deg.to_radians())
        * Affine2::from_scale(Vec2::new(scale_x, scale_y))
        * Affine2::from_translation(Vec2::new(-cx, -cy))
}

/// Artemis 的一行由「行顶间距 + 注音 + 中间距 + 描边上缘 + 正文 + 描边下缘 + 阴影 + 行底间距」组成。
///
/// 旧实现直接用字体的 typographic height 作为行高，导致脚本为字体差异设置的
/// spacetop/spacemiddle/spacebottom 完全失效，正文和姓名层都会出现稳定的纵向偏移。
fn text_line_metrics(font: &FontDesc, body_height: f32) -> TextLineMetrics {
    let spacetop = font.spacetop.unwrap_or(0.0);
    let ruby_height = font.ruby_size.unwrap_or(0.0).max(0.0);
    let spacemiddle = font.spacemiddle.unwrap_or(0.0);
    let spacebottom = font.spacebottom.unwrap_or(0.0);
    let outline_pad = font_outline_size(font);
    let shadow_pad = font_shadow_size(font);
    let body_top = spacetop + ruby_height + spacemiddle + outline_pad;
    let below_body_top = body_height + outline_pad + shadow_pad + spacebottom;
    TextLineMetrics {
        line_height: (body_top + below_body_top).max(1.0),
        body_top,
        below_body_top,
        ruby_top: spacetop,
    }
}

fn body_glyph_style(font: &FontDesc, font_size: f32, body_height: f32, ascent: f32) -> GlyphStyle {
    let metrics = text_line_metrics(font, body_height);
    GlyphStyle {
        color: font.color.as_deref().map(parse).unwrap_or([1.0; 3]),
        outline_color: font
            .outline_color
            .as_deref()
            .map(parse)
            .unwrap_or([0.0, 0.0, 0.0]),
        shadow_color: font
            .shadow_color
            .as_deref()
            .map(parse)
            .unwrap_or([0.0, 0.0, 0.0]),
        outline_size: font_outline_size(font),
        shadow_size: font_shadow_size(font),
        font_size,
        body_top: metrics.body_top,
        below_body_top: metrics.below_body_top,
        ruby_top: metrics.ruby_top,
        ascent,
    }
}

fn ruby_glyph_style(font: &FontDesc, ruby_size: f32, ascent: f32) -> GlyphStyle {
    let metrics = text_line_metrics(font, ruby_size);
    GlyphStyle {
        color: font.color.as_deref().map(parse).unwrap_or([1.0; 3]),
        outline_color: font
            .outline_color
            .as_deref()
            .map(parse)
            .unwrap_or([0.0, 0.0, 0.0]),
        shadow_color: font
            .shadow_color
            .as_deref()
            .map(parse)
            .unwrap_or([0.0, 0.0, 0.0]),
        outline_size: font_ruby_outline_size(font),
        shadow_size: font_ruby_shadow_size(font),
        font_size: ruby_size,
        body_top: metrics.body_top,
        below_body_top: metrics.below_body_top,
        ruby_top: metrics.ruby_top,
        ascent,
    }
}

/// 按各行字形快照样式计算逐行垂直排版（累计 y、行高、正文顶偏移与行内最大 ascent）。
///
/// 同行内字形均与层默认样式一致时，结果与固定行高 `line * metrics.line_height` 完全等价；
/// 出现内联 `[font size=...]` / `[exfont]` 并经 `[/font]` 弹栈后，放大行保持自身高度不重叠。
fn compute_line_layouts(
    glyphs: &[GlyphInfo],
    laid: &[LaidGlyph],
    default_metrics: TextLineMetrics,
    default_ascent: f32,
) -> Vec<LineLayout> {
    let line_count = laid.iter().map(|p| p.line + 1).max().unwrap_or(0);
    if line_count == 0 {
        return Vec::new();
    }
    #[derive(Clone, Copy)]
    struct LineAcc {
        has_content: bool,
        body_top: f32,
        below_body_top: f32,
        ruby_top: f32,
        max_ascent: f32,
        newline_style: Option<GlyphStyle>,
    }
    let mut accs = vec![
        LineAcc {
            has_content: false,
            body_top: f32::NEG_INFINITY,
            below_body_top: f32::NEG_INFINITY,
            ruby_top: default_metrics.ruby_top,
            max_ascent: f32::NEG_INFINITY,
            newline_style: None,
        };
        line_count
    ];
    for (i, g) in glyphs.iter().enumerate() {
        let Some(pos) = laid.get(i) else {
            continue;
        };
        let acc = &mut accs[pos.line];
        if g.character == "\n" {
            if acc.newline_style.is_none() {
                acc.newline_style = g.style;
            }
            continue;
        }
        let (bt, below, rt, asc) = match g.style {
            Some(s) => (s.body_top, s.below_body_top, s.ruby_top, s.ascent),
            None => (
                default_metrics.body_top,
                default_metrics.below_body_top,
                default_metrics.ruby_top,
                default_ascent,
            ),
        };
        if !acc.has_content {
            acc.has_content = true;
            acc.body_top = bt;
            acc.below_body_top = below;
            acc.ruby_top = rt;
            acc.max_ascent = asc;
        } else {
            if bt > acc.body_top {
                acc.body_top = bt;
                acc.ruby_top = rt;
            }
            acc.below_body_top = acc.below_body_top.max(below);
            acc.max_ascent = acc.max_ascent.max(asc);
        }
    }
    let mut y = 0.0f32;
    accs.into_iter()
        .map(|acc| {
            let (body_top, below_body_top, ruby_top, max_ascent) = if acc.has_content {
                (acc.body_top, acc.below_body_top, acc.ruby_top, acc.max_ascent)
            } else if let Some(s) = acc.newline_style {
                (s.body_top, s.below_body_top, s.ruby_top, s.ascent)
            } else {
                (
                    default_metrics.body_top,
                    default_metrics.below_body_top,
                    default_metrics.ruby_top,
                    default_ascent,
                )
            };
            let line_height = (body_top + below_body_top).max(1.0);
            let layout = LineLayout {
                y,
                line_height,
                body_top,
                ruby_top,
                max_ascent,
            };
            y += line_height;
            layout
        })
        .collect()
}

/// Artemis `font overflow="1"`：文本超出消息层 `height` 盒高时忽略溢出内容。
/// 第 0 行始终保留，防止紧凑单行标签因字号略大于盒高而被整行裁空。
fn line_overflows_box(ly: &MessageLayer, line_layout: LineLayout, line: usize) -> bool {
    line > 0
        && ly.height > 0.0
        && ly.font.overflow.as_deref() == Some("1")
        && (line_layout.y + line_layout.line_height) > ly.height + 0.5
}

fn align_layout(
    glyphs: &[GlyphInfo],
    laid: &mut [LaidGlyph],
    line_width: f32,
    alignment: TextAlignment,
) {
    if matches!(alignment, TextAlignment::Left) || !line_width.is_finite() || line_width <= 0.0 {
        return;
    }
    let max_line = laid.iter().map(|p| p.line).max().unwrap_or(0);
    for line in 0..=max_line {
        let indices: Vec<usize> = laid
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (p.line == line && glyphs[i].character != "\n").then_some(i))
            .collect();
        let Some(&first) = indices.first() else {
            continue;
        };
        let last = *indices.last().unwrap();
        let left = laid[first].x;
        let right = laid[last].x + glyphs[last].advance_x;
        let content_width = (right - left).max(0.0);
        let spare = (line_width - content_width).max(0.0);
        match alignment {
            TextAlignment::Left => {}
            TextAlignment::Center | TextAlignment::Right => {
                let offset = if matches!(alignment, TextAlignment::Center) {
                    spare * 0.5
                } else {
                    spare
                } - left;
                for i in indices {
                    laid[i].x += offset;
                }
            }
            TextAlignment::Equalize if indices.len() > 1 => {
                let step = spare / (indices.len() - 1) as f32;
                for (slot, i) in indices.into_iter().enumerate() {
                    laid[i].x += step * slot as f32 - left;
                }
            }
            TextAlignment::Equalize => {
                laid[first].x -= left;
            }
        }
    }
}

fn layout_message_layer(
    glyphs: &[GlyphInfo],
    line_width: f32,
    cfg: &TextLayoutConfig,
    keep_ranges: &[(usize, usize)],
    alignment: TextAlignment,
) -> Vec<LaidGlyph> {
    let mut laid = layout_glyphs(glyphs, line_width, cfg, keep_ranges);
    align_layout(glyphs, &mut laid, line_width, alignment);
    laid
}

/// 取字形的首个字符（GlyphInfo.character 是 UTF-8 字符串，正常只含一个字符）。
fn first_char(g: &GlyphInfo) -> Option<char> {
    g.character.chars().next()
}

/// 纯排版函数：对字形序列做逐字符排版，返回每个字形的行内位置。
///
/// 实现 Artemis 的三大排版机制：
/// - 禁则处理（prohibit）：行首禁则字符"上提"悬挂在上一行行尾（允许超宽）；
///   行尾禁则字符"下移"，连同后续字符一起换到下一行；
/// - wordparts：连续的单词组成字符视为不可分割单元，换行点回退到单词边界，
///   整行都是一个单词时才强制拦腰截断；
/// - indent：识别缩进开始/结束字符（pair 两两一组），缩进期间新起的行
///   （自动换行与显式换行皆是）从缩进 X 开始排。
///
/// `\n` 字形显式换行；宽度判定沿用 `x + width > line_width` 的字形包围盒逻辑。
///
/// `keep_ranges`：不可拆行的字符区间（`[start, end)`，如注音区间——
/// 带注音的文本中间不自动换行）。断点落在区间内部时整个区间回退到
/// 下一行；区间从行首开始（整行都装不下）时才强制拦腰截断。
pub(crate) fn layout_glyphs(
    glyphs: &[GlyphInfo],
    line_width: f32,
    cfg: &TextLayoutConfig,
    keep_ranges: &[(usize, usize)],
) -> Vec<LaidGlyph> {
    layout_glyphs_with_indent_nest(glyphs, line_width, cfg, keep_ranges).0
}

fn layout_glyphs_with_indent_nest(
    glyphs: &[GlyphInfo],
    line_width: f32,
    cfg: &TextLayoutConfig,
    keep_ranges: &[(usize, usize)],
) -> (Vec<LaidGlyph>, usize) {
    let mut out = vec![LaidGlyph::default(); glyphs.len()];
    let mut line = 0usize;
    let mut line_start = 0usize;
    // 当前生效的缩进 X；新行（含显式换行）从这里起排
    let mut indent_x = 0.0f32;
    // 缩进栈：(期待的结束字符, 进入该级缩进前的缩进 X)
    let mut indent_stack: Vec<(char, f32)> = Vec::new();

    while line_start < glyphs.len() {
        // ── 第一阶段：扫描本行的断点（本行含 line_start..break_at） ──
        let mut cx = indent_x;
        let mut break_at = glyphs.len();
        let mut i = line_start;
        while i < glyphs.len() {
            let g = &glyphs[i];
            if g.character == "\n" {
                // 显式换行：换行字形本身归属当前行
                break_at = i + 1;
                break;
            }
            if cx + g.width > line_width && i > line_start {
                let ch = first_char(g);
                // 行首禁则：该字符禁止出现在行首 → 上提，留在当前行（允许超宽），
                // 连续多个禁则字符会依次悬挂
                if ch.is_some_and(|c| cfg.is_prohibit_head(c)) {
                    cx += g.advance_x;
                    i += 1;
                    continue;
                }
                let mut b = i;
                // keep_ranges（注音区间等）：断点落在区间内部 → 整个区间
                // 回退到下一行；区间从行首开始（整行装不下）时强制截断
                if let Some(&(rs, _)) = keep_ranges.iter().find(|&&(rs, re)| rs < b && b < re)
                    && rs > line_start
                {
                    b = rs;
                }
                // wordparts：不在单词中间断行 → 回退到单词边界；
                // 整行都是一个单词（回退到行首）时保持原断点强制截断
                if b == i && ch.is_some_and(|c| cfg.is_wordpart(c)) {
                    let mut j = i;
                    while j > line_start
                        && first_char(&glyphs[j - 1]).is_some_and(|c| cfg.is_wordpart(c))
                    {
                        j -= 1;
                    }
                    if j > line_start {
                        b = j;
                    }
                }
                // 行尾禁则：行尾不能是「『（等开括号 → 连同下移到下一行；
                // 至少给当前行留一个字符，避免空行死循环
                while b > line_start + 1
                    && first_char(&glyphs[b - 1]).is_some_and(|c| cfg.is_prohibit_foot(c))
                {
                    b -= 1;
                }
                break_at = b;
                break;
            }
            cx += g.advance_x;
            i += 1;
        }

        // ── 第二阶段：放置 line_start..break_at，并做缩进识别 ──
        let mut cx = indent_x;
        let mut chars_in_line = 0usize;
        for k in line_start..break_at {
            let g = &glyphs[k];
            out[k] = LaidGlyph { x: cx, line };
            if g.character == "\n" {
                continue;
            }
            if let Some(c) = first_char(g) {
                if let Some(close) = cfg.indent_close_for(c) {
                    // 缩进开始字符：range 限制行首前 N 个字符内才识别；
                    // nest=0 时已缩进则忽略后续开始字符
                    let within_range = cfg.indent_range.is_none_or(|r| chars_in_line < r);
                    if within_range && (indent_stack.is_empty() || cfg.indent_nest) {
                        indent_stack.push((close, indent_x));
                        // 缩进量 = 开始字符右端的 X（"留出一个「的空间"），
                        // 从下一行起生效
                        indent_x = cx + g.advance_x;
                    }
                } else if let Some(&(close, prev)) = indent_stack.last()
                    && c == close
                {
                    // 缩进结束字符：恢复上一级缩进
                    indent_x = prev;
                    indent_stack.pop();
                }
            }
            cx += g.advance_x;
            chars_in_line += 1;
        }

        line += 1;
        line_start = break_at;
    }
    (out, indent_stack.len())
}

impl GlyphTextRenderer {
    pub fn new() -> Self {
        Self::with_atlas_density(usize::MAX, 1)
    }

    pub(crate) fn with_atlas_density(atlas_limit: usize, raster_scale: u32) -> Self {
        Self {
            state: FontState::new(),
            font: None,
            font_generation: 0,
            next_font_generation: 0,
            fonts: HashMap::new(),
            fallback_face: None,
            atlases: vec![Atlas::new(0)],
            atlas_limit,
            raster_scale,
            cache: HashMap::new(),
            outline_cache: HashMap::new(),
            white_patch: None,
        }
    }
    pub fn set_font(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.set_font_owned(bytes.to_vec())
    }

    pub fn set_font_owned(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.font = Some(load_font_arc(bytes)?);
        self.next_font_generation = self.next_font_generation.wrapping_add(1);
        self.font_generation = self.next_font_generation;
        Ok(())
    }

    pub(crate) fn cache_font(&mut self, face: &str, bytes: Vec<u8>) -> Result<(), String> {
        let font = load_font_arc(bytes)?;
        self.next_font_generation = self.next_font_generation.wrapping_add(1);
        self.fonts
            .insert(face.to_owned(), (font, self.next_font_generation));
        Ok(())
    }

    pub(crate) fn set_fallback_font_face(&mut self, face: &str) {
        self.fallback_face = Some(face.to_owned());
    }

    /// 检查缓存字体是否原生覆盖简体中文常用与二级字形。
    ///
    /// 用于在外部翻译激活 `font_priority` 时区分“日文专用字体（缺简中字形，需切到默认简中字体）”
    /// 与“自带完整泛 CJK 字体的游戏资源（如 SourceHanSans-Medium/Bold，应保留原字重与排版风格）”。
    pub(crate) fn cached_font_supports_sc(&self, face: &str) -> bool {
        const SC_COVERAGE_PROBE: &[char] = &[
            '这', '们', '说', '没', '对', '让', '还', '进', '给', '过', '会', '来', '着', '里',
            '么', '为', '种', '样', '点', '头', '鲷', '邋', '遢', '骤',
        ];
        let Some((font, _)) = self.fonts.get(face) else {
            return false;
        };
        SC_COVERAGE_PROBE.iter().all(|&ch| font.glyph_id(ch).0 != 0)
    }

    fn alloc_atlas_region(&mut self, w: u32, h: u32) -> Option<(usize, u32, u32)> {
        for (index, atlas) in self.atlases.iter_mut().enumerate() {
            if let Some((x, y)) = atlas.alloc(w, h) {
                return Some((index, x, y));
            }
        }
        let index = self.atlases.len();
        if index >= self.atlas_limit {
            return None;
        }
        let mut atlas = Atlas::new(index);
        let (x, y) = atlas
            .alloc(w, h)
            .expect("单个字形尺寸已在分配 atlas 前校验");
        self.atlases.push(atlas);
        crate::core_info!("[text] 字形 atlas 已扩展至 {} 页", self.atlases.len());
        Some((index, x, y))
    }

    /// 光栅化单个字符（按字号 `sz`），写入 atlas 并返回 `(字形信息, body_height, ascent)`。
    ///
    /// 正文与注音共用该路径（注音按 rubysize 光栅化）。
    /// 未加载字体或字体不含该字形时返回 None。
    fn rasterize_glyph(&mut self, c: char, sz: f32) -> Option<(GlyphInfo, f32, f32)> {
        let primary = self.font.as_ref()?;
        let primary_gid = primary.glyph_id(c);
        let fallback_entry = (primary_gid.0 == 0)
            .then(|| {
                let face = self.fallback_face.as_deref()?;
                let (fallback, fallback_gen) = self.fonts.get(face)?;
                let gid = fallback.glyph_id(c);
                (gid.0 != 0).then_some((fallback, *fallback_gen, gid))
            })
            .flatten();
        let (font_ref, font_generation, glyph_id) =
            fallback_entry.unwrap_or((primary, self.font_generation, primary_gid));
        let sf = font_ref.as_scaled(PxScale::from(sz));
        let body_height = sf.height();
        let ascent = sf.ascent();
        let advance_x = sf.h_advance(glyph_id);
        let Some(q) = sf.outline_glyph(glyph_id.with_scale(sz)) else {
            // Non-control whitespace glyphs (ASCII space, full-width U+3000,
            // NBSP, etc.) have no vector outline in `ab_glyph`, so
            // `outline_glyph` returns `None` even though the font defines a
            // horizontal advance. Preserve their advance without allocating an
            // atlas slot or emitting a quad.
            if c.is_whitespace() && !c.is_control() && advance_x > 0.0 {
                return Some((
                    GlyphInfo {
                        character: c.to_string(),
                        texture_id: TextureId(0),
                        atlas_x: 0.0,
                        atlas_y: 0.0,
                        atlas_w: 0.0,
                        atlas_h: 0.0,
                        offset_x: 0.0,
                        offset_y: 0.0,
                        width: 0.0,
                        height: 0.0,
                        advance_x,
                        style: None,
                    },
                    body_height,
                    ascent,
                ));
            }
            return None;
        };
        let b = q.px_bounds();
        let w = b.width().ceil() as u32;
        let h = b.height().ceil() as u32;
        let offset_y = ascent + b.min.y;
        let (page, ax, ay, aw, ah) = if w > 0 && h > 0 && w < ATLAS_SZ && h < ATLAS_SZ {
            let key = (font_generation, glyph_id.0, sz.to_bits());
            if let Some(cached) = self.cache.get(&key).copied() {
                cached
            } else {
                let mut raster = None;
                let scale = self.raster_scale;
                if scale > 1
                    && w * scale < ATLAS_SZ
                    && h * scale < ATLAS_SZ
                    && let Some(outline) = sf.outline_glyph(glyph_id.with_scale(sz * scale as f32))
                {
                    raster = Some((outline, scale));
                }
                let region = raster
                    .as_ref()
                    .and_then(|(_, scale)| self.alloc_atlas_region(w * scale + 1, h * scale + 1));
                let (outline, scale, (page, x, y)) = match (raster, region) {
                    (Some((outline, scale)), Some(region)) => (outline, scale, region),
                    _ => (q, 1, self.alloc_atlas_region(w + 1, h + 1)?),
                };
                let (aw, ah) = (w * scale, h * scale);
                let min = outline.px_bounds().min;
                let dx = (min.x - b.min.x * scale as f32).round() as i32;
                let dy = (min.y - b.min.y * scale as f32).round() as i32;
                let mut rgba = vec![0u8; (aw * ah * 4) as usize];
                for pixel in rgba.chunks_exact_mut(4) {
                    pixel[..3].fill(255);
                }
                outline.draw(|px, py, coverage| {
                    let px = px as i32 + dx;
                    let py = py as i32 + dy;
                    if (0..aw as i32).contains(&px) && (0..ah as i32).contains(&py) {
                        rgba[((py as u32 * aw + px as u32) * 4 + 3) as usize] =
                            (coverage * 255.0) as u8;
                    }
                });
                self.atlases[page].write(x, y, aw, ah, &rgba);
                let cached = (page, x, y, aw, ah);
                self.cache.insert(key, cached);
                cached
            }
        } else {
            (0, 0, 0, 0, 0)
        };
        Some((
            GlyphInfo {
                character: c.to_string(),
                texture_id: TextureId(page as u64),
                atlas_x: ax as f32,
                atlas_y: ay as f32,
                atlas_w: aw as f32,
                atlas_h: ah as f32,
                offset_x: b.min.x,
                offset_y,
                width: w as f32,
                height: h as f32,
                advance_x,
                style: None,
            },
            body_height,
            ascent,
        ))
    }

    /// 确保指定填充字形在给定描边宽度下已在 atlas 中缓存圆形抗锯齿描边槽位。
    fn ensure_glyph_outline(
        &mut self,
        g: &GlyphInfo,
        outline_size: f32,
    ) -> Option<OutlineGlyphSlot> {
        let key = outline_cache_key(g, outline_size)?;
        if let Some(&slot) = self.outline_cache.get(&key) {
            return Some(slot);
        }
        let (src_page, ax, ay, aw, ah, _) = key;
        if src_page >= self.atlases.len() {
            return None;
        }
        let mut src_alpha = vec![0u8; (aw * ah) as usize];
        {
            let atlas = &self.atlases[src_page];
            for row in 0..ah as usize {
                let src_row = ((ay as usize + row) * ATLAS_SZ as usize + ax as usize) * 4;
                let dst_row = row * aw as usize;
                for col in 0..aw as usize {
                    src_alpha[dst_row + col] = atlas.px[src_row + col * 4 + 3];
                }
            }
        }

        let os = outline_size.min(MAX_OUTLINE_SIZE);
        let sx = aw as f32 / g.width;
        let sy = ah as f32 / g.height;
        let rx = os * sx;
        let ry = os * sy;
        let est_pad_x = (rx + 0.5).ceil().max(1.0) as u32;
        let est_pad_y = (ry + 0.5).ceil().max(1.0) as u32;
        let est_w = aw + 2 * est_pad_x;
        let est_h = ah + 2 * est_pad_y;

        let full_alloc = if est_w + 1 <= ATLAS_SZ && est_h + 1 <= ATLAS_SZ {
            self.alloc_atlas_region(est_w + 1, est_h + 1)
        } else {
            None
        };

        let (page, ox, oy, ow, oh, pad_logical_x, pad_logical_y, alpha_buf) =
            if let Some((page, ox, oy)) = full_alloc {
                let (ow, oh, pad_x, pad_y, alpha_buf) =
                    dilate_alpha_circular(&src_alpha, aw, ah, rx, ry);
                (
                    page,
                    ox,
                    oy,
                    ow,
                    oh,
                    pad_x as f32 / sx,
                    pad_y as f32 / sy,
                    alpha_buf,
                )
            } else if sx > 1.5 && sy > 1.5 {
                let (dw, dh, ds_alpha) = downsample_alpha_2x(&src_alpha, aw, ah);
                let dsx = dw as f32 / g.width;
                let dsy = dh as f32 / g.height;
                let (ow, oh, pad_x, pad_y, alpha_buf) =
                    dilate_alpha_circular(&ds_alpha, dw, dh, os * dsx, os * dsy);
                if ow + 1 > ATLAS_SZ || oh + 1 > ATLAS_SZ {
                    return None;
                }
                let (page, ox, oy) = self.alloc_atlas_region(ow + 1, oh + 1)?;
                (
                    page,
                    ox,
                    oy,
                    ow,
                    oh,
                    pad_x as f32 / dsx,
                    pad_y as f32 / dsy,
                    alpha_buf,
                )
            } else {
                return None;
            };

        let mut rgba = vec![255u8; (ow * oh * 4) as usize];
        for (i, &a) in alpha_buf.iter().enumerate() {
            rgba[i * 4 + 3] = a;
        }
        self.atlases[page].write(ox, oy, ow, oh, &rgba);
        let slot = OutlineGlyphSlot {
            page,
            atlas_x: ox,
            atlas_y: oy,
            atlas_w: ow,
            atlas_h: oh,
            pad_logical_x,
            pad_logical_y,
        };
        self.outline_cache.insert(key, slot);
        Some(slot)
    }

    /// 确保 atlas 里有一块纯白像素（返回其中心坐标），
    /// 供 link type=0 的白色方形板加法合成强调使用。
    fn ensure_white_patch(&mut self) -> Option<(usize, u32, u32)> {
        if let Some(p) = self.white_patch {
            return Some(p);
        }
        let (page, x, y) = self.alloc_atlas_region(4, 4)?;
        self.atlases[page].write(x, y, 4, 4, &[255u8; 4 * 4 * 4]);
        // 取内缩 1px 的中心点，避免采样到邻近字形
        let p = (page, x + 1, y + 1);
        self.white_patch = Some(p);
        Some(p)
    }
}

impl TextRenderer for GlyphTextRenderer {
    fn clear_scene_text(&mut self) {
        self.state.layers_dirtied_this_frame.clear();
        for (id, layer) in &mut self.state.layers {
            layer.clear_page();
            layer.reveal_index = 0;
            layer.reveal_pending = false;
            layer.reveal_clock_ms = 0;
            layer.text_hidden = false;
            layer.font_stack.clear();
            self.state.layers_dirtied_this_frame.push(id.clone());
        }
        self.state.layer_stack.clear();
        self.state.inside_ruby = false;
        self.state.reveal_clock_ms = 0;
    }

    fn set_font_bytes(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.set_font_owned(bytes)
    }

    fn select_cached_font(&mut self, face: &str) -> bool {
        let Some((font, generation)) = self.fonts.get(face) else {
            return false;
        };
        self.font = Some(font.clone());
        self.font_generation = *generation;
        true
    }

    fn set_named_font_bytes(&mut self, face: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.cache_font(face, bytes)?;
        self.select_cached_font(face);
        Ok(())
    }

    fn active_font_face(&self) -> Option<&str> {
        let id = self
            .state
            .active_layer
            .as_deref()
            .unwrap_or(DEFAULT_MESSAGE_LAYER);
        self.state
            .layers
            .get(id)
            .and_then(|layer| layer.font.face.as_deref())
            .or(self.state.default_font.face.as_deref())
    }

    fn retained_texture_names(&self) -> Vec<String> {
        self.atlases
            .iter()
            .map(|atlas| atlas.name.clone())
            .collect()
    }

    fn apply_font_settings(&mut self, s: &HashMap<String, String>) {
        let l = self.state.active_layer_mut();
        // 按 Artemis 约定，stack 参数默认为 1（true）：应用新样式前先把当前样式压栈，
        // 之后 [font_close] 可逐层恢复。
        let stacked = s
            .get("stack")
            .map(|v| matches!(v.as_str(), "1" | "true"))
            .unwrap_or(true);
        if stacked {
            l.font_stack.push(l.font.clone());
        }
        l.font.merge_raw(s);
        // 再现记录：font 标签参数原样入本页标签序列（get_message_tags/backlog 用）
        l.page_tags.push(BacklogTag::Font(s.clone()));
        if let Some(v) = s.get("left").and_then(|v| v.parse().ok()) {
            l.left = v;
        }
        if let Some(v) = s.get("top").and_then(|v| v.parse().ok()) {
            l.top = v;
        }
        if let Some(v) = s.get("width").and_then(|v| v.parse().ok()) {
            l.width = v;
        }
        if let Some(v) = s.get("height").and_then(|v| v.parse().ok()) {
            l.height = v;
        }
    }
    fn font_init(&mut self) {
        let d = self.state.default_font.clone();
        let l = self.state.active_layer_mut();
        l.font = d;
        // 文档：fontinit 除恢复默认字体外，字体堆栈也将被初始化（清空），
        // 否则之后的 [/font] 仍能弹出旧设置。
        l.font_stack.clear();
        // 再现记录：以恢复后的字体快照落一条 font 标签，重放时得到同样状态
        let snapshot = l.font.to_raw();
        l.page_tags.push(BacklogTag::Font(snapshot));
    }
    fn font_pop(&mut self) {
        let l = self.state.active_layer_mut();
        if let Some(v) = l.font_stack.pop() {
            l.font = v;
            // 再现记录：font_close 无法直接重放（重放流不建栈），
            // 记录弹栈后的字体快照等效重现
            let snapshot = l.font.to_raw();
            l.page_tags.push(BacklogTag::Font(snapshot));
        }
    }
    fn font_default(&mut self, s: &HashMap<String, String>) {
        self.state.default_font.merge_raw(s);
    }
    fn switch_message_layer(&mut self, id: Option<&str>, stack: bool) {
        let prev_state = self.state.active_layer.as_ref().and_then(|aid| {
            self.state
                .layers
                .get(aid)
                .map(|l| (l.left, l.top, l.width, l.height, l.font.clone()))
        });
        // stack=0（chgmsg）不压栈，避免存档中消息层堆栈膨胀。
        if stack && let Some(ref prev_id) = self.state.active_layer {
            self.state.layer_stack.push(prev_id.clone());
        }
        self.state.active_layer = id.map(|s| s.to_string());
        let layer = self.state.active_layer_mut();
        if let Some((left, top, width, height, font)) = prev_state {
            if layer.left == 0.0 && layer.top == 0.0 {
                layer.left = left;
                layer.top = top;
                layer.width = width;
                layer.height = height;
                layer.font = font;
            }
        }
        // chgmsg 只切换“后续文本写入哪一层”。官方文档不清除目标层已有文本，
        // 清页是 [rp]。脚本写完对白后会再次 chgmsg 到同一层设置 glyph；
        // 若这里清缓冲，点击等待期间对白会消失。
    }

    fn pop_message_layer(&mut self) {
        self.state.active_layer = self.state.layer_stack.pop();
    }
    fn set_glyph_config(&mut self, c: &HashMap<String, String>) {
        self.state.glyph_config.clone_from(c);
        // 同步解析成结构化配置，供点击等待图标摆放查询使用
        self.state.glyph_icon = GlyphIconConfig::from_raw(c);
    }

    fn click_wait_icon_placement(&self, page_end: bool) -> Option<ClickWaitIconPlacement> {
        let cfg = &self.state.glyph_icon;
        // 行末图标只看 layer；页末图标优先 rplayer，缺省回退到 layer。
        // 两者都缺省则禁用点击等待图标。
        let layer_id = if page_end {
            cfg.rplayer.clone().or_else(|| cfg.layer.clone())
        } else {
            cfg.layer.clone()
        }?;
        let (dx, dy) = if page_end {
            (cfg.rpleft, cfg.rptop)
        } else {
            (cfg.left, cfg.top)
        };

        // 固定位置等待图标（homing=0）不依赖当前活动层的末尾字形坐标；
        // 商业脚本（如 Sextet）常在打印正文后调用 [/chgmsg] 弹栈再进入点击等待，
        // 此时只要场景中任一消息层有已排布正文，就应允许显示固定位置的等待图标。
        if !cfg.homing {
            let has_visible_text = self.state.layers.values().any(|layer| {
                !layer.text_hidden && layer.text_buffer.iter().any(|g| g.character != "\n")
            });
            return has_visible_text.then_some(ClickWaitIconPlacement {
                layer_id,
                left: 0.0,
                top: 0.0,
                homing: false,
            });
        }

        let lid = self
            .state
            .active_layer
            .as_deref()
            .unwrap_or(DEFAULT_MESSAGE_LAYER);
        let ly = self.state.layers.get(lid)?;
        let sz = ly.font.size.unwrap_or(DEFAULT_FONT_SIZE);
        let (body_height, default_ascent) = scaled(&self.font, PxScale::from(sz))
            .map(|sf| (sf.height(), sf.ascent()))
            .unwrap_or((sz, sz * 0.8));
        let metrics = text_line_metrics(&ly.font, body_height);
        let lw = if ly.width > 0.0 { ly.width } else { f32::MAX };
        // 与 build_text_commands 走同一套排版，保证图标位置与实际换行一致
        let laid = layout_message_layer(
            &ly.text_buffer,
            lw,
            &self.state.layout,
            &ly.keep_ranges(),
            TextAlignment::from(ly.font.align.as_deref().unwrap_or("left")),
        );
        let line_layouts =
            compute_line_layouts(&ly.text_buffer, &laid, metrics, default_ascent);
        // 最后一个非换行且未因 overflow="1" 被裁掉的字形：图标摆在它的右端
        let (idx, last) = ly.text_buffer.iter().enumerate().rev().find(|(i, g)| {
            let line = laid[*i].line;
            g.character != "\n" && !line_overflows_box(ly, line_layouts[line], line)
        })?;
        let pos = laid[idx];
        let line_layout = line_layouts[pos.line];
        Some(ClickWaitIconPlacement {
            layer_id,
            left: ly.left + pos.x + last.advance_x + dx,
            top: ly.top + line_layout.y + line_layout.body_top + dy,
            homing: cfg.homing,
        })
    }

    fn push_text(&mut self, content: &str, _inline: bool) {
        // 再现记录先于光栅化：即使字体尚未加载，本页的逻辑文本流
        // （get_message_tags / backlog 入库）也必须完整。
        self.state
            .active_layer_mut()
            .page_tags
            .push(BacklogTag::Text(content.to_string()));

        let (sz, font) = {
            let layer = self.state.active_layer_mut();
            (
                layer.font.size.unwrap_or(DEFAULT_FONT_SIZE),
                layer.font.clone(),
            )
        };
        let glyphs: Vec<GlyphInfo> = content
            .chars()
            .filter_map(|c| {
                let (mut g, body_height, ascent) = self.rasterize_glyph(c, sz)?;
                let has_ink = g.atlas_w > 0.0 && g.atlas_h > 0.0;
                g.advance_x = (g.advance_x + glyph_advance_extra(&font, has_ink)).max(0.0);
                g.style = Some(body_glyph_style(&font, sz, body_height, ascent));
                Some(g)
            })
            .collect();
        if glyphs.is_empty() {
            return;
        }

        let layer = self.state.active_layer_mut();
        let was_empty = layer.text_buffer.is_empty();
        if was_empty {
            layer.reveal_pending = true;
            layer.reveal_clock_ms = 0;
            layer.reveal_index = 0;
        } else {
            // Appending text to a layer whose earlier prefix already finished revealing
            // must re-arm reveal_pending without resetting reveal_index/reveal_clock_ms,
            // otherwise appended glyphs never reveal and is_reveal_complete() stays false.
            layer.reveal_pending = true;
        }
        layer.text_buffer.extend(glyphs);
    }

    fn push_text_tracked(&mut self, content: &str, inline: bool) -> Option<TextSpanToken> {
        let (layer_id, generation, start, page_tag_index, font_size, font_face) = {
            let layer = self.state.active_layer_mut();
            (
                layer.id.clone(),
                layer.generation,
                layer.text_buffer.len(),
                layer.page_tags.len(),
                layer.font.size.unwrap_or(DEFAULT_FONT_SIZE),
                layer.font.face.clone(),
            )
        };
        self.push_text(content, inline);
        let end = self.state.layers.get(&layer_id)?.text_buffer.len();
        Some(TextSpanToken {
            layer_id,
            generation,
            start,
            end,
            page_tag_index,
            font_size,
            font_face,
        })
    }

    fn replace_text_span(&mut self, span: &TextSpanToken, content: &str) -> Option<isize> {
        let Some((font, existing_style)) = self.state.layers.get(&span.layer_id).and_then(|layer| {
            (layer.generation == span.generation
                && span.start <= span.end
                && span.end <= layer.text_buffer.len()
                && layer.font.face == span.font_face)
                .then(|| {
                    let style = (span.start < span.end)
                        .then(|| layer.text_buffer[span.start].style)
                        .flatten();
                    (layer.font.clone(), style)
                })
        }) else {
            return None;
        };

        let glyphs: Vec<GlyphInfo> = content
            .chars()
            .filter_map(|c| {
                let (mut g, body_height, ascent) = self.rasterize_glyph(c, span.font_size)?;
                let has_ink = g.atlas_w > 0.0 && g.atlas_h > 0.0;
                let style = match existing_style {
                    Some(mut s) => {
                        s.ascent = ascent;
                        s
                    }
                    None => body_glyph_style(&font, span.font_size, body_height, ascent),
                };
                let kerning = font.kerning.filter(|v| v.is_finite()).unwrap_or(0.0);
                let deco = if has_ink {
                    style.outline_size * 2.0 + style.shadow_size
                } else {
                    0.0
                };
                g.advance_x = (g.advance_x + deco + kerning).max(0.0);
                g.style = Some(style);
                Some(g)
            })
            .collect();
        let layer = self.state.layers.get_mut(&span.layer_id)?;
        replace_layer_span(layer, span, glyphs, content)
    }

    fn push_line_break(&mut self) {
        // rt 标签 omitblankline：若最后一行为空行（缓冲为空或上一个字形已是换行）
        // 则跳过本次换行，防止意外空行。解释器尚未透传该参数，先内置默认行为 1。
        let omit = self.state.layout.rt_omit_blank_line;
        let layer = self.state.active_layer_mut();
        if omit && layer.text_buffer.last().is_none_or(|g| g.character == "\n") {
            return;
        }
        let sz = layer.font.size.unwrap_or(DEFAULT_FONT_SIZE);
        let scale = PxScale::from(sz);
        // 未加载字体时以字号近似行高，换行字形不依赖光栅化
        let (line_height, ascent) = scaled(&self.font, scale)
            .map(|sf| (sf.height(), sf.ascent()))
            .unwrap_or((sz, sz * 0.8));
        let style = body_glyph_style(&layer.font, sz, line_height, ascent);
        // 再现记录：只记实际生效的换行（被 omitblankline 省略的重放时同样省略）
        layer.page_tags.push(BacklogTag::LineBreak);
        layer.text_buffer.push(GlyphInfo {
            character: "\n".into(),
            texture_id: TextureId(0),
            atlas_x: 0.0,
            atlas_y: 0.0,
            atlas_w: 0.0,
            atlas_h: 0.0,
            offset_x: 0.0,
            offset_y: line_height,
            width: 0.0,
            height: 0.0,
            advance_x: 0.0,
            style: Some(style),
        });
    }

    fn push_page_break(&mut self, bl: Option<i32>) {
        let lid = self.state.active_layer.clone().unwrap_or_default();
        if let Some(l) = self.state.layers.get_mut(&lid) {
            // rp 的 backlog 参数：1 入库 / 0 不入库（均无视 writebacklog），
            // 缺省按 writebacklog 的 mode。入库判定与页装配在 Backlog 内完成
            // （allow=0、无文本、includefont 过滤、页数上限都在 push_page 里）。
            if self.state.backlog.should_store(bl) {
                let page = BacklogPage {
                    page_font: Some(l.page_font.clone()),
                    tags: std::mem::take(&mut l.page_tags),
                };
                self.state.backlog.push_page(page);
            }
            // 换页清缓冲，同时清 link/ruby 区间与页内标签，
            // 并以当前字体重置页首快照
            l.clear_page();
            l.reveal_index = 0;
            l.reveal_pending = false;
            l.reveal_clock_ms = 0;
        }
    }

    // ── ruby / link ──

    fn ruby_start(&mut self, text: &str) {
        let l = self.state.active_layer_mut();
        l.open_ruby = Some((l.text_buffer.len(), text.to_string()));
        l.page_tags.push(BacklogTag::RubyStart(text.to_string()));
    }

    fn ruby_end(&mut self) {
        let (start, text, ruby_sz, font) = {
            let l = self.state.active_layer_mut();
            let Some((start, text)) = l.open_ruby.take() else {
                return;
            };
            l.page_tags.push(BacklogTag::RubyEnd);
            // rubysize 缺省：文档未给缺省值，按 Artemis 惯例取正文字号的一半
            let base_sz = l.font.size.unwrap_or(DEFAULT_FONT_SIZE);
            (
                start,
                text,
                l.font.ruby_size.unwrap_or(base_sz * 0.5),
                l.font.clone(),
            )
        };
        // 注音字形按 rubysize 光栅化（与正文共用 atlas）
        let glyphs: Vec<GlyphInfo> = text
            .chars()
            .filter_map(|c| {
                let (mut g, _, ascent) = self.rasterize_glyph(c, ruby_sz)?;
                let has_ink = g.atlas_w > 0.0 && g.atlas_h > 0.0;
                g.advance_x = (g.advance_x + ruby_advance_extra(&font, has_ink)).max(0.0);
                g.style = Some(ruby_glyph_style(&font, ruby_sz, ascent));
                Some(g)
            })
            .collect();
        let l = self.state.active_layer_mut();
        let end = l.text_buffer.len();
        if end > start {
            l.rubies.push(RubyRange {
                start,
                end,
                text,
                size: ruby_sz,
                glyphs,
            });
        }
    }

    fn link_start(
        &mut self,
        file: Option<&str>,
        label: Option<&str>,
        link_type: i32,
        color: Option<&str>,
        shadow_color: Option<&str>,
        outline_color: Option<&str>,
    ) {
        let l = self.state.active_layer_mut();
        let start = l.text_buffer.len();
        // 链接本身不进再现标签序列（历史页里的链接不需要可点击），
        // 链接内的正文照常由 push_text 记录。
        l.links.push(LinkRange {
            start,
            end: None,
            file: file.map(str::to_string),
            label: label.map(str::to_string),
            link_type,
            color: color.map(str::to_string),
            shadow_color: shadow_color.map(str::to_string),
            outline_color: outline_color.map(str::to_string),
            hovered: false,
        });
    }

    fn link_end(&mut self) {
        let l = self.state.active_layer_mut();
        let len = l.text_buffer.len();
        if let Some(link) = l.links.iter_mut().rev().find(|k| k.end.is_none()) {
            link.end = Some(len);
        }
    }

    fn set_links_enabled(&mut self, enabled: bool) {
        self.state.links_enabled = enabled;
        if !enabled {
            // linkdisable：不可点击也不强调 → 清掉所有 hover 状态
            for layer in self.state.layers.values_mut() {
                for link in &mut layer.links {
                    link.hovered = false;
                }
            }
        }
    }

    fn link_hit_areas(&self) -> Vec<LinkHitArea> {
        if !self.state.links_enabled {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (lid, ly) in &self.state.layers {
            if ly.links.is_empty() || ly.text_buffer.is_empty() {
                continue;
            }
            let sz = ly.font.size.unwrap_or(DEFAULT_FONT_SIZE);
            // 未加载字体时以字号近似行高（与 push_line_break 的近似一致）
            let (body_height, default_ascent) = scaled(&self.font, PxScale::from(sz))
                .map(|sf| (sf.height(), sf.ascent()))
                .unwrap_or((sz, sz * 0.8));
            let metrics = text_line_metrics(&ly.font, body_height);
            let lw = if ly.width > 0.0 { ly.width } else { f32::MAX };
            let laid = layout_message_layer(
                &ly.text_buffer,
                lw,
                &self.state.layout,
                &ly.keep_ranges(),
                TextAlignment::from(ly.font.align.as_deref().unwrap_or("left")),
            );
            let line_layouts =
                compute_line_layouts(&ly.text_buffer, &laid, metrics, default_ascent);
            for (idx, link) in ly.links.iter().enumerate() {
                let end = link.end_or(ly.text_buffer.len());
                for (line, x0, x1) in link_line_spans(&ly.text_buffer, &laid, link.start, end) {
                    let line_layout = line_layouts[line];
                    if line_overflows_box(ly, line_layout, line) {
                        continue;
                    }
                    out.push(LinkHitArea {
                        layer_id: lid.clone(),
                        link_index: idx,
                        left: ly.left + x0,
                        top: ly.top + line_layout.y + line_layout.body_top,
                        width: x1 - x0,
                        height: line_layout.line_height,
                        file: link.file.clone(),
                        label: link.label.clone(),
                    });
                }
            }
        }
        out
    }

    fn update_link_hover(&mut self, x: f32, y: f32) -> bool {
        let areas = self.link_hit_areas(); // 禁用时为空 → hover 全灭
        let mut changed = false;
        for (lid, ly) in self.state.layers.iter_mut() {
            for (idx, link) in ly.links.iter_mut().enumerate() {
                let hovered = areas
                    .iter()
                    .any(|a| a.layer_id == *lid && a.link_index == idx && a.contains(x, y));
                if link.hovered != hovered {
                    link.hovered = hovered;
                    changed = true;
                }
            }
        }
        changed
    }

    fn active_layer_text_metrics(&self) -> Option<(f32, f32, f32)> {
        let id = self.state.active_layer.as_deref()?;
        let ly = self.state.layers.get(id)?;
        if ly.text_buffer.is_empty() {
            return Some((0.0, 0.0, 0.0));
        }
        let sz = ly.font.size.unwrap_or(DEFAULT_FONT_SIZE);
        let (body_height, default_ascent) = scaled(&self.font, PxScale::from(sz))
            .map(|sf| (sf.height(), sf.ascent()))
            .unwrap_or((sz, sz * 0.8));
        let metrics = text_line_metrics(&ly.font, body_height);
        let lw = if ly.width > 0.0 { ly.width } else { f32::MAX };
        let laid = layout_message_layer(
            &ly.text_buffer,
            lw,
            &self.state.layout,
            &ly.keep_ranges(),
            TextAlignment::from(ly.font.align.as_deref().unwrap_or("left")),
        );
        let line_layouts =
            compute_line_layouts(&ly.text_buffer, &laid, metrics, default_ascent);

        let mut overall_width = 0.0f32;
        let mut last_line = 0usize;
        let mut last_line_width = 0.0f32;
        for (i, pos) in laid.iter().enumerate() {
            // 字形右边缘（换行符 advance 为 0，不影响宽度）。
            let right = pos.x + ly.text_buffer[i].advance_x;
            overall_width = overall_width.max(right);
            if pos.line > last_line {
                last_line = pos.line;
                last_line_width = 0.0;
            }
            if pos.line == last_line {
                last_line_width = last_line_width.max(right);
            }
        }
        let total_height = line_layouts
            .get(last_line)
            .map(|l| l.y + l.line_height)
            .unwrap_or(metrics.line_height);
        Some((overall_width, total_height, last_line_width))
    }

    fn active_layer_indent_nest(&self) -> usize {
        let Some(id) = self.state.active_layer.as_deref() else {
            return 0;
        };
        let Some(ly) = self.state.layers.get(id) else {
            return 0;
        };
        if !ly.text_buffer.is_empty() {
            let lw = if ly.width > 0.0 { ly.width } else { f32::MAX };
            return layout_glyphs_with_indent_nest(
                &ly.text_buffer,
                lw,
                &self.state.layout,
                &ly.keep_ranges(),
            )
            .1;
        }
        // Fallback when no font is loaded yet: compute indent nesting from logical page text.
        let cfg = &self.state.layout;
        let mut indent_stack: Vec<char> = Vec::new();
        let mut chars_in_line = 0usize;
        for tag in &ly.page_tags {
            match tag {
                BacklogTag::LineBreak => {
                    chars_in_line = 0;
                }
                BacklogTag::Text(text) => {
                    for c in text.chars() {
                        if c == '\n' {
                            chars_in_line = 0;
                            continue;
                        }
                        if let Some(close) = cfg.indent_close_for(c) {
                            let within_range =
                                cfg.indent_range.is_none_or(|r| chars_in_line < r);
                            if within_range && (indent_stack.is_empty() || cfg.indent_nest) {
                                indent_stack.push(close);
                            }
                        } else if indent_stack.last().copied() == Some(c) {
                            indent_stack.pop();
                        }
                        chars_in_line += 1;
                    }
                }
                _ => {}
            }
        }
        indent_stack.len()
    }

    fn build_text_commands(
        &mut self,
        p: &mut dyn TextureProvider,
    ) -> HashMap<String, Vec<DrawCommand>> {
        if self
            .state
            .layers
            .values()
            .all(|layer| layer.text_buffer.is_empty())
        {
            return HashMap::new();
        }
        // link type=0 hover 需要白色方形板：必须在 flush 之前写入 atlas，
        // 否则当帧分配的白块要到下一帧才被上传。
        let links_enabled = self.state.links_enabled;
        let any_type0_hover = links_enabled
            && self
                .state
                .layers
                .values()
                .any(|l| l.links.iter().any(|k| k.hovered && k.link_type == 0));
        if any_type0_hover {
            self.ensure_white_patch();
        }
        // 在 flush 之前为所有带描边的可见正文/注音字形生成并缓存圆形抗锯齿描边，
        // 确保新建描边槽位当帧立即上传至 GPU。
        let pending_outlines: Vec<(GlyphInfo, f32)> = self
            .state
            .layers
            .values()
            .flat_map(|ly| {
                let default_body_os = font_outline_size(&ly.font);
                let default_ruby_os = font_ruby_outline_size(&ly.font);
                let mut reqs = Vec::new();
                for g in &ly.text_buffer {
                    let os = g.style.map_or(default_body_os, |s| s.outline_size);
                    if os > 0.0 && g.character != "\n" && g.atlas_w > 0.0 && g.atlas_h > 0.0 {
                        reqs.push((g.clone(), os));
                    }
                }
                for r in &ly.rubies {
                    for g in &r.glyphs {
                        let os = g.style.map_or(default_ruby_os, |s| s.outline_size);
                        if os > 0.0 && g.atlas_w > 0.0 && g.atlas_h > 0.0 {
                            reqs.push((g.clone(), os));
                        }
                    }
                }
                reqs
            })
            .collect();
        for (g, os) in pending_outlines {
            let _ = self.ensure_glyph_outline(&g, os);
        }
        let textures: Vec<Option<(TextureId, TextureInfo)>> = self
            .atlases
            .iter_mut()
            .map(|atlas| atlas.flush(p))
            .collect();
        if textures.iter().all(Option::is_none) {
            crate::core_warn!("文本 atlas 纹理不可用，本帧文本不绘制");
            return HashMap::new();
        }
        let mut out: HashMap<String, Vec<DrawCommand>> = HashMap::new();

        for (lid, ly) in &self.state.layers {
            if ly.text_buffer.is_empty() {
                continue;
            }

            // fixed_count: 无 scetween 全量; 有 scetween 按 reveal_index
            let visible_count = if !ly.scetween.is_empty() {
                ly.reveal_index.min(ly.text_buffer.len())
            } else {
                ly.text_buffer.len()
            };
            let scethweens = &ly.scetween;
            let text_hidden = ly.text_hidden;

            let sz = ly.font.size.unwrap_or(DEFAULT_FONT_SIZE);
            let scale = PxScale::from(sz);
            let sf = scaled(&self.font, scale);
            let sf = match sf {
                Some(s) => s,
                None => continue,
            };
            let metrics = text_line_metrics(&ly.font, sf.height());
            let default_ascent = sf.ascent();
            let lw = if ly.width > 0.0 { ly.width } else { f32::MAX };

            let color = ly.font.color.as_deref().map(parse).unwrap_or([1.0; 3]);
            let oc = ly
                .font
                .outline_color
                .as_deref()
                .map(parse)
                .unwrap_or([0.0, 0.0, 0.0]);
            let shadow_c = ly
                .font
                .shadow_color
                .as_deref()
                .map(parse)
                .unwrap_or([0.0, 0.0, 0.0]);
            let outline_size = font_outline_size(&ly.font);
            let shadow_size = font_shadow_size(&ly.font);
            let ruby_outline_size = font_ruby_outline_size(&ly.font);
            let ruby_shadow_size = font_ruby_shadow_size(&ly.font);
            let page_alpha = ly.font.entire_alpha.unwrap_or(255) as f32 / 255.0;
            let page_transform = message_page_transform(ly);

            // 统一走排版函数：禁则 / wordparts / 缩进 / 注音不可拆行都在这里生效
            let keep_ranges = ly.keep_ranges();
            let laid = layout_message_layer(
                &ly.text_buffer,
                lw,
                &self.state.layout,
                &keep_ranges,
                TextAlignment::from(ly.font.align.as_deref().unwrap_or("left")),
            );
            let line_layouts =
                compute_line_layouts(&ly.text_buffer, &laid, metrics, default_ascent);
            // randomdelay：字符按随机顺序揭示。取相关配置里的随机顺序表，
            // 字符 i 可见当且仅当它的随机槽位 < 已揭示数量
            let random_order = scethweens
                .iter()
                .filter(|c| c.mode.is_entrance() != text_hidden)
                .find_map(|c| c.random_order.as_ref());

            // 按 阴影 -> 描边 -> 正文 三层分桶，避免相邻字符的描边/阴影覆盖前一字符的填充笔画。
            let mut shadows = Vec::new();
            let mut outlines = Vec::new();
            let mut fills = Vec::new();

            for (i, g) in ly.text_buffer.iter().enumerate() {
                let reveal_slot = random_order
                    .and_then(|order| order.get(i).copied())
                    .unwrap_or(i);
                if reveal_slot >= visible_count {
                    // 尚未揭示的字符：跳过
                    continue;
                }

                let line = laid[i].line;
                let line_layout = line_layouts[line];
                if g.character == "\n" || line_overflows_box(ly, line_layout, line) {
                    continue;
                }

                let (
                    mut g_color,
                    mut g_outline_c,
                    mut g_shadow_c,
                    g_outline_size,
                    g_shadow_size,
                    g_ascent,
                ) = match g.style {
                    Some(s) => (
                        s.color,
                        s.outline_color,
                        s.shadow_color,
                        s.outline_size,
                        s.shadow_size,
                        s.ascent,
                    ),
                    None => (
                        color,
                        oc,
                        shadow_c,
                        outline_size,
                        shadow_size,
                        default_ascent,
                    ),
                };

                // 描边向外扩展 outline_size，将填充起点右移 outline_size 使描边左缘贴齐排版格。
                let baseline_shift = (line_layout.max_ascent - g_ascent).max(0.0);
                let fx = ly.left + laid[i].x + g.offset_x + g_outline_size;
                let fy = ly.top + line_layout.y + line_layout.body_top + baseline_shift + g.offset_y;

                // 计算每字符的 scetween 动画偏移
                let anim_offset =
                    scetween_char_offset(scethweens, i, ly.reveal_clock_ms, text_hidden);

                // link type=1 hover 强调：更改该区间文字/阴影/轮廓颜色
                // （各颜色缺省 0x000000，见 link 标签文档）
                if links_enabled
                    && let Some(link) = ly.links.iter().find(|k| {
                        k.hovered && k.link_type == 1 && k.contains_index(i, ly.text_buffer.len())
                    })
                {
                    let black = [0.0, 0.0, 0.0];
                    g_color = link.color.as_deref().map(parse).unwrap_or(black);
                    g_shadow_c = link.shadow_color.as_deref().map(parse).unwrap_or(black);
                    g_outline_c = link.outline_color.as_deref().map(parse).unwrap_or(black);
                }

                if g.atlas_w > 0.0 && g.atlas_h > 0.0 {
                    let Some((tex, _)) = textures.get(g.texture_id.0 as usize).copied().flatten()
                    else {
                        continue;
                    };
                    let clip = ClipRect {
                        uv_offset: [g.atlas_x / ATLAS_SZ as f32, g.atlas_y / ATLAS_SZ as f32],
                        uv_scale: [g.atlas_w / ATLAS_SZ as f32, g.atlas_h / ATLAS_SZ as f32],
                        quad_size: [g.width, g.height],
                    };

                    // 带 scetween 动画偏移的位置
                    let pos_x = fx + anim_offset.0;
                    let pos_y = fy + anim_offset.1;
                    // 每字符缩放
                    let char_scale_x = anim_offset.2;
                    let char_scale_y = anim_offset.3;
                    let char_rotate = anim_offset.4;
                    let char_alpha = anim_offset.5;
                    let opacity = char_alpha * page_alpha;

                    let base_transform = char_quad_transform(
                        pos_x,
                        pos_y,
                        g.width,
                        g.height,
                        char_scale_x,
                        char_scale_y,
                        char_rotate,
                    );

                    let outline_slot = if g_outline_size > 0.0 {
                        outline_cache_key(g, g_outline_size)
                            .and_then(|key| self.outline_cache.get(&key).copied())
                            .and_then(|slot| {
                                textures
                                    .get(slot.page)
                                    .copied()
                                    .flatten()
                                    .map(|(otex, _)| (slot, otex))
                            })
                    } else {
                        None
                    };

                    if g_shadow_size > 0.0 {
                        if let Some((slot, otex)) = outline_slot {
                            // 带描边时阴影投射描边外轮廓（与 Artemis 原版一致），
                            // 否则未描边阴影会被同方向描边完全遮挡。
                            let ow = g.width + slot.pad_logical_x * 2.0;
                            let oh = g.height + slot.pad_logical_y * 2.0;
                            shadows.push(DrawCommand {
                                texture: otex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * char_quad_transform(
                                        pos_x - slot.pad_logical_x + g_shadow_size,
                                        pos_y - slot.pad_logical_y + g_shadow_size,
                                        ow,
                                        oh,
                                        char_scale_x,
                                        char_scale_y,
                                        char_rotate,
                                    ),
                                opacity,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: g_shadow_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: ClipRect {
                                    uv_offset: [
                                        slot.atlas_x as f32 / ATLAS_SZ as f32,
                                        slot.atlas_y as f32 / ATLAS_SZ as f32,
                                    ],
                                    uv_scale: [
                                        slot.atlas_w as f32 / ATLAS_SZ as f32,
                                        slot.atlas_h as f32 / ATLAS_SZ as f32,
                                    ],
                                    quad_size: [ow, oh],
                                },
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        } else {
                            shadows.push(DrawCommand {
                                texture: tex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * char_quad_transform(
                                        pos_x + g_shadow_size,
                                        pos_y + g_shadow_size,
                                        g.width,
                                        g.height,
                                        char_scale_x,
                                        char_scale_y,
                                        char_rotate,
                                    ),
                                opacity,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: g_shadow_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: clip.clone(),
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        }
                    }

                    if g_outline_size > 0.0 {
                        if let Some((slot, otex)) = outline_slot {
                            let ow = g.width + slot.pad_logical_x * 2.0;
                            let oh = g.height + slot.pad_logical_y * 2.0;
                            outlines.push(DrawCommand {
                                texture: otex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * char_quad_transform(
                                        pos_x - slot.pad_logical_x,
                                        pos_y - slot.pad_logical_y,
                                        ow,
                                        oh,
                                        char_scale_x,
                                        char_scale_y,
                                        char_rotate,
                                    ),
                                opacity,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: g_outline_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: ClipRect {
                                    uv_offset: [
                                        slot.atlas_x as f32 / ATLAS_SZ as f32,
                                        slot.atlas_y as f32 / ATLAS_SZ as f32,
                                    ],
                                    uv_scale: [
                                        slot.atlas_w as f32 / ATLAS_SZ as f32,
                                        slot.atlas_h as f32 / ATLAS_SZ as f32,
                                    ],
                                    quad_size: [ow, oh],
                                },
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        } else {
                            for &(ox, oy) in &OUTLINE_FALLBACK_OFFSETS {
                                outlines.push(DrawCommand {
                                    texture: tex,
                                    size: TextureInfo {
                                        width: ATLAS_SZ,
                                        height: ATLAS_SZ,
                                    },
                                    transform: page_transform
                                        * char_quad_transform(
                                            pos_x + ox * g_outline_size,
                                            pos_y + oy * g_outline_size,
                                            g.width,
                                            g.height,
                                            char_scale_x,
                                            char_scale_y,
                                            char_rotate,
                                        ),
                                    opacity,
                                    blend: BlendMode::Alpha,
                                    color: ColorFilter {
                                        multiply: g_outline_c,
                                        grayscale: false,
                                        negative: false,
                                    },
                                    clip: clip.clone(),
                                    clip_bounds: None,
                                    shader: None,
                                    mesh: None,
                                    stencil: None,
                                    native_emote: None,
                                });
                            }
                        }
                    }

                    fills.push(DrawCommand {
                        texture: tex,
                        size: TextureInfo {
                            width: ATLAS_SZ,
                            height: ATLAS_SZ,
                        },
                        transform: page_transform * base_transform,
                        opacity,
                        blend: BlendMode::Alpha,
                        color: ColorFilter {
                            multiply: g_color,
                            grayscale: false,
                            negative: false,
                        },
                        clip,
                        clip_bounds: None,
                        shader: None,
                        mesh: None,
                        stencil: None,
                        native_emote: None,
                    });
                }
            }

            // ── 注音（ruby）绘制：居中排在正文区间上方，同样遵循阴影→描边→填充顺序 ──
            let mut ruby_shadows = Vec::new();
            let mut ruby_outlines = Vec::new();
            let mut ruby_fills = Vec::new();
            for r in &ly.rubies {
                if r.glyphs.is_empty() || r.end > laid.len() || r.start >= r.end {
                    continue;
                }
                // 揭示门槛：正文区间首字符揭示后注音整体出现
                let first_slot = random_order
                    .and_then(|order| order.get(r.start).copied())
                    .unwrap_or(r.start);
                if first_slot >= visible_count {
                    continue;
                }
                // 注音区间不可拆行（keep_ranges），因此整段在同一行
                let line = laid[r.start].line;
                let line_layout = line_layouts[line];
                if line_overflows_box(ly, line_layout, line) {
                    continue;
                }
                let base_x0 = laid[r.start].x;
                let last = r.end - 1;
                let base_x1 = laid[last].x + ly.text_buffer[last].advance_x;
                let advances: Vec<f32> = r.glyphs.iter().map(|g| g.advance_x).collect();
                let rk = ly.font.ruby_kerning.unwrap_or(0.0);
                let xs = ruby_positions(base_x0, base_x1, &advances, rk);
                let ruby_top = ly.top + line_layout.y + line_layout.ruby_top;
                for (g, gx) in r.glyphs.iter().zip(&xs) {
                    if g.atlas_w <= 0.0 || g.atlas_h <= 0.0 {
                        continue;
                    }
                    let Some((tex, _)) = textures.get(g.texture_id.0 as usize).copied().flatten()
                    else {
                        continue;
                    };
                    let (r_color, r_outline_c, r_shadow_c, r_outline_size, r_shadow_size) =
                        match g.style {
                            Some(s) => (
                                s.color,
                                s.outline_color,
                                s.shadow_color,
                                s.outline_size,
                                s.shadow_size,
                            ),
                            None => (
                                color,
                                oc,
                                shadow_c,
                                ruby_outline_size,
                                ruby_shadow_size,
                            ),
                        };
                    let rx_pos = ly.left + gx + g.offset_x + r_outline_size;
                    let ry_pos = ruby_top + g.offset_y + r_outline_size;
                    let clip = ClipRect {
                        uv_offset: [g.atlas_x / ATLAS_SZ as f32, g.atlas_y / ATLAS_SZ as f32],
                        uv_scale: [g.atlas_w / ATLAS_SZ as f32, g.atlas_h / ATLAS_SZ as f32],
                        quad_size: [g.width, g.height],
                    };
                    let outline_slot = if r_outline_size > 0.0 {
                        outline_cache_key(g, r_outline_size)
                            .and_then(|key| self.outline_cache.get(&key).copied())
                            .and_then(|slot| {
                                textures
                                    .get(slot.page)
                                    .copied()
                                    .flatten()
                                    .map(|(otex, _)| (slot, otex))
                            })
                    } else {
                        None
                    };
                    if r_shadow_size > 0.0 {
                        if let Some((slot, otex)) = outline_slot {
                            let ow = g.width + slot.pad_logical_x * 2.0;
                            let oh = g.height + slot.pad_logical_y * 2.0;
                            ruby_shadows.push(DrawCommand {
                                texture: otex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * Affine2::from_translation(Vec2::new(
                                        rx_pos - slot.pad_logical_x + r_shadow_size,
                                        ry_pos - slot.pad_logical_y + r_shadow_size,
                                    )),
                                opacity: page_alpha,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: r_shadow_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: ClipRect {
                                    uv_offset: [
                                        slot.atlas_x as f32 / ATLAS_SZ as f32,
                                        slot.atlas_y as f32 / ATLAS_SZ as f32,
                                    ],
                                    uv_scale: [
                                        slot.atlas_w as f32 / ATLAS_SZ as f32,
                                        slot.atlas_h as f32 / ATLAS_SZ as f32,
                                    ],
                                    quad_size: [ow, oh],
                                },
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        } else {
                            ruby_shadows.push(DrawCommand {
                                texture: tex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * Affine2::from_translation(Vec2::new(
                                        rx_pos + r_shadow_size,
                                        ry_pos + r_shadow_size,
                                    )),
                                opacity: page_alpha,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: r_shadow_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: clip.clone(),
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        }
                    }
                    if r_outline_size > 0.0 {
                        if let Some((slot, otex)) = outline_slot {
                            let ow = g.width + slot.pad_logical_x * 2.0;
                            let oh = g.height + slot.pad_logical_y * 2.0;
                            ruby_outlines.push(DrawCommand {
                                texture: otex,
                                size: TextureInfo {
                                    width: ATLAS_SZ,
                                    height: ATLAS_SZ,
                                },
                                transform: page_transform
                                    * Affine2::from_translation(Vec2::new(
                                        rx_pos - slot.pad_logical_x,
                                        ry_pos - slot.pad_logical_y,
                                    )),
                                opacity: page_alpha,
                                blend: BlendMode::Alpha,
                                color: ColorFilter {
                                    multiply: r_outline_c,
                                    grayscale: false,
                                    negative: false,
                                },
                                clip: ClipRect {
                                    uv_offset: [
                                        slot.atlas_x as f32 / ATLAS_SZ as f32,
                                        slot.atlas_y as f32 / ATLAS_SZ as f32,
                                    ],
                                    uv_scale: [
                                        slot.atlas_w as f32 / ATLAS_SZ as f32,
                                        slot.atlas_h as f32 / ATLAS_SZ as f32,
                                    ],
                                    quad_size: [ow, oh],
                                },
                                clip_bounds: None,
                                shader: None,
                                mesh: None,
                                stencil: None,
                                native_emote: None,
                            });
                        } else {
                            for &(ox, oy) in &OUTLINE_FALLBACK_OFFSETS {
                                ruby_outlines.push(DrawCommand {
                                    texture: tex,
                                    size: TextureInfo {
                                        width: ATLAS_SZ,
                                        height: ATLAS_SZ,
                                    },
                                    transform: page_transform
                                        * Affine2::from_translation(Vec2::new(
                                            rx_pos + ox * r_outline_size,
                                            ry_pos + oy * r_outline_size,
                                        )),
                                    opacity: page_alpha,
                                    blend: BlendMode::Alpha,
                                    color: ColorFilter {
                                        multiply: r_outline_c,
                                        grayscale: false,
                                        negative: false,
                                    },
                                    clip: clip.clone(),
                                    clip_bounds: None,
                                    shader: None,
                                    mesh: None,
                                    stencil: None,
                                    native_emote: None,
                                });
                            }
                        }
                    }
                    ruby_fills.push(DrawCommand {
                        texture: tex,
                        size: TextureInfo {
                            width: ATLAS_SZ,
                            height: ATLAS_SZ,
                        },
                        transform: page_transform
                            * Affine2::from_translation(Vec2::new(rx_pos, ry_pos)),
                        opacity: page_alpha,
                        blend: BlendMode::Alpha,
                        color: ColorFilter {
                            multiply: r_color,
                            grayscale: false,
                            negative: false,
                        },
                        clip,
                        clip_bounds: None,
                        shader: None,
                        mesh: None,
                        stencil: None,
                        native_emote: None,
                    });
                }
            }

            let mut v = Vec::with_capacity(
                shadows.len()
                    + outlines.len()
                    + fills.len()
                    + ruby_shadows.len()
                    + ruby_outlines.len()
                    + ruby_fills.len(),
            );
            v.extend(shadows);
            v.extend(outlines);
            v.extend(fills);
            v.extend(ruby_shadows);
            v.extend(ruby_outlines);
            v.extend(ruby_fills);

            // ── link type=0 hover 强调：白色方形板加法合成叠加 ──
            if links_enabled
                && let Some((page, wx, wy)) = self.white_patch
                && let Some((tex, _)) = textures.get(page).copied().flatten()
            {
                for link in ly.links.iter().filter(|k| k.hovered && k.link_type == 0) {
                    let end = link.end_or(ly.text_buffer.len());
                    for (line, x0, x1) in link_line_spans(&ly.text_buffer, &laid, link.start, end)
                    {
                        let line_layout = line_layouts[line];
                        if line_overflows_box(ly, line_layout, line) {
                            continue;
                        }
                        v.push(DrawCommand {
                            texture: tex,
                            size: TextureInfo {
                                width: ATLAS_SZ,
                                height: ATLAS_SZ,
                            },
                            transform: page_transform
                                * Affine2::from_translation(Vec2::new(
                                    ly.left + x0,
                                    ly.top + line_layout.y + line_layout.body_top,
                                )),
                            // 文档为"渐变叠加"；这里先以固定半透明近似，
                            // 呼吸式渐变需要接入帧时钟后再补
                            opacity: 0.5 * page_alpha,
                            blend: BlendMode::Add,
                            color: ColorFilter {
                                multiply: [1.0, 1.0, 1.0],
                                grayscale: false,
                                negative: false,
                            },
                            clip: ClipRect {
                                // 采样 atlas 白块中心 1px，拉伸成整块矩形
                                uv_offset: [
                                    wx as f32 / ATLAS_SZ as f32,
                                    wy as f32 / ATLAS_SZ as f32,
                                ],
                                uv_scale: [1.0 / ATLAS_SZ as f32, 1.0 / ATLAS_SZ as f32],
                                quad_size: [x1 - x0, line_layout.line_height],
                            },
                            clip_bounds: None,
                            shader: None,
                            mesh: None,
                            stencil: None,
                            native_emote: None,
                        });
                    }
                }
            }

            if !v.is_empty() {
                out.insert(lid.clone(), v);
            }
        }
        out
    }

    // ── 逐字显示（Scetween） ──

    fn set_scetween(&mut self, config: ScetweenConfig) {
        let layer = self.state.active_layer_mut();
        match config.set_mode {
            crate::text::render::ScetweenSetMode::Init => {
                // init：替换同类型（同 ScetweenMode）的现有配置。
                // 如果层里已有 type=in 的配置，再来一个 type=in init，旧的被替换。
                // 不同类型（show/hide/in）互不影响，可同时存在。
                layer.scetween.retain(|c| c.mode != config.mode);
                layer.scetween.push(config);
            }
            crate::text::render::ScetweenSetMode::Add => {
                // add：追加配置，不替换现有的。
                layer.scetween.push(config);
            }
        }
        // Changing scetween on a layer whose current page is already revealed
        // must keep reveal_clock_ms past the new duration so already-shown
        // glyphs do not retroactively revert to start alpha/offset.
        if !layer.reveal_pending && !layer.text_buffer.is_empty() {
            let char_count = layer.text_buffer.len();
            let max_total: u64 = layer
                .scetween
                .iter()
                .filter(|c| c.mode.is_entrance() != layer.text_hidden)
                .map(|c| {
                    (char_count.saturating_sub(1) as u64)
                        .saturating_mul(c.delay_per_char)
                        .saturating_add(c.time_per_char)
                })
                .max()
                .unwrap_or(0);
            if layer.reveal_clock_ms < max_total {
                layer.reveal_clock_ms = max_total;
            }
        }
    }

    fn reset_reveal(&mut self) {
        let layer = self.state.active_layer_mut();
        layer.reveal_index = 0;
        layer.reveal_pending = true;
        layer.reveal_clock_ms = 0;
    }

    fn advance_reveal(&mut self, delta_ms: u64) {
        let lids: Vec<String> = self.state.layers.keys().cloned().collect();
        for lid in &lids {
            let layer = match self.state.layers.get_mut(lid) {
                Some(l) => l,
                None => continue,
            };
            if !layer.reveal_pending || layer.text_buffer.is_empty() {
                continue;
            }
            layer.reveal_clock_ms = layer.reveal_clock_ms.saturating_add(delta_ms);

            let char_count = layer.text_buffer.len();

            // randomdelay=1 的配置：按当前页字符数生成随机揭示顺序表
            // （字符下标 → 延迟槽位的置换）。文本追加后长度变化时重新生成。
            for cfg in layer.scetween.iter_mut() {
                if cfg.random_delay
                    && cfg
                        .random_order
                        .as_ref()
                        .is_none_or(|order| order.len() != char_count)
                {
                    cfg.random_order = Some(shuffled_order(char_count));
                }
            }

            // 无 scetween：立即全量
            if layer.scetween.is_empty() {
                layer.reveal_index = char_count;
                layer.reveal_pending = false;
                continue;
            }

            // 根据 text_hidden 选取相关配置：
            // - 未隐藏 → 入场配置驱动揭示（is_entrance=true）
            // - 已隐藏 → 退场配置驱动揭示（is_entrance=false）
            let relevant: Vec<&ScetweenConfig> = layer
                .scetween
                .iter()
                .filter(|c| c.mode.is_entrance() != layer.text_hidden)
                .collect();

            // 没有相关配置 → 立即全量
            if relevant.is_empty() {
                layer.reveal_index = char_count;
                layer.reveal_pending = false;
                continue;
            }

            // 用相关配置中"最长"的总时长决定揭示进度
            let max_delay = relevant.iter().map(|c| c.delay_per_char).max().unwrap_or(0);
            let max_total: u64 = relevant
                .iter()
                .map(|c| {
                    (char_count.saturating_sub(1) as u64)
                        .saturating_mul(c.delay_per_char)
                        .saturating_add(c.time_per_char)
                })
                .max()
                .unwrap_or(0);

            // delay=0 且 time=0：无动画，一次性全揭示
            if max_delay == 0 && max_total == 0 {
                layer.reveal_index = char_count;
                layer.reveal_pending = false;
                continue;
            }

            // delay=0：所有字符同时开始动画，reveal_index 直接置满
            if max_delay == 0 {
                layer.reveal_index = char_count;
                if layer.reveal_clock_ms >= max_total {
                    layer.reveal_pending = false;
                }
                continue;
            }

            // 有 delay：按时间逐步增加 reveal_index（只增不减）
            let chars_revealed = (layer.reveal_clock_ms / max_delay) as usize + 1;
            let new_index = chars_revealed.min(char_count);
            if new_index > layer.reveal_index {
                layer.reveal_index = new_index;
            }
            if layer.reveal_index >= char_count && layer.reveal_clock_ms >= max_total {
                layer.reveal_pending = false;
            }
        }
    }

    fn reveal_all(&mut self) {
        for (_lid, layer) in self.state.layers.iter_mut() {
            if layer.text_buffer.is_empty() {
                continue;
            }
            layer.reveal_index = layer.text_buffer.len();
            layer.reveal_pending = false;
            // Skip/click-to-reveal 必须把 scetween 时钟推到动画结束，
            // 否则 delay=0 & time>0 的场景里所有字符的 alpha 都还停在
            // 起始值（通常为 0），视觉上就是"只看到两三个字"或全透明。
            if !layer.scetween.is_empty() {
                let char_count = layer.text_buffer.len();
                // 用相关配置（入场 or 退场）中"最长"的总时长
                let max_total: u64 = layer
                    .scetween
                    .iter()
                    .filter(|c| c.mode.is_entrance() != layer.text_hidden)
                    .map(|c| {
                        (char_count.saturating_sub(1) as u64)
                            .saturating_mul(c.delay_per_char)
                            .saturating_add(c.time_per_char)
                    })
                    .max()
                    .unwrap_or(0);
                if layer.reveal_clock_ms < max_total {
                    layer.reveal_clock_ms = max_total;
                }
            }
        }
    }

    fn hide_text(&mut self) {
        let layer = self.state.active_layer_mut();
        layer.text_hidden = true;
        layer.reveal_index = 0;
        layer.reveal_clock_ms = 0;
        layer.reveal_pending = true;
    }

    fn show_text(&mut self) {
        let layer = self.state.active_layer_mut();
        layer.text_hidden = false;
        layer.reveal_index = 0;
        layer.reveal_clock_ms = 0;
        layer.reveal_pending = true;
    }

    fn is_reveal_complete(&self) -> bool {
        self.state.layers.values().all(|layer| {
            layer.text_buffer.is_empty()
                || (!layer.reveal_pending && layer.reveal_index >= layer.text_buffer.len())
        })
    }

    fn font_state(&self) -> &FontState {
        &self.state
    }
    fn font_state_mut(&mut self) -> &mut FontState {
        &mut self.state
    }
}

/// 构造整页文字变换。`left/top` 是消息页首字符的舞台坐标，而
/// `entireanchorx/y` 是相对该消息页原点的锚点坐标。
fn message_page_transform(layer: &MessageLayer) -> Affine2 {
    let font = &layer.font;
    let has_page_transform = font.entire_xscale.is_some()
        || font.entire_yscale.is_some()
        || font.entire_rotate.is_some()
        || font.entire_anchorx.is_some()
        || font.entire_anchory.is_some()
        || font.anchorcenter.is_some();
    if !has_page_transform {
        return Affine2::IDENTITY;
    }

    let anchor = if font.anchorcenter.unwrap_or(true) {
        Vec2::new(
            layer.left + layer.width.max(0.0) * 0.5,
            layer.top + layer.height.max(0.0) * 0.5,
        )
    } else {
        Vec2::new(
            layer.left + font.entire_anchorx.unwrap_or(0.0),
            layer.top + font.entire_anchory.unwrap_or(0.0),
        )
    };
    Affine2::from_translation(anchor)
        * Affine2::from_angle(font.entire_rotate.unwrap_or(0.0).to_radians())
        * Affine2::from_scale(Vec2::new(
            font.entire_xscale.unwrap_or(100.0) / 100.0,
            font.entire_yscale.unwrap_or(100.0) / 100.0,
        ))
        * Affine2::from_translation(-anchor)
}

#[cfg(test)]
mod tests {
    use super::{
        ATLAS_NAME, ATLAS_SZ, GlyphTextRenderer, align_layout, layout_glyphs, layout_message_layer,
        link_line_rects, message_page_transform, replace_layer_span, ruby_positions,
        scetween_char_offset, shuffled_order, text_line_metrics,
    };
    use crate::render_pipeline::draw::TextureId;
    use crate::text::backlog::BacklogTag;
    use crate::text::render::{
        FontDesc, GlyphInfo, LinkRange, MessageLayer, RubyRange, ScetweenConfig, TextAlignment,
        TextLayoutConfig, TextRenderer, TextSpanToken,
    };
    use std::collections::HashMap;

    #[test]
    fn entire_scale_keeps_page_origin_at_authored_left_top() {
        let mut layer = MessageLayer::new("adv".into());
        layer.left = 314.0;
        layer.top = 576.0;
        layer.font.entire_xscale = Some(66.0);
        layer.font.entire_yscale = Some(66.0);
        layer.font.anchorcenter = Some(false);

        let transform = message_page_transform(&layer);
        let origin = transform.transform_point2(glam::Vec2::new(layer.left, layer.top));
        let offset =
            transform.transform_point2(glam::Vec2::new(layer.left + 100.0, layer.top + 50.0));

        assert!(origin.abs_diff_eq(glam::Vec2::new(314.0, 576.0), 0.001));
        assert!(offset.abs_diff_eq(glam::Vec2::new(380.0, 609.0), 0.001));
    }

    #[test]
    fn entire_scale_defaults_to_page_center_anchor() {
        let mut layer = MessageLayer::new("adv".into());
        layer.left = 100.0;
        layer.top = 200.0;
        layer.width = 400.0;
        layer.height = 200.0;
        layer.font.entire_xscale = Some(50.0);
        layer.font.entire_yscale = Some(50.0);

        let center = glam::Vec2::new(300.0, 300.0);
        let transformed = message_page_transform(&layer).transform_point2(center);

        assert!(transformed.abs_diff_eq(center, 0.001));
    }

    /// 构造一个测试字形：宽度与步进均可指定。
    fn glyph(c: char, width: f32, advance: f32) -> GlyphInfo {
        GlyphInfo {
            character: c.to_string(),
            texture_id: TextureId(0),
            atlas_x: 0.0,
            atlas_y: 0.0,
            atlas_w: 0.0,
            atlas_h: 0.0,
            offset_x: 0.0,
            offset_y: 0.0,
            width,
            height: 0.0,
            advance_x: advance,
            style: None,
        }
    }

    /// 把字符串转成等宽字形序列（宽度/步进均为 10，换行符零宽）。
    fn glyphs(s: &str) -> Vec<GlyphInfo> {
        s.chars()
            .map(|c| {
                if c == '\n' {
                    glyph('\n', 0.0, 0.0)
                } else {
                    glyph(c, 10.0, 10.0)
                }
            })
            .collect()
    }

    #[test]
    fn full_glyph_atlas_allocates_and_retains_another_page() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.atlases[0].rows.push((0, ATLAS_SZ));
        renderer.atlases[0].cur.push(ATLAS_SZ);

        let (page, x, y) = renderer.alloc_atlas_region(4, 4).unwrap();

        assert_eq!((page, x, y), (1, 0, 0));
        assert_eq!(
            renderer.retained_texture_names(),
            vec![ATLAS_NAME.to_string(), format!("{ATLAS_NAME}/1")]
        );
    }

    #[test]
    fn empty_and_failed_atlas_uploads_never_request_game_assets() {
        use crate::render_pipeline::draw::{TextureInfo, TextureProvider};
        struct UploadOnly(bool);
        impl TextureProvider for UploadOnly {
            fn resolve(&mut self, name: &str) -> Option<(TextureId, TextureInfo)> {
                panic!("unexpected external resource lookup: {name}");
            }
            fn upload_rgba(
                &mut self,
                _: &str,
                width: u32,
                height: u32,
                _: &[u8],
            ) -> Option<(TextureId, TextureInfo)> {
                self.0
                    .then_some((TextureId(1), TextureInfo { width, height }))
            }
        }
        let mut renderer = GlyphTextRenderer::new();
        let mut provider = UploadOnly(false);
        assert!(renderer.build_text_commands(&mut provider).is_empty());
        let atlas = &mut renderer.atlases[0];
        assert!(atlas.flush(&mut provider).is_none());
        let (x, y) = atlas.alloc(1, 1).unwrap();
        atlas.write(x, y, 1, 1, &[255; 4]);
        assert!(atlas.flush(&mut provider).is_none());
        assert!(atlas.dirty);
        provider.0 = true;
        assert!(atlas.flush(&mut provider).is_some());
        assert!(!atlas.dirty);
    }

    #[test]
    fn clear_scene_text_drops_glyphs_but_preserves_layer_styles() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.switch_message_layer(Some("1.80.mw.adv"), true);
        {
            let layer = renderer.font_state_mut().active_layer_mut();
            layer.text_buffer = glyphs("old text");
            layer.left = 148.0;
            layer.top = 552.0;
            layer.font.size = Some(31.0);
        }
        renderer.font_state_mut().default_font.size = Some(37.0);
        renderer.font_state_mut().backlog.settings.allow = true;
        renderer
            .font_state_mut()
            .backlog
            .push_page(crate::text::backlog::BacklogPage {
                page_font: None,
                tags: vec![BacklogTag::Text("history".into())],
            });

        renderer.clear_scene_text();

        let layer = &renderer.font_state().layers["1.80.mw.adv"];
        assert!(layer.text_buffer.is_empty());
        assert_eq!(layer.left, 148.0);
        assert_eq!(layer.top, 552.0);
        assert_eq!(layer.font.size, Some(31.0));
        assert_eq!(
            renderer.font_state().active_layer.as_deref(),
            Some("1.80.mw.adv")
        );
        assert!(renderer.font_state().layer_stack.is_empty());
        assert_eq!(renderer.font_state().default_font.size, Some(37.0));
        assert_eq!(renderer.font_state().backlog.size(), 1);
    }

    #[test]
    fn async_replacement_shifts_reveal_ruby_and_link_ranges() {
        let mut layer = MessageLayer::new("adv".into());
        layer.text_buffer = glyphs("abcde");
        layer.reveal_index = layer.text_buffer.len();
        layer.reveal_pending = false;
        layer.page_tags.push(BacklogTag::Text("bc".into()));
        layer.rubies.push(RubyRange {
            start: 1,
            end: 4,
            text: "ruby".into(),
            size: 10.0,
            glyphs: Vec::new(),
        });
        layer.links.push(LinkRange {
            start: 3,
            end: Some(5),
            file: None,
            label: Some("next".into()),
            link_type: 0,
            color: None,
            shadow_color: None,
            outline_color: None,
            hovered: false,
        });
        let span = TextSpanToken {
            layer_id: "adv".into(),
            generation: layer.generation,
            start: 1,
            end: 3,
            page_tag_index: 0,
            font_size: 40.0,
            font_face: None,
        };

        assert_eq!(
            replace_layer_span(&mut layer, &span, glyphs("WXYZ"), "WXYZ"),
            Some(2)
        );
        let text: String = layer
            .text_buffer
            .iter()
            .map(|glyph| glyph.character.as_str())
            .collect();
        assert_eq!(text, "aWXYZde");
        assert_eq!(layer.reveal_index, layer.text_buffer.len());
        assert!(!layer.reveal_pending, "完成后的逐字状态不得重新开始");
        assert_eq!((layer.rubies[0].start, layer.rubies[0].end), (1, 6));
        assert_eq!((layer.links[0].start, layer.links[0].end), (5, Some(7)));
        assert_eq!(layer.page_tags, vec![BacklogTag::Text("WXYZ".into())]);
    }

    #[test]
    fn longer_async_translation_continues_reveal_from_the_original_progress() {
        let mut layer = MessageLayer::new("adv".into());
        layer.text_buffer = glyphs("abcde");
        layer.reveal_index = layer.text_buffer.len();
        layer.reveal_pending = false;
        layer.reveal_clock_ms = 400;
        layer.scetween.push(ScetweenConfig {
            delay_per_char: 100,
            time_per_char: 0,
            ..Default::default()
        });
        layer.page_tags.push(BacklogTag::Text("bc".into()));
        let span = TextSpanToken {
            layer_id: "adv".into(),
            generation: layer.generation,
            start: 1,
            end: 3,
            page_tag_index: 0,
            font_size: 40.0,
            font_face: None,
        };

        assert_eq!(
            replace_layer_span(&mut layer, &span, glyphs("WXYZ"), "WXYZ"),
            Some(2)
        );
        assert_eq!(layer.text_buffer.len(), 7);
        assert_eq!(layer.reveal_index, 5);
        assert!(layer.reveal_pending, "新增的译文尾部应继续逐字显示");
        assert_eq!(layer.reveal_clock_ms, 400, "翻译回填不得重置动画时钟");

        let mut renderer = GlyphTextRenderer::new();
        renderer.state.layers.insert("adv".into(), layer);
        renderer.advance_reveal(100);
        let layer = &renderer.state.layers["adv"];
        assert_eq!(layer.reveal_index, 6);
        assert!(layer.reveal_pending);
        renderer.advance_reveal(100);
        let layer = &renderer.state.layers["adv"];
        assert_eq!(layer.reveal_index, 7);
        assert!(!layer.reveal_pending);
    }

    #[test]
    fn shorter_async_translation_does_not_restart_a_completed_reveal() {
        let mut layer = MessageLayer::new("adv".into());
        layer.text_buffer = glyphs("abcde");
        layer.reveal_index = layer.text_buffer.len();
        layer.reveal_pending = false;
        layer.reveal_clock_ms = 400;
        layer.scetween.push(ScetweenConfig {
            delay_per_char: 100,
            time_per_char: 0,
            ..Default::default()
        });
        layer.page_tags.push(BacklogTag::Text("bcd".into()));
        let span = TextSpanToken {
            layer_id: "adv".into(),
            generation: layer.generation,
            start: 1,
            end: 4,
            page_tag_index: 0,
            font_size: 40.0,
            font_face: None,
        };

        assert_eq!(
            replace_layer_span(&mut layer, &span, glyphs("W"), "W"),
            Some(-2)
        );
        assert_eq!(layer.text_buffer.len(), 3);
        assert_eq!(layer.reveal_index, 3);
        assert!(!layer.reveal_pending, "短译文不应重新启动逐字动画");
        assert_eq!(layer.reveal_clock_ms, 400);
    }

    #[test]
    fn async_replacement_rejects_a_previous_page_generation() {
        let mut layer = MessageLayer::new("adv".into());
        layer.text_buffer = glyphs("old");
        let span = TextSpanToken {
            layer_id: "adv".into(),
            generation: layer.generation,
            start: 0,
            end: 3,
            page_tag_index: 0,
            font_size: 40.0,
            font_face: None,
        };
        layer.clear_page();
        layer.text_buffer = glyphs("new");

        assert_eq!(
            replace_layer_span(&mut layer, &span, glyphs("late"), "late"),
            None
        );
        let text: String = layer
            .text_buffer
            .iter()
            .map(|glyph| glyph.character.as_str())
            .collect();
        assert_eq!(text, "new");
    }

    #[test]
    fn popping_message_layer_restores_its_logical_font_face() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.switch_message_layer(Some("adv"), true);
        renderer.apply_font_settings(&HashMap::from([(
            "face".to_string(),
            "font/story.ttf".to_string(),
        )]));
        renderer.switch_message_layer(Some("save_slot"), true);
        renderer.apply_font_settings(&HashMap::from([(
            "face".to_string(),
            "font/ui.ttf".to_string(),
        )]));
        assert_eq!(renderer.active_font_face(), Some("font/ui.ttf"));

        renderer.pop_message_layer();
        assert_eq!(renderer.active_font_face(), Some("font/story.ttf"));
    }

    #[test]
    fn chgmsg_keeps_text_already_on_the_target_layer() {
        // chgmsg 只改当前层。写完对白后再切回同一层（例如设置 glyph）不得清页。
        let mut renderer = GlyphTextRenderer::new();
        renderer.switch_message_layer(Some("1.80.mw.adv_adv"), true);
        {
            let layer = renderer.font_state_mut().active_layer_mut();
            layer.text_buffer = glyphs("放学后。");
            layer.reveal_index = 4;
            layer.reveal_clock_ms = 240;
            layer.page_tags.push(BacklogTag::Text("放学后。".into()));
        }
        renderer.switch_message_layer(Some("1.80.mw.adv_name"), true);
        renderer.font_state_mut().active_layer_mut().text_buffer = glyphs("美纱");
        renderer.switch_message_layer(Some("1.80.mw.adv_adv"), true);

        let adv = &renderer.font_state().layers["1.80.mw.adv_adv"];
        let text: String = adv
            .text_buffer
            .iter()
            .map(|glyph| glyph.character.as_str())
            .collect();
        assert_eq!(text, "放学后。");
        assert_eq!(adv.reveal_index, 4);
        assert_eq!(adv.reveal_clock_ms, 240);
        assert!(matches!(
            adv.page_tags.last(),
            Some(BacklogTag::Text(text)) if text == "放学后。"
        ));
        let name: String = renderer.font_state().layers["1.80.mw.adv_name"]
            .text_buffer
            .iter()
            .map(|glyph| glyph.character.as_str())
            .collect();
        assert_eq!(name, "美纱");
    }

    #[test]
    fn chgmsg_stack_zero_does_not_push_layer_stack() {
        // stack=1 压栈，stack=0 不压（chgmsg stack=0 防存档膨胀）。
        let mut r = GlyphTextRenderer::new();
        r.switch_message_layer(Some("a"), true);
        r.switch_message_layer(Some("b"), true); // 压入 a
        r.switch_message_layer(Some("c"), false); // 不压入 b
        // 弹栈应回到 a（b 未入栈），而不是 b。
        r.pop_message_layer();
        assert_eq!(r.state.active_layer.as_deref(), Some("a"));
    }

    #[test]
    fn chgmsg_pop_with_empty_stack_clears_active_layer() {
        let mut r = GlyphTextRenderer::new();
        r.switch_message_layer(Some("stale"), false);

        r.pop_message_layer();

        assert!(r.state.active_layer.is_none());
    }

    #[test]
    fn line_metrics_apply_script_spacing_to_body_and_line_height() {
        let font = FontDesc {
            ruby_size: Some(14.0),
            spacetop: Some(-2.0),
            spacemiddle: Some(-10.0),
            spacebottom: Some(-4.0),
            ..FontDesc::default()
        };
        let metrics = text_line_metrics(&font, 40.0);
        assert_eq!(metrics.ruby_top, -2.0);
        assert_eq!(metrics.body_top, 2.0);
        assert_eq!(metrics.line_height, 38.0);
    }

    #[test]
    fn center_and_right_alignment_offset_each_wrapped_line() {
        let gs = glyphs("abc");
        let mut centered = layout_glyphs(&gs, 50.0, &TextLayoutConfig::default(), &[]);
        align_layout(&gs, &mut centered, 50.0, TextAlignment::Center);
        assert_eq!(
            centered.iter().map(|p| p.x).collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );

        let mut right = layout_glyphs(&gs, 50.0, &TextLayoutConfig::default(), &[]);
        align_layout(&gs, &mut right, 50.0, TextAlignment::Right);
        assert_eq!(
            right.iter().map(|p| p.x).collect::<Vec<_>>(),
            vec![20.0, 30.0, 40.0]
        );
    }

    #[test]
    fn message_layout_does_not_retroactively_apply_current_font_kerning() {
        let gs = glyphs("abc");
        let laid = layout_message_layer(
            &gs,
            100.0,
            &TextLayoutConfig::default(),
            &[],
            TextAlignment::Left,
        );
        assert_eq!(
            laid.iter().map(|position| position.x).collect::<Vec<_>>(),
            vec![0.0, 10.0, 20.0]
        );
    }

    // ── 禁则处理（prohibit） ──

    #[test]
    fn prohibit_head_char_hangs_on_previous_line() {
        // 行宽 25 只装得下 2 个字符；第 3 个字符是行首禁则的「。」→ 上提悬挂
        let gs = glyphs("ああ。あ");
        let laid = layout_glyphs(&gs, 25.0, &TextLayoutConfig::default(), &[]);
        assert_eq!(laid[2].line, 0, "行首禁则字符应上提留在第一行");
        assert_eq!(laid[2].x, 20.0);
        assert_eq!(laid[3].line, 1, "后续普通字符正常换行");
        assert_eq!(laid[3].x, 0.0);
    }

    #[test]
    fn prohibit_foot_char_moves_to_next_line() {
        // 行宽 25：第 3 个字符触发换行，但行尾是禁则的「「」→ 连同下移
        let gs = glyphs("あ「あ");
        let laid = layout_glyphs(&gs, 25.0, &TextLayoutConfig::default(), &[]);
        assert_eq!(laid[0].line, 0);
        assert_eq!(laid[1].line, 1, "行尾禁则字符应下移到下一行");
        assert_eq!(laid[1].x, 0.0);
        assert_eq!(laid[2].line, 1);
        assert_eq!(laid[2].x, 10.0);
    }

    #[test]
    fn prohibit_sets_can_be_overridden() {
        // 覆盖禁则表后，默认禁则字符不再生效
        let mut cfg = TextLayoutConfig::default();
        cfg.prohibit_head = "".into();
        cfg.prohibit_foot = "".into();
        let gs = glyphs("ああ。あ");
        let laid = layout_glyphs(&gs, 25.0, &cfg, &[]);
        assert_eq!(laid[2].line, 1, "清空行首禁则后「。」按纯宽度换行");
    }

    // ── wordparts ──

    #[test]
    fn wordparts_wraps_whole_word_to_next_line() {
        // "あword"：断点落在单词内部 → 整个单词回退到下一行
        let gs = glyphs("あword");
        let laid = layout_glyphs(&gs, 45.0, &TextLayoutConfig::default(), &[]);
        assert_eq!(laid[0].line, 0);
        for k in 1..5 {
            assert_eq!(laid[k].line, 1, "单词不应被拦腰截断（下标 {k}）");
        }
        assert_eq!(laid[1].x, 0.0);
        assert_eq!(laid[4].x, 30.0);
    }

    #[test]
    fn wordparts_forces_break_when_line_is_single_word() {
        // 整行都是一个单词：无法回退 → 强制在原断点截断
        let gs = glyphs("words");
        let laid = layout_glyphs(&gs, 35.0, &TextLayoutConfig::default(), &[]);
        assert_eq!(laid[2].line, 0);
        assert_eq!(laid[3].line, 1, "整行单词只能强制拦腰截断");
        assert_eq!(laid[3].x, 0.0);
    }

    // ── indent ──

    #[test]
    fn indent_open_char_indents_following_lines_until_closed() {
        let mut cfg = TextLayoutConfig::default();
        cfg.indent_pair = "「」".into();
        // 行宽 35：「あああ」换行后的续行应缩进一个「的宽度；
        // 」闭合后显式换行的新行回到 0
        let gs = glyphs("「ああああ」\nあ");
        let laid = layout_glyphs(&gs, 35.0, &cfg, &[]);
        assert_eq!(laid[0].x, 0.0);
        assert_eq!(laid[3].line, 1, "第 4 个字符触发自动换行");
        assert_eq!(laid[3].x, 10.0, "续行应从「的右端缩进起排");
        assert_eq!(laid[7].line, 2);
        assert_eq!(laid[7].x, 0.0, "」闭合后缩进应恢复");
    }

    #[test]
    fn indent_range_limits_open_char_recognition() {
        let base = "あ「あああ";
        // range=1：只识别行首第 1 个字符 → 位置 1 的「不识别，续行不缩进
        let mut cfg = TextLayoutConfig::default();
        cfg.indent_pair = "「」".into();
        cfg.indent_range = Some(1);
        let laid = layout_glyphs(&glyphs(base), 45.0, &cfg, &[]);
        assert_eq!(laid[4].line, 1);
        assert_eq!(laid[4].x, 0.0, "range 之外的开始字符不应触发缩进");

        // range=2：位置 1 的「在识别范围内 → 续行缩进到「右端（x=20）
        cfg.indent_range = Some(2);
        let laid = layout_glyphs(&glyphs(base), 45.0, &cfg, &[]);
        assert_eq!(laid[4].x, 20.0, "range 之内的开始字符应触发缩进");
    }

    #[test]
    fn indent_nest_controls_repeated_indentation() {
        let base = "「『ああああ";
        // nest=0（缺省）：已缩进时忽略第二个开始字符
        let mut cfg = TextLayoutConfig::default();
        cfg.indent_pair = "「」『』".into();
        let laid = layout_glyphs(&glyphs(base), 45.0, &cfg, &[]);
        assert_eq!(laid[4].line, 1);
        assert_eq!(laid[4].x, 10.0, "nest=0 时第二个开始字符应被忽略");

        // nest=1：重复嵌套缩进 → 缩进推进到『右端
        cfg.indent_nest = true;
        let laid = layout_glyphs(&glyphs(base), 45.0, &cfg, &[]);
        assert_eq!(laid[4].x, 20.0, "nest=1 时应嵌套缩进");
    }

    #[test]
    fn active_layer_indent_nest_tracks_open_and_closed_indent_pairs() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.font_state_mut().layout.indent_pair = "「」『』".into();
        renderer.font_state_mut().layout.indent_nest = true;
        assert_eq!(renderer.active_layer_indent_nest(), 0);

        renderer.font_state_mut().active_layer_mut().text_buffer = glyphs("「hello");
        assert_eq!(renderer.active_layer_indent_nest(), 1);

        renderer.font_state_mut().active_layer_mut().text_buffer = glyphs("「『nested");
        assert_eq!(renderer.active_layer_indent_nest(), 2);

        renderer.font_state_mut().active_layer_mut().text_buffer = glyphs("「『nested』");
        assert_eq!(renderer.active_layer_indent_nest(), 1);

        renderer.font_state_mut().active_layer_mut().text_buffer = glyphs("「『nested』」");
        assert_eq!(renderer.active_layer_indent_nest(), 0);
    }

    // ── rt omitblankline ──

    #[test]
    fn line_break_is_omitted_when_last_line_is_blank() {
        let mut renderer = GlyphTextRenderer::new();
        // 空缓冲 + 默认 omit=1 → 跳过换行
        renderer.push_line_break();
        assert!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER]
                .text_buffer
                .is_empty()
        );

        // 有文本时正常换行；紧接着的第二次换行（末行为空）被省略
        renderer
            .font_state_mut()
            .active_layer_mut()
            .text_buffer
            .push(glyph('あ', 10.0, 10.0));
        renderer.push_line_break();
        assert_eq!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER]
                .text_buffer
                .len(),
            2
        );
        renderer.push_line_break();
        assert_eq!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER]
                .text_buffer
                .len(),
            2,
            "末行为空时应省略换行"
        );

        // omitblankline=0：始终换行
        renderer.font_state_mut().set_rt_omit_blank_line(false);
        renderer.push_line_break();
        assert_eq!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER]
                .text_buffer
                .len(),
            3,
            "omit 关闭后应始终换行"
        );
    }

    // ── glyph 点击等待图标 ──

    #[test]
    fn click_wait_icon_placement_follows_last_char() {
        let mut renderer = GlyphTextRenderer::new();
        // 未配置图层 → 禁用
        assert!(renderer.click_wait_icon_placement(false).is_none());

        renderer.set_glyph_config(&HashMap::from([
            ("layer".to_string(), "icon1".to_string()),
            ("left".to_string(), "5".to_string()),
            ("top".to_string(), "-2".to_string()),
            ("rptop".to_string(), "3".to_string()),
            ("homing".to_string(), "1".to_string()),
        ]));
        // 已配置但无文本 → None
        assert!(renderer.click_wait_icon_placement(false).is_none());

        {
            let layer = renderer.font_state_mut().active_layer_mut();
            layer.left = 100.0;
            layer.top = 200.0;
            layer.text_buffer = glyphs("ああ\n");
        }
        // 行末图标：最后一个非换行字符（下标 1，x=10）右端 + left 偏移
        let p = renderer.click_wait_icon_placement(false).unwrap();
        assert_eq!(p.layer_id, "icon1");
        assert_eq!(p.left, 100.0 + 10.0 + 10.0 + 5.0);
        assert_eq!(p.top, 200.0 - 2.0);
        assert!(p.homing);

        // 页末图标：rplayer 缺省回退到 layer，偏移用 rpleft/rptop
        let rp = renderer.click_wait_icon_placement(true).unwrap();
        assert_eq!(rp.layer_id, "icon1");
        assert_eq!(rp.left, 100.0 + 10.0 + 10.0);
        assert_eq!(rp.top, 200.0 + 3.0);
    }

    #[test]
    fn click_wait_icon_page_end_uses_rplayer_when_set() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.set_glyph_config(&HashMap::from([
            ("layer".to_string(), "icon1".to_string()),
            ("rplayer".to_string(), "icon2".to_string()),
        ]));
        renderer
            .font_state_mut()
            .active_layer_mut()
            .text_buffer
            .push(glyph('あ', 10.0, 10.0));
        assert_eq!(
            renderer.click_wait_icon_placement(true).unwrap().layer_id,
            "icon2"
        );
        assert_eq!(
            renderer.click_wait_icon_placement(false).unwrap().layer_id,
            "icon1"
        );
    }

    // ── scetween 整页属性（entire*） ──

    #[test]
    fn scetween_entire_param_animates_all_chars_in_sync() {
        let entire = ScetweenConfig {
            param: Some("entireleft".to_string()),
            diff: Some(-100.0),
            delay_per_char: 50,
            time_per_char: 100,
            ..Default::default()
        };
        // 整页属性无逐字符延迟：clock=100 ≥ time → 第 5 个字符也已到终点
        let off = scetween_char_offset(&[entire], 5, 100, false);
        assert_eq!(off.0, 0.0, "entireleft 应全体同步完成");

        // 对照：每字符 left 参数在同一时刻仍处于起点（start=5*50=250 > 100）
        let per_char = ScetweenConfig {
            param: Some("left".to_string()),
            diff: Some(-100.0),
            delay_per_char: 50,
            time_per_char: 100,
            ..Default::default()
        };
        let off = scetween_char_offset(&[per_char], 5, 100, false);
        assert_eq!(off.0, -100.0, "每字符 left 应仍按下标延迟");
    }

    #[test]
    fn scetween_entirealpha_starts_faded() {
        let cfg = ScetweenConfig {
            param: Some("entirealpha".to_string()),
            diff: Some(-255.0),
            delay_per_char: 0,
            time_per_char: 100,
            ..Default::default()
        };
        let off = scetween_char_offset(&[cfg.clone()], 3, 0, false);
        assert_eq!(off.5, 0.0, "entirealpha 动画开始时应全透明");
        let off = scetween_char_offset(&[cfg], 3, 100, false);
        assert_eq!(off.5, 1.0, "entirealpha 动画结束后应完全不透明");
    }

    // ── scetween randomdelay ──

    #[test]
    fn shuffled_order_is_deterministic_permutation() {
        let order = shuffled_order(32);
        assert_eq!(order, shuffled_order(32), "同长度应生成相同顺序");
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..32).collect::<Vec<_>>(), "必须是 0..n 的置换");
        assert_ne!(order, (0..32).collect::<Vec<_>>(), "应真的被打乱");
    }

    #[test]
    fn advance_reveal_generates_random_order_for_randomdelay() {
        let mut renderer = GlyphTextRenderer::new();
        {
            let layer = renderer.font_state_mut().active_layer_mut();
            layer.text_buffer = glyphs("abcdefgh");
            layer.reveal_pending = true;
            layer.scetween.push(ScetweenConfig {
                random_delay: true,
                delay_per_char: 10,
                ..Default::default()
            });
        }
        renderer.advance_reveal(0);
        let order = renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER].scetween[0]
            .random_order
            .clone()
            .expect("randomdelay 配置应生成随机顺序表");
        assert_eq!(order.len(), 8);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn scetween_uses_random_order_as_delay_slot() {
        // 字符 0 的槽位是 3（start=300ms）、字符 1 的槽位是 0（start=0ms）
        let cfg = ScetweenConfig {
            param: Some("left".to_string()),
            diff: Some(-100.0),
            delay_per_char: 100,
            time_per_char: 0,
            random_delay: true,
            random_order: Some(vec![3, 0]),
            ..Default::default()
        };
        let off = scetween_char_offset(&[cfg.clone()], 0, 50, false);
        assert_eq!(off.0, -100.0, "槽位 3 的字符在 50ms 时还未开始");
        let off = scetween_char_offset(&[cfg], 1, 50, false);
        assert_eq!(off.0, 0.0, "槽位 0 的字符在 50ms 时已完成");
    }

    #[test]
    fn appending_text_rearms_reveal_and_scetween_update_preserves_completed_clock() {
        let mut renderer = GlyphTextRenderer::new();
        renderer.set_scetween(ScetweenConfig {
            param: Some("alpha".into()),
            diff: Some(-255.0),
            delay_per_char: 20,
            time_per_char: 0,
            ..Default::default()
        });
        {
            let layer = renderer.font_state_mut().active_layer_mut();
            layer.text_buffer = glyphs("AB");
            layer.reveal_pending = true;
            layer.reveal_index = 0;
            layer.reveal_clock_ms = 0;
        }
        renderer.advance_reveal(100);
        assert!(renderer.is_reveal_complete());
        assert_eq!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER].reveal_index,
            2
        );

        // Append glyphs to a layer whose earlier prefix already finished revealing.
        // Without a loaded font, simulate push_text's non-empty append via push_line_break
        // plus direct glyph append with push_text semantics.
        renderer.push_line_break();
        {
            let layer = renderer.font_state_mut().active_layer_mut();
            let was_empty = layer.text_buffer.is_empty();
            assert!(!was_empty);
            layer.reveal_pending = true;
            layer.text_buffer.extend(glyphs("CD"));
        }
        assert!(!renderer.is_reveal_complete());
        renderer.advance_reveal(200);
        assert!(renderer.is_reveal_complete());
        assert_eq!(
            renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER].reveal_index,
            5
        );

        // Updating scetween on an already-revealed page must keep reveal_clock_ms >= max_total
        // so characters beyond index 0 do not revert to alpha 0.
        renderer.font_state_mut().active_layer_mut().reveal_clock_ms = 0;
        renderer.set_scetween(ScetweenConfig {
            param: Some("alpha".into()),
            diff: Some(-255.0),
            delay_per_char: 30,
            time_per_char: 10,
            ..Default::default()
        });
        let layer = &renderer.font_state().layers[super::DEFAULT_MESSAGE_LAYER];
        let off = scetween_char_offset(&layer.scetween, 4, layer.reveal_clock_ms, false);
        assert_eq!(off.5, 1.0, "completed text must stay opaque after scetween update");
    }

    // ── ruby ──

    #[test]
    fn ruby_range_is_not_split_by_wrap() {
        // 行宽 35：普通排版在第 4 个字符（下标 3）处换行；
        // 注音区间 [2,5) 不可拆 → 整体回退到下一行
        let gs = glyphs("あいうえおか");
        let laid = layout_glyphs(&gs, 35.0, &TextLayoutConfig::default(), &[(2, 5)]);
        assert_eq!(laid[1].line, 0);
        assert_eq!(laid[2].line, 1, "注音区间应整体移到下一行");
        assert_eq!(laid[2].x, 0.0);
        assert_eq!(laid[4].line, 1, "区间尾仍与区间头同行");

        // 区间从行首开始（整行装不下）时只能强制拦腰截断
        let laid = layout_glyphs(&gs, 35.0, &TextLayoutConfig::default(), &[(0, 6)]);
        assert_eq!(laid[3].line, 1, "行首起的超宽区间强制截断");
    }

    #[test]
    fn ruby_positions_center_over_base_span() {
        // 正文区间 X ∈ [10, 50)，注音两个字形各宽 8、kerning 2 → 总宽 18
        let xs = ruby_positions(10.0, 50.0, &[8.0, 8.0], 2.0);
        assert_eq!(xs, vec![21.0, 31.0], "注音应居中于正文区间上方");
        assert!(ruby_positions(0.0, 10.0, &[], 0.0).is_empty());
    }

    #[test]
    fn ruby_marks_range_and_reproduction_tags() {
        let mut r = GlyphTextRenderer::new();
        {
            let l = r.font_state_mut().active_layer_mut();
            l.text_buffer = glyphs("あい");
        }
        r.ruby_start("カピバラ");
        {
            // 无字体环境：注音正文手工放入缓冲
            let l = r.font_state_mut().active_layer_mut();
            l.text_buffer.push(glyph('鬼', 10.0, 10.0));
            l.text_buffer.push(glyph('鼠', 10.0, 10.0));
            // 未闭合的注音也是不可拆行区间（延伸到缓冲末尾）
            assert_eq!(l.keep_ranges(), vec![(2, 4)]);
        }
        r.ruby_end();
        let l = r.font_state_mut().active_layer_mut();
        assert_eq!(l.rubies.len(), 1);
        assert_eq!((l.rubies[0].start, l.rubies[0].end), (2, 4));
        assert_eq!(l.rubies[0].text, "カピバラ");
        assert_eq!(l.rubies[0].size, 20.0, "rubysize 缺省 = 正文字号 40 的一半");
        assert_eq!(l.keep_ranges(), vec![(2, 4)]);
        assert!(
            l.page_tags
                .contains(&BacklogTag::RubyStart("カピバラ".into()))
        );
        assert!(l.page_tags.contains(&BacklogTag::RubyEnd));
    }

    // ── link ──

    #[test]
    fn link_line_rects_split_per_line() {
        let gs = glyphs("あいう\nえお");
        let laid = layout_glyphs(&gs, f32::MAX, &TextLayoutConfig::default(), &[]);
        // 链接覆盖 [1,6)（含换行字形），跨两行 → 每行一个矩形
        let rects = link_line_rects(&gs, &laid, 1, 6, 40.0);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], (10.0, 0.0, 20.0, 40.0));
        assert_eq!(rects[1], (0.0, 40.0, 20.0, 40.0));
    }

    #[test]
    fn link_ranges_produce_hit_areas_and_hover_toggles() {
        let mut r = GlyphTextRenderer::new();
        {
            let l = r.font_state_mut().active_layer_mut();
            l.left = 100.0;
            l.top = 50.0;
            l.font.ruby_size = Some(14.0);
            l.font.spacetop = Some(-2.0);
            l.font.spacemiddle = Some(-10.0);
            l.font.spacebottom = Some(-4.0);
        }
        r.link_start(Some("sel.ast"), Some("*top"), 1, Some("FFFFFF"), None, None);
        {
            let l = r.font_state_mut().active_layer_mut();
            l.text_buffer = glyphs("あいう");
        }
        r.link_end();
        {
            let l = &r.font_state().layers[super::DEFAULT_MESSAGE_LAYER];
            assert_eq!(l.links.len(), 1);
            assert_eq!((l.links[0].start, l.links[0].end), (0, Some(3)));
            assert_eq!(l.links[0].file.as_deref(), Some("sel.ast"));
            assert_eq!(l.links[0].link_type, 1);
        }

        // 命中区域跟随正文在行盒中的起点，而非从 ruby 区开始。
        let areas = r.link_hit_areas();
        assert_eq!(areas.len(), 1);
        assert_eq!(
            (areas[0].left, areas[0].top, areas[0].width, areas[0].height),
            (100.0, 52.0, 30.0, 38.0)
        );
        assert_eq!(areas[0].label.as_deref(), Some("*top"));

        // hover：进入区域置位并报告变化；重复移动不报变化；移出取消
        assert!(r.update_link_hover(110.0, 60.0));
        assert!(r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].links[0].hovered);
        assert!(
            !r.update_link_hover(111.0, 61.0),
            "hover 状态未变不应报变化"
        );
        assert!(r.update_link_hover(0.0, 0.0));
        assert!(!r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].links[0].hovered);

        // linkdisable：不可点击（区域为空）且 hover 清除；linkenable 恢复
        assert!(r.update_link_hover(110.0, 60.0));
        r.set_links_enabled(false);
        assert!(r.link_hit_areas().is_empty());
        assert!(r.link_hit_test(110.0, 60.0).is_none());
        assert!(!r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].links[0].hovered);
        r.set_links_enabled(true);
        assert_eq!(r.link_hit_areas().len(), 1);
        assert!(r.link_hit_test(110.0, 60.0).is_some());
    }

    // ── fontinit / fontdefault ──

    #[test]
    fn fontinit_restores_default_and_clears_font_stack() {
        let mut r = GlyphTextRenderer::new();
        r.font_default(&HashMap::from([("size".to_string(), "30".to_string())]));
        // stack 缺省 1 → 应用前压栈
        r.apply_font_settings(&HashMap::from([("size".to_string(), "50".to_string())]));
        {
            let l = r.font_state_mut().active_layer_mut();
            assert_eq!(l.font.size, Some(50.0));
            assert_eq!(l.font_stack.len(), 1);
        }
        r.font_init();
        let l = r.font_state_mut().active_layer_mut();
        assert_eq!(l.font.size, Some(30.0), "fontinit 应恢复 fontdefault 默认");
        assert!(l.font_stack.is_empty(), "文档：字体堆栈将被初始化（清空）");
    }

    #[test]
    fn fontdefault_applies_to_newly_created_message_layer() {
        let mut r = GlyphTextRenderer::new();
        r.font_default(&HashMap::from([
            ("size".to_string(), "22".to_string()),
            ("color".to_string(), "AABBCC".to_string()),
        ]));
        r.switch_message_layer(Some("fresh"), true);
        let l = r.font_state_mut().active_layer_mut();
        assert_eq!(l.font.size, Some(22.0), "首次使用的消息层应用默认字号");
        assert_eq!(l.font.color.as_deref(), Some("AABBCC"));
    }

    // ── backlog ──

    #[test]
    fn page_break_stores_history_per_writebacklog_and_rp() {
        let mut r = GlyphTextRenderer::new();
        r.push_text("第一页", false);
        r.push_page_break(None); // writebacklog 缺省 0 → 不入库
        assert_eq!(r.font_state().get_backlog_size(), 0);

        r.font_state_mut().backlog.set_write_mode(true);
        r.push_text("第二页", false);
        r.push_page_break(None); // mode=1 → 入库
        assert_eq!(r.font_state().get_backlog_size(), 1);

        r.push_text("第三页", false);
        r.push_page_break(Some(0)); // rp backlog=0 无视 writebacklog=1
        assert_eq!(r.font_state().get_backlog_size(), 1);

        r.font_state_mut().backlog.set_write_mode(false);
        r.push_text("第四页", false);
        r.push_page_break(Some(1)); // rp backlog=1 无视 writebacklog=0
        assert_eq!(r.font_state().get_backlog_size(), 2);

        assert_eq!(
            r.font_state().get_backlog_tags(0, false).unwrap(),
            vec!["[print data=\"第二页\"]"]
        );
        assert_eq!(
            r.font_state().get_backlog_tags(1, false).unwrap(),
            vec!["[print data=\"第四页\"]"]
        );
        assert!(r.font_state().get_backlog_tags(2, false).is_none());
    }

    #[test]
    fn message_tags_reproduce_current_page() {
        let mut r = GlyphTextRenderer::new();
        r.font_default(&HashMap::from([("size".to_string(), "40".to_string())]));
        r.font_state_mut().set_rt_omit_blank_line(false);
        r.push_text("あい", false);
        r.push_line_break();
        r.apply_font_settings(&HashMap::from([(
            "color".to_string(),
            "FF0000".to_string(),
        )]));
        r.push_text("うえ", false);

        let tags = r
            .font_state()
            .get_message_tags(super::DEFAULT_MESSAGE_LAYER, false)
            .unwrap();
        assert_eq!(
            tags,
            vec![
                "[print data=\"あい\"]",
                "[rt]",
                "[font color=\"FF0000\"]",
                "[print data=\"うえ\"]",
            ]
        );
        // allfont=1：附页首字体快照（fontdefault 设置的 size=40）
        let with_font = r
            .font_state()
            .get_message_tags(super::DEFAULT_MESSAGE_LAYER, true)
            .unwrap();
        assert_eq!(with_font[0], "[font size=\"40\"]");
        assert!(r.font_state().get_message_tags("nope", false).is_none());

        // 换页后本页再现标签清空
        r.push_page_break(None);
        assert!(
            r.font_state()
                .get_message_tags(super::DEFAULT_MESSAGE_LAYER, false)
                .unwrap()
                .is_empty()
        );
    }

    fn synthetic_test_font() -> Vec<u8> {
        fn put16(data: &mut [u8], at: usize, value: u16) {
            data[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
        // Synthetic TTF with glyph 1='A', glyph 2='B' (filled rects), and
        // glyph 3=' ' (empty outline with positive advance = 500/1000 em).
        let mut head = vec![0; 54];
        head[0..4].copy_from_slice(&[0, 1, 0, 0]);
        head[12..16].copy_from_slice(&[0x5f, 0x0f, 0x3c, 0xf5]);
        put16(&mut head, 18, 1000);
        let mut hhea = vec![0; 36];
        hhea[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut hhea, 4, 800);
        put16(&mut hhea, 6, (-200i16) as u16);
        put16(&mut hhea, 34, 4);
        let mut cmap = vec![0; 12 + 262];
        put16(&mut cmap, 2, 1);
        put16(&mut cmap, 6, 3);
        cmap[11] = 12;
        put16(&mut cmap, 14, 262);
        cmap[18 + b'A' as usize] = 1;
        cmap[18 + b'B' as usize] = 2;
        cmap[18 + b' ' as usize] = 3;
        let rect_glyph = [
            0, 1, 0, 0, 0, 0, 1, 244, 2, 188, 0, 3, 0, 0, 0x31, 0x21, 0x11, 0x21, 1, 244, 254, 12,
            2, 188,
        ];
        let mut hmtx = [2, 188, 0, 0].repeat(3);
        hmtx.extend_from_slice(&[1, 244, 0, 0]); // glyph 3 (' ') advance = 500
        let tables = [
            (*b"cmap", cmap),
            (*b"glyf", rect_glyph.repeat(2)),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", vec![0, 0, 0, 0, 0, 12, 0, 24, 0, 24]),
            (*b"maxp", vec![0, 0, 0x50, 0, 0, 4]),
        ];
        let mut font = vec![0; 12 + 16 * tables.len()];
        font[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut font, 4, tables.len() as u16);
        for (index, (name, table)) in tables.into_iter().enumerate() {
            let at = 12 + 16 * index;
            let offset = (font.len() as u32).to_be_bytes();
            font[at..at + 4].copy_from_slice(&name);
            font[at + 8..at + 12].copy_from_slice(&offset);
            font[at + 12..at + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
            font.extend_from_slice(&table);
            font.resize(font.len().next_multiple_of(4), 0);
        }
        font
    }

    #[test]
    fn rasterize_glyph_preserves_whitespace_advance_without_atlas_quad() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::new();
        r.set_font(&font).unwrap();
        r.push_text("A B", false);
        let layer = r
            .font_state()
            .layers
            .get(super::DEFAULT_MESSAGE_LAYER)
            .unwrap();
        assert_eq!(layer.text_buffer.len(), 3);
        assert_eq!(layer.text_buffer[0].character, "A");
        assert_eq!(layer.text_buffer[1].character, " ");
        assert_eq!(layer.text_buffer[2].character, "B");
        assert!(layer.text_buffer[1].advance_x > 0.0);
        assert_eq!(layer.text_buffer[1].atlas_w, 0.0);
        assert_eq!(layer.text_buffer[1].width, 0.0);
        let laid = layout_glyphs(&layer.text_buffer, 500.0, &TextLayoutConfig::default(), &[]);
        assert!(laid[2].x > laid[0].x + layer.text_buffer[0].advance_x);
    }

    fn synthetic_single_char_font(ch: u8, advance: u16) -> Vec<u8> {
        fn put16(data: &mut [u8], at: usize, value: u16) {
            data[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
        let mut head = vec![0; 54];
        head[0..4].copy_from_slice(&[0, 1, 0, 0]);
        head[12..16].copy_from_slice(&[0x5f, 0x0f, 0x3c, 0xf5]);
        put16(&mut head, 18, 1000);
        let mut hhea = vec![0; 36];
        hhea[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut hhea, 4, 800);
        put16(&mut hhea, 6, (-200i16) as u16);
        put16(&mut hhea, 34, 2);
        let mut cmap = vec![0; 12 + 262];
        put16(&mut cmap, 2, 1);
        put16(&mut cmap, 6, 3);
        cmap[11] = 12;
        put16(&mut cmap, 14, 262);
        cmap[18 + ch as usize] = 1;
        let rect_glyph = [
            0, 1, 0, 0, 0, 0, 1, 244, 2, 188, 0, 3, 0, 0, 0x31, 0x21, 0x11, 0x21, 1, 244, 254, 12,
            2, 188,
        ];
        let mut hmtx = vec![0; 8];
        put16(&mut hmtx, 0, 500);
        put16(&mut hmtx, 4, advance);
        let tables = [
            (*b"cmap", cmap),
            (*b"glyf", rect_glyph.to_vec()),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", vec![0, 0, 0, 0, 0, 12]),
            (*b"maxp", vec![0, 0, 0x50, 0, 0, 2]),
        ];
        let mut font = vec![0; 12 + 16 * tables.len()];
        font[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut font, 4, tables.len() as u16);
        for (index, (name, table)) in tables.into_iter().enumerate() {
            let at = 12 + 16 * index;
            let offset = (font.len() as u32).to_be_bytes();
            font[at..at + 4].copy_from_slice(&name);
            font[at + 8..at + 12].copy_from_slice(&offset);
            font[at + 12..at + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
            font.extend_from_slice(&table);
            font.resize(font.len().next_multiple_of(4), 0);
        }
        font
    }

    #[test]
    fn rasterize_glyph_falls_back_to_fallback_face_for_missing_glyphs() {
        let primary = synthetic_single_char_font(b'A', 600);
        let fallback = synthetic_single_char_font(b'B', 900);
        let mut r = GlyphTextRenderer::new();
        r.cache_font("game.ttf", primary).unwrap();
        r.cache_font(":host/default-font", fallback).unwrap();
        r.set_fallback_font_face(":host/default-font");
        assert!(r.select_cached_font("game.ttf"));

        r.push_text("AB", false);
        let layer = r
            .font_state()
            .layers
            .get(super::DEFAULT_MESSAGE_LAYER)
            .unwrap();
        assert_eq!(layer.text_buffer.len(), 2);
        assert_eq!(layer.text_buffer[0].character, "A");
        assert_eq!(layer.text_buffer[1].character, "B");
        assert!(layer.text_buffer[0].atlas_w > 0.0);
        assert!(layer.text_buffer[1].atlas_w > 0.0);
        assert!(
            layer.text_buffer[1].advance_x > layer.text_buffer[0].advance_x,
            "fallback glyph must use fallback font metrics (900 > 600)"
        );
    }

    #[test]
    fn circular_outline_dilation_covers_cardinal_and_diagonal_directions() {
        // 1x1 solid pixel dilated by radius 2.0 must cover N/S/E/W at distance 2
        // as well as diagonals without leaving cardinal gaps.
        let (ow, oh, px, py, out) = super::dilate_alpha_circular(&[255], 1, 1, 2.0, 2.0);
        let at = |dx: i32, dy: i32| -> u8 {
            out[((py as i32 + dy) as u32 * ow + (px as i32 + dx) as u32) as usize]
        };
        assert_eq!(at(0, 0), 255);
        for &(dx, dy) in &[(-2, 0), (2, 0), (0, -2), (0, 2)] {
            assert!(
                at(dx, dy) >= 120,
                "cardinal offset ({dx},{dy}) must be covered, got {}",
                at(dx, dy)
            );
        }
        for &(dx, dy) in &[(-1, -1), (1, -1), (-1, 1), (1, 1)] {
            assert_eq!(at(dx, dy), 255, "inner diagonal ({dx},{dy}) must be solid");
        }
        assert_eq!(at(px as i32, py as i32), 0, "far corner outside circle must stay empty");
        assert_eq!((ow, oh), (1 + 2 * px, 1 + 2 * py));
    }

    struct RecordingProvider {
        next_id: u64,
        textures: HashMap<String, (TextureId, crate::render_pipeline::draw::TextureInfo)>,
    }

    impl RecordingProvider {
        fn new() -> Self {
            Self {
                next_id: 0,
                textures: HashMap::new(),
            }
        }
    }

    impl crate::render_pipeline::draw::TextureProvider for RecordingProvider {
        fn resolve(
            &mut self,
            path: &str,
        ) -> Option<(TextureId, crate::render_pipeline::draw::TextureInfo)> {
            self.textures.get(path).copied()
        }
        fn upload_rgba(
            &mut self,
            key: &str,
            width: u32,
            height: u32,
            rgba: &[u8],
        ) -> Option<(TextureId, crate::render_pipeline::draw::TextureInfo)> {
            self.upload_rgba_render_only(key, width, height, rgba)
        }
        fn upload_rgba_render_only(
            &mut self,
            key: &str,
            width: u32,
            height: u32,
            _rgba: &[u8],
        ) -> Option<(TextureId, crate::render_pipeline::draw::TextureInfo)> {
            let entry = *self.textures.entry(key.to_string()).or_insert_with(|| {
                self.next_id += 1;
                (
                    TextureId(self.next_id),
                    crate::render_pipeline::draw::TextureInfo { width, height },
                )
            });
            Some(entry)
        }
    }

    #[test]
    fn outline_and_shadow_emit_layered_cached_circular_quads() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::with_atlas_density(4, 2);
        r.set_font(&font).unwrap();
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "40".into()),
            ("color".into(), "0xffffff".into()),
            ("outline".into(), "2".into()),
            ("outlinecolor".into(), "0x34210d".into()),
            ("shadow".into(), "2".into()),
            ("shadowcolor".into(), "0xbfb9ce".into()),
        ]));
        r.push_text("AB", false);

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        let layer_cmds = cmds.get(super::DEFAULT_MESSAGE_LAYER).unwrap();
        // 2 glyphs x (1 shadow + 1 circular outline + 1 fill) = 6 commands total
        // (not 2 x (1 + 4 + 1) = 12).
        assert_eq!(layer_cmds.len(), 6);
        let shadow_color = super::parse("0xbfb9ce");
        let outline_color = super::parse("0x34210d");
        let fill_color = super::parse("0xffffff");
        // Strict layered ordering: all shadows -> all outlines -> all fills.
        assert_eq!(layer_cmds[0].color.multiply, shadow_color);
        assert_eq!(layer_cmds[1].color.multiply, shadow_color);
        assert_eq!(layer_cmds[2].color.multiply, outline_color);
        assert_eq!(layer_cmds[3].color.multiply, outline_color);
        assert_eq!(layer_cmds[4].color.multiply, fill_color);
        assert_eq!(layer_cmds[5].color.multiply, fill_color);
        // Shadow uses the expanded outline silhouette (same quad_size as outline, larger than fill).
        assert_eq!(layer_cmds[0].clip.quad_size, layer_cmds[2].clip.quad_size);
        assert!(layer_cmds[2].clip.quad_size[0] > layer_cmds[4].clip.quad_size[0]);
        assert!(layer_cmds[2].clip.quad_size[1] > layer_cmds[4].clip.quad_size[1]);
        // Explicit outline=0 disables outline even if legacy style still mentions "outline".
        r.push_page_break(None);
        r.apply_font_settings(&HashMap::from([
            ("style".into(), "outline,shadow".into()),
            ("outline".into(), "0".into()),
            ("shadow".into(), "0".into()),
        ]));
        r.push_text("AB", false);
        let cmds_disabled = r.build_text_commands(&mut provider);
        assert_eq!(cmds_disabled[super::DEFAULT_MESSAGE_LAYER].len(), 2);
    }

    #[test]
    fn outline_shadow_and_kerning_match_artemis_advance_and_line_metrics() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::new();
        r.set_font(&font).unwrap();

        // Style A: outline=2, shadow=0, kerning=-2 (e.g. Seijo adv01 with outline ON)
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "52".into()),
            ("outline".into(), "2".into()),
            ("shadow".into(), "0".into()),
            ("kerning".into(), "-2".into()),
            ("spacetop".into(), "0".into()),
            ("spacebottom".into(), "-6".into()),
        ]));
        r.push_text("A B", false);
        let layer_on = r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].clone();
        let metrics_on = text_line_metrics(&layer_on.font, 52.0);

        // Style B: outline=0, shadow=0, kerning=+2, spacetop=+2, spacebottom=-4
        // (exact compensation boot.lua applies when the user disables outline)
        r.push_page_break(None);
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "52".into()),
            ("outline".into(), "0".into()),
            ("shadow".into(), "0".into()),
            ("kerning".into(), "2".into()),
            ("spacetop".into(), "2".into()),
            ("spacebottom".into(), "-4".into()),
        ]));
        r.push_text("A B", false);
        let layer_off = r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].clone();
        let metrics_off = text_line_metrics(&layer_off.font, 52.0);

        // Inked glyph advance and line metrics must stay identical across outline toggle.
        assert!(
            (layer_on.text_buffer[0].advance_x - layer_off.text_buffer[0].advance_x).abs() < 1e-4,
            "outline ON ({}) vs OFF ({}) advance mismatch",
            layer_on.text_buffer[0].advance_x,
            layer_off.text_buffer[0].advance_x
        );
        assert_eq!(metrics_on.body_top, metrics_off.body_top);
        assert_eq!(metrics_on.line_height, metrics_off.line_height);
        // Whitespace glyph does not receive outline expansion (only kerning).
        assert!(
            layer_off.text_buffer[1].advance_x > layer_on.text_buffer[1].advance_x,
            "whitespace must only apply kerning, not 2*outline expansion"
        );
    }

    #[test]
    fn ruby_outline_and_shadow_emit_layered_commands() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::with_atlas_density(4, 2);
        r.set_font(&font).unwrap();
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "40".into()),
            ("rubysize".into(), "18".into()),
            ("rubyoutline".into(), "1".into()),
            ("rubyshadow".into(), "1".into()),
            ("outlinecolor".into(), "0x34210d".into()),
            ("shadowcolor".into(), "0xbfb9ce".into()),
        ]));
        r.ruby_start("B");
        r.push_text("A", false);
        r.ruby_end();

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        let layer_cmds = &cmds[super::DEFAULT_MESSAGE_LAYER];
        // 1 body fill + 1 ruby shadow + 1 ruby outline + 1 ruby fill = 4 commands.
        assert_eq!(layer_cmds.len(), 4);
        assert_eq!(layer_cmds[1].color.multiply, super::parse("0xbfb9ce"));
        assert_eq!(layer_cmds[2].color.multiply, super::parse("0x34210d"));
        assert_eq!(layer_cmds[3].color.multiply, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn overflow_one_clips_lines_exceeding_height_while_keeping_first_line() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::with_atlas_density(4, 2);
        r.set_font(&font).unwrap();
        // Match Sextet save-card metrics: size=20, spacebottom=-4 -> line_height=16, height=40.
        // Line 0 (16 <= 40) & Line 1 (32 <= 40) fit; Line 2 (48 > 40) overflows and must be ignored.
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "20".into()),
            ("width".into(), "170".into()),
            ("height".into(), "40".into()),
            ("spacebottom".into(), "-4".into()),
            ("overflow".into(), "1".into()),
        ]));
        r.push_text("AA", false);
        r.push_line_break();
        r.push_text("BB", false);
        r.push_line_break();
        r.push_text("AA", false);

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        assert_eq!(
            cmds[super::DEFAULT_MESSAGE_LAYER].len(),
            4,
            "overflow=\"1\" must clip line 2 beyond height=40 (keeping only 4 glyphs on lines 0..1)"
        );

        // Without overflow="1", all 3 lines render.
        r.apply_font_settings(&HashMap::from([("overflow".into(), "0".into())]));
        let cmds_unclipped = r.build_text_commands(&mut provider);
        assert_eq!(cmds_unclipped[super::DEFAULT_MESSAGE_LAYER].len(), 6);

        // Tight single-line box (height < size) with overflow="1" must never clip line 0.
        r.push_page_break(None);
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "20".into()),
            ("height".into(), "12".into()),
            ("overflow".into(), "1".into()),
        ]));
        r.push_text("AA", false);
        r.push_line_break();
        r.push_text("BB", false);
        let cmds_single = r.build_text_commands(&mut provider);
        assert_eq!(cmds_single[super::DEFAULT_MESSAGE_LAYER].len(), 2);
    }

    /// 构造一个带 `fvar`/`gvar` 表的合成可变字体：`'A'` 在默认 `wght=100` 下为宽 100 em 的细竖条，
    /// 随 `wght` 增至 900 向右扩展 +400 em（`wght=400` 时宽度 250 em，覆盖率明显更粗）。
    fn synthetic_variable_wght_font() -> Vec<u8> {
        fn put16(data: &mut [u8], at: usize, value: u16) {
            data[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
        fn put32(data: &mut [u8], at: usize, value: u32) {
            data[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
        let mut head = vec![0; 54];
        head[0..4].copy_from_slice(&[0, 1, 0, 0]);
        head[12..16].copy_from_slice(&[0x5f, 0x0f, 0x3c, 0xf5]);
        put16(&mut head, 18, 1000); // unitsPerEm
        let mut hhea = vec![0; 36];
        hhea[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut hhea, 4, 800);
        put16(&mut hhea, 6, (-200i16) as u16);
        put16(&mut hhea, 34, 2);
        let mut maxp = vec![0; 32];
        put32(&mut maxp, 0, 0x0001_0000);
        put16(&mut maxp, 4, 2); // numGlyphs = 2
        put16(&mut maxp, 6, 4); // maxPoints
        put16(&mut maxp, 8, 1); // maxContours
        let mut cmap = vec![0; 12 + 262];
        put16(&mut cmap, 2, 1);
        put16(&mut cmap, 6, 3);
        cmap[11] = 12;
        put16(&mut cmap, 14, 262);
        cmap[18 + b'A' as usize] = 1;
        // Glyph 1 ('A'): rectangle (0,0)-(100,700):
        // p0=(0,0) [X_SAME, Y_SAME], p1=(+100,0) [X_SHORT|X_POS, Y_SAME],
        // p2=(0,+700) [X_SAME, Y_16], p3=(-100,0) [X_SHORT, Y_SAME]
        let rect_glyph = vec![
            0, 1, // numberOfContours = 1
            0, 0, 0, 0, // xMin=0, yMin=0
            0, 100, 2, 188, // xMax=100, yMax=700
            0, 3, // endPtsOfContours[0] = 3
            0, 0, // instructionLength = 0
            0x31, 0x33, 0x11, 0x23, // flags: p0..p3
            100, 100, // x deltas: p1=+100, p3=-100 (short)
            2, 188, // y delta: p2=+700 (i16)
        ];
        let mut hmtx = vec![0; 8];
        put16(&mut hmtx, 0, 500);
        put16(&mut hmtx, 4, 700);
        // fvar: 1 axis ("wght"), min=100.0, default=100.0, max=900.0
        let mut fvar = vec![0; 36];
        put16(&mut fvar, 0, 1); // majorVersion
        put16(&mut fvar, 4, 16); // axesArrayOffset
        put16(&mut fvar, 6, 2); // reserved
        put16(&mut fvar, 8, 1); // axisCount
        put16(&mut fvar, 10, 20); // axisSize
        fvar[16..20].copy_from_slice(b"wght");
        put32(&mut fvar, 20, 100u32 << 16); // minValue
        put32(&mut fvar, 24, 100u32 << 16); // defaultValue
        put32(&mut fvar, 28, 900u32 << 16); // maxValue
        put16(&mut fvar, 34, 256); // axisNameID
        // gvar: 1 tuple at peak +1.0 (wght=900) expanding p1 and p2 X by +400 em.
        // 4 outline points + 4 phantom points = 8 points total.
        let mut serialized = Vec::new();
        serialized.push(0x47); // 16-bit deltas for 8 points (X)
        for dx in [0i16, 400, 400, 0, 0, 0, 0, 0] {
            serialized.extend_from_slice(&dx.to_be_bytes());
        }
        serialized.push(0x87); // 8 zero deltas (Y)
        let mut glyph1_gvar = Vec::new();
        glyph1_gvar.extend_from_slice(&1u16.to_be_bytes()); // tupleVariationCount = 1
        glyph1_gvar.extend_from_slice(&10u16.to_be_bytes()); // dataOffset = 4 + 6
        glyph1_gvar.extend_from_slice(&(serialized.len() as u16).to_be_bytes());
        glyph1_gvar.extend_from_slice(&0x8000u16.to_be_bytes()); // EMBEDDED_PEAK_TUPLE
        glyph1_gvar.extend_from_slice(&0x4000u16.to_be_bytes()); // peak = +1.0 (F2DOT14)
        glyph1_gvar.extend_from_slice(&serialized);
        if glyph1_gvar.len() % 2 != 0 {
            glyph1_gvar.push(0);
        }
        let mut gvar = vec![0; 26];
        put16(&mut gvar, 0, 1); // majorVersion
        put16(&mut gvar, 4, 1); // axisCount
        put32(&mut gvar, 8, 26); // sharedTuplesOffset
        put16(&mut gvar, 12, 2); // glyphCount
        put16(&mut gvar, 14, 0); // flags (16-bit offsets / 2)
        put32(&mut gvar, 16, 26); // glyphVariationDataArrayOffset
        put16(&mut gvar, 20, 0); // glyph 0 start
        put16(&mut gvar, 22, 0); // glyph 1 start
        put16(&mut gvar, 24, (glyph1_gvar.len() / 2) as u16); // glyph 1 end
        gvar.extend_from_slice(&glyph1_gvar);

        let loca_end = (rect_glyph.len() / 2) as u16;
        let mut loca = vec![0; 6];
        put16(&mut loca, 4, loca_end);
        let tables = [
            (*b"cmap", cmap),
            (*b"fvar", fvar),
            (*b"glyf", rect_glyph),
            (*b"gvar", gvar),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        let mut font = vec![0; 12 + 16 * tables.len()];
        font[0..4].copy_from_slice(&[0, 1, 0, 0]);
        put16(&mut font, 4, tables.len() as u16);
        for (index, (name, table)) in tables.into_iter().enumerate() {
            let at = 12 + 16 * index;
            let offset = (font.len() as u32).to_be_bytes();
            font[at..at + 4].copy_from_slice(&name);
            font[at + 8..at + 12].copy_from_slice(&offset);
            font[at + 12..at + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
            font.extend_from_slice(&table);
            font.resize(font.len().next_multiple_of(4), 0);
        }
        font
    }

    fn rasterized_coverage<F: ab_glyph::Font>(font: &F, ch: char, sz: f32) -> f32 {
        use ab_glyph::ScaleFont;
        let sf = font.as_scaled(ab_glyph::PxScale::from(sz));
        let outlined = sf
            .outline_glyph(sf.glyph_id(ch).with_scale(sz))
            .expect("test glyph must have vector outline");
        let mut sum = 0.0f32;
        outlined.draw(|_, _, cov| sum += cov);
        sum
    }

    #[test]
    fn load_font_arc_pins_variable_font_weight_to_regular_and_keeps_static_unchanged() {
        use ab_glyph::{FontVec, VariableFont};

        let var_bytes = synthetic_variable_wght_font();
        let thin_font = FontVec::try_from_vec(var_bytes.clone()).unwrap();
        let wght = thin_font
            .variations()
            .into_iter()
            .find(|axis| &axis.tag == b"wght")
            .expect("synthetic variable font must expose wght axis");
        assert_eq!(wght.default_value, 100.0);

        let mut regular_ref = FontVec::try_from_vec(var_bytes.clone()).unwrap();
        assert!(regular_ref.set_variation(b"wght", 400.0));

        let loaded = super::load_font_arc(var_bytes.clone()).unwrap();
        let cov_thin = rasterized_coverage(&thin_font, 'A', 40.0);
        let cov_regular = rasterized_coverage(&regular_ref, 'A', 40.0);
        let cov_loaded = rasterized_coverage(&loaded, 'A', 40.0);
        assert!(
            cov_loaded > cov_thin * 1.5,
            "loaded variable font coverage ({cov_loaded}) must be strictly thicker than default wght=100 ({cov_thin})"
        );
        assert!(
            (cov_loaded - cov_regular).abs() < 1e-3,
            "loaded variable font coverage ({cov_loaded}) must match explicit wght=400 ({cov_regular})"
        );

        // Both set_font_owned and cache_font paths must rasterize at wght=400.
        let mut r = GlyphTextRenderer::new();
        r.cache_font(":host/default-font", var_bytes).unwrap();
        assert!(r.select_cached_font(":host/default-font"));
        r.push_text("A", false);
        let g = &r.font_state().layers[super::DEFAULT_MESSAGE_LAYER].text_buffer[0];
        assert!(
            g.width >= 9.0,
            "cached variable font glyph width at size=40 should reflect wght=400 (~10px), got {}",
            g.width
        );

        // Static font without wght axis remains completely unchanged.
        let static_bytes = synthetic_test_font();
        let static_raw = FontVec::try_from_vec(static_bytes.clone()).unwrap();
        let static_loaded = super::load_font_arc(static_bytes).unwrap();
        assert!(
            (rasterized_coverage(&static_raw, 'A', 40.0)
                - rasterized_coverage(&static_loaded, 'A', 40.0))
            .abs()
                < 1e-3
        );
    }

    #[test]
    fn inline_font_color_and_decoration_survive_font_pop() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::with_atlas_density(4, 2);
        r.set_font(&font).unwrap();
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "38".into()),
            ("color".into(), "0xffffff".into()),
            ("outline".into(), "1".into()),
            ("outlinecolor".into(), "0x402522".into()),
            ("shadow".into(), "0".into()),
        ]));
        r.push_text("A", false);
        r.apply_font_settings(&HashMap::from([
            ("color".into(), "0xdfdfdf".into()),
            ("outline".into(), "2".into()),
            ("outlinecolor".into(), "0x112233".into()),
            ("shadow".into(), "1".into()),
            ("shadowcolor".into(), "0x445566".into()),
        ]));
        r.push_text("B", false);
        r.font_pop();
        r.push_text("A", false);

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        let layer_cmds = &cmds[super::DEFAULT_MESSAGE_LAYER];
        // Bucket order: shadows (1 for B) -> outlines (3: A, B, A) -> fills (3: A, B, A) = 7.
        assert_eq!(layer_cmds.len(), 7);
        assert_eq!(layer_cmds[0].color.multiply, super::parse("0x445566"));
        assert_eq!(layer_cmds[1].color.multiply, super::parse("0x402522"));
        assert_eq!(layer_cmds[2].color.multiply, super::parse("0x112233"));
        assert_eq!(layer_cmds[3].color.multiply, super::parse("0x402522"));
        assert_eq!(layer_cmds[4].color.multiply, super::parse("0xffffff"));
        assert_eq!(layer_cmds[5].color.multiply, super::parse("0xdfdfdf"));
        assert_eq!(layer_cmds[6].color.multiply, super::parse("0xffffff"));
    }

    #[test]
    fn inline_enlarged_font_size_preserves_multiline_height_after_font_pop() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::new();
        r.set_font(&font).unwrap();
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "38".into()),
            ("outline".into(), "0".into()),
            ("shadow".into(), "0".into()),
            ("spacetop".into(), "0".into()),
            ("spacebottom".into(), "0".into()),
        ]));
        // Enlarged multi-line run closed by [/font] before render.
        r.apply_font_settings(&HashMap::from([("size".into(), "57".into())]));
        r.push_text("A", false);
        r.push_line_break();
        r.push_text("B", false);
        r.font_pop();
        r.push_line_break();
        r.push_text("A", false);

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        let fills = &cmds[super::DEFAULT_MESSAGE_LAYER];
        assert_eq!(fills.len(), 3);
        let y0 = fills[0].transform.translation.y;
        let y1 = fills[1].transform.translation.y;
        let y2 = fills[2].transform.translation.y;
        // Line 0 and Line 1 are 57px tall (not popped 38px), so row gap is 57px.
        assert!(
            ((y1 - y0) - 57.0).abs() < 0.5,
            "enlarged line 0 -> line 1 vertical step must be ~57px, got {}",
            y1 - y0
        );
        // Line 2 starts below line 1 (y=114) and contains a 38px glyph whose offset_y
        // differs slightly from 57px, so line 2's top sits cleanly below line 1's bottom.
        let line1_bottom = y1 + fills[1].clip.quad_size[1];
        assert!(
            y2 > line1_bottom,
            "line 2 (y={y2}) must not overlap enlarged line 1 (bottom={line1_bottom})"
        );
        // Total layer height sums actual per-line heights: 57 + 57 + 38 = 152.
        let (_, total_height, _) = r.active_layer_text_metrics().unwrap();
        assert!((total_height - 152.0).abs() < 0.5, "got {total_height}");

        // Mixed sizes on the same line: line 0 expands to 57px and aligns baselines.
        r.push_page_break(None);
        r.push_text("A", false);
        r.apply_font_settings(&HashMap::from([("size".into(), "57".into())]));
        r.push_text("B", false);
        r.font_pop();
        r.push_line_break();
        r.push_text("A", false);

        let cmds_mixed = r.build_text_commands(&mut provider);
        let mixed_fills = &cmds_mixed[super::DEFAULT_MESSAGE_LAYER];
        assert_eq!(mixed_fills.len(), 3);
        let small_bottom_line0 =
            mixed_fills[0].transform.translation.y + mixed_fills[0].clip.quad_size[1];
        let big_bottom_line0 =
            mixed_fills[1].transform.translation.y + mixed_fills[1].clip.quad_size[1];
        assert!(
            (small_bottom_line0 - big_bottom_line0).abs() <= 1.5,
            "mixed-size glyphs on the same line should align baselines: small bottom={small_bottom_line0}, big bottom={big_bottom_line0}"
        );
        assert!(
            mixed_fills[2].transform.translation.y > big_bottom_line0,
            "line following mixed-size line must start below the 57px glyph"
        );

        // Auto-wrapped enlarged run (no explicit line break) also preserves 57px row step after [/font].
        r.push_page_break(None);
        r.apply_font_settings(&HashMap::from([("width".into(), "90".into())]));
        r.apply_font_settings(&HashMap::from([("size".into(), "57".into())]));
        r.push_text("AAAA", false);
        r.font_pop();
        let cmds_wrapped = r.build_text_commands(&mut provider);
        let wrapped_fills = &cmds_wrapped[super::DEFAULT_MESSAGE_LAYER];
        assert_eq!(wrapped_fills.len(), 4);
        let mut distinct_ys: Vec<f32> = wrapped_fills
            .iter()
            .map(|c| c.transform.translation.y)
            .collect();
        distinct_ys.sort_by(|a, b| a.total_cmp(b));
        distinct_ys.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        assert!(
            distinct_ys.len() >= 2,
            "enlarged 57px text must wrap inside width=90"
        );
        assert!(
            ((distinct_ys[1] - distinct_ys[0]) - 57.0).abs() < 0.5,
            "auto-wrapped enlarged rows must step by 57px, got {}",
            distinct_ys[1] - distinct_ys[0]
        );
    }

    #[test]
    fn replace_text_span_preserves_inline_style_after_font_pop() {
        let font = synthetic_test_font();
        let mut r = GlyphTextRenderer::new();
        r.set_font(&font).unwrap();
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "38".into()),
            ("color".into(), "0xffffff".into()),
        ]));
        r.apply_font_settings(&HashMap::from([
            ("size".into(), "57".into()),
            ("color".into(), "0xdfdfdf".into()),
        ]));
        let span = r.push_text_tracked("A", false).unwrap();
        r.font_pop();
        r.push_line_break();
        r.push_text("A", false);

        assert_eq!(r.replace_text_span(&span, "BB"), Some(1));

        let mut provider = RecordingProvider::new();
        let cmds = r.build_text_commands(&mut provider);
        let fills = &cmds[super::DEFAULT_MESSAGE_LAYER];
        assert_eq!(fills.len(), 3);
        assert_eq!(fills[0].color.multiply, super::parse("0xdfdfdf"));
        assert_eq!(fills[1].color.multiply, super::parse("0xdfdfdf"));
        assert_eq!(fills[2].color.multiply, super::parse("0xffffff"));
        let (_, total_height, _) = r.active_layer_text_metrics().unwrap();
        assert!((total_height - 95.0).abs() < 0.5, "57 + 38 = 95, got {total_height}");
    }
}

/// 计算单个字符在所有 scetween 配置共同作用下的动画偏移量。
///
/// 根据 `text_hidden` 选取相关配置（入场 or 退场），把各配置的贡献叠加。
/// 返回 `(offset_x, offset_y, scale_x, scale_y, rotate_degrees, alpha)`，
/// 其中位置偏移为像素值，缩放为倍数（1.0=无缩放），alpha 为 0.0-1.0。
fn scetween_char_offset(
    configs: &[ScetweenConfig],
    char_index: usize,
    reveal_clock_ms: u64,
    text_hidden: bool,
) -> (f32, f32, f32, f32, f32, f32) {
    if configs.is_empty() {
        return (0.0, 0.0, 1.0, 1.0, 0.0, 1.0);
    }

    let mut ox = 0.0f32;
    let mut oy = 0.0f32;
    let mut sx = 1.0f32;
    let mut sy = 1.0f32;
    let mut rot = 0.0f32;
    let mut alpha = 1.0f32;

    for cfg in configs {
        // 根据隐藏状态选取相关配置：
        // - 未隐藏 → 入场配置（is_entrance=true）
        // - 已隐藏 → 退场配置（is_entrance=false）
        if cfg.mode.is_entrance() == text_hidden {
            continue;
        }

        // 延迟槽位：entire* 整页属性全体字符同步（无逐字符延迟）；
        // randomdelay 按随机顺序表映射；否则按字符下标顺序延迟
        let delay_slot = if cfg.is_entire_param() {
            0
        } else {
            cfg.random_order
                .as_ref()
                .and_then(|order| order.get(char_index).copied())
                .unwrap_or(char_index)
        };
        let char_start_ms = delay_slot as u64 * cfg.delay_per_char;
        let (start_x, start_y, start_sx, start_sy, start_r, start_a) = scetween_start_value(cfg);

        let (t_start, t_end) = if cfg.mode.is_entrance() {
            // 入场：从 start → normal
            (
                (start_x, start_y, start_sx, start_sy, start_r, start_a),
                (0.0, 0.0, 1.0, 1.0, 0.0, 1.0),
            )
        } else {
            // 退场：从 normal → start
            (
                (0.0, 0.0, 1.0, 1.0, 0.0, 1.0),
                (start_x, start_y, start_sx, start_sy, start_r, start_a),
            )
        };

        if reveal_clock_ms < char_start_ms {
            // 尚未到达该字符的动画开始时间 → 显示起点
            ox += t_start.0;
            oy += t_start.1;
            sx *= t_start.2;
            sy *= t_start.3;
            rot += t_start.4;
            alpha *= t_start.5;
            continue;
        }

        let elapsed = reveal_clock_ms - char_start_ms;
        if cfg.time_per_char == 0 || elapsed >= cfg.time_per_char {
            // 动画已结束 → 显示终点
            ox += t_end.0;
            oy += t_end.1;
            sx *= t_end.2;
            sy *= t_end.3;
            rot += t_end.4;
            alpha *= t_end.5;
            continue;
        }

        // 动画进行中 → 按缓动插值
        let t = elapsed as f32 / cfg.time_per_char as f32;
        let progress = cfg.ease.apply(t);

        ox += t_start.0 + (t_end.0 - t_start.0) * progress;
        oy += t_start.1 + (t_end.1 - t_start.1) * progress;
        sx *= t_start.2 + (t_end.2 - t_start.2) * progress;
        sy *= t_start.3 + (t_end.3 - t_start.3) * progress;
        rot += t_start.4 + (t_end.4 - t_start.4) * progress;
        alpha *= t_start.5 + (t_end.5 - t_start.5) * progress;
    }

    (ox, oy, sx, sy, rot, alpha.clamp(0.0, 1.0))
}

/// 根据 scetween 配置计算动画的"起点"值。
///
/// 注意：`cfg.diff` 对于 alpha 参数使用 Artemis 的 0-255 范围，
/// 这里需要转换到 0-1 的归一化范围；其余参数使用原始值（像素/百分比/度）。
///
/// entire* 参数为整页属性：取值与对应的每字符参数相同，区别在于
/// `scetween_char_offset` 里整页动画不做逐字符延迟（全体字符同步插值）。
/// 局限：entirexscale/entireyscale/entirerotate 目前仍以每个字形自身中心
/// 为轴变换，尚未实现整页统一锚点。
fn scetween_start_value(cfg: &ScetweenConfig) -> (f32, f32, f32, f32, f32, f32) {
    let diff = cfg.diff.unwrap_or(0.0);
    match cfg.param.as_deref() {
        Some("left") | Some("entireleft") => (diff, 0.0, 1.0, 1.0, 0.0, 1.0),
        Some("top") | Some("entiretop") => (0.0, diff, 1.0, 1.0, 0.0, 1.0),
        Some("alpha") | Some("entirealpha") => {
            // Artemis 用 0-255 的 diff；转换到 0-1。这里只计算"淡出端"的
            // alpha（如 diff=-255 → 0.0）；入场从这端渐入、退场向这端渐出，
            // 方向由调用方交换起终点实现，因此两种模式取值相同。
            let faded_a = (255.0 + diff).clamp(0.0, 255.0) / 255.0;
            (0.0, 0.0, 1.0, 1.0, 0.0, faded_a)
        }
        Some("xscale") | Some("entirexscale") => {
            let start_s = 1.0 + diff / 100.0;
            (0.0, 0.0, start_s, 1.0, 0.0, 1.0)
        }
        Some("yscale") | Some("entireyscale") => {
            let start_s = 1.0 + diff / 100.0;
            (0.0, 0.0, 1.0, start_s, 0.0, 1.0)
        }
        Some("rotate") | Some("entirerotate") => (0.0, 0.0, 1.0, 1.0, diff, 1.0),
        _ => (0.0, 0.0, 1.0, 1.0, 0.0, 1.0),
    }
}

/// 计算链接区间 `[start, end)` 在排版结果中的逐行水平跨度 `(line, x0, x1)`。
fn link_line_spans(
    glyphs: &[GlyphInfo],
    laid: &[LaidGlyph],
    start: usize,
    end: usize,
) -> Vec<(usize, f32, f32)> {
    let mut out: Vec<(usize, f32, f32)> = Vec::new();
    let end = end.min(glyphs.len()).min(laid.len());
    if start >= end {
        return out;
    }
    let mut cur: Option<(usize, f32, f32)> = None;
    for i in start..end {
        let g = &glyphs[i];
        if g.character == "\n" {
            continue;
        }
        let line = laid[i].line;
        let x0 = laid[i].x;
        let x1 = laid[i].x + g.advance_x;
        cur = match cur {
            Some((l, cx0, cx1)) if l == line => Some((l, cx0.min(x0), cx1.max(x1))),
            Some(prev) => {
                out.push(prev);
                Some((line, x0, x1))
            }
            None => Some((line, x0, x1)),
        };
    }
    if let Some(prev) = cur {
        out.push(prev);
    }
    out
}

/// 计算链接区间 `[start, end)` 在排版结果中的逐行矩形。
///
/// 返回 `(x, y, w, h)` 列表（相对消息层原点，未加 layer.left/top）：
/// 链接跨行时每行一个矩形，矩形高为行高。换行字形（零宽）不参与。
pub(crate) fn link_line_rects(
    glyphs: &[GlyphInfo],
    laid: &[LaidGlyph],
    start: usize,
    end: usize,
    line_height: f32,
) -> Vec<(f32, f32, f32, f32)> {
    link_line_spans(glyphs, laid, start, end)
        .into_iter()
        .map(|(l, x0, x1)| (x0, l as f32 * line_height, x1 - x0, line_height))
        .collect()
}

/// 注音串水平居中于正文区间上方时，每个注音字形的 X 起点。
///
/// `base_x0`/`base_x1` 为正文区间的左右端 X（行内坐标）；
/// `advances` 为各注音字形的步进；`kerning` 为 rubykerning。
pub(crate) fn ruby_positions(
    base_x0: f32,
    base_x1: f32,
    advances: &[f32],
    kerning: f32,
) -> Vec<f32> {
    if advances.is_empty() {
        return Vec::new();
    }
    let total: f32 = advances.iter().sum::<f32>() + kerning * (advances.len() - 1) as f32;
    let mut x = base_x0 + ((base_x1 - base_x0) - total) * 0.5;
    advances
        .iter()
        .map(|a| {
            let p = x;
            x += a + kerning;
            p
        })
        .collect()
}

/// 生成 0..n 的确定性伪随机置换，用于 randomdelay 的字符揭示顺序。
///
/// 用固定种子的 LCG 做 Fisher-Yates 洗牌：同一页字符数相同则顺序相同，
/// 保证可测试且逐帧稳定（不依赖外部随机源）。
fn shuffled_order(n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    // 以字符数扰动种子，不同长度的页得到不同顺序
    let mut seed: u64 = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5DEE_CE66_D5AA_55AA;
    for i in (1..n).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = ((seed >> 33) as usize) % (i + 1);
        order.swap(i, j);
    }
    order
}
