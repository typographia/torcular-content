use std::sync::Arc;

use rustc_hash::FxHashMap;
use torcular_display::{
    BlendMode, DisplayList, DrawOp, GlyphSnap, ImageColorSpace, InkPass, PathSegment, StrokeCap,
    StrokeJoin, StrokeStyle, TilingPatternData,
};
use torcular_layout::{Point, Rect};

use super::{
    blend_mode, cell_ctm, cell_paint_color, decode_vm_text, find_group_end, glyph_outline,
    image_bbox, image_data_from_spec, nested_cell_op_unsupported, nested_image_missing,
    paint_color, pattern_selection, push_output_op, segment_bbox, shading_clip_op, shading_mark_op,
    shading_selection, show_shading_op_at, stroke_pattern_clip_with, text_state, tile_blend_mode,
    tile_matrix, tile_paint_color, tile_stroke_style, transform_segments, CellStateSave, ClipFrame,
    ContextRegister, FontMetrics, GroupFrame, HostRegister, OutputFrame, PatternSelection,
    RawSegment, ShadingSelection, TextPaintSelections, Vm, VmTileStyle,
};
use crate::cmap::EmbeddedCmap;
use crate::ps_vm::{HostCommandOpcode, VmSoftMask, VmTileCommand};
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
        let fill_shading = selections.fill_shading();
        let stroke_shading = selections.stroke_shading();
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
                if selection_ink.is_some() {
                    return Err(
                        "vm display list CMYK transparency group shadings are not supported"
                            .to_string(),
                    );
                }
                sink.fill_shading(vm, selection, bbox, segments.clone(), fill_color[3], blend)?;
            } else if let Some(selection) = fill_pattern {
                sink.fill_pattern(
                    vm,
                    selection,
                    bbox,
                    segments.clone(),
                    fill_color,
                    blend,
                    selection_ink,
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
                if selection_ink.is_some() {
                    return Err(
                        "vm display list CMYK transparency group shadings are not supported"
                            .to_string(),
                    );
                }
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
    ink: Option<InkPass>,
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
        }
    }

    pub(super) fn from_cell(
        style: &VmTileStyle,
        ctm: crate::Matrix,
        render_mode: u8,
        ink: Option<InkPass>,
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
            cell_paint_color(style, true, ink)?
        } else {
            tile_paint_color(style, true)
        };
        let stroke_color = if draws_stroke {
            cell_paint_color(style, false, ink)?
        } else {
            tile_paint_color(style, false)
        };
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
        })
    }
}

type CellConverter = fn(
    &[VmTileCommand],
    &Vm<()>,
    Option<crate::Matrix>,
    bool,
    Option<InkPass>,
) -> Result<DisplayList, String>;

pub(super) struct TextSink<'a> {
    frames: &'a mut Vec<OutputFrame>,
    list: &'a mut DisplayList,
    active_soft_mask: Option<u32>,
    soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    ink: Option<InkPass>,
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
        ink: Option<InkPass>,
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
        ink: Option<InkPass>,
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
        let op = shading_clip_op(vm, selection, bbox, false, segments, alpha, blend)?;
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
        ink: Option<InkPass>,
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
        let mark = shading_mark_op(vm, selection, bbox, alpha, blend)?;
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
        ink: Option<InkPass>,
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
    ) -> Self {
        Self {
            frames,
            list,
            active_soft_mask,
            soft_mask_cache,
            base: None,
            ink: None,
            convert: convert_cell_commands,
        }
    }

    pub(super) fn new_in(
        frames: &'a mut Vec<OutputFrame>,
        list: &'a mut DisplayList,
        active_soft_mask: Option<u32>,
        soft_mask_cache: &'a mut Vec<(u32, Arc<DisplayList>)>,
        base: Option<crate::Matrix>,
        ink: Option<InkPass>,
    ) -> Self {
        Self {
            frames,
            list,
            active_soft_mask,
            soft_mask_cache,
            base,
            ink,
            convert: convert_cell_commands,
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
            self.ink,
            self.convert,
        )
    }
}

