//! The content-stream interpreter for text operators.
//!
//! This is deliberately a slice: text state and text placement only.  Graphics
//! operators are recognised and ignored until M2, and a Type0/CID font is
//! flagged rather than guessed at.  The output is a [`LayoutPage`] in PDF user
//! space, ready for the pdfium/pdf.js diff harness.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use skrifa::outline::OutlinePen;
use torcular_layout::{LayoutPage, PageBox, Point, Rect};
use torcular_render::{
    BlendMode, DisplayList, DrawOp, ImageColorSpace, ImageData, ImageFilter, PathSegment,
    ShadingData, ShadingKind,
};
use torcular_syntax::lopdf::content::Content;
use torcular_syntax::lopdf::decode_text_string;
use torcular_syntax::{Document, Object, ObjectId};

use crate::font::Font;
use crate::{is_rtl_char, ContentInterpreter, GlyphInput, Matrix, TextState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterpretError {
    pub message: String,
}

impl std::fmt::Display for InterpretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InterpretError {}

struct GraphicsState {
    ctm: Matrix,
    text_state: TextState,
    font: Option<Font>,
    fill: [f32; 4],
    stroke: [f32; 4],
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
    frame_depth: usize,
}

#[derive(Clone, Debug)]
struct ExtGState {
    fill_alpha: f32,
    stroke_alpha: f32,
    soft_mask: Option<FormData>,
    soft_mask_luminosity: bool,
}

#[derive(Clone, Debug)]
struct FormData {
    content: Arc<Vec<u8>>,
    matrix: Matrix,
    group_alpha: Option<f32>,
    group_blend: BlendMode,
    fonts: BTreeMap<Vec<u8>, Font>,
    images: BTreeMap<Vec<u8>, Arc<ImageData>>,
    extgstates: BTreeMap<Vec<u8>, ExtGState>,
    shadings: BTreeMap<Vec<u8>, Arc<ShadingData>>,
    properties: BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
    color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    forms: BTreeMap<Vec<u8>, Arc<FormData>>,
}

#[derive(Clone, Debug)]
struct PatternData {
    form: Arc<FormData>,
    bbox: [f64; 4],
    x_step: f64,
    y_step: f64,
}

#[derive(Clone, Debug)]
struct ShadingPatternData {
    shading: Arc<ShadingData>,
    matrix: Matrix,
}

type PatternMaps = (
    BTreeMap<Vec<u8>, Arc<PatternData>>,
    BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
);

struct Frame {
    clip: Option<Rect>,
    clip_segments: Option<Vec<PathSegment>>,
    alpha: Option<f32>,
    blend: BlendMode,
    soft_mask: Option<Arc<DisplayList>>,
    soft_mask_luminosity: bool,
    ops: Vec<DrawOp>,
}

/// An `ActualText` replacement spanning one `BDC`/`EMC` pair.  The glyphs are
/// kept until the span closes so the replacement replaces the whole run,
/// including any glyphs emitted by nested text operators.
struct MarkedSpan {
    start: usize,
    actual: String,
    origin: Option<Point>,
}

struct HiddenState {
    stack: Vec<GraphicsState>,
    ctm: Matrix,
    text_state: TextState,
    text_matrix: Matrix,
    line_matrix: Matrix,
    font: Option<Font>,
    path: Vec<PathSegment>,
    pending_clip: Option<(Rect, Vec<PathSegment>)>,
    current_point: Option<Point>,
    subpath_start: Option<Point>,
    fill: [f32; 4],
    stroke: [f32; 4],
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
    frame_depth: usize,
    marked_stack: Vec<Option<MarkedSpan>>,
}

pub struct Interpreter {
    core: ContentInterpreter,
    line_matrix: Matrix,
    fonts: BTreeMap<Vec<u8>, Font>,
    properties: BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
    color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    patterns: BTreeMap<Vec<u8>, Arc<PatternData>>,
    shading_patterns: BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
    fill_pattern: Option<Arc<PatternData>>,
    stroke_pattern: Option<Arc<PatternData>>,
    fill_shading_pattern: Option<Arc<ShadingPatternData>>,
    stroke_shading_pattern: Option<Arc<ShadingPatternData>>,
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    current_font: Option<Font>,
    stack: Vec<GraphicsState>,
    diagnostics: Vec<String>,
    images: BTreeMap<Vec<u8>, Arc<ImageData>>,
    extgstates: BTreeMap<Vec<u8>, ExtGState>,
    shadings: BTreeMap<Vec<u8>, Arc<ShadingData>>,
    forms: BTreeMap<Vec<u8>, Arc<FormData>>,
    hidden_ocgs: BTreeSet<Vec<u8>>,
    hidden_depth: usize,
    hidden_state: Option<HiddenState>,
    form_depth: usize,
    marked_stack: Vec<Option<MarkedSpan>>,
    frames: Vec<Frame>,
    pending_clip: Option<(Rect, Vec<PathSegment>)>,
    path: Vec<PathSegment>,
    current_point: Option<Point>,
    subpath_start: Option<Point>,
    fill: [f32; 4],
    stroke: [f32; 4],
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
}

impl Interpreter {
    /// Builds an interpreter for one page.  Font resources are resolved once,
    /// before the content stream runs, and stored as owned metrics.
    pub fn for_page(doc: &Document, page_id: ObjectId, page_index: u32, page_box: PageBox) -> Self {
        Self::for_page_with_search(
            doc,
            page_id,
            page_index,
            page_box,
            &crate::substitute::FontSearch::default(),
        )
    }

    /// Builds an interpreter with an explicit substitute-font search
    /// configuration.
    pub fn for_page_with_search(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
    ) -> Self {
        let fonts = page_fonts_with_search(doc, page_id, search);
        let properties = collect_properties(doc, page_id);
        let color_spaces = collect_color_spaces(doc, page_id);

        let images = collect_images(doc, page_id);
        let extgstates = collect_extgstates(doc, page_id, search);
        let shadings = collect_shadings(doc, page_id);
        let forms = collect_forms(doc, page_id, search);
        let (patterns, shading_patterns) = collect_patterns(doc, page_id, search);

        Self {
            core: ContentInterpreter::new(LayoutPage::new(page_index, page_box)),
            line_matrix: Matrix::IDENTITY,
            fonts,
            properties,
            color_spaces,
            patterns,
            shading_patterns,
            fill_pattern: None,
            stroke_pattern: None,
            fill_shading_pattern: None,
            stroke_shading_pattern: None,
            fill_space: PdfColorSpace::Gray,
            stroke_space: PdfColorSpace::Gray,
            current_font: None,
            stack: Vec::new(),
            diagnostics: Vec::new(),
            images,
            extgstates,
            shadings,
            forms,
            hidden_ocgs: hidden_ocg_names(doc),
            hidden_depth: 0,
            hidden_state: None,
            form_depth: 0,
            marked_stack: Vec::new(),
            frames: vec![Frame {
                clip: None,
                clip_segments: None,
                alpha: None,
                blend: BlendMode::Normal,
                soft_mask: None,
                soft_mask_luminosity: false,
                ops: Vec::new(),
            }],
            pending_clip: None,
            path: Vec::new(),
            current_point: None,
            subpath_start: None,
            fill: [0.0, 0.0, 0.0, 1.0],
            stroke: [0.0, 0.0, 0.0, 1.0],
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            line_width: 1.0,
        }
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    pub fn run(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        let content = Content::decode(content).map_err(|err| InterpretError {
            message: format!("content stream decode failed: {err}"),
        })?;
        self.run_operations(&content.operations)
    }

    /// Paints annotation appearance streams on top of page content.
    ///
    /// Text extraction deliberately excludes these appearances; rendering and
    /// viewers include them.  `layout dump` therefore does not call this.
    pub fn run_annotations(
        &mut self,
        doc: &Document,
        page_id: ObjectId,
        search: &crate::substitute::FontSearch,
    ) -> Result<(), InterpretError> {
        let page = doc.get_dictionary(page_id).map_err(|err| InterpretError {
            message: format!("page dictionary read failed: {err}"),
        })?;
        let Ok(annots) = page.get_deref(b"Annots", doc).and_then(Object::as_array) else {
            return Ok(());
        };
        for object in annots {
            let annotation = match object {
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(annotation) = annotation else {
                continue;
            };
            let flags = annotation.get(b"F").and_then(Object::as_i64).unwrap_or(0);
            // Invisible, hidden and NoView annotations do not paint on screen.
            if flags & 0x23 != 0 {
                continue;
            }
            let Some(rect) = annotation.get_deref(b"Rect", doc).ok().and_then(|object| {
                let array = object.as_array().ok()?;
                let values = array
                    .iter()
                    .filter_map(|value| {
                        doc.dereference(value)
                            .ok()
                            .and_then(|(_, value)| value.as_float().ok())
                    })
                    .collect::<Vec<_>>();
                (values.len() == 4).then(|| {
                    Rect::new(
                        (f64::from(values[0]) * 1_000_000.0).round() as i64,
                        (f64::from(values[1]) * 1_000_000.0).round() as i64,
                        (f64::from(values[2]) * 1_000_000.0).round() as i64,
                        (f64::from(values[3]) * 1_000_000.0).round() as i64,
                    )
                })
            }) else {
                continue;
            };
            let Some(appearance) = annotation
                .get_deref(b"AP", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
            else {
                continue;
            };
            let Ok(normal) = appearance.get_deref(b"N", doc) else {
                continue;
            };
            let stream = match normal {
                Object::Dictionary(states) => annotation
                    .get(b"AS")
                    .and_then(Object::as_name)
                    .ok()
                    .and_then(|state| states.get(state).ok())
                    .and_then(|value| dereference_stream(doc, value))
                    .or_else(|| {
                        states
                            .get(b"Off")
                            .ok()
                            .and_then(|value| dereference_stream(doc, value))
                    })
                    .or_else(|| {
                        states
                            .iter()
                            .find_map(|(_, value)| dereference_stream(doc, value))
                    }),
                _ => dereference_stream(doc, normal),
            };
            let Some(stream) = stream else {
                continue;
            };
            let Some(form) = form_data(doc, stream, 0, search) else {
                continue;
            };
            let bbox = stream
                .dict
                .get_deref(b"BBox", doc)
                .ok()
                .and_then(|object| object.as_array().ok())
                .and_then(|array| {
                    let values = array
                        .iter()
                        .filter_map(|value| {
                            doc.dereference(value)
                                .ok()
                                .and_then(|(_, value)| value.as_float().ok())
                        })
                        .collect::<Vec<_>>();
                    (values.len() == 4).then(|| {
                        Rect::new(
                            (f64::from(values[0]) * 1_000_000.0).round() as i64,
                            (f64::from(values[1]) * 1_000_000.0).round() as i64,
                            (f64::from(values[2]) * 1_000_000.0).round() as i64,
                            (f64::from(values[3]) * 1_000_000.0).round() as i64,
                        )
                    })
                });
            let Some(bbox) = bbox else {
                continue;
            };
            let transformed = transformed_bbox(bbox, form.matrix);
            if transformed.width() <= 0 || transformed.height() <= 0 {
                continue;
            }
            let scale_x = rect.width() as f64 / transformed.width() as f64;
            let scale_y = rect.height() as f64 / transformed.height() as f64;
            let extra = Matrix::new(
                scale_x,
                0.0,
                0.0,
                scale_y,
                rect.left as f64 / 1_000_000.0 - transformed.left as f64 / 1_000_000.0 * scale_x,
                rect.bottom as f64 / 1_000_000.0
                    - transformed.bottom as f64 / 1_000_000.0 * scale_y,
            );
            self.frames.push(Frame {
                clip: Some(rect),
                clip_segments: None,
                alpha: None,
                blend: BlendMode::Normal,
                soft_mask: None,
                soft_mask_luminosity: false,
                ops: Vec::new(),
            });
            self.run_form_with_matrix(&form, extra);
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        }
        Ok(())
    }

    pub fn run_page(&mut self, doc: &Document, page_id: ObjectId) -> Result<(), InterpretError> {
        let content = doc.get_page_content(page_id);
        self.run(&content)
    }

    pub fn finish_page(mut self) -> (LayoutPage, DisplayList) {
        self.core.page.group();
        let display_list = self.take_display_list();
        (self.core.page, display_list)
    }

    fn take_display_list(&mut self) -> DisplayList {
        while self.frames.len() > 1 {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }
        let frame = self.frames.pop().expect("a base frame always exists");
        DisplayList { ops: frame.ops }
    }

    fn build_form_display_list(&mut self, form: &FormData) -> Option<DisplayList> {
        let saved_frames = std::mem::replace(
            &mut self.frames,
            vec![Frame {
                clip: None,
                clip_segments: None,
                alpha: None,
                blend: BlendMode::Normal,
                soft_mask: None,
                soft_mask_luminosity: false,
                ops: Vec::new(),
            }],
        );
        let saved_ctm = self.core.ctm;
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_font = self.current_font.clone();
        let saved_path = std::mem::take(&mut self.path);
        let saved_pending = self.pending_clip.take();
        let saved_glyphs = self.core.page.glyphs.len();
        let saved_text_matrix = self.core.text_matrix;
        let saved_line_matrix = self.line_matrix;
        let saved_fill = self.fill;
        let saved_stroke = self.stroke;
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_line_width = self.line_width;
        let saved_form_depth = self.form_depth;
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        self.core.ctm = form.matrix.then(saved_ctm);
        let result = self
            .run(&form.content)
            .ok()
            .map(|()| self.take_display_list());

        self.frames = saved_frames;
        self.core.ctm = saved_ctm;
        self.stack = saved_stack;
        self.current_font = saved_font;
        self.path = saved_path;
        self.pending_clip = saved_pending;
        self.core.page.glyphs.truncate(saved_glyphs);
        self.core.text_matrix = saved_text_matrix;
        self.line_matrix = saved_line_matrix;
        self.fill = saved_fill;
        self.stroke = saved_stroke;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.line_width = saved_line_width;
        self.form_depth = saved_form_depth;
        self.marked_stack = saved_marked_stack;
        result
    }

    /// Execute a form XObject in its own graphics state.
    ///
    /// ISO 32000-1 §8.10.1 saves the graphics state before a form runs and
    /// restores it afterwards.  A form is allowed to leave `q`/`Q` unbalanced
    /// (damaged writers do), so its internal stack must not become the caller's
    /// stack; otherwise a later `Q` pops the wrong state and the form's CTM
    /// leaks into the rest of the page.
    fn run_form(&mut self, form: &FormData) {
        self.run_form_with_matrix(form, Matrix::IDENTITY);
    }

    fn run_form_with_matrix(&mut self, form: &FormData, extra: Matrix) {
        let saved_ctm = self.core.ctm;
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_text_matrix = self.core.text_matrix;
        let saved_line_matrix = self.line_matrix;
        let saved_text_state = self.core.text_state;
        let saved_font = self.current_font.clone();
        let saved_path = std::mem::take(&mut self.path);
        let saved_pending_clip = self.pending_clip.take();
        let saved_current_point = self.current_point;
        let saved_subpath_start = self.subpath_start;
        let saved_fill = self.fill;
        let saved_stroke = self.stroke;
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_line_width = self.line_width;
        let saved_frame_depth = self.frames.len();
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        let merged_fonts = merge_resources(&self.fonts, &form.fonts);
        let saved_fonts = std::mem::replace(&mut self.fonts, merged_fonts);
        let merged_images = merge_resources(&self.images, &form.images);
        let saved_images = std::mem::replace(&mut self.images, merged_images);
        let merged_extgstates = merge_resources(&self.extgstates, &form.extgstates);
        let saved_extgstates = std::mem::replace(&mut self.extgstates, merged_extgstates);
        let merged_shadings = merge_resources(&self.shadings, &form.shadings);
        let saved_shadings = std::mem::replace(&mut self.shadings, merged_shadings);
        let merged_properties = merge_resources(&self.properties, &form.properties);
        let saved_properties = std::mem::replace(&mut self.properties, merged_properties);
        let merged_color_spaces = merge_resources(&self.color_spaces, &form.color_spaces);
        let saved_color_spaces = std::mem::replace(&mut self.color_spaces, merged_color_spaces);
        let merged_forms = merge_resources(&self.forms, &form.forms);
        let saved_forms = std::mem::replace(&mut self.forms, merged_forms);

        self.core.ctm = form.matrix.then(extra).then(saved_ctm);
        if let Some(alpha) = form.group_alpha.filter(|a| *a < 0.999) {
            self.frames.push(Frame {
                clip: None,
                clip_segments: None,
                alpha: Some(alpha),
                blend: form.group_blend,
                soft_mask: None,
                soft_mask_luminosity: false,
                ops: Vec::new(),
            });
            let _ = self.run(&form.content);
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        } else {
            let _ = self.run(&form.content);
        }
        while self.frames.len() > saved_frame_depth {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }

        self.fonts = saved_fonts;
        self.images = saved_images;
        self.extgstates = saved_extgstates;
        self.shadings = saved_shadings;
        self.properties = saved_properties;
        self.color_spaces = saved_color_spaces;
        self.forms = saved_forms;

        self.core.ctm = saved_ctm;
        self.stack = saved_stack;
        self.core.text_matrix = saved_text_matrix;
        self.line_matrix = saved_line_matrix;
        self.core.text_state = saved_text_state;
        self.current_font = saved_font;
        self.path = saved_path;
        self.pending_clip = saved_pending_clip;
        self.current_point = saved_current_point;
        self.subpath_start = saved_subpath_start;
        self.fill = saved_fill;
        self.stroke = saved_stroke;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.line_width = saved_line_width;
        self.marked_stack = saved_marked_stack;
    }

    fn enter_hidden(&mut self) {
        if self.hidden_depth > 0 {
            self.hidden_depth += 1;
            return;
        }
        self.hidden_state = Some(HiddenState {
            stack: std::mem::take(&mut self.stack),
            ctm: self.core.ctm,
            text_state: self.core.text_state,
            text_matrix: self.core.text_matrix,
            line_matrix: self.line_matrix,
            font: self.current_font.clone(),
            path: std::mem::take(&mut self.path),
            pending_clip: self.pending_clip.take(),
            current_point: self.current_point,
            subpath_start: self.subpath_start,
            fill: self.fill,
            stroke: self.stroke,
            fill_alpha: self.fill_alpha,
            stroke_alpha: self.stroke_alpha,
            line_width: self.line_width,
            frame_depth: self.frames.len(),
            marked_stack: std::mem::take(&mut self.marked_stack),
        });
        self.hidden_depth = 1;
    }

    fn leave_hidden(&mut self) {
        if self.hidden_depth == 0 {
            return;
        }
        self.hidden_depth -= 1;
        if self.hidden_depth > 0 {
            return;
        }
        if let Some(state) = self.hidden_state.take() {
            self.frames.truncate(state.frame_depth);
            self.stack = state.stack;
            self.core.ctm = state.ctm;
            self.core.text_state = state.text_state;
            self.core.text_matrix = state.text_matrix;
            self.line_matrix = state.line_matrix;
            self.current_font = state.font;
            self.path = state.path;
            self.pending_clip = state.pending_clip;
            self.current_point = state.current_point;
            self.subpath_start = state.subpath_start;
            self.fill = state.fill;
            self.stroke = state.stroke;
            self.fill_alpha = state.fill_alpha;
            self.stroke_alpha = state.stroke_alpha;
            self.line_width = state.line_width;
            self.marked_stack = state.marked_stack;
        }
    }

    fn optional_content_is_hidden(&self, dict: &torcular_syntax::Dictionary) -> bool {
        let is_ocg = dict
            .get(b"Type")
            .and_then(Object::as_name)
            .is_ok_and(|name| name == b"OCG");
        if !is_ocg {
            return false;
        }
        dict.get(b"Name")
            .and_then(Object::as_str)
            .is_ok_and(|name| self.hidden_ocgs.contains(name))
    }

    fn push_op(&mut self, op: DrawOp) {
        if self.hidden_depth > 0 {
            return;
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.ops.push(op);
        }
    }

    fn push_frame_to_parent(&mut self, frame: Frame) {
        if self.hidden_depth > 0 {
            return;
        }
        let op = if let Some(mask) = frame.soft_mask {
            DrawOp::SoftMask {
                mask,
                luminance: frame.soft_mask_luminosity,
                ops: frame.ops,
            }
        } else if let Some(alpha) = frame.alpha {
            DrawOp::Group {
                alpha,
                blend: frame.blend,
                ops: frame.ops,
            }
        } else if let Some(clip) = frame.clip {
            DrawOp::Clip {
                bbox: clip,
                segments: frame.clip_segments.unwrap_or_default(),
                ops: frame.ops,
            }
        } else {
            if let Some(parent) = self.frames.last_mut() {
                parent.ops.extend(frame.ops);
            }
            return;
        };
        if let Some(parent) = self.frames.last_mut() {
            parent.ops.push(op);
        }
    }

    pub fn finish(self) -> LayoutPage {
        self.finish_page().0
    }

    fn run_operations(
        &mut self,
        operations: &[torcular_syntax::lopdf::content::Operation],
    ) -> Result<(), InterpretError> {
        for operation in operations {
            self.run_operation(operation);
        }
        Ok(())
    }

    fn run_operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        if self.hidden_depth > 0 {
            match operation.operator.as_str() {
                "BDC" | "BMC" => {
                    self.hidden_depth += 1;
                    return;
                }
                "EMC" => {
                    self.leave_hidden();
                    return;
                }
                _ => {}
            }
        }
        match operation.operator.as_str() {
            "q" => self.stack.push(GraphicsState {
                ctm: self.core.ctm,
                text_state: self.core.text_state,
                font: self.current_font.clone(),
                fill: self.fill,
                stroke: self.stroke,
                fill_alpha: self.fill_alpha,
                stroke_alpha: self.stroke_alpha,
                line_width: self.line_width,
                frame_depth: self.frames.len(),
            }),
            "Q" => {
                if let Some(state) = self.stack.pop() {
                    self.core.ctm = state.ctm;
                    self.core.text_state = state.text_state;
                    self.current_font = state.font;
                    self.fill = state.fill;
                    self.stroke = state.stroke;
                    self.fill_alpha = state.fill_alpha;
                    self.stroke_alpha = state.stroke_alpha;
                    self.line_width = state.line_width;
                    while self.frames.len() > state.frame_depth {
                        let frame = self.frames.pop().expect("checked above");
                        self.push_frame_to_parent(frame);
                    }
                }
            }
            "cm" => {
                if let Some(matrix) = matrix_from_operands(&operation.operands) {
                    self.core.ctm = matrix.then(self.core.ctm);
                }
            }
            "w" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.line_width = value.max(0.0) as f32;
                }
            }
            "gs" => {
                if let Some(Object::Name(name)) = operation.operands.first() {
                    if let Some(state) = self.extgstates.get(name).cloned() {
                        self.fill_alpha = state.fill_alpha.clamp(0.0, 1.0);
                        self.stroke_alpha = state.stroke_alpha.clamp(0.0, 1.0);
                        if let Some(mask) = state.soft_mask {
                            if let Some(mask_list) = self.build_form_display_list(&mask) {
                                self.frames.push(Frame {
                                    clip: None,
                                    clip_segments: None,
                                    alpha: None,
                                    blend: BlendMode::Normal,
                                    soft_mask: Some(Arc::new(mask_list)),
                                    soft_mask_luminosity: state.soft_mask_luminosity,
                                    ops: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }
            "g" | "G" => {
                if let Some(value) = number(&operation.operands, 0) {
                    let color = [value as f32, value as f32, value as f32, 1.0];
                    if operation.operator == "g" {
                        self.fill = color;
                    } else {
                        self.stroke = color;
                    }
                }
            }
            "rg" | "RG" => {
                let color = [
                    number(&operation.operands, 0).unwrap_or(0.0) as f32,
                    number(&operation.operands, 1).unwrap_or(0.0) as f32,
                    number(&operation.operands, 2).unwrap_or(0.0) as f32,
                    1.0,
                ];
                if operation.operator == "rg" {
                    self.fill = color;
                    self.fill_space = PdfColorSpace::Rgb;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = PdfColorSpace::Rgb;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "k" | "K" => {
                let c = number(&operation.operands, 0).unwrap_or(0.0) as f32;
                let m = number(&operation.operands, 1).unwrap_or(0.0) as f32;
                let y = number(&operation.operands, 2).unwrap_or(0.0) as f32;
                let k = number(&operation.operands, 3).unwrap_or(0.0) as f32;
                let color = [
                    (1.0 - c) * (1.0 - k),
                    (1.0 - m) * (1.0 - k),
                    (1.0 - y) * (1.0 - k),
                    1.0,
                ];
                if operation.operator == "k" {
                    self.fill = color;
                    self.fill_space = PdfColorSpace::Cmyk;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = PdfColorSpace::Cmyk;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "cs" | "CS" => {
                if let Some(Object::Name(name)) = operation.operands.first() {
                    let space = match name.as_slice() {
                        b"DeviceGray" => Some(PdfColorSpace::Gray),
                        b"DeviceRGB" => Some(PdfColorSpace::Rgb),
                        b"DeviceCMYK" => Some(PdfColorSpace::Cmyk),
                        _ => self.color_spaces.get(name).cloned(),
                    };
                    if let Some(space) = space {
                        if operation.operator == "cs" {
                            self.fill_space = space;
                        } else {
                            self.stroke_space = space;
                        }
                    }
                }
            }
            "sc" | "scn" | "SC" | "SCN" => {
                let components = operation
                    .operands
                    .iter()
                    .take_while(|object| !matches!(object, Object::Name(_)))
                    .filter_map(|object| match object {
                        Object::Integer(value) => Some(*value as f32),
                        Object::Real(value) => Some(*value),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let is_fill = matches!(operation.operator.as_str(), "sc" | "scn");
                if !components.is_empty() {
                    let space = if is_fill {
                        &self.fill_space
                    } else {
                        &self.stroke_space
                    };
                    let color = space.to_rgba(&components);
                    if is_fill {
                        self.fill = color;
                    } else {
                        self.stroke = color;
                    }
                }
                let name = operation
                    .operands
                    .iter()
                    .rev()
                    .find_map(|object| object.as_name().ok());
                let pattern = name.and_then(|name| self.patterns.get(name).cloned());
                let shading_pattern =
                    name.and_then(|name| self.shading_patterns.get(name).cloned());
                if let Some(pattern) = pattern {
                    if is_fill {
                        self.fill_pattern = Some(pattern);
                        self.fill_shading_pattern = None;
                    } else {
                        self.stroke_pattern = Some(pattern);
                        self.stroke_shading_pattern = None;
                    }
                } else if let Some(pattern) = shading_pattern {
                    if is_fill {
                        self.fill_shading_pattern = Some(pattern);
                        self.fill_pattern = None;
                    } else {
                        self.stroke_shading_pattern = Some(pattern);
                        self.stroke_pattern = None;
                    }
                } else if !components.is_empty() {
                    if is_fill {
                        self.fill_pattern = None;
                        self.fill_shading_pattern = None;
                        self.fill_shading_pattern = None;
                    } else {
                        self.stroke_pattern = None;
                        self.stroke_shading_pattern = None;
                        self.stroke_shading_pattern = None;
                    }
                }
            }
            "m" => {
                if let Some(point) = self.path_point(&operation.operands, 0) {
                    self.path.push(PathSegment::MoveTo(point));
                    self.current_point = Some(point);
                    self.subpath_start = Some(point);
                }
            }
            "l" => {
                if let Some(point) = self.path_point(&operation.operands, 0) {
                    self.path.push(PathSegment::LineTo(point));
                    self.current_point = Some(point);
                }
            }
            "c" => {
                let control1 = self.path_point(&operation.operands, 0);
                let control2 = self.path_point(&operation.operands, 2);
                let to = self.path_point(&operation.operands, 4);
                if let (Some(control1), Some(control2), Some(to)) = (control1, control2, to) {
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "v" => {
                let control2 = self.path_point(&operation.operands, 0);
                let to = self.path_point(&operation.operands, 2);
                if let (Some(control1), Some(control2), Some(to)) =
                    (self.current_point, control2, to)
                {
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "y" => {
                let control1 = self.path_point(&operation.operands, 0);
                let to = self.path_point(&operation.operands, 2);
                if let (Some(control1), Some(to)) = (control1, to) {
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2: to,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "h" => self.close_path(),
            "re" => self.rectangle_path(&operation.operands),
            "S" => self.emit_path(false, true, false),
            "s" => {
                self.close_path();
                self.emit_path(false, true, false);
            }
            "f" | "F" => self.emit_path(true, false, false),
            "f*" => self.emit_path(true, false, true),
            "B" => self.emit_path(true, true, false),
            "B*" => self.emit_path(true, true, true),
            "b" => {
                self.close_path();
                self.emit_path(true, true, false);
            }
            "b*" => {
                self.close_path();
                self.emit_path(true, true, true);
            }
            "n" => {
                if let Some((clip, segments)) = self.pending_clip.take() {
                    self.frames.push(Frame {
                        clip: Some(clip),
                        clip_segments: Some(segments),
                        alpha: None,
                        blend: BlendMode::Normal,
                        soft_mask: None,
                        soft_mask_luminosity: false,
                        ops: Vec::new(),
                    });
                }
                self.path.clear();
                self.current_point = None;
                self.subpath_start = None;
            }
            "W" | "W*" => {
                if !self.path.is_empty() {
                    self.pending_clip = Some((path_bbox(&self.path), self.path.clone()));
                }
            }
            "sh" => {
                if let Some(Object::Name(name)) = operation.operands.first() {
                    if let Some(shading) = self.shadings.get(name).cloned() {
                        let (bbox, clip, background) = match &shading.kind {
                            ShadingKind::Sampled {
                                bounds,
                                clip,
                                background,
                                ..
                            } => (
                                transform_bbox(
                                    self.core.ctm,
                                    bounds.left as f64 / 1_000_000.0,
                                    bounds.bottom as f64 / 1_000_000.0,
                                    bounds.right as f64 / 1_000_000.0,
                                    bounds.top as f64 / 1_000_000.0,
                                ),
                                clip.as_ref().map(|clip| {
                                    transform_bbox(
                                        self.core.ctm,
                                        clip.left as f64 / 1_000_000.0,
                                        clip.bottom as f64 / 1_000_000.0,
                                        clip.right as f64 / 1_000_000.0,
                                        clip.top as f64 / 1_000_000.0,
                                    )
                                }),
                                *background,
                            ),
                            _ => (self.core.page.page_box.crop, None, None),
                        };
                        if let Some(background) = background {
                            let rect = self.core.page.page_box.crop;
                            self.push_op(DrawOp::Path {
                                segments: vec![
                                    PathSegment::MoveTo(Point::new(rect.left, rect.bottom)),
                                    PathSegment::LineTo(Point::new(rect.right, rect.bottom)),
                                    PathSegment::LineTo(Point::new(rect.right, rect.top)),
                                    PathSegment::LineTo(Point::new(rect.left, rect.top)),
                                    PathSegment::Close,
                                ],
                                bbox: rect,
                                fill: Some(with_alpha(background, self.fill_alpha)),
                                stroke: None,
                                width: 0.0,
                                even_odd: false,
                            });
                        }
                        if let Some(clip) = clip {
                            self.frames.push(Frame {
                                clip: Some(clip),
                                clip_segments: None,
                                alpha: None,
                                blend: BlendMode::Normal,
                                soft_mask: None,
                                soft_mask_luminosity: false,
                                ops: Vec::new(),
                            });
                        }
                        self.push_op(DrawOp::Shading {
                            bbox,
                            shading,
                            alpha: self.fill_alpha,
                        });
                        if clip.is_some() {
                            let frame = self.frames.pop().expect("pushed above");
                            self.push_frame_to_parent(frame);
                        }
                    }
                }
            }
            "Do" => {
                if let Some(Object::Name(name)) = operation.operands.first() {
                    if let Some(image) = self.images.get(name).cloned() {
                        let bbox = unit_square_bbox(self.core.ctm);
                        self.push_op(DrawOp::Image {
                            bbox,
                            image,
                            alpha: self.fill_alpha,
                        });
                    } else if let Some(form) = self.forms.get(name).cloned() {
                        if self.form_depth < 16 {
                            self.form_depth += 1;
                            self.run_form(&form);
                            self.form_depth -= 1;
                        } else {
                            self.diagnostics
                                .push("form XObject recursion limit reached".to_string());
                        }
                    }
                }
            }
            "BDC" | "BMC" => {
                let property = operation.operands.get(1).and_then(|object| match object {
                    Object::Dictionary(dict) => Some(dict),
                    Object::Name(name) => self.properties.get(name),
                    _ => None,
                });
                if property.is_some_and(|dict| self.optional_content_is_hidden(dict)) {
                    self.enter_hidden();
                    return;
                }
                let actual = operation
                    .operands
                    .iter()
                    .rev()
                    .find_map(|object| {
                        let dict = match object {
                            Object::Dictionary(dict) => Some(dict),
                            Object::Name(name) => self.properties.get(name),
                            _ => None,
                        };
                        dict.and_then(|dict| dict.get(b"ActualText").ok())
                            .and_then(|object| decode_text_string(object).ok())
                    })
                    .filter(|text| !text.is_empty());
                self.marked_stack.push(actual.map(|actual| MarkedSpan {
                    start: self.core.page.glyphs.len(),
                    actual,
                    origin: None,
                }));
            }
            "EMC" => {
                if let Some(Some(span)) = self.marked_stack.pop() {
                    self.apply_actual_text(span);
                }
            }
            "BT" => {
                self.core.text_object = self.core.text_object.wrapping_add(1);
                self.core.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {}
            "Tf" => {
                let size = number(&operation.operands, 1)
                    .or_else(|| {
                        (operation.operands.len() == 1)
                            .then(|| number(&operation.operands, 0))
                            .flatten()
                    })
                    .unwrap_or(0.0);
                self.core.text_state.font_size = size;
                if let Some(Object::Name(name)) = operation.operands.first() {
                    match self.fonts.get(name) {
                        Some(font) => self.current_font = Some(font.clone()),
                        None => {
                            // Damaged files routinely reference a missing or
                            // null font resource.  pdfium falls back to
                            // Helvetica metrics; matching that keeps the text
                            // layer usable instead of dropping the whole run.
                            self.current_font = Some(helvetica_font());
                            self.diagnostics.push(format!(
                                "font resource /{} is not in the page resources; using Helvetica",
                                String::from_utf8_lossy(name)
                            ));
                        }
                    }
                } else if self.current_font.is_none() {
                    self.diagnostics
                        .push("Tf without a font name; using Helvetica metrics".to_string());
                    self.current_font = Some(helvetica_font());
                }
            }
            "Tc" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.char_spacing = value;
                }
            }
            "Tw" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
            }
            "Tz" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.h_scale = value / 100.0;
                }
            }
            "TL" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.leading = value;
                }
            }
            "Ts" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.rise = value;
                }
            }
            "Tr" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.render_mode = value.clamp(0.0, 7.0) as u8;
                }
            }
            "Td" => {
                let tx = number(&operation.operands, 0).unwrap_or(0.0);
                let ty = number(&operation.operands, 1).unwrap_or(0.0);
                self.move_text_line(tx, ty);
            }
            "TD" => {
                let tx = number(&operation.operands, 0).unwrap_or(0.0);
                let ty = number(&operation.operands, 1).unwrap_or(0.0);
                self.core.text_state.leading = -ty;
                self.move_text_line(tx, ty);
            }
            "Tm" => {
                if let Some(matrix) = matrix_from_operands(&operation.operands) {
                    self.line_matrix = matrix;
                    self.core.text_matrix = matrix;
                }
            }
            "T*" => self.next_line(),
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_string(bytes);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operation.operands.first() {
                    self.show_array(items);
                }
            }
            "'" => {
                self.next_line();
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_string(bytes);
                }
            }
            "\"" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
                if let Some(value) = number(&operation.operands, 1) {
                    self.core.text_state.char_spacing = value;
                }
                self.next_line();
                if let Some(Object::String(bytes, _)) = operation.operands.get(2) {
                    self.show_string(bytes);
                }
            }
            _ => {}
        }
    }

    fn move_text_line(&mut self, tx: f64, ty: f64) {
        self.line_matrix = Matrix::translate(tx, ty).then(self.line_matrix);
        self.core.text_matrix = self.line_matrix;
    }

    fn next_line(&mut self) {
        self.move_text_line(0.0, -self.core.text_state.leading);
    }

    fn path_point(&self, operands: &[Object], index: usize) -> Option<Point> {
        let x = number(operands, index)?;
        let y = number(operands, index + 1)?;
        let (x, y) = self.core.ctm.apply_xy(x, y);
        Some(Point::new(
            (x * 1_000_000.0).round() as i64,
            (y * 1_000_000.0).round() as i64,
        ))
    }

    fn close_path(&mut self) {
        if self.subpath_start.is_some() && !matches!(self.path.last(), Some(PathSegment::Close)) {
            self.path.push(PathSegment::Close);
            self.current_point = self.subpath_start;
        }
    }

    fn rectangle_path(&mut self, operands: &[Object]) {
        let Some(x) = number(operands, 0) else {
            return;
        };
        let Some(y) = number(operands, 1) else {
            return;
        };
        let Some(width) = number(operands, 2) else {
            return;
        };
        let Some(height) = number(operands, 3) else {
            return;
        };
        let points = [
            (x, y),
            (x + width, y),
            (x + width, y + height),
            (x, y + height),
        ];
        let mut transformed = Vec::with_capacity(4);
        for (x, y) in points {
            let (x, y) = self.core.ctm.apply_xy(x, y);
            transformed.push(Point::new(
                (x * 1_000_000.0).round() as i64,
                (y * 1_000_000.0).round() as i64,
            ));
        }
        self.path.push(PathSegment::MoveTo(transformed[0]));
        for point in &transformed[1..] {
            self.path.push(PathSegment::LineTo(*point));
        }
        self.path.push(PathSegment::Close);
        self.current_point = Some(transformed[0]);
        self.subpath_start = Some(transformed[0]);
    }

    fn emit_path(&mut self, fill: bool, stroke: bool, even_odd: bool) {
        if self.path.is_empty() {
            return;
        }
        let segments = std::mem::take(&mut self.path);
        let bbox = path_bbox(&segments);
        let shading_pattern = fill.then(|| self.fill_shading_pattern.clone()).flatten();
        let pattern = fill.then(|| self.fill_pattern.clone()).flatten();
        let shading_drawn = shading_pattern.as_ref().is_some_and(|shading_pattern| {
            self.emit_shading_pattern(shading_pattern, &segments, bbox)
        });
        if shading_drawn {
            if stroke {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                    width: self.line_width,
                    even_odd,
                });
            }
        } else if let Some(pattern) = pattern {
            self.emit_tiling_pattern(&pattern, &segments, bbox);
            if stroke {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                    width: self.line_width,
                    even_odd,
                });
            }
        } else {
            self.push_op(DrawOp::Path {
                segments,
                bbox,
                fill: fill.then_some(with_alpha(self.fill, self.fill_alpha)),
                stroke: stroke.then_some(with_alpha(self.stroke, self.stroke_alpha)),
                width: self.line_width,
                even_odd,
            });
        }
        if let Some((clip, segments)) = self.pending_clip.take() {
            self.frames.push(Frame {
                clip: Some(clip),
                clip_segments: Some(segments),
                alpha: None,
                blend: BlendMode::Normal,
                soft_mask: None,
                soft_mask_luminosity: false,
                ops: Vec::new(),
            });
        }
        self.current_point = None;
        self.subpath_start = None;
    }

    fn emit_shading_pattern(
        &mut self,
        pattern: &ShadingPatternData,
        segments: &[PathSegment],
        bbox: Rect,
    ) -> bool {
        let ShadingKind::Sampled { bounds, .. } = &pattern.shading.kind else {
            return false;
        };
        let combined = pattern.matrix.then(self.core.ctm);
        let shading_bbox = transform_bbox(
            combined,
            bounds.left as f64 / 1_000_000.0,
            bounds.bottom as f64 / 1_000_000.0,
            bounds.right as f64 / 1_000_000.0,
            bounds.top as f64 / 1_000_000.0,
        );
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            alpha: None,
            blend: BlendMode::Normal,
            soft_mask: None,
            soft_mask_luminosity: false,
            ops: Vec::new(),
        });
        self.push_op(DrawOp::Shading {
            bbox: shading_bbox,
            shading: pattern.shading.clone(),
            alpha: self.fill_alpha,
        });
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
        true
    }

    fn emit_tiling_pattern(&mut self, pattern: &PatternData, segments: &[PathSegment], bbox: Rect) {
        let paint_ctm = self.core.ctm;
        let pattern_to_page = pattern.form.matrix.then(paint_ctm);
        let Some(inverse) = pattern_to_page.inverse() else {
            return;
        };
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in [
            (bbox.left, bbox.bottom),
            (bbox.left, bbox.top),
            (bbox.right, bbox.bottom),
            (bbox.right, bbox.top),
        ] {
            let (px, py) = inverse.apply_xy(x as f64 / 1_000_000.0, y as f64 / 1_000_000.0);
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        let [left, bottom, right, top] = pattern.bbox;
        let first_x = ((min_x - right) / pattern.x_step).floor() as i64;
        let last_x = ((max_x - left) / pattern.x_step).ceil() as i64;
        let first_y = ((min_y - top) / pattern.y_step).floor() as i64;
        let last_y = ((max_y - bottom) / pattern.y_step).ceil() as i64;
        let tiles = (last_x - first_x + 1).saturating_mul(last_y - first_y + 1);
        if tiles <= 0 || tiles > 10_000 {
            return;
        }

        let saved_fill_pattern = self.fill_pattern.take();
        let saved_stroke_pattern = self.stroke_pattern.take();
        let saved_glyphs = self.core.page.glyphs.len();
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            alpha: None,
            blend: BlendMode::Normal,
            soft_mask: None,
            soft_mask_luminosity: false,
            ops: Vec::new(),
        });
        for tile_y in first_y..=last_y {
            for tile_x in first_x..=last_x {
                let offset = Matrix::translate(
                    tile_x as f64 * pattern.x_step,
                    tile_y as f64 * pattern.y_step,
                );
                let saved_ctm = self.core.ctm;
                self.core.ctm = Matrix::IDENTITY;
                self.run_form_with_matrix(&pattern.form, offset.then(saved_ctm));
                self.core.ctm = saved_ctm;
            }
        }
        self.core.page.glyphs.truncate(saved_glyphs);
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
    }

    /// Replaces the glyphs emitted inside an `ActualText` span with one
    /// synthetic glyph per replacement character.  pdfium keeps every
    /// replacement character at the span origin (its bidi pass may reorder
    /// them), so per-character origins are intentionally not advanced.  The
    /// last glyph carries the original run's total advance, which keeps the
    /// following glyph in the same layout run without inventing a gap.
    fn apply_actual_text(&mut self, span: MarkedSpan) {
        let glyphs = &mut self.core.page.glyphs;
        let end = glyphs.len();
        if span.start >= end {
            return;
        }
        let chars: Vec<char> = span.actual.chars().collect();
        if chars.is_empty() {
            return;
        }

        let first = glyphs[span.start].clone();
        let origin = span.origin.unwrap_or(first.origin);
        let total_dx: i64 = glyphs[span.start..end]
            .iter()
            .map(|glyph| glyph.advance.x)
            .sum();
        let total_dy: i64 = glyphs[span.start..end]
            .iter()
            .map(|glyph| glyph.advance.y)
            .sum();
        let count = chars.len() as i64;
        let fallback = (first.font_size.unsigned_abs() / 2) as i64;
        let step_x = if total_dx != 0 {
            total_dx / count
        } else {
            fallback
        };
        let step_y = if total_dy != 0 { total_dy / count } else { 0 };
        let base = base_direction(&span.actual);
        let mut direction = base;

        let mut synthetic = Vec::with_capacity(chars.len());
        for (index, ch) in chars.iter().enumerate() {
            let index = index as i64;
            if is_rtl_char(*ch) {
                direction = torcular_layout::TextDirection::Rtl;
            } else if ch.is_alphabetic() {
                direction = torcular_layout::TextDirection::Ltr;
            }
            let text = if base == torcular_layout::TextDirection::Rtl {
                mirror_bracket(*ch)
            } else {
                *ch
            };
            let mut glyph = first.clone();
            glyph.text = text.to_string();
            glyph.gid = 0;
            glyph.origin = origin;
            glyph.flags.actual_text = true;
            glyph.dir = direction;
            glyph.advance = if index + 1 == count {
                Point::new(total_dx, total_dy)
            } else {
                Point::new(0, 0)
            };

            let left = origin.x + step_x * index;
            let right = origin.x + step_x * (index + 1);
            let bottom = origin.y + step_y * index;
            let top = origin.y + step_y * (index + 1);
            if first.vertical {
                glyph.bbox_tight = Rect::new(
                    first.bbox_tight.left,
                    bottom.min(top),
                    first.bbox_tight.right,
                    bottom.max(top),
                );
                glyph.bbox_loose = Rect::new(
                    first.bbox_loose.left,
                    bottom.min(top),
                    first.bbox_loose.right,
                    bottom.max(top),
                );
            } else {
                glyph.bbox_tight = Rect::new(
                    left.min(right),
                    first.bbox_tight.bottom,
                    left.max(right),
                    first.bbox_tight.top,
                );
                glyph.bbox_loose = Rect::new(
                    left.min(right),
                    first.bbox_loose.bottom,
                    left.max(right),
                    first.bbox_loose.top,
                );
            }
            synthetic.push(glyph);
        }
        glyphs.splice(span.start..end, synthetic);
    }

    fn show_array(&mut self, items: &[Object]) {
        for item in items {
            match item {
                Object::String(bytes, _) => self.show_string(bytes),
                Object::Integer(_) | Object::Real(_) => {
                    if let Ok(value) = item.as_float() {
                        if self.current_font.as_ref().is_some_and(|font| font.vertical) {
                            // In vertical writing a TJ number moves the
                            // text matrix down, not left.
                            let dy = -f64::from(value) / 1000.0 * self.core.text_state.font_size;
                            self.core.text_matrix =
                                Matrix::translate(0.0, dy).then(self.core.text_matrix);
                        } else {
                            let dx = -f64::from(value) / 1000.0
                                * self.core.text_state.font_size
                                * self.core.text_state.h_scale;
                            self.core.text_matrix =
                                Matrix::translate(dx, 0.0).then(self.core.text_matrix);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn show_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.current_font.clone() else {
            return;
        };
        for chunk in font.code_chunks(bytes) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let actual_len = chunk.len() as u8;
            let w_glyph = font.width(code);
            let w_text = w_glyph * font.font_matrix_a;
            let trm = self
                .core
                .text_state
                .rendering_matrix(self.core.text_matrix, self.core.ctm);

            let bbox_tight = transform_bbox(trm, 0.0, font.descent, w_text, font.ascent);
            let bbox_loose = transform_bbox(trm, 0.0, font.bbox[1], w_text, font.bbox[3]);

            let origin_offset = if font.vertical {
                font.vertical_origin(code)
                    .map(|(v1x, v1y)| (-v1x / 1000.0, -v1y / 1000.0))
                    .unwrap_or((0.0, 0.0))
            } else {
                (0.0, 0.0)
            };
            let text_to_user = self.core.text_matrix.then(self.core.ctm);
            let mut pen = GlyphPen::new(
                text_to_user,
                self.core.text_state.h_scale,
                self.core.text_state.rise,
            );
            let has_outline =
                font.outline_to(code, actual_len, self.core.text_state.font_size, &mut pen);
            let glyph_text = font.decode(code, actual_len);
            self.core.record_glyph(GlyphInput {
                text: glyph_text.clone(),
                gid: code,
                font: font.base_name.clone(),
                w_glyph,
                font_matrix_a: font.font_matrix_a,
                tj: 0.0,
                bbox_tight,
                bbox_loose,
                origin_offset,
                word_space: !font.composite && code == 32,
                vertical: font.vertical,
                w_vertical: font.vertical_width(code),
            });
            // `ActualText` is positioned at the first glyph of the marked
            // span.  Capture that origin before the text matrix advances.
            if let Some(Some(span)) = self.marked_stack.last_mut() {
                if span.origin.is_none() {
                    span.origin = self.core.page.glyphs.last().map(|glyph| glyph.origin);
                }
            }

            if self.core.text_state.render_mode != 3 {
                if has_outline && !pen.segments.is_empty() {
                    let bbox = path_bbox(&pen.segments);
                    self.push_op(DrawOp::Path {
                        segments: pen.segments,
                        bbox,
                        fill: Some(with_alpha(self.fill, self.fill_alpha)),
                        stroke: None,
                        width: 0.0,
                        even_odd: false,
                    });
                } else if let Some(glyph) = self.core.page.glyphs.last() {
                    self.push_op(DrawOp::GlyphRun {
                        font: glyph.font.clone(),
                        size: glyph.font_size as f64 / 1_000_000.0,
                        origin: glyph.origin,
                        text: glyph_text,
                        bbox: glyph.bbox_tight,
                    });
                }
            }
        }
    }
}

/// pdfium's fallback for a missing or null font resource.
fn helvetica_font() -> Font {
    Font::helvetica()
}

/// The paragraph direction used for bracket mirroring.  Digits and
/// punctuation are neutral; the first letter with a strong direction wins.
fn base_direction(text: &str) -> torcular_layout::TextDirection {
    for ch in text.chars() {
        if is_rtl_char(ch) {
            return torcular_layout::TextDirection::Rtl;
        }
        if ch.is_alphabetic() {
            return torcular_layout::TextDirection::Ltr;
        }
    }
    torcular_layout::TextDirection::Ltr
}

/// Unicode bracket mirroring, applied when the paragraph resolves RTL.
fn mirror_bracket(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        _ => ch,
    }
}

fn hidden_ocg_names(doc: &Document) -> BTreeSet<Vec<u8>> {
    let Some(catalog) = doc
        .trailer
        .get_deref(b"Root", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return BTreeSet::new();
    };
    let Some(properties) = catalog
        .get_deref(b"OCProperties", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return BTreeSet::new();
    };
    let Some(default) = properties
        .get_deref(b"D", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return BTreeSet::new();
    };
    let names = |key: &[u8]| -> Vec<Vec<u8>> {
        default
            .get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|object| match object {
                        Object::Reference(id) => doc
                            .get_dictionary(*id)
                            .ok()
                            .and_then(|dict| dict.get(b"Name").ok())
                            .and_then(|name| name.as_str().ok())
                            .map(Vec::from),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut hidden = if default
        .get(b"BaseState")
        .and_then(Object::as_name)
        .is_ok_and(|state| state == b"OFF")
    {
        let all = properties
            .get_deref(b"OCGs", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|object| match object {
                        Object::Reference(id) => doc
                            .get_dictionary(*id)
                            .ok()
                            .and_then(|dict| dict.get(b"Name").ok())
                            .and_then(|name| name.as_str().ok())
                            .map(Vec::from),
                        _ => None,
                    })
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        all
    } else {
        BTreeSet::new()
    };
    hidden.extend(names(b"OFF"));
    for name in names(b"ON") {
        hidden.remove(&name);
    }
    hidden
}

fn collect_properties(
    doc: &Document,
    page_id: ObjectId,
) -> BTreeMap<Vec<u8>, torcular_syntax::Dictionary> {
    let mut properties = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_properties(doc, resource, &mut properties);
    }
    properties
}

fn extend_properties(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    properties: &mut BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
) {
    let Ok(entries) = resource
        .get_deref(b"Properties", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if properties.contains_key(name) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        };
        if let Some(dict) = dict {
            properties.insert(name.clone(), dict);
        }
    }
}

fn page_resource_dicts(doc: &Document, page_id: ObjectId) -> Vec<&torcular_syntax::Dictionary> {
    let mut resources = Vec::new();
    let mut current = Some(page_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 64 {
            break;
        }
        depth += 1;
        let Ok(page) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(object) = page.get(b"Resources") {
            match object {
                Object::Dictionary(dict) => resources.push(dict),
                Object::Reference(resource_id) => {
                    if let Ok(dict) = doc.get_dictionary(*resource_id) {
                        resources.push(dict);
                    }
                }
                _ => {}
            }
        }
        current = page.get(b"Parent").and_then(Object::as_reference).ok();
    }
    resources
}

pub fn page_fonts(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Font> {
    page_fonts_with_search(doc, page_id, &crate::substitute::FontSearch::default())
}

/// Resolves a page's font resources with an explicit substitute-font search
/// configuration.
pub fn page_fonts_with_search(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
) -> BTreeMap<Vec<u8>, Font> {
    let mut fonts = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_fonts(doc, resource, search, &mut fonts);
    }
    fonts
}

fn extend_fonts(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Font>,
) {
    let Ok(entries) = resource.get_deref(b"Font", doc).and_then(Object::as_dict) else {
        return;
    };
    for (name, value) in entries.iter() {
        if fonts.contains_key(name) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict {
            fonts.insert(name.clone(), Font::from_dict_with_search(doc, dict, search));
        }
    }
}

fn collect_images(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Arc<ImageData>> {
    let mut images = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_images(doc, resource, &mut images);
    }
    images
}

fn extend_images(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    images: &mut BTreeMap<Vec<u8>, Arc<ImageData>>,
) {
    let Ok(xobjects) = resource
        .get_deref(b"XObject", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in xobjects.iter() {
        let stream = match value {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
            Object::Stream(stream) => Some(stream),
            _ => None,
        };
        let Some(stream) = stream else {
            continue;
        };
        if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image") {
            continue;
        }
        if let Some(image) = image_data(doc, stream) {
            images.insert(name.clone(), Arc::new(image));
        }
    }
}

fn collect_extgstates(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
) -> BTreeMap<Vec<u8>, ExtGState> {
    let mut states = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_extgstates(doc, resource, search, &mut states);
    }
    states
}

fn extend_extgstates(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    states: &mut BTreeMap<Vec<u8>, ExtGState>,
) {
    let Ok(extgstates) = resource
        .get_deref(b"ExtGState", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in extgstates.iter() {
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        let Some(dict) = dict else {
            continue;
        };
        let fill_alpha = dict
            .get_deref(b"ca", doc)
            .and_then(Object::as_float)
            .unwrap_or(1.0);
        let stroke_alpha = dict
            .get_deref(b"CA", doc)
            .and_then(Object::as_float)
            .unwrap_or(1.0);
        let (soft_mask, soft_mask_luminosity) = dict
            .get_deref(b"SMask", doc)
            .and_then(Object::as_dict)
            .ok()
            .map(|mask| {
                let luminosity = mask
                    .get_deref(b"S", doc)
                    .and_then(Object::as_name)
                    .map(|name| name == b"Luminosity")
                    .unwrap_or(true);
                let form = mask
                    .get_deref(b"G", doc)
                    .and_then(Object::as_stream)
                    .ok()
                    .and_then(|stream| form_data(doc, stream, 0, search));
                (form, luminosity)
            })
            .unwrap_or((None, true));
        states.insert(
            name.clone(),
            ExtGState {
                fill_alpha: fill_alpha.clamp(0.0, 1.0),
                stroke_alpha: stroke_alpha.clamp(0.0, 1.0),
                soft_mask,
                soft_mask_luminosity,
            },
        );
    }
}

fn collect_patterns(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
) -> PatternMaps {
    let mut patterns = BTreeMap::new();
    let mut shading_patterns = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_patterns(doc, resource, search, &mut patterns, &mut shading_patterns);
    }
    (patterns, shading_patterns)
}

fn extend_patterns(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    patterns: &mut BTreeMap<Vec<u8>, Arc<PatternData>>,
    shading_patterns: &mut BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
) {
    let Ok(entries) = resource
        .get_deref(b"Pattern", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if patterns.contains_key(name) {
            continue;
        }
        let object = match value {
            Object::Reference(id) => doc.get_object(*id).ok(),
            object => Some(object),
        };
        let Some(object) = object else {
            continue;
        };
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => continue,
        };
        let pattern_type = dict.get(b"PatternType").and_then(Object::as_i64).ok();
        if pattern_type == Some(2) {
            let Some(shading) = dict
                .get_deref(b"Shading", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .and_then(|shading| parse_shading(doc, shading))
            else {
                continue;
            };
            let matrix = dict
                .get_deref(b"Matrix", doc)
                .ok()
                .and_then(|object| object.as_array().ok())
                .and_then(|array| {
                    let values = array
                        .iter()
                        .filter_map(|object| {
                            doc.dereference(object)
                                .ok()
                                .and_then(|(_, object)| object.as_float().ok())
                        })
                        .collect::<Vec<_>>();
                    (values.len() == 6).then(|| {
                        Matrix::new(
                            f64::from(values[0]),
                            f64::from(values[1]),
                            f64::from(values[2]),
                            f64::from(values[3]),
                            f64::from(values[4]),
                            f64::from(values[5]),
                        )
                    })
                })
                .unwrap_or(Matrix::IDENTITY);
            shading_patterns.insert(
                name.clone(),
                Arc::new(ShadingPatternData {
                    shading: Arc::new(shading),
                    matrix,
                }),
            );
            continue;
        }
        if pattern_type != Some(1) {
            continue;
        }
        let Some(stream) = object.as_stream().ok() else {
            continue;
        };
        let Some(bbox) = dict
            .get_deref(b"BBox", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let values = array
                    .iter()
                    .filter_map(|value| {
                        doc.dereference(value)
                            .ok()
                            .and_then(|(_, value)| value.as_float().ok())
                    })
                    .collect::<Vec<_>>();
                (values.len() == 4).then(|| {
                    [
                        f64::from(values[0]),
                        f64::from(values[1]),
                        f64::from(values[2]),
                        f64::from(values[3]),
                    ]
                })
            })
        else {
            continue;
        };
        let step = |key: &[u8]| -> Option<f64> {
            dict.get_deref(key, doc)
                .and_then(Object::as_float)
                .ok()
                .map(f64::from)
        };
        let (Some(x_step), Some(y_step)) = (step(b"XStep"), step(b"YStep")) else {
            continue;
        };
        if x_step == 0.0 || y_step == 0.0 {
            continue;
        }
        let Some(form) = form_data(doc, stream, 0, search) else {
            continue;
        };
        patterns.insert(
            name.clone(),
            Arc::new(PatternData {
                form: Arc::new(form),
                bbox,
                x_step,
                y_step,
            }),
        );
    }
}

