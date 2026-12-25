use std::sync::Arc;

use rustc_hash::FxHashMap;
use torcular_display::{
    ClipPoint, DisplayList, DrawOp, GlyphOutline, GlyphSnap, PathSegment, StrokeCap, StrokeJoin,
    StrokeStyle,
};
use torcular_layout::Point;

use super::{
    blend_mode, decode_vm_text, paint_color, push_mark_op, selected_shading_mark,
    selected_shading_op, stroke_pattern_clip, text_state, tiling_pattern_mark, tiling_pattern_op,
    ClipFrame, ContextRegister, FontMetrics, HostRegister, OutputFrame, PatternSelection,
    ShadingSelection, Vm,
};
use crate::{DecodedText, Font};

fn vm_code_len(metrics: &FontMetrics, code: u32) -> u8 {
    if metrics.has_codespaces() {
        let mut length = None;
        for range in &metrics.codespaces {
            if range.low <= code && code <= range.high {
                length = Some(length.map_or(range.bytes, |current: u8| current.max(range.bytes)));
            }
        }
        if let Some(length) = length {
            return length;
        }
    }
    metrics.code_bytes()
}

fn fallback_font_name(metrics: &FontMetrics) -> &'static str {
    let matches = |expected: &[f64; 95]| {
        (0..95).all(|index| {
            let code = 32 + index as u32;
            let width = f64::from(metrics.width_for_code(code)) * 1000.0;
            (width - expected[index]).abs() <= 0.5
        })
    };
    if matches(&crate::font::HELVETICA_WIDTHS) {
        "Helvetica"
    } else if matches(&crate::font::HELVETICA_BOLD_WIDTHS) {
        "Helvetica-Bold"
    } else if matches(&crate::font::TIMES_WIDTHS) {
        "Times-Roman"
    } else if matches(&crate::font::TIMES_BOLD_WIDTHS) {
        "Times-Bold"
    } else if matches(&crate::font::TIMES_ITALIC_WIDTHS) {
        "Times-Italic"
    } else if matches(&crate::font::TIMES_BOLD_ITALIC_WIDTHS) {
        "Times-BoldItalic"
    } else if (32..=126u32)
        .all(|code| (f64::from(metrics.width_for_code(code)) * 1000.0 - 600.0).abs() <= 0.5)
    {
        "Courier"
    } else {
        "Helvetica"
    }
}

trait VmFontBridge {
    fn from_vm_metrics(metrics: &FontMetrics) -> Self;
    fn set_vm_wide_text(&mut self, code: u32, text: &str);
    fn vm_variation(&self, effective_size: f64, advance_x: f64) -> (i32, f64);
}

impl VmFontBridge for Font {
    fn from_vm_metrics(metrics: &FontMetrics) -> Self {
        let mut font = Self::default();
        font.font_matrix = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];
        font.font_matrix_a = 0.001;
        let composite =
            metrics.code_bytes() >= 2 || metrics.has_codespaces() || metrics.is_vertical();
        font.composite = composite;
        font.vertical = metrics.is_vertical();
        font.code_len = metrics.code_bytes().max(1);
        if !composite {
            for code in 0..=255u32 {
                let text = decode_vm_text(Some(metrics), code);
                let text = match text {
                    DecodedText::Char(ch) => ch.to_string(),
                    DecodedText::Shared(text) => text.to_string(),
                    DecodedText::Owned(text) => text,
                    DecodedText::Unmapped => continue,
                };
                if !text.is_empty() {
                    font.simple_text.insert(code as u8, Arc::from(text));
                }
            }
        }
        if let Some(program) = &metrics.font_program {
            match program.format {
                3 => font.type1_data = Some(Arc::new(program.data.clone())),
                _ => font.font_data = Some(Arc::new(program.data.clone())),
            }
            font.parse_legacy_program();
        } else {
            font.base_name = Arc::from(fallback_font_name(metrics));
            font.resolve_substitute(&crate::FontSearch::bundled());
        }
        font
    }

    fn set_vm_wide_text(&mut self, code: u32, text: &str) {
        self.composite = false;
        self.identity_encoding = false;
        self.unicode_utf16 = false;
        self.simple_text.clear();
        if !text.is_empty() {
            self.simple_text
                .insert((code & 0xff) as u8, Arc::from(text));
        }
    }

    fn vm_variation(&self, effective_size: f64, advance_x: f64) -> (i32, f64) {
        let mm_weight = match self.substitute.as_ref() {
            Some(substitute) if substitute.type1_program().is_some() => {
                if substitute.synthetic_bold {
                    700
                } else {
                    400
                }
            }
            _ => 0,
        };
        let mm_width = if mm_weight > 0 && effective_size > 0.0 {
            advance_x / effective_size * 1000.0
        } else {
            0.0
        };
        (mm_weight, mm_width)
    }
}