fn close_cell_output_frame(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    frame: OutputFrame,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    convert: CellConverter,
) -> Result<Option<Option<u32>>, String> {
    if frame.group.as_ref().is_some_and(|group| group.passthrough) {
        let group = frame.group.expect("checked above");
        for op in frame.ops {
            push_output_op(frames, list, op);
        }
        return Ok(Some(group.previous_mask));
    }
    let mut restore_mask = None;
    let op = if let Some(group) = frame.group {
        restore_mask = Some(group.previous_mask);
        let mut op = DrawOp::Group {
            alpha: group.alpha,
            blend: group.blend,
            isolated: group.isolated,
            knockout: group.knockout,
            gray: group.gray,
            ops: frame.ops,
        };
        if let Some(mask_id) = group.mask {
            let mask = vm
                .soft_mask_spec(mask_id)
                .ok_or_else(|| format!("vm display list soft mask {mask_id} is not registered"))?;
            op = soft_mask_op_with_base(vm, mask, cache, mask_id, base, vec![op], convert)?;
        }
        op
    } else if let Some(clip) = frame.clip {
        let mut ops = frame.ops;
        if clip.segments.is_empty() && ops.len() == 1 {
            if let DrawOp::Clip {
                bbox: inner,
                stroke: None,
                ..
            } = &ops[0]
            {
                if clip.bbox.left <= inner.left
                    && clip.bbox.bottom <= inner.bottom
                    && clip.bbox.right >= inner.right
                    && clip.bbox.top >= inner.top
                {
                    let op = ops.pop().expect("checked one op");
                    push_output_op(frames, list, op);
                    return Ok(None);
                }
            }
        }
        DrawOp::Clip {
            bbox: clip.bbox,
            segments: clip.segments,
            even_odd: clip.even_odd,
            stroke: None,
            ops,
        }
    } else {
        DrawOp::Group {
            alpha: 1.0,
            blend: BlendMode::Normal,
            isolated: false,
            knockout: false,
            gray: false,
            ops: frame.ops,
        }
    };
    push_output_op(frames, list, op);
    Ok(restore_mask)
}

fn close_cell_frames_to(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    depth: usize,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    convert: CellConverter,
) -> Result<Option<Option<u32>>, String> {
    let mut restore_mask = None;
    while frames.len() > depth {
        let frame = frames
            .pop()
            .ok_or_else(|| nested_cell_op_unsupported(HostCommandOpcode::RestoreState))?;
        if let Some(mask) = close_cell_output_frame(frames, list, frame, vm, cache, base, convert)?
        {
            restore_mask = Some(mask);
        }
    }
    Ok(restore_mask)
}

fn cell_group_frame(
    style: Option<&VmTileStyle>,
    flags: u32,
    previous_mask: Option<u32>,
) -> OutputFrame {
    let blend = style.map_or(BlendMode::Normal, |style| tile_blend_mode(style.blend_mode));
    if flags & 4 != 0 {
        return OutputFrame {
            group: Some(GroupFrame {
                alpha: 1.0,
                blend,
                isolated: false,
                knockout: false,
                gray: false,
                passthrough: false,
                mask: previous_mask,
                previous_mask,
            }),
            clip: None,
            ops: Vec::new(),
        };
    }
    let isolated = flags & 1 != 0;
    let knockout = flags & 8 != 0;
    let alpha = style.map_or(1.0, |style| tile_paint_color(style, true)[3]);
    let passthrough = alpha >= 0.999 && blend == BlendMode::Normal && !isolated && !knockout;
    OutputFrame {
        group: Some(GroupFrame {
            alpha,
            blend,
            isolated,
            knockout,
            gray: isolated && flags & 2 != 0,
            passthrough,
            mask: None,
            previous_mask,
        }),
        clip: None,
        ops: Vec::new(),
    }
}