fn collect_forms(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
) -> BTreeMap<Vec<u8>, Arc<FormData>> {
    let mut forms = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_forms(doc, resource, search, &mut forms, 0);
    }
    forms
}

fn extend_forms(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    forms: &mut BTreeMap<Vec<u8>, Arc<FormData>>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Ok(xobjects) = resource
        .get_deref(b"XObject", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in xobjects.iter() {
        if forms.contains_key(name) {
            continue;
        }
        let stream = match value {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
            Object::Stream(stream) => Some(stream),
            _ => None,
        };
        let Some(stream) = stream else {
            continue;
        };
        if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Form") {
            continue;
        }
        if let Some(form) = form_data(doc, stream, depth, search) {
            forms.insert(name.clone(), Arc::new(form));
        }
    }
}

fn form_data(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    depth: usize,
    search: &crate::substitute::FontSearch,
) -> Option<FormData> {
    let content = stream.get_plain_content().ok()?;
    let matrix = stream
        .dict
        .get_deref(b"Matrix", doc)
        .and_then(Object::as_array)
        .ok()
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 6).then(|| {
                Matrix::new(
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                    f64::from(values[3]),
                    f64::from(values[4]),
                    f64::from(values[5]),
                )
            })
        })
        .unwrap_or(Matrix::IDENTITY);
    let group_alpha = stream
        .dict
        .get_deref(b"Group", doc)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|group| {
            group
                .get_deref(b"ca", doc)
                .and_then(Object::as_float)
                .ok()
                .or_else(|| group.get_deref(b"CA", doc).and_then(Object::as_float).ok())
        })
        .filter(|value| *value < 0.999);
    let group_blend = stream
        .dict
        .get_deref(b"Group", doc)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|group| {
            group
                .get_deref(b"BM", doc)
                .and_then(Object::as_name)
                .ok()
                .map(BlendMode::from_pdf_name)
        })
        .unwrap_or_default();
    let mut resources = ResourceMaps::default();
    if let Ok(resource) = stream
        .dict
        .get_deref(b"Resources", doc)
        .and_then(Object::as_dict)
    {
        extend_fonts(doc, resource, search, &mut resources.fonts);
        extend_images(doc, resource, &mut resources.images);
        extend_extgstates(doc, resource, search, &mut resources.extgstates);
        extend_shadings(doc, resource, &mut resources.shadings);
        extend_properties(doc, resource, &mut resources.properties);
        extend_color_spaces(doc, resource, &mut resources.color_spaces);
        extend_forms(doc, resource, search, &mut resources.forms, depth + 1);
    }
    Some(FormData {
        content: Arc::new(content),
        matrix,
        group_alpha,
        group_blend,
        fonts: resources.fonts,
        images: resources.images,
        extgstates: resources.extgstates,
        shadings: resources.shadings,
        properties: resources.properties,
        color_spaces: resources.color_spaces,
        forms: resources.forms,
    })
}