pub(super) struct TextOutput {
    font_indices: FxHashMap<u32, usize>,
    fonts: Vec<Font>,
    code_font_indices: FxHashMap<(u32, u32), usize>,
    pending_clip: Vec<PathSegment>,
    render_mode: u8,
    ft_text: bool,
}

impl TextOutput {
    pub(super) fn new() -> Self {
        let ft_text = cfg!(feature = "freetype-text")
            && std::env::var("TORCULAR_FT_TEXT")
                .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                .unwrap_or(true);
        Self {
            font_indices: FxHashMap::default(),
            fonts: Vec::new(),
            code_font_indices: FxHashMap::default(),
            pending_clip: Vec::new(),
            render_mode: 0,
            ft_text,
        }
    }

    pub(super) fn refresh_render_mode(&mut self, vm: &Vm<()>) {
        let raw = vm.read_host(HostRegister::TextRenderMode);
        if (0.0..=7.0).contains(&raw) {
            self.render_mode = raw as u8;
        }
    }

    fn render_mode(&self) -> u8 {
        self.render_mode
    }

    fn ft_text(&self) -> bool {
        self.ft_text
    }

    fn accumulate_clip(&mut self, segments: &[PathSegment]) {
        self.pending_clip.extend_from_slice(segments);
    }

    pub(super) fn flush_clip(&mut self, frames: &mut Vec<OutputFrame>) {
        if self.pending_clip.is_empty() {
            return;
        }
        let segments = std::mem::take(&mut self.pending_clip);
        if !(4..=7).contains(&self.render_mode) {
            return;
        }
        let bbox = crate::interp::path_bbox(&segments);
        let segments = crate::interp::simplify_clip_segments(segments, bbox, false);
        frames.push(OutputFrame {
            group: None,
            clip: Some(ClipFrame {
                bbox,
                segments: segments.into(),
                even_odd: false,
            }),
            ops: Vec::new(),
        });
    }

    fn font_for(
        &mut self,
        font_id: u32,
        code: u32,
        metrics: &FontMetrics,
    ) -> Result<usize, String> {
        if let Some(program) = &metrics.font_program {
            if !(1..=4).contains(&program.format) {
                return Err(format!(
                    "vm display list ShowText font {font_id} has unsupported program format {}",
                    program.format
                ));
            }
        }
        let base = if let Some(&index) = self.font_indices.get(&font_id) {
            index
        } else {
            let index = self.fonts.len();
            self.fonts
                .push(<Font as VmFontBridge>::from_vm_metrics(metrics));
            self.font_indices.insert(font_id, index);
            index
        };
        if metrics.font_program.is_some() || code <= 255 {
            return Ok(base);
        }
        let key = (font_id, code);
        if let Some(&index) = self.code_font_indices.get(&key) {
            return Ok(index);
        }
        let mut font = self.fonts[base].clone();
        let decoded = decode_vm_text(Some(metrics), code);
        let text = match decoded {
            DecodedText::Char(ch) => ch.to_string(),
            DecodedText::Shared(text) => text.to_string(),
            DecodedText::Owned(text) => text,
            DecodedText::Unmapped => String::new(),
        };
        font.set_vm_wide_text(code, &text);
        let index = self.fonts.len();
        self.fonts.push(font);
        self.code_font_indices.insert(key, index);
        Ok(index)
    }