pub(super) fn convert_cell_commands(
    commands: &[VmTileCommand],
    vm: &Vm<()>,
    base: Option<crate::Matrix>,
    force_outline_text: bool,
    ink: Option<InkPass>,
) -> Result<DisplayList, String> {
    let convert: CellConverter = convert_cell_commands;
    let mut list = DisplayList::default();
    let mut frames: Vec<OutputFrame> = Vec::new();
    let mut save_depths: Vec<usize> = Vec::new();
    let mut state_saves: Vec<CellStateSave> = Vec::new();
    let mut soft_mask_cache: Vec<(u32, Arc<DisplayList>)> = Vec::new();
    let mut raw: Vec<RawSegment> = Vec::new();
    let mut text = TextOutput::new_cell(force_outline_text);
    let mut pending_text_matrix: Option<(f64, f64, f64, f64, f64, f64)> = None;
    let mut fill_shading: Option<ShadingSelection> = None;
    let mut stroke_shading: Option<ShadingSelection> = None;
    let mut fill_pattern: Option<PatternSelection> = None;
    let mut stroke_pattern: Option<PatternSelection> = None;
    let mut active_soft_mask: Option<u32> = None;
    let mut index = 0usize;
    while index < commands.len() {
        let command = &commands[index];
        let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
            index += 1;
            continue;
        };
        let args = &command.args;
        if let Some(style) = &command.style {
            text.refresh_render_mode_from_style(style);
        }
        if !matches!(
            opcode,
            HostCommandOpcode::ShowText
                | HostCommandOpcode::ShowTextWide
                | HostCommandOpcode::SetTextMatrix
        ) {
            text.flush_clip(&mut frames);
        }
        match opcode {
            HostCommandOpcode::MoveTo => {
                raw.push(RawSegment::Move(f64::from(args[0]), f64::from(args[1])))
            }
            HostCommandOpcode::LineTo => {
                raw.push(RawSegment::Line(f64::from(args[0]), f64::from(args[1])))
            }
            HostCommandOpcode::CurveTo => raw.push(RawSegment::Cubic(
                f64::from(args[0]),
                f64::from(args[1]),
                f64::from(args[2]),
                f64::from(args[3]),
                f64::from(args[4]),
                f64::from(args[5]),
            )),
            HostCommandOpcode::ClosePath => raw.push(RawSegment::Close),
            HostCommandOpcode::Rect => {
                let (x, y, w, h) = (
                    f64::from(args[0]),
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                );
                raw.push(RawSegment::Move(x, y));
                raw.push(RawSegment::Line(x + w, y));
                raw.push(RawSegment::Line(x + w, y + h));
                raw.push(RawSegment::Line(x, y + h));
                raw.push(RawSegment::Close);
            }
            HostCommandOpcode::NewPath => raw.clear(),
            HostCommandOpcode::Fill
            | HostCommandOpcode::Eofill
            | HostCommandOpcode::Stroke
            | HostCommandOpcode::FillStroke
            | HostCommandOpcode::EofillStroke => {
                let Some(style) = &command.style else {
                    return Err(format!("vm nested output {opcode:?} has no style snapshot"));
                };
                if raw.is_empty() {
                    index += 1;
                    continue;
                }
                let ctm = cell_ctm(style.ctm, base);
                let segments = transform_segments(&raw, ctm);
                raw.clear();
                let fill = matches!(
                    opcode,
                    HostCommandOpcode::Fill
                        | HostCommandOpcode::Eofill
                        | HostCommandOpcode::FillStroke
                        | HostCommandOpcode::EofillStroke
                );
                let stroke = matches!(
                    opcode,
                    HostCommandOpcode::Stroke
                        | HostCommandOpcode::FillStroke
                        | HostCommandOpcode::EofillStroke
                );
                let even_odd = matches!(
                    opcode,
                    HostCommandOpcode::Eofill | HostCommandOpcode::EofillStroke
                );
                let bbox = segment_bbox(&segments);
                let blend = tile_blend_mode(style.blend_mode);
                let mut pattern_fill = false;
                let mut pattern_stroke = false;
                if fill {
                    if let Some(selection) = fill_shading {
                        if ink.is_some() {
                            return Err(
                                "vm display list CMYK transparency group shadings are not supported"
                                    .to_string(),
                            );
                        }
                        let alpha = tile_paint_color(style, true)[3];
                        let op = shading_clip_op(
                            vm,
                            selection,
                            bbox,
                            even_odd,
                            segments.clone(),
                            alpha,
                            blend,
                        )?;
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink,
                            convert,
                        )?;
                        pattern_fill = true;
                    } else if let Some(selection) = fill_pattern {
                        let color = cell_paint_color(style, true, ink)?;
                        let op = tiling_pattern_op_with(
                            vm,
                            selection,
                            bbox,
                            segments.clone(),
                            even_odd,
                            color,
                            blend,
                            ink,
                            convert,
                        )?;
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink,
                            convert,
                        )?;
                        pattern_fill = true;
                    }
                }
                if stroke {
                    if let Some(selection) = stroke_shading {
                        if ink.is_some() {
                            return Err(
                                "vm display list CMYK transparency group shadings are not supported"
                                    .to_string(),
                            );
                        }
                        let alpha = tile_paint_color(style, false)[3];
                        let mark = shading_mark_op(vm, selection, bbox, alpha, blend)?;
                        let width = if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        };
                        let op = stroke_pattern_clip_with(
                            width,
                            tile_stroke_style(style),
                            mark,
                            bbox,
                            segments.clone(),
                            even_odd,
                        );
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink,
                            convert,
                        )?;
                        pattern_stroke = true;
                    } else if let Some(selection) = stroke_pattern {
                        let color = cell_paint_color(style, false, ink)?;
                        let mark = tiling_pattern_mark_with(
                            vm, selection, bbox, color, blend, ink, convert,
                        )?;
                        let width = if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        };
                        let op = stroke_pattern_clip_with(
                            width,
                            tile_stroke_style(style),
                            mark,
                            bbox,
                            segments.clone(),
                            even_odd,
                        );
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink,
                            convert,
                        )?;
                        pattern_stroke = true;
                    }
                }
                let path_fill = fill && !pattern_fill;
                let path_stroke = stroke && !pattern_stroke;
                if path_fill || path_stroke {
                    let op = DrawOp::Path {
                        segments,
                        bbox,
                        fill: if path_fill {
                            Some(cell_paint_color(style, true, ink)?)
                        } else {
                            None
                        },
                        stroke: if path_stroke {
                            Some(Box::new(cell_paint_color(style, false, ink)?))
                        } else {
                            None
                        },
                        width: if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        },
                        stroke_style: if path_stroke {
                            tile_stroke_style(style)
                        } else {
                            None
                        },
                        even_odd,
                        glyph: None,
                        rect_aa: false,
                        blend,
                    };
                    push_cell_op(
                        &mut frames,
                        &mut list,
                        op,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        active_soft_mask,
                        ink,
                        convert,
                    )?;
                }
            }
            HostCommandOpcode::ShowImage => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowImage has no style snapshot".to_string());
                };
                let image_id = args[0].max(0.0).trunc() as u32;
                let spec = vm
                    .image_spec(image_id)
                    .ok_or_else(|| nested_image_missing(image_id))?;
                let image = Arc::new(image_data_from_spec(spec)?);
                let mut matrix = [args[1], args[2], args[3], args[4], args[5], args[6]];
                if let Some(base) = base {
                    let combined = tile_matrix(matrix).then(base);
                    matrix = [
                        combined.a as f32,
                        combined.b as f32,
                        combined.c as f32,
                        combined.d as f32,
                        combined.e as f32,
                        combined.f as f32,
                    ];
                }
                let bbox = image_bbox(matrix);
                let fill = tile_paint_color(style, true);
                if ink.is_some()
                    && (image.image_mask
                        || image.color_space != ImageColorSpace::Cmyk
                        || image.palette.is_some())
                {
                    return Err(
                        "vm display list CMYK transparency group image is not DeviceCMYK"
                            .to_string(),
                    );
                }
                let tint = image.image_mask.then_some(fill);
                let op = DrawOp::Image {
                    bbox,
                    image,
                    matrix,
                    tint,
                    ink,
                    intent: 0,
                    bpc: None,
                    alpha: fill[3],
                    blend: tile_blend_mode(style.blend_mode),
                };
                push_cell_op(
                    &mut frames,
                    &mut list,
                    op,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    active_soft_mask,
                    ink,
                    convert,
                )?;
            }
            HostCommandOpcode::ShowShading => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowShading has no style snapshot".to_string());
                };
                if ink.is_some() {
                    return Err(
                        "vm display list CMYK transparency group shadings are not supported"
                            .to_string(),
                    );
                }
                let id = args[0].max(0.0).trunc() as u32;
                let mut command_matrix =
                    tile_matrix([args[1], args[2], args[3], args[4], args[5], args[6]]);
                if let Some(base) = base {
                    command_matrix = command_matrix.then(base);
                }
                let op = show_shading_op_at(
                    vm,
                    id,
                    command_matrix,
                    tile_paint_color(style, true)[3],
                    tile_blend_mode(style.blend_mode),
                )?;
                push_cell_op(
                    &mut frames,
                    &mut list,
                    op,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    active_soft_mask,
                    ink,
                    convert,
                )?;
            }
            HostCommandOpcode::ShowText => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowText has no style snapshot".to_string());
                };
                let font_id = args[0].max(0.0).trunc() as u32;
                let code = args[7].max(0.0).trunc() as u32;
                let linear = (
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                    f64::from(args[4]),
                );
                let paint = (f64::from(args[5]), f64::from(args[6]));
                let ctm = cell_ctm(style.ctm, base);
                let render_mode = text.render_mode();
                let context = TextGlyphContext::from_cell(style, ctm, render_mode, ink)?;
                let mut sink = TextSink::new_in(
                    &mut frames,
                    &mut list,
                    active_soft_mask,
                    &mut soft_mask_cache,
                    base,
                    ink,
                );
                text.emit_glyph(vm, &mut sink, context, font_id, code, linear, paint)?;
            }
            HostCommandOpcode::ShowTextWide => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowTextWide has no style snapshot".to_string());
                };
                let font_id = args[0].max(0.0).trunc() as u32;
                let code =
                    ((args[1].max(0.0).trunc() as u32) << 16) | args[2].max(0.0).trunc() as u32;
                let (a, b, c, d, e, f) = pending_text_matrix.take().unwrap_or_else(|| {
                    (
                        f64::from(style.text[7]),
                        f64::from(style.text[8]),
                        f64::from(style.text[9]),
                        f64::from(style.text[10]),
                        f64::from(style.text[11]),
                        f64::from(style.text[12]),
                    )
                });
                let ctm = cell_ctm(style.ctm, base);
                let render_mode = text.render_mode();
                let context = TextGlyphContext::from_cell(style, ctm, render_mode, ink)?;
                let mut sink = TextSink::new_in(
                    &mut frames,
                    &mut list,
                    active_soft_mask,
                    &mut soft_mask_cache,
                    base,
                    ink,
                );
                text.emit_glyph(vm, &mut sink, context, font_id, code, (a, b, c, d), (e, f))?;
            }
            HostCommandOpcode::SetTextMatrix => {
                pending_text_matrix = Some((
                    f64::from(args[0]),
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                    f64::from(args[4]),
                    f64::from(args[5]),
                ));
            }
            HostCommandOpcode::EndText => {}
            HostCommandOpcode::Clip | HostCommandOpcode::Eoclip => {
                let Some(style) = &command.style else {
                    return Err(format!("vm nested output {opcode:?} has no style snapshot"));
                };
                if raw.is_empty() {
                    index += 1;
                    continue;
                }
                let ctm = cell_ctm(style.ctm, base);
                let even_odd = opcode == HostCommandOpcode::Eoclip;
                let segments = transform_segments(&raw, ctm);
                raw.clear();
                let bbox = segment_bbox(&segments);
                let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
                frames.push(OutputFrame {
                    group: None,
                    clip: Some(ClipFrame {
                        bbox,
                        segments: segments.into(),
                        even_odd,
                    }),
                    ops: Vec::new(),
                });
            }
            HostCommandOpcode::SaveState => {
                save_depths.push(frames.len());
                state_saves.push(CellStateSave {
                    fill_shading,
                    stroke_shading,
                    fill_pattern,
                    stroke_pattern,
                    active_soft_mask,
                });
            }
            HostCommandOpcode::RestoreState => {
                if let Some(depth) = save_depths.pop() {
                    if let Some(mask) = close_cell_frames_to(
                        &mut frames,
                        &mut list,
                        depth,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        convert,
                    )? {
                        active_soft_mask = mask;
                    }
                }
                if let Some(saved) = state_saves.pop() {
                    fill_shading = saved.fill_shading;
                    stroke_shading = saved.stroke_shading;
                    fill_pattern = saved.fill_pattern;
                    stroke_pattern = saved.stroke_pattern;
                    active_soft_mask = saved.active_soft_mask;
                }
            }
            HostCommandOpcode::SetFillShading => {
                fill_shading = Some(shading_selection(args).translated(base));
                fill_pattern = None;
            }
            HostCommandOpcode::SetStrokeShading => {
                stroke_shading = Some(shading_selection(args).translated(base));
                stroke_pattern = None;
            }
            HostCommandOpcode::SetFillPattern => {
                fill_pattern = Some(pattern_selection(args).translated(base));
                fill_shading = None;
            }
            HostCommandOpcode::SetStrokePattern => {
                stroke_pattern = Some(pattern_selection(args).translated(base));
                stroke_shading = None;
            }
            HostCommandOpcode::SetFillColor => {
                fill_shading = None;
                fill_pattern = None;
            }
            HostCommandOpcode::SetStrokeColor => {
                stroke_shading = None;
                stroke_pattern = None;
            }
            HostCommandOpcode::SetSoftMask => {
                active_soft_mask = Some(args[0].max(0.0).trunc() as u32);
            }
            HostCommandOpcode::ClearSoftMask => active_soft_mask = None,
            HostCommandOpcode::BeginGroup => {
                let flags = args[0].max(0.0).trunc() as u32;
                if flags & 16 != 0 {
                    if ink.is_some() {
                        return Err("nested CMYK transparency groups are not supported".to_string());
                    }
                    let Some(style) = &command.style else {
                        return Err(
                            "vm nested output CMYK BeginGroup has no style snapshot".to_string()
                        );
                    };
                    let Some(end) = find_group_end(commands, index) else {
                        return Err("vm nested output CMYK BeginGroup has no EndGroup".to_string());
                    };
                    let inner = &commands[index + 1..end];
                    let cmy = convert_cell_commands(
                        inner,
                        vm,
                        base,
                        force_outline_text,
                        Some(InkPass::Cmy),
                    )?;
                    let k = convert_cell_commands(
                        inner,
                        vm,
                        base,
                        force_outline_text,
                        Some(InkPass::K),
                    )?;
                    let alpha = tile_paint_color(style, true)[3];
                    let blend = tile_blend_mode(style.blend_mode);
                    let previous_mask = active_soft_mask;
                    let op = DrawOp::CmykGroup {
                        alpha,
                        blend,
                        cmy: cmy.ops,
                        k: k.ops,
                        icc: None,
                        intent: 0,
                        bpc: None,
                    };
                    push_cell_op(
                        &mut frames,
                        &mut list,
                        op,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        previous_mask,
                        ink,
                        convert,
                    )?;
                    active_soft_mask = previous_mask;
                    index = end + 1;
                    continue;
                }
                let previous_mask = active_soft_mask;
                active_soft_mask = None;
                frames.push(cell_group_frame(
                    command.style.as_ref(),
                    flags,
                    previous_mask,
                ));
            }
            HostCommandOpcode::EndGroup => {
                let group_index = frames
                    .iter()
                    .rposition(|frame| frame.group.is_some())
                    .ok_or_else(|| nested_cell_op_unsupported(opcode))?;
                if let Some(mask) = close_cell_frames_to(
                    &mut frames,
                    &mut list,
                    group_index + 1,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    convert,
                )? {
                    active_soft_mask = mask;
                }
                let frame = frames
                    .pop()
                    .ok_or_else(|| nested_cell_op_unsupported(opcode))?;
                if let Some(mask) = close_cell_output_frame(
                    &mut frames,
                    &mut list,
                    frame,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    convert,
                )? {
                    active_soft_mask = mask;
                }
            }
            HostCommandOpcode::BeginText
            | HostCommandOpcode::SetFont
            | HostCommandOpcode::Concat
            | HostCommandOpcode::SetFillColorSpace
            | HostCommandOpcode::SetStrokeColorSpace
            | HostCommandOpcode::SetLineWidth
            | HostCommandOpcode::SetLineCap
            | HostCommandOpcode::SetLineJoin
            | HostCommandOpcode::SetMiterLimit
            | HostCommandOpcode::SetDash
            | HostCommandOpcode::SetFlat
            | HostCommandOpcode::SetStrokeAdjust
            | HostCommandOpcode::SetOverprint => {}
            HostCommandOpcode::SetPageDevice | HostCommandOpcode::ShowPage => {
                return Err(nested_cell_op_unsupported(opcode))
            }
        }
        index += 1;
    }
    text.flush_clip(&mut frames);
    close_cell_frames_to(
        &mut frames,
        &mut list,
        0,
        vm,
        &mut soft_mask_cache,
        base,
        convert,
    )?;
    Ok(list)
}