fn dereference_stream<'a>(
    doc: &'a Document,
    object: &'a Object,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    match object {
        Object::Stream(stream) => Some(stream),
        Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
        _ => None,
    }
}

fn transformed_bbox(bbox: Rect, matrix: Matrix) -> Rect {
    let corners = [
        matrix.apply(Point::new(bbox.left, bbox.bottom)),
        matrix.apply(Point::new(bbox.left, bbox.top)),
        matrix.apply(Point::new(bbox.right, bbox.bottom)),
        matrix.apply(Point::new(bbox.right, bbox.top)),
    ];
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for (x, y) in corners {
        left = left.min(x);
        bottom = bottom.min(y);
        right = right.max(x);
        top = top.max(y);
    }
    Rect::new(
        left.round() as i64,
        bottom.round() as i64,
        right.round() as i64,
        top.round() as i64,
    )
}

#[derive(Default)]
struct ResourceMaps {
    fonts: BTreeMap<Vec<u8>, Font>,
    color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    images: BTreeMap<Vec<u8>, Arc<ImageData>>,
    extgstates: BTreeMap<Vec<u8>, ExtGState>,
    shadings: BTreeMap<Vec<u8>, Arc<ShadingData>>,
    properties: BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
    forms: BTreeMap<Vec<u8>, Arc<FormData>>,
}