    pub(super) fn emit_glyph(
        &mut self,
        vm: &Vm<()>,
        sink: &mut TextSink<'_>,
        selections: TextPaintSelections,
        font_id: u32,
        code: u32,
        linear: (f64, f64, f64, f64),
        paint: (f64, f64),
        ctm: crate::Matrix,
    ) -> Result<(), String> {
        let metrics = vm
            .font_metrics(font_id)
            .ok_or_else(|| format!("vm display list ShowText font {font_id} is not registered"))?;
        let code_len = vm_code_len(metrics, code);
        let vertical = metrics.is_vertical();
        let code_bytes = metrics.code_bytes();
        let width = f64::from(metrics.width_for_code(code));
        let font_index = self.font_for(font_id, code, metrics)?;
        let mut state = text_state(vm);
        state.render_mode = self.render_mode();
        let text_matrix =
            crate::Matrix::new(linear.0, linear.1, linear.2, linear.3, paint.0, paint.1);
        let text_to_user = text_matrix.then(ctm);
        let trm = state.rendering_matrix(text_matrix, ctm);
        let effective_size =
            crate::column_length(trm.a, trm.b).min(crate::column_length(trm.c, trm.d));
        let mode = state.render_mode;
        if mode == 3 {
            return Ok(());
        }
        let decoded = decode_vm_text(Some(metrics), code);
        let unmapped = matches!(decoded, DecodedText::Unmapped);
        let visible =
            effective_size >= crate::MIN_TEXT_SIZE && (unmapped || !decoded.is_ignorable());
        let origin = Point::new(crate::to_micro(trm.e), crate::to_micro(trm.f));
        let word_space = !vertical && code_bytes == 1 && code == 0x20;
        let advance = if vertical {
            width * state.font_size
                + state.char_spacing
                + if word_space { state.word_spacing } else { 0.0 }
        } else {
            (width * state.font_size
                + state.char_spacing
                + if word_space { state.word_spacing } else { 0.0 })
                * state.h_scale
        };
        let advance = if vertical {
            Point::new(
                crate::to_micro(advance * text_to_user.c),
                crate::to_micro(advance * text_to_user.d),
            )
        } else {
            Point::new(
                crate::to_micro(advance * text_to_user.a),
                crate::to_micro(advance * text_to_user.b),
            )
        };
        let fill_color = paint_color(vm, true);
        let stroke_color = paint_color(vm, false);
        let blend = blend_mode(vm);
        let fill_shading = selections.fill_shading();
        let stroke_shading = selections.stroke_shading();
        let fill_pattern = selections.fill_pattern();
        let stroke_pattern = selections.stroke_pattern();
        let (segments, glyph_face) = {
            let font = &self.fonts[font_index];
            let mut pen = crate::interp::GlyphPen::new(text_to_user, state.h_scale, state.rise);
            if !font.outline_to(code, code_len, state.font_size, &mut pen) {
                return Ok(());
            }
            let segments = pen.segments;
            if segments.is_empty() {
                return Ok(());
            }
            let glyph_face = if mode == 0 && self.ft_text() && visible && !vertical {
                let device_em = trm.a.abs() + trm.b.abs();
                let rotated_glyph = trm.b.abs() >= 1e-4 || trm.c.abs() >= 1e-4;
                if !rotated_glyph && device_em <= 50.0 {
                    font.render_face(code, code_len)
                        .map(|(face, face_index, gid, hinted)| {
                            let (mm_weight, mm_width) =
                                font.vm_variation(effective_size, advance.x as f64 / 1_000_000.0);
                            (face, face_index, gid, hinted, mm_weight, mm_width)
                        })
                } else {
                    None
                }
            } else {
                None
            };
            (segments, glyph_face)
        };
        let bbox = crate::interp::path_bbox(&segments);
        if (4..=7).contains(&mode) {
            self.accumulate_clip(&segments);
        }
        if mode == 7 {
            return Ok(());
        }
        let fill_requested = matches!(mode, 0 | 2 | 4 | 6);
        let stroke_requested = matches!(mode, 1 | 2 | 5 | 6);
        if fill_requested {
            if let Some(selection) = fill_shading {
                let op = selected_shading_op(vm, selection, bbox, false, segments.clone(), true)?;
                sink.push_mark(op, vm)?;
            } else if let Some(selection) = fill_pattern {
                let op = tiling_pattern_op(vm, selection, bbox, segments.clone(), false)?;
                sink.push_mark(op, vm)?;
            } else {
                let mut glyph_drawn = false;
                if let Some((face, face_index, gid, hinted, mm_weight, mm_width)) = glyph_face {
                    let op = DrawOp::Glyph {
                        face,
                        face_index,
                        gid,
                        hinted,
                        mm_weight,
                        mm_width,
                        linear: [trm.a as f32, trm.b as f32, trm.c as f32, trm.d as f32],
                        origin,
                        fill: fill_color,
                        bbox,
                        blend,
                    };
                    sink.push_mark(op, vm)?;
                    glyph_drawn = true;
                }
                if !glyph_drawn {
                    if mode == 0 && visible {
                        let outline = glyph_outline(&segments, origin);
                        let shape = outline.shape;
                        let size = (crate::to_micro(effective_size) as f64 / 1_000_000.0) as f32;
                        let op = DrawOp::GlyphPath {
                            outline,
                            bbox,
                            fill: Some(fill_color),
                            blend,
                            glyph: GlyphSnap {
                                origin,
                                advance,
                                run: 1,
                                size,
                                shape,
                            },
                        };
                        sink.push_mark(op, vm)?;
                    } else {
                        let op = DrawOp::Path {
                            segments: segments.clone(),
                            bbox,
                            fill: Some(fill_color),
                            stroke: None,
                            width: 0.0,
                            stroke_style: None,
                            even_odd: false,
                            glyph: None,
                            rect_aa: false,
                            blend,
                        };
                        sink.push_mark(op, vm)?;
                    }
                }
            }
        }
        if stroke_requested {
            if let Some(selection) = stroke_shading {
                let mark = selected_shading_mark(vm, selection, bbox, false)?;
                let op = stroke_pattern_clip(vm, mark, bbox, segments, false);
                sink.push_mark(op, vm)?;
            } else if let Some(selection) = stroke_pattern {
                let mark = tiling_pattern_mark(vm, selection, bbox, false)?;
                let op = stroke_pattern_clip(vm, mark, bbox, segments, false);
                sink.push_mark(op, vm)?;
            } else {
                let op = DrawOp::Path {
                    segments,
                    bbox,
                    fill: None,
                    stroke: Some(Box::new(stroke_color)),
                    width: text_stroke_width(vm, ctm),
                    stroke_style: text_stroke_style(vm, ctm),
                    even_odd: false,
                    glyph: None,
                    rect_aa: false,
                    blend,
                };
                sink.push_mark(op, vm)?;
            }
        }
        Ok(())
    }
}