fn wrap_mark_op_with(
    vm: &Vm<()>,
    op: DrawOp,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    ink: Option<InkPass>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    if let Some(mask_id) = active_soft_mask {
        if ink.is_some() {
            return Err(
                "soft masks inside a CMYK transparency group are not supported".to_string(),
            );
        }
        let mask = vm
            .soft_mask_spec(mask_id)
            .ok_or_else(|| format!("vm display list soft mask {mask_id} is not registered"))?;
        soft_mask_op_with_base(vm, mask, cache, mask_id, base, vec![op], convert)
    } else {
        Ok(op)
    }
}

fn push_cell_op(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    active_soft_mask: Option<u32>,
    ink: Option<InkPass>,
    convert: CellConverter,
) -> Result<(), String> {
    let op = wrap_mark_op_with(vm, op, active_soft_mask, cache, base, ink, convert)?;
    push_output_op(frames, list, op);
    Ok(())
}

fn soft_mask_op_with_base(
    vm: &Vm<()>,
    mask: &VmSoftMask,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    mask_id: u32,
    base: Option<crate::Matrix>,
    ops: Vec<DrawOp>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let mask_list = if let Some((_, existing)) = cache.iter().find(|(id, _)| *id == mask_id) {
        Arc::clone(existing)
    } else {
        let converted = Arc::new(convert(&mask.commands, vm, base, false, None)?);
        cache.push((mask_id, Arc::clone(&converted)));
        converted
    };
    Ok(DrawOp::SoftMask {
        mask: mask_list,
        luminance: mask.luminosity,
        blend: BlendMode::Normal,
        transfer: mask.transfer.map(Arc::new),
        backdrop: mask.backdrop,
        ops,
    })
}