fn merge_resources<K: Ord + Clone, V: Clone>(
    parent: &BTreeMap<K, V>,
    child: &BTreeMap<K, V>,
) -> BTreeMap<K, V> {
    let mut merged = parent.clone();
    for (name, value) in child {
        merged.insert(name.clone(), value.clone());
    }
    merged
}

fn collect_shadings(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Arc<ShadingData>> {
    let mut shadings = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_shadings(doc, resource, &mut shadings);
    }
    shadings
}

fn extend_shadings(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    shadings: &mut BTreeMap<Vec<u8>, Arc<ShadingData>>,
) {
    let Ok(entries) = resource
        .get_deref(b"Shading", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        let Some(dict) = dict else {
            continue;
        };
        if let Some(shading) = parse_shading(doc, dict) {
            shadings.insert(name.clone(), Arc::new(shading));
        }
    }
}

#[derive(Clone, Debug)]
enum ShadingFunction {
    Exponential {
        c0: Vec<f32>,
        c1: Vec<f32>,
        n: f32,
    },
    Stitching {
        functions: Vec<ShadingFunction>,
        bounds: Vec<f32>,
        encode: Vec<f32>,
    },
    Type4 {
        program: Vec<String>,
        outputs: usize,
    },
}

impl ShadingFunction {
    fn eval(&self, t: f32) -> Vec<f32> {
        self.eval_inputs(&[t])
    }