fn glyph_outline(segments: &[PathSegment], origin: Point) -> Arc<GlyphOutline> {
    let to_clip = |point: Point| ClipPoint {
        x: (point.x.wrapping_sub(origin.x)) as f32 / 1_000_000.0,
        y: (point.y.wrapping_sub(origin.y)) as f32 / 1_000_000.0,
    };
    let mut normalized: Vec<PathSegment<ClipPoint>> = Vec::with_capacity(segments.len());
    for segment in segments {
        normalized.push(match segment {
            PathSegment::MoveTo(point) => PathSegment::MoveTo(to_clip(*point)),
            PathSegment::LineTo(point) => PathSegment::LineTo(to_clip(*point)),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => PathSegment::CubicTo {
                control1: to_clip(*control1),
                control2: to_clip(*control2),
                to: to_clip(*to),
            },
            PathSegment::Close => PathSegment::Close,
        });
    }
    Arc::new(GlyphOutline {
        segments: normalized,
        shape: crate::interp::glyph_shape_hash(segments, origin),
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct TextPaintSelections {
    fill_shading: Option<ShadingSelection>,
    stroke_shading: Option<ShadingSelection>,
    fill_pattern: Option<PatternSelection>,
    stroke_pattern: Option<PatternSelection>,
}

impl TextPaintSelections {
    pub(super) fn new(
        fill_shading: Option<ShadingSelection>,
        stroke_shading: Option<ShadingSelection>,
        fill_pattern: Option<PatternSelection>,
        stroke_pattern: Option<PatternSelection>,
    ) -> Self {
        Self {
            fill_shading,
            stroke_shading,
            fill_pattern,
            stroke_pattern,
        }
    }

    fn fill_shading(&self) -> Option<ShadingSelection> {
        self.fill_shading
    }

    fn stroke_shading(&self) -> Option<ShadingSelection> {
        self.stroke_shading
    }

    fn fill_pattern(&self) -> Option<PatternSelection> {
        self.fill_pattern
    }

    fn stroke_pattern(&self) -> Option<PatternSelection> {
        self.stroke_pattern
    }
}

pub(super) struct TextSink<'a> {
    frames: &'a mut Vec<OutputFrame>,
    list: &'a mut DisplayList,
    active_soft_mask: Option<u32>,
    soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
}

impl<'a> TextSink<'a> {
    pub(super) fn new(
        frames: &'a mut Vec<OutputFrame>,
        list: &'a mut DisplayList,
        active_soft_mask: Option<u32>,
        soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
    ) -> Self {
        Self {
            frames,
            list,
            active_soft_mask,
            soft_mask_cache,
        }
    }

    fn push_mark(&mut self, op: DrawOp, vm: &Vm<()>) -> Result<(), String> {
        push_mark_op(
            self.frames,
            self.list,
            op,
            vm,
            self.active_soft_mask,
            self.soft_mask_cache,
        )
    }
}

fn text_stroke_scale(ctm: crate::Matrix) -> f64 {
    ctm.a.abs().max(ctm.b.abs())
}

fn text_stroke_residual(ctm: crate::Matrix) -> Option<[f32; 6]> {
    let scale = text_stroke_scale(ctm);
    if scale <= 0.0 {
        return None;
    }
    let x_unit = if ctm.b == 0.0 {
        ctm.a.abs()
    } else {
        ctm.a.hypot(ctm.b)
    };
    let y_unit = if ctm.c == 0.0 {
        ctm.d.abs()
    } else {
        ctm.c.hypot(ctm.d)
    };
    if (x_unit - y_unit).abs() <= 1e-4 * scale.max(1.0) {
        return None;
    }
    Some([
        (ctm.a / scale) as f32,
        (ctm.b / scale) as f32,
        (ctm.c / scale) as f32,
        (ctm.d / scale) as f32,
        0.0,
        0.0,
    ])
}

fn text_stroke_width(vm: &Vm<()>, ctm: crate::Matrix) -> f32 {
    let width = if vm.context_registers().is_set(ContextRegister::LineWidth) {
        vm.read_context(ContextRegister::LineWidth).max(0.0)
    } else {
        1.0
    };
    (f64::from(width) * text_stroke_scale(ctm)) as f32
}

fn text_stroke_style(vm: &Vm<()>, ctm: crate::Matrix) -> Option<Arc<StrokeStyle>> {
    let cap = match vm.read_host(HostRegister::LineCap).round() as i32 {
        1 => StrokeCap::Round,
        2 => StrokeCap::Square,
        _ => StrokeCap::Butt,
    };
    let join = match vm.read_host(HostRegister::LineJoin).round() as i32 {
        1 => StrokeJoin::Round,
        2 => StrokeJoin::Bevel,
        _ => StrokeJoin::Miter,
    };
    let miter_limit = vm.read_context(ContextRegister::MiterLimit);
    let miter_limit = if miter_limit >= 1.0 {
        miter_limit
    } else {
        10.0
    };
    let count = vm.read_host(HostRegister::DashCount).max(0.0).min(8.0) as usize;
    let registers = [
        HostRegister::Dash0,
        HostRegister::Dash1,
        HostRegister::Dash2,
        HostRegister::Dash3,
        HostRegister::Dash4,
        HostRegister::Dash5,
        HostRegister::Dash6,
        HostRegister::Dash7,
    ];
    let dash: Vec<f32> = registers
        .into_iter()
        .take(count)
        .map(|register| vm.read_host(register).max(0.0))
        .collect();
    let dash_offset = vm.read_context(ContextRegister::DashPhase);
    let residual = text_stroke_residual(ctm);
    if cap == StrokeCap::Butt
        && join == StrokeJoin::Miter
        && (miter_limit - 10.0).abs() < f32::EPSILON
        && dash.is_empty()
        && residual.is_none()
    {
        return None;
    }
    let scale = text_stroke_scale(ctm);
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit,
        dash: dash
            .into_iter()
            .map(|value| (f64::from(value) * scale) as f32)
            .collect(),
        dash_offset: (f64::from(dash_offset) * scale) as f32,
        residual,
    }))
}