pub(super) fn soft_mask_op(
    vm: &Vm<()>,
    mask: &VmSoftMask,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    mask_id: u32,
    ops: Vec<DrawOp>,
) -> Result<DrawOp, String> {
    soft_mask_op_with_base(vm, mask, cache, mask_id, None, ops, convert_cell_commands)
}

pub(super) fn push_mark_op(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
) -> Result<(), String> {
    push_mark_op_with(
        frames,
        list,
        op,
        vm,
        active_soft_mask,
        cache,
        None,
        None,
        convert_cell_commands,
    )
}

fn push_mark_op_with(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    ink: Option<InkPass>,
    convert: CellConverter,
) -> Result<(), String> {
    let op = wrap_mark_op_with(vm, op, active_soft_mask, cache, base, ink, convert)?;
    push_output_op(frames, list, op);
    Ok(())
}

fn tiling_pattern_mark_with(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    color: [f32; 4],
    blend: BlendMode,
    ink: Option<InkPass>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let pattern = vm
        .pattern_spec(selection.id)
        .ok_or_else(|| format!("vm display list pattern {} is not registered", selection.id))?;
    let cell_ink = if pattern.colored { ink } else { None };
    let cell = Arc::new(convert(
        &pattern.commands,
        vm,
        Some(selection.matrix),
        !pattern.colored,
        cell_ink,
    )?);
    let pattern_data = Arc::new(TilingPatternData {
        cell,
        matrix: [
            selection.matrix.a as f32,
            selection.matrix.b as f32,
            selection.matrix.c as f32,
            selection.matrix.d as f32,
            selection.matrix.e as f32,
            selection.matrix.f as f32,
        ],
        bbox: pattern.bbox,
        x_step: pattern.x_step,
        y_step: pattern.y_step,
        colored: pattern.colored,
    });
    Ok(DrawOp::TilingPattern {
        bbox,
        pattern: pattern_data,
        tint: (!pattern.colored).then(|| [color[0], color[1], color[2], 1.0]),
        alpha: color[3].clamp(0.0, 1.0),
        blend,
    })
}

pub(super) fn tiling_pattern_mark(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let color = paint_color(vm, fill);
    tiling_pattern_mark_with(
        vm,
        selection,
        bbox,
        color,
        blend_mode(vm),
        None,
        convert_cell_commands,
    )
}

fn tiling_pattern_op_with(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
    color: [f32; 4],
    blend: BlendMode,
    ink: Option<InkPass>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let op = tiling_pattern_mark_with(vm, selection, bbox, color, blend, ink, convert)?;
    let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![op],
    })
}

pub(super) fn tiling_pattern_op(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> Result<DrawOp, String> {
    let color = paint_color(vm, true);
    tiling_pattern_op_with(
        vm,
        selection,
        bbox,
        segments,
        even_odd,
        color,
        blend_mode(vm),
        None,
        convert_cell_commands,
    )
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
    text_stroke_style_values(cap, join, miter_limit, dash, dash_offset, ctm)
}

fn text_stroke_style_values(
    cap: StrokeCap,
    join: StrokeJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
    ctm: crate::Matrix,
) -> Option<Arc<StrokeStyle>> {
    let miter_limit = if miter_limit >= 1.0 {
        miter_limit
    } else {
        10.0
    };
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