    fn eval_inputs(&self, inputs: &[f32]) -> Vec<f32> {
        match self {
            Self::Exponential { c0, c1, n } => {
                let t = inputs.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let factor = t.powf(*n);
                c0.iter()
                    .zip(c1.iter())
                    .map(|(start, end)| start + (end - start) * factor)
                    .collect()
            }
            Self::Stitching {
                functions,
                bounds,
                encode,
            } => {
                let t = inputs.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let mut index = 0;
                while index < bounds.len() && t > bounds[index] {
                    index += 1;
                }
                let start = if index == 0 { 0.0 } else { bounds[index - 1] };
                let end = bounds.get(index).copied().unwrap_or(1.0);
                let span = (end - start).max(f32::EPSILON);
                let encoded = encode.get(index * 2).copied().unwrap_or(0.0)
                    + (t - start) / span
                        * (encode.get(index * 2 + 1).copied().unwrap_or(1.0)
                            - encode.get(index * 2).copied().unwrap_or(0.0));
                functions
                    .get(index)
                    .map(|function| function.eval(encoded))
                    .unwrap_or_default()
            }
            Self::Type4 { program, outputs } => eval_type4(program, inputs, *outputs),
        }
    }
}

#[derive(Clone, Debug)]
enum PdfColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Lab,
    Indexed {
        base: Box<PdfColorSpace>,
        palette: Arc<Vec<Vec<f32>>>,
    },
    Separation {
        alternate: Box<PdfColorSpace>,
        tint: Option<ShadingFunction>,
    },
    DeviceN {
        count: usize,
        alternate: Box<PdfColorSpace>,
        tint: Option<ShadingFunction>,
    },
}

