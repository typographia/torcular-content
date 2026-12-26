use std::sync::Arc;

use rustc_hash::FxHashMap;
use torcular_display::{
    BlendMode, DisplayList, DrawOp, GlyphSnap, PathSegment, StrokeCap, StrokeJoin, StrokeStyle,
};
use torcular_layout::{Point, Rect};

use super::{
    blend_mode, cell_paint_color, decode_vm_text, glyph_outline, paint_color,
    stroke_pattern_clip_with, style_color, style_policy, text_state, tile_blend_mode, ClipFrame,
    FontMetrics, HostRegister, InkContext, OutputFrame, PatternSelection, TextPaintSelections, Vm,
    VmTileStyle,
};
use crate::cmap::EmbeddedCmap;
use crate::ps_vm::VmTileCommand;
use crate::{DecodedText, Font, TextState};
use torcular_syntax::lopdf::ToUnicodeCMap;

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

fn metrics_to_unicode(metrics: &FontMetrics) -> Option<Arc<ToUnicodeCMap>> {
    if metrics.text_map.is_empty() {
        return None;
    }
    let mut map = ToUnicodeCMap::new();
    for (code, text) in &metrics.text_map {
        let units: Vec<u16> = text.encode_utf16().collect();
        map.put_char(*code, metrics.code_len_for(*code), units);
    }
    Some(Arc::new(map))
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
        font.shift_jis = composite && metrics.code_bytes() == 3;
        font.gbk = composite && metrics.code_bytes() == 4;
        font.base_name = Arc::from(if metrics.base_name.is_empty() {
            fallback_font_name(metrics)
        } else {
            metrics.base_name.as_str()
        });
        font.has_descriptor = metrics.has_descriptor;
        font.flags = metrics.flags;
        font.font_weight = metrics.font_weight;
        font.italic_angle = metrics.italic_angle;
        font.has_widths = metrics.has_widths;
        font.first_char = 0;
        font.widths = metrics
            .widths
            .iter()
            .map(|width| f64::from(*width) * 1000.0)
            .collect();
        font.missing_width = f64::from(metrics.default_width) * 1000.0;
        for (code, name) in &metrics.glyph_names {
            if let Some(slot) = font.simple_glyph_names.get_mut(*code as usize) {
                *slot = name.clone();
            }
        }
        font.cid_from_code = metrics.cid_from_code.as_ref().map(|entries| {
            Arc::new(
                entries
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
        });
        if let Some(entries) = &metrics.embedded_cmap {
            let codespaces: Vec<(u32, u32, u8)> = metrics
                .codespaces
                .iter()
                .map(|range| (range.low, range.high, range.bytes))
                .collect();
            font.embedded_cmap = Some(Arc::new(EmbeddedCmap::from_parts(&codespaces, entries)));
        }
        font.cid_to_gid = metrics.cid_to_gid.clone();
        font.identity_encoding = metrics.identity_encoding;
        font.unicode_utf16 = metrics.unicode_utf16;
        font.cid_ordering = metrics
            .cid_ordering
            .as_ref()
            .map(|ordering| Arc::from(ordering.as_str()));
        font.standard_font_cid = metrics.standard_font_cid
            || (composite
                && metrics.identity_encoding
                && metrics.font_program.is_none()
                && metrics.cid_to_gid.is_none()
                && crate::font::is_standard_base_name(&font.base_name));
        font.to_unicode = metrics_to_unicode(metrics);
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
        Self::with_ft_text(ft_text)
    }

    pub(super) fn new_cell(force_outline_text: bool) -> Self {
        Self::with_ft_text(!force_outline_text && Self::default_ft_text())
    }

    fn default_ft_text() -> bool {
        cfg!(feature = "freetype-text")
            && std::env::var("TORCULAR_FT_TEXT")
                .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                .unwrap_or(true)
    }

    fn with_ft_text(ft_text: bool) -> Self {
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

    pub(super) fn refresh_render_mode_from_style(&mut self, style: &VmTileStyle) {
        let raw = style.text[2];
        if (0.0..=7.0).contains(&raw) {
            self.render_mode = raw as u8;
        }
    }

    pub(super) fn render_mode(&self) -> u8 {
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
        sink: &mut dyn TextPaintSink,
        context: TextGlyphContext,
        font_id: u32,
        code: u32,
        linear: (f64, f64, f64, f64),
        paint: (f64, f64),
    ) -> Result<(), String> {
        let metrics = vm
            .font_metrics(font_id)
            .ok_or_else(|| format!("vm display list ShowText font {font_id} is not registered"))?;
        let code_len = metrics.code_len_for(code);
        let vertical = metrics.is_vertical();
        let code_bytes = metrics.code_bytes();
        let width = f64::from(metrics.width_for_code(code));
        let font_index = self.font_for(font_id, code, metrics)?;
        let TextGlyphContext {
            state,
            ctm,
            fill_color,
            stroke_color,
            blend,
            stroke_width,
            stroke_style,
            selections,
            ink,
            intent,
            bpc,
        } = context;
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
        let fill_shading = selections
            .fill_shading()
            .map(|selection| selection.with_policy(intent, bpc));
        let stroke_shading = selections
            .stroke_shading()
            .map(|selection| selection.with_policy(intent, bpc));
        let fill_pattern = selections.fill_pattern();
        let stroke_pattern = selections.stroke_pattern();
        let selection_ink = ink;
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
                sink.fill_shading(vm, selection, bbox, segments.clone(), fill_color[3], blend)?;
            } else if let Some(selection) = fill_pattern {
                sink.fill_pattern(
                    vm,
                    selection,
                    bbox,
                    segments.clone(),
                    fill_color,
                    blend,
                    selection_ink.clone(),
                )?;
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
                sink.stroke_shading(
                    vm,
                    selection,
                    bbox,
                    stroke_color[3],
                    blend,
                    stroke_width,
                    stroke_style.clone(),
                    segments,
                )?;
            } else if let Some(selection) = stroke_pattern {
                sink.stroke_pattern(
                    vm,
                    selection,
                    bbox,
                    stroke_color,
                    blend,
                    selection_ink,
                    stroke_width,
                    stroke_style.clone(),
                    segments,
                )?;
            } else {
                let op = DrawOp::Path {
                    segments,
                    bbox,
                    fill: None,
                    stroke: Some(Box::new(stroke_color)),
                    width: stroke_width,
                    stroke_style,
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

pub(super) struct TextGlyphContext {
    state: TextState,
    ctm: crate::Matrix,
    fill_color: [f32; 4],
    stroke_color: [f32; 4],
    blend: torcular_display::BlendMode,
    stroke_width: f32,
    stroke_style: Option<Arc<StrokeStyle>>,
    selections: TextPaintSelections,
    ink: Option<InkContext>,
    intent: u8,
    bpc: Option<bool>,
}

impl TextGlyphContext {
    pub(super) fn from_vm(
        vm: &Vm<()>,
        selections: TextPaintSelections,
        ctm: crate::Matrix,
        render_mode: u8,
    ) -> Self {
        let mut state = text_state(vm);
        state.render_mode = render_mode;
        Self {
            state,
            ctm,
            fill_color: paint_color(vm, true),
            stroke_color: paint_color(vm, false),
            blend: blend_mode(vm),
            stroke_width: text_stroke_width(vm, ctm),
            stroke_style: text_stroke_style(vm, ctm),
            selections,
            ink: None,
            intent: super::host_render_intent(vm),
            bpc: super::host_black_point(vm),
        }
    }

    pub(super) fn from_cell(
        vm: &Vm<()>,
        style: &VmTileStyle,
        ctm: crate::Matrix,
        render_mode: u8,
        ink: Option<InkContext>,
    ) -> Result<Self, String> {
        let font_size = if style.text[1] > 0.0 {
            f64::from(style.text[1])
        } else {
            1.0
        };
        let h_scale = if style.text[5] > 0.0 {
            f64::from(style.text[5]) / 100.0
        } else {
            1.0
        };
        let state = TextState {
            font_size,
            char_spacing: f64::from(style.text[3]),
            word_spacing: f64::from(style.text[4]),
            h_scale,
            leading: 0.0,
            rise: f64::from(style.text[6]),
            render_mode,
        };
        let scale = text_stroke_scale(ctm) as f32;
        let stroke_width = if style.line_width > 0.0 {
            style.line_width
        } else {
            1.0
        } * scale;
        let cap = match style.line_cap.round() as i32 {
            1 => StrokeCap::Round,
            2 => StrokeCap::Square,
            _ => StrokeCap::Butt,
        };
        let join = match style.line_join.round() as i32 {
            1 => StrokeJoin::Round,
            2 => StrokeJoin::Bevel,
            _ => StrokeJoin::Miter,
        };
        let count = usize::from(style.dash_count).min(8);
        let dash: Vec<f32> = style.dash[..count]
            .iter()
            .map(|value| value.max(0.0))
            .collect();
        let draws_fill = matches!(render_mode, 0 | 2 | 4 | 6);
        let draws_stroke = matches!(render_mode, 1 | 2 | 5 | 6);
        let fill_color = if draws_fill {
            cell_paint_color(vm, style, true, ink.as_ref())?
        } else {
            style_color(vm, style, true)
        };
        let stroke_color = if draws_stroke {
            cell_paint_color(vm, style, false, ink.as_ref())?
        } else {
            style_color(vm, style, false)
        };
        let (intent, bpc) = style_policy(style);
        Ok(Self {
            state,
            ctm,
            fill_color,
            stroke_color,
            blend: tile_blend_mode(style.blend_mode),
            stroke_width,
            stroke_style: text_stroke_style_values(
                cap,
                join,
                style.miter_limit,
                dash,
                style.dash_phase,
                ctm,
            ),
            selections: TextPaintSelections::default(),
            ink,
            intent,
            bpc,
        })
    }
}

pub(super) type CellConverter = fn(
    &[VmTileCommand],
    &Vm<()>,
    Option<crate::Matrix>,
    bool,
    Option<InkContext>,
) -> Result<DisplayList, String>;

pub(super) struct TextSink<'a> {
    frames: &'a mut Vec<OutputFrame>,
    list: &'a mut DisplayList,
    active_soft_mask: Option<u32>,
    soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    ink: Option<InkContext>,
    convert: CellConverter,
}

pub(super) trait TextPaintSink {
    fn push_mark(&mut self, op: DrawOp, vm: &Vm<()>) -> Result<(), String>;

    #[allow(clippy::too_many_arguments)]
    fn fill_shading(
        &mut self,
        vm: &Vm<()>,
        selection: ShadingSelection,
        bbox: Rect,
        segments: Vec<PathSegment>,
        alpha: f32,
        blend: BlendMode,
    ) -> Result<(), String>;

    #[allow(clippy::too_many_arguments)]
    fn fill_pattern(
        &mut self,
        vm: &Vm<()>,
        selection: PatternSelection,
        bbox: Rect,
        segments: Vec<PathSegment>,
        color: [f32; 4],
        blend: BlendMode,
        ink: Option<InkContext>,
    ) -> Result<(), String>;

    #[allow(clippy::too_many_arguments)]
    fn stroke_shading(
        &mut self,
        vm: &Vm<()>,
        selection: ShadingSelection,
        bbox: Rect,
        alpha: f32,
        blend: BlendMode,
        stroke_width: f32,
        stroke_style: Option<Arc<StrokeStyle>>,
        segments: Vec<PathSegment>,
    ) -> Result<(), String>;

    #[allow(clippy::too_many_arguments)]
    fn stroke_pattern(
        &mut self,
        vm: &Vm<()>,
        selection: PatternSelection,
        bbox: Rect,
        color: [f32; 4],
        blend: BlendMode,
        ink: Option<InkContext>,
        stroke_width: f32,
        stroke_style: Option<Arc<StrokeStyle>>,
        segments: Vec<PathSegment>,
    ) -> Result<(), String>;
}

impl TextPaintSink for TextSink<'_> {
    fn push_mark(&mut self, op: DrawOp, vm: &Vm<()>) -> Result<(), String> {
        self.push_mark_inner(op, vm)
    }

    fn fill_shading(
        &mut self,
        vm: &Vm<()>,
        selection: ShadingSelection,
        bbox: Rect,
        segments: Vec<PathSegment>,
        alpha: f32,
        blend: BlendMode,
    ) -> Result<(), String> {
        let op = shading_clip_op(
            vm,
            selection,
            bbox,
            false,
            segments,
            alpha,
            blend,
            self.ink.as_ref(),
        )?;
        self.push_mark_inner(op, vm)
    }

    fn fill_pattern(
        &mut self,
        vm: &Vm<()>,
        selection: PatternSelection,
        bbox: Rect,
        segments: Vec<PathSegment>,
        color: [f32; 4],
        blend: BlendMode,
        ink: Option<InkContext>,
    ) -> Result<(), String> {
        let op = tiling_pattern_op_with(
            vm,
            selection,
            bbox,
            segments,
            false,
            color,
            blend,
            ink,
            self.convert,
        )?;
        self.push_mark_inner(op, vm)
    }

    fn stroke_shading(
        &mut self,
        vm: &Vm<()>,
        selection: ShadingSelection,
        bbox: Rect,
        alpha: f32,
        blend: BlendMode,
        stroke_width: f32,
        stroke_style: Option<Arc<StrokeStyle>>,
        segments: Vec<PathSegment>,
    ) -> Result<(), String> {
        let mark = shading_mark_op(vm, selection, bbox, alpha, blend, self.ink.as_ref())?;
        let op = stroke_pattern_clip_with(stroke_width, stroke_style, mark, bbox, segments, false);
        self.push_mark_inner(op, vm)
    }

    fn stroke_pattern(
        &mut self,
        vm: &Vm<()>,
        selection: PatternSelection,
        bbox: Rect,
        color: [f32; 4],
        blend: BlendMode,
        ink: Option<InkContext>,
        stroke_width: f32,
        stroke_style: Option<Arc<StrokeStyle>>,
        segments: Vec<PathSegment>,
    ) -> Result<(), String> {
        let mark = tiling_pattern_mark_with(vm, selection, bbox, color, blend, ink, self.convert)?;
        let op = stroke_pattern_clip_with(stroke_width, stroke_style, mark, bbox, segments, false);
        self.push_mark_inner(op, vm)
    }
}

impl<'a> TextSink<'a> {
    pub(super) fn new(
        frames: &'a mut Vec<OutputFrame>,
        list: &'a mut DisplayList,
        active_soft_mask: Option<u32>,
        soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
        convert: CellConverter,
    ) -> Self {
        Self {
            frames,
            list,
            active_soft_mask,
            soft_mask_cache,
            base: None,
            ink: None,
            convert,
        }
    }

    pub(super) fn new_in(
        frames: &'a mut Vec<OutputFrame>,
        list: &'a mut DisplayList,
        active_soft_mask: Option<u32>,
        soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
        base: Option<crate::Matrix>,
        ink: Option<InkContext>,
        convert: CellConverter,
    ) -> Self {
        Self {
            frames,
            list,
            active_soft_mask,
            soft_mask_cache,
            base,
            ink,
            convert,
        }
    }

    fn push_mark_inner(&mut self, op: DrawOp, vm: &Vm<()>) -> Result<(), String> {
        push_mark_op_with(
            self.frames,
            self.list,
            op,
            vm,
            self.active_soft_mask,
            self.soft_mask_cache,
            self.base,
            self.ink.clone(),
            self.convert,
        )
    }
}

mod cells;
pub(super) use cells::{
    convert_cell_commands, push_mark_op, push_mark_op_with, selected_shading_mark,
    selected_shading_op, shading_clip_op, shading_mark_op, shading_selection, show_image_op,
    show_shading_op, soft_mask_op, tiling_pattern_mark, tiling_pattern_mark_with,
    tiling_pattern_op, tiling_pattern_op_with, ShadingSelection,
};
use cells::{text_stroke_scale, text_stroke_style, text_stroke_style_values, text_stroke_width};