impl PdfColorSpace {
    fn components(&self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb | Self::Lab => 3,
            Self::Cmyk => 4,
            Self::Indexed { .. } | Self::Separation { .. } => 1,
            Self::DeviceN { count, .. } => *count,
        }
    }

    fn to_rgba(&self, values: &[f32]) -> [f32; 4] {
        match self {
            Self::Gray => {
                let gray = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                [gray, gray, gray, 1.0]
            }
            Self::Rgb => [
                values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0),
                values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0),
                values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0),
                1.0,
            ],
            Self::Cmyk => {
                let c = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let m = values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let y = values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let k = values.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                [
                    (1.0 - c) * (1.0 - k),
                    (1.0 - m) * (1.0 - k),
                    (1.0 - y) * (1.0 - k),
                    1.0,
                ]
            }
            Self::Lab => lab_to_rgba(values),
            Self::Indexed { base, palette } => {
                let index = values.first().copied().unwrap_or(0.0).max(0.0) as usize;
                palette
                    .get(index)
                    .map(|entry| base.to_rgba(entry))
                    .unwrap_or([0.0, 0.0, 0.0, 1.0])
            }
            Self::Separation { alternate, tint } => {
                let input = values.first().copied().unwrap_or(0.0);
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval(input))
                    .unwrap_or_else(|| vec![input]);
                alternate.to_rgba(&converted)
            }
            Self::DeviceN {
                count,
                alternate,
                tint,
            } => {
                let inputs = values
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(0.0, count.saturating_sub(values.len())))
                    .take(*count)
                    .collect::<Vec<_>>();
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval_inputs(&inputs))
                    .unwrap_or(inputs);
                alternate.to_rgba(&converted)
            }
        }
    }
}

fn lab_to_rgba(values: &[f32]) -> [f32; 4] {
    let lightness = values.first().copied().unwrap_or(0.0).clamp(0.0, 100.0);
    let a = values.get(1).copied().unwrap_or(0.0).clamp(-128.0, 127.0);
    let b = values.get(2).copied().unwrap_or(0.0).clamp(-128.0, 127.0);
    let fy = (lightness + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inverse = |value: f32| {
        let cube = value * value * value;
        if cube > 0.008_856 {
            cube
        } else {
            (116.0 * value - 16.0) / 903.3
        }
    };
    let x = 0.9642 * inverse(fx);
    let y = inverse(fy);
    let z = 0.8249 * inverse(fz);
    let linear = [
        3.133_856 * x - 1.616_867 * y - 0.490_615 * z,
        -0.978_768 * x + 1.928_142 * y + 0.033_454 * z,
        0.071_945 * x - 0.228_991 * y + 1.405_243 * z,
    ];
    let encode = |value: f32| {
        let value = value.clamp(0.0, 1.0);
        if value <= 0.003_130_8 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        }
    };
    [encode(linear[0]), encode(linear[1]), encode(linear[2]), 1.0]
}

fn parse_color_space(doc: &Document, object: &Object) -> Option<PdfColorSpace> {
    let (_, object) = doc.dereference(object).ok()?;
    match object {
        Object::Name(name) => match name.as_slice() {
            b"DeviceGray" => Some(PdfColorSpace::Gray),
            b"DeviceRGB" => Some(PdfColorSpace::Rgb),
            b"DeviceCMYK" => Some(PdfColorSpace::Cmyk),
            _ => None,
        },
        Object::Array(array) => {
            let kind = array.first()?.as_name().ok()?;
            match kind {
                b"Indexed" => {
                    let base = parse_color_space(doc, array.get(1)?)?;
                    let high = doc
                        .dereference(array.get(2)?)
                        .ok()
                        .and_then(|(_, value)| value.as_i64().ok())
                        .unwrap_or(0)
                        .clamp(0, 65535) as usize;
                    let lookup = doc.dereference(array.get(3)?).ok()?;
                    let lookup = match lookup.1 {
                        Object::String(bytes, _) => bytes.clone(),
                        _ => return None,
                    };
                    let components = base.components();
                    if components == 0 {
                        return None;
                    }
                    let entries = (high + 1).min(lookup.len() / components);
                    let mut palette = Vec::with_capacity(entries);
                    for index in 0..entries {
                        palette.push(
                            lookup[index * components..(index + 1) * components]
                                .iter()
                                .map(|value| f32::from(*value) / 255.0)
                                .collect(),
                        );
                    }
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        palette: Arc::new(palette),
                    })
                }
                b"ICCBased" => {
                    let (_, stream) = doc.dereference(array.get(1)?).ok()?;
                    let stream = stream.as_stream().ok()?;
                    let components = stream.dict.get(b"N").and_then(Object::as_i64).unwrap_or(3);
                    Some(match components {
                        1 => PdfColorSpace::Gray,
                        4 => PdfColorSpace::Cmyk,
                        _ => PdfColorSpace::Rgb,
                    })
                }
                b"CalRGB" => Some(PdfColorSpace::Rgb),
                b"CalGray" => Some(PdfColorSpace::Gray),
                b"Lab" => Some(PdfColorSpace::Lab),
                b"Separation" => {
                    let alternate = parse_color_space(doc, array.get(2)?)?;
                    let tint = array.get(3).and_then(|tint| parse_function(doc, tint));
                    Some(PdfColorSpace::Separation {
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                b"DeviceN" => {
                    let count = array
                        .get(1)
                        .and_then(|names| doc.dereference(names).ok())
                        .and_then(|(_, names)| names.as_array().ok())
                        .map(Vec::len)
                        .unwrap_or(1);
                    let alternate = parse_color_space(doc, array.get(2)?)?;
                    let tint = array.get(3).and_then(|tint| parse_function(doc, tint));
                    Some(PdfColorSpace::DeviceN {
                        count,
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn collect_color_spaces(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, PdfColorSpace> {
    let mut spaces = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_color_spaces(doc, resource, &mut spaces);
    }
    spaces
}

fn extend_color_spaces(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    spaces: &mut BTreeMap<Vec<u8>, PdfColorSpace>,
) {
    let Ok(entries) = resource
        .get_deref(b"ColorSpace", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if spaces.contains_key(name) {
            continue;
        }
        if let Some(space) = parse_color_space(doc, value) {
            spaces.insert(name.clone(), space);
        }
    }
}

fn eval_type4(program: &[String], inputs: &[f32], outputs: usize) -> Vec<f32> {
    let mut stack = inputs.to_vec();
    for token in program {
        let pop = |stack: &mut Vec<f32>| stack.pop().unwrap_or(0.0);
        match token.as_str() {
            "add" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a + b);
            }
            "sub" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a - b);
            }
            "mul" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a * b);
            }
            "div" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a / b);
            }
            "idiv" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push((a / b).trunc());
            }
            "mod" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a.rem_euclid(b));
            }
            "neg" => {
                let value = pop(&mut stack);
                stack.push(-value);
            }
            "abs" => {
                let value = pop(&mut stack);
                stack.push(value.abs());
            }
            "sqrt" => {
                let value = pop(&mut stack);
                stack.push(value.max(0.0).sqrt());
            }
            "sin" => {
                let value = pop(&mut stack);
                stack.push(value.to_radians().sin());
            }
            "cos" => {
                let value = pop(&mut stack);
                stack.push(value.to_radians().cos());
            }
            "atan" => {
                let x = pop(&mut stack);
                let y = pop(&mut stack);
                stack.push(y.atan2(x).to_degrees());
            }
            "exp" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(a.powf(b));
            }
            "ln" => {
                let value = pop(&mut stack);
                stack.push(value.max(f32::MIN_POSITIVE).ln());
            }
            "log" => {
                let value = pop(&mut stack);
                stack.push(value.max(f32::MIN_POSITIVE).log10());
            }
            "floor" => {
                let value = pop(&mut stack);
                stack.push(value.floor());
            }
            "ceiling" => {
                let value = pop(&mut stack);
                stack.push(value.ceil());
            }
            "round" => {
                let value = pop(&mut stack);
                stack.push(value.round());
            }
            "truncate" => {
                let value = pop(&mut stack);
                stack.push(value.trunc());
            }
            "dup" => {
                if let Some(value) = stack.last().copied() {
                    stack.push(value);
                }
            }
            "exch" => {
                let length = stack.len();
                if length >= 2 {
                    stack.swap(length - 1, length - 2);
                }
            }
            "pop" => {
                stack.pop();
            }
            "copy" => {
                let count = pop(&mut stack).max(0.0) as usize;
                let length = stack.len();
                if count <= length {
                    stack.extend_from_within(length - count..length);
                }
            }
            "index" => {
                let index = pop(&mut stack).max(0.0) as usize;
                let length = stack.len();
                if index < length {
                    stack.push(stack[length - 1 - index]);
                }
            }
            "roll" => {
                let shift = pop(&mut stack) as i32;
                let count = pop(&mut stack).max(0.0) as usize;
                let length = stack.len();
                if count <= length && count > 0 {
                    let start = length - count;
                    let slice = &mut stack[start..];
                    let shift = shift.rem_euclid(count as i32) as usize;
                    slice.rotate_right(shift);
                }
            }
            "true" => stack.push(1.0),
            "false" => stack.push(0.0),
            "eq" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a == b { 1.0 } else { 0.0 });
            }
            "ne" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a != b { 1.0 } else { 0.0 });
            }
            "gt" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a > b { 1.0 } else { 0.0 });
            }
            "ge" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a >= b { 1.0 } else { 0.0 });
            }
            "lt" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a < b { 1.0 } else { 0.0 });
            }
            "le" => {
                let b = pop(&mut stack);
                let a = pop(&mut stack);
                stack.push(if a <= b { 1.0 } else { 0.0 });
            }
            "and" => {
                let b = pop(&mut stack) as i32;
                let a = pop(&mut stack) as i32;
                stack.push((a & b) as f32);
            }
            "or" => {
                let b = pop(&mut stack) as i32;
                let a = pop(&mut stack) as i32;
                stack.push((a | b) as f32);
            }
            "not" => {
                let value = pop(&mut stack) as i32;
                stack.push((!value) as f32);
            }
            "bitshift" => {
                let shift = pop(&mut stack) as i32;
                let value = pop(&mut stack) as i32;
                stack.push(if shift >= 0 {
                    (value << shift) as f32
                } else {
                    (value >> -shift) as f32
                });
            }
            _ => {
                if let Ok(value) = token.parse::<f32>() {
                    stack.push(value);
                }
            }
        }
    }
    stack.truncate(outputs);
    stack
}

fn parse_shading(doc: &Document, dict: &torcular_syntax::Dictionary) -> Option<ShadingData> {
    let shading_type = dict
        .get_deref(b"ShadingType", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if shading_type == 1 {
        return parse_sampled_shading(doc, dict);
    }
    if shading_type != 2 && shading_type != 3 {
        return None;
    }
    let coords = dict
        .get_deref(b"Coords", doc)
        .and_then(Object::as_array)
        .ok()?;
    let mut values = vec![0.0f32; if shading_type == 3 { 6 } else { 4 }];
    for (slot, object) in values.iter_mut().zip(coords.iter()) {
        *slot = doc
            .dereference(object)
            .ok()
            .and_then(|(_, object)| object.as_float().ok())?;
    }
    let function = parse_function(doc, dict.get(b"Function").ok()?)?;
    let color_space = dict
        .get_deref(b"ColorSpace", doc)
        .ok()
        .and_then(|object| match object {
            Object::Name(name) => Some(name.clone()),
            Object::Array(array) => array
                .first()
                .and_then(|first| first.as_name().ok())
                .map(Vec::from),
            _ => None,
        })
        .unwrap_or_else(|| b"DeviceRGB".to_vec());
    let extend = dict
        .get_deref(b"Extend", doc)
        .and_then(Object::as_array)
        .map(|array| {
            let get = |index: usize| {
                array
                    .get(index)
                    .and_then(|object| object.as_bool().ok())
                    .unwrap_or(false)
            };
            [get(0), get(1)]
        })
        .unwrap_or([false, false]);

    let mut stops = Vec::with_capacity(33);
    for index in 0..=32 {
        let t = index as f32 / 32.0;
        let components = function.eval(t);
        stops.push((t, shading_color(&components, &color_space)));
    }

    let kind = if shading_type == 3 {
        ShadingKind::Radial {
            start: [values[0], values[1]],
            start_radius: values[2],
            end: [values[3], values[4]],
            end_radius: values[5],
        }
    } else {
        ShadingKind::Axial {
            start: [values[0], values[1]],
            end: [values[2], values[3]],
        }
    };
    Some(ShadingData {
        kind,
        stops,
        extend,
    })
}

fn parse_sampled_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
) -> Option<ShadingData> {
    let domain = dict
        .get(b"Domain")
        .ok()
        .and_then(|object| numeric_array(doc, object))
        .unwrap_or_else(|| vec![0.0, 1.0, 0.0, 1.0]);
    if domain.len() < 4 {
        return None;
    }
    let matrix = dict
        .get(b"Matrix")
        .ok()
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 6).then(|| {
                Matrix::new(
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                    f64::from(values[3]),
                    f64::from(values[4]),
                    f64::from(values[5]),
                )
            })
        })
        .unwrap_or(Matrix::IDENTITY);
    let bounds = transform_bbox(
        matrix,
        domain[0] as f64,
        domain[2] as f64,
        domain[1] as f64,
        domain[3] as f64,
    );
    let clip = dict
        .get(b"BBox")
        .ok()
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                Rect::new(
                    (f64::from(values[0]) * 1_000_000.0).round() as i64,
                    (f64::from(values[1]) * 1_000_000.0).round() as i64,
                    (f64::from(values[2]) * 1_000_000.0).round() as i64,
                    (f64::from(values[3]) * 1_000_000.0).round() as i64,
                )
            })
        });
    let functions = match dict.get(b"Function").ok()? {
        Object::Array(array) => array
            .iter()
            .filter_map(|function| parse_function(doc, function))
            .collect::<Vec<_>>(),
        function => vec![parse_function(doc, function)?],
    };
    if functions.is_empty() {
        return None;
    }
    let color_space = dict
        .get(b"ColorSpace")
        .ok()
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb);
    let steps_x = ((bounds.width() as f64 / 1_000_000.0).ceil() as usize).clamp(1, 512);
    let steps_y = ((bounds.height() as f64 / 1_000_000.0).ceil() as usize).clamp(1, 512);
    let width = steps_x + 1;
    let height = steps_y + 1;
    let mut pixels = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let y =
            domain[2] as f64 + (domain[3] as f64 - domain[2] as f64) * row as f64 / steps_y as f64;
        for column in 0..width {
            let x = domain[0] as f64
                + (domain[1] as f64 - domain[0] as f64) * column as f64 / steps_x as f64;
            let components = if functions.len() == 1 {
                functions[0].eval_inputs(&[x as f32, y as f32])
            } else {
                let mut components = Vec::new();
                for function in &functions {
                    components.extend(function.eval_inputs(&[x as f32, y as f32]));
                }
                components
            };
            let color = color_space.to_rgba(&components);
            pixels.extend_from_slice(&[
                (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                255,
            ]);
        }
    }
    let background = dict
        .get(b"Background")
        .ok()
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>()
        })
        .map(|components| color_space.to_rgba(&components));
    Some(ShadingData {
        kind: ShadingKind::Sampled {
            bounds,
            clip,
            background,
            width: width as u32,
            height: height as u32,
            pixels: Arc::new(pixels),
        },
        stops: Vec::new(),
        extend: [false, false],
    })
}

fn parse_function(doc: &Document, object: &Object) -> Option<ShadingFunction> {
    let (_, object) = doc.dereference(object).ok()?;
    let (dict, function_stream) = match object {
        Object::Dictionary(dict) => (dict, None),
        Object::Stream(stream) => (&stream.dict, Some(stream)),
        _ => return None,
    };
    match dict.get(b"FunctionType").and_then(Object::as_i64).ok()? {
        2 => {
            let c0 = components(doc, dict.get(b"C0").ok());
            let c1 = components(doc, dict.get(b"C1").ok());
            let n = dict
                .get_deref(b"N", doc)
                .and_then(Object::as_float)
                .unwrap_or(1.0);
            Some(ShadingFunction::Exponential { c0, c1, n })
        }
        3 => {
            let functions = dict
                .get_deref(b"Functions", doc)
                .and_then(Object::as_array)
                .ok()?
                .iter()
                .filter_map(|function| parse_function(doc, function))
                .collect::<Vec<_>>();
            let bounds = numeric_array(doc, dict.get(b"Bounds").ok()?)?;
            let encode = numeric_array(doc, dict.get(b"Encode").ok()?).unwrap_or_default();
            Some(ShadingFunction::Stitching {
                functions,
                bounds,
                encode,
            })
        }
        4 => {
            let stream = function_stream?;
            let program = String::from_utf8_lossy(&stream.get_plain_content().ok()?)
                .replace(['{', '}'], " ")
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let range = numeric_array(doc, dict.get(b"Range").ok()?)?;
            Some(ShadingFunction::Type4 {
                program,
                outputs: range.len() / 2,
            })
        }
        _ => None,
    }
}

fn components(doc: &Document, object: Option<&Object>) -> Vec<f32> {
    object
        .and_then(|object| doc.dereference(object).ok())
        .and_then(|(_, object)| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn numeric_array(doc: &Document, object: &Object) -> Option<Vec<f32>> {
    let (_, object) = doc.dereference(object).ok()?;
    Some(
        object
            .as_array()
            .ok()?
            .iter()
            .filter_map(|object| {
                doc.dereference(object)
                    .ok()
                    .and_then(|(_, object)| object.as_float().ok())
            })
            .collect(),
    )
}

fn shading_color(components: &[f32], color_space: &[u8]) -> [f32; 4] {
    match color_space {
        b"DeviceGray" => {
            let value = components.first().copied().unwrap_or(0.0);
            [value, value, value, 1.0]
        }
        b"DeviceCMYK" => {
            let c = components.first().copied().unwrap_or(0.0);
            let m = components.get(1).copied().unwrap_or(0.0);
            let y = components.get(2).copied().unwrap_or(0.0);
            let k = components.get(3).copied().unwrap_or(0.0);
            [
                (1.0 - c) * (1.0 - k),
                (1.0 - m) * (1.0 - k),
                (1.0 - y) * (1.0 - k),
                1.0,
            ]
        }
        _ => [
            components.first().copied().unwrap_or(0.0),
            components.get(1).copied().unwrap_or(0.0),
            components.get(2).copied().unwrap_or(0.0),
            1.0,
        ],
    }
}

fn with_alpha(color: [f32; 4], alpha: f32) -> [f32; 4] {
    [
        color[0],
        color[1],
        color[2],
        color[3] * alpha.clamp(0.0, 1.0),
    ]
}

fn image_data(doc: &Document, stream: &torcular_syntax::lopdf::Stream) -> Option<ImageData> {
    image_data_depth(doc, stream, 0)
}

fn image_data_depth(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    depth: usize,
) -> Option<ImageData> {
    if depth > 4 {
        return None;
    }
    let width = stream
        .dict
        .get_deref(b"Width", doc)
        .and_then(Object::as_i64)
        .ok()?;
    let height = stream
        .dict
        .get_deref(b"Height", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }

    let color_object = stream.dict.get_deref(b"ColorSpace", doc).ok();
    let color_name = color_object.and_then(|object| match object {
        Object::Name(name) => Some(name.clone()),
        Object::Array(array) => array
            .first()
            .and_then(|first| first.as_name().ok())
            .map(Vec::from),
        _ => None,
    });
    let mut palette = None;
    let color_space = if color_name.as_deref() == Some(b"Indexed") {
        let array = color_object.and_then(|object| object.as_array().ok())?;
        let base_components = array
            .get(1)
            .and_then(|object| object.as_name().ok())
            .map(|name| {
                if name == b"DeviceGray" {
                    1
                } else if name == b"DeviceCMYK" {
                    4
                } else {
                    3
                }
            })
            .unwrap_or(3);
        let high = array
            .get(2)
            .and_then(|object| object.as_i64().ok())
            .unwrap_or(0)
            .clamp(0, 65535) as usize;
        let lookup = array.get(3).and_then(|object| match object {
            Object::String(data, _) => Some(data.as_slice()),
            Object::Reference(id) => doc
                .get_object(*id)
                .ok()
                .and_then(|object| object.as_str().ok()),
            _ => None,
        });
        if let Some(lookup) = lookup {
            let entries = (high + 1).min(lookup.len() / base_components);
            let mut colors = Vec::with_capacity(entries);
            for index in 0..entries {
                let offset = index * base_components;
                let color = match base_components {
                    1 => {
                        let gray = lookup[offset];
                        [gray, gray, gray]
                    }
                    4 => {
                        let c = lookup[offset] as u16;
                        let m = lookup[offset + 1] as u16;
                        let y = lookup[offset + 2] as u16;
                        let k = lookup[offset + 3] as u16;
                        [
                            ((255 - c) * (255 - k) / 255) as u8,
                            ((255 - m) * (255 - k) / 255) as u8,
                            ((255 - y) * (255 - k) / 255) as u8,
                        ]
                    }
                    _ => [lookup[offset], lookup[offset + 1], lookup[offset + 2]],
                };
                colors.push(color);
            }
            palette = Some(Arc::new(colors));
        }
        ImageColorSpace::Indexed
    } else {
        color_name
            .map(|name| {
                if name == b"DeviceGray" {
                    ImageColorSpace::Gray
                } else if name == b"DeviceCMYK" {
                    ImageColorSpace::Cmyk
                } else {
                    ImageColorSpace::Rgb
                }
            })
            .unwrap_or(ImageColorSpace::Rgb)
    };

    let bits_per_component = stream
        .dict
        .get_deref(b"BitsPerComponent", doc)
        .and_then(Object::as_i64)
        .unwrap_or(8)
        .clamp(1, 16) as u8;

    let filter = stream
        .dict
        .get_deref(b"Filter", doc)
        .map(|object| match object {
            Object::Name(name) => name == b"DCTDecode",
            Object::Array(array) => array
                .iter()
                .any(|item| item.as_name().ok() == Some(b"DCTDecode")),
            _ => false,
        })
        .unwrap_or(false);

    let has_terminal_image_filter = stream.filters().is_ok_and(|filters| {
        filters.iter().any(|filter| {
            matches!(
                *filter,
                b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"
            )
        })
    });
    let data = if has_terminal_image_filter {
        stream
            .decompressed_before_image_filter()
            .unwrap_or_else(|_| stream.content.clone())
    } else {
        stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone())
    };

    Some(ImageData {
        width: width as u32,
        height: height as u32,
        bits_per_component,
        color_space,
        filter: if filter {
            ImageFilter::Dct
        } else {
            ImageFilter::Raw
        },
        data: Arc::new(data),
        palette,
        mask_ranges: stream
            .dict
            .get_deref(b"Mask", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                Arc::new(
                    array
                        .iter()
                        .filter_map(|object| match object {
                            Object::Integer(value) => Some(*value),
                            Object::Real(value) => Some(*value as i64),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|ranges: &Arc<Vec<i64>>| !ranges.is_empty()),
        smask: stream
            .dict
            .get_deref(b"SMask", doc)
            .ok()
            .and_then(|object| object.as_stream().ok())
            .and_then(|smask| image_data_depth(doc, smask, depth + 1))
            .map(Arc::new),
    })
}

fn unit_square_bbox(ctm: Matrix) -> Rect {
    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let (px, py) = ctm.apply_xy(x, y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Rect::new(
        (min_x * 1_000_000.0).round() as i64,
        (min_y * 1_000_000.0).round() as i64,
        (max_x * 1_000_000.0).round() as i64,
        (max_y * 1_000_000.0).round() as i64,
    )
}

fn number(operands: &[Object], index: usize) -> Option<f64> {
    operands
        .get(index)
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
}

struct GlyphPen {
    matrix: Matrix,
    x_scale: f64,
    rise: f64,
    current: Option<(f32, f32)>,
    segments: Vec<PathSegment>,
}

impl GlyphPen {
    fn new(matrix: Matrix, x_scale: f64, rise: f64) -> Self {
        Self {
            matrix,
            x_scale,
            rise,
            current: None,
            segments: Vec::new(),
        }
    }

    fn point(&self, x: f32, y: f32) -> Point {
        let (x, y) = self
            .matrix
            .apply_xy(f64::from(x) * self.x_scale, f64::from(y) + self.rise);
        Point::new(
            (x * 1_000_000.0).round() as i64,
            (y * 1_000_000.0).round() as i64,
        )
    }

    fn line(&mut self, x: f32, y: f32) {
        self.segments.push(PathSegment::LineTo(self.point(x, y)));
        self.current = Some((x, y));
    }

    fn curve(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.segments.push(PathSegment::CubicTo {
            control1: self.point(cx0, cy0),
            control2: self.point(cx1, cy1),
            to: self.point(x, y),
        });
        self.current = Some((x, y));
    }
}

impl OutlinePen for GlyphPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.segments.push(PathSegment::MoveTo(self.point(x, y)));
        self.current = Some((x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.line(x, y);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (px, py) = self.current.unwrap_or((cx, cy));
        let c1x = px + 2.0 / 3.0 * (cx - px);
        let c1y = py + 2.0 / 3.0 * (cy - py);
        let c2x = x + 2.0 / 3.0 * (cx - x);
        let c2y = y + 2.0 / 3.0 * (cy - y);
        self.curve(c1x, c1y, c2x, c2y, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.curve(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.segments.push(PathSegment::Close);
    }
}

fn path_bbox(segments: &[PathSegment]) -> Rect {
    let mut points = Vec::new();
    for segment in segments {
        match segment {
            PathSegment::MoveTo(point) | PathSegment::LineTo(point) => points.push(*point),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => {
                points.push(*control1);
                points.push(*control2);
                points.push(*to);
            }
            PathSegment::Close => {}
        }
    }
    let Some(first) = points.first() else {
        return Rect::ZERO;
    };
    let mut left = first.x;
    let mut right = first.x;
    let mut bottom = first.y;
    let mut top = first.y;
    for point in &points[1..] {
        left = left.min(point.x);
        right = right.max(point.x);
        bottom = bottom.min(point.y);
        top = top.max(point.y);
    }
    Rect::new(left, bottom, right, top)
}

fn matrix_from_operands(operands: &[Object]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        number(operands, 0)?,
        number(operands, 1)?,
        number(operands, 2)?,
        number(operands, 3)?,
        number(operands, 4)?,
        number(operands, 5)?,
    ))
}

fn transform_bbox(matrix: Matrix, left: f64, bottom: f64, right: f64, top: f64) -> Rect {
    let corners = [(left, bottom), (right, bottom), (left, top), (right, top)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let (px, py) = matrix.apply_xy(x, y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Rect::new(
        (min_x * 1_000_000.0).round() as i64,
        (min_y * 1_000_000.0).round() as i64,
        (max_x * 1_000_000.0).round() as i64,
        (max_y * 1_000_000.0).round() as i64,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn page_with_type0_text(content: &str) -> (Document, ObjectId) {
        let to_unicode = r#"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<0001> <4E2D>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_unicode_id =
            doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestCJK",
            "CIDSystemInfo" => dictionary! {
                "Registry" => "Adobe",
                "Ordering" => "Identity",
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                Object::Integer(1),
                Object::Array(vec![Object::Integer(500)]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestCJK",
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_with_soft_mask(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"0 0 100 100 re 0.5 g f".to_vec(),
        ));
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "SMask" => dictionary! {
                "S" => "Alpha",
                "G" => mask_form_id,
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => gs_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_with_form(form_content: &str, content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 10.into(), 20.into()],
            },
            form_content.as_bytes().to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Fm1" => form_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn indexed_color_space_maps_palette_entries() {
        let space = PdfColorSpace::Indexed {
            base: Box::new(PdfColorSpace::Rgb),
            palette: Arc::new(vec![vec![1.0, 0.0, 0.0], vec![0.0, 0.5, 0.0]]),
        };
        assert_eq!(space.to_rgba(&[0.0]), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[1.0]), [0.0, 0.5, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[9.0]), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn separation_uses_its_tint_transform() {
        let space = PdfColorSpace::Separation {
            alternate: Box::new(PdfColorSpace::Cmyk),
            tint: Some(ShadingFunction::Type4 {
                program: "0 0 3 -1 roll"
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
                outputs: 4,
            }),
        };
        let color = space.to_rgba(&[0.25]);
        assert!(color.iter().all(|value| (0.0..=1.0).contains(value)));
    }

    #[test]
    fn lab_white_and_black_are_extremes() {
        let white = PdfColorSpace::Lab.to_rgba(&[100.0, 0.0, 0.0]);
        assert!(white[..3].iter().all(|value| *value > 0.999));
        assert_eq!(
            PdfColorSpace::Lab.to_rgba(&[0.0, 0.0, 0.0]),
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    fn page_with_shading(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! {
                "Sh1" => shading_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_with_text(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn places_a_single_glyph_at_the_text_origin() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.text, "A");
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 7_200_000);
        assert_eq!(glyph.advance.y, 0);
    }

    #[test]
    fn actual_text_replaces_the_span_at_one_origin() {
        let (doc, page_id) = page_with_text(
            "BT /F1 12 Tf 20 200 Td (A) Tj \
             /Span << /ActualText <FEFF05DD005B0029> >> BDC \
             20 0 Td (AAAA) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 4);
        let replaced = &page.glyphs[1..];
        assert_eq!(
            replaced
                .iter()
                .map(|glyph| glyph.text.as_str())
                .collect::<Vec<_>>(),
            ["ם", "]", "("]
        );
        for glyph in replaced {
            assert_eq!(glyph.origin.x, 40_000_000);
            assert_eq!(glyph.origin.y, 200_000_000);
            assert_eq!(glyph.dir, torcular_layout::TextDirection::Rtl);
        }
        // The replacement consumes the original four-glyph advance.
        let total: i64 = replaced.iter().map(|glyph| glyph.advance.x).sum();
        assert_eq!(total, 28_800_000);
    }

    #[test]
    fn a_tj_adjustment_moves_the_next_glyph_left() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 1000 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyphs[0].origin.x, 100_000_000);
        // 7.2 pt advance, then 1000/1000 em = 12 pt to the left: 95.2.
        assert_eq!(page.glyphs[1].origin.x, 95_200_000);
    }

    #[test]
    fn td_and_t_star_move_the_line() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 14 TL 100 200 Td (A) Tj T* (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyphs[1].origin.y, 186_000_000);
    }

    #[test]
    fn type0_uses_cid_widths_and_to_unicode() {
        let (doc, page_id) = page_with_type0_text("BT /F1 12 Tf 100 200 Td <0001> Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.text, "中");
        assert_eq!(glyph.gid, 1);
        assert_eq!(glyph.advance.x, 6_000_000);
    }

    #[test]
    fn builds_a_filled_rectangle_in_the_display_list() {
        let (doc, page_id) = page_with_text("0 0 10 10 re 1 0 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Path { fill, even_odd, .. } => {
                assert_eq!(*fill, Some([1.0, 0.0, 0.0, 1.0]));
                assert!(!even_odd);
            }
            other => panic!("expected a path, got {other:?}"),
        }
    }

    #[test]
    fn an_extgstate_soft_mask_wraps_subsequent_ops() {
        let (doc, page_id) = page_with_soft_mask("q /GS1 gs 0 0 100 100 re 1 0 0 rg f Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::SoftMask { ops, .. } => assert_eq!(ops.len(), 1),
            other => panic!("expected a soft mask, got {other:?}"),
        }
    }

    #[test]
    fn a_form_xobject_uses_its_matrix() {
        let (doc, page_id) = page_with_form("0 0 10 10 re 1 0 0 rg f", "q /Fm1 Do Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        match display_list.ops.first() {
            Some(DrawOp::Path { bbox, .. }) => {
                assert_eq!(
                    *bbox,
                    Rect::new(10_000_000, 20_000_000, 30_000_000, 40_000_000)
                );
            }
            other => panic!("expected a form path, got {other:?}"),
        }
    }

    #[test]
    fn form_state_does_not_leak_through_its_page_q() {
        let (doc, page_id) = page_with_form(
            "q 1 0 0 1 50 0 cm 0 0 10 10 re f",
            "q /Fm1 Do Q 0 0 10 10 re f",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        match display_list.ops.last() {
            Some(DrawOp::Path { bbox, .. }) => {
                assert_eq!(*bbox, Rect::new(0, 0, 10_000_000, 10_000_000));
            }
            other => panic!("expected the page path, got {other:?}"),
        }
    }

    #[test]
    fn an_axial_shading_becomes_a_clipped_shading_op() {
        let (doc, page_id) = page_with_shading("q 0 0 100 100 re W n /Sh1 sh Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Clip { ops, .. } => {
                assert!(matches!(ops.first(), Some(DrawOp::Shading { .. })));
            }
            other => panic!("expected a clipped shading, got {other:?}"),
        }
    }

    #[test]
    fn a_rectangular_clip_wraps_subsequent_ops() {
        let (doc, page_id) = page_with_text("0 0 10 10 re W n 0 0 100 100 re 1 0 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1);
        match &display_list.ops[0] {
            DrawOp::Clip { bbox, ops, .. } => {
                assert_eq!(*bbox, Rect::new(0, 0, 10_000_000, 10_000_000));
                assert_eq!(ops.len(), 1);
            }
            other => panic!("expected a clip, got {other:?}"),
        }
    }

    #[test]
    fn horizontal_scaling_scales_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 50 Tz 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs[0].advance.x, 3_600_000);
    }

    #[test]
    fn rotated_text_advances_along_the_text_matrix() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 0 1 -1 0 100 200 Tm (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 0);
        assert_eq!(glyph.advance.y, 7_200_000);
    }

    #[test]
    fn text_rise_moves_the_origin_but_not_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 3 Ts 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs[0].origin.y, 203_000_000);
        assert_eq!(page.glyphs[0].advance.y, 0);
    }

    #[test]
    fn a_missing_font_falls_back_to_helvetica() {
        let (doc, page_id) = page_with_text("BT /Missing 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 1);
        assert_eq!(page.glyphs[0].text, "A");
        assert!(diagnostics.iter().any(|line| line.contains("Missing")));
    }
}
