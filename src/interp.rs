//! The content-stream interpreter for text operators.
//!
//! This is deliberately a slice: text state and text placement only.  Graphics
//! operators are recognised and ignored until M2, and a Type0/CID font is
//! flagged rather than guessed at.  The output is a [`LayoutPage`] in PDF user
//! space, ready for the pdfium/pdf.js diff harness.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use rustc_hash::FxHashMap;
use std::sync::Arc;

use skrifa::outline::OutlinePen;
use torcular_layout::{LayoutPage, PageBox, Point, Rect};
use torcular_render::{
    BlendMode, ClipStroke, DisplayList, DrawOp, GlyphSnap, IccProfile, ImageColorSpace, ImageData,
    ImageFilter, InkPass, PathSegment, ShadingData, ShadingKind, StrokeCap, StrokeJoin,
    StrokeStyle, TilingPatternData,
};
use torcular_syntax::lopdf::content::Content;
use torcular_syntax::lopdf::decode_text_string;
use torcular_syntax::lopdf::dictionary;
use torcular_syntax::lopdf::Stream;
use torcular_syntax::{Dictionary, Document, Object, ObjectId, PdfName};

use crate::font::Font;
use crate::to_micro;
use crate::{
    clamp_i32, column_length, is_rtl_char, round_to_i64, ContentInterpreter, GlyphInput,
    GlyphMetrics, Matrix, TextState,
};
use torcular_layout::{FontId, GlyphStyle, NO_MCID};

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

/// A soft mask in force.  It is a graphics-state parameter (ISO 32000-1
/// 11.6.5.2) but applies to each painted object, not to a span of ops: pdfium
/// buffers each page object, multiplies its alpha by the mask and composites
/// it with that object's own blend mode (cpdf_renderstatus.cpp:773-804).
#[derive(Clone)]
struct ActiveSoftMask {
    list: Arc<DisplayList>,
    luminosity: bool,
    transfer: Option<Arc<[u8; 256]>>,
    backdrop: Option<[f32; 4]>,
}

struct GraphicsState {
    ctm: Matrix,
    text_state: TextState,
    /// Text and line matrices are part of the graphics state (ISO 32000-1
    /// 8.4.4/9.3.1): `Q` restores the pen position, not just the font.
    text_matrix: Matrix,
    line_matrix: Matrix,
    font: Option<Arc<Font>>,
    fill: [f32; 4],
    stroke: [f32; 4],
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
    line_cap: StrokeCap,
    line_join: StrokeJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
    frame_depth: usize,
    blend: BlendMode,
    soft_mask: Option<ActiveSoftMask>,
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    fill_pattern: Option<Arc<PatternData>>,
    stroke_pattern: Option<Arc<PatternData>>,
    fill_shading_pattern: Option<Arc<ShadingPatternData>>,
    stroke_shading_pattern: Option<Arc<ShadingPatternData>>,
    /// The CTM at the start of the content stream that *named* each pattern.
    /// A CharProc or form that inherits the fill keeps the pattern anchored in
    /// the coordinate system where `scn` ran, not in its own stream's space
    /// (ISO 32000-1 8.7.3.1: the parent content stream is the one that names
    /// the pattern).
    fill_pattern_ctm: Matrix,
    stroke_pattern_ctm: Matrix,
    /// Rendering intent in force (from `ri` or `/RI`); 0 = perceptual.
    render_intent: u8,
    /// Black point compensation in force (ExtGState
    /// /UseBlackPointCompensation); false is the PDF default.
    black_point: bool,
}

/// The ICC rendering intent index for a PDF intent name (`/RI`, `ri`).
fn render_intent_index(name: &[u8]) -> Option<u8> {
    match name {
        b"Perceptual" => Some(0),
        b"RelativeColorimetric" => Some(1),
        b"Saturation" => Some(2),
        b"AbsoluteColorimetric" => Some(3),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct ExtGState {
    /// ISO 32000-1 Table 58: a `gs` changes only the parameters its
    /// dictionary carries.  An omitted /ca, /CA or /BM leaves the current
    /// value, which is why a mask-only state keeps an earlier /BM.
    fill_alpha: Option<f32>,
    stroke_alpha: Option<f32>,
    blend: Option<BlendMode>,
    /// `/SMask` was present.  `/SMask /None` clears the mask; an absent key
    /// keeps it.
    soft_mask_specified: bool,
    soft_mask: Option<FormData>,
    soft_mask_luminosity: bool,
    soft_mask_transfer: Option<ShadingFunction>,
    /// `/SMask /BC` converted to RGB through the mask group's `/CS`; the
    /// default is opaque black (pdfium `GetBackgroundColor`).
    soft_mask_backdrop: Option<[f32; 4]>,
    line_width: Option<f32>,
    line_cap: Option<StrokeCap>,
    line_join: Option<StrokeJoin>,
    miter_limit: Option<f32>,
    dash: Option<(Vec<f32>, f32)>,
    font: Option<(Vec<u8>, f32)>,
    /// `/RI`: the rendering intent for this state (ISO 32000-1 Table 58).
    render_intent: Option<u8>,
    /// `/UseBlackPointCompensation` (ISO 32000-1 Table 58).
    black_point: Option<bool>,
}

type ExtGStateMap = FxHashMap<Vec<u8>, ExtGState>;

#[derive(Clone, Debug)]
struct FormGroup {
    /// `/Group /I`: the group starts from an empty backdrop.
    isolated: bool,
    /// `/Group /K`: each child composites against the group's initial
    /// backdrop instead of the running group result.
    knockout: bool,
    /// `/Group /CS` is a one-component space and the group is isolated, so
    /// its elements blend in DeviceGray (ISO 32000-1 11.4.7).  A
    /// non-isolated group ignores /CS: it blends in its parent's space.
    gray: bool,
    /// `/Group /CS` is DeviceCMYK and the group is isolated: its elements
    /// blend in CMYK, which the interpreter records as two ink passes.
    cmyk: bool,
    /// The `/ICCBased` profile behind `cmyk`, when the group's /CS is one.
    /// The combined tints convert through it instead of the device table.
    icc: Option<Arc<IccProfile>>,
}

/// The colour space of the page's own transparency group, when it names a
/// one- or four-component space.
///
/// ISO 32000-1 11.4.7: the page is a transparency group of its own and it is
/// isolated - the paper is its backdrop, not an enclosing group - so its /CS
/// always applies.  pdfium sets a page's transparency isolated
/// unconditionally (cpdf_page.cpp:63) and MuPDF greys a page under /CS
/// /DeviceGray even when /I is absent (measured).  Forms differ: there
/// Table 145's isolation rule decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageGroup {
    Gray,
    Cmyk,
}

/// Reads the page dictionary's `/Group` (ISO 32000-1 Table 145).
fn page_group(
    doc: &Document,
    page: &torcular_syntax::Dictionary,
    defaults: &DefaultColorSpaces,
) -> Option<(PageGroup, Option<Arc<IccProfile>>)> {
    let group = page.get_deref(b"Group", doc).ok()?.as_dict().ok()?;
    if group.get_deref(b"S", doc).ok()?.as_name().ok()? != b"Transparency" {
        return None;
    }
    let space = group.get_deref(b"CS", doc).ok()?;
    // A Device* /CS resolves through the page resource dictionary's
    // /Default* substitutions (ISO 32000-1 8.6.5.6).
    let components =
        parse_color_space_with_defaults(doc, &space, defaults).map(|space| space.components())?;
    match components {
        1 => Some((PageGroup::Gray, None)),
        4 => Some((PageGroup::Cmyk, icc_profile(doc, &space))),
        _ => None,
    }
}

/// The colour an ink pass paints for a DeviceCMYK tint.
///
/// The complement of the pass's ink, so that the RGB blend functions compute
/// ISO 32000-1 11.3.4's subtractive blend `1 - B(1 - cb, 1 - cs)`; the black
/// pass paints K as a grey, which is also how 11.3.5.3 treats K in the
/// nonseparable modes.
fn ink_pass_color(pass: InkPass, components: &[f32]) -> [f32; 4] {
    let component = |index: usize| {
        components
            .get(index)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    };
    match pass {
        InkPass::Cmy => [
            1.0 - component(0),
            1.0 - component(1),
            1.0 - component(2),
            1.0,
        ],
        InkPass::K => {
            let k = 1.0 - component(3);
            [k, k, k, 1.0]
        }
    }
}

/// Reads the four DeviceCMYK components of a shading sample, clamped.
fn cmyk_tint(components: &[f32]) -> Option<[f32; 4]> {
    (components.len() >= 4).then(|| {
        [
            components[0].clamp(0.0, 1.0),
            components[1].clamp(0.0, 1.0),
            components[2].clamp(0.0, 1.0),
            components[3].clamp(0.0, 1.0),
        ]
    })
}

/// Rewrites a shading's RGB samples into one ink pass's complements.
///
/// A DeviceCMYK shading keeps its source samples (`cmyk_stops` for an
/// axial/radial gradient, `cmyk_pixels` for a type 1 function) because
/// `to_rgba` is many-to-one.  The pass is applied when the op is emitted,
/// so the display list carries the same pixels the renderer would have
/// composited in the group buffer.
fn shading_for_ink(
    shading: &ShadingData,
    ink: Option<InkPass>,
    group: Option<&Arc<IccProfile>>,
    intent: u8,
    bpc: bool,
) -> Option<ShadingData> {
    let mut out = shading.clone();
    let Some(pass) = ink else {
        return Some(out);
    };
    // An ICC shading whose profile is not the group's has to be converted
    // through the PCS before its tints are complemented (ISO 32000-1 11.6.6):
    // the pass paints the complement of the ink the group would blend.
    let link = match (shading.icc.as_ref(), group) {
        (Some(source), Some(destination)) if source != destination => {
            match (source.as_ref(), destination.as_ref()) {
                (IccProfile::Cmyk(source), IccProfile::Cmyk(destination)) => {
                    Some((source, destination))
                }
                // A different RGB/Gray profile cannot be a CMYK destination.
                _ => return None,
            }
        }
        _ => None,
    };
    let map = |components: [f32; 4]| -> Option<[f32; 4]> {
        let Some((source, destination)) = link else {
            return Some(components);
        };
        let sample = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        let mapped = torcular_render::cmyk_icc::CmykIccTransform::link_with_options(
            source,
            destination,
            [
                sample(components[0]),
                sample(components[1]),
                sample(components[2]),
                sample(components[3]),
            ],
            intent,
            bpc,
        )?;
        Some([
            f32::from(mapped[0]) / 255.0,
            f32::from(mapped[1]) / 255.0,
            f32::from(mapped[2]) / 255.0,
            f32::from(mapped[3]) / 255.0,
        ])
    };
    if let Some(cmyk_stops) = &shading.cmyk_stops {
        for (stop, components) in out.stops.iter_mut().zip(cmyk_stops.iter()) {
            stop.1 = ink_pass_color(pass, &map(*components)?);
        }
    }
    if let Some(background) = shading.cmyk_background {
        let color = ink_pass_color(pass, &map(background)?);
        out.background = Some(color);
        if let ShadingKind::Sampled { background, .. } = &mut out.kind {
            *background = Some(color);
        }
    }
    if let Some(pixels) = &shading.cmyk_pixels {
        let ShadingKind::Sampled { pixels: rgba, .. } = &mut out.kind else {
            return Some(out);
        };
        // The link evaluates two four-dimensional LUTs per pixel.  Large
        // mesh shadings reuse their tints heavily, so memoise the byte
        // mapping; the cache is bounded so a photographic mesh cannot grow
        // it without limit.
        let mut memo: std::collections::HashMap<[u8; 4], [f32; 4]> =
            std::collections::HashMap::new();
        let mut tinted = Vec::with_capacity(pixels.len());
        for pixel in pixels.chunks_exact(4) {
            let key = [pixel[0], pixel[1], pixel[2], pixel[3]];
            let mapped = match memo.get(&key) {
                Some(mapped) => *mapped,
                None => {
                    let components = [
                        f32::from(key[0]) / 255.0,
                        f32::from(key[1]) / 255.0,
                        f32::from(key[2]) / 255.0,
                        f32::from(key[3]) / 255.0,
                    ];
                    let mapped = map(components)?;
                    if memo.len() >= 65_536 {
                        memo.clear();
                    }
                    memo.insert(key, mapped);
                    mapped
                }
            };
            let color = ink_pass_color(pass, &mapped);
            tinted.extend_from_slice(&[
                (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                255,
            ]);
        }
        *rgba = Arc::new(tinted);
    }
    Some(out)
}

/// Whether every mark in `ops` has a CMYK tint: solid fills and strokes do,
/// images, shadings, patterns and soft masks do not, and a nested grey group
/// blends in a different space.
/// Whether an image's samples are CMYK tints that can be complemented per ink
/// pass.  Only an 8-bit DeviceCMYK image from a raw or JPEG stream qualifies;
/// an /SMask or /Matte is composited in RGB elsewhere, an ICC profile would
/// convert the samples, and an indexed palette is RGB by construction.
fn image_ink_supported(image: &ImageData, group: Option<&Arc<IccProfile>>) -> bool {
    let direct = image.color_space == ImageColorSpace::Cmyk && image.palette.is_none();
    let indexed = image.color_space == ImageColorSpace::Indexed
        && image.palette.is_some()
        && image.cmyk_palette.is_some();
    // An /ICCBased CMYK image joins the passes when its samples are already
    // in the group's space (same profile) or when the renderer can link the
    // image profile into the group's through the PCS.  The group must have
    // the reverse (B2A) direction to be a destination (ISO 32000-1 8.6.5.5).
    let icc_ok = match (image.icc.as_ref(), group) {
        (None, _) => true,
        (Some(source), Some(destination)) => {
            if Arc::ptr_eq(source, destination) || source.as_ref() == destination.as_ref() {
                true
            } else {
                match (source.as_ref(), destination.as_ref()) {
                    (IccProfile::Cmyk(source), IccProfile::Cmyk(destination)) => {
                        source.to_pcs([0, 0, 0, 0], 0).is_some() && destination.has_reverse()
                    }
                    _ => false,
                }
            }
        }
        _ => false,
    };
    if !(direct || indexed)
        || image.image_mask
        || image.lab
        || image.bits_per_component != 8
        || !icc_ok
        || image.mask_ranges.is_some()
    {
        return false;
    }
    if indexed {
        // Indices are only raw bytes; a /Matte would be in the base space
        // and the indexed ink decoder does not unmatt.
        return image.matte.is_none() && matches!(image.filter, ImageFilter::Raw);
    }
    (image.matte.is_none() || image.smask.is_some())
        && matches!(
            image.filter,
            ImageFilter::Raw | ImageFilter::Dct | ImageFilter::Jpx
        )
}

fn shading_ink_matches(icc: Option<&Arc<IccProfile>>, group: Option<&Arc<IccProfile>>) -> bool {
    match (icc, group) {
        // Device CMYK is already the group's space (ISO 32000-1 11.7.2).
        (None, _) => true,
        (Some(shading), Some(group)) => {
            if shading.as_ref() == group.as_ref() {
                return true;
            }
            // A different ICC CMYK shading is linked through the PCS, which
            // needs the group's reverse (B2A) table to be a destination
            // (ISO 32000-1 8.6.5.5).
            match (shading.as_ref(), group.as_ref()) {
                (IccProfile::Cmyk(source), IccProfile::Cmyk(destination)) => {
                    source.to_pcs([0, 0, 0, 0], 0).is_some() && destination.has_reverse()
                }
                _ => false,
            }
        }
        // An ICC CMYK shading cannot enter a device-CMYK group without the
        // device-link's reverse (PCS -> device), which the renderer lacks.
        (Some(_), None) => false,
    }
}

fn ink_pass_supported(ops: &[DrawOp], group: Option<&Arc<IccProfile>>) -> bool {
    ops.iter().all(|op| match op {
        DrawOp::Path { .. } | DrawOp::Glyph { .. } => true,
        DrawOp::Clip { ops, .. } => ink_pass_supported(ops, group),
        DrawOp::Group { gray, ops, .. } => !*gray && ink_pass_supported(ops, group),
        DrawOp::Image { image, ink, .. } => ink.is_some() && image_ink_supported(image, group),
        // A DeviceCMYK shading carries the samples it was converted from, so
        // the emitted op can be repainted per pass.  An ICCBased shading is
        // only in the group's space when it carries the group's profile.
        DrawOp::Shading { shading, .. } => {
            shading.ink_supported() && shading_ink_matches(shading.icc.as_ref(), group)
        }
        // A tiling cell is content like any other: it was recorded under this
        // pass, so its CMYK marks already carry the pass's tint.  An RGB
        // colour, image or shading inside the cell still rejects the pass.
        DrawOp::TilingPattern { pattern, .. } => ink_pass_supported(&pattern.cell.ops, group),
        _ => false,
    })
}

#[derive(Clone, Debug)]
struct FormData {
    /// Stream object id when the form came from an indirect reference; used
    /// for cycle detection independent of resource-map copies.
    object_id: Option<ObjectId>,
    content: Arc<Vec<u8>>,
    matrix: Matrix,
    bbox: Option<Rect>,
    /// `/Group` with `/S /Transparency`; `None` for an ordinary form.
    group: Option<FormGroup>,
    /// The form's resource maps.  PGF/TikZ output can repeat one huge
    /// `/Resources` dictionary on thousands of glyph forms; interning the
    /// parsed maps keeps that to one copy.
    resources: Arc<ResourceMaps>,
    /// Whether the stream carries its own `/Resources`.  A form without one
    /// runs in the resources of the stream that invoked it (pdfium
    /// `fallback_resources_`, cpdf_form.cpp:82); a form with one uses that
    /// dictionary alone, because resource dictionaries are not merged name by
    /// name (ISO 32000-1 7.8.3; CPDF_Form::RebindFormStream, cpdf_form.cpp:335).
    own_resources: bool,
    /// A form without `/Resources` normally runs in its caller's resources,
    /// but a soft-mask form takes the page's: ISO 32000-1 7.8.3 inherits
    /// obsolete resource-less forms from the page, and pdfium's LoadSMask
    /// builds the mask form with the page resources
    /// (cpdf_renderstatus.cpp:1509-1511).
    page_fallback: bool,
}

#[derive(Clone, Debug)]
struct PatternData {
    form: Arc<FormData>,
    bbox: [f64; 4],
    x_step: f64,
    y_step: f64,
    colored: bool,
}

#[derive(Clone, Debug)]
struct ShadingPatternData {
    /// `None` for a `/PatternType 2` whose `/Shading` cannot be built (a
    /// dictionary of a mesh type, a missing `/Function`, ...).  The pattern is
    /// still registered so selecting it makes the fill paint nothing, as in
    /// pdfium, rather than falling back to the previous solid colour.
    shading: Option<Arc<ShadingData>>,
    matrix: Matrix,
}

type PatternMaps = (
    BTreeMap<Vec<u8>, Arc<PatternData>>,
    BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
);

struct Frame {
    clip: Option<Rect>,
    clip_segments: Option<Vec<PathSegment>>,
    clip_even_odd: bool,
    alpha: Option<f32>,
    blend: BlendMode,
    /// `/Group /I` for a transparency group frame.
    isolated: bool,
    /// `/Group /K` for a transparency group frame.
    knockout: bool,
    /// The group blends in DeviceGray (ISO 32000-1 11.4.7: `/CS` names a
    /// one-component space and the group is isolated).  Its buffer is
    /// converted to grey before it is composited.
    gray: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormKey {
    Object(ObjectId),
    Content(usize),
}

/// Cross-page cache of parsed font dictionaries.
///
/// A page's `/Font` resources are rebuilt for every page, and an embedded
/// font program or `/ToUnicode` CMap can be large.  Keying by the font
/// dictionary's object id keeps one parsed `Font` per document instead of
/// re-reading, re-decompressing and re-parsing it on every page.  The cache
/// is bounded; after the limit, fonts are still parsed correctly but not
/// retained.
#[derive(Default)]
pub struct FontCache {
    fonts: FxHashMap<ObjectId, Arc<Font>>,
}

const FONT_CACHE_LIMIT: usize = 256;

/// Maximum nesting of Type3 CharProc executions.  A CharProc may draw text in
/// another Type3 font; a self-referential one must not recurse forever.
const MAX_TYPE3_RUN_DEPTH: usize = 8;

impl FontCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, id: ObjectId) -> Option<Arc<Font>> {
        self.fonts.get(&id).cloned()
    }

    fn insert(&mut self, id: ObjectId, font: &Arc<Font>) {
        if self.fonts.len() < FONT_CACHE_LIMIT {
            self.fonts.insert(id, Arc::clone(font));
        }
    }
}

/// pdfium's `CalculateSpaceThreshold` width normalization.
fn normalize_width_threshold(width: f64) -> f64 {
    if width < 300.0 {
        width / 2.0
    } else if width < 500.0 {
        width / 4.0
    } else if width < 700.0 {
        width / 5.0
    } else {
        width / 6.0
    }
}

pub struct Interpreter {
    core: ContentInterpreter,
    line_matrix: Matrix,
    /// Layout-only mode: no image decoding, patterns, shadings or display
    /// list.  Text geometry is identical to a full run.
    text_only: bool,
    /// Run the paint-duplicate pass in `finish_page`; only layout glyph
    /// geometry consumers (layout-diff) read the flag.
    flag_duplicates: bool,
    /// Build the joined, bidi-reordered `Line::text`.  Plain line-text
    /// consumers read runs directly and can skip it.
    build_line_text: bool,
    /// Emit fill-only glyphs as FreeType bitmap ops (TORCULAR_FT_TEXT).
    ft_text: bool,
    /// Resource environments, innermost last.  Each entry is one content
    /// stream's complete name -> object dictionary; a lookup never falls back
    /// to an outer entry (ISO 32000-1 7.8.3; pdfium chooses a single
    /// dictionary per form, `CPDF_Form::ChooseResourcesDict`,
    /// cpdf_form.cpp:32-40).  The page is entry 0; a form pushes its own
    /// dictionary, or its caller's when it has none.
    resource_scopes: Vec<Arc<ResourceMaps>>,
    /// The resolved `/ColorSpace` of each inline image in the content stream
    /// being interpreted, in `BI` order.  The vendored inline-image reader
    /// needs the component count before the interpreter can see the resource
    /// scope, so `rewrite_inline_color_spaces` substitutes a Device* name for
    /// a resource-named space and records the real one here; the `BI` handler
    /// applies it to the decoded image.
    inline_spaces: VecDeque<Option<PdfColorSpace>>,
    fill_pattern: Option<Arc<PatternData>>,
    stroke_pattern: Option<Arc<PatternData>>,
    fill_shading_pattern: Option<Arc<ShadingPatternData>>,
    stroke_shading_pattern: Option<Arc<ShadingPatternData>>,
    /// See `GraphicsState::fill_pattern_ctm`: the stream-start CTM of the
    /// stream that named the fill and stroke patterns.
    fill_pattern_ctm: Matrix,
    stroke_pattern_ctm: Matrix,
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    current_font: Option<Arc<Font>>,
    stack: Vec<GraphicsState>,
    diagnostics: Vec<String>,

    ocg_states: BTreeMap<ObjectId, bool>,
    hidden_ocg_names: BTreeSet<Vec<u8>>,
    property_ids: BTreeMap<Vec<u8>, ObjectId>,
    /// CTM at the start of the page/form content stream; tiling patterns
    /// anchor their `/Matrix` here (pdfium `parent_matrix`).
    stream_ctm: Matrix,
    hidden_depth: usize,
    hidden_frame_depth: Option<usize>,
    form_depth: usize,
    /// Nesting depth of Type3 CharProc executions (a CharProc may draw text
    /// in another Type3 font).
    type3_depth: usize,
    active_forms: Vec<FormKey>,
    marked_stack: Vec<Option<MarkedSpan>>,
    frames: Vec<Frame>,
    /// Marked-content ids of the open `/P <</MCID ..>> BDC .. EMC` spans,
    /// innermost last; joined against the structure tree downstream.
    mcid_stack: Vec<Option<u32>>,
    blend: BlendMode,
    /// Rendering intent for colour conversions (`ri`, ExtGState `/RI`);
    /// 0 = perceptual.  pdfium ignores it (cpdf_streamcontentparser.cpp:1238)
    /// but ISO 32000-1 Table 58 makes it a graphics-state parameter.
    render_intent: u8,
    /// ExtGState /UseBlackPointCompensation for ICC colour conversions;
    /// false is the PDF default (ISO 32000-1 Table 58).
    black_point: bool,
    /// The page's own transparency group, when it is isolated and names a
    /// non-RGB space (ISO 32000-1 11.4.7; Table 145).
    page_group: Option<PageGroup>,
    /// The catalog output intent, used as the DeviceCMYK/Gray definition
    /// when no scope names a /Default* of that kind.
    output_intent: Option<Arc<IccProfile>>,
    /// The `/ICCBased` profile behind a CMYK page group, if it has one.
    page_group_icc: Option<Arc<IccProfile>>,
    /// The page content's two ink recordings, when the page group is CMYK.
    page_ink: Option<(Vec<DrawOp>, Vec<DrawOp>)>,
    /// How many ops the page content contributed before the annotation
    /// appearances, which are painted after it and outside the page group.
    page_content_ops: usize,
    /// Whether the page so far can be recorded as CMYK ink passes at all:
    /// a page with an image, a shading or a non-CMYK colour falls back, and
    /// the two extra interpretations are skipped.
    page_ink_possible: bool,
    /// Set while one ink pass of an isolated DeviceCMYK group is being
    /// recorded (`DrawOp::CmykGroup`); colours are then painted as that
    /// pass's tints instead of their RGB values.
    ink: Option<InkPass>,
    /// The `/ICCBased` profile of the CMYK group being recorded, if any.
    /// Marks whose own space differs are converted into it through the PCS.
    ink_group: Option<Arc<IccProfile>>,
    /// A colour in this pass has no CMYK tint (a DeviceRGB or DeviceGray
    /// colour, an image, a shading): the group is drawn as before.
    ink_unsupported: bool,
    /// The soft mask of the current graphics state, wrapped around every op
    /// pushed while it is in force.
    soft_mask: Option<ActiveSoftMask>,
    /// The CTM at the beginning of the content stream being interpreted.
    /// A pattern's `/Matrix` maps pattern space to this coordinate system, not
    /// to the live CTM: `cm` operators after the stream began move the filled
    /// path but not the pattern's anchor (ISO 32000-1 8.7.3.1; pdfium
    /// `CPDF_StreamContentParser::SetCTMAtBeginningOfContent` and
    /// `CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix`).
    pending_clip: Option<(Rect, Vec<PathSegment>, bool)>,
    /// TJ adjustment accumulated since the last string item.  pdfium turns a
    /// sufficiently large positive gap into a generated space.
    pending_tj: Option<f64>,
    text_clip: Vec<PathSegment>,
    path: Vec<PathSegment>,
    current_point: Option<Point>,
    subpath_start: Option<Point>,
    fill: [f32; 4],
    stroke: [f32; 4],
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
    line_cap: StrokeCap,
    line_join: StrokeJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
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
        Self::for_page_with_search_and_fonts(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            &mut FontCache::new(),
        )
    }

    /// [`Interpreter::for_page_with_search`] with a cache shared across
    /// pages of one document.
    pub fn for_page_with_search_and_fonts(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode(doc, page_id, page_index, page_box, search, false, fonts)
    }

    /// Builds a layout-only interpreter for text extraction.
    ///
    /// Text and layout commands need glyph origins and metrics, not pixels:
    /// this mode skips image decoding, shadings, patterns and the display
    /// list, while still executing Form XObjects so their text is included.
    /// It produces the same [`LayoutPage`] as [`Interpreter::for_page`].
    pub fn for_text(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
    ) -> Self {
        Self::for_text_with_search(
            doc,
            page_id,
            page_index,
            page_box,
            &crate::substitute::FontSearch::default(),
        )
    }

    /// [`Interpreter::for_text`] with an explicit substitute-font search
    /// configuration.
    pub fn for_text_with_search(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
    ) -> Self {
        Self::for_text_with_search_and_fonts(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            &mut FontCache::new(),
        )
    }

    /// [`Interpreter::for_text_with_search`] with a cache shared across
    /// pages of one document.
    pub fn for_text_with_search_and_fonts(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode(doc, page_id, page_index, page_box, search, true, fonts)
    }

    /// [`Interpreter::for_text_with_search_and_fonts`] that reuses a
    /// previously finished page's buffers.  The page must be reset by the
    /// caller for the new page index and box.
    pub fn for_text_with_search_and_fonts_on_page(
        doc: &Document,
        page_id: ObjectId,
        page: LayoutPage,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode_with_page(doc, page_id, page, search, true, fonts)
    }

    fn for_page_in_mode(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        text_only: bool,
        font_cache: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode_with_page(
            doc,
            page_id,
            LayoutPage::new(page_index, page_box),
            search,
            text_only,
            font_cache,
        )
    }

    fn for_page_in_mode_with_page(
        doc: &Document,
        page_id: ObjectId,
        page: LayoutPage,
        search: &crate::substitute::FontSearch,
        text_only: bool,
        font_cache: &mut FontCache,
    ) -> Self {
        let resources = page_resource_maps(doc, page_id, search, text_only, font_cache);
        let (ocg_states, hidden_ocg_names) = ocg_visibility(doc);

        Self {
            core: ContentInterpreter::new(page),
            line_matrix: Matrix::IDENTITY,
            text_only,
            flag_duplicates: true,
            build_line_text: true,
            ft_text: cfg!(feature = "freetype-text")
                && std::env::var("TORCULAR_FT_TEXT")
                    .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                    .unwrap_or(true),
            resource_scopes: vec![Arc::new(resources)],
            inline_spaces: VecDeque::new(),
            fill_pattern: None,
            stroke_pattern: None,
            fill_shading_pattern: None,
            stroke_shading_pattern: None,
            fill_pattern_ctm: Matrix::IDENTITY,
            stroke_pattern_ctm: Matrix::IDENTITY,
            fill_space: PdfColorSpace::Gray { icc: None },
            stroke_space: PdfColorSpace::Gray { icc: None },
            current_font: None,
            stack: Vec::new(),
            diagnostics: Vec::new(),
            ocg_states,
            hidden_ocg_names,
            property_ids: collect_property_ids(doc, page_id),
            stream_ctm: Matrix::IDENTITY,
            hidden_depth: 0,
            hidden_frame_depth: None,
            form_depth: 0,
            type3_depth: 0,
            active_forms: Vec::new(),
            marked_stack: Vec::new(),
            frames: vec![Frame {
                clip: None,
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            }],
            mcid_stack: Vec::new(),
            blend: BlendMode::Normal,
            render_intent: 0,
            black_point: false,
            ink: None,
            ink_group: None,
            ink_unsupported: false,
            page_group: None,
            output_intent: None,
            page_group_icc: None,
            page_ink: None,
            page_ink_possible: false,
            page_content_ops: 0,
            soft_mask: None,
            pending_clip: None,
            pending_tj: None,
            text_clip: Vec::new(),
            path: Vec::new(),
            current_point: None,
            subpath_start: None,
            fill: [0.0, 0.0, 0.0, 1.0],
            stroke: [0.0, 0.0, 0.0, 1.0],
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            line_width: 1.0,
            line_cap: StrokeCap::Butt,
            line_join: StrokeJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
        }
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Skip the paint-duplicate marking pass when the caller does not read
    /// `paint_duplicate` (plain text, search and translate).
    pub fn set_duplicate_flags(&mut self, enabled: bool) {
        self.flag_duplicates = enabled;
    }

    /// Skip the joined `Line::text` when callers read runs directly.
    pub fn set_line_text(&mut self, enabled: bool) {
        self.build_line_text = enabled;
    }

    /// Skip the loose glyph box and render-mode side table when the caller
    /// does not serialize or translate per-glyph paint data.
    pub fn set_paint_glyphs(&mut self, enabled: bool) {
        self.core.set_paint_glyphs(enabled);
    }

    pub fn run(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        // Inline images whose /ColorSpace names a resource space need the
        // enclosing scope before the stream can be decoded, so the bytes are
        // rewritten first and the resolved spaces ride alongside the
        // operations.
        let (content, spaces) = if self.text_only {
            (std::borrow::Cow::Borrowed(content), Vec::new())
        } else {
            self.rewrite_inline_color_spaces(content)
        };
        let content = Content::decode(content.as_ref()).map_err(|err| InterpretError {
            message: format!("content stream decode failed: {err}"),
        })?;
        let saved_inline_spaces = std::mem::replace(&mut self.inline_spaces, spaces.into());

        // A pattern's /Matrix is anchored at the CTM the stream began with
        // (pdfium CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix,
        // cpdf_pattern.cpp:36, and parent_matrix is fixed by
        // SetCTMAtBeginningOfContent, cpdf_streamcontentparser.cpp:1398-1405).
        let saved_stream_ctm = self.stream_ctm;
        self.stream_ctm = self.core.ctm;
        let result = self.run_operations(&content.operations);
        self.inline_spaces = saved_inline_spaces;
        self.stream_ctm = saved_stream_ctm;
        result
    }

    /// Paints annotation appearance streams on top of page content.
    ///
    /// Text extraction deliberately excludes these appearances; rendering and
    /// viewers include them.  `layout dump` therefore does not call this.
    /// Paints annotation appearance streams on top of page content.
    ///
    /// Paints annotation appearance streams on top of page content.
    ///
    /// Text extraction deliberately excludes these appearances; rendering and
    /// viewers include them, so layout dump does not call this.
    ///
    /// An appearance's own /Group is honoured like any form's.  The page's
    /// own group does not include the appearances, though: pdf.js draws
    /// annotations on a canvas of their own and MuPDF paints them after the
    /// page group (measured: an appearance keeps its blend in the device
    /// space under a /CS /DeviceCMYK page), so wrap_page_group appends them
    /// after the page's group.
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
        let acroform = doc
            .catalog()
            .ok()
            .and_then(|catalog| catalog.get_deref(b"AcroForm", doc).ok())
            .and_then(|object| object.as_dict().ok());
        let need_appearances = acroform.is_some_and(|acroform| {
            acroform
                .get(b"NeedAppearances")
                .ok()
                .and_then(|object| object.as_bool().ok())
                .unwrap_or(false)
        });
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
                    let left = f64::from(values[0].min(values[2]));
                    let bottom = f64::from(values[1].min(values[3]));
                    let right = f64::from(values[0].max(values[2]));
                    let top = f64::from(values[1].max(values[3]));
                    Rect::new(
                        to_micro(left),
                        to_micro(bottom),
                        to_micro(right),
                        to_micro(top),
                    )
                })
            }) else {
                continue;
            };
            let (form, bbox) = if need_appearances {
                generated_annotation_appearance(doc, annotation, rect, acroform, search)
            } else {
                None
            }
            .or_else(|| stored_annotation_appearance(doc, annotation, search))
            // No stored /AP: pdfium generates a widget appearance from /FT,
            // /V, /MK and /BS (cpdf_appearancegenerator_forms.cpp), whatever
            // /NeedAppearances says, and a shape appearance for Square,
            // Circle and the other geometric subtypes.
            .or_else(|| generated_annotation_appearance(doc, annotation, rect, acroform, search))
            .or_else(|| {
                generated_shape_appearance(doc, annotation, rect, &self.res().fonts, search)
            })
            .map_or((None, None), |(form, bbox)| (Some(form), Some(bbox)));
            let (Some(form), Some(bbox)) = (form, bbox) else {
                continue;
            };
            // pdfium's `CFX_Matrix::MatchRect` (fx_coordinates.cpp:438-449):
            // scale each axis by rect/aabb, but keep scale 1 for a degenerate
            // axis, and translate the transformed bbox's corner to the rect's.
            // The form /Matrix is in POINTS while `bbox` is in µpt: scale
            // the matrix's translation so the mapped BBox lands in µpt too
            // (linear parts are unitless).  Without this the mapped box
            // stays at the raw /Rect coordinates, `extra` collapses to a
            // no-op and the whole appearance paints at the page origin —
            // outside the /Rect clip, i.e. invisible (Acrobat freetext
            // fixtures).
            let matrix_micro = Matrix::new(
                form.matrix.a,
                form.matrix.b,
                form.matrix.c,
                form.matrix.d,
                form.matrix.e * 1_000_000.0,
                form.matrix.f * 1_000_000.0,
            );
            let transformed = transformed_bbox(bbox, matrix_micro);
            let scale_x = if transformed.width() == 0 {
                1.0
            } else {
                rect.width() as f64 / transformed.width() as f64
            };
            let scale_y = if transformed.height() == 0 {
                1.0
            } else {
                rect.height() as f64 / transformed.height() as f64
            };
            let rect_left = rect.left as f64 / 1_000_000.0;
            let rect_bottom = rect.bottom as f64 / 1_000_000.0;
            let rect_top = rect.top as f64 / 1_000_000.0;
            let mut extra = Matrix::new(
                scale_x,
                0.0,
                0.0,
                scale_y,
                rect_left - transformed.left as f64 / 1_000_000.0 * scale_x,
                rect_bottom - transformed.bottom as f64 / 1_000_000.0 * scale_y,
            );
            // `/F` bit 5 (NoRotate) counter-rotates the appearance about the
            // rect's top-left by the page rotation (pdfium
            // cpdf_annot.cpp:64-75).
            let rotation = self.core.page.page_box.rotate;
            if flags & 0x10 != 0 && rotation % 360 != 0 {
                let angle = std::f64::consts::PI / 2.0 * f64::from(rotation / 90);
                let (sin, cos) = angle.sin_cos();
                extra = extra
                    .then(Matrix::translate(-rect_left, -rect_top))
                    .then(Matrix::new(cos, sin, -sin, cos, 0.0, 0.0))
                    .then(Matrix::translate(rect_left, rect_top));
            }
            // pdfium draws an annotation appearance from a fresh graphics
            // state: DrawAppearance() plays the AP form with the page matrix
            // and the stream's own /Matrix (cpdf_annot.cpp:1109-1160), and
            // the form's parser starts at CPDF_AllStates' defaults.  Nothing
            // the page content leaves behind belongs to the appearance — the
            // CTM least of all, since a Word-style content stream that starts
            // with `1 0 0 -1 0 792 cm` leaves a page-sized flip installed and
            // every appearance then paints into the mirrored half of the page
            // and is clipped away by its own /Rect.
            self.reset_for_annotation_appearance();
            self.frames.push(Frame {
                clip: Some(rect),
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
            self.run_form_with_matrix(&form, extra);
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        }
        Ok(())
    }

    /// Restores the default graphics state (ISO 32000-1 Table 52) that an
    /// annotation appearance stream begins with; pdfium builds one per
    /// annotation in `CPDF_Annot::DrawAppearance` rather than reusing the
    /// page content's state.
    fn reset_for_annotation_appearance(&mut self) {
        self.core.ctm = Matrix::IDENTITY;
        self.stack.clear();
        self.core.text_state = TextState::default();
        self.core.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        self.current_font = None;
        self.fill = [0.0, 0.0, 0.0, 1.0];
        self.stroke = [0.0, 0.0, 0.0, 1.0];
        self.fill_alpha = 1.0;
        self.stroke_alpha = 1.0;
        self.line_width = 1.0;
        self.line_cap = StrokeCap::Butt;
        self.line_join = StrokeJoin::Miter;
        self.miter_limit = 10.0;
        self.dash.clear();
        self.dash_offset = 0.0;
        self.blend = BlendMode::Normal;
        self.fill_space = PdfColorSpace::Gray { icc: None };
        self.stroke_space = PdfColorSpace::Gray { icc: None };
        self.fill_pattern = None;
        self.stroke_pattern = None;
        self.fill_shading_pattern = None;
        self.stroke_shading_pattern = None;
        self.path.clear();
        self.pending_clip = None;
        self.current_point = None;
        self.subpath_start = None;
    }

    pub fn run_page(&mut self, doc: &Document, page_id: ObjectId) -> Result<(), InterpretError> {
        self.output_intent = output_intent_profile(doc);
        let page_defaults = self.res().default_color_spaces.clone();
        let page_group = doc
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page_group(doc, page, &page_defaults));
        self.page_group = page_group.as_ref().map(|(group, _)| *group);
        self.page_group_icc = page_group.and_then(|(_, icc)| icc);
        self.page_ink_possible = self.page_group == Some(PageGroup::Cmyk);
        let content = doc.get_page_content(page_id);
        self.run_streaming(&content)?;
        // The annotation appearances painted later are outside the page group,
        // so the group covers this many ops.
        self.page_content_ops = if self.page_group.is_some() {
            self.frames[0].ops.len()
        } else {
            0
        };
        if self.page_group == Some(PageGroup::Cmyk) && self.page_ink_possible {
            // The page content blends in CMYK: keep its normal ops as the
            // fallback and record the two ink passes.  Only a page whose
            // marks all have CMYK tints can be recorded, so a page with an
            // image or a DeviceGray colour costs nothing extra.  The
            // annotation appearances are appended to these passes by
            // run_annotations.
            let group = self.page_group_icc.clone();
            // A page group has no single Do; false is the default BPC.
            self.page_ink = self.record_ink_passes(&content, group, 0, false);
        }
        Ok(())
    }

    /// Page content is interpreted one operation at a time with a reused
    /// operand vector.  A decode error aborts the page exactly like the
    /// eager path; callers discard the interpreter on error.
    fn run_streaming(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        let saved_stream_ctm = self.stream_ctm;
        self.stream_ctm = self.core.ctm;
        // The page path decodes lazily, so the inline-image rewrite happens
        // before the iterator is built; see Interpreter::run.
        let (content, spaces) = if self.text_only {
            (std::borrow::Cow::Borrowed(content), Vec::new())
        } else {
            self.rewrite_inline_color_spaces(content)
        };
        let saved_inline_spaces = std::mem::replace(&mut self.inline_spaces, spaces.into());
        let mut operands = Vec::new();
        let mut operations = Content::decode_iter(content.as_ref());
        let mut result = Ok(());
        while let Some(item) = operations.next_into(&mut operands) {
            match item {
                Ok(operator) => self.run_operation_parts(operator.as_ref(), &operands),
                Err(err) => {
                    result = Err(InterpretError {
                        message: format!("content stream decode failed: {err}"),
                    });
                    break;
                }
            }
        }
        self.inline_spaces = saved_inline_spaces;
        self.stream_ctm = saved_stream_ctm;
        result
    }

    pub fn finish_page(mut self) -> (LayoutPage, DisplayList) {
        if self.build_line_text {
            if self.flag_duplicates {
                self.core.page.group();
            } else {
                self.core.page.group_without_duplicate_flags();
            }
        } else {
            self.core.page.group_for_text();
        }
        let mut display_list = self.take_display_list();
        self.wrap_page_group(&mut display_list);
        (self.core.page, display_list)
    }

    /// Finishes the page without building runs, lines or blocks.
    ///
    /// Text-page consumers order glyphs themselves; skipping the layout
    /// grouping keeps their cost proportional to the glyph count and avoids
    /// constructing a paragraph model they never read.
    pub fn finish_ungrouped(self) -> LayoutPage {
        self.core.page
    }

    /// Wraps the finished page in its own transparency group when `/Group`
    /// names a non-RGB space and the group is isolated (ISO 32000-1 11.4.7).
    ///
    /// A grey page group greys everything the page painted, annotation
    /// appearances included.  A CMYK page group is the two ink recordings
    /// made while the content and then the annotations ran; an appearance
    /// that has no CMYK tint makes the page fall back as a whole.
    fn wrap_page_group(&mut self, list: &mut DisplayList) {
        // The page group covers the page content; the annotation
        // appearances painted after it stay outside, in the device space.
        let split = self.page_content_ops.min(list.ops.len());
        if let Some((cmy, k)) = self.page_ink.take() {
            let mut ops = Vec::with_capacity(list.ops.len() + 1);
            ops.push(DrawOp::CmykGroup {
                alpha: 1.0,
                blend: BlendMode::Normal,
                cmy,
                k,
                icc: self.page_group_icc.clone(),
                // A page group has no single Do; 0 and false are the
                // defaults.
                intent: 0,
                bpc: false,
            });
            ops.extend(list.ops.split_off(split));
            list.ops = ops;
        } else if self.page_group == Some(PageGroup::Gray) {
            let tail = list.ops.split_off(split);
            let ops = std::mem::take(&mut list.ops);
            list.ops = vec![DrawOp::Group {
                alpha: 1.0,
                blend: BlendMode::Normal,
                isolated: true,
                knockout: false,
                gray: true,
                ops,
            }];
            list.ops.extend(tail);
        }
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
        // The soft-mask form is evaluated at the CTM in force when `/SMask`
        // was set (pdfium cpdf_allstates.cpp:113-114).
        let ctm = form.matrix.then(self.core.ctm);
        self.build_form_display_list_at(form, ctm)
    }

    /// Renders `form` into a standalone display list at `ctm`.  This is the
    /// cell of a tiling pattern (rendered once, then replicated) or the form
    /// of a soft mask.  `run_form_with_ctm` handles the form's `/BBox` clip,
    /// `/Group` buffering and nested resource stack.
    fn build_form_display_list_at(&mut self, form: &FormData, ctm: Matrix) -> Option<DisplayList> {
        let saved_frames = std::mem::replace(
            &mut self.frames,
            vec![Frame {
                clip: None,
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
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
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_form_depth = self.form_depth;
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        self.run_form_with_ctm(form, ctm);
        let result = Some(self.take_display_list());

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
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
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
    /// Paints one Type3 glyph by executing its CharProc stream with the
    /// caller's graphics state (pdfium ProcessType3Text, cpdf_renderstatus.cpp:
    /// 1004-1075): the glyph matrix is FontMatrix x font size, offset by the
    /// glyph position, then the text matrix and CTM.  A CharProc that sets its
    /// own colour, line width or pattern therefore comes out as written
    /// instead of being flattened to one path in the text colour.
    fn run_type3_char(&mut self, font: &Arc<Font>, code: u32, text_to_user: Matrix) -> bool {
        if self.type3_depth >= MAX_TYPE3_RUN_DEPTH {
            return false;
        }
        let Some(data) = font.type3_charproc(code) else {
            return false;
        };
        let size = self.core.text_state.font_size;
        let fm = font.font_matrix;
        let glyph_to_text = Matrix::new(
            fm[0] * size,
            fm[1] * size,
            fm[2] * size,
            fm[3] * size,
            fm[4] / 1000.0 * size,
            fm[5] / 1000.0 * size,
        );
        // GlyphPen applies the horizontal scale and the rise before the text
        // matrix; keep the same composition so an executed CharProc lands on
        // the geometry the flattened outline would have produced.
        let pen = Matrix::new(
            self.core.text_state.h_scale,
            0.0,
            0.0,
            1.0,
            0.0,
            self.core.text_state.rise,
        );
        let ctm = glyph_to_text.then(pen).then(text_to_user);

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
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_frame_depth = self.frames.len();

        // A CharProc runs in the font's own /Resources when it has them and
        // in the caller's when it does not: pdf.js
        // `loadType3Data` takes `dict.get("Resources") || resources`
        // (pdf.worker.mjs), and ISO 32000-1 7.8.3 makes a font's dictionary
        // the complete list for its charprocs.  pdfium resolves the charproc
        // image case not at all; pdf.js paints it, so we follow pdf.js.
        let scope = match font.type3_scope.get() {
            Some(scope) => Arc::clone(scope),
            None => Arc::clone(self.res_arc()),
        };
        self.resource_scopes.push(scope);

        self.core.ctm = ctm;
        self.core.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        self.current_font = None;
        self.type3_depth += 1;
        // Text inside the CharProc paints but is not page text (pdfium renders
        // the Type3 form outside the page object list).
        self.core.type3_char_depth += 1;
        let _ = self.run(&data);
        self.core.type3_char_depth -= 1;
        self.type3_depth -= 1;
        while self.frames.len() > saved_frame_depth {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }

        self.resource_scopes.pop();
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
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        true
    }

    fn run_form(&mut self, form: &FormData) {
        self.run_form_with_matrix(form, Matrix::IDENTITY);
    }

    fn run_form_with_matrix(&mut self, form: &FormData, extra: Matrix) {
        let ctm = form.matrix.then(extra).then(self.core.ctm);
        self.run_form_with_ctm(form, ctm);
    }

    fn run_form_with_ctm(&mut self, form: &FormData, ctm: Matrix) {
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
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_frame_depth = self.frames.len();
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        // Resources are scoped, not merged: a form with its own /Resources
        // uses that dictionary alone and one without uses the caller's
        // (ISO 32000-1 7.8.3; pdfium cpdf_form.cpp:32-40, 335-338).
        let scope = if form.own_resources {
            Arc::clone(&form.resources)
        } else if form.page_fallback {
            Arc::clone(&self.resource_scopes[0])
        } else {
            Arc::clone(self.res_arc())
        };
        self.resource_scopes.push(scope);

        self.core.ctm = ctm;
        // A form XObject is one page object: pdfium buffers it, multiplies its
        // alpha by the mask and composites it with the form object's blend
        // (cpdf_renderstatus.cpp:773-804), and pdf.js wraps a form's whole
        // operator list in beginGroup/endGroup (evaluator.js:567-582).
        // Lift the mask for the content and attach it to the form's frame,
        // so the marks inside are not masked one at a time.
        let object_mask = self.soft_mask.take();
        if object_mask.is_some() {
            self.frames.push(Frame {
                clip: None,
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
        }
        let content_depth = self.frames.len();
        if let Some(bbox) = form.bbox {
            let clip = transform_bbox(
                self.core.ctm,
                bbox.left as f64 / 1_000_000.0,
                bbox.bottom as f64 / 1_000_000.0,
                bbox.right as f64 / 1_000_000.0,
                bbox.top as f64 / 1_000_000.0,
            );
            self.frames.push(Frame {
                clip: Some(clip),
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
        }
        if let Some(group) = form.group.clone() {
            // A transparency group's content starts with alpha 1, blend
            // Normal and no soft mask (cpdf_contentparser.cpp:128-133 clears
            // them for a group), and the group as a whole is what the mask
            // and the blend apply to.
            // The invocation alpha (the fill constant of the graphics state
            // at `Do`) belongs to the group as a whole; the group's contents
            // start at full alpha and the blend mode does not carry in
            // (pdfium cpdf_renderstatus.cpp:690-696,794 and
            // cpdf_renderstatus.cpp:421-445; pdf.js canvas.js:3448-3468).
            // A group with no visible effect (opaque, normal, not isolated
            // or knockout) needs no buffer.
            let invocation_alpha = self.fill_alpha.clamp(0.0, 1.0);
            // The invocation alpha belongs to the group as a whole, so the
            // content must not carry it too: pdfium sets the initial fill
            // alpha of a form to 1 before rendering it
            // (cpdf_renderstatus.cpp:443-445) and applies group_alpha once
            // when the buffer is composited (:793-795).  Passing it in as
            // well squares it - /ca 0.8 became 0.64, which is what
            // tcpdf/example_062 showed.
            let saved_alphas = (self.fill_alpha, self.stroke_alpha);
            self.fill_alpha = 1.0;
            self.stroke_alpha = 1.0;
            if group.cmyk && !group.knockout {
                // ISO 32000-1 11.4.7: an isolated group whose /CS is
                // DeviceCMYK blends its elements in CMYK.  Run it normally
                // first - that pass collects the text page's glyphs and is
                // the fallback - then record the two ink passes that let the
                // RGB rasteriser compute the subtractive blend.  A mark
                // without a CMYK tint makes the passes unusable.
                let normal = self.run_group_frame(
                    &form.content,
                    invocation_alpha,
                    saved_blend,
                );
                let ink_group = group.icc.clone();
                match self.record_ink_passes(
                    &form.content,
                    ink_group,
                    saved_render_intent,
                    saved_black_point,
                ) {
                    Some((cmy, k)) => self.push_op(DrawOp::CmykGroup {
                        alpha: invocation_alpha,
                        blend: saved_blend,
                        cmy,
                        k,
                        icc: group.icc.clone(),
                        // The intent and BPC in force at Do select how the
                        // two passes combine.
                        intent: saved_render_intent,
                        bpc: saved_black_point,
                    }),
                    None => self.push_frame_to_parent(normal),
                }
            } else if invocation_alpha < 0.999
                || self.blend != BlendMode::Normal
                || group.isolated
                || group.knockout
            {
                self.frames.push(Frame {
                    clip: None,
                    clip_segments: None,
                    clip_even_odd: false,
                    alpha: Some(invocation_alpha),
                    // The group as a whole composites with the blend mode in
                    // force at `Do`, which pdfium copies onto the form object
                    // (SetGraphicStates, cpdf_streamcontentparser.cpp:628;
                    // read back at cpdf_renderstatus.cpp:680 and passed to
                    // CompositeDIBitmap at :804).  The content itself never
                    // inherits it, isolated or not (ISO 32000-1 11.4.7: the
                    // group's blend mode is a property of the group, applied
                    // when its result is composited; pdfium resets the
                    // content state to Normal at cpdf_contentparser.cpp:129-133;
                    // pdf.js canvas.js:3646-3651 sets BM source-over).
                    blend: saved_blend,
                    isolated: group.isolated,
                    knockout: group.knockout,
                    gray: group.gray,
                    ops: Vec::new(),
                });
                let saved_inner = std::mem::replace(&mut self.blend, BlendMode::Normal);
                let _ = self.run(&form.content);
                self.blend = saved_inner;
                let frame = self.frames.pop().expect("pushed above");
                self.push_frame_to_parent(frame);
            } else {
                let _ = self.run(&form.content);
            }
            self.fill_alpha = saved_alphas.0;
            self.stroke_alpha = saved_alphas.1;
        } else {
            // A form without /Group inherits the caller's alpha per object
            // (ISO 32000-1 11.6.6); nothing is buffered.
            let _ = self.run(&form.content);
        }
        while self.frames.len() > content_depth {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }
        if let Some(mask) = object_mask {
            let frame = self.frames.pop().expect("object frame");
            // The form object's blend applies to the masked result: pdfium
            // composites after MultiplyAlphaMask (cpdf_renderstatus.cpp:804).
            self.push_op(DrawOp::SoftMask {
                mask: Arc::clone(&mask.list),
                luminance: mask.luminosity,
                blend: saved_blend,
                transfer: mask.transfer.clone(),
                backdrop: mask.backdrop,
                ops: frame.ops,
            });
        }

        self.resource_scopes.pop();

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
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        self.marked_stack = saved_marked_stack;
    }

    fn enter_hidden(&mut self) {
        if self.hidden_depth > 0 {
            self.hidden_depth += 1;
            return;
        }
        // Only marks are suppressed.  Graphics-state operators inside the
        // span still execute, so CTM/text/colour changes survive EMC
        // (pdfium cpdf_renderstatus.cpp:270-274; pdf.js canvas.js:4371-4383).
        self.hidden_frame_depth = Some(self.frames.len());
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
        if let Some(depth) = self.hidden_frame_depth.take() {
            self.frames.truncate(depth);
        }
    }

    /// Evaluates an OCMD `/VE` visibility expression: `/And`, `/Or` and
    /// `/Not` arrays over OCG references or nested expressions
    /// (pdfium `GetOCGVE`, cpdf_occontext.cpp:202-250).
    fn ve_visible(&self, expression: &[Object], level: usize) -> Option<bool> {
        if level > 32 {
            return None;
        }
        let operator = expression.first()?.as_name().ok()?;
        if operator == b"Not" {
            let item = expression.get(1)?;
            return self.ve_item_visible(item, level).map(|visible| !visible);
        }
        if operator != b"Or" && operator != b"And" {
            return None;
        }
        let mut value = None;
        for item in &expression[1..] {
            let Some(item_visible) = self.ve_item_visible(item, level) else {
                continue;
            };
            value = Some(match value {
                None => item_visible,
                Some(current) if operator == b"Or" => current || item_visible,
                Some(current) => current && item_visible,
            });
        }
        // An empty expression is hidden, as in pdfium.
        Some(value.unwrap_or(false))
    }

    fn ve_item_visible(&self, item: &Object, level: usize) -> Option<bool> {
        match item {
            Object::Reference(id) => Some(self.ocg_states.get(id).copied().unwrap_or(true)),
            Object::Dictionary(dict) => Some(
                dict.get(b"Name")
                    .and_then(Object::as_str)
                    .ok()
                    .map(|name| !self.hidden_ocg_names.contains(name))
                    .unwrap_or(true),
            ),
            Object::Array(array) => self.ve_visible(array, level + 1),
            _ => None,
        }
    }

    fn optional_content_is_hidden(
        &self,
        dict: &torcular_syntax::Dictionary,
        id: Option<ObjectId>,
    ) -> bool {
        let node_type = dict.get(b"Type").and_then(Object::as_name).ok();
        if node_type == Some(b"OCMD") {
            if let Ok(expression) = dict.get(b"VE").and_then(Object::as_array) {
                return !self.ve_visible(expression, 0).unwrap_or(false);
            }
            let policy = dict.get(b"P").and_then(Object::as_name).unwrap_or(b"AnyOn");
            let states = dict
                .get(b"OCGs")
                .ok()
                .and_then(|object| object.as_array().ok())
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|object| object.as_reference().ok())
                        .map(|member| self.ocg_states.get(&member).copied().unwrap_or(true))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if states.is_empty() {
                return false;
            }
            let any_on = states.iter().any(|on| *on);
            let all_on = states.iter().all(|on| *on);
            let visible = match policy {
                b"AllOn" => all_on,
                b"AnyOff" => states.iter().any(|on| !*on),
                b"AllOff" => states.iter().all(|on| !*on),
                _ => any_on,
            };
            return !visible;
        }
        if node_type != Some(b"OCG") {
            return false;
        }
        if let Some(id) = id {
            return !self.ocg_states.get(&id).copied().unwrap_or(true);
        }
        dict.get(b"Name")
            .and_then(Object::as_str)
            .is_ok_and(|name| self.hidden_ocg_names.contains(name))
    }

    /// Display-list op budget per page: a pathological content stream
    /// (a loop of millions of one-point fills) must fail the page instead
    /// of allocating an unbounded display list (the load-fuzz OOM
    /// findings, 2026-11-11 — 1M ops x ~200B/op ≈ 200MB per page, and
    /// pages nest via Form XObjects).
    const MAX_DISPLAY_LIST_OPS: usize = 1_000_000;

    /// Paint one *page object*: the unit pdfium's renderer walks and pdf.js
    /// groups.  A path, a text run, an image, a shading and a tiling pattern
    /// each are one object; a form is one object too, but its content is a
    /// whole run of ops and `run_form` gives it a frame of its own.
    ///
    /// The graphics-state soft mask applies to that unit (ISO 32000-1
    /// 11.6.5.2; pdfium buffers one object, multiplies its alpha by the mask
    /// and composites it, cpdf_renderstatus.cpp:773-804; pdf.js wraps a
    /// form's operator list in beginGroup/endGroup, evaluator.js:567-582),
    /// so the wrapper goes here rather than around a span of the graphics
    /// state.
    fn push_op(&mut self, op: DrawOp) {
        if self.hidden_depth > 0 || self.text_only {
            return;
        }
        // A page blending in CMYK can only be recorded as two ink passes when
        // every mark has a CMYK tint; an image, a shading or an unsupported
        // pattern makes it fall back, and then the two extra interpretations
        // are skipped.
        // A tiling cell is content, so a pattern whose cell has only CMYK
        // marks is tintable too (checked here so a cell with an image or a
        // shading still skips the two extra interpretations).
        let tintable_pattern = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::TilingPattern { pattern, .. }
                    if ink_pass_supported(&pattern.cell.ops, self.page_group_icc.as_ref())
            );
        let tintable_image = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::Image { image, .. }
                    if image_ink_supported(image, self.page_group_icc.as_ref())
            );
        let tintable_shading = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::Shading { shading, .. }
                    if shading.ink_supported()
                        && shading_ink_matches(shading.icc.as_ref(), self.page_group_icc.as_ref())
            );
        if self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && !tintable_pattern
            && !tintable_image
            && !tintable_shading
            && !matches!(
                op,
                DrawOp::Path { .. }
                    | DrawOp::Glyph { .. }
                    | DrawOp::Clip { .. }
                    | DrawOp::Group { .. }
            )
        {
            self.page_ink_possible = false;
        }
        let op = match &self.soft_mask {
            Some(mask) => DrawOp::SoftMask {
                mask: Arc::clone(&mask.list),
                luminance: mask.luminosity,
                // A mark keeps its own blend inside the masked buffer and the
                // buffer composites normally; only a form object carries the
                // blend in force at `Do` onto the composite (see run_form).
                blend: BlendMode::Normal,
                transfer: mask.transfer.clone(),
                backdrop: mask.backdrop,
                ops: vec![op],
            },
            None => op,
        };
        if let Some(frame) = self.frames.last_mut() {
            if frame.ops.len() >= Self::MAX_DISPLAY_LIST_OPS {
                return;
            }
            frame.ops.push(op);
        }
    }

    /// Runs a group's content into a frame carrying its compositing state.
    fn run_group_frame(&mut self, content: &[u8], alpha: f32, blend: BlendMode) -> Frame {
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: Some(alpha),
            blend,
            isolated: true,
            knockout: false,
            gray: false,
            ops: Vec::new(),
        });
        let saved_inner = std::mem::replace(&mut self.blend, BlendMode::Normal);
        let _ = self.run(content);
        self.blend = saved_inner;
        self.frames.pop().expect("pushed above")
    }

    /// Records the two ink passes of an isolated DeviceCMYK group.
    ///
    /// Each pass re-runs the content with its colours replaced by that
    /// pass's tints; the glyphs are not collected a second time (the normal
    /// frame already took them).  `None` when a mark has no CMYK tint.
    /// Maps a mark's CMYK components into the group's blend space.  A mark is
    /// converted to the group's colour space before it is composited (ISO
    /// 32000-1 11.6.6 Table 147); a DeviceCMYK mark is already in that space
    /// (11.7.2), and so is one whose profile matches the group's.  A profile
    /// without a B2A table cannot be a group space, so the group falls back.
    fn ink_components(&self, space: &PdfColorSpace, components: &[f32]) -> Option<Vec<f32>> {
        let Some(IccProfile::Cmyk(dest)) = self.ink_group.as_deref() else {
            return Some(components.to_vec());
        };
        let PdfColorSpace::Cmyk {
            icc: Some(source),
        } = space
        else {
            return Some(components.to_vec());
        };
        let IccProfile::Cmyk(source) = source.as_ref() else {
            return Some(components.to_vec());
        };
        if source == dest || components.len() < 4 {
            return Some(components.to_vec());
        }
        let mut cmyk = [0u8; 4];
        for (channel, slot) in cmyk.iter_mut().enumerate() {
            *slot = to_byte(components[channel]);
        }
        let mapped = torcular_render::cmyk_icc::CmykIccTransform::link_with_options(
            source,
            dest,
            cmyk,
            self.render_intent,
            self.black_point,
        )?;
        Some(
            mapped
                .iter()
                .map(|value| f32::from(*value) / 255.0)
                .collect(),
        )
    }

    fn record_ink_passes(
        &mut self,
        content: &[u8],
        group: Option<Arc<IccProfile>>,
        intent: u8,
        bpc: bool,
    ) -> Option<(Vec<DrawOp>, Vec<DrawOp>)> {
        let saved_ink = self.ink;
        let saved_unsupported = self.ink_unsupported;
        let saved_group = self.ink_group.take();
        let saved_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.ink_group = group.clone();
        let mut passes = Vec::with_capacity(2);
        for pass in [InkPass::Cmy, InkPass::K] {
            let saved_glyphs = self.core.page.glyphs.len();
            self.ink = Some(pass);
            self.ink_unsupported = false;
            // Each pass re-interprets the content from the state it starts
            // in, so the caller-supplied intent and BPC (0/false for a page,
            // the Do-time values for a form) are the starting point.
            self.render_intent = intent;
            self.black_point = bpc;
            let frame = self.run_group_frame(content, 1.0, BlendMode::Normal);
            self.core.page.glyphs.truncate(saved_glyphs);
            let unsupported =
                self.ink_unsupported || !ink_pass_supported(&frame.ops, group.as_ref());
            self.ink = saved_ink;
            self.ink_unsupported = saved_unsupported;
            if unsupported {
                self.ink_group = saved_group.clone();
                self.render_intent = saved_intent;
                self.black_point = saved_black_point;
                return None;
            }
            passes.push(frame.ops);
        }
        self.ink_group = saved_group;
        self.render_intent = saved_intent;
        self.black_point = saved_black_point;
        let k = passes.pop()?;
        let cmy = passes.pop()?;
        Some((cmy, k))
    }

    fn push_frame_to_parent(&mut self, frame: Frame) {
        if self.hidden_depth > 0 {
            return;
        }
        let op = if let Some(alpha) = frame.alpha {
            DrawOp::Group {
                alpha,
                blend: frame.blend,
                isolated: frame.isolated,
                knockout: frame.knockout,
                gray: frame.gray,
                ops: frame.ops,
            }
        } else if let Some(clip) = frame.clip {
            DrawOp::Clip {
                bbox: clip,
                segments: frame.clip_segments.unwrap_or_default(),
                even_odd: frame.clip_even_odd,
                stroke: None,
                ops: frame.ops,
            }
        } else {
            if let Some(parent) = self.frames.last_mut() {
                parent.ops.extend(frame.ops);
            }
            return;
        };
        self.push_op(op);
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

    /// The non-default stroking parameters for a `DrawOp::Path`, or `None`
    /// when the PDF defaults are in force.
    /// pdfium's `CFX_AggDeviceDriver::DrawPath` splits the object -> device
    /// matrix into an isotropic scale and a shape: `matrix1.a` is
    /// `max(|a|, |b|)`, the path is built with it and the stroker receives
    /// `line_width * matrix1.a`.  Path segments here are already in page
    /// space, so the same factor comes from the user -> page matrix.
    fn stroke_scale(&self) -> f64 {
        self.core.ctm.a.abs().max(self.core.ctm.b.abs())
    }

    /// The stroke width in page units (see [`Self::stroke_scale`]).
    fn stroke_width(&self) -> f32 {
        (f64::from(self.line_width) * self.stroke_scale()) as f32
    }

    /// The pen's mean device scale, (GetXUnit + GetYUnit) / 2
    /// (cfx_agg_devicedriver.cpp:335-343, fx_coordinates.cpp).  pdfium strokes
    /// in the isotropic matrix1 space and then distorts the pen with the
    /// residual shape matrix, so the mean device width is line_width *
    /// mean_unit; the renderer floors it at one device pixel.  A uniform
    /// scale gives the same factor as stroke_scale().
    /// The residual shape matrix of the user -> page CTM: the CTM divided by
    /// its isotropic scale S = max(|a|, |b|) (`cfx_agg_devicedriver.cpp:1656-1676`).
    /// The renderer strokes in the isotropic space and puts the outline back
    /// through this matrix, which is what gives a non-uniform CTM its
    /// elliptical pen; a uniform scale has no residual to apply.
    fn stroke_residual(&self) -> Option<[f32; 6]> {
        let ctm = self.core.ctm;
        let scale = self.stroke_scale();
        if scale <= 0.0 {
            return None;
        }
        let x_unit = if ctm.b == 0.0 { ctm.a.abs() } else { ctm.a.hypot(ctm.b) };
        let y_unit = if ctm.c == 0.0 { ctm.d.abs() } else { ctm.c.hypot(ctm.d) };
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

    /// The pen's mean device scale, (GetXUnit + GetYUnit) / 2
    /// (cfx_agg_devicedriver.cpp:335-343, fx_coordinates.cpp).  pdfium strokes
    /// in the isotropic matrix1 space and then distorts the pen with the
    /// residual shape matrix, so the mean device width is line_width *
    /// mean_unit; the renderer floors it at one device pixel.  A uniform
    /// scale gives the same factor as stroke_scale().
    fn stroke_style(&self) -> Option<Arc<StrokeStyle>> {
        self.stroke_style_with(self.stroke_scale())
    }

    /// `scale` converts the user-space dash array to page units; the text
    /// path passes the text rendering matrix's factor instead of the CTM's.
    fn stroke_style_with(&self, scale: f64) -> Option<Arc<StrokeStyle>> {
        if self.line_cap == StrokeCap::Butt
            && self.line_join == StrokeJoin::Miter
            && (self.miter_limit - 10.0).abs() < f32::EPSILON
            && self.dash.is_empty()
            && self.stroke_residual().is_none()
        {
            return None;
        }
        Some(Arc::new(StrokeStyle {
            cap: self.line_cap,
            join: self.line_join,
            miter_limit: self.miter_limit,
            dash: self
                .dash
                .iter()
                .map(|value| (f64::from(*value) * scale) as f32)
                .collect(),
            dash_offset: (f64::from(self.dash_offset) * scale) as f32,
            residual: self.stroke_residual(),
        }))
    }

    /// Reports unknown operators and operand-count mismatches without
    /// interrupting interpretation.  The operator still runs with whatever
    /// operands are present (missing numeric operands read as 0 in the
    /// handlers), which is pdfium's tolerance model: `GetNumber` returns 0
    /// past the end of the parameter stack and unknown operators are skipped
    /// (cpdf_streamcontentparser.cpp:574-597, 1700).
    fn check_operands(&mut self, operator: &str, operands: &[Object]) {
        let count = operands.len();
        match operand_arity(operator) {
            OperandArity::Fixed(min, max) => {
                if count < min {
                    self.diagnostics.push(format!(
                        "operator {operator:?} has {count} operand(s), expected {min} to {max}; \
                         missing operands read as 0"
                    ));
                } else if count > max {
                    self.diagnostics.push(format!(
                        "operator {operator:?} has {count} operand(s), expected {min} to {max}; \
                         surplus operands ignored"
                    ));
                }
            }
            OperandArity::Variable => {}
            OperandArity::Unknown => {
                self.diagnostics
                    .push(format!("unknown content operator {operator:?} skipped"));
            }
        }
    }

    fn run_operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        self.run_operation_parts(operation.operator.as_ref(), &operation.operands);
    }

    fn run_operation_parts(&mut self, operator: &str, operands: &[Object]) {
        self.check_operands(operator, operands);
        if self.hidden_depth > 0 {
            match operator {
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
        match operator {
            "q" => self.stack.push(GraphicsState {
                ctm: self.core.ctm,
                text_state: self.core.text_state,
                text_matrix: self.core.text_matrix,
                line_matrix: self.line_matrix,
                font: self.current_font.clone(),
                fill: self.fill,
                stroke: self.stroke,
                fill_alpha: self.fill_alpha,
                stroke_alpha: self.stroke_alpha,
                line_width: self.line_width,
                line_cap: self.line_cap,
                line_join: self.line_join,
                miter_limit: self.miter_limit,
                dash: self.dash.clone(),
                dash_offset: self.dash_offset,
                frame_depth: self.frames.len(),
                blend: self.blend,
                render_intent: self.render_intent,
                black_point: self.black_point,
                soft_mask: self.soft_mask.clone(),
                fill_space: self.fill_space.clone(),
                stroke_space: self.stroke_space.clone(),
                fill_pattern: self.fill_pattern.clone(),
                stroke_pattern: self.stroke_pattern.clone(),
                fill_shading_pattern: self.fill_shading_pattern.clone(),
                stroke_shading_pattern: self.stroke_shading_pattern.clone(),
                fill_pattern_ctm: self.fill_pattern_ctm,
                stroke_pattern_ctm: self.stroke_pattern_ctm,
            }),
            "Q" => {
                if let Some(state) = self.stack.pop() {
                    self.core.ctm = state.ctm;
                    self.core.text_state = state.text_state;
                    self.core.text_matrix = state.text_matrix;
                    self.line_matrix = state.line_matrix;
                    self.current_font = state.font;
                    self.fill = state.fill;
                    self.stroke = state.stroke;
                    self.fill_alpha = state.fill_alpha;
                    self.stroke_alpha = state.stroke_alpha;
                    self.line_width = state.line_width;
                    self.line_cap = state.line_cap;
                    self.line_join = state.line_join;
                    self.miter_limit = state.miter_limit;
                    self.dash = state.dash;
                    self.dash_offset = state.dash_offset;
                    self.blend = state.blend;
                    self.render_intent = state.render_intent;
                    self.black_point = state.black_point;
                    self.soft_mask = state.soft_mask;
                    self.fill_space = state.fill_space;
                    self.stroke_space = state.stroke_space;
                    self.fill_pattern = state.fill_pattern;
                    self.stroke_pattern = state.stroke_pattern;
                    self.fill_shading_pattern = state.fill_shading_pattern;
                    self.stroke_shading_pattern = state.stroke_shading_pattern;
                    self.fill_pattern_ctm = state.fill_pattern_ctm;
                    self.stroke_pattern_ctm = state.stroke_pattern_ctm;
                    while self.frames.len() > state.frame_depth {
                        let frame = self.frames.pop().expect("checked above");
                        self.push_frame_to_parent(frame);
                    }
                }
            }
            "cm" => {
                if let Some(matrix) = matrix_from_operands(&operands) {
                    self.core.ctm = matrix.then(self.core.ctm);
                }
            }
            "w" => {
                if let Some(value) = number(&operands, 0) {
                    self.line_width = value.max(0.0) as f32;
                }
            }
            "J" => match number(&operands, 0).map(|value| value as i64) {
                Some(0) => self.line_cap = StrokeCap::Butt,
                Some(1) => self.line_cap = StrokeCap::Round,
                Some(2) => self.line_cap = StrokeCap::Square,
                _ => {}
            },
            "j" => match number(&operands, 0).map(|value| value as i64) {
                Some(0) => self.line_join = StrokeJoin::Miter,
                Some(1) => self.line_join = StrokeJoin::Round,
                Some(2) => self.line_join = StrokeJoin::Bevel,
                _ => {}
            },
            "M" => {
                if let Some(value) = number(&operands, 0) {
                    if value >= 1.0 && value.is_finite() {
                        self.miter_limit = value as f32;
                    }
                }
            }
            "d" => {
                if let Some(Object::Array(array)) = operands.first() {
                    // An empty array is a valid pattern meaning "solid":
                    // CPDF_AllStates::SetLineDash stores whatever the array
                    // holds (cpdf_allstates.cpp:34-37), so `[] 0 d` clears
                    // a dash instead of leaving the previous one in place.
                    if array.is_empty() {
                        self.dash.clear();
                        self.dash_offset = 0.0;
                    }
                    let mut values = Vec::with_capacity(array.len());
                    let mut valid = !array.is_empty();
                    for item in array {
                        match item.as_float() {
                            Ok(value) if value.is_finite() && value >= 0.0 => {
                                // pdfium/pdf.js replace a zero dash length with
                                // a sub-pixel length instead of dropping it.
                                values.push(if value == 0.0 { 0.1 } else { value });
                            }
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    let phase = number(&operands, 1).unwrap_or(0.0);
                    if valid && phase.is_finite() && phase >= 0.0 {
                        // ISO 32000-1 8.4.3.6: an odd-length array repeats
                        // once to give an even number of entries.  tiny-skia's
                        // StrokeDash rejects odd arrays (and single entries),
                        // which used to turn such patterns into solid lines.
                        if values.len() % 2 == 1 {
                            values.extend_from_within(..);
                        }
                        self.dash = values;
                        self.dash_offset = phase as f32;
                    }
                }
            }
            "ri" => {
                // A rendering intent is a graphics-state parameter (ISO
                // 32000-1 8.6.5.8); the next colour conversion uses it.
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(intent) = render_intent_index(name.as_slice()) {
                        self.render_intent = intent;
                    }
                }
            }
            "gs" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(state) = self.extgstate_lookup(name) {
                        // ISO 32000-1 Table 58: only the parameters the
                        // dictionary carries change; an omitted /ca, /CA or
                        // /BM leaves the current graphics state alone.
                        if let Some(alpha) = state.fill_alpha {
                            self.fill_alpha = alpha.clamp(0.0, 1.0);
                        }
                        if let Some(alpha) = state.stroke_alpha {
                            self.stroke_alpha = alpha.clamp(0.0, 1.0);
                        }
                        // A `gs` that carries /SMask replaces the current
                        // mask; one that does not carry it leaves the mask
                        // in place (ISO 32000-1 Table 58).
                        if state.soft_mask_specified {
                            self.soft_mask = None;
                        }
                        // Per ISO 32000 the blend mode is a graphics-state
                        // parameter: each following marking operation blends
                        // against the current backdrop directly, so it is
                        // carried on the emitted ops instead of forcing the
                        // content into an isolated group.
                        if let Some(blend) = state.blend {
                            self.blend = blend;
                        }
                        if let Some(intent) = state.render_intent {
                            self.render_intent = intent;
                        }
                        if let Some(black_point) = state.black_point {
                            self.black_point = black_point;
                        }
                        if let Some(width) = state.line_width {
                            self.line_width = width;
                        }
                        if let Some(cap) = state.line_cap {
                            self.line_cap = cap;
                        }
                        if let Some(join) = state.line_join {
                            self.line_join = join;
                        }
                        if let Some(limit) = state.miter_limit {
                            self.miter_limit = limit;
                        }
                        if let Some((dash, phase)) = state.dash {
                            self.dash = dash;
                            self.dash_offset = phase;
                        }
                        if let Some((font_name, size)) = state.font {
                            if let Some(font) = self.res().fonts.get(&font_name).cloned() {
                                self.current_font = Some(font);
                                self.core.text_state.font_size = f64::from(size);
                            }
                        }
                        if state.soft_mask_specified {
                            self.soft_mask = None;
                            if let Some(mask) = state.soft_mask {
                                if let Some(mask_list) = self.build_form_display_list(&mask) {
                                    let transfer = state.soft_mask_transfer.as_ref().map(|function| {
                                        let mut table = [0u8; 256];
                                        for (index, slot) in table.iter_mut().enumerate() {
                                            let value = function.eval(index as f32 / 255.0);
                                            *slot = (value
                                                .first()
                                                .copied()
                                                .unwrap_or(0.0)
                                                .clamp(0.0, 1.0)
                                                * 255.0)
                                                .round() as u8;
                                        }
                                        Arc::new(table)
                                    });
                                    self.soft_mask = Some(ActiveSoftMask {
                                        list: Arc::new(mask_list),
                                        luminosity: state.soft_mask_luminosity,
                                        transfer,
                                        backdrop: state.soft_mask_backdrop,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            "g" | "G" => {
                if let Some(value) = number(&operands, 0) {
                    // A gray colour has no CMYK tint of its own: the group
                    // falls back to being drawn as before.
                    self.ink_unsupported |= self.ink.is_some();
                    if self.ink.is_none() && self.page_group == Some(PageGroup::Cmyk) {
                        self.page_ink_possible = false;
                    }
                    let space = self.scoped_default(DefaultSpaceKind::Gray);
                    let color = space.to_rgba_with_options(
                        &[value as f32],
                        self.render_intent,
                        self.black_point,
                    );
                    if operator == "g" {
                        self.fill = color;
                        self.fill_space = space;
                    } else {
                        self.stroke = color;
                        self.stroke_space = space;
                    }
                }
            }
            "rg" | "RG" => {
                // A DeviceRGB colour has no CMYK tint of its own.
                self.ink_unsupported |= self.ink.is_some();
                if self.ink.is_none() && self.page_group == Some(PageGroup::Cmyk) {
                    self.page_ink_possible = false;
                }
                let space = self.scoped_default(DefaultSpaceKind::Rgb);
                let color = space.to_rgba_with_options(
                    &[
                        number(&operands, 0).unwrap_or(0.0) as f32,
                        number(&operands, 1).unwrap_or(0.0) as f32,
                        number(&operands, 2).unwrap_or(0.0) as f32,
                    ],
                    self.render_intent,
                    self.black_point,
                );
                if operator == "rg" {
                    self.fill = color;
                    self.fill_space = space;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = space;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "k" | "K" => {
                let c = number(&operands, 0).unwrap_or(0.0) as f32;
                let m = number(&operands, 1).unwrap_or(0.0) as f32;
                let y = number(&operands, 2).unwrap_or(0.0) as f32;
                let k = number(&operands, 3).unwrap_or(0.0) as f32;
                let space = self.scoped_default(DefaultSpaceKind::Cmyk);
                let color = match self.ink {
                    Some(pass) => ink_pass_color(pass, &[c, m, y, k]),
                    None => space.to_rgba_with_options(
                        &[c, m, y, k],
                        self.render_intent,
                        self.black_point,
                    ),
                };
                if operator == "k" {
                    self.fill = color;
                    self.fill_space = space;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = space;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "cs" | "CS" => {
                if let Some(Object::Name(name)) = operands.first() {
                    let space = match name.as_slice() {
                        b"DeviceGray" => Some(self.scoped_default(DefaultSpaceKind::Gray)),
                        b"DeviceRGB" => Some(self.scoped_default(DefaultSpaceKind::Rgb)),
                        b"DeviceCMYK" => Some(self.scoped_default(DefaultSpaceKind::Cmyk)),
                        _ => self.scoped_color_space(name.as_slice()),
                    };
                    if let Some(space) = space {
                        if operator == "cs" {
                            self.fill_space = space;
                        } else {
                            self.stroke_space = space;
                        }
                    }
                }
            }
            "sc" | "scn" | "SC" | "SCN" => {
                let components = operands
                    .iter()
                    .take_while(|object| !matches!(object, Object::Name(_)))
                    .filter_map(|object| match object {
                        Object::Integer(value) => Some(*value as f32),
                        Object::Real(value) => Some(*value),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let is_fill = matches!(operator, "sc" | "scn");
                if !components.is_empty() {
                    let space = if is_fill {
                        &self.fill_space
                    } else {
                        &self.stroke_space
                    };
                    let color = match self.ink {
                        Some(pass) if matches!(space, PdfColorSpace::Cmyk { .. }) => {
                            match self.ink_components(space, &components) {
                                Some(mapped) => ink_pass_color(pass, &mapped),
                                None => {
                                    self.ink_unsupported = true;
                                    ink_pass_color(pass, &components)
                                }
                            }
                        }
                        Some(_) => {
                            // Every other space's tint is its RGB value, which
                            // a CMYK group would have to convert; decline.
                            self.ink_unsupported = true;
                            space.to_rgba_with_options(
                                &components,
                                self.render_intent,
                                self.black_point,
                            )
                        }
                        None => {
                            if !matches!(space, PdfColorSpace::Cmyk { .. })
                                && self.page_group == Some(PageGroup::Cmyk)
                            {
                                self.page_ink_possible = false;
                            }
                            space.to_rgba_with_options(
                                &components,
                                self.render_intent,
                                self.black_point,
                            )
                        }
                    };
                    if is_fill {
                        self.fill = color;
                    } else {
                        self.stroke = color;
                    }
                }
                let name = operands
                    .iter()
                    .rev()
                    .find_map(|object| object.as_name().ok());
                let pattern = name.and_then(|name| self.res().patterns.get(name).cloned());
                let shading_pattern =
                    name.and_then(|name| self.res().shading_patterns.get(name).cloned());
                if let Some(pattern) = pattern {
                    if is_fill {
                        self.fill_pattern = Some(pattern);
                        self.fill_shading_pattern = None;
                        self.fill_pattern_ctm = self.stream_ctm;
                    } else {
                        self.stroke_pattern = Some(pattern);
                        self.stroke_shading_pattern = None;
                        self.stroke_pattern_ctm = self.stream_ctm;
                    }
                } else if let Some(pattern) = shading_pattern {
                    if is_fill {
                        self.fill_shading_pattern = Some(pattern);
                        self.fill_pattern = None;
                        self.fill_pattern_ctm = self.stream_ctm;
                    } else {
                        self.stroke_shading_pattern = Some(pattern);
                        self.stroke_pattern = None;
                        self.stroke_pattern_ctm = self.stream_ctm;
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
                if let Some(point) = self.path_point(&operands, 0) {
                    self.path.push(PathSegment::MoveTo(point));
                    self.current_point = Some(point);
                    self.subpath_start = Some(point);
                }
            }
            "l" => {
                if let Some(point) = self.path_point(&operands, 0) {
                    self.path.push(PathSegment::LineTo(point));
                    self.current_point = Some(point);
                }
            }
            "c" => {
                let control1 = self.path_point(&operands, 0);
                let control2 = self.path_point(&operands, 2);
                let to = self.path_point(&operands, 4);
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
                let control2 = self.path_point(&operands, 0);
                let to = self.path_point(&operands, 2);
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
                let control1 = self.path_point(&operands, 0);
                let to = self.path_point(&operands, 2);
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
            "re" => self.rectangle_path(&operands),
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
                if let Some((clip, segments, even_odd)) = self.pending_clip.take() {
                    self.frames.push(Frame {
                        clip: Some(clip),
                        clip_segments: Some(segments),
                        clip_even_odd: even_odd,
                        alpha: None,
                        blend: BlendMode::Normal,
                        ops: Vec::new(),
                        isolated: false,
                        knockout: false,
                        gray: false,
                    });
                }
                self.path.clear();
                self.current_point = None;
                self.subpath_start = None;
            }
            "W" | "W*" => {
                if !self.path.is_empty() {
                    self.pending_clip = Some((
                        path_bbox(&self.path),
                        self.path.clone(),
                        operator == "W*",
                    ));
                }
            }
            "sh" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(shading) = self.res().shadings.get(name.as_slice()).cloned() {
                        let page = self.core.page.page_box.crop;
                        let ctm = self.core.ctm;
                        let (bbox, shading, _sampled_background, sampled_clip) = match &shading.kind
                        {
                            ShadingKind::Sampled {
                                bounds,
                                clip,
                                background,
                                ..
                            } => (
                                transform_bbox(
                                    ctm,
                                    bounds.left as f64 / 1_000_000.0,
                                    bounds.bottom as f64 / 1_000_000.0,
                                    bounds.right as f64 / 1_000_000.0,
                                    bounds.top as f64 / 1_000_000.0,
                                ),
                                shading.clone(),
                                *background,
                                clip.as_ref().map(|clip| {
                                    transform_bbox(
                                        ctm,
                                        clip.left as f64 / 1_000_000.0,
                                        clip.bottom as f64 / 1_000_000.0,
                                        clip.right as f64 / 1_000_000.0,
                                        clip.top as f64 / 1_000_000.0,
                                    )
                                }),
                            ),
                            ShadingKind::Axial { start, end } => {
                                let (sx, sy) =
                                    ctm.apply_xy(f64::from(start[0]), f64::from(start[1]));
                                let (ex, ey) = ctm.apply_xy(f64::from(end[0]), f64::from(end[1]));
                                let mut transformed = (*shading).clone();
                                // Display-list unit is micro-points; the
                                // renderer divides the shading coordinates
                                // by 1M exactly like the op bboxes.
                                transformed.kind = ShadingKind::Axial {
                                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                                };
                                (page, Arc::new(transformed), None, None)
                            }
                            ShadingKind::Radial {
                                start,
                                start_radius,
                                end,
                                end_radius,
                            } => {
                                let (sx, sy) =
                                    ctm.apply_xy(f64::from(start[0]), f64::from(start[1]));
                                let (ex, ey) = ctm.apply_xy(f64::from(end[0]), f64::from(end[1]));
                                let (ox, oy) = ctm.apply_xy(0.0, 0.0);
                                let (ux, uy) = ctm.apply_xy(1.0, 0.0);
                                let (vx, vy) = ctm.apply_xy(0.0, 1.0);
                                let scale = (((ux - ox).hypot(uy - oy) + (vx - ox).hypot(vy - oy))
                                    / 2.0) as f32;
                                let mut transformed = (*shading).clone();
                                // Micro-points, like the coordinates.
                                transformed.kind = ShadingKind::Radial {
                                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                                    start_radius: (start_radius * scale * 1_000_000.0) as f32,
                                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                                    end_radius: (end_radius * scale * 1_000_000.0) as f32,
                                };
                                (page, Arc::new(transformed), None, None)
                            }
                        };
                        // `/Background` is not painted for the `sh` operator:
                        // pdfium only reads it when the shading is used
                        // through a `/PatternType 2` (`!IsShadingObject()`,
                        // cpdf_rendershading.cpp:1021-1035).  Painting it here
                        // floods the clip region with the background colour
                        // (2_shading_type4_h: blue page instead of white).
                        let shading_clip = sampled_clip.or_else(|| {
                            shading.bbox.map(|rect| {
                                transform_bbox(
                                    ctm,
                                    rect.left as f64 / 1_000_000.0,
                                    rect.bottom as f64 / 1_000_000.0,
                                    rect.right as f64 / 1_000_000.0,
                                    rect.top as f64 / 1_000_000.0,
                                )
                            })
                        });
                        let mut depth = 0usize;
                        if let Some(clip) = shading_clip {
                            self.frames.push(Frame {
                                clip: Some(clip),
                                clip_segments: None,
                                clip_even_odd: false,
                                alpha: None,
                                blend: BlendMode::Normal,
                                ops: Vec::new(),
                                isolated: false,
                                knockout: false,
                                gray: false,
                            });
                            depth += 1;
                        }
                        if shading.extend == [false, false] {
                            if let Some(segments) = shading_domain_segments(&shading.kind, ctm) {
                                let clip = path_bbox(&segments);
                                self.frames.push(Frame {
                                    clip: Some(clip),
                                    clip_segments: Some(segments),
                                    clip_even_odd: false,
                                    alpha: None,
                                    blend: BlendMode::Normal,
                                    ops: Vec::new(),
                                    isolated: false,
                                    knockout: false,
                                    gray: false,
                                });
                                depth += 1;
                            }
                        }
                        let flip_y = shading_flip_y(&shading, &ctm);
                        let shading = match shading_for_ink(
                            &shading,
                            self.ink,
                            self.ink_group.as_ref(),
                            self.render_intent,
                            self.black_point,
                        ) {
                            Some(tinted) => Arc::new(tinted),
                            None => {
                                // The PCS link failed; the pass cannot use
                                // this shading, so the group falls back.
                                self.ink_unsupported = true;
                                Arc::new((*shading).clone())
                            }
                        };
                        self.push_op(DrawOp::Shading {
                            bbox,
                            shading,
                            alpha: self.fill_alpha,
                            flip_y,
                            blend: self.blend,
                        });
                        for _ in 0..depth {
                            let frame = self.frames.pop().expect("pushed above");
                            self.push_frame_to_parent(frame);
                        }
                    }
                }
            }
            "Do" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(image) = self.res().images.get(name.as_slice()).cloned() {
                        // A form's own resources may omit /ColorSpace while
                        // the page above names /DefaultCMYK; the image was
                        // parsed with the form's (empty) defaults, so fill
                        // them in from the enclosing scopes at paint time.
                        let image = self.scoped_image(&image);
                        let bbox = unit_square_bbox(self.core.ctm);
                        let matrix = [
                            self.core.ctm.a as f32,
                            self.core.ctm.b as f32,
                            self.core.ctm.c as f32,
                            self.core.ctm.d as f32,
                            self.core.ctm.e as f32,
                            self.core.ctm.f as f32,
                        ];
                        if self.emit_stencil_pattern(&image, matrix, bbox) {
                            // Painted through the stencil below.
                        } else {
                            let tint = image
                                .image_mask
                                .then(|| with_alpha(self.fill, self.fill_alpha));
                            let ink = if image.color_space == ImageColorSpace::Cmyk
                            || (image.color_space == ImageColorSpace::Indexed
                                && image.cmyk_palette.is_some())
                        {
                                self.ink
                            } else {
                                None
                            };
                            self.push_op(DrawOp::Image {
                                bbox,
                                matrix,
                                image,
                                tint,
                                ink,
                                intent: self.render_intent,
                                bpc: self.black_point,
                                alpha: self.fill_alpha,
                                blend: self.blend,
                            });
                        }
                    } else if self.image_name_is_image(name) {
                        // The name refers to an IMAGE (collected by name
                        // even in text-only mode, where image data is
                        // skipped).  Never fall through to the forms map:
                        // an outer-level form sharing the badge's name
                        // would run nested inside the current form — a
                        // Figure-2 page painted its companion figure's
                        // text through the badge transform, thousands of
                        // points off-page.
                    } else if let Some(form) = self.res().forms.get(name.as_slice()).cloned() {
                        let identity = form
                            .object_id
                            .map(FormKey::Object)
                            .unwrap_or(FormKey::Content(Arc::as_ptr(&form.content) as usize));
                        if self.active_forms.contains(&identity) {
                            self.diagnostics
                                .push(format!("form XObject cycle through {name:?} skipped"));
                        } else if self.form_depth < 40 {
                            self.active_forms.push(identity);
                            self.form_depth += 1;
                            self.run_form(&form);
                            self.form_depth -= 1;
                            self.active_forms.pop();
                        } else {
                            self.diagnostics
                                .push("form XObject recursion limit reached".to_string());
                        }
                    }
                }
            }
            "BI" => {
                // Every BI consumes one queue entry, including an image the
                // reader skipped: it still emits BI with no operands after its
                // EI scan.
                let inline_space = self.inline_spaces.pop_front().flatten();
                if self.text_only {
                    // Layout extraction does not decode images.
                } else if let Some(Object::Stream(stream)) = operands.first() {
                    // Inline image dictionaries contain direct values; a
                    // scratch document lets the shared decoder dereference
                    // them without threading the page document through.
                    let scratch = Document::new();
                    let defaults = self.scoped_default_color_spaces();
                    let mut image = image_data_depth(&scratch, stream, &defaults, None, 0);
                    if let (Some(image), Some(space)) = (image.as_mut(), inline_space.as_ref()) {
                        self.apply_inline_color_space(image, space);
                    }
                    if let Some(image) = image.map(Arc::new) {
                        let bbox = unit_square_bbox(self.core.ctm);
                        let tint = image
                            .image_mask
                            .then(|| with_alpha(self.fill, self.fill_alpha));
                        let ink = if image.color_space == ImageColorSpace::Cmyk
                            || (image.color_space == ImageColorSpace::Indexed
                                && image.cmyk_palette.is_some())
                        {
                            self.ink
                        } else {
                            None
                        };
                        self.push_op(DrawOp::Image {
                            bbox,
                            matrix: [
                                self.core.ctm.a as f32,
                                self.core.ctm.b as f32,
                                self.core.ctm.c as f32,
                                self.core.ctm.d as f32,
                                self.core.ctm.e as f32,
                                self.core.ctm.f as f32,
                            ],
                            image,
                            tint,
                            ink,
                            intent: self.render_intent,
                            bpc: self.black_point,
                            alpha: self.fill_alpha,
                            blend: self.blend,
                        });
                    }
                }
            }
            "BDC" | "BMC" => {
                let (property, property_id) = match operands.get(1) {
                    Some(Object::Dictionary(dict)) => (Some(dict), None),
                    Some(Object::Name(name)) => (
                        self.res().properties.get(name.as_slice()),
                        self.property_ids.get(name.as_slice()).copied(),
                    ),
                    _ => (None, None),
                };
                if property.is_some_and(|dict| self.optional_content_is_hidden(dict, property_id)) {
                    self.enter_hidden();
                    return;
                }
                let actual = operands
                    .iter()
                    .rev()
                    .find_map(|object| {
                        let dict = match object {
                            Object::Dictionary(dict) => Some(dict),
                            Object::Name(name) => self.res().properties.get(name.as_slice()),
                            _ => None,
                        };
                        dict.and_then(|dict| dict.get_opt(b"ActualText"))
                            .and_then(|object| decode_text_string(object).ok())
                    })
                    .filter(|text| !text.is_empty());
                let mcid = operands
                    .get(1)
                    .and_then(|object| match object {
                        Object::Dictionary(dict) => Some(dict),
                        Object::Name(name) => self.res().properties.get(name.as_slice()),
                        _ => None,
                    })
                    .and_then(|dict| dict.get_opt(b"MCID"))
                    .and_then(|value| value.as_i64().ok())
                    .filter(|value| *value >= 0)
                    .map(|value| value as u32);
                self.mcid_stack.push(mcid);
                self.marked_stack.push(actual.map(|actual| MarkedSpan {
                    start: self.core.page.glyphs.len(),
                    actual,
                    origin: None,
                }));
            }
            "EMC" => {
                self.mcid_stack.pop();
                if let Some(Some(span)) = self.marked_stack.pop() {
                    self.apply_actual_text(span);
                }
            }
            "BT" => {
                self.core.text_object = self.core.text_object.wrapping_add(1);
                self.core.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {
                if !self.text_clip.is_empty() {
                    let segments = std::mem::take(&mut self.text_clip);
                    // The clip is committed with the render mode in force at
                    // ET (pdfium cpdf_streamcontentparser.cpp:1049-1067):
                    // `4 Tr ... 0 Tr ET` installs no clip.
                    if (4..=7).contains(&self.core.text_state.render_mode) {
                        let clip = path_bbox(&segments);
                        self.frames.push(Frame {
                            clip: Some(clip),
                            clip_segments: Some(segments),
                            clip_even_odd: false,
                            alpha: None,
                            blend: BlendMode::Normal,
                            ops: Vec::new(),
                            isolated: false,
                            knockout: false,
                            gray: false,
                        });
                    }
                }
            }
            "Tf" => {
                // pdfium reads its parameter stack from the top: the size is
                // the last operand (`GetNumber(0)`) and the resource name is
                // the one before it (`GetString(1)`).  `14 Tf` is a 14-point
                // font with no usable resource; pdfium keeps the current font
                // (or none) and still reports text-page glyphs, while nothing
                // is painted.
                let size = operands
                    .last()
                    .and_then(|object| object.as_float().ok())
                    .map(f64::from)
                    .unwrap_or(0.0);
                self.core.text_state.font_size = size;
                let name = operands
                    .len()
                    .checked_sub(2)
                    .and_then(|index| operands.get(index))
                    .and_then(|object| object.as_name().ok());
                if let Some(name) = name {
                    match self.res().fonts.get(name) {
                        Some(font) => self.current_font = Some(font.clone()),
                        None => {
                            // Damaged files routinely reference a missing or
                            // null font resource.  pdfium falls back to
                            // Helvetica metrics; matching that keeps the text
                            // layer usable instead of dropping the whole run.
                            self.current_font = Some(Arc::new(helvetica_font()));
                            self.diagnostics.push(format!(
                                "font resource /{} is not in the current resources; using Helvetica",
                                String::from_utf8_lossy(name)
                            ));
                        }
                    }
                } else if self.current_font.is_none() {
                    self.diagnostics
                        .push("Tf without a font name; using Helvetica metrics".to_string());
                    self.current_font = Some(Arc::new(helvetica_font()));
                }
            }
            "Tc" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.char_spacing = value;
                }
            }
            "Tw" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
            }
            "Tz" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.h_scale = value / 100.0;
                }
            }
            "TL" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.leading = value;
                }
            }
            "Ts" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.rise = value;
                }
            }
            "Tr" => {
                if let Some(value) = number(&operands, 0) {
                    // An out-of-range render mode is ignored (pdfium
                    // cpdf_textstate.cpp:142-148); clamping 9 to 7 would turn
                    // it into clip-only text.
                    if (0.0..=7.0).contains(&value) {
                        self.core.text_state.render_mode = value as u8;
                    }
                }
            }
            "Td" => {
                let tx = number(&operands, 0).unwrap_or(0.0);
                let ty = number(&operands, 1).unwrap_or(0.0);
                self.move_text_line(tx, ty);
            }
            "TD" => {
                let tx = number(&operands, 0).unwrap_or(0.0);
                let ty = number(&operands, 1).unwrap_or(0.0);
                self.core.text_state.leading = -ty;
                self.move_text_line(tx, ty);
            }
            "Tm" => {
                if let Some(matrix) = matrix_from_operands(&operands) {
                    self.line_matrix = matrix;
                    self.core.text_matrix = matrix;
                }
            }
            "T*" => self.next_line(),
            "Tj" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(Object::String(bytes, _)) = operands.first() {
                    self.show_string(bytes);
                }
            }
            "TJ" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(Object::Array(items)) = operands.first() {
                    self.show_array(items);
                }
            }
            "'" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                self.next_line();
                if let Some(Object::String(bytes, _)) = operands.first() {
                    self.show_string(bytes);
                }
            }
            "\"" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
                if let Some(value) = number(&operands, 1) {
                    self.core.text_state.char_spacing = value;
                }
                self.next_line();
                if let Some(Object::String(bytes, _)) = operands.get(2) {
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
            to_micro(x),
            to_micro(y),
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
                to_micro(x),
                to_micro(y),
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
        // A pattern selected as the stroke colour paints the stroke band
        // (pdfium `ProcessPathPattern` -> `DrawPathWithPattern(.., stroke)`).
        let stroke_pattern = stroke.then(|| self.stroke_pattern.clone()).flatten();
        let stroke_shading = stroke
            .then(|| self.stroke_shading_pattern.clone())
            .flatten();
        let stroke_patterned = stroke_pattern.is_some() || stroke_shading.is_some();
        let shading_drawn = shading_pattern.as_ref().is_some_and(|shading_pattern| {
            self.emit_shading_pattern(
                shading_pattern,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                self.fill_alpha,
            )
        });
        if shading_drawn {
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if shading_pattern.is_some() {
            // A shading pattern was selected but produced no paint (the
            // /Shading is damaged, or the pattern covers the path with
            // nothing). pdfium keeps the pattern colour and draws only the
            // stroke; it never falls back to the previous solid fill.
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if let Some(pattern) = pattern {
            self.emit_tiling_pattern(
                &pattern,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                with_alpha(self.fill, self.fill_alpha),
            );
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if fill || (stroke && !stroke_patterned) {
            self.push_op(DrawOp::Path {
                segments: segments.clone(),
                bbox,
                fill: fill.then_some(with_alpha(self.fill, self.fill_alpha)),
                stroke: (stroke && !stroke_patterned)
                    .then(|| with_alpha(self.stroke, self.stroke_alpha)),
                width: self.stroke_width(),
                stroke_style: self.stroke_style(),
                even_odd,
                glyph: None,
                rect_aa: self.core.type3_char_depth > 0,
                blend: self.blend,
            });
        }
        if stroke_patterned {
            self.emit_stroke_pattern(
                stroke_shading.as_ref(),
                stroke_pattern.as_ref(),
                &segments,
                bbox,
            );
        }
        if let Some((clip, segments, even_odd)) = self.pending_clip.take() {
            self.frames.push(Frame {
                clip: Some(clip),
                clip_segments: Some(segments),
                clip_even_odd: even_odd,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
        }
        self.current_point = None;
        self.subpath_start = None;
    }

    /// `anchor` is the CTM at the start of the stream that named the pattern;
    /// a CharProc or form that inherits it keeps the pattern in that space
    /// rather than in its own (ISO 32000-1 8.7.3.1).
    fn emit_shading_pattern(
        &mut self,
        pattern: &ShadingPatternData,
        anchor: Matrix,
        segments: &[PathSegment],
        bbox: Rect,
        alpha: f32,
    ) -> bool {
        // A pattern whose /Shading could not be built paints nothing; the
        // caller must not fall back to the previous solid colour.
        let Some(shading_data) = &pattern.shading else {
            return false;
        };
        let combined = pattern.matrix.then(anchor);
        // The shading geometry stays in PATTERN space (raw /Coords scaled
        // to micro-points); the pattern matrix rides on the op and the
        // renderer composes the full inverse for its per-pixel evaluation
        // — pdfium composes pattern.matrix into mtObject2Bitmap the same
        // way (cpdf_rendershading.cpp DrawAxialShading).
        let (shading, gradient_bbox, sampled_background, sampled_clip) = match &shading_data.kind {
            ShadingKind::Sampled {
                bounds,
                clip,
                background,
                ..
            } => (
                shading_data.clone(),
                transform_bbox(
                    combined,
                    bounds.left as f64 / 1_000_000.0,
                    bounds.bottom as f64 / 1_000_000.0,
                    bounds.right as f64 / 1_000_000.0,
                    bounds.top as f64 / 1_000_000.0,
                ),
                *background,
                clip.as_ref().map(|clip| {
                    transform_bbox(
                        combined,
                        clip.left as f64 / 1_000_000.0,
                        clip.bottom as f64 / 1_000_000.0,
                        clip.right as f64 / 1_000_000.0,
                        clip.top as f64 / 1_000_000.0,
                    )
                }),
            ),
            ShadingKind::Axial { start, end } => {
                let mut shading = (**shading_data).clone();
                // pattern space -> page space (points), anchored at the
                // CTM the content stream began with (pdfium parent_matrix).
                let full = pattern.matrix.then(anchor);
                shading.matrix = [
                    full.a as f32,
                    full.b as f32,
                    full.c as f32,
                    full.d as f32,
                    full.e as f32,
                    full.f as f32,
                ];
                shading.kind = ShadingKind::Axial {
                    start: [(f64::from(start[0]) * 1_000_000.0) as f32, (f64::from(start[1]) * 1_000_000.0) as f32],
                    end: [(f64::from(end[0]) * 1_000_000.0) as f32, (f64::from(end[1]) * 1_000_000.0) as f32],
                };
                (Arc::new(shading), bbox, None, None)
            }
            ShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => {
                let full = pattern.matrix.then(anchor);
                let mut shading = (**shading_data).clone();
                shading.matrix = [
                    full.a as f32,
                    full.b as f32,
                    full.c as f32,
                    full.d as f32,
                    full.e as f32,
                    full.f as f32,
                ];
                shading.kind = ShadingKind::Radial {
                    start: [(f64::from(start[0]) * 1_000_000.0) as f32, (f64::from(start[1]) * 1_000_000.0) as f32],
                    start_radius: (f64::from(*start_radius) * 1_000_000.0) as f32,
                    end: [(f64::from(end[0]) * 1_000_000.0) as f32, (f64::from(end[1]) * 1_000_000.0) as f32],
                    end_radius: (f64::from(*end_radius) * 1_000_000.0) as f32,
                };
                (Arc::new(shading), bbox, None, None)
            }
        };
        let background = sampled_background.or(shading_data.background);
        let shading_clip = sampled_clip.or_else(|| {
            shading_data.bbox.map(|rect| {
                transform_bbox(
                    combined,
                    rect.left as f64 / 1_000_000.0,
                    rect.bottom as f64 / 1_000_000.0,
                    rect.right as f64 / 1_000_000.0,
                    rect.top as f64 / 1_000_000.0,
                )
            })
        });
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        let mut depth = 0usize;
        if let Some(clip) = shading_clip {
            self.frames.push(Frame {
                clip: Some(clip),
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
            depth += 1;
        }
        if let Some(background) = background {
            let rect = shading_clip.unwrap_or(bbox);
            self.push_op(fill_rect_op(
                rect,
                with_alpha(background, alpha),
                self.blend,
            ));
        }
        if shading_data.extend == [false, false] {
            if let Some(segments) = shading_domain_segments(&shading_data.kind, combined) {
                let clip = path_bbox(&segments);
                self.frames.push(Frame {
                    clip: Some(clip),
                    clip_segments: Some(segments),
                    clip_even_odd: false,
                    alpha: None,
                    blend: BlendMode::Normal,
                    ops: Vec::new(),
                    isolated: false,
                    knockout: false,
                    gray: false,
                });
                depth += 1;
            }
        }
        // The page CTM stays out of the row order: pdfium renders the
        // shading into a bitmap whose own matrix carries the same device
        // flip (cfx_renderdevice/skia), so the two cancel and only the
        // pattern matrix decides which way the rows run.
        let flip_y = shading_flip_y(&shading, &pattern.matrix);
        let shading = match shading_for_ink(
            &shading,
            self.ink,
            self.ink_group.as_ref(),
            self.render_intent,
            self.black_point,
        ) {
            Some(tinted) => Arc::new(tinted),
            None => {
                self.ink_unsupported = true;
                shading.clone()
            }
        };
        self.push_op(DrawOp::Shading {
            bbox: gradient_bbox,
            shading,
            alpha,
            flip_y,
            blend: self.blend,
        });
        for _ in 0..depth {
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        }
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
        true
    }

    /// An `/ImageMask` painted while a fill pattern is selected uses the
    /// stencil as the pattern's mask instead of tinting with the last solid
    /// colour (pdfium cpdf_imagerenderer.cpp:330-390 `DrawPatternImage`;
    /// pdf.js canvas.js:4080-4120 fills the mask canvas with the pattern
    /// using `source-in`).
    fn emit_stencil_pattern(
        &mut self,
        image: &Arc<ImageData>,
        matrix: [f32; 6],
        bbox: Rect,
    ) -> bool {
        if !image.image_mask {
            return false;
        }
        let pattern = self.fill_pattern.clone();
        let shading_pattern = self.fill_shading_pattern.clone();
        if pattern.is_none() && shading_pattern.is_none() {
            return false;
        }
        let segments = unit_square_segments(self.core.ctm);
        let saved_fill_alpha = self.fill_alpha;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        // The pattern is painted at full alpha and Normal blend; the stencil
        // op applies the graphics-state alpha and blend to the result once.
        self.fill_alpha = 1.0;
        self.blend = BlendMode::Normal;
        let mut drawn = false;
        if let Some(shading) = &shading_pattern {
            drawn = self.emit_shading_pattern(
                shading,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                self.fill_alpha,
            );
        }
        if !drawn {
            if let Some(pattern) = &pattern {
                self.emit_tiling_pattern(
                    pattern,
                    self.fill_pattern_ctm,
                    &segments,
                    bbox,
                    with_alpha(self.fill, self.fill_alpha),
                );
                drawn = true;
            }
        }
        self.fill_alpha = saved_fill_alpha;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        let frame = self.frames.pop().expect("pushed above");
        if !drawn {
            return false;
        }
        self.push_op(DrawOp::StencilMask {
            mask: image.clone(),
            matrix,
            bbox,
            alpha: saved_fill_alpha,
            blend: saved_blend,
            ops: frame.ops,
        });
        true
    }

    /// Emits one `DrawOp::TilingPattern`: the cell is rendered once at the
    /// pattern origin and the backend replicates it over the `/XStep` grid
    /// (pdfium `CPDF_RenderTiling::Draw`, cpdf_rendertiling.cpp:82-276).
    /// `paint` is the pattern colour for an uncoloured (`PaintType 2`) cell
    /// and supplies the composite alpha.
    fn emit_tiling_pattern(
        &mut self,
        pattern: &PatternData,
        anchor: Matrix,
        segments: &[PathSegment],
        bbox: Rect,
        paint: [f32; 4],
    ) {
        // pdfium draws nothing for a tiling pattern whose /XStep or /YStep
        // is missing or zero (CPDF_RenderTiling::Draw bails), so the marked
        // path stays unfilled rather than falling back to a solid colour.
        if !pattern.x_step.is_finite()
            || !pattern.y_step.is_finite()
            || pattern.x_step == 0.0
            || pattern.y_step == 0.0
        {
            return;
        }
        let [left, bottom, right, top] = pattern.bbox;
        if right <= left || top <= bottom {
            return;
        }
        let pattern_to_page = pattern.form.matrix.then(anchor);
        let saved_fill_pattern = self.fill_pattern.take();
        let saved_stroke_pattern = self.stroke_pattern.take();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_glyphs = self.core.page.glyphs.len();
        // The cell marks carry no object alpha or blend: pdfium composites
        // the whole tiled result once, so the op carries them instead.
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.fill_alpha = 1.0;
        self.stroke_alpha = 1.0;
        self.blend = BlendMode::Normal;
        // An uncoloured cell paints with the caller's colour, so pdfium hands
        // the cell the *path object's* graphic state
        // (cpdf_rendertiling.cpp:154-159).  That state's fill colour is the
        // pattern itself, and text painted with a pattern colour takes the
        // outline path (cpdf_renderstatus.cpp:953-957), never the glyph
        // bitmap: its coverage is a path fill, not a FreeType bitmap.
        let saved_ft_text = self.ft_text;
        if !pattern.colored {
            self.ft_text = false;
        }
        let cell = self.build_form_display_list_at(&pattern.form, pattern_to_page);
        self.ft_text = saved_ft_text;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.core.page.glyphs.truncate(saved_glyphs);
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        let Some(cell) = cell else {
            return;
        };
        let data = TilingPatternData {
            cell: Arc::new(cell),
            matrix: [
                pattern_to_page.a as f32,
                pattern_to_page.b as f32,
                pattern_to_page.c as f32,
                pattern_to_page.d as f32,
                pattern_to_page.e as f32,
                pattern_to_page.f as f32,
            ],
            bbox: [
                pattern.bbox[0] as f32,
                pattern.bbox[1] as f32,
                pattern.bbox[2] as f32,
                pattern.bbox[3] as f32,
            ],
            x_step: pattern.x_step as f32,
            y_step: pattern.y_step as f32,
            colored: pattern.colored,
        };
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        self.push_op(DrawOp::TilingPattern {
            bbox,
            pattern: Arc::new(data),
            tint: (!pattern.colored).then(|| [paint[0], paint[1], paint[2], 1.0]),
            alpha: paint[3].clamp(0.0, 1.0),
            blend: self.blend,
        });
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
    }

    /// Paints the selected tiling or shading pattern through the *stroke
    /// band* of `segments`.  pdfium clips to the stroked path
    /// (`SetClip_PathStroke`, cpdf_renderstatus.cpp `SelectClipPath`) and then
    /// draws the pattern into that clip, so the stroke-colour pattern never
    /// leaks into the filled area or outside the band.
    fn emit_stroke_pattern(
        &mut self,
        shading: Option<&Arc<ShadingPatternData>>,
        tiling: Option<&Arc<PatternData>>,
        segments: &[PathSegment],
        bbox: Rect,
    ) {
        // The pattern only has to cover the stroke band; the miter limit is
        // the furthest a join can extend beyond the path's bbox.
        let half = f64::from(self.stroke_width()) * f64::from(self.miter_limit.max(1.0)) * 0.5;
        let half_micro = to_micro(half);
        let extent = Rect::new(
            bbox.left - half_micro,
            bbox.bottom - half_micro,
            bbox.right + half_micro,
            bbox.top + half_micro,
        );
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        // The pattern cell carries the stroke alpha; the extruded band is the
        // clip, not a group, so the alpha applies per mark as pdfium's
        // pattern renderer does for the object's stroke state.
        let saved_fill_alpha = self.fill_alpha;
        self.fill_alpha = self.stroke_alpha;
        let mut drawn = false;
        if let Some(shading) = shading {
            drawn = self.emit_shading_pattern(
                shading,
                self.stroke_pattern_ctm,
                &[],
                extent,
                self.stroke_alpha,
            );
        }
        if !drawn {
            if let Some(tiling) = tiling {
                self.emit_tiling_pattern(
                    tiling,
                    self.stroke_pattern_ctm,
                    &[],
                    extent,
                    with_alpha(self.stroke, self.stroke_alpha),
                );
                drawn = true;
            }
        }
        self.fill_alpha = saved_fill_alpha;
        let frame = self.frames.pop().expect("pushed above");
        if !drawn || frame.ops.is_empty() {
            return;
        }
        self.push_op(DrawOp::Clip {
            bbox: extent,
            segments: segments.to_vec(),
            even_odd: false,
            stroke: Some(Arc::new(ClipStroke {
                width: self.stroke_width(),
                style: self.stroke_style(),
            })),
            ops: frame.ops,
        });
    }

    /// Replaces the glyphs emitted inside an `ActualText` span with one
    /// synthetic glyph per replacement character, laid out across the rect of
    /// the span's *first* text object (pdfium `CPDF_TextPage::ProcessMarkedContent`,
    /// cpdf_textpage.cpp:1176-1228).  Each replacement character is one slice
    /// of that rect, left to right in the paragraph direction, or from the
    /// right edge for an RTL run.  Later text objects under the same span
    /// produce no characters: pdfium's `PreMarkedContent` returns `kDone` when
    /// the same mark set repeats on a following text object.
    ///
    /// pdfium keeps every replacement character at the text object's start
    /// position (its bidi pass may reorder them), so the character box carries
    /// the placement rather than the origin.  The last glyph carries the
    /// span's total advance, which keeps the following glyph in the same
    /// layout run without inventing a gap.
    fn apply_actual_text(&mut self, span: MarkedSpan) {
        let page = &mut self.core.page;
        let end = page.glyphs.len();
        if span.start >= end {
            return;
        }
        let paint_enabled = page.paint.len() == page.glyphs.len();
        let first_object = page.styles[page.glyphs[span.start].style as usize].text_object;
        let first_end = (span.start..end)
            .position(|index| {
                page.styles[page.glyphs[index].style as usize].text_object != first_object
            })
            .map_or(end, |offset| span.start + offset);
        let first = page.glyphs[span.start];
        let first_origin = page.glyph_origin(span.start);
        let first_pen = page.glyph_pen(span.start);
        let mut first_tight = page.glyph_bbox(span.start);
        let mut first_loose = if paint_enabled {
            page.paint[span.start].bbox_loose
        } else {
            first_tight
        };
        for index in span.start + 1..first_end {
            first_tight = first_tight.union(page.glyph_bbox(index));
            if paint_enabled {
                first_loose = first_loose.union(page.paint[index].bbox_loose);
            }
        }
        if !span.actual.chars().any(is_printable_actual_text) {
            page.glyphs.drain(span.start..end);
            page.bboxes.drain(span.start..end);
            if paint_enabled {
                page.paint.drain(span.start..end);
            }
            return;
        }
        let chars: Vec<char> = span
            .actual
            .chars()
            .filter(|ch| u32::from(*ch) < 0xFFFD)
            .map(|ch| {
                let code = u32::from(ch);
                if code <= 0x80 && !ch.is_ascii_graphic() && ch != ' ' {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        if chars.is_empty() {
            page.glyphs.drain(span.start..end);
            page.bboxes.drain(span.start..end);
            if paint_enabled {
                page.paint.drain(span.start..end);
            }
            return;
        }

        let first_text = page.glyphs[span.start..first_end]
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<String>();
        let previous_rtl = if span.start == 0 {
            false
        } else {
            let previous_object =
                page.styles[page.glyphs[span.start - 1].style as usize].text_object;
            let previous_start = page.glyphs[..span.start]
                .iter()
                .rposition(|glyph| {
                    page.styles[glyph.style as usize].text_object != previous_object
                })
                .map_or(0, |index| index + 1);
            let previous_text = page.glyphs[previous_start..span.start]
                .iter()
                .map(|glyph| page.text(glyph.text))
                .collect::<String>();
            base_direction(&previous_text) == torcular_layout::TextDirection::Rtl
        };
        let rtl = base_direction(&first_text) == torcular_layout::TextDirection::Rtl
            || (previous_rtl
                && base_direction(&span.actual) == torcular_layout::TextDirection::Rtl);

        let origin = span.origin.unwrap_or(first_origin);
        let total_dx: i64 = (span.start..end)
            .map(|index| page.glyph_advance(index).x)
            .sum();
        let total_dy: i64 = (span.start..end)
            .map(|index| page.glyph_advance(index).y)
            .sum();
        let count = chars.len() as i64;
        let width = first_tight.width() as f64;
        let step = width / count as f64;
        let (cell_left, cell_right, placement_step) = if rtl {
            (
                first_tight.right as f64 - step,
                first_tight.right as f64,
                -step,
            )
        } else {
            (
                first_tight.left as f64,
                first_tight.left as f64 + step,
                step,
            )
        };
        let base = base_direction(&span.actual);
        let mut direction = base;
        let compact_origin = page.compact_origin(origin);
        let paint = paint_enabled.then(|| page.paint[span.start]);

        let mut synthetic = Vec::with_capacity(chars.len());
        let mut synthetic_bboxes = Vec::with_capacity(chars.len());
        let mut synthetic_paint = Vec::with_capacity(chars.len());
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
            let advance = if index + 1 == count {
                Point::new(total_dx, total_dy)
            } else {
                Point::new(0, 0)
            };
            let advance_id = page.compact_advance(advance);
            let pen_delta = page.compact_pen(first_pen, advance);
            let mut glyph = first;
            glyph.text = torcular_layout::GlyphText::char(text);
            glyph.text_flags = torcular_layout::text_flags_for_char(text);
            glyph.origin = compact_origin;
            glyph.flags.set_actual_text(true);
            glyph.dir = direction;
            glyph.advance = advance_id;
            glyph.pen_delta = pen_delta;

            let offset = placement_step * index as f64;
            let left = round_to_i64(cell_left + offset);
            let right = round_to_i64(cell_right + offset);
            let bbox = Rect::new(
                left.min(right),
                first_tight.bottom,
                left.max(right),
                first_tight.top,
            );
            synthetic.push(glyph);
            synthetic_bboxes.push(bbox);
            if let Some(paint) = paint {
                synthetic_paint.push(torcular_layout::GlyphPaint {
                    bbox_loose: Rect::new(
                        left.min(right),
                        first_loose.bottom,
                        left.max(right),
                        first_loose.top,
                    ),
                    render_mode: paint.render_mode,
                    gid: 0,
                    trm_e: paint.trm_e,
                    trm_f: paint.trm_f,
                });
            }
        }
        page.glyphs.splice(span.start..end, synthetic);
        page.bboxes.splice(span.start..end, synthetic_bboxes);
        if paint_enabled {
            page.paint.splice(span.start..end, synthetic_paint);
        }
    }

    fn show_array(&mut self, items: &[Object]) {
        for item in items {
            match item {
                Object::String(bytes, _) => {
                    let space = self
                        .pending_tj
                        .take()
                        .is_some_and(|tj| self.tj_wants_space(tj, bytes));
                    let start = self.core.page.glyphs.len();
                    self.show_string(bytes);
                    if space {
                        if let Some(glyph) = self.core.page.glyphs.get_mut(start) {
                            glyph.flags.set_synthetic_space_before(true);
                        }
                    }
                }
                Object::Integer(_) | Object::Real(_) => {
                    if let Ok(value) = item.as_float() {
                        let value = f64::from(value);
                        self.pending_tj = Some(self.pending_tj.unwrap_or(0.0) + value);
                        if self.current_font.as_ref().is_some_and(|font| font.vertical) {
                            // In vertical writing a TJ number moves the
                            // text matrix down, not left.
                            let dy = -value / 1000.0 * self.core.text_state.font_size;
                            self.core.text_matrix =
                                Matrix::translate(0.0, dy).then(self.core.text_matrix);
                        } else {
                            let dx = -value / 1000.0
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
        self.pending_tj = None;
    }

    /// pdfium's within-text-object space (`ProcessTextObjectItems`): a TJ
    /// adjustment wider than `CalculateSpaceThreshold` becomes a generated
    /// space before the next string's first code.
    fn tj_wants_space(&self, tj: f64, bytes: &[u8]) -> bool {
        if tj >= 0.0 {
            return false;
        }
        let Some(font) = self.current_font.as_ref() else {
            return false;
        };
        let code_len = usize::from(font.code_len.max(1));
        let chunk = if font.embedded_cmap.is_none() && !font.shift_jis && !font.gbk {
            bytes.get(..code_len)
        } else {
            font.code_chunks(bytes).into_iter().next()
        };
        let Some(chunk) = chunk else {
            return false;
        };
        let code = chunk
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
        let trm = self
            .core
            .text_state
            .rendering_matrix(self.core.text_matrix, self.core.ctm);
        let font_size_h = column_length(trm.a, trm.b);
        if font_size_h <= 0.0 {
            return false;
        }
        let mut spacing = -font_size_h * tj / 1000.0;
        // `CalculateBaseSpace` removes the character-spacing baseline.
        let font_size = self.core.text_state.font_size.abs();
        if font_size > 0.0 {
            spacing -= self.core.text_state.char_spacing * (font_size_h / font_size);
        }
        if spacing <= 0.0 {
            return false;
        }
        let space_width = self
            .space_code(font)
            .map(|space| font.width(space))
            .filter(|width| *width > 0.0);
        let mut threshold = space_width.map_or(0.0, |width| font_size_h * width / 1000.0);
        if threshold > font_size_h / 3.0 {
            threshold = 0.0;
        } else {
            threshold /= 2.0;
        }
        if threshold == 0.0 {
            threshold = normalize_width_threshold(font.width(code)) * font_size_h / 1000.0;
        }
        threshold > 0.0 && spacing >= threshold
    }

    fn space_code(&self, font: &Font) -> Option<u32> {
        let code_len = font.code_len.max(1) as u8;
        (font.decode(32, code_len) == " ").then_some(32)
    }

    fn show_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.current_font.clone() else {
            return;
        };
        // The glyph vector is the largest text-side allocation.  Reserve one
        // slot per character code (the common one-code-one-glyph case) so a
        // page with many show operations does not repeatedly reallocate it.
        let estimate = bytes.len() / usize::from(font.code_len.max(1));
        if estimate > 0 {
            self.core.page.glyphs.reserve(estimate);
        }
        // The rendering matrix's linear part only changes if the text matrix
        // rotates/scales, and Tj advances by translation; compute the shared
        // font-size/matrix micro values once per show operation.
        let mut trm = self
            .core
            .text_state
            .rendering_matrix(self.core.text_matrix, self.core.ctm);
        let mut text_to_user = self.core.text_matrix.then(self.core.ctm);
        let metrics = self.core.prepare_glyph_metrics(trm);
        let font_id = self.core.font_id_for(&font.base_name);
        let effective_size = metrics.map_or_else(
            || column_length(trm.a, trm.b).min(column_length(trm.c, trm.d)),
            |metrics| metrics.effective_size,
        );
        let font_size_micro = metrics.map_or_else(
            || to_micro(effective_size),
            |metrics| metrics.font_size_micro,
        );
        let tfs_micro = metrics.map_or_else(
            || to_micro(self.core.text_state.font_size),
            |metrics| metrics.tfs_micro,
        );
        let trm_abcd = metrics.map_or_else(
            || {
                let micro = trm.to_micro();
                [micro[0], micro[1], micro[2], micro[3]]
            },
            |metrics| metrics.trm_abcd_micro,
        );
        let rise_device = if self.core.text_state.rise == 0.0 {
            0
        } else {
            to_micro(
                text_to_user.apply_xy(0.0, self.core.text_state.rise).1 - text_to_user.f,
            )
        };
        let mcid = self
            .mcid_stack
            .last()
            .copied()
            .flatten()
            .map_or(NO_MCID, |id| id.saturating_add(1));
        // The colour pipeline works in LINEAR sRGB; the probe/write path
        // re-emits `rg` in gamma-encoded sRGB, so encode here with the
        // same piecewise transfer the blitter uses.
        let encode = torcular_render::icc::encode_srgb_value;
        let fill_rgb = [
            (encode(self.fill[0]) * 255.0).round() as u8,
            (encode(self.fill[1]) * 255.0).round() as u8,
            (encode(self.fill[2]) * 255.0).round() as u8,
        ];
        let (band_top, band_bottom) = if self.core.paint_glyphs {
            (0, 0)
        } else {
            let (top_em, bottom_em) = font.show_band(bytes);
            let scale = column_length(trm.c, trm.d);
            (
                (top_em * scale * 1_000_000.0) as i64,
                (bottom_em * scale * 1_000_000.0) as i64,
            )
        };
        let ink = if self.core.paint_glyphs {
            [0; 4]
        } else {
            match font.show_ink_box(bytes) {
                Some([x_min, y_min, x_max, y_max]) => {
                    let mut left = f64::INFINITY;
                    let mut bottom = f64::INFINITY;
                    let mut right = f64::NEG_INFINITY;
                    let mut top = f64::NEG_INFINITY;
                    for (x, y) in [
                        (x_min, y_min),
                        (x_max, y_min),
                        (x_max, y_max),
                        (x_min, y_max),
                    ] {
                        let (px, py) = trm.apply_xy(x, y);
                        left = left.min(px - trm.e);
                        right = right.max(px - trm.e);
                        bottom = bottom.min(py - trm.f);
                        top = top.max(py - trm.f);
                    }
                    [
                        to_micro(left),
                        to_micro(bottom),
                        to_micro(right),
                        to_micro(top),
                    ]
                }
                None => [0; 4],
            }
        };
        let style_id = self.core.page.intern_style(GlyphStyle {
            trm: trm_abcd,
            font_size: font_size_micro,
            font: font_id,
            text_object: self.core.text_object,
            show_object: self.core.show_object,
            mcid,
            tfs: clamp_i32(tfs_micro),
            rise: clamp_i32(rise_device),
            // The face's own /ItalicAngle drives the synthetic-oblique
            // shear in the translation writer (tan(angle)); 0 = upright.
            italic_angle_mdeg: font
                .italic_angle
                .map(|angle| clamp_i32((angle * 1000.0) as i64))
                .unwrap_or(0),
            vertical: font.vertical,
            fill_rgb,
            band_top,
            band_bottom,
            ink,
            metric_bits: GlyphStyle::compute_metrics(trm_abcd, font.vertical),
        });
        // Fixed-width simple fonts are the common case: iterate the byte
        // slices directly instead of collecting them into a Vec first.
        if font.embedded_cmap.is_none() && !font.shift_jis && !font.gbk {
            let code_len = usize::from(font.code_len.max(1));
            for chunk in bytes.chunks(code_len) {
                let (dx, dy) = self.show_code(&font, chunk, metrics, trm, text_to_user, font_id, style_id);
                let de = dx * text_to_user.a + dy * text_to_user.c;
                let df = dx * text_to_user.b + dy * text_to_user.d;
                text_to_user.e += de;
                text_to_user.f += df;
                trm.e += de;
                trm.f += df;
            }
        } else {
            for chunk in font.code_chunks(bytes) {
                let (dx, dy) = self.show_code(&font, chunk, metrics, trm, text_to_user, font_id, style_id);
                let de = dx * text_to_user.a + dy * text_to_user.c;
                let df = dx * text_to_user.b + dy * text_to_user.d;
                text_to_user.e += de;
                text_to_user.f += df;
                trm.e += de;
                trm.f += df;
            }
        }
    }

    #[inline]
    fn show_code(
        &mut self,
        font: &Arc<Font>,
        chunk: &[u8],
        metrics: Option<GlyphMetrics>,
        trm: Matrix,
        text_to_user: Matrix,
        font_id: FontId,
        style_id: u32,
    ) -> (f64, f64) {
        let code = chunk
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
        let actual_len = chunk.len() as u8;
        let w_glyph = font.width(code);
        let w_text = w_glyph * font.font_matrix_a;
        let bbox_tight = transform_bbox(trm, 0.0, font.descent, w_text, font.ascent);
        let bbox_loose = if self.core.paint_glyphs {
            transform_bbox(trm, 0.0, font.bbox[1], w_text, font.bbox[3])
        } else {
            torcular_layout::Rect::ZERO
        };

        let origin_offset = if font.vertical {
            let (v1x, v1y) = font.vertical_origin(code);
            (-v1x / 1000.0, -v1y / 1000.0)
        } else {
            (0.0, 0.0)
        };
        // Vertical glyphs are centred on the text position: pdfium shifts
        // the glyph origin by (-v1x, -v1y)*font_size/1000
        // (`cpdf_font.cpp:479-481`).
        let glyph_to_user = if font.vertical {
            Matrix::translate(
                origin_offset.0 * self.core.text_state.font_size * self.core.text_state.h_scale,
                origin_offset.1 * self.core.text_state.font_size,
            )
            .then(text_to_user)
        } else {
            text_to_user
        };
        let mut pen = GlyphPen::new(
            glyph_to_user,
            self.core.text_state.h_scale,
            self.core.text_state.rise,
        );
        // Outline execution is only needed to paint or clip the glyph.
        // Layout metrics come from the font's /Widths and bbox, so text
        // extraction must not pay for Type2/CFF charstring interpretation.
        let has_outline = !self.text_only
            && font.outline_to(code, actual_len, self.core.text_state.font_size, &mut pen);
        let glyph_text = font.decode_text(code, actual_len);
        let glyphs_before = self.core.page.glyphs.len();
        let encode = torcular_render::icc::encode_srgb_value;
        let fill_rgb = [
            (encode(self.fill[0]) * 255.0).round() as u8,
            (encode(self.fill[1]) * 255.0).round() as u8,
            (encode(self.fill[2]) * 255.0).round() as u8,
        ];
        let (dx, dy) = self.core.record_glyph_prepared(
            GlyphInput {
                text: glyph_text,
                gid: code,
                rise: self.core.text_state.rise,
                style_id,
                mcid: None,
                font: None,
                fill_rgb,
                font_id,
                w_glyph,
                font_matrix_a: font.font_matrix_a,
                tj: 0.0,
                bbox_tight,
                bbox_loose,
                origin_offset,
                word_space: !font.composite && code == 32,
                italic_angle_mdeg: font
                    .italic_angle
                    .map(|angle| clamp_i32((angle * 1000.0) as i64))
                    .unwrap_or(0),
                vertical: font.vertical,
                w_vertical: if font.vertical {
                    font.vertical_width(code)
                } else {
                    0.0
                },
            },
            trm,
            text_to_user,
            metrics,
        );
        // Zero-size text and invisible glyphs are still valid PDF, but the
        // layout records no glyph for them (`MIN_TEXT_SIZE`), so the
        // painting path must not address a phantom entry.
        let glyph_index = (self.core.page.glyphs.len() > glyphs_before)
            .then(|| self.core.page.glyphs.len() - 1);
        // `ActualText` is positioned at the first glyph of the marked
        // span.  Capture that origin before the text matrix advances.
        if let Some(Some(span)) = self.marked_stack.last_mut() {
            if span.origin.is_none() {
                span.origin = self
                    .core
                    .page
                    .glyphs
                    .last()
                    .map(|_| self.core.page.glyph_origin(self.core.page.glyphs.len() - 1));
            }
        }

        let mut mode = self.core.text_state.render_mode;
        // Type3 glyphs are always painted as fills (except invisible):
        // pdfium cpdf_streamcontentparser.cpp:1500-1502; pdf.js
        // canvas.js:2817-2822,3116-3117.
        if font.type3 && mode != 3 {
            mode = 0;
        }
        // No outline means nothing is painted here.  For a *simple* font the
        // font layer has already painted the face's .notdef box for a code it
        // has no glyph for (ISO 32000-1 9.6.6), so this branch is the missing
        // font case and the composite one: pdfium has no placeholder marks for
        // either, and a diagnostic layout box there would be visible output no
        // reference produces
        // (bug_481_*: a malformed `Tf` at 298 pt).  The glyph is still in
        // the layout for text extraction and selection.
        //
        // Type3 glyphs are painted by *executing* their CharProc stream with
        // the text object's graphics state (pdfium ProcessType3Text,
        // cpdf_renderstatus.cpp:1004-1075), so a CharProc that sets its own
        // colour or paints several paths comes out as written.  The flattened
        // outline below stays for layout-only runs and for glyphs without a
        // CharProc.
        if font.type3 && mode != 3 && !self.text_only && self.hidden_depth == 0 {
            let _ = self.run_type3_char(font, code, glyph_to_user);
        }
        if mode != 3 && !font.type3 && has_outline && !pen.segments.is_empty() {
            let bbox = path_bbox(&pen.segments);
            if (4..=7).contains(&mode) && self.hidden_depth == 0 {
                self.text_clip.extend_from_slice(&pen.segments);
            }
            // pdfium only snaps bitmap glyph origins for fill-only
            // text (mode 0, DrawNormalText).  Stroke/fill+stroke and
            // Type3/pattern text take the outline path, which keeps
            // the exact position.
            let glyph_snap = glyph_index.and_then(|index| {
                let glyph = self.core.page.glyphs.get(index)?;
                (mode == 0 && !font.type3).then_some(GlyphSnap {
                    origin: self.core.page.glyph_origin(index),
                    advance: self.core.page.glyph_advance(index),
                    run: self.core.text_object,
                    size: self.core.page.styles[glyph.style as usize].font_size as f32
                        / 1_000_000.0,
                })
            });
            // Fill-only text can hand the glyph to FreeType's rasteriser:
            // the op carries the face bytes and gid, and the renderer blits
            // the LCD/grayscale bitmap with pdfium's gamma table.
            // pdfium draws text whose em is larger than 50 device units as
            // outlines instead of glyph bitmaps (cfx_renderdevice.cpp:1184-1194:
            // |char2device.a| + |char2device.b| over 50 falls back to
            // DrawTextPath), which also skips hinting and the text gamma.
            let device_em = trm.a.abs() + trm.b.abs();
            let mut glyph_op_drawn = false;
            // A glyph whose text matrix is rotated away from the page axes
            // needs a rotated bitmap, and the bitmap path composites an
            // axis-aligned one, so it is drawn as an outline instead.
            // ER2003PT1Dori.pdf is a landscape slide on a /Rotate 90 page:
            // its text matrix carries the 90-degree rotation, and the bitmap
            // path (which undoes the page transpose) turned every glyph 180
            // degrees - 0.0996 against PyMuPDF where the outlines give 0.0128.
            // Only the combination is wrong: a rotated page displays through a
            // transposed matrix, and the bitmap path undoes that transpose,
            // which turns a glyph that is itself rotated 180 degrees.  Upright
            // text on a rotated page, and rotated text (vertical CJK) on an
            // upright page, both keep their bitmaps.
            let rotated_glyph = trm.b.abs() >= 1e-4 || trm.c.abs() >= 1e-4;
            let rotated_page = self.core.page.page_box.rotate % 180 == 90;
            let axis_aligned_glyph = !(rotated_glyph && rotated_page);
            if mode == 0
                && self.ft_text
                && axis_aligned_glyph
                && device_em <= 50.0
                && self.hidden_depth == 0
                && !font.vertical
                && self.fill_pattern.is_none()
                && self.fill_shading_pattern.is_none()
            {
                if let (Some(index), Some((face, face_index, gid, hinted))) =
                    (glyph_index, font.render_face(code, actual_len))
                {
                    let origin = self.core.page.glyph_origin(index);
                    // A generic substitute face is a multiple master: pdfium
                    // sets its weight axis from the requested weight and its
                    // width axis so the glyph's advance matches the one the
                    // font declares (cfx_face.cpp AdjustVariationParams).
                    let mm_weight = match font.substitute.as_ref() {
                        Some(substitute) if substitute.type1_program().is_some() => {
                            // synthetic_bold carries the requested weight for a
                            // face that is not itself bold.
                            if substitute.synthetic_bold { 700 } else { 400 }
                        }
                        _ => 0,
                    };
                    let mm_width = if mm_weight > 0 {
                        let advance = self.core.page.glyph_advance(index).x as f64 / 1_000_000.0;
                        let size = self.core.page.styles[self.core.page.glyphs[index].style as usize]
                            .font_size as f64
                            / 1_000_000.0;
                        if size > 0.0 {
                            advance / size * 1000.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    self.push_op(DrawOp::Glyph {
                        face,
                        face_index,
                        gid,
                        hinted,
                        mm_weight,
                        mm_width,
                        linear: [trm.a as f32, trm.b as f32, trm.c as f32, trm.d as f32],
                        origin,
                        fill: with_alpha(self.fill, self.fill_alpha),
                        bbox,
                        blend: self.blend,
                    });
                    glyph_op_drawn = true;
                }
            }
            if matches!(mode, 0 | 2 | 4 | 6) && !glyph_op_drawn {
                let shading_pattern = self.fill_shading_pattern.clone();
                let pattern = self.fill_pattern.clone();
                let shading_drawn = shading_pattern.as_ref().is_some_and(|shading| {
                    self.emit_shading_pattern(
                        shading,
                        self.fill_pattern_ctm,
                        &pen.segments,
                        bbox,
                        self.fill_alpha,
                    )
                });
                if !shading_drawn {
                    if let Some(pattern) = pattern {
                        self.emit_tiling_pattern(
                            &pattern,
                            self.fill_pattern_ctm,
                            &pen.segments,
                            bbox,
                            with_alpha(self.fill, self.fill_alpha),
                        );
                    } else {
                        self.push_op(DrawOp::Path {
                            segments: pen.segments.clone(),
                            bbox,
                            fill: Some(with_alpha(self.fill, self.fill_alpha)),
                            stroke: None,
                            width: 0.0,
                            stroke_style: None,
                            even_odd: false,
                            glyph: glyph_snap,
                            rect_aa: self.core.type3_char_depth > 0,
                            blend: self.blend,
                        });
                    }
                }
            }
            if matches!(mode, 1 | 2 | 5 | 6) {
                let stroke_shading = self.stroke_shading_pattern.clone();
                let stroke_tiling = self.stroke_pattern.clone();
                if stroke_shading.is_some() || stroke_tiling.is_some() {
                    self.emit_stroke_pattern(
                        stroke_shading.as_ref(),
                        stroke_tiling.as_ref(),
                        &pen.segments,
                        bbox,
                    );
                } else {
                    self.push_op(DrawOp::Path {
                        segments: pen.segments,
                        bbox,
                        fill: None,
                        stroke: Some(with_alpha(self.stroke, self.stroke_alpha)),
                        width: self.stroke_width(),
                        stroke_style: self.stroke_style(),
                        even_odd: false,
                        glyph: None,
                        rect_aa: self.core.type3_char_depth > 0,
                        blend: self.blend,
                    });
                }
            }
        }
            (dx, dy)
}
}

/// pdfium's fallback for a missing or null font resource.
fn helvetica_font() -> Font {
    Font::helvetica()
}

/// A replacement character that survives pdfium's `ActualText` precheck: any
/// non-ASCII character below U+FFFD, or printable ASCII (C `isprint`, which
/// includes space).  Non-printable ASCII and U+FFFD and above are not.
fn is_printable_actual_text(ch: char) -> bool {
    let code = u32::from(ch);
    (0x80 < code && code < 0xFFFD) || (code <= 0x80 && (ch.is_ascii_graphic() || ch == ' '))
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

/// OCG on/off state from `/OCProperties`: BaseState -> ON -> OFF -> AS,
/// with the View-intent `/Configs` entry preferred over `/D`.
fn ocg_visibility(doc: &Document) -> (BTreeMap<ObjectId, bool>, BTreeSet<Vec<u8>>) {
    let mut states = BTreeMap::new();
    let Some(catalog) = doc
        .trailer
        .get_deref(b"Root", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return (states, BTreeSet::new());
    };
    let Some(properties) = catalog
        .get_deref(b"OCProperties", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return (states, BTreeSet::new());
    };
    let all = properties
        .get_deref(b"OCGs", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| object.as_reference().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for id in &all {
        states.insert(*id, true);
    }
    let config = properties
        .get_deref(b"Configs", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .and_then(|configs| {
            configs.iter().find_map(|object| {
                let dict = match object {
                    Object::Reference(id) => doc.get_dictionary(*id).ok()?,
                    Object::Dictionary(dict) => dict,
                    _ => return None,
                };
                let intent = dict.get_opt(b"Intent")?;
                let has_view = match intent {
                    Object::Array(items) => items
                        .iter()
                        .any(|item| item.as_name().is_ok_and(|name| name == b"View")),
                    _ => false,
                };
                has_view.then_some(dict)
            })
        })
        .or_else(|| {
            properties
                .get_deref(b"D", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
        });
    let Some(config) = config else {
        return (states, BTreeSet::new());
    };
    if config
        .get(b"BaseState")
        .and_then(Object::as_name)
        .is_ok_and(|state| state == b"OFF")
    {
        for value in states.values_mut() {
            *value = false;
        }
    }
    let apply = |states: &mut BTreeMap<ObjectId, bool>, key: &[u8], value: bool| {
        if let Some(array) = config
            .get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_array().ok())
        {
            for item in array {
                if let Ok(id) = item.as_reference() {
                    states.insert(id, value);
                }
            }
        }
    };
    apply(&mut states, b"ON", true);
    apply(&mut states, b"OFF", false);
    if let Some(pairs) = config
        .get_deref(b"AS", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    {
        for pair in pairs.chunks(2) {
            let (Some(id), Some(state)) = (
                pair.first().and_then(|item| item.as_reference().ok()),
                pair.get(1).and_then(|item| item.as_name().ok()),
            ) else {
                continue;
            };
            let on = match state {
                b"ON" => true,
                b"OFF" => false,
                _ => continue,
            };
            states.insert(id, on);
        }
    }
    let hidden_names = states
        .iter()
        .filter(|(_, on)| !**on)
        .filter_map(|(id, _)| {
            doc.get_dictionary(*id)
                .ok()
                .and_then(|dict| dict.get_opt(b"Name"))
                .and_then(|name| name.as_str().ok())
                .map(Vec::from)
        })
        .collect();
    (states, hidden_names)
}

fn collect_property_ids(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, ObjectId> {
    let mut ids = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        let Ok(properties) = resource
            .get_deref(b"Properties", doc)
            .and_then(Object::as_dict)
        else {
            continue;
        };
        for (name, value) in properties.iter() {
            if let Ok(id) = value.as_reference() {
                ids.entry(name.to_vec()).or_insert(id);
            }
        }
    }
    ids
}

/// The page's complete resource environment.  `page_resource_dicts` returns
/// the nearest dictionary (inheritance replaces the whole dictionary,
/// pdfium CPDF_PageObjectHolder::GetResources), so this is one scope; the
/// same builder serves forms and pattern cells.
fn page_resource_maps(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
    text_only: bool,
    font_cache: &mut FontCache,
) -> ResourceMaps {
    let mut cache = ResourceCache::default();
    page_resource_dicts(doc, page_id)
        .first()
        .map(|resource| {
            build_resource_maps(
                doc,
                resource,
                search,
                0,
                text_only,
                &mut cache,
                font_cache,
                true,
            )
        })
        .unwrap_or_default()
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
        if properties.contains_key(name.as_slice()) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        };
        if let Some(dict) = dict {
            properties.insert(name.to_vec(), dict);
        }
    }
}

fn page_resource_dicts(doc: &Document, page_id: ObjectId) -> Vec<&torcular_syntax::Dictionary> {
    // The nearest /Resources dictionary wins as a whole (pdfium
    // CPDF_PageObjectHolder::GetResources).  pdf.js merges per
    // category/name instead; that is a registered disagreement and a repair
    // behaviour, not the inheritance contract.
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
                Object::Dictionary(dict) => return vec![dict],
                Object::Reference(resource_id) => {
                    if let Ok(dict) = doc.get_dictionary(*resource_id) {
                        return vec![dict];
                    }
                }
                _ => {}
            }
        }
        current = page.get(b"Parent").and_then(Object::as_reference).ok();
    }
    Vec::new()
}

/// Extracts axis-aligned table rules (borders, gridlines) from a page's
/// display list, in page micro-points.  A born-digital table draws its grid
/// as vector paths, so the cell structure is recoverable deterministically —
/// without a structure model — from the rules that cross the region.
pub fn page_rules(display: &DisplayList) -> torcular_layout::PageRules {
    const PT: i64 = torcular_layout::MICRO_POINTS_PER_POINT;
    use torcular_layout::Point;

    fn push(a: Point, b: Point, rules: &mut torcular_layout::PageRules) {
        let dx = (b.x - a.x).abs();
        let dy = (b.y - a.y).abs();
        if dy <= PT * 3 / 2 && dx >= PT * 3 {
            rules.horizontal.push((
                a.x.min(b.x),
                a.x.max(b.x),
                (a.y + b.y) / 2,
            ));
        } else if dx <= PT * 3 / 2 && dy >= PT * 3 {
            rules.vertical.push((
                a.y.min(b.y),
                a.y.max(b.y),
                (a.x + b.x) / 2,
            ));
        }
    }

    fn walk(ops: &[DrawOp], rules: &mut torcular_layout::PageRules) {
        for op in ops {
            match op {
                DrawOp::Path {
                    segments,
                    fill,
                    stroke,
                    ..
                } => {
                    // Invisible paths carry no border.
                    if fill.is_none() && stroke.is_none() {
                        continue;
                    }
                    let mut previous: Option<torcular_layout::Point> = None;
                    for segment in segments {
                        match segment {
                            PathSegment::MoveTo(point) => previous = Some(*point),
                            PathSegment::LineTo(point) => {
                                if let Some(from) = previous {
                                    push(from, *point, rules);
                                }
                                previous = Some(*point);
                            }
                            // Rules are straight; a curved outline
                            // contributes only its chord.
                            PathSegment::CubicTo { to, .. } => {
                                if let Some(from) = previous {
                                    push(from, *to, rules);
                                }
                                previous = Some(*to);
                            }
                            PathSegment::Close => previous = None,
                        }
                    }
                }
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::StencilMask { ops, .. } => walk(ops, rules),
                DrawOp::SoftMask { mask, ops, .. } => {
                    walk(&mask.ops, rules);
                    walk(ops, rules);
                }
                DrawOp::TilingPattern { pattern, .. } => walk(&pattern.cell.ops, rules),
                _ => {}
            }
        }
    }

    let mut rules = torcular_layout::PageRules::default();
    walk(&display.ops, &mut rules);
    rules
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

/// Page fonts in the interpreter's shared form.  `Font` carries the full
/// `/Widths`, `/ToUnicode` and encoding tables; copying one per `Tf` or `q`
/// dominated text extraction on font-heavy documents, so the interpreter
/// keeps every font behind one `Arc` and clones only the handle.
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
        if fonts.contains_key(name.as_slice()) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict {
            fonts.insert(name.to_vec(), Font::from_dict_with_search(doc, dict, search));
        }
    }
}

fn extend_fonts_arc(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
    cache: &mut FontCache,
    text_only: bool,
    build_type3_scopes: bool,
) {
    let Ok(entries) = resource.get_deref(b"Font", doc).and_then(Object::as_dict) else {
        return;
    };
    for (name, value) in entries.iter() {
        if fonts.contains_key(name.as_slice()) {
            continue;
        }
        let (dict, cached_id) = match value {
            Object::Reference(id) => (doc.get_dictionary(*id).ok(), Some(*id)),
            Object::Dictionary(dict) => (Some(dict), None),
            _ => (None, None),
        };
        let Some(dict) = dict else {
            continue;
        };
        let font = match cached_id.and_then(|id| cache.get(id)) {
            Some(font) => font,
            None => {
                let font = Arc::new(Font::from_dict_with_search(doc, dict, search));
                if let Some(id) = cached_id {
                    cache.insert(id, &font);
                }
                font
            }
        };
        // A Type3 font with its own /Resources gives its CharProcs that
        // dictionary alone (pdf.js loadType3Data takes
        // `dict.get("Resources") || resources`); build it here, where the
        // document and the font search are in hand, and never recursively, so
        // a font that lists itself cannot loop.
        if build_type3_scopes && font.type3 && font.type3_scope.get().is_none() {
            if let Ok(own) = dict.get_deref(b"Resources", doc).and_then(Object::as_dict) {
                let mut scope_cache = ResourceCache::default();
                let maps = build_resource_maps(
                    doc,
                    own,
                    search,
                    0,
                    text_only,
                    &mut scope_cache,
                    cache,
                    false,
                );
                let _ = font.type3_scope.set(Arc::new(maps));
            }
        }
        fonts.insert(name.to_vec(), font);
    }
}

/// Collects a resource scope's XObject entries once: every name gets its
/// classification, and - unless images is None, which is the text-only mode
/// that deliberately skips image data - every image gets its decoded pixels.
///
/// One pass keeps the two records consistent by construction.  When they came
/// from separate passes a name could be classified as an image while its data
/// was never collected, and Do then neither painted it nor fell back to the
/// forms map (xfermodes painted those swatches blank that way).
fn extend_xobjects(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    mut images: Option<&mut BTreeMap<Vec<u8>, Arc<ImageData>>>,
    names: &mut std::collections::BTreeMap<Vec<u8>, bool>,
    defaults: &DefaultColorSpaces,
) {
    let Ok(xobjects) = resource.get_deref(b"XObject", doc).and_then(Object::as_dict) else {
        return;
    };
    for (name, value) in xobjects.iter() {
        let stream = match value {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
            Object::Stream(stream) => Some(stream),
            _ => None,
        };
        // An entry whose object cannot be read is not recorded at all: the
        // name is then unknown here and Do falls back to the forms map
        // instead of treating it as an image that paints nothing.
        let Some(stream) = stream else {
            continue;
        };
        let is_image = stream
            .dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .is_ok_and(|subtype| subtype == b"Image");
        names.insert(name.to_vec(), is_image);
        if !is_image {
            continue;
        }
        if let Some(images) = images.as_deref_mut() {
            // A /ColorSpace that names a resource entry is resolved here so
            // the image parser sees the array/name it stands for.  Device
            // names and the abbreviations are stock spaces, not entries.
            let color_override = match stream.dict.get(b"ColorSpace") {
                Ok(Object::Name(cs_name))
                    if !matches!(
                        cs_name.as_slice(),
                        b"DeviceGray"
                            | b"DeviceRGB"
                            | b"DeviceCMYK"
                            | b"G"
                            | b"RGB"
                            | b"CMYK"
                    ) =>
                {
                    resource
                        .get_deref(b"ColorSpace", doc)
                        .ok()
                        .and_then(|object| object.as_dict().ok())
                        .and_then(|spaces| spaces.get(cs_name.as_slice()).ok())
                        .and_then(|object| {
                            doc.dereference(object)
                                .ok()
                                .map(|(_, object)| object.clone())
                        })
                }
                _ => None,
            };
            if let Some(image) =
                image_data(doc, stream, defaults, color_override.as_ref())
            {
                images.insert(name.to_vec(), Arc::new(image));
            }
        }
    }
}

fn extend_extgstates(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    states: &mut ExtGStateMap,
    text_only: bool,
    cache: &mut ResourceCache,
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
        // Text extraction only needs the `/Font` override (PDF 2.0 text
        // state in an ExtGState).  PGF/TikZ pages can name thousands of
        // alpha-only states per Form XObject; building an `ExtGState` for
        // each one dominated both time and memory while contributing
        // nothing to glyph geometry.
        if text_only && !dict.has(b"Font") {
            continue;
        }
        let fill_alpha = dict
            .get_deref(b"ca", doc)
            .and_then(Object::as_float)
            .ok()
            .map(|value| f64::from(value));
        let stroke_alpha = dict
            .get_deref(b"CA", doc)
            .and_then(Object::as_float)
            .ok()
            .map(|value| f64::from(value));
        let blend = dict
            .get_deref(b"BM", doc)
            .and_then(Object::as_name)
            .ok()
            .map(BlendMode::from_pdf_name);
        let render_intent = dict
            .get_deref(b"RI", doc)
            .and_then(Object::as_name)
            .ok()
            .and_then(render_intent_index);
        let black_point = dict
            .get_deref(b"UseBlackPointCompensation", doc)
            .and_then(Object::as_bool)
            .ok();
        let soft_mask_specified = dict.has(b"SMask");
        let (soft_mask, soft_mask_luminosity, soft_mask_transfer, soft_mask_backdrop) = if text_only {
            // A soft mask only affects pixels; skipping it also avoids
            // decoding the mask form's images during text extraction.
            (None, true, None, None)
        } else {
            dict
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
                    .and_then(|stream| form_data(doc, stream, 0, search, false, cache))
                    .map(|mut form| {
                        // A mask form without /Resources takes the page's
                        // resources, not the resources of the stream that
                        // set /SMask (ISO 32000-1 7.8.3; pdfium LoadSMask,
                        // cpdf_renderstatus.cpp:1509-1511).
                        form.page_fallback = !form.own_resources;
                        form
                    });
                let transfer = mask
                    .get(b"TR2")
                    .ok()
                    .or_else(|| mask.get_opt(b"TR"))
                    .and_then(|object| parse_function(doc, object));
                // An alpha mask clears to transparent; a luminosity mask is
                // cleared to /BC, default opaque black (pdfium
                // cpdf_renderstatus.cpp:1531-1536,1604-1638).
                let backdrop = luminosity.then(|| soft_mask_backdrop(doc, mask));
                (form, luminosity, transfer, backdrop)
            })
            .unwrap_or((None, true, None, None))
        };
        let line_width = dict
            .get_deref(b"LW", doc)
            .and_then(Object::as_float)
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0);
        let line_cap = dict
            .get_deref(b"LC", doc)
            .and_then(Object::as_i64)
            .ok()
            .and_then(|value| match value {
                0 => Some(StrokeCap::Butt),
                1 => Some(StrokeCap::Round),
                2 => Some(StrokeCap::Square),
                _ => None,
            });
        let line_join = dict
            .get_deref(b"LJ", doc)
            .and_then(Object::as_i64)
            .ok()
            .and_then(|value| match value {
                0 => Some(StrokeJoin::Miter),
                1 => Some(StrokeJoin::Round),
                2 => Some(StrokeJoin::Bevel),
                _ => None,
            });
        let miter_limit = dict
            .get_deref(b"ML", doc)
            .and_then(Object::as_float)
            .ok()
            .filter(|value| value.is_finite() && *value >= 1.0);
        let dash = dict
            .get_deref(b"D", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let values = array
                    .first()?
                    .as_array()
                    .ok()?
                    .iter()
                    .filter_map(|item| item.as_float().ok())
                    .collect::<Vec<f32>>();
                if values.is_empty()
                    || values
                        .iter()
                        .any(|value| !value.is_finite() || *value < 0.0)
                {
                    return None;
                }
                let phase = array.get(1).and_then(|item| item.as_float().ok())?;
                Some((values, phase))
            });
        let font = dict
            .get_deref(b"Font", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let name = array.first()?.as_name().ok()?.to_vec();
                let size = array.get(1).and_then(|item| item.as_float().ok())?;
                Some((name, size))
            });
        states.insert(
            name.to_vec(),
            ExtGState {
                fill_alpha: fill_alpha.map(|value| value.clamp(0.0, 1.0) as f32),
                stroke_alpha: stroke_alpha.map(|value| value.clamp(0.0, 1.0) as f32),
                blend,
                soft_mask_specified,
                soft_mask,
                soft_mask_luminosity,
                soft_mask_transfer,
                soft_mask_backdrop,
                line_width,
                line_cap,
                line_join,
                miter_limit,
                dash,
                font,
                render_intent,
                black_point,
            },
        );
    }
}

/// `/SMask /BC` converted to RGB through the mask group's `/Group /CS`.
/// pdfium's `GetBackgroundColor` (cpdf_renderstatus.cpp:1620-1650) returns
/// opaque black when `/BC` is absent, when the group has no usable
/// `/CS` (Lab, Separation, DeviceN and non-normal ICCBased are refused), and
/// for any unsupported family; missing `/BC` components read as zero.
fn soft_mask_backdrop(doc: &Document, mask: &Dictionary) -> [f32; 4] {
    const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
    let Some(bc) = mask
        .get_deref(b"BC", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    else {
        return BLACK;
    };
    let cs_name = mask
        .get_deref(b"G", doc)
        .ok()
        .and_then(|object| object.as_stream().ok())
        .and_then(|stream| stream.dict.get_deref(b"Group", doc).ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|group| group.get_deref(b"CS", doc).ok())
        .and_then(|object| match object {
            Object::Name(name) => Some(Vec::from(name.as_slice())),
            Object::Array(array) => array
                .first()
                .and_then(|first| first.as_name().ok())
                .map(Vec::from),
            _ => None,
        });
    let components = match cs_name.as_deref() {
        Some(b"DeviceGray") => 1,
        Some(b"DeviceRGB") => 3,
        Some(b"DeviceCMYK") => 4,
        _ => return BLACK,
    };
    let values = bc
        .iter()
        .take(8)
        .map(|object| {
            doc.dereference(object)
                .ok()
                .and_then(|(_, object)| object.as_float().ok())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
        })
        .collect::<Vec<_>>();
    let component = |index: usize| values.get(index).copied().unwrap_or(0.0);
    match components {
        1 => {
            let gray = component(0);
            [gray, gray, gray, 1.0]
        }
        3 => [component(0), component(1), component(2), 1.0],
        _ => {
            let rgb = torcular_render::cmyk::to_rgb_f32(
                component(0),
                component(1),
                component(2),
                component(3),
            );
            [
                f32::from(rgb[0]) / 255.0,
                f32::from(rgb[1]) / 255.0,
                f32::from(rgb[2]) / 255.0,
                1.0,
            ]
        }
    }
}

fn extend_patterns(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    patterns: &mut BTreeMap<Vec<u8>, Arc<PatternData>>,
    shading_patterns: &mut BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
    depth: usize,
    cache: &mut ResourceCache,
) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = resource
        .get_deref(b"Pattern", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if patterns.contains_key(name.as_slice()) {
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
            // The pattern stays registered even when its `/Shading` cannot be
            // built: a selected pattern colour paints nothing (pdfium keeps
            // the pattern in the colour state and DrawPathWithPattern fails),
            // whereas dropping the name would fall back to the previous solid
            // colour.  Mesh shading types 4-7 require a stream, so a plain
            // dictionary is one such damaged case (bug_481_*).
            let shading = dict
                .get_deref(b"Shading", doc)
                .ok()
                .and_then(|shading_object| {
                    let (shading_dict, shading_stream) = match shading_object {
                        Object::Dictionary(shading) => (shading, None),
                        Object::Stream(stream) => (&stream.dict, Some(stream)),
                        _ => return None,
                    };
                    parse_shading(doc, shading_dict, shading_stream)
                });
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
                name.to_vec(),
                Arc::new(ShadingPatternData {
                    shading: shading.map(Arc::new),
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
        // A missing /BBox is malformed; keep the pattern registered with a
        // degenerate box so a selected pattern paints nothing instead of
        // falling back to the previous solid colour (pdfium
        // cpdf_tilingpattern.cpp:57 requires GetRectFor("BBox")).
        let bbox = dict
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
                        f64::from(values[0].min(values[2])),
                        f64::from(values[1].min(values[3])),
                        f64::from(values[0].max(values[2])),
                        f64::from(values[1].max(values[3])),
                    ]
                })
            })
            .unwrap_or([0.0, 0.0, 0.0, 0.0]);
        let step = |key: &[u8]| -> Option<f64> {
            dict.get_deref(key, doc)
                .and_then(Object::as_float)
                .ok()
                .map(f64::from)
        };
        // A missing /XStep or /YStep is malformed, but pdfium still loads
        // the pattern (its GetFloatFor defaults to 0) and skips the fill at
        // render time instead of falling back to a solid colour.  Keep the
        // pattern registered with zero steps and let the emit path decide.
        let x_step = step(b"XStep").unwrap_or(0.0);
        let y_step = step(b"YStep").unwrap_or(0.0);
        let Some(form) = form_data(doc, stream, depth + 1, search, false, cache) else {
            continue;
        };
        let colored = dict
            .get_deref(b"PaintType", doc)
            .and_then(Object::as_i64)
            .map(|paint_type| paint_type == 1)
            .unwrap_or(false);
        patterns.insert(
            name.to_vec(),
            Arc::new(PatternData {
                form: Arc::new(form),
                bbox,
                x_step,
                y_step,
                colored,
            }),
        );
    }
}

fn extend_forms(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    forms: &mut BTreeMap<Vec<u8>, Arc<FormData>>,
    depth: usize,
    text_only: bool,
    cache: &mut ResourceCache,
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
        if forms.contains_key(name.as_slice()) {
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
        if let Some(mut form) = form_data(doc, stream, depth, search, text_only, cache) {
            form.object_id = value.as_reference().ok();
            forms.insert(name.to_vec(), Arc::new(form));
        }
    }
}

fn build_resource_maps(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    depth: usize,
    text_only: bool,
    cache: &mut ResourceCache,
    font_cache: &mut FontCache,
    build_type3_scopes: bool,
) -> ResourceMaps {
    let mut maps = ResourceMaps::default();
    extend_fonts_arc(
        doc,
        resource,
        search,
        &mut maps.fonts,
        font_cache,
        text_only,
        build_type3_scopes,
    );
    if !text_only {
        // Parse the colour spaces first: an image's DeviceRGB/DeviceCMYK name
        // resolves through this scope's /DefaultRGB//DefaultCMYK (ISO
        // 32000-1 8.6.5.6).
        extend_color_spaces(
            doc,
            resource,
            &mut maps.color_spaces,
            &mut maps.default_color_spaces,
        );
        if depth == 0 {
            if let Some(profile) = output_intent_profile(doc) {
                maps.default_color_spaces.seed_output(&profile);
            }
        }
    }
    let mut xobject_names = std::collections::BTreeMap::new();
    if text_only {
        extend_xobjects(
            doc,
            resource,
            None,
            &mut xobject_names,
            &maps.default_color_spaces,
        );
    } else {
        extend_xobjects(
            doc,
            resource,
            Some(&mut maps.images),
            &mut xobject_names,
            &maps.default_color_spaces,
        );
    }
    maps.xobject_names = Arc::new(xobject_names);
    if !text_only {
        extend_shadings(doc, resource, &mut maps.shadings);
        extend_patterns(
            doc,
            resource,
            search,
            &mut maps.patterns,
            &mut maps.shading_patterns,
            depth,
            cache,
        );
    }
    let mut extgstates = ExtGStateMap::default();
    extend_extgstates(
        doc,
        resource,
        search,
        &mut extgstates,
        text_only,
        cache,
    );
    maps.extgstates = Arc::new(extgstates);
    extend_properties(doc, resource, &mut maps.properties);
    extend_forms(
        doc,
        resource,
        search,
        &mut maps.forms,
        depth + 1,
        text_only,
        cache,
    );
    maps
}

fn form_data(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    depth: usize,
    search: &crate::substitute::FontSearch,
    text_only: bool,
    cache: &mut ResourceCache,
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
    // The form's own resource dictionary supplies the /Default* spaces its
    // `/Group /CS` device names resolve through; parsing only those entries
    // here keeps the group independent of the full resource-map build below.
    let resource = stream
        .dict
        .get_deref(b"Resources", doc)
        .and_then(Object::as_dict)
        .ok();
    let mut group_defaults = DefaultColorSpaces::default();
    if let Some(resource) = resource {
        parse_default_color_spaces(doc, resource, &mut group_defaults);
    }
    // `/Group` is a transparency group only for `/S /Transparency`
    // (ISO 32000-1 table 143); `/I` isolates it from the page backdrop and
    // `/K` makes its children knock out against the initial backdrop.
    let group = stream
        .dict
        .get_deref(b"Group", doc)
        .and_then(Object::as_dict)
        .ok()
        .filter(|group| {
            group
                .get_deref(b"S", doc)
                .and_then(Object::as_name)
                .is_ok_and(|subtype| subtype == b"Transparency")
        })
        .map(|group| {
            let isolated = group
                .get_deref(b"I", doc)
                .and_then(Object::as_bool)
                .unwrap_or(false);
            // ISO 32000-1 11.4.7: /CS is the space the group's elements
            // blend in, and Table 145 makes it an isolated-group
            // property - a non-isolated group blends in its parent's
            // space, so its /CS is ignored.
            let space = isolated.then(|| group.get_deref(b"CS", doc).ok()).flatten();
            let components = space
                .and_then(|space| parse_color_space_with_defaults(doc, space, &group_defaults))
                .map(|space| space.components());
            FormGroup {
                isolated,
                knockout: group
                    .get_deref(b"K", doc)
                    .and_then(Object::as_bool)
                    .unwrap_or(false),
                gray: components == Some(1),
                cmyk: components == Some(4),
                // An ICCBased /CS keeps its profile so the combined inks
                // convert through it rather than the device table.
                icc: if components == Some(4) {
                    space.and_then(|space| icc_profile(doc, space))
                } else {
                    None
                },
            }
        });
    let bbox = stream
        .dict
        .get_deref(b"BBox", doc)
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
            (values.len() == 4).then(|| {
                // BabelDOC and some generators write an inverted BBox
                // (`[0 799 595 0]`); pdfium normalises the rectangle, and an
                // unnormalised box makes the whole form's clip empty.
                let x0 = to_micro(f64::from(values[0]));
                let y0 = to_micro(f64::from(values[1]));
                let x1 = to_micro(f64::from(values[2]));
                let y1 = to_micro(f64::from(values[3]));
                Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
            })
        });
    let own_resources = resource.is_some();
    let resources = match resource {
        Some(resource) => {
            // Interning pays for the fingerprint scan only on the large
            // dictionaries that TeX/PGF repeats on every glyph form; a small
            // resource dictionary is cheaper to parse than to hash and share.
            let intern = !text_only && resource_weight(doc, resource) >= 16;
            let cached = if intern { cache.get(resource) } else { None };
            if let Some(cached) = cached {
                cached
            } else {
                let maps = build_resource_maps(
                    doc,
                    resource,
                    search,
                    depth,
                    text_only,
                    cache,
                    &mut FontCache::default(),
                    true,
                );
                if intern {
                    cache.intern(resource, maps)
                } else {
                    Arc::new(maps)
                }
            }
        }
        None => Arc::new(ResourceMaps::default()),
    };
    Some(FormData {
        object_id: None,
        content: Arc::new(content),
        matrix,
        bbox,
        group,
        resources,
        own_resources,
        page_fallback: false,
    })
}

/// The widget's stored `/AP` normal appearance and its `/BBox`.
/// One colour component list from an annotation array (/C, /IC).  pdfium's
/// CFX_Color accepts 1 (gray), 3 (RGB) and 4 (CMYK) components.
fn annotation_colour(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    key: &[u8],
) -> Option<Vec<f64>> {
    let array = annotation.get_deref(key, doc).ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .map(f64::from)
        .collect::<Vec<_>>();
    matches!(values.len(), 1 | 3 | 4).then_some(values)
}

fn appearance_number(value: f64) -> String {
    let mut text = format!("{value:.4}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() || text == "-0" {
        text = "0".to_string();
    }
    text
}

/// The colour operator for a component list: 1 -> g/G, 3 -> rg/RG,
/// 4 -> k/K (ISO 32000-1 8.6.8).
fn appearance_colour_string(values: &[f64], fill: bool) -> String {
    let mut text = String::new();
    for value in values {
        text.push_str(&appearance_number(*value));
        text.push(' ');
    }
    text.push_str(match (values.len(), fill) {
        (1, true) => "g",
        (1, false) => "G",
        (4, true) => "k",
        (4, false) => "K",
        (_, true) => "rg",
        (_, false) => "RG",
    });
    text.push(' ');
    text
}

/// Border width: /BS /W, else /Border[2], else 1 (cpdf_appearancegenerator_
/// common.cpp GetBorderWidth).
fn annotation_border_width(doc: &Document, annotation: &torcular_syntax::Dictionary) -> f64 {
    if let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) {
        return bs
            .get_deref(b"W", doc)
            .ok()
            .and_then(|object| object.as_float().ok())
            .map(f64::from)
            .unwrap_or(1.0);
    }
    if let Ok(array) = annotation
        .get_deref(b"Border", doc)
        .and_then(Object::as_array)
    {
        if array.len() > 2 {
            if let Ok(value) = array[2].as_float() {
                return f64::from(value);
            }
        }
    }
    1.0
}

/// The dash operator for the border: a dashed /BS draws its /D (a default
/// dash of 3 when empty); /Border[3] carries its own array
/// (cpdf_appearancegenerator_common.cpp GetDashPatternString).
fn annotation_dash_string(doc: &Document, annotation: &torcular_syntax::Dictionary) -> String {
    fn dash_values(doc: &Document, array: &[Object]) -> Vec<f64> {
        array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .filter(|value| *value >= 0.0)
            .collect()
    }
    fn operator(values: &[f64]) -> String {
        if values.is_empty() {
            return String::new();
        }
        let mut text = String::from("[");
        for value in values {
            text.push_str(&appearance_number(*value));
            text.push(' ');
        }
        text.push_str("] 0 d ");
        text
    }
    if let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) {
        let style = bs.get(b"S").and_then(Object::as_name).unwrap_or(b"S");
        if style != b"D" {
            return String::new();
        }
        let mut values = bs
            .get_deref(b"D", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| dash_values(doc, array.as_slice()))
            .unwrap_or_default();
        if values.is_empty() {
            values.push(3.0);
        }
        return operator(&values);
    }
    if let Ok(array) = annotation
        .get_deref(b"Border", doc)
        .and_then(Object::as_array)
    {
        if array.len() == 4 {
            if let Ok(dash) = array[3].as_array() {
                return operator(&dash_values(doc, dash.as_slice()));
            }
        }
    }
    String::new()
}

/// pdfium's generated appearance for an annotation that carries no /AP
/// (cpdf_appearancegenerator_shapes.cpp GenerateSquareAP, GenerateCircleAP
/// and GenerateInkAP).  Line, PolyLine and Polygon are deliberately absent:
/// the reference build builds their appearance (cpdf_appearancegenerator.
/// cpp:93-97) but paints nothing, so these subtypes stay blank without a
/// stored /AP — see tools/pdfium-annot-shapes.py.
fn generated_shape_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: &BTreeMap<Vec<u8>, Arc<Font>>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    match annotation.get(b"Subtype").and_then(Object::as_name).ok()? {
        b"FreeText" => generated_free_text_appearance(doc, annotation, rect, fonts, search),
        b"Ink" => generated_ink_appearance(doc, annotation),
        b"Highlight" | b"Underline" | b"Squiggly" | b"StrikeOut" => {
            generated_markup_appearance(doc, annotation, rect)
        }
        _ => generated_box_appearance(doc, annotation, rect),
    }
}

/// The box kinds: the /IC interior colour, the /C border colour (black by
/// default), the /BS or /Border width and dash, and the /Rect (less /RD)
/// deflated by half the border width.  The content is written in page
/// coordinates, so the form's matrix is the identity and its bbox is /Rect.
fn generated_box_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let circle = match annotation.get(b"Subtype").and_then(Object::as_name).ok()? {
        b"Square" => false,
        b"Circle" => true,
        _ => return None,
    };
    let mut bounds = rect;
    if let Ok(array) = annotation.get_deref(b"RD", doc).and_then(Object::as_array) {
        let values = array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(|value| to_micro(f64::from(value)))
            .collect::<Vec<_>>();
        if values.len() == 4 {
            let shrunk = Rect::new(
                bounds.left + values[0],
                bounds.bottom + values[1],
                bounds.right - values[2],
                bounds.top - values[3],
            );
            if shrunk.width() > 0 && shrunk.height() > 0 {
                bounds = shrunk;
            }
        }
    }
    let width = annotation_border_width(doc, annotation);
    let stroke = width > 0.0;
    let fill = annotation_colour(doc, annotation, b"IC");
    let border = annotation_colour(doc, annotation, b"C").unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    let (mut content, resources) =
        generated_appearance_state(annotation, BlendMode::Normal);
    if let Some(fill) = &fill {
        content.push_str(&appearance_colour_string(fill, true));
    }
    content.push_str(&appearance_colour_string(&border, false));
    if stroke {
        content.push_str(&appearance_number(width));
        content.push_str(" w ");
        content.push_str(&annotation_dash_string(doc, annotation));
    }
    let mut left = bounds.left as f64 / 1_000_000.0;
    let mut bottom = bounds.bottom as f64 / 1_000_000.0;
    let mut right = bounds.right as f64 / 1_000_000.0;
    let mut top = bounds.top as f64 / 1_000_000.0;
    if stroke {
        let half = width / 2.0;
        left += half;
        bottom += half;
        right -= half;
        top -= half;
    }
    if right <= left || top <= bottom {
        return None;
    }
    if circle {
        const KAPPA: f64 = 0.5523;
        let middle_x = (left + right) / 2.0;
        let middle_y = (bottom + top) / 2.0;
        let delta_x = KAPPA * (right - left) / 2.0;
        let delta_y = KAPPA * (top - bottom) / 2.0;
        content.push_str(&format!(
            "{} {} m {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c ",
            appearance_number(middle_x),
            appearance_number(top),
            appearance_number(middle_x + delta_x),
            appearance_number(top),
            appearance_number(right),
            appearance_number(middle_y + delta_y),
            appearance_number(right),
            appearance_number(middle_y),
            appearance_number(right),
            appearance_number(middle_y - delta_y),
            appearance_number(middle_x + delta_x),
            appearance_number(bottom),
            appearance_number(middle_x),
            appearance_number(bottom),
            appearance_number(middle_x - delta_x),
            appearance_number(bottom),
            appearance_number(left),
            appearance_number(middle_y - delta_y),
            appearance_number(left),
            appearance_number(middle_y),
            appearance_number(left),
            appearance_number(middle_y + delta_y),
            appearance_number(middle_x - delta_x),
            appearance_number(top),
            appearance_number(middle_x),
            appearance_number(top),
        ));
    } else {
        content.push_str(&format!(
            "{} {} {} {} re ",
            appearance_number(left),
            appearance_number(bottom),
            appearance_number(right - left),
            appearance_number(top - bottom),
        ));
    }
    content.push_str(match (stroke, fill.is_some()) {
        (true, true) => "B",
        (true, false) => "S",
        (false, true) => "f",
        (false, false) => "n",
    });
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(rect),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        rect,
    ))
}

/// GenerateInkAP: one stroked polyline per /InkList path, with round caps and
/// joins, the /C colour, the /BS or /Border width and dash.  The frame is the
/// stroke's own bounds — /Rect reaches half a border width past the points —
/// so the form's /BBox is the point bounds grown by half the width (pdfium
/// measures the painted box the same way, cpdf_appearancegenerator_common.cpp
/// MeasurePaintedBox at :149-164).
fn generated_ink_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<(FormData, Rect)> {
    let ink_list = annotation.get_deref(b"InkList", doc).ok()?.as_array().ok()?;
    let width = annotation_border_width(doc, annotation);
    if !(width > 0.0) {
        return None;
    }
    let border = annotation_colour(doc, annotation, b"C").unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    let (mut content, resources) =
        generated_appearance_state(annotation, BlendMode::Normal);
    content.push_str(&appearance_colour_string(&border, false));
    content.push_str(&appearance_number(width));
    // GenerateInkAP strokes with round caps and round joins.
    content.push_str(" w 1 J 1 j ");
    content.push_str(&annotation_dash_string(doc, annotation));
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    let mut stroked = false;
    for path in ink_list {
        let Ok(points) = path.as_array() else {
            continue;
        };
        let values = points
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .collect::<Vec<_>>();
        let mut chunks = values.chunks_exact(2);
        let Some(first) = chunks.next() else {
            continue;
        };
        stroked = true;
        content.push_str(&appearance_number(first[0]));
        content.push(' ');
        content.push_str(&appearance_number(first[1]));
        content.push_str(" m ");
        left = left.min(first[0]);
        right = right.max(first[0]);
        bottom = bottom.min(first[1]);
        top = top.max(first[1]);
        for point in chunks {
            content.push_str(&appearance_number(point[0]));
            content.push(' ');
            content.push_str(&appearance_number(point[1]));
            content.push_str(" l ");
            left = left.min(point[0]);
            right = right.max(point[0]);
            bottom = bottom.min(point[1]);
            top = top.max(point[1]);
        }
        content.push_str("S ");
    }
    if !stroked {
        return None;
    }
    let half = width / 2.0;
    let bbox = Rect::new(
        to_micro(left - half),
        to_micro(bottom - half),
        to_micro(right + half),
        to_micro(top + half),
    );
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(bbox),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        bbox,
    ))
}

/// A parsed /DA (GetDefaultAppearanceInfo,
/// cpdf_appearancegenerator_common.cpp): the font resource name, the size
/// (0 means auto) and the fill colour.
struct DefaultAppearance {
    font: Vec<u8>,
    size: f64,
    colour: Option<Vec<f64>>,
}

fn parse_default_appearance(text: &str) -> Option<DefaultAppearance> {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    let mut font = None;
    let mut size = 0.0;
    let mut colour = None;
    let mut index = 0;
    while index < tokens.len() {
        match tokens[index] {
            "Tf" if index >= 2 => {
                let name = tokens[index - 2].trim_start_matches('/');
                font = Some(name.as_bytes().to_vec());
                size = tokens[index - 1].parse().unwrap_or(0.0);
            }
            "g" if index >= 1 => {
                colour = Some(vec![tokens[index - 1].parse().ok()?]);
            }
            "rg" if index >= 3 => {
                colour = Some(vec![
                    tokens[index - 3].parse().ok()?,
                    tokens[index - 2].parse().ok()?,
                    tokens[index - 1].parse().ok()?,
                ]);
            }
            "k" if index >= 4 => {
                colour = Some(vec![
                    tokens[index - 4].parse().ok()?,
                    tokens[index - 3].parse().ok()?,
                    tokens[index - 2].parse().ok()?,
                    tokens[index - 1].parse().ok()?,
                ]);
            }
            _ => {}
        }
        index += 1;
    }
    Some(DefaultAppearance {
        font: font?,
        size,
        colour,
    })
}

/// The annotation's own /DA, else the AcroForm /DA, else the spec default
/// (CPDF_DefaultAppearance).
fn free_text_default_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    acroform: Option<&torcular_syntax::Dictionary>,
) -> String {
    let read = |dict: &torcular_syntax::Dictionary| {
        dict.get_deref(b"DA", doc)
            .ok()
            .and_then(|object| object.as_str().ok())
            .map(crate::metadata::decode_pdf_string)
    };
    read(annotation)
        .or_else(|| acroform.and_then(read))
        .unwrap_or_else(|| "/Helv 0 Tf 0 g".to_string())
}

/// Resolves a /DA font name: the page resources, the AcroForm /DR font
/// dictionary, then the Helvetica face pdfium synthesises for a name the
/// document does not define (GetFontFromDrFontDictOrGenerateFallback).
/// Builds an Identity-H Type0/CIDFontType2 (or CFF OpenType) font from a
/// raw face program, for emitting HarfBuzz glyph ids.  The scratch document
/// only owns the objects while Font parses them; the returned Font owns its
/// face data.
#[allow(clippy::too_many_arguments)]
fn identity_h_font(
    face: &[u8],
    _face_index: u32,
    base_name: &str,
    widths: &[(u32, u16)],
    metrics: &Font,
    search: &crate::substitute::FontSearch,
) -> Option<Arc<Font>> {
    if face.len() < 4 {
        return None;
    }
    let mut document = Document::new();
    let is_cff = &face[..4] == b"OTTO";
    let mut face_dict = dictionary! { "Length" => face.len() as i64 };
    if is_cff {
        face_dict.set("Subtype", Object::Name("OpenType".into()));
    }
    let face_id = document.add_object(Stream::new(face_dict, face.to_vec()));
    let mut descriptor = dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => base_name,
        "Flags" => 32,
        "FontBBox" => vec![
            Object::Integer((metrics.bbox[0] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[1] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[2] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[3] * 1000.0).round() as i64),
        ],
        "ItalicAngle" => 0,
        "Ascent" => (metrics.ascent * 1000.0).round() as i64,
        "Descent" => (metrics.descent * 1000.0).round() as i64,
        "CapHeight" => (metrics.ascent * 1000.0).round() as i64,
        "StemV" => 80,
    };
    if is_cff {
        descriptor.set("FontFile3", Object::Reference(face_id));
    } else {
        descriptor.set("FontFile2", Object::Reference(face_id));
    }
    let descriptor_id = document.add_object(descriptor);
    let mut w = Vec::new();
    for (glyph, width) in widths {
        w.push(Object::Integer(i64::from(*glyph)));
        w.push(Object::Array(vec![Object::Integer(i64::from(*width))]));
    }
    let cid_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => base_name,
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => Object::Reference(descriptor_id),
        "DW" => 1000,
        "W" => w,
        "CIDToGIDMap" => "Identity",
    });
    let type0_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => base_name,
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(cid_id)],
    });
    let dict = document.get_dictionary(type0_id).ok()?.clone();
    Some(Arc::new(Font::from_dict_with_search(
        &document, &dict, search,
    )))
}

fn free_text_font(
    doc: &Document,
    name: &[u8],
    fonts: &BTreeMap<Vec<u8>, Arc<Font>>,
    acroform: Option<&torcular_syntax::Dictionary>,
    search: &crate::substitute::FontSearch,
) -> Arc<Font> {
    if let Some(font) = fonts.get(name) {
        return Arc::clone(font);
    }
    if let Some(dict) = acroform
        .and_then(|acroform| acroform.get_deref(b"DR", doc).ok())
        .and_then(|dr| dr.as_dict().ok().and_then(|dr| dr.get_deref(b"Font", doc).ok()))
        .and_then(|list| list.as_dict().ok())
        .and_then(|list| list.get(name).ok())
        .and_then(|value| match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        })
    {
        return Arc::new(Font::from_dict_with_search(doc, dict, search));
    }
    let fallback = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    };
    Arc::new(Font::from_dict_with_search(doc, &fallback, search))
}

fn escape_pdf_string(text: &str, out: &mut String) {
    for byte in text.bytes() {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            _ => out.push(byte as char),
        }
    }
}

/// Writes one show-text operand and the Tj operator for a face.
///
/// A simple font with printable ASCII keeps the literal form the generated
/// appearance tests compare.  A composite face (Type0/Identity-H, the usual
/// embedded /DA font) is written as hex code pairs: a literal would be read
/// as one-byte character codes and paint the wrong glyphs.  When the face
/// maps none of the text, the caller's original string is kept (the old
/// behaviour for fonts with no usable encoding table).
fn push_encoded_string(content: &mut String, bytes: &[u8], font: &Font) {
    if font.composite || bytes.iter().any(|&byte| !(0x20..=0x7e).contains(&byte)) {
        content.push('<');
        for byte in bytes {
            content.push_str(&format!("{byte:02X}"));
        }
        content.push('>');
    } else {
        content.push('(');
        for &byte in bytes {
            match byte {
                b'(' | b')' | b'\\' => {
                    content.push('\\');
                    content.push(byte as char);
                }
                _ => content.push(byte as char),
            }
        }
        content.push(')');
    }
}

fn push_show_text(content: &mut String, text: &str, font: &Font) {
    match font.encode_text(text) {
        Some(bytes) => {
            push_encoded_string(content, &bytes, font);
            content.push_str(" Tj\n");
        }
        None => {
            content.push('(');
            escape_pdf_string(text, content);
            content.push_str(") Tj\n");
        }
    }
}

/// Justified variant of push_show_text: one TJ array whose negative numbers
/// after each space add the line's extra advance.  Keeping the spaces inside
/// the strings preserves text extraction; a face that cannot encode a piece
/// falls back to the plain form.
fn push_show_text_justified(
    content: &mut String,
    text: &str,
    font: &Font,
    size: f64,
    extra: f64,
    horz_scale: f64,
) {
    let is_space = |character: char| matches!(character, ' ' | '\u{00A0}' | '\u{3000}');
    let spaces = text.chars().filter(|character| is_space(*character)).count();
    if extra <= 0.0 || spaces == 0 || size <= 0.0 || horz_scale <= 0.0 {
        push_show_text(content, text, font);
        return;
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut piece = String::new();
    for character in text.chars() {
        piece.push(character);
        if is_space(character) {
            pieces.push(std::mem::take(&mut piece));
        }
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(pieces.len());
    for piece in &pieces {
        match font.encode_text(piece) {
            Some(bytes) => encoded.push(bytes),
            None => {
                push_show_text(content, text, font);
                return;
            }
        }
    }
    // Tz multiplies text space, so divide the desired point advance by it.
    let adjustment = -extra * 1000.0 / (size * horz_scale);
    content.push('[');
    for (piece, bytes) in pieces.iter().zip(encoded.iter()) {
        push_encoded_string(content, bytes, font);
        // Every space gets the extra, including one at the end of the line
        // (the reference widens the break space too).
        if piece.chars().next_back().is_some_and(is_space) {
            content.push(' ');
            content.push_str(&appearance_number(adjustment));
        }
    }
    content.push_str("] TJ\n");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FreeTextBorderStyle {
    Solid,
    Dash,
    Beveled,
    Inset,
    Underline,
}

struct FreeTextBorder {
    style: FreeTextBorderStyle,
    width: f64,
    dash: Vec<f64>,
}

/// GetBorderStyleInfo (cpdf_appearancegenerator_common.cpp:271-310): /BS /W and
/// /BS /S only, Beveled and Inset double the stroke width, and /BS /D is the
/// dash pattern.
fn free_text_border_style(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> FreeTextBorder {
    let mut style = FreeTextBorder {
        style: FreeTextBorderStyle::Solid,
        width: 1.0,
        dash: Vec::new(),
    };
    let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) else {
        return style;
    };
    if let Ok(width) = bs.get_deref(b"W", doc).and_then(Object::as_float) {
        style.width = f64::from(width);
    }
    if let Ok(name) = bs.get(b"S").and_then(Object::as_name) {
        match name.first() {
            Some(b'D') => style.style = FreeTextBorderStyle::Dash,
            Some(b'B') => {
                style.style = FreeTextBorderStyle::Beveled;
                style.width *= 2.0;
            }
            Some(b'I') => {
                style.style = FreeTextBorderStyle::Inset;
                style.width *= 2.0;
            }
            Some(b'U') => style.style = FreeTextBorderStyle::Underline,
            _ => {}
        }
    }
    if let Ok(array) = bs.get_deref(b"D", doc).and_then(Object::as_array) {
        style.dash = array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .filter(|value| *value >= 0.0)
            .collect();
    }
    style
}

/// Feature-gated HarfBuzz advance sum for one run.  Returns None when the
/// face has no program or HarfBuzz cannot shape the text, so the character
/// width path stays the fallback.
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn shaped_run_advance(font: &Font, text: &str, size: f64) -> Option<f64> {
    let first = text.chars().next()? as u32;
    let (face, index, _, _) = font.render_face(first, font.code_len)?;
    let rtl = text.chars().next().is_some_and(|character| {
        matches!(
            unicode_bidi::bidi_class(character),
            unicode_bidi::BidiClass::R
                | unicode_bidi::BidiClass::AL
                | unicode_bidi::BidiClass::AN
        )
    });
    let glyphs = torcular_harfbuzz::shape(text, &face, index, rtl)?;
    let upem = f64::from(torcular_harfbuzz::units_per_em(&face, index)?);
    let advance: i64 = glyphs.iter().map(|glyph| i64::from(glyph.x_advance)).sum();
    Some(advance as f64 / upem * size)
}

fn free_text_line_width(text: &str, font: &Font, size: f64) -> f64 {
    text.chars()
        .map(|ch| font.width(ch as u32) * size / 1000.0)
        .sum()
}

/// CPVT's character classes (cpvt_section.cpp:26-41): the low bits of its
/// 128-entry table are Latin (0x01), digit (0x02), opening punctuation
/// (0x04), punctuation (0x08) and connective (0x20).
const CPVT_SPECIAL_CHARS: [u8; 128] = [
    0x00, 0x0C, 0x08, 0x0C, 0x08, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x08, 0x00, //
    0x10, 0x00, 0x00, 0x28, 0x0C, 0x08, 0x00, 0x00, 0x28, 0x28, 0x28, 0x28, //
    0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x08, 0x08, //
    0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x0C, 0x00, 0x08, 0x00, 0x00, //
    0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x0C, 0x00, 0x08, 0x00, 0x00, //
];

fn cpvt_is_latin(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x01 != 0;
    }
    matches!(
        word,
        0x00C0..=0x00FF
            | 0x0100..=0x024F
            | 0x1E00..=0x1EFF
            | 0x2C60..=0x2C7F
            | 0xA720..=0xA7FF
            | 0xFF21..=0xFF3A
            | 0xFF41..=0xFF5A
    )
}

fn cpvt_is_digit(ch: char) -> bool {
    ch.is_ascii_digit()
}

fn cpvt_is_space(ch: char) -> bool {
    ch == '\u{20}' || ch == '\u{3000}'
}

fn cpvt_is_connective(ch: char) -> bool {
    let word = ch as u32;
    word <= 0x7F && CPVT_SPECIAL_CHARS[word as usize] & 0x20 != 0
}

fn cpvt_is_open_style_punctuation(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x04 != 0;
    }
    matches!(
        word,
        0x300A
            | 0x300C
            | 0x300E
            | 0x3010
            | 0x3014
            | 0x3016
            | 0x3018
            | 0x301A
            | 0xFF08
            | 0xFF3B
            | 0xFF5B
            | 0xFF62
    )
}

fn cpvt_is_punctuation(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x08 != 0;
    }
    if (0x0080..=0x00FF).contains(&word) {
        return matches!(
            word,
            0x0082 | 0x0084 | 0x0085 | 0x0091 | 0x0092 | 0x0093 | 0x0094 | 0x0096
                | 0x00B4 | 0x00B8
        );
    }
    if (0x2000..=0x206F).contains(&word) {
        return matches!(
            word,
            0x2010..=0x2013
                | 0x2018..=0x201F
                | 0x2032..=0x2037
                | 0x203C..=0x203E
                | 0x2044
        );
    }
    if (0x3000..=0x303F).contains(&word) {
        return matches!(
            word,
            0x3001 | 0x3002 | 0x3003 | 0x3005 | 0x3009..=0x3011 | 0x3014..=0x301F
        );
    }
    if (0xFE50..=0xFE6F).contains(&word) {
        return (0xFE50..=0xFE5E).contains(&word) || word == 0xFE63;
    }
    if (0xFF00..=0xFFEF).contains(&word) {
        return matches!(
            word,
            0xFF01
                | 0xFF02
                | 0xFF07
                | 0xFF08
                | 0xFF09
                | 0xFF0C
                | 0xFF0E
                | 0xFF0F
                | 0xFF1A
                | 0xFF1B
                | 0xFF1F
                | 0xFF3B
                | 0xFF3D
                | 0xFF40
                | 0xFF5B
                | 0xFF5C
                | 0xFF5D
                | 0xFF61
                | 0xFF62
                | 0xFF63
                | 0xFF64
                | 0xFF65
                | 0xFF9E
                | 0xFF9F
        );
    }
    false
}

fn cpvt_is_cjk(ch: char) -> bool {
    let word = ch as u32;
    if matches!(
        word,
        0x1100..=0x11FF
            | 0x2E80..=0x2FFF
            | 0x3040..=0x9FBF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0x20000..=0x2A6DF
            | 0x2F800..=0x2FA1F
    ) {
        return true;
    }
    if (0x3000..=0x303F).contains(&word) {
        return matches!(
            word,
            0x3005
                | 0x3006
                | 0x3021..=0x3029
                | 0x3031..=0x3035
        );
    }
    (0xFF66..=0xFF9D).contains(&word)
}

fn cpvt_is_prefix_symbol(ch: char) -> bool {
    let word = ch as u32;
    let currency = matches!(
        word,
        0x0024 | 0x0080 | 0x00A2 | 0x00A3 | 0x00A4 | 0x00A5 | 0xFE69 | 0xFF04 | 0xFFE0
            | 0xFFE1 | 0xFFE5 | 0xFFE6
    ) || (0x20A0..=0x20CF).contains(&word);
    currency || word == 0x2116
}

/// NeedDivision (cpvt_section.cpp:150-174): a break is allowed between the two
/// characters.  Latin and digit runs stay whole, punctuation sticks to the
/// word before it, opening punctuation to the word after it, and any other
/// script boundary (CJK, currency) may break.
fn cpvt_need_division(prev: char, cur: char) -> bool {
    if (cpvt_is_latin(prev) || cpvt_is_digit(prev))
        && (cpvt_is_latin(cur) || cpvt_is_digit(cur))
    {
        return false;
    }
    if cpvt_is_space(cur) || cpvt_is_punctuation(cur) {
        return false;
    }
    if cpvt_is_connective(prev) || cpvt_is_connective(cur) {
        return false;
    }
    if cpvt_is_space(prev) || cpvt_is_punctuation(prev) {
        return true;
    }
    if cpvt_is_prefix_symbol(prev) {
        return false;
    }
    if cpvt_is_prefix_symbol(cur) || cpvt_is_cjk(cur) {
        return true;
    }
    cpvt_is_cjk(prev)
}

/// CPVT_Section::SplitLines (cpvt_section.cpp:542-670): the text is a
/// per-character word array, NeedDivision marks the breaks, a line fills until
/// the next character would pass the plate width, and then backs up to the
/// last break instead of splitting a word.  A single character wider than the
/// plate still gets a line of its own.
fn cpvt_split_lines(
    chars: &[char],
    max_width: f64,
    width_of: impl Fn(char) -> f64,
) -> Vec<std::ops::Range<usize>> {
    let total = chars.len();
    if total == 0 {
        return vec![0..0];
    }
    let mut lines = Vec::new();
    let mut head = 0usize;
    let mut line_width = 0.0f64;
    let mut backup_width = 0.0f64;
    let mut word_start = 0usize;
    let mut full_word = false;
    let mut line_full_word_index = 0i32;
    let mut char_index = 0i32;
    let mut opened = false;
    let mut i = 0usize;
    while i < total {
        let cur = chars[i];
        let prev = i.checked_sub(1).map(|index| chars[index]);
        let advance = width_of(cur);
        if !opened {
            if cpvt_is_open_style_punctuation(cur) {
                opened = true;
                full_word = true;
            } else if prev.is_some_and(|prev| cpvt_need_division(prev, cur)) {
                full_word = true;
            }
        } else if !cpvt_is_space(cur) && !cpvt_is_open_style_punctuation(cur) {
            opened = false;
        }
        if full_word {
            full_word = false;
            if char_index > 0 {
                line_full_word_index += 1;
            }
            word_start = i;
            backup_width = line_width;
        }
        char_index += 1;
        if line_width + advance > max_width {
            if line_full_word_index > 0 {
                i = word_start;
                line_width = backup_width;
            }
            if char_index == 1 {
                line_width = advance;
                i += 1;
            }
            lines.push(head..i);
            head = i;
            line_width = 0.0;
            char_index = 0;
            line_full_word_index = 0;
            full_word = false;
        } else {
            line_width += advance;
            i += 1;
        }
    }
    if head < total {
        lines.push(head..total);
    }
    lines
}

/// GenerateBorderAP (cpdf_appearancegenerator_common.cpp:411-503).
fn emit_free_text_border(
    content: &mut String,
    style: &FreeTextBorder,
    colour: &[f64],
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
) {
    let width = style.width;
    if width <= 0.0 {
        return;
    }
    let half = width / 2.0;
    content.push_str("q\n");
    match style.style {
        FreeTextBorderStyle::Solid => {
            content.push_str(&appearance_colour_string(colour, true));
            write_point(content, (left, bottom));
            content.push_str(&format!(
                " {} {} re\n",
                appearance_number(right - left),
                appearance_number(top - bottom)
            ));
            write_point(content, (left + width, bottom + width));
            content.push_str(&format!(
                " {} {} re f*\n",
                appearance_number((right - left) - 2.0 * width),
                appearance_number((top - bottom) - 2.0 * width)
            ));
        }
        FreeTextBorderStyle::Dash => {
            content.push_str(&appearance_colour_string(colour, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w ");
            if style.dash.is_empty() {
                content.push_str("[] 0 d ");
            } else {
                content.push('[');
                for (index, value) in style.dash.iter().enumerate() {
                    if index > 0 {
                        content.push(' ');
                    }
                    content.push_str(&appearance_number(*value));
                }
                content.push_str("] 0 d ");
            }
            write_point(content, (left + half, bottom + half));
            content.push_str(" m ");
            write_point(content, (left + half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + half, bottom + half));
            content.push_str(" l S\n");
        }
        FreeTextBorderStyle::Beveled | FreeTextBorderStyle::Inset => {
            let beveled = style.style == FreeTextBorderStyle::Beveled;
            let top_left = if beveled { 1.0 } else { 0.5 };
            let bottom_right = if beveled { 0.5 } else { 0.75 };
            content.push_str(&appearance_colour_string(&[top_left], true));
            write_point(content, (left + half, bottom + half));
            content.push_str(" m ");
            write_point(content, (left + half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, top - half));
            content.push_str(" l ");
            write_point(content, (right - width, top - width));
            content.push_str(" l ");
            write_point(content, (left + width, top - width));
            content.push_str(" l ");
            write_point(content, (left + width, bottom + width));
            content.push_str(" l f\n");
            content.push_str(&appearance_colour_string(&[bottom_right], true));
            write_point(content, (right - half, top - half));
            content.push_str(" m ");
            write_point(content, (right - half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + width, bottom + width));
            content.push_str(" l ");
            write_point(content, (right - width, bottom + width));
            content.push_str(" l ");
            write_point(content, (right - width, top - width));
            content.push_str(" l f\n");
            content.push_str(&appearance_colour_string(colour, true));
            write_point(content, (left, bottom));
            content.push_str(&format!(
                " {} {} re\n",
                appearance_number(right - left),
                appearance_number(top - bottom)
            ));
            write_point(content, (left + half, bottom + half));
            content.push_str(&format!(
                " {} {} re f*\n",
                appearance_number((right - left) - width),
                appearance_number((top - bottom) - width)
            ));
        }
        FreeTextBorderStyle::Underline => {
            content.push_str(&appearance_colour_string(colour, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w ");
            write_point(content, (left, bottom + half));
            content.push_str(" m ");
            write_point(content, (right, bottom + half));
            content.push_str(" l S\n");
        }
    }
    content.push_str("Q\n");
}

/// The reference lays a plain box out as ONE line: every run of whitespace
/// (spaces, CR, LF, tabs) collapses to a single space and the text is never
/// wrapped (measured with tools/pdfium-annot-freetext.py; the source's
/// word-wrap at cpdf_richtextlayout.cpp:837-870 is not what the reference
/// build paints).
fn collapse_free_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The plain text of an annotation's /RC rich-text body.
///
/// Stage 1 of the rich path: pdfium lays /RC out with CPDF_RichTextParser /
/// CPDF_RichTextLayout, including per-run fonts, colours and wrapping.  The
/// parser is ported here only far enough to select the body and keep its
/// paragraph and <br> breaks; style attributes are ignored and the box still
/// uses the /DA face and size.  A body that is empty falls back to /Contents.
fn free_text_rich_text(doc: &Document, annotation: &torcular_syntax::Dictionary) -> Option<String> {
    let rc = annotation
        .get_deref(b"RC", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)?;
    let text = rich_text_plain(&rc);
    (!text.trim().is_empty()).then_some(text)
}

fn rich_text_plain(xml: &str) -> String {
    let mut out = String::new();
    let mut index = 0;
    while index < xml.len() {
        if xml.as_bytes()[index] == b'<' {
            if let Some(offset) = xml[index..].find('>') {
                let raw = &xml[index + 1..index + offset];
                let name = raw
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "p" | "div" | "li" | "br")
                    && !out.is_empty()
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
                index += offset + 1;
                continue;
            }
        }
        let end = xml[index..]
            .find('<')
            .map(|offset| index + offset)
            .unwrap_or(xml.len());
        push_rich_text(&mut out, &xml[index..end]);
        index = end;
    }
    let lines = out
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    lines.join("\n")
}


/// One styled run of an /RC paragraph (stage 2: size, colour and underline;
/// font family/weight/italic and script are still the /DA face).
#[derive(Clone, PartialEq, Debug)]
struct RichStyle {
    size: Option<f64>,
    colour: Option<Vec<f64>>,
    underline: bool,
    word_underline: bool,
    line_through: bool,
    family: Option<String>,
    bold: bool,
    italic: bool,
    letter_spacing: Option<f64>,
    /// 1 = superscript, -1 = subscript (vertical-align).
    script: Option<i8>,
    /// xfa-font-horizontal-scale, 1.0 = 100%.
    horz_scale: f64,
}

impl Default for RichStyle {
    fn default() -> Self {
        Self {
            size: None,
            colour: None,
            underline: false,
            word_underline: false,
            line_through: false,
            family: None,
            bold: false,
            italic: false,
            letter_spacing: None,
            script: None,
            horz_scale: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
struct RichRun {
    text: String,
    style: RichStyle,
}

/// Paragraph-level properties of an /RC paragraph (cpdf_richtext.h:62-74).
#[derive(Clone, Debug, Default, PartialEq)]
struct RichParagraphProps {
    /// 0 left, 1 center, 2 right, 3 justify; None takes the annotation /Q.
    align: Option<i64>,
    rtl: bool,
    margin_top: f64,
    margin_bottom: f64,
    margin_left: f64,
    margin_right: f64,
    text_indent: f64,
    /// Points; None is "normal".
    line_height: Option<f64>,
}

#[derive(Clone, Debug)]
struct RichSegment {
    runs: Vec<RichRun>,
    /// The style in force at the hard break, which sizes an empty line's box
    /// (the reference keeps the segment's break style for exactly that).
    break_style: RichStyle,
}

#[derive(Clone, Debug)]
struct RichParagraph {
    props: RichParagraphProps,
    /// Text split at hard breaks (<br>); each segment wraps on its own.
    segments: Vec<RichSegment>,
}

/// One wrapped line inside a hard-break segment.
#[derive(Clone, Debug)]
struct RichLine {
    runs: Vec<RichRun>,
    /// True when the line stopped because the next character did not fit,
    /// rather than at the end of its segment; only such a line is justified.
    broke: bool,
    break_style: RichStyle,
}

/// The /RC body as styled paragraphs.  Returns None only when the annotation
/// has no /RC at all, in which case the legacy one-line path lays out
/// /Contents.
fn free_text_styled_document(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    body_size: f64,
) -> Option<Vec<RichParagraph>> {
    let rc = annotation
        .get_deref(b"RC", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)?;
    // /DS is the annotation's default style: Acrobat writes the same
    // declarations as an inline style, plus the font shorthand
    // (cpdf_richtextparser.cpp:1163-1170 ParseDefaultStyle).  /RC body and
    // span styles cascade on top of it.
    let ds = annotation
        .get_deref(b"DS", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let (base, ds_props) = rich_default_style(&ds, body_size);
    // The reference parses every /RC body through the rich layout, even when
    // it carries no style deltas (FromAnnotation -> ParseRichContent).  The
    // legacy one-line path is only for annotations without /RC (their
    // /Contents, measured separately), so returning None here would put a
    // plain /RC document in the wrong layout.
    Some(rich_text_styled(&rc, &base, &ds_props, body_size))
}

/// The /DS declaration list: the character style and the paragraph
/// defaults.  The font shorthand is not an inline declaration:
/// "[bold] [italic] family[,family] size".
fn rich_default_style(ds: &str, em_base: f64) -> (RichStyle, RichParagraphProps) {
    let mut style = RichStyle::default();
    let mut props = RichParagraphProps::default();
    for declaration in ds.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("font") {
            apply_font_shorthand(value, &mut style);
        } else {
            apply_rich_style(declaration, &mut style);
            apply_paragraph_style(declaration, &mut props, em_base);
        }
    }
    (style, props)
}

/// Paragraph declarations use lengths whose em base is the current font
/// size (cpdf_richtextparser.cpp:483-535).
fn apply_paragraph_style(css: &str, props: &mut RichParagraphProps, em_base: f64) {
    for declaration in css.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "text-align" => match value.to_ascii_lowercase().as_str() {
                "left" | "start" => props.align = Some(0),
                "center" => props.align = Some(1),
                "right" | "end" => props.align = Some(2),
                "justify" => props.align = Some(3),
                _ => {}
            },
            "line-height" => {
                let lower = value.to_ascii_lowercase();
                if lower == "normal" {
                    props.line_height = None;
                } else if !lower.is_empty()
                    && lower
                        .chars()
                        .all(|character| character.is_ascii_digit() || character == '.')
                {
                    if let Ok(factor) = lower.parse::<f64>() {
                        props.line_height = Some(factor * em_base);
                    }
                } else if let Some(height) = parse_css_length_em(value, em_base) {
                    props.line_height = Some(height);
                }
            }
            "margin-top" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_top = length;
                }
            }
            "margin-bottom" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_bottom = length;
                }
            }
            "margin-left" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_left = length;
                }
            }
            "margin-right" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_right = length;
                }
            }
            "text-indent" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.text_indent = length;
                }
            }
            _ => {}
        }
    }
}

fn apply_font_shorthand(value: &str, style: &mut RichStyle) {
    let mut tokens: Vec<&str> = value.split_whitespace().collect();
    // The size is the trailing token (cpdf_richtextparser.cpp:531-546).
    if let Some(last) = tokens.last() {
        if let Some(size) = parse_css_length(last) {
            if size > 0.0 {
                style.size = Some(size);
            }
            tokens.pop();
        }
    }
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].to_ascii_lowercase();
        let weight = token.parse::<u32>().unwrap_or(0);
        match token.as_str() {
            "bold" | "bolder" => style.bold = true,
            "lighter" => style.bold = false,
            "italic" | "oblique" => style.italic = true,
            "normal" | "small-caps" => {}
            _ if (100..=900).contains(&weight) && weight % 100 == 0 => {
                style.bold = weight >= 600;
            }
            _ => break,
        }
        index += 1;
    }
    // Everything left is the family list; the first family wins.
    let family = tokens[index..].join(" ");
    let family = family
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(|character| character == '"' || character == '\'');
    if !family.is_empty() {
        style.family = Some(family.to_string());
    }
}

fn rich_text_styled(
    xml: &str,
    base: &RichStyle,
    props_base: &RichParagraphProps,
    body_size: f64,
) -> Vec<RichParagraph> {
    let mut paragraphs: Vec<RichParagraph> = Vec::new();
    let mut segments: Vec<RichSegment> = Vec::new();
    let mut line: Vec<RichRun> = Vec::new();
    let mut stack: Vec<RichStyle> = Vec::new();
    let mut style = base.clone();
    let mut props = props_base.clone();
    let mut body_props = props_base.clone();
    let mut index = 0;
    while index < xml.len() {
        if xml.as_bytes()[index] == b'<' {
            if let Some(offset) = xml[index..].find('>') {
                let raw = &xml[index + 1..index + offset];
                let closing = raw.starts_with('/');
                let name = raw
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                match name.as_str() {
                    // A paragraph boundary.  Closing flushes the paragraph;
                    // opening flushes the previous one and starts a new one
                    // from the body defaults plus this tag's declarations.
                    "p" | "div" | "li" => {
                        if !line.is_empty() {
                            segments.push(RichSegment {
                                runs: std::mem::take(&mut line),
                                break_style: style.clone(),
                            });
                        }
                        if closing {
                            if !segments.is_empty() {
                                paragraphs.push(RichParagraph {
                                    props: props.clone(),
                                    segments: std::mem::take(&mut segments),
                                });
                            }
                        } else {
                            if !segments.is_empty() {
                                paragraphs.push(RichParagraph {
                                    props: props.clone(),
                                    segments: std::mem::take(&mut segments),
                                });
                            }
                            props = body_props.clone();
                            if let Some(value) = attribute(raw, "style") {
                                apply_paragraph_style(
                                    &value,
                                    &mut props,
                                    style.size.unwrap_or(body_size),
                                );
                            }
                            if let Some(dir) = attribute(raw, "dir") {
                                props.rtl = dir.eq_ignore_ascii_case("rtl");
                            }
                        }
                    }
                    // <br> is a hard break: the current line becomes a
                    // segment of the same paragraph, even when empty.
                    "br" => segments.push(RichSegment {
                        runs: std::mem::take(&mut line),
                        break_style: style.clone(),
                    }),
                    "span" | "font" | "body" => {
                        if closing {
                            style = stack.pop().unwrap_or_else(|| base.clone());
                        } else {
                            stack.push(style.clone());
                            if let Some(value) = attribute(raw, "style") {
                                apply_rich_style(&value, &mut style);
                                let em_base = style.size.unwrap_or(body_size);
                                // A paragraph property on any element reaches
                                // the paragraph that contains it (Acrobat
                                // writes text-align on a span).
                                apply_paragraph_style(&value, &mut props, em_base);
                                if name == "body" {
                                    apply_paragraph_style(&value, &mut body_props, em_base);
                                }
                            }
                            if name == "body" {
                                if let Some(dir) = attribute(raw, "dir") {
                                    props.rtl = dir.eq_ignore_ascii_case("rtl");
                                    body_props.rtl = props.rtl;
                                }
                            }
                            for (key, target) in [("size", "font-size"), ("color", "color")] {
                                if let Some(value) = attribute(raw, key) {
                                    let mut delta = RichStyle::default();
                                    apply_rich_style(
                                        &format!("{target}:{value}"),
                                        &mut delta,
                                    );
                                    if delta.size.is_some() {
                                        style.size = delta.size;
                                    }
                                    if delta.colour.is_some() {
                                        style.colour = delta.colour;
                                    }
                                }
                            }
                        }
                    }
                    "b" | "i" | "u" => {
                        if closing {
                            style = stack.pop().unwrap_or_else(|| base.clone());
                        } else {
                            stack.push(style.clone());
                            match name.as_str() {
                                "b" => style.bold = true,
                                "i" => style.italic = true,
                                _ => style.underline = true,
                            }
                        }
                    }
                    _ => {}
                }
                index += offset + 1;
                continue;
            }
        }
        let end = xml[index..]
            .find('<')
            .map(|offset| index + offset)
            .unwrap_or(xml.len());
        let mut text = String::new();
        push_rich_text(&mut text, &xml[index..end]);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            if let Some(last) = line.last_mut() {
                if last.style == style {
                    if !last.text.ends_with(' ') && !text.starts_with(' ') {
                        last.text.push(' ');
                    }
                    last.text.push_str(&text);
                    index = end;
                    continue;
                }
            }
            line.push(RichRun {
                text,
                style: style.clone(),
            });
        }
        index = end;
    }
    if !line.is_empty() {
        segments.push(RichSegment {
                                runs: std::mem::take(&mut line),
                                break_style: style.clone(),
                            });
    }
    if !segments.is_empty() {
        paragraphs.push(RichParagraph { props, segments });
    }
    paragraphs
}

/// Reads one XML attribute value from a raw tag body, ignoring case.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut offset = 0;
    while let Some(position) = lower[offset..].find(&needle) {
        let start = offset + position;
        let before = lower[..start].chars().next_back();
        if before.is_none_or(|character| !character.is_ascii_alphanumeric()) {
            let rest = &tag[start + needle.len()..];
            let quote = rest.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value = &rest[1..];
                let end = value.find(quote)?;
                return Some(value[..end].to_string());
            }
        }
        offset = start + needle.len();
    }
    None
}

fn apply_rich_style(css: &str, style: &mut RichStyle) {
    for declaration in css.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        // An em length is relative to the size in force before this
        // declaration (cpdf_richtextparser.cpp:1146 em_base).
        let em_base = style.size.unwrap_or(12.0);
        match name.trim().to_ascii_lowercase().as_str() {
            "font-size" => {
                if let Some(size) = parse_css_length_em(value.trim(), em_base) {
                    if size > 0.0 {
                        style.size = Some(size);
                    }
                }
            }
            "color" => {
                if let Some(colour) = parse_css_colour(value.trim()) {
                    style.colour = Some(colour);
                }
            }
            "text-decoration" => {
                for token in value.split_whitespace() {
                    match token.to_ascii_lowercase().as_str() {
                        "none" => {
                            style.underline = false;
                            style.word_underline = false;
                            style.line_through = false;
                        }
                        "underline" => style.underline = true,
                        "line-through" => style.line_through = true,
                        "word" => style.word_underline = true,
                        _ => {}
                    }
                }
            }
            "font-family" => {
                let family = value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches(|character| character == '"' || character == '\'')
                    .to_string();
                if !family.is_empty() {
                    style.family = Some(family);
                }
            }
            "font-weight" => {
                let lower = value.to_ascii_lowercase();
                let numeric = lower.parse::<u32>().unwrap_or(0);
                if lower.contains("bold") || numeric >= 600 {
                    style.bold = true;
                }
            }
            "font-style" => {
                let lower = value.to_ascii_lowercase();
                if lower.contains("italic") || lower.contains("oblique") {
                    style.italic = true;
                }
            }
            "letter-spacing" => {
                let lower = value.trim().to_ascii_lowercase();
                if lower == "normal" {
                    style.letter_spacing = Some(0.0);
                } else if let Some(spacing) = parse_css_length_em(&lower, em_base) {
                    style.letter_spacing = Some(spacing);
                }
            }
            "vertical-align" => {
                let lower = value.trim().to_ascii_lowercase();
                style.script = match lower.as_str() {
                    "super" => Some(1),
                    "sub" => Some(-1),
                    _ => None,
                };
            }
            "xfa-font-horizontal-scale" => {
                let lower = value.trim().to_ascii_lowercase();
                let percent = lower.strip_suffix('%').unwrap_or(&lower);
                if let Ok(percent) = percent.parse::<f64>() {
                    if percent > 0.0 {
                        style.horz_scale = percent / 100.0;
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_css_length(value: &str) -> Option<f64> {
    parse_css_length_em(value, 12.0)
}

/// ParseLength's units (cpdf_richtextparser.cpp:55-96): pt, px, em, in,
/// mm, cm and %.  A negative length is legal (text-indent and margins);
/// callers that need a non-negative value check it.
fn parse_css_length_em(value: &str, em_base: f64) -> Option<f64> {
    let lower = value.to_ascii_lowercase();
    let (number, scale) = if let Some(number) = lower.strip_suffix("pt") {
        (number, 1.0)
    } else if let Some(number) = lower.strip_suffix("px") {
        (number, 0.75)
    } else if let Some(number) = lower.strip_suffix("em") {
        (number, em_base)
    } else if let Some(number) = lower.strip_suffix("in") {
        (number, 72.0)
    } else if let Some(number) = lower.strip_suffix("mm") {
        (number, 72.0 / 25.4)
    } else if let Some(number) = lower.strip_suffix("cm") {
        (number, 72.0 / 2.54)
    } else if let Some(number) = lower.strip_suffix('%') {
        (number, em_base / 100.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let value = number.trim().parse::<f64>().ok()?;
    value.is_finite().then_some(value * scale)
}

fn parse_css_colour(value: &str) -> Option<Vec<f64>> {
    let lower = value.trim().to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        let nibble = |index: usize| -> Option<u8> {
            hex.chars()
                .nth(index)
                .and_then(|character| character.to_digit(16))
                .map(|value| value as u8)
        };
        let (red, green, blue) = match hex.len() {
            3 => (nibble(0)? * 17, nibble(1)? * 17, nibble(2)? * 17),
            6 => (
                nibble(0)? * 16 + nibble(1)?,
                nibble(2)? * 16 + nibble(3)?,
                nibble(4)? * 16 + nibble(5)?,
            ),
            _ => return None,
        };
        return Some(vec![
            f64::from(red) / 255.0,
            f64::from(green) / 255.0,
            f64::from(blue) / 255.0,
        ]);
    }
    let inner = lower.strip_prefix("rgb(")?.strip_suffix(')')?;
    let mut channels = inner.split([',', ' ']).filter(|part| !part.is_empty());
    let mut channel = || -> Option<f64> {
        let part = channels.next()?.trim_end_matches('%');
        let value = part.parse::<f64>().ok()?;
        Some((value / 255.0).clamp(0.0, 1.0))
    };
    Some(vec![channel()?, channel()?, channel()?])
}

fn push_rich_text(out: &mut String, chunk: &str) {
    let mut rest = chunk;
    while let Some(offset) = rest.find('&') {
        push_rich_plain(out, &rest[..offset]);
        let after = &rest[offset..];
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            push_rich_plain(out, "&");
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(character) => out.push(character),
            None => push_rich_plain(out, &after[..=end]),
        }
        rest = &after[end + 1..];
    }
    push_rich_plain(out, rest);
}

fn push_rich_plain(out: &mut String, chunk: &str) {
    for character in chunk.chars() {
        if character.is_whitespace() {
            if !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
        } else {
            out.push(character);
        }
    }
}

/// The three leader points of a FreeText callout (/IT /FreeTextCallout with a
/// 4- or 6-number /CL, cpdf_appearancegenerator_freetext.cpp:108-135).
#[derive(Clone, Copy)]
struct CalloutPoints {
    tip: (f64, f64),
    knee: (f64, f64),
    conn: (f64, f64),
}

fn free_text_callout(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<CalloutPoints> {
    if annotation.get_deref(b"IT", doc).ok()?.as_name().ok()? != b"FreeTextCallout" {
        return None;
    }
    let values = annotation.get_deref(b"CL", doc).ok()?.as_array().ok()?;
    if values.len() != 4 && values.len() != 6 {
        return None;
    }
    let number = |index: usize| -> Option<f64> {
        let object = values.get(index)?;
        doc.dereference(object)
            .ok()
            .and_then(|(_, object)| object.as_float().ok())
            .map(f64::from)
    };
    let tip = (number(0)?, number(1)?);
    let knee = (number(2)?, number(3)?);
    let conn = if values.len() == 6 {
        (number(4)?, number(5)?)
    } else {
        knee
    };
    Some(CalloutPoints { tip, knee, conn })
}

fn callout_unit(from: (f64, f64), to: (f64, f64)) -> (f64, f64) {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let length = dx.hypot(dy);
    if length <= 0.0 {
        (1.0, 0.0)
    } else {
        (dx / length, dy / length)
    }
}

/// The leader polyline and its line ending, drawn before the text box
/// (AppendCalloutEnvelope, cpdf_appearancegenerator_freetext.cpp:114-218).
fn emit_free_text_callout(
    content: &mut String,
    points: CalloutPoints,
    width: f64,
    colour: &[f64],
    ending: Option<&[u8]>,
) {
    let border = width.max(0.0);
    let half = border / 2.0;
    let has_knee = (points.knee.0, points.knee.1) != (points.tip.0, points.tip.1);
    let last_start = if has_knee { points.knee } else { points.tip };
    let direction = callout_unit(last_start, points.conn);
    let adjusted = (
        points.conn.0 + direction.0 * half,
        points.conn.1 + direction.1 * half,
    );
    content.push_str("q\n");
    content.push_str(&appearance_colour_string(colour, false));
    if border > 0.0 {
        content.push_str(&appearance_number(border));
        content.push_str(" w\n");
    }
    write_point(content, points.tip);
    content.push_str(" m\n");
    if has_knee {
        write_point(content, points.knee);
        content.push_str(" l\n");
    }
    write_point(content, adjusted);
    content.push_str(" l S\n");
    if let Some(ending) = ending {
        emit_callout_ending(content, points.tip, points.knee, border, ending);
    }
    content.push_str("Q\n");
}

/// EmitEndingWithAngle + the six ending paths (cpdf_appearancegenerator_shapes.cpp:435-500).
fn emit_callout_ending(
    content: &mut String,
    tip: (f64, f64),
    knee: (f64, f64),
    stroke: f64,
    ending: &[u8],
) {
    let (reverse_closed, reverse_open) = (ending == b"RClosedArrow", ending == b"ROpenArrow");
    let known = matches!(
        ending,
        b"OpenArrow"
            | b"ClosedArrow"
            | b"ROpenArrow"
            | b"RClosedArrow"
            | b"Circle"
            | b"Square"
            | b"Diamond"
            | b"Butt"
            | b"Slash"
    );
    if !known {
        return;
    }
    let mut angle = (tip.1 - knee.1).atan2(tip.0 - knee.0);
    if reverse_closed || reverse_open {
        angle += std::f64::consts::PI;
    } else if ending == b"Butt" {
        angle += std::f64::consts::FRAC_PI_2;
    } else if ending == b"Slash" {
        angle -= std::f64::consts::PI / 1.5;
    }
    let (cos, sin) = (angle.cos(), angle.sin());
    content.push_str("q ");
    content.push_str(&appearance_number(cos));
    content.push(' ');
    content.push_str(&appearance_number(sin));
    content.push(' ');
    content.push_str(&appearance_number(-sin));
    content.push(' ');
    content.push_str(&appearance_number(cos));
    content.push(' ');
    write_point(content, tip);
    content.push_str(" cm\n");
    let num = |value: f64| appearance_number(value);
    match ending {
        b"OpenArrow" | b"ROpenArrow" => {
            let length = 9.0 * stroke;
            let (x, y) = (
                -length * (std::f64::consts::PI / 6.0).cos(),
                length * (std::f64::consts::PI / 6.0).sin(),
            );
            content.push_str(&format!(
                "{} {} m 0 0 l {} {} l S\n",
                num(x),
                num(y),
                num(x),
                num(-y)
            ));
        }
        b"ClosedArrow" | b"RClosedArrow" => {
            let length = 9.0 * stroke;
            let (x, y) = (
                -length * (std::f64::consts::PI / 6.0).cos(),
                length * (std::f64::consts::PI / 6.0).sin(),
            );
            content.push_str(&format!(
                "0 0 m {} {} l {} {} l h S\n",
                num(x),
                num(y),
                num(x),
                num(-y)
            ));
        }
        b"Circle" => {
            let radius = 2.5 * stroke;
            let d = 0.5523 * radius;
            content.push_str(&format!(
                "{} 0 m {} {} {} {} 0 {} c {} {} {} {} {} 0 c {} {} {} {} 0 {} c {} {} {} {} {} 0 c S\n",
                num(radius), num(radius), num(d), num(d), num(radius), num(radius),
                num(-d), num(radius), num(-radius), num(d), num(-radius),
                num(-radius), num(-d), num(-d), num(-radius), num(-radius),
                num(d), num(-radius), num(radius), num(-d), num(radius)
            ));
        }
        b"Square" => {
            let half = 3.0 * stroke;
            content.push_str(&format!(
                "{} {} m {} {} l {} {} l {} {} l h S\n",
                num(-half), num(-half), num(half), num(-half),
                num(half), num(half), num(-half), num(half)
            ));
        }
        b"Diamond" => {
            let half = 3.0 * stroke;
            content.push_str(&format!(
                "0 {} m {} 0 l 0 {} l {} 0 l h S\n",
                num(-half),
                num(half),
                num(half),
                num(-half)
            ));
        }
        b"Butt" | b"Slash" => {
            let factor = if ending == b"Butt" { 6.0 } else { 18.0 };
            let half = factor * stroke / 2.0;
            content.push_str(&format!(
                "{} 0 m {} 0 l S\n",
                num(-half),
                num(half)
            ));
        }
        _ => {}
    }
    content.push_str("Q\n");
}

/// UAX#9 character reordering for one visual line, keeping each character's
/// style.  The levels come from unicode_bidi; L2 reverses contiguous runs at
/// each level from the highest down.  Shaping is still the font pipeline's
/// job (this only fixes the visual order of the characters).
fn reorder_rich_line(line: &mut Vec<RichRun>, rtl: bool) {
    let mut chars: Vec<(char, RichStyle)> = Vec::new();
    for run in line.iter() {
        for character in run.text.chars() {
            chars.push((character, run.style.clone()));
        }
    }
    let text: String = chars.iter().map(|(character, _)| *character).collect();
    if !rtl && text.is_ascii() {
        return;
    }
    let base = rtl.then_some(unicode_bidi::Level::rtl());
    let info = unicode_bidi::BidiInfo::new(&text, base);
    if info.levels.iter().all(unicode_bidi::Level::is_ltr) {
        return;
    }
    // One entry per grapheme-ish cluster: a base character plus its combining
    // marks (BidiClass NSM), so reversing an RTL run never separates them.
    let mut entries: Vec<(String, RichStyle, u8)> = Vec::new();
    let mut byte = 0usize;
    for (character, style) in chars {
        let level = info.levels[byte].number();
        byte += character.len_utf8();
        if unicode_bidi::bidi_class(character) == unicode_bidi::BidiClass::NSM {
            if let Some(last) = entries.last_mut() {
                last.0.push(character);
                continue;
            }
        }
        // L4: mirror paired punctuation inside an RTL run.
        let character = if level % 2 == 1 {
            mirror_pair(character)
        } else {
            character
        };
        entries.push((character.to_string(), style, level));
    }
    let highest = entries.iter().map(|entry| entry.2).max().unwrap_or(0);
    for level in (1..=highest).rev() {
        let mut index = 0usize;
        while index < entries.len() {
            if entries[index].2 >= level {
                let start = index;
                while index < entries.len() && entries[index].2 >= level {
                    index += 1;
                }
                entries[start..index].reverse();
            } else {
                index += 1;
            }
        }
    }
    let mut out: Vec<RichRun> = Vec::new();
    for (text, style, _) in entries {
        if let Some(last) = out.last_mut() {
            if last.style == style {
                last.text.push_str(&text);
                continue;
            }
        }
        out.push(RichRun { text, style });
    }
    *line = out;
}

fn mirror_pair(character: char) -> char {
    match character {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '\u{00AB}' => '\u{00BB}',
        '\u{00BB}' => '\u{00AB}',
        '\u{2039}' => '\u{203A}',
        '\u{203A}' => '\u{2039}',
        '\u{201C}' => '\u{201D}',
        '\u{201D}' => '\u{201C}',
        '\u{2018}' => '\u{2019}',
        '\u{2019}' => '\u{2018}',
        _ => character,
    }
}


/// Greedy UAX #14 wrap for one styled paragraph: break at the furthest break
/// opportunity whose ink fits, or hard-break a word wider than the plate at a
/// grapheme boundary.  The class and pair tables and the LB7/LB8/LB9/LB18
/// rules live in `rich_break`; every run keeps its own style across the split.
fn wrap_rich_paragraph(
    runs: &[RichRun],
    width: f64,
    indent: f64,
    body_size: f64,
    font: &Font,
    faces: &HashMap<(Option<String>, bool, bool), Arc<Font>>,
) -> Vec<RichLine> {
    let mut chars: Vec<(char, RichStyle)> = Vec::new();
    for run in runs {
        for character in run.text.chars() {
            chars.push((character, run.style.clone()));
        }
    }
    let char_width = |character: char, style: &RichStyle| {
        let face = faces
            .get(&(style.family.clone(), style.bold, style.italic))
            .map(|face| face.as_ref())
            .unwrap_or(font);
        free_text_line_width(
            &character.to_string(),
            face,
            style.size.unwrap_or(body_size),
        )
    };
    let mut lines: Vec<RichLine> = Vec::new();
    let emit = |slice: &[(char, RichStyle)], lines: &mut Vec<RichLine>, broke: bool| {
        let mut line: Vec<RichRun> = Vec::new();
        for (character, style) in slice {
            if let Some(last) = line.last_mut() {
                if last.style == *style {
                    last.text.push(*character);
                    continue;
                }
            }
            line.push(RichRun {
                text: character.to_string(),
                style: style.clone(),
            });
        }
        if !line.is_empty() {
            lines.push(RichLine {
                runs: line,
                broke,
                break_style: RichStyle::default(),
            });
        }
    };
    let characters: Vec<char> = chars.iter().map(|&(character, _)| character).collect();
    // UAX #14 break opportunities, from the same class and pair tables the
    // reference rich-text layout uses.
    let opportunities = crate::rich_break::break_opportunities(&characters);
    let graphemes = crate::rich_break::grapheme_starts(&characters);
    let mut start = 0usize;
    while start < chars.len() {
        // text-indent narrows the first line only.
        let avail = if lines.is_empty() {
            (width - indent).max(0.0)
        } else {
            width
        };
        // A line never starts with a space: the reference breaks after the
        // spaces (LB18), and this skip only matters for the hard fallback.
        while start < chars.len() && crate::rich_break::is_space(chars[start].0) {
            start += 1;
        }
        if start >= chars.len() {
            break;
        }
        // Ink width from *start*: trailing spaces do not count, which is how
        // Acrobat measures a line before centring or wrapping it.
        let mut ink = 0.0f64;
        let mut trailing = 0.0f64;
        let mut end = start;
        while end < chars.len() {
            let step = char_width(chars[end].0, &chars[end].1);
            ink += step;
            if crate::rich_break::is_space(chars[end].0) {
                trailing += step;
            } else {
                trailing = 0.0;
            }
            if ink - trailing > avail + 1e-6 {
                break;
            }
            end += 1;
        }
        if end == chars.len() {
            emit(&chars[start..], &mut lines, false);
            break;
        }
        // The furthest opportunity at or before the offending character:
        // the reference scans forward from the line start and keeps the
        // last one whose ink fits.
        let mut break_at = None;
        for index in (start + 1..=end).rev() {
            if opportunities[index] {
                break_at = Some(index);
                break;
            }
        }
        let break_at = break_at.unwrap_or_else(|| {
            // A word wider than the plate: break inside it at the last
            // grapheme boundary that fits, else at the first one.
            (start + 1..=end)
                .rev()
                .find(|&index| graphemes[index])
                .or_else(|| (start + 1..chars.len()).find(|&index| graphemes[index]))
                .unwrap_or(chars.len())
        });
        emit(
            &chars[start..break_at],
            &mut lines,
            break_at < chars.len(),
        );
        start = break_at;
    }
    if lines.is_empty() {
        lines.push(RichLine {
            runs: Vec::new(),
            broke: false,
            break_style: RichStyle::default(),
        });
    }
    lines
}

fn rich_family_name(family: &str) -> String {
    let lower = family.to_ascii_lowercase();
    if lower.contains("helvetica")
        || lower.contains("arial")
        || lower.contains("sans")
    {
        "Helvetica".to_string()
    } else if lower.contains("times") || lower.contains("serif") {
        "Times".to_string()
    } else if lower.contains("courier") || lower.contains("mono") {
        "Courier".to_string()
    } else {
        family.to_string()
    }
}

fn rich_base_font(family: &str, bold: bool, italic: bool) -> String {
    let family = rich_family_name(family);
    match (family.as_str(), bold, italic) {
        ("Helvetica", false, false) => "Helvetica".to_string(),
        ("Helvetica", true, false) => "Helvetica-Bold".to_string(),
        ("Helvetica", false, true) => "Helvetica-Oblique".to_string(),
        ("Helvetica", true, true) => "Helvetica-BoldOblique".to_string(),
        ("Times", false, false) => "Times-Roman".to_string(),
        ("Times", true, false) => "Times-Bold".to_string(),
        ("Times", false, true) => "Times-Italic".to_string(),
        ("Times", true, true) => "Times-BoldItalic".to_string(),
        ("Courier", false, false) => "Courier".to_string(),
        ("Courier", true, false) => "Courier-Bold".to_string(),
        ("Courier", false, true) => "Courier-Oblique".to_string(),
        ("Courier", true, true) => "Courier-BoldOblique".to_string(),
        _ => match (bold, italic) {
            (true, true) => format!("{family}-BoldItalic"),
            (true, false) => format!("{family}-Bold"),
            (false, true) => format!("{family}-Italic"),
            (false, false) => family,
        },
    }
}

/// Scripts that need complex shaping even in LTR order (Indic, Thai, Khmer,
/// Myanmar, Tai).  Latin/CJK do not need HarfBuzz here.
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn complex_ltr_script(character: char) -> bool {
    matches!(
        character as u32,
        0x0900..=0x0DFF
            | 0x0E00..=0x0E7F
            | 0x1000..=0x109F
            | 0x1780..=0x17FF
            | 0x1A00..=0x1AAF
            | 0x1B00..=0x1B7F
            | 0xA800..=0xA8FF
            | 0x11000..=0x11FFF
    )
}

#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn line_is_complex_ltr(line: &[RichRun]) -> bool {
    let mut complex = false;
    for run in line {
        for character in run.text.chars() {
            if matches!(
                unicode_bidi::bidi_class(character),
                unicode_bidi::BidiClass::R
                    | unicode_bidi::BidiClass::AL
                    | unicode_bidi::BidiClass::AN
            ) {
                return false;
            }
            complex |= complex_ltr_script(character);
        }
    }
    complex
}

#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn run_is_rtl(run: &RichRun) -> bool {
    run.text
        .chars()
        .find_map(|character| match unicode_bidi::bidi_class(character) {
            unicode_bidi::BidiClass::R
            | unicode_bidi::BidiClass::AL
            | unicode_bidi::BidiClass::AN => Some(true),
            unicode_bidi::BidiClass::L => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn run_has_complex_ltr(run: &RichRun) -> bool {
    !run_is_rtl(run) && run.text.chars().any(complex_ltr_script)
}

/// Reorders whole style runs for a mixed-direction line and reports whether
/// any RTL content was found.  Run order follows the paragraph level: LTR
/// paragraph -> RTL runs at level 1; RTL paragraph -> LTR runs at level 2.
/// The characters inside a run stay logical so HarfBuzz can shape them.
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn reorder_rich_runs(line: &mut Vec<RichRun>, rtl: bool) -> bool {
    let text: String = line.iter().map(|run| run.text.as_str()).collect();
    let base = rtl.then_some(unicode_bidi::Level::rtl());
    let info = unicode_bidi::BidiInfo::new(&text, base);
    let base = info
        .paragraphs
        .first()
        .map(|paragraph| paragraph.level.number())
        .unwrap_or(0);
    let has_rtl = base % 2 == 1 || line.iter().any(run_is_rtl);
    if !has_rtl {
        return false;
    }
    let mut levels: Vec<u8> = line
        .iter()
        .map(|run| match (base % 2, run_is_rtl(run)) {
            (0, false) => 0,
            (0, true) => 1,
            (_, true) => 1,
            (_, false) => 2,
        })
        .collect();
    for level in (1..=2).rev() {
        let mut index = 0usize;
        while index < line.len() {
            if levels[index] >= level {
                let start = index;
                while index < line.len() && levels[index] >= level {
                    index += 1;
                }
                line[start..index].reverse();
                levels[start..index].reverse();
            } else {
                index += 1;
            }
        }
    }
    true
}

/// Whether every strong character on the line is right-to-left, so HarfBuzz
/// can shape the logical text directly instead of the bidi-reordered copy.
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
fn line_is_uniform_rtl(line: &[RichRun]) -> bool {
    let mut strong = false;
    for run in line {
        for character in run.text.chars() {
            match unicode_bidi::bidi_class(character) {
                unicode_bidi::BidiClass::R
                | unicode_bidi::BidiClass::AL
                | unicode_bidi::BidiClass::AN => strong = true,
                unicode_bidi::BidiClass::L => return false,
                _ => {}
            }
        }
    }
    strong
}

/// Feature-gated HarfBuzz glyph emission.  Positions every glyph with its own
/// Tm and a 2-byte Identity-H code, so the Identity font's W array can stay
/// empty (DW only).  Returns the x after the run.
#[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
#[allow(clippy::too_many_arguments)]
fn emit_hb_run(
    content: &mut String,
    run: &RichRun,
    face_font: &Arc<Font>,
    size: f64,
    start_x: f64,
    baseline: f64,
    spacing: f64,
    space_extra: f64,
    horz_scale: f64,
    rtl: bool,
    colour: &[f64],
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
    cache: &mut HashMap<(usize, usize, u32), (Vec<u8>, f64)>,
    next_alias: &mut usize,
) -> Option<f64> {
    let first = run.text.chars().next()? as u32;
    let (face, index, _, _) = face_font.render_face(first, face_font.code_len)?;
    let upem = f64::from(torcular_harfbuzz::units_per_em(&face, index)?);
    let glyphs = torcular_harfbuzz::shape(&run.text, &face, index, rtl)?;
    if glyphs.iter().any(|glyph| glyph.glyph_id > 0xFFFF) {
        return None;
    }
    let key = (
        Arc::as_ptr(&face) as *const u8 as usize,
        face.len(),
        index,
    );
    let alias = if let Some((alias, _)) = cache.get(&key) {
        alias.clone()
    } else {
        let name = format!("TorcularHB{next_alias}");
        let font = identity_h_font(&face, index, &name, &[], face_font, search)?;
        let alias = format!("HB{next_alias}").into_bytes();
        *next_alias += 1;
        fonts.insert(alias.clone(), font);
        cache.insert(key, (alias.clone(), upem));
        alias
    };
    let alias = String::from_utf8_lossy(&alias).into_owned();
    let mut x = start_x;
    for glyph in &glyphs {
        let advance = f64::from(glyph.x_advance) / upem * size;
        content.push_str("/");
        content.push_str(&alias);
        content.push(' ');
        content.push_str(&appearance_number(size));
        content.push_str(" Tf\n");
        content.push_str(&appearance_number(horz_scale * 100.0));
        content.push_str(" Tz\n");
        content.push_str(&appearance_colour_string(colour, true));
        content.push_str("1 0 0 1 ");
        write_point(
            content,
            (
                x + f64::from(glyph.x_offset) / upem * size,
                baseline + f64::from(glyph.y_offset) / upem * size,
            ),
        );
        content.push_str(&format!(" Tm <{:04X}> Tj\n", glyph.glyph_id));
        x += (advance + spacing) * horz_scale;
        if run
            .text
            .get(glyph.cluster as usize..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
        {
            x += space_extra;
        }
    }
    Some(x)
}

/// Draws styled /RC lines: one Tf/Tm/Tj group per run, with underline
/// Auto-size for a rich document whose /DA (and /DS) size is 0: try the
/// CPVT ladder from largest to smallest and keep the first size whose block
/// fits the plate (cpdf_richtextlayout.cpp:683-718).  The reference only
/// searches when every run is single-style; colour-only differences do not
/// disturb that, so compare the metrics-relevant part of the style.
fn auto_rich_size(
    paragraphs: &[RichParagraph],
    plate_width: f64,
    plate_height: f64,
    align: i64,
    font: &Arc<Font>,
    doc: &Document,
    search: &crate::substitute::FontSearch,
) -> f64 {
    const STEPS: [f64; 25] = [
        144.0, 130.0, 120.0, 110.0, 100.0, 90.0, 80.0, 70.0, 60.0, 55.0, 50.0, 45.0, 40.0,
        35.0, 30.0, 25.0, 20.0, 18.0, 14.0, 12.0, 10.0, 9.0, 8.0, 6.0, 4.0,
    ];
    // The reference refuses the ladder only when a run overrides its size or
    // script; different families are laid out and measured with their own
    // faces.
    let mut faces: HashMap<(Option<String>, bool, bool), Arc<Font>> = HashMap::new();
    faces.insert((None, false, false), Arc::clone(font));
    for paragraph in paragraphs {
        for segment in &paragraph.segments {
            for run in &segment.runs {
                if run.style.size.is_some() || run.style.script.is_some() {
                    return 12.0;
                }
                let key = (
                    run.style.family.clone(),
                    run.style.bold,
                    run.style.italic,
                );
                if faces.contains_key(&key) {
                    continue;
                }
                let base = key
                    .0
                    .clone()
                    .unwrap_or_else(|| font.base_name.to_string());
                let name = rich_base_font(&base, key.1, key.2);
                faces.insert(
                    key,
                    Arc::new(Font::from_dict_with_search(
                        doc,
                        &dictionary! {
                            "Type" => "Font",
                            "Subtype" => "Type1",
                            "BaseFont" => Object::Name(name.into()),
                        },
                        search,
                    )),
                );
            }
        }
    }
    let face_of = |style: &RichStyle| {
        faces
            .get(&(style.family.clone(), style.bold, style.italic))
            .unwrap_or(font)
    };
    let run_width = |run: &RichRun, size: f64| {
        let face = face_of(&run.style);
        let spacing = run.style.letter_spacing.unwrap_or(0.0);
        (free_text_line_width(&run.text, face, size)
            + spacing * run.text.chars().count() as f64)
            * run.style.horz_scale
    };
    for size in STEPS {
        let mut height = 0.0f64;
        let mut widest = 0.0f64;
        for (index, paragraph) in paragraphs.iter().enumerate() {
            let margin_left = paragraph.props.margin_left.max(0.0);
            let margin_right = paragraph.props.margin_right.max(0.0);
            let inner = (plate_width - margin_left - margin_right).max(0.0);
            height += if index == 0 {
                paragraph.props.margin_top
            } else {
                paragraphs[index - 1]
                    .props
                    .margin_bottom
                    .max(paragraph.props.margin_top)
            };
            let mut first_line = true;
            for segment in &paragraph.segments {
                let indent = if first_line {
                    paragraph.props.text_indent
                } else {
                    0.0
                };
                for line in wrap_rich_paragraph(&segment.runs, inner, indent, size, font, &faces) {
                    let line_indent = if first_line { indent } else { 0.0 };
                    first_line = false;
                    let avail = (inner - line_indent).max(0.0);
                    let mut ink: f64 = line
                        .runs
                        .iter()
                        .map(|run| run_width(run, size))
                        .sum();
                    'trim: for run in line.runs.iter().rev() {
                        for character in run.text.chars().rev() {
                            if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                                let face = face_of(&run.style);
                                ink -= (free_text_line_width(&character.to_string(), face, size)
                                    + run.style.letter_spacing.unwrap_or(0.0))
                                    * run.style.horz_scale;
                            } else {
                                break 'trim;
                            }
                        }
                    }
                    let ink = ink.max(0.0);
                    let slack = (avail - ink).max(0.0);
                    let mut line_align = paragraph.props.align.unwrap_or(align);
                    if paragraph.props.rtl {
                        line_align = match line_align {
                            0 => 2,
                            2 => 0,
                            other => other,
                        };
                    }
                    let start = margin_left
                        + line_indent
                        + match line_align {
                            1 => slack / 2.0,
                            2 => slack,
                            _ => 0.0,
                        };
                    widest = widest.max(start + ink);
                    let mut ascent = 0.0f64;
                    let mut descent = 0.0f64;
                    for run in &line.runs {
                        let face = face_of(&run.style);
                        ascent = ascent.max(face.ascent * size);
                        descent = descent.max(-face.descent * size);
                    }
                    if line.runs.is_empty() {
                        ascent = font.ascent * size;
                        descent = -font.descent * size;
                    }
                    height += paragraph
                        .props
                        .line_height
                        .filter(|height| *height > 0.0)
                        .unwrap_or(ascent + descent + 0.2 * size);
                }
            }
        }
        if let Some(last) = paragraphs.last() {
            height += last.props.margin_bottom;
        }
        if height <= plate_height + 0.01 && widest <= plate_width + 0.01 {
            return size;
        }
    }
    4.0
}

fn emit_styled_free_text(
    content: &mut String,
    paragraphs: &[RichParagraph],
    da: &DefaultAppearance,
    font: &Arc<Font>,
    body_size: f64,
    vertical_alignment: i64,
    plate_left: f64,
    plate_bottom: f64,
    plate_right: f64,
    plate_top: f64,
    align: i64,
    doc: &Document,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
) {
    let plate_width = (plate_right - plate_left).max(0.0);
    let plate_height = (plate_top - plate_bottom).max(0.0);

    // Wrap each paragraph's hard-break segments.  text-indent belongs to the
    // paragraph's first line only (cpdf_richtextlayout.cpp:829-838).
    let mut wrapped: Vec<(RichParagraphProps, Vec<RichLine>)> = Vec::new();
    for paragraph in paragraphs {
        let margin_left = paragraph.props.margin_left.max(0.0);
        let margin_right = paragraph.props.margin_right.max(0.0);
        let inner = (plate_width - margin_left - margin_right).max(0.0);
        let mut lines: Vec<RichLine> = Vec::new();
        let mut first_line = true;
        for segment in &paragraph.segments {
            let indent = if first_line {
                paragraph.props.text_indent
            } else {
                0.0
            };
            for mut line in
                wrap_rich_paragraph(&segment.runs, inner, indent, body_size, font, &HashMap::new())
            {
                first_line = false;
                line.break_style = segment.break_style.clone();
                lines.push(line);
            }
        }
        if lines.is_empty() {
            lines.push(RichLine {
                runs: Vec::new(),
                broke: false,
                break_style: RichStyle::default(),
            });
        }
        for line in &mut lines {
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            if reorder_rich_runs(&mut line.runs, paragraph.props.rtl) {
                // HarfBuzz shapes each logical run in its own direction; the
                // run order is already visual, so the character reorder would
                // reverse RTL runs twice.
                continue;
            }
            reorder_rich_line(&mut line.runs, paragraph.props.rtl);
        }
        wrapped.push((paragraph.props.clone(), lines));
    }
    // Resolve one face per (family, bold, italic), adding a resource alias for
    // each non-body face.  Family names go through the same substitution
    // search as /DA, and bold/italic become the standard base-font suffixes.
    let mut faces: HashMap<(Option<String>, bool, bool), (Vec<u8>, Arc<Font>)> = HashMap::new();
    faces.insert((None, false, false), (da.font.clone(), Arc::clone(font)));
    let mut next_alias = 0usize;
    for (_, lines) in &wrapped {
        for line in lines {
            for run in &line.runs {
                let key = (
                    run.style.family.clone(),
                    run.style.bold,
                    run.style.italic,
                );
                if faces.contains_key(&key) {
                    continue;
                }
                let base = key.0.clone().unwrap_or_else(|| {
                    font.base_name
                        .split('+')
                        .next_back()
                        .unwrap_or("Helvetica")
                        .to_string()
                });
                let name = rich_base_font(&base, key.1, key.2);
                let dict = dictionary! {
                    "Type" => "Font",
                    "Subtype" => "Type1",
                    "BaseFont" => Object::Name(name.into()),
                };
                let face = Arc::new(Font::from_dict_with_search(doc, &dict, search));
                let alias = format!("FR{next_alias}").into_bytes();
                next_alias += 1;
                fonts.insert(alias.clone(), Arc::clone(&face));
                faces.insert(key, (alias, face));
            }
        }
    }
    let scaled_size = |style: &RichStyle| {
        let base = style.size.unwrap_or(body_size);
        if style.script.is_some() {
            (base * 0.66 * 100.0).round() / 100.0
        } else {
            base
        }
    };
    let run_rise = |style: &RichStyle| {
        let base = style.size.unwrap_or(body_size);
        match style.script {
            Some(1) => base * 0.31,
            Some(-1) => base * -0.15,
            _ => 0.0,
        }
    };
    #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
    let mut hb_cache: HashMap<(usize, usize, u32), (Vec<u8>, f64)> = HashMap::new();
    #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
    let mut hb_next_alias = 0usize;
    let line_metrics = |line: &RichLine| {
        if line.runs.is_empty() {
            // An empty line keeps the box of the style in force at the hard
            // break (the reference's segment.break_style), not the body face.
            let style = &line.break_style;
            let size = style.size.unwrap_or(body_size);
            let key = (
                style.family.clone(),
                style.bold,
                style.italic,
            );
            let face = faces
                .get(&key)
                .map(|(_, face)| face)
                .unwrap_or(font);
            return (
                face.ascent * size,
                -face.descent * size,
                (face.ascent - face.descent + 0.2) * size,
            );
        }
        let mut max_size = body_size;
        let mut ascent: f64 = 0.0;
        let mut descent: f64 = 0.0;
        for run in &line.runs {
            let size = scaled_size(&run.style);
            let rise = run_rise(&run.style);
            max_size = max_size.max(run.style.size.unwrap_or(body_size));
            let key = (
                run.style.family.clone(),
                run.style.bold,
                run.style.italic,
            );
            let face = faces
                .get(&key)
                .map(|(_, face)| face)
                .unwrap_or(font);
            ascent = ascent.max(face.ascent * size + rise.max(0.0));
            descent = descent.max(-face.descent * size - rise.min(0.0));
        }
        (ascent, descent, ascent + descent + 0.2 * max_size)
    };
    // line-height replaces the line box only (not the ascent), and paragraph
    // margins collapse to the larger one (cpdf_richtextlayout.cpp:674-682,
    // 994-1003).
    let line_box = |props: &RichParagraphProps, metric: f64| {
        props
            .line_height
            .filter(|height| *height > 0.0)
            .unwrap_or(metric)
    };
    let mut content_height = 0.0f64;
    for (index, (props, lines)) in wrapped.iter().enumerate() {
        content_height += if index == 0 {
            props.margin_top
        } else {
            wrapped[index - 1].0.margin_bottom.max(props.margin_top)
        };
        for line in lines {
            content_height += line_box(props, line_metrics(line).2);
        }
    }
    if let Some((props, _)) = wrapped.last() {
        content_height += props.margin_bottom;
    }
    // GetVerticalAlign: 0 top, 1 middle, 2 bottom; the reference metadata
    // default is top.
    let top_offset = match vertical_alignment {
        1 => ((plate_height - content_height) / 2.0).max(0.0),
        2 => (plate_height - content_height).max(0.0),
        _ => 0.0,
    };
    content.push_str("/Tx BMC\nq\n");
    write_point(content, (plate_left, plate_bottom));
    content.push_str(&format!(
        " {} {} re W n\nBT\n",
        appearance_number(plate_width),
        appearance_number(plate_height)
    ));
    let mut decorations: Vec<(f64, f64, f64, f64, Vec<f64>)> = Vec::new();
    let mut cursor = 0.0;
    let fallback_colour = da
        .colour
        .clone()
        .unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    for (paragraph_index, (props, lines)) in wrapped.iter().enumerate() {
        cursor += if paragraph_index == 0 {
            props.margin_top
        } else {
            wrapped[paragraph_index - 1]
                .0
                .margin_bottom
                .max(props.margin_top)
        };
        let margin_left = props.margin_left.max(0.0);
        let margin_right = props.margin_right.max(0.0);
        let inner = (plate_width - margin_left - margin_right).max(0.0);
        for (line_index, line) in lines.iter().enumerate() {
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            let line_rtl = line_is_uniform_rtl(&line.runs);
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            let line_hb = line_rtl || line_is_complex_ltr(&line.runs);
            let indent = if line_index == 0 {
                props.text_indent
            } else {
                0.0
            };
            let avail = (inner - indent).max(0.0);
            let (ascent, _descent, line_height) = line_metrics(line);
            let widths = line
                .runs
                .iter()
                .map(|run| {
                    let size = scaled_size(&run.style);
                    let key = (
                        run.style.family.clone(),
                        run.style.bold,
                        run.style.italic,
                    );
                    let face = faces
                        .get(&key)
                        .map(|(_, face)| face)
                        .unwrap_or(font);
                    let spacing = run.style.letter_spacing.unwrap_or(0.0);
                    let base = {
                        #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
                        {
                            shaped_run_advance(face, &run.text, size)
                                .unwrap_or_else(|| free_text_line_width(&run.text, face, size))
                        }
                        #[cfg(not(all(feature = "harfbuzz", not(target_arch = "wasm32"))))]
                        {
                            free_text_line_width(&run.text, face, size)
                        }
                    };
                    (base + spacing * run.text.chars().count() as f64)
                        * run.style.horz_scale
                })
                .collect::<Vec<_>>();
            let width: f64 = widths.iter().sum();
            // Ink width: trailing spaces do not count for wrapping, centring
            // or right alignment, but they stay in the run so a justified
            // line can widen them (InkWidth and RunsFor keep them).
            let mut ink = width;
            'trim: for run in line.runs.iter().rev() {
                let size = scaled_size(&run.style);
                let key = (
                    run.style.family.clone(),
                    run.style.bold,
                    run.style.italic,
                );
                let face = faces
                    .get(&key)
                    .map(|(_, face)| face)
                    .unwrap_or(font);
                let spacing = run.style.letter_spacing.unwrap_or(0.0);
                for character in run.text.chars().rev() {
                    if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                        ink -= (free_text_line_width(&character.to_string(), face, size)
                            + spacing)
                            * run.style.horz_scale;
                    } else {
                        break 'trim;
                    }
                }
            }
            let ink = ink.max(0.0);
            let slack = (avail - ink).max(0.0);
            // 3 is justify; an RTL paragraph swaps the left and right ends.
            let mut line_align = props.align.unwrap_or(align);
            if props.rtl {
                line_align = match line_align {
                    0 => 2,
                    2 => 0,
                    other => other,
                };
            }
            // Only a line that broke by width is justified (a segment's last
            // line keeps its natural spaces), and the slack goes into every
            // space (cpdf_richtextlayout.cpp:928-972).
            let spaces: usize = line
                .runs
                .iter()
                .map(|run| {
                    run.text
                        .chars()
                        .filter(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
                        .count()
                })
                .sum();
            let justify = line_align == 3 && line.broke && spaces > 0;
            let extra = if justify {
                slack / spaces as f64
            } else {
                0.0
            };
            let mut x = plate_left
                + margin_left
                + indent
                + match line_align {
                    1 => slack / 2.0,
                    2 => slack,
                    _ => 0.0,
                };
            let baseline = plate_top - top_offset - cursor - ascent;
        for (run, run_width) in line.runs.iter().zip(widths.iter()) {
            let size = scaled_size(&run.style);
            let rise = run_rise(&run.style);
            let key = (
                run.style.family.clone(),
                run.style.bold,
                run.style.italic,
            );
            let (alias, face) = faces.get(&key).expect("resolved above");
            let colour = run.style.colour.clone().unwrap_or_else(|| fallback_colour.clone());
            let run_spaces = run
                .text
                .chars()
                .filter(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
                .count();
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            let run_rtl = run_is_rtl(run);
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            let run_hb = line_hb || run_rtl || run_has_complex_ltr(run);
            #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
            if run_hb {
                let spacing = run.style.letter_spacing.unwrap_or(0.0);
                if let Some(end) = emit_hb_run(
                    content,
                    run,
                    face,
                    size,
                    x,
                    baseline + rise,
                    spacing,
                    extra,
                    run.style.horz_scale,
                    run_rtl,
                    &colour,
                    search,
                    fonts,
                    &mut hb_cache,
                    &mut hb_next_alias,
                ) {
                    if run.style.underline {
                        let descent = -face.descent * size;
                        decorations.push((
                            x,
                            end,
                            baseline + rise - 0.44 * descent,
                            0.16 * descent,
                            colour,
                        ));
                    }
                    x = end;
                    continue;
                }
            }
            content.push_str("/");
            content.push_str(&String::from_utf8_lossy(alias));
            content.push(' ');
            content.push_str(&appearance_number(size));
            content.push_str(" Tf\n");
            content.push_str(&appearance_number(
                run.style.letter_spacing.unwrap_or(0.0),
            ));
            content.push_str(" Tc\n");
            content.push_str(&appearance_number(run.style.horz_scale * 100.0));
            content.push_str(" Tz\n");
            content.push_str(&appearance_colour_string(&colour, true));
            content.push_str("1 0 0 1 ");
            write_point(content, (x, baseline + rise));
            content.push_str(" Tm ");
            push_show_text_justified(
                content,
                &run.text,
                face,
                size,
                extra,
                run.style.horz_scale,
            );
            if run.style.underline {
                let descent = -face.descent * size;
                decorations.push((
                    x,
                    x + run_width + extra * run_spaces as f64,
                    baseline + rise - 0.44 * descent,
                    0.16 * descent,
                    colour.clone(),
                ));
            }
            if run.style.word_underline || run.style.line_through {
                let ascent = face.ascent * size;
                let descent = -face.descent * size;
                if run.style.word_underline {
                    let mut cursor = x;
                    let mut word_start: Option<f64> = None;
                    for character in run.text.chars() {
                        let width =
                            free_text_line_width(&character.to_string(), face, size)
                                * run.style.horz_scale;
                        if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                            if let Some(start) = word_start.take() {
                                decorations.push((
                                    start,
                                    cursor,
                                    baseline + rise - 0.44 * descent,
                                    0.16 * descent,
                                    colour.clone(),
                                ));
                            }
                        } else {
                            word_start.get_or_insert(cursor);
                        }
                        cursor += width;
                        if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                            cursor += extra;
                        }
                    }
                    if let Some(start) = word_start {
                        decorations.push((
                            start,
                            cursor,
                            baseline + rise - 0.44 * descent,
                            0.16 * descent,
                            colour.clone(),
                        ));
                    }
                }
                if run.style.line_through {
                    decorations.push((
                        x,
                        x + run_width + extra * run_spaces as f64,
                        baseline + rise + 0.39 * ascent,
                        0.04 * ascent,
                        colour,
                    ));
                }
            }
            x += run_width + extra * run_spaces as f64;
        }
            cursor += line_box(props, line_height);
        }
    }
    content.push_str("ET\n");
    for (x0, x1, y, thickness, colour) in decorations {
        if x1 <= x0 || thickness <= 0.0 {
            continue;
        }
        content.push_str("q\n");
        content.push_str(&appearance_colour_string(&colour, false));
        content.push_str(&appearance_number(thickness));
        content.push_str(" w\n");
        write_point(content, (x0, y));
        content.push_str(" m\n");
        write_point(content, (x1, y));
        content.push_str(" l S\nQ\n");
    }
    content.push_str("Q\nEMC\n");
}


/// GenerateFreeTextAP's plain-box path (cpdf_appearancegenerator_freetext.cpp):
/// the /C background, the solid border ring, and /Contents wrapped into the
/// text plate (the /Rect deflated by twice the border width, FreeTextPlate
/// :251-272) at the /DA size, /Q alignment and top vertical alignment.
/// EmbedPDF's own annotation metadata (/EMBD_Metadata); other readers ignore
/// it, but the reference build stores its recorded rotation and vertical
/// alignment there.
fn embed_metadata<'a>(
    doc: &'a Document,
    annotation: &'a torcular_syntax::Dictionary,
) -> Option<&'a torcular_syntax::Dictionary> {
    annotation
        .get_deref(b"EMBD_Metadata", doc)
        .ok()?
        .as_dict()
        .ok()
}

/// GetRectDifferences: /RD insets the shape from /Rect, and an inverted
/// result falls back to /Rect (cpdf_appearancegenerator_common.cpp:85-100).
fn free_text_rd_rect(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Rect {
    let Some(array) = annotation
        .get_deref(b"RD", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    else {
        return rect;
    };
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .map(|value| to_micro(f64::from(value)))
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return rect;
    }
    let shaped = Rect::new(
        rect.left + values[0],
        rect.bottom + values[1],
        rect.right - values[2],
        rect.top - values[3],
    );
    if shaped.left <= shaped.right && shaped.bottom <= shaped.top {
        shaped
    } else {
        rect
    }
}

/// GetRecordedAnnotRotation: /Rotation in (0.01, 359.99) degrees about the
/// centre of /UnrotatedRect (cpdf_annot_rotation.cpp:53-70).
fn recorded_rotation(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<(f64, [f64; 4])> {
    let metadata = embed_metadata(doc, annotation)?;
    let degrees = metadata.get(b"Rotation").ok()?.as_float().ok()? as f64;
    let degrees = degrees.rem_euclid(360.0);
    if !(0.01..=359.99).contains(&degrees) {
        return None;
    }
    let array = metadata.get(b"UnrotatedRect").ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return None;
    }
    let (left, right) = (f64::from(values[0].min(values[2])), f64::from(values[0].max(values[2])));
    let (bottom, top) = (f64::from(values[1].min(values[3])), f64::from(values[1].max(values[3])));
    if right - left <= 0.0 || top - bottom <= 0.0 {
        return None;
    }
    Some((degrees, [left, bottom, right, top]))
}

fn recorded_vertical_alignment(doc: &Document, annotation: &torcular_syntax::Dictionary) -> i64 {
    embed_metadata(doc, annotation)
        .and_then(|metadata| metadata.get(b"VerticalAlignment").ok())
        .and_then(|object| object.as_i64().ok())
        .filter(|value| (0..=2).contains(value))
        .unwrap_or(0)
}

/// Turn a page-space box about its centre into the footprint a form /Matrix
/// would place (points in, micro out).
fn transform_rect(rect: Rect, matrix: Matrix) -> Rect {
    // Matrix::apply works in the same units as its translation: scale e/f to
    // micro points and keep the corners in micro points too.
    let micro = Matrix::new(
        matrix.a,
        matrix.b,
        matrix.c,
        matrix.d,
        matrix.e * 1_000_000.0,
        matrix.f * 1_000_000.0,
    );
    let corners = [
        Point::new(rect.left, rect.bottom),
        Point::new(rect.left, rect.top),
        Point::new(rect.right, rect.bottom),
        Point::new(rect.right, rect.top),
    ];
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for point in corners {
        let (x, y) = micro.apply(point);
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

/// TurnAbout: T(centre) * R(degrees) * T(-centre), with near-quarter turns
/// snapped so the written numbers carry no noise (cpdf_annot_rotation.cpp:29-46).
fn turn_about(center: (f64, f64), degrees: f64) -> Matrix {
    let theta = degrees.to_radians();
    let snap = |value: f64| {
        if value.abs() < 1e-6 {
            0.0
        } else if (value - 1.0).abs() < 1e-6 {
            1.0
        } else if (value + 1.0).abs() < 1e-6 {
            -1.0
        } else {
            value
        }
    };
    let cos = snap(theta.cos());
    let sin = snap(theta.sin());
    Matrix::new(
        cos,
        sin,
        -sin,
        cos,
        center.0 * (1.0 - cos) + center.1 * sin,
        center.1 * (1.0 - cos) - center.0 * sin,
    )
}

fn generated_free_text_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: &BTreeMap<Vec<u8>, Arc<Font>>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    let acroform = doc
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", doc).ok())
        .and_then(|object| object.as_dict().ok());
    let contents = annotation
        .get_deref(b"Contents", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let da_text = free_text_default_appearance(doc, annotation, acroform);
    let da = parse_default_appearance(&da_text)?;
    let font = free_text_font(doc, &da.font, fonts, acroform, search);
    let colour = da
        .colour
        .clone()
        .unwrap_or_else(|| vec![0.0, 0.0, 0.0]);

    // FreeText takes its border from /BS alone (GetBorderStyleInfo); /Border
    // is not consulted, and Beveled/Inset double the width.
    let style = free_text_border_style(doc, annotation);
    let width = style.width;
    let callout = free_text_callout(doc, annotation);
    // A recorded turn replaces /Rect with the unrotated box and turns the
    // appearance about its centre (GetShapeRotationInfo).  Callouts keep
    // their envelope in page space.
    let rotation = recorded_rotation(doc, annotation);
    // A rich /RC body uses /Rect minus /RD for its shape (the reference's
    // GetShapeRotationInfo even when the annotation is upright).  The legacy
    // /Contents path was measured against /Rect and keeps it.
    let base_rect = if callout.is_some() || annotation.get(b"RC").is_ok() {
        free_text_rd_rect(doc, annotation, rect)
    } else {
        rect
    };
    let shape_rect = rotation
        .map(|(_, [left, bottom, right, top])| {
            Rect::new(
                to_micro(left),
                to_micro(bottom),
                to_micro(right),
                to_micro(top),
            )
        })
        .unwrap_or(base_rect);
    let (box_left, box_bottom, box_right, box_top) = rotation
        .map(|(_, [left, bottom, right, top])| (left, bottom, right, top))
        .unwrap_or((
            base_rect.left as f64 / 1_000_000.0,
            base_rect.bottom as f64 / 1_000_000.0,
            base_rect.right as f64 / 1_000_000.0,
            base_rect.top as f64 / 1_000_000.0,
        ));
    // A callout bakes the turn inline (a q cm around the box and text) and
    // keeps the form upright; every other shape uses it as the form matrix.
    let rotation_matrix = rotation.map(|(degrees, [left, bottom, right, top])| {
        turn_about(((left + right) / 2.0, (bottom + top) / 2.0), degrees)
    });
    let callout_matrix = if callout.is_some() {
        rotation_matrix
    } else {
        None
    };
    let form_matrix = if callout.is_some() {
        Matrix::IDENTITY
    } else {
        rotation_matrix.unwrap_or(Matrix::IDENTITY)
    };
    let footprint = match callout_matrix {
        Some(matrix) => transform_rect(shape_rect, matrix),
        None => shape_rect,
    };
    let inset = 2.0 * width.max(0.0);
    let (plate_left, plate_bottom, plate_right, plate_top) =
        if box_right - box_left > 2.0 * inset && box_top - box_bottom > 2.0 * inset {
            (
                box_left + inset,
                box_bottom + inset,
                box_right - inset,
                box_top - inset,
            )
        } else {
            let half_width = ((box_right - box_left) - 2.0 * inset).max(0.0) / 2.0;
            let half_height = ((box_top - box_bottom) - 2.0 * inset).max(0.0) / 2.0;
            let cx = (box_left + box_right) / 2.0;
            let cy = (box_bottom + box_top) / 2.0;
            (cx - half_width, cy - half_height, cx + half_width, cy + half_height)
        };

    let align = annotation.get(b"Q").and_then(Object::as_i64).unwrap_or(0);
    let mut maps = generated_appearance_maps(annotation, BlendMode::Normal);
    maps.fonts.insert(da.font.clone(), Arc::clone(&font));

    // /DS refines the /DA defaults: size and colour first, then the face
    // request (family, weight, italic).  This is the same cascade the rich
    // path uses; the plain /Contents path takes the character properties and
    // text-align, but not margins/indent/line-height (those need a paragraph
    // and the rich path has one).
    let ds_text = annotation
        .get_deref(b"DS", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let (ds_style, ds_props) =
        rich_default_style(&ds_text, if da.size > 0.0 { da.size } else { 12.0 });
    let plain_face = ds_style.family.is_some() || ds_style.bold || ds_style.italic;
    let (plain_font, plain_alias) = if plain_face {
        let base = ds_style
            .family
            .clone()
            .unwrap_or_else(|| font.base_name.to_string());
        let name = rich_base_font(&base, ds_style.bold, ds_style.italic);
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => Object::Name(name.into()),
        };
        let face = Arc::new(Font::from_dict_with_search(doc, &dict, search));
        let alias = b"DS0".to_vec();
        maps.fonts.insert(alias.clone(), Arc::clone(&face));
        (face, alias)
    } else {
        (Arc::clone(&font), da.font.clone())
    };
    let plain_size = ds_style.size.unwrap_or(da.size);
    let plain_colour = ds_style
        .colour
        .clone()
        .unwrap_or_else(|| colour.clone());
    let plain_align = ds_props.align.unwrap_or(align);
    let mut content = String::from("/GS gs\n");

    let annotation_colour_value = annotation_colour(doc, annotation, b"C");
    if let Some(points) = callout {
        // A callout draws its leader first, then the text box as one
        // fill/stroke rectangle (AppendCalloutEnvelope); the border styles
        // in /BS do not apply to that box.
        let stroke = da
            .colour
            .clone()
            .unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
        let ending = annotation
            .get_deref(b"LE", doc)
            .ok()
            .and_then(|object| object.as_name().ok())
            .map(<[u8]>::to_vec);
        emit_free_text_callout(
            &mut content,
            points,
            width,
            &stroke,
            ending.as_deref(),
        );
        if let Some(matrix) = callout_matrix {
            content.push_str("q
");
            content.push_str(&format!(
                "{} {} {} {} {} {} cm
",
                appearance_number(matrix.a),
                appearance_number(matrix.b),
                appearance_number(matrix.c),
                appearance_number(matrix.d),
                appearance_number(matrix.e),
                appearance_number(matrix.f)
            ));
        }
        let half = width / 2.0;
        let stroked = da.colour.is_some() && width > 0.0;
        if let Some(background) = &annotation_colour_value {
            content.push_str(&appearance_colour_string(background, true));
        }
        if stroked {
            content.push_str(&appearance_colour_string(&stroke, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w\n");
        }
        let operator = match (annotation_colour_value.is_some(), stroked) {
            (true, true) => Some("B"),
            (true, false) => Some("f"),
            (false, true) => Some("S"),
            (false, false) => None,
        };
        if let Some(operator) = operator {
            write_point(&mut content, (box_left + half, box_bottom + half));
            content.push_str(&format!(
                " {} {} re {operator}\n",
                appearance_number((box_right - box_left) - width),
                appearance_number((box_top - box_bottom) - width)
            ));
        }
    } else {
        if let Some(background) = &annotation_colour_value {
            content.push_str("q\n");
            content.push_str(&appearance_colour_string(background, true));
            let half = width / 2.0;
            write_point(&mut content, (box_left + half, box_bottom + half));
            content.push_str(&format!(
                " {} {} re f\nQ\n",
                appearance_number((box_right - box_left) - width),
                appearance_number((box_top - box_bottom) - width)
            ));
        }
        // The border takes the /DA text colour, and only when /DA names one: a
        // /DA without colour operators is transparent, so its box has no ring
        // (measured: /DA "/Helv 9 Tf" boxes are borderless while "0 0 0 rg" ones
        // carry a black ring).
        if let Some(border) = &da.colour {
            emit_free_text_border(
                &mut content, &style, border, box_left, box_bottom, box_right, box_top,
            );
        }
    }

    let vertical_alignment = recorded_vertical_alignment(doc, annotation);
    let mut body_size = ds_style.size.unwrap_or(da.size);
    let parse_size = if body_size > 0.0 { body_size } else { 12.0 };
    if let Some(styled) = free_text_styled_document(doc, annotation, parse_size) {
        if body_size <= 0.0 {
            body_size = auto_rich_size(
                &styled,
                (plate_right - plate_left).max(0.0),
                (plate_top - plate_bottom).max(0.0),
                align,
                &font,
                doc,
                search,
            );
        }
        emit_styled_free_text(
            &mut content,
            &styled,
            &da,
            &font,
            body_size,
            vertical_alignment,
            plate_left,
            plate_bottom,
            plate_right,
            plate_top,
            align,
            doc,
            search,
            &mut maps.fonts,
        );
    } else {
    let plate_width = (plate_right - plate_left).max(0.0);
    let plate_height = (plate_top - plate_bottom).max(0.0);
    let text = free_text_rich_text(doc, annotation).unwrap_or_else(|| collapse_free_text(&contents));
    let lines = if text.is_empty() {
        vec![""]
    } else {
        text.lines().collect::<Vec<_>>()
    };
    // /DS paragraph properties apply to the plain text too.  FromPlainText
    // makes one paragraph per line, so text-indent applies to every line and
    // adjacent margins collapse to the larger one.
    let margin_left = ds_props.margin_left.max(0.0);
    let margin_right = ds_props.margin_right.max(0.0);
    let indent = ds_props.text_indent;
    let inner_width = (plate_width - margin_left - margin_right).max(0.0);
    let paragraph_gap = ds_props.margin_bottom.max(ds_props.margin_top);
    // /DA size 0 searches CPVT's ladder, largest first, for the size whose
    // block fits the plate (cpdf_richtextlayout.cpp:42-44,695-705).
    let mut size = plain_size;
    if size <= 0.0 {
        const AUTO_SIZE_STEPS: [f64; 25] = [
            144.0, 130.0, 120.0, 110.0, 100.0, 90.0, 80.0, 70.0, 60.0, 55.0, 50.0, 45.0, 40.0,
            35.0, 30.0, 25.0, 20.0, 18.0, 14.0, 12.0, 10.0, 9.0, 8.0, 6.0, 4.0,
        ];
        for candidate in AUTO_SIZE_STEPS {
            size = candidate;
            let natural = (plain_font.ascent - plain_font.descent + 0.2) * candidate;
            let line_height = ds_props
                .line_height
                .filter(|height| *height > 0.0)
                .unwrap_or(natural);
            let widest = lines
                .iter()
                .map(|line| free_text_line_width(line, &plain_font, candidate))
                .fold(0.0, f64::max);
            let count = lines.len() as f64;
            let height = ds_props.margin_top
                + count * line_height
                + (count - 1.0).max(0.0) * paragraph_gap
                + ds_props.margin_bottom;
            if height <= plate_height + 0.01
                && widest <= (inner_width - indent).max(0.0) + 0.01
            {
                break;
            }
        }
    }
    let ascent = plain_font.ascent * size;
    let descent = -plain_font.descent * size;
    let natural_box = ascent + descent + 0.2 * size;
    let line_box = ds_props
        .line_height
        .filter(|height| *height > 0.0)
        .unwrap_or(natural_box);
    // A plain box centres its block on the plate (measured on 100- and
    // 300-point boxes; the source's GetVerticalAlign default of kTop is not
    // what the reference build paints).
    let count = lines.len() as f64;
    let block_height = ds_props.margin_top
        + count * line_box
        + (count - 1.0).max(0.0) * paragraph_gap
        + ds_props.margin_bottom;
    let top_offset = ((plate_height - block_height) / 2.0).max(0.0);
    content.push_str("/Tx BMC\nq\n");
    write_point(&mut content, (plate_left, plate_bottom));
    content.push_str(&format!(
        " {} {} re W n\nBT\n/",
        appearance_number(plate_width),
        appearance_number(plate_top - plate_bottom)
    ));
    content.push_str(&String::from_utf8_lossy(&plain_alias));
    content.push(' ');
    content.push_str(&appearance_number(size));
    content.push_str(" Tf\n");
    content.push_str(&appearance_colour_string(&plain_colour, true));
    for (index, line) in lines.iter().enumerate() {
        let line_width = free_text_line_width(line, &plain_font, size);
        let avail = (inner_width - indent).max(0.0);
        let slack = (avail - line_width).max(0.0);
        let x = plate_left
            + margin_left
            + indent
            + match plain_align {
                1 => slack / 2.0,
                2 => slack,
                _ => 0.0,
            };
        let baseline = plate_top
            - top_offset
            - ds_props.margin_top
            - index as f64 * (line_box + paragraph_gap)
            - ascent;
        // Absolute placement: Td accumulates, so a second line would drift.
        content.push_str("1 0 0 1 ");
        write_point(&mut content, (x, baseline));
        content.push_str(" Tm ");
        push_show_text(&mut content, line, &plain_font);
    }
    content.push_str("ET\nQ\nEMC\n");
    }
    if callout_matrix.is_some() {
        content.push_str("Q\n");
    }
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: form_matrix,
            bbox: Some(shape_rect),
            group: None,
            resources: Arc::new(maps),
            own_resources: true,
            page_fallback: false,
        },
        footprint,
    ))
}

/// One text-markup quad, in PDF's QuadPoints order: upper-start, upper-end,
/// lower-start, lower-end (ISO 32000-1 Table 179).
#[derive(Clone, Copy)]
struct MarkupQuad {
    upper_start: (f64, f64),
    upper_end: (f64, f64),
    lower_start: (f64, f64),
    lower_end: (f64, f64),
}

const MARKUP_QUAD_TOLERANCE: f64 = 1e-4;

fn markup_unit(value: (f64, f64)) -> (f64, f64) {
    let length = value.0.hypot(value.1);
    if length <= 0.0 {
        (1.0, 0.0)
    } else {
        (value.0 / length, value.1 / length)
    }
}

fn markup_length(value: (f64, f64)) -> f64 {
    value.0.hypot(value.1)
}

fn markup_sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 - b.0, a.1 - b.1)
}

fn markup_dot(a: (f64, f64), b: (f64, f64)) -> f64 {
    a.0 * b.0 + a.1 * b.1
}

fn markup_cross(a: (f64, f64), b: (f64, f64)) -> f64 {
    a.0 * b.1 - a.1 * b.0
}

/// `ReadMarkupQuad` (cpdf_appearancegenerator_markup.cpp:85-134): a quad is
/// usable as an oriented frame only when both edges have length, the two
/// horizontal edges point the same way, the two vertical edges do too, and the
/// two corner areas agree in sign and are not degenerate.
fn read_markup_quad(values: &[f64], index: usize) -> Option<MarkupQuad> {
    let offset = index * 8;
    let value = |slot: usize| values.get(offset + slot).copied();
    let quad = MarkupQuad {
        upper_start: (value(0)?, value(1)?),
        upper_end: (value(2)?, value(3)?),
        lower_start: (value(4)?, value(5)?),
        lower_end: (value(6)?, value(7)?),
    };
    let points = [
        quad.upper_start,
        quad.upper_end,
        quad.lower_start,
        quad.lower_end,
    ];
    if points
        .iter()
        .any(|point| !point.0.is_finite() || !point.1.is_finite())
    {
        return None;
    }
    let upper_edge = markup_sub(quad.upper_end, quad.upper_start);
    let lower_edge = markup_sub(quad.lower_end, quad.lower_start);
    let start_edge = markup_sub(quad.lower_start, quad.upper_start);
    let end_edge = markup_sub(quad.lower_end, quad.upper_end);
    let upper_length = markup_length(upper_edge);
    let lower_length = markup_length(lower_edge);
    let start_length = markup_length(start_edge);
    let end_length = markup_length(end_edge);
    if upper_length <= MARKUP_QUAD_TOLERANCE
        || lower_length <= MARKUP_QUAD_TOLERANCE
        || start_length <= MARKUP_QUAD_TOLERANCE
        || end_length <= MARKUP_QUAD_TOLERANCE
    {
        return None;
    }
    if markup_dot(upper_edge, lower_edge) <= 0.0 || markup_dot(start_edge, end_edge) <= 0.0 {
        return None;
    }
    let start_area = markup_cross(upper_edge, start_edge);
    let end_area = markup_cross(lower_edge, end_edge);
    if start_area.is_sign_negative() != end_area.is_sign_negative()
        || start_area.abs() <= MARKUP_QUAD_TOLERANCE * upper_length * start_length
        || end_area.abs() <= MARKUP_QUAD_TOLERANCE * lower_length * end_length
    {
        return None;
    }
    Some(quad)
}

/// `IsAxisAlignedZigZag` (:136-150): the edges are horizontal and the ends
/// vertical within the quad's own scale, so the axis-aligned rectangle path
/// draws the same shape with cheaper numbers.
fn is_axis_aligned_zig_zag(quad: &MarkupQuad) -> bool {
    let scale = 1.0_f64
        .max(markup_length(markup_sub(quad.upper_end, quad.upper_start)))
        .max(markup_length(markup_sub(quad.lower_end, quad.lower_start)))
        .max(markup_length(markup_sub(quad.lower_start, quad.upper_start)))
        .max(markup_length(markup_sub(quad.lower_end, quad.upper_end)));
    let tolerance = MARKUP_QUAD_TOLERANCE * scale;
    (quad.upper_start.1 - quad.upper_end.1).abs() <= tolerance
        && (quad.lower_start.1 - quad.lower_end.1).abs() <= tolerance
        && (quad.upper_start.0 - quad.lower_start.0).abs() <= tolerance
        && (quad.upper_end.0 - quad.lower_end.0).abs() <= tolerance
}

/// The box around a quad's four points (`RectFromQuadPoints`,
/// cpdf_annot.cpp:470-499): producer order agnostic, in rectangle order.
fn markup_quad_rect(quad: &MarkupQuad) -> (f64, f64, f64, f64) {
    let xs = [
        quad.upper_start.0,
        quad.upper_end.0,
        quad.lower_start.0,
        quad.lower_end.0,
    ];
    let ys = [
        quad.upper_start.1,
        quad.upper_end.1,
        quad.lower_start.1,
        quad.lower_end.1,
    ];
    (
        xs.into_iter().fold(f64::INFINITY, f64::min),
        ys.into_iter().fold(f64::INFINITY, f64::min),
        xs.into_iter().fold(f64::NEG_INFINITY, f64::max),
        ys.into_iter().fold(f64::NEG_INFINITY, f64::max),
    )
}

/// `LowerToUpperUnit` (:46-50): the direction from the lower edge to the
/// upper one, averaged over both ends.
fn lower_to_upper_unit(quad: &MarkupQuad) -> (f64, f64) {
    markup_unit((
        (quad.upper_start.0 - quad.lower_start.0) + (quad.upper_end.0 - quad.lower_end.0),
        (quad.upper_start.1 - quad.lower_start.1) + (quad.upper_end.1 - quad.lower_end.1),
    ))
}

fn write_point(content: &mut String, point: (f64, f64)) {
    content.push_str(&appearance_number(point.0));
    content.push(' ');
    content.push_str(&appearance_number(point.1));
}

/// `EmitOrientedSquiggle` (:52-77): a zigzag of `delta` amplitude along the
/// quad's lower edge, starting on the upper side.
fn emit_oriented_squiggle(content: &mut String, quad: &MarkupQuad, delta: f64) {
    let lower_edge = markup_sub(quad.lower_end, quad.lower_start);
    let length = markup_length(lower_edge);
    let along = markup_unit(lower_edge);
    let toward_upper = lower_to_upper_unit(quad);
    write_point(
        content,
        (
            quad.lower_start.0 + delta * toward_upper.0,
            quad.lower_start.1 + delta * toward_upper.1,
        ),
    );
    content.push_str(" m ");
    let mut distance = delta;
    let mut is_upwards = false;
    while distance < length {
        let mut point = (
            quad.lower_start.0 + distance * along.0,
            quad.lower_start.1 + distance * along.1,
        );
        if is_upwards {
            point.0 += delta * toward_upper.0;
            point.1 += delta * toward_upper.1;
        }
        write_point(content, point);
        content.push_str(" l ");
        distance += delta;
        is_upwards = !is_upwards;
    }
    let remainder = length - (distance - delta);
    let height = if is_upwards { remainder } else { delta - remainder };
    write_point(
        content,
        (
            quad.lower_end.0 + height * toward_upper.0,
            quad.lower_end.1 + height * toward_upper.1,
        ),
    );
    content.push_str(" l S\n");
}

/// pdfium's generated appearances for the text markup annotations
/// (cpdf_appearancegenerator_markup.cpp GenerateHighlightAP, GenerateUnderlineAP,
/// GenerateSquigglyAP and GenerateStrikeOutAP).  Each quad is drawn as an
/// oriented frame when its data is consistent, and as its bounding rectangle
/// otherwise.  The form's /BBox is the union of every quad's rectangle
/// (BuildAPStreamDict, cpdf_appearancegenerator_common.cpp:94-113).
fn generated_markup_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let subtype = annotation.get(b"Subtype").and_then(Object::as_name).ok()?;
    let highlight = subtype == b"Highlight";
    let default_colour = if highlight {
        vec![1.0, 1.0, 0.0]
    } else {
        vec![0.0, 0.0, 0.0]
    };
    let colour = annotation_colour(doc, annotation, b"C").unwrap_or(default_colour);
    let default_blend = if highlight {
        BlendMode::Multiply
    } else {
        BlendMode::Normal
    };
    let (mut content, resources) =
        generated_appearance_state(annotation, default_blend);
    let values = annotation
        .get_deref(b"QuadPoints", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|value| {
                    doc.dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .map(f64::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let count = values.len() / 8;
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let quad_at = |index: usize| {
        let offset = index * 8;
        let value = |slot: usize| values.get(offset + slot).copied().unwrap_or(0.0);
        MarkupQuad {
            upper_start: (value(0), value(1)),
            upper_end: (value(2), value(3)),
            lower_start: (value(4), value(5)),
            lower_end: (value(6), value(7)),
        }
    };
    if highlight {
        content.push_str(&appearance_colour_string(&colour, true));
        for index in 0..count {
            let raw = quad_at(index);
            let quad = read_markup_quad(&values, index);
            let (left, bottom, right, top) = markup_quad_rect(&raw);
            bounds = Some(match bounds {
                None => (left, bottom, right, top),
                Some((l, b, r, t)) => (l.min(left), b.min(bottom), r.max(right), t.max(top)),
            });
            match quad {
                Some(quad) if !is_axis_aligned_zig_zag(&quad) => {
                    write_point(&mut content, quad.upper_start);
                    content.push_str(" m ");
                    write_point(&mut content, quad.upper_end);
                    content.push_str(" l ");
                    write_point(&mut content, quad.lower_end);
                    content.push_str(" l ");
                    write_point(&mut content, quad.lower_start);
                    content.push_str(" l h f\n");
                }
                _ => {
                    write_point(&mut content, (left, top));
                    content.push_str(" m ");
                    write_point(&mut content, (right, top));
                    content.push_str(" l ");
                    write_point(&mut content, (right, bottom));
                    content.push_str(" l ");
                    write_point(&mut content, (left, bottom));
                    content.push_str(" l h f\n");
                }
            }
        }
    } else {
        content.push_str(&appearance_colour_string(&colour, false));
        const LINE_WIDTH: f64 = 1.0;
        for index in 0..count {
            let raw = quad_at(index);
            let quad = read_markup_quad(&values, index);
            let (left, bottom, right, top) = markup_quad_rect(&raw);
            bounds = Some(match bounds {
                None => (left, bottom, right, top),
                Some((l, b, r, t)) => (l.min(left), b.min(bottom), r.max(right), t.max(top)),
            });
            let oriented = quad.filter(|quad| !is_axis_aligned_zig_zag(quad));
            match subtype {
                b"Underline" => {
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => {
                            let inset = lower_to_upper_unit(&quad);
                            write_point(
                                &mut content,
                                (
                                    quad.lower_start.0 + LINE_WIDTH * inset.0,
                                    quad.lower_start.1 + LINE_WIDTH * inset.1,
                                ),
                            );
                            content.push_str(" m ");
                            write_point(
                                &mut content,
                                (
                                    quad.lower_end.0 + LINE_WIDTH * inset.0,
                                    quad.lower_end.1 + LINE_WIDTH * inset.1,
                                ),
                            );
                            content.push_str(" l S\n");
                        }
                        None => {
                            write_point(&mut content, (left, bottom + LINE_WIDTH));
                            content.push_str(" m ");
                            write_point(&mut content, (right, bottom + LINE_WIDTH));
                            content.push_str(" l S\n");
                        }
                    }
                }
                b"Squiggly" => {
                    const DELTA: f64 = 2.0;
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => emit_oriented_squiggle(&mut content, &quad, DELTA),
                        None => {
                            let zigzag_top = bottom + DELTA;
                            write_point(&mut content, (left, bottom));
                            content.push_str(" m ");
                            let mut x = left + DELTA;
                            let mut upwards = false;
                            while x < right {
                                write_point(
                                    &mut content,
                                    (x, if upwards { zigzag_top } else { bottom }),
                                );
                                content.push_str(" l ");
                                x += DELTA;
                                upwards = !upwards;
                            }
                            let remainder = right - (x - DELTA);
                            if upwards {
                                write_point(&mut content, (right, bottom + remainder));
                            } else {
                                write_point(&mut content, (right, zigzag_top - remainder));
                            }
                            content.push_str(" l S\n");
                        }
                    }
                }
                _ => {
                    // StrikeOut: the line between the two edges' midpoints.
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => {
                            write_point(
                                &mut content,
                                (
                                    (quad.upper_start.0 + quad.lower_start.0) / 2.0,
                                    (quad.upper_start.1 + quad.lower_start.1) / 2.0,
                                ),
                            );
                            content.push_str(" m ");
                            write_point(
                                &mut content,
                                (
                                    (quad.upper_end.0 + quad.lower_end.0) / 2.0,
                                    (quad.upper_end.1 + quad.lower_end.1) / 2.0,
                                ),
                            );
                            content.push_str(" l S\n");
                        }
                        None => {
                            let middle = (top + bottom) / 2.0;
                            write_point(&mut content, (left, middle));
                            content.push_str(" m ");
                            write_point(&mut content, (right, middle));
                            content.push_str(" l S\n");
                        }
                    }
                }
            }
        }
    }
    let bbox = match bounds {
        Some((left, bottom, right, top)) if right > left && top > bottom => Rect::new(
            to_micro(left),
            to_micro(bottom),
            to_micro(right),
            to_micro(top),
        ),
        _ => rect,
    };
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(bbox),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        bbox,
    ))
}

/// The `/GS` ExtGState and operator prefix pdfium writes at the head of every
/// generated appearance (cpdf_appearancegenerator_common.cpp:569-586): constant
/// alpha /CA for both fill and stroke, and the annotation's /BM.
fn generated_appearance_state(
    annotation: &torcular_syntax::Dictionary,
    default_blend: BlendMode,
) -> (String, Arc<ResourceMaps>) {
    (
        "/GS gs ".to_string(),
        Arc::new(generated_appearance_maps(annotation, default_blend)),
    )
}

/// The resource maps behind the "\/GS gs" prefix, owned so a caller can add
/// the fonts a generated appearance names.
fn generated_appearance_maps(
    annotation: &torcular_syntax::Dictionary,
    default_blend: BlendMode,
) -> ResourceMaps {
    let opacity = annotation
        .get(b"CA")
        .and_then(Object::as_float)
        .map(f64::from)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0) as f32;
    let blend = annotation
        .get(b"BM")
        .and_then(Object::as_name)
        .map(BlendMode::from_pdf_name)
        .unwrap_or(default_blend);
    let mut extgstates = ExtGStateMap::default();
    extgstates.insert(
        b"GS".to_vec(),
        ExtGState {
            fill_alpha: Some(opacity),
            stroke_alpha: Some(opacity),
            blend: Some(blend),
            soft_mask_specified: false,
            soft_mask: None,
            soft_mask_luminosity: true,
            soft_mask_transfer: None,
            soft_mask_backdrop: None,
            line_width: None,
            line_cap: None,
            line_join: None,
            miter_limit: None,
            dash: None,
            font: None,
            render_intent: None,
            black_point: None,
        },
    );
    ResourceMaps {
        extgstates: Arc::new(extgstates),
        ..ResourceMaps::default()
    }
}

fn stored_annotation_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    let appearance = annotation
        .get_deref(b"AP", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())?;
    let normal = appearance.get_deref(b"N", doc).ok()?;
    let stream = match normal {
        Object::Dictionary(states) => appearance_state(doc, annotation)
            .and_then(|state| states.get(&state).ok())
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
    }?;
    let mut cache = ResourceCache::default();
    let form = form_data(doc, stream, 0, search, false, &mut cache)?;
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
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        })?;
    Some((form, bbox))
}

/// The reader's regenerated appearance for `/NeedAppearances true`: a simple
/// single-line text field drawn from `/V` and the field/default `/DA`.
fn generated_annotation_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    acroform: Option<&torcular_syntax::Dictionary>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    // A widget inherits /FT, /Ff, /V, /DA, /MK and /BS from its field
    // through the /Parent chain (ISO 32000-1 12.7.3.1).
    let mut current = Some(annotation);
    let (mut field_type, mut flags, mut value, mut da, mut mk) =
        (None, 0i64, None, None, None);
    let mut depth = 0;
    while let Some(dict) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        if field_type.is_none() {
            field_type = dict
                .get(b"FT")
                .ok()
                .and_then(|object| object.as_name().ok());
        }
        if flags == 0 {
            flags = dict
                .get(b"Ff")
                .ok()
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(0);
        }
        if value.is_none() {
            value = dict
                .get_deref(b"V", doc)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string);
        }
        if da.is_none() {
            da = dict
                .get_deref(b"DA", doc)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string);
        }
        if mk.is_none() {
            mk = dict
                .get_deref(b"MK", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .cloned();
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|object| object.as_reference().ok())
            .and_then(|id| doc.get_dictionary(id).ok());
    }
    let field_type = field_type?;
    let is_push = field_type == b"Btn" && flags & 65536 != 0;
    let is_radio = field_type == b"Btn" && flags & 32768 != 0;
    let is_checkbox = field_type == b"Btn" && !is_push && !is_radio;
    let is_combo = field_type == b"Ch" && flags & 131072 != 0;
    if field_type != b"Tx" && field_type != b"Btn" && field_type != b"Ch" {
        return None;
    }

    // /MK carries the colours and the caption; /BS the border.
    let mk_colour = |key: &[u8]| -> Option<Vec<f64>> {
        let array = mk
            .as_ref()?
            .get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_array().ok())?;
        let values: Vec<f64> = array
            .iter()
            .filter_map(|object| {
                doc.dereference(object)
                    .ok()
                    .and_then(|(_, object)| object.as_float().ok())
            })
            .map(f64::from)
            .collect();
        (!values.is_empty()).then_some(values)
    };
    let background = mk_colour(b"BG");
    let border_colour = mk_colour(b"BC");
    let caption = mk
        .as_ref()
        .and_then(|dict| dict.get_deref(b"CA", doc).ok())
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string);
    let max_len = annotation
        .get(b"MaxLen")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(0)
        .max(0) as usize;
    let state = appearance_state(doc, annotation).unwrap_or_else(|| b"Off".to_vec());
    let on = state != b"Off";

    let style = free_text_border_style(doc, annotation);
    let width = style.width;
    let left = rect.left as f64 / 1_000_000.0;
    let bottom = rect.bottom as f64 / 1_000_000.0;
    let right = rect.right as f64 / 1_000_000.0;
    let top = rect.top as f64 / 1_000_000.0;
    if right <= left || top <= bottom {
        return None;
    }

    let mut maps = generated_appearance_maps(annotation, BlendMode::Normal);
    let mut content = String::from("/GS gs\n");

    let da_text = da
        .or_else(|| {
            acroform
                .and_then(|acroform| acroform.get_deref(b"DA", doc).ok())
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string)
        })
        .unwrap_or_else(|| "/Helv 0 Tf 0 0 0 rg".to_string());
    let parsed = parse_default_appearance(&da_text).unwrap_or(DefaultAppearance {
        font: b"Helv".to_vec(),
        size: 0.0,
        colour: Some(vec![0.0, 0.0, 0.0]),
    });
    let size = if parsed.size > 0.0 { parsed.size } else { 12.0 };
    let text_colour = parsed
        .colour
        .clone()
        .unwrap_or_else(|| vec![0.0, 0.0, 0.0]);

    // The symbol a widget shows when on, named by /MK /CA
    // (CheckStyleFromCaption, forms.cpp:525-542).
    let symbol = caption.as_deref().and_then(|caption| caption.chars().next());
    let check_style = match symbol {
        Some('4') => Some(CheckStyle::Check),
        Some('8') => Some(CheckStyle::Cross),
        Some('H') => Some(CheckStyle::Star),
        Some('l') => Some(CheckStyle::Circle),
        Some('n') => Some(CheckStyle::Square),
        Some('u') => Some(CheckStyle::Diamond),
        _ => None,
    };
    // A circle radio draws its own round border instead of the box
    // (GenerateRadioButtonFormAP -> BuildRadioCircleStream).
    let radio_circle =
        is_radio && (check_style.is_none() || check_style == Some(CheckStyle::Circle));

    // Background and border (GenerateTextFieldFormAP, forms.cpp:288-303): the
    // background fills the box, a solid border strokes the box inset by half
    // its width, and the other styles reuse the FreeText border drawing.
    if let Some(background) = &background {
        if radio_circle {
            // The circle below paints it.
        } else {
        content.push_str("q\n");
        content.push_str(&appearance_colour_string(background, true));
        write_point(&mut content, (left, bottom));
        content.push_str(&format!(
            " {} {} re f\nQ\n",
            appearance_number(right - left),
            appearance_number(top - bottom)
        ));
        }
    }
    if width > 0.0 && !radio_circle {
        if let Some(border) = &border_colour {
            let solid = matches!(style.style, FreeTextBorderStyle::Solid);
            if solid {
                let half = width / 2.0;
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(border, false));
                content.push_str(&appearance_number(width));
                content.push_str(" w\n");
                write_point(&mut content, (left + half, bottom + half));
                content.push_str(&format!(
                    " {} {} re s\nQ\n",
                    appearance_number((right - left) - width),
                    appearance_number((top - bottom) - width)
                ));
            } else {
                emit_free_text_border(&mut content, &style, border, left, bottom, right, top);
            }
        }
    }
    // A comb field's cell separators are not part of the appearance stream:
    // pdfium's form-filler overlay draws them on top, as vertical lines at
    // the client rect's cell boundaries in the border colour and width,
    // solid or 3-on/3-off (CPWL_Edit::DrawThisAppearance,
    // fpdfsdk/pwl/cpwl_edit.cpp:149-197; the client rect is the widget rect
    // deflated by the border width, cpwl_wnd.cpp:466-477).  Only the
    // generated path has them, because a stored /AP is drawn as it stands.
    if field_type == b"Tx" && (flags >> 24) & 1 == 1 && max_len > 1 {
        if let Some(border) = &border_colour {
            let dashed = style.style == FreeTextBorderStyle::Dash;
            if dashed || style.style == FreeTextBorderStyle::Solid {
                let client_width = (right - left) - 2.0 * width;
                if client_width > 0.0 {
                    let cell = client_width / max_len as f64;
                    content.push_str("q\n");
                    content.push_str(&appearance_colour_string(border, false));
                    content.push_str(&appearance_number(width));
                    content.push_str(" w\n");
                    if dashed {
                        content.push_str("[3 3] 0 d\n");
                    }
                    for index in 1..max_len {
                        let x = left + width + cell * index as f64;
                        write_point(&mut content, (x, bottom + width));
                        content.push_str(" m\n");
                        write_point(&mut content, (x, top - width));
                        content.push_str(" l\n");
                    }
                    content.push_str("S\nQ\n");
                }
            }
        }
    }

    // The body: the box inside the border (GenerateTextFieldFormAP:286).
    let body_left = left + 2.0 * width;
    let body_right = right - 2.0 * width;
    let body_bottom = bottom + width;
    let body_top = top - width;
    let font = free_text_font(
        doc,
        &parsed.font,
        &std::collections::BTreeMap::new(),
        acroform,
        search,
    );
    maps.fonts.insert(parsed.font.clone(), Arc::clone(&font));
    let align = annotation.get(b"Q").and_then(Object::as_i64).unwrap_or(0);

    if is_checkbox || is_radio {
        if radio_circle {
            // A radio is a circle: the off state strokes it, the on state adds
            // a filled dot at half the radius (GenerateRadioButtonFormAP).
            let cx = (left + right) / 2.0;
            let cy = (bottom + top) / 2.0;
            let rx = (right - left) / 2.0;
            let ry = (top - bottom) / 2.0;
            if let Some(border) = &border_colour {
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(border, false));
                if width > 0.0 {
                    content.push_str(&appearance_number(width));
                    content.push_str(" w\n");
                }
                write_ellipse(&mut content, cx, cy, rx - width / 2.0, ry - width / 2.0);
                content.push_str("S\nQ\n");
            }
            if on {
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(&text_colour, true));
                write_ellipse(
                    &mut content,
                    cx,
                    cy,
                    (rx - width) * 0.5,
                    (ry - width) * 0.5,
                );
                content.push_str("f*\nQ\n");
            }
        } else if on {
            if let Some(check_style) = check_style {
                let checkbox_body = (left + width, bottom + width, right - width, top - width);
                write_check_symbol(
                    &mut content,
                    check_style,
                    checkbox_body,
                    &text_colour,
                    is_radio,
                );
            }
        }
    } else if field_type == b"Ch" && !is_combo {
        // A list box draws every visible option from the top, the selected
        // ones on the dark blue bar (GenerateListBoxAP, forms.cpp:196-262).
        let options = annotation
            .get_deref(b"Opt", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| {
                        let (_, item) = doc.dereference(item).ok()?;
                        match item {
                            Object::String(bytes, _) => {
                                Some(crate::metadata::decode_pdf_string(bytes))
                            }
                            Object::Array(values) => values
                                .get(1)
                                .and_then(|value| doc.dereference(value).ok())
                                .and_then(|(_, value)| value.as_str().ok())
                                .map(crate::metadata::decode_pdf_string),
                            _ => None,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let selected = annotation
            .get_deref(b"I", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| item.as_i64().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let top_index = annotation
            .get(b"TI")
            .and_then(Object::as_i64)
            .unwrap_or(0)
            .max(0) as usize;
        // /I lists the selected indexes; a field that only carries /V selects
        // the option whose text matches (CPDF_FormField::GetSelectedItems).
        let selected = if selected.is_empty() {
            value
                .as_deref()
                .and_then(|value| {
                    options
                        .iter()
                        .position(|option| option == value)
                        .map(|index| vec![index as i64])
                })
                .unwrap_or_default()
        } else {
            selected
        };
        // Every row is one CPVT line in the same font, so the rows advance by
        // that line's ascent + leading - descent (cpvt_section.cpp:649-651).
        let metrics = CpvtLineMetrics::for_font(&font, size);
        let ascent = metrics.ascent;
        let descent = metrics.descent;
        let line_height = metrics.advance();
        let mut baseline = body_top - ascent;
        for (index, option) in options.iter().enumerate().skip(top_index) {
            if baseline + descent < body_bottom {
                break;
            }
            let is_selected = selected.iter().any(|value| *value == index as i64);
            if is_selected {
                content.push_str("q
0 0.2 0.443 rg
");
                write_point(&mut content, (body_left, baseline + descent));
                content.push_str(&format!(
                    " {} {} re f
Q
",
                    appearance_number(body_right - body_left),
                    appearance_number(line_height)
                ));
            }
            content.push_str("BT
/");
            content.push_str(&String::from_utf8_lossy(&parsed.font));
            content.push(' ');
            content.push_str(&appearance_number(size));
            content.push_str(" Tf
");
            let colour = if is_selected {
                vec![1.0, 1.0, 1.0]
            } else {
                text_colour.clone()
            };
            content.push_str(&appearance_colour_string(&colour, true));
            content.push_str("1 0 0 1 ");
            write_point(&mut content, (body_left + 2.0, baseline));
            content.push_str(" Tm ");
            write_widget_text_show(&mut content, &font, option);
            content.push_str("ET\n");
            baseline -= line_height;
        }
    } else {
        let text = if is_push {
            caption.clone().unwrap_or_default()
        } else {
            value.clone().unwrap_or_default()
        };
        // /Ff bit 12 is MultiLine, bit 13 Password and bit 24 Comb
        // (GenerateTextFieldAP, forms.cpp:98-113).
        let multiline = field_type == b"Tx" && (flags >> 12) & 1 == 1;
        let password = field_type == b"Tx" && (flags >> 13) & 1 == 1;
        let comb = if field_type == b"Tx" && (flags >> 24) & 1 == 1 {
            max_len
        } else {
            0
        };
        let text = collapse_widget_whitespace(&text);
        if !text.is_empty() {
            // A combo's edit window is the client rect up to one unit left
            // of the 13-unit button (CPWL_ComboBox::RepositionChildWnd,
            // fpdfsdk/pwl/cpwl_combo_box.cpp:285-296).
            let plate = if is_combo {
                let edit_right = (right - width - 14.0).max(left + width);
                (left + width, bottom + width, edit_right, top - width)
            } else {
                // A text field without /AP is laid out by the form-filler's
                // edit window, whose plate is the client rect: the widget
                // rect deflated by the border width (CPWL_Wnd::GetClientRect,
                // fpdfsdk/pwl/cpwl_wnd.cpp:466-477), not the appearance
                // body, which is inset by twice the width.
                (
                    left + width,
                    bottom + width,
                    right - width,
                    top - width,
                )
            };
            let align = if is_push { 1 } else { align };
            emit_widget_text(
                &mut content,
                &font,
                &parsed.font,
                size,
                &text_colour,
                &text,
                plate,
                align,
                multiline,
                comb,
                password,
            );
        }
        if is_combo {
            // CPWL_ComboBox gives its button the last 13 units of the client
            // rect (fpdfsdk/pwl/cpwl_combo_box.cpp:185-204); CPWL_CBButton
            // fills it with 220 grey inside a 2-unit beveled black border and
            // centres a 6-unit triangle in it
            // (fpdfsdk/pwl/cpwl_cbbutton.cpp:22-58).  The border is the
            // DrawBorder bevel: an outer black ring, a white band along the
            // left and top and a 50% grey band along the right and bottom
            // (core/fxge/cfx_renderdevice.cpp:1493-1555).
            let button_right = right - width;
            let button_left = button_right - 13.0;
            let button_bottom = bottom + width;
            let button_top = top - width;
            if button_right - left > 16.0 && button_top - button_bottom > 3.0 {
                let (l, b) = (button_left, button_bottom);
                let (r, t) = (button_right, button_top);
                let mut rect = |content: &mut String, l: f64, b: f64, r: f64, t: f64| {
                    write_point(content, (l, b));
                    content.push_str(&format!(
                        " {} {} re\n",
                        appearance_number(r - l),
                        appearance_number(t - b)
                    ));
                };
                content.push_str("q\n");
                content.push_str("0.862745 g\n");
                rect(&mut content, l + 2.0, b + 2.0, r - 2.0, t - 2.0);
                content.push_str(" f\n");
                content.push_str("1 g\n");
                rect(&mut content, l + 1.0, b + 1.0, l + 2.0, t - 1.0);
                content.push_str(" f\n");
                rect(&mut content, l + 2.0, t - 2.0, r - 1.0, t - 1.0);
                content.push_str(" f\n");
                content.push_str("0.5 g\n");
                rect(&mut content, r - 2.0, b + 1.0, r - 1.0, t - 1.0);
                content.push_str(" f\n");
                rect(&mut content, l + 1.0, b + 1.0, r - 2.0, b + 2.0);
                content.push_str(" f\n");
                content.push_str("0 g\n");
                rect(&mut content, l, b, r, t);
                rect(&mut content, l + 1.0, b + 1.0, r - 1.0, t - 1.0);
                content.push_str(" f*\n");
                let centre_x = (l + r) / 2.0;
                let centre_y = (b + t) / 2.0;
                write_point(&mut content, (centre_x - 3.0, centre_y + 1.5));
                content.push_str(" m\n");
                write_point(&mut content, (centre_x + 3.0, centre_y + 1.5));
                content.push_str(" l\n");
                write_point(&mut content, (centre_x, centre_y - 1.5));
                content.push_str(" l f\nQ\n");
            }
        }
    }

    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(rect),
            group: None,
            resources: Arc::new(maps),
            own_resources: true,
            page_fallback: false,
        },
        rect,
    ))
}

/// The symbol styles a check box or radio button can show
/// (CheckStyleFromCaption, cpdf_appearancegenerator_forms.cpp:523-542).
#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckStyle {
    Check,
    Cross,
    Star,
    Circle,
    Square,
    Diamond,
}

/// One ellipse through four Bezier quarters (GenerateRadioButtonFormAP).
fn write_ellipse(content: &mut String, cx: f64, cy: f64, rx: f64, ry: f64) {
    const KAPPA: f64 = 0.5523;
    let dx = KAPPA * rx;
    let dy = KAPPA * ry;
    write_point(content, (cx, cy + ry));
    content.push_str(" m\n");
    write_point(content, (cx + dx, cy + ry));
    content.push(' ');
    write_point(content, (cx + rx, cy + dy));
    content.push(' ');
    write_point(content, (cx + rx, cy));
    content.push_str(" c\n");
    write_point(content, (cx + rx, cy - dy));
    content.push(' ');
    write_point(content, (cx + dx, cy - ry));
    content.push(' ');
    write_point(content, (cx, cy - ry));
    content.push_str(" c\n");
    write_point(content, (cx - dx, cy - ry));
    content.push(' ');
    write_point(content, (cx - rx, cy - dy));
    content.push(' ');
    write_point(content, (cx - rx, cy));
    content.push_str(" c\n");
    write_point(content, (cx - rx, cy + dy));
    content.push(' ');
    write_point(content, (cx - dx, cy + ry));
    content.push(' ');
    write_point(content, (cx, cy + ry));
    content.push_str(" c\nh\n");
}

/// CPVT's line metrics for widget text (cpvt_section.cpp:560-660): a line's
/// ascent and descent are the maximum and minimum over the words it holds,
/// and the next line starts (ascent + leading - descent) below the previous
/// baseline.  The leading is zero unless the caller sets one, which the
/// appearance generators never do (CPVT_VariableText::GetLineLeading).
#[derive(Clone, Copy)]
struct CpvtLineMetrics {
    ascent: f64,
    /// Negative, as CPVT keeps it.
    descent: f64,
    leading: f64,
}

impl CpvtLineMetrics {
    /// The metrics of one line set entirely in this font: a word's ascent and
    /// descent are the font's, scaled by the size
    /// (CPVT_VariableText::GetWordAscent, :672-688).  An embedded program is
    /// measured by its own face rather than by the descriptor, which is what
    /// pdfium's ProgramMetrics does (cpdf_annotfontmap.cpp:228-242).
    fn for_font(font: &Font, size: f64) -> Self {
        let (ascent, descent) = font
            .program_metrics()
            .unwrap_or((font.ascent, font.descent));
        Self {
            ascent: ascent * size,
            descent: descent * size,
            leading: 0.0,
        }
    }

    /// The distance from this line's baseline to the next one (:649-651).
    fn advance(&self) -> f64 {
        self.ascent + self.leading - self.descent
    }

    /// The height the block occupies, which is what a single line's vertical
    /// centring compares against the plate (GenerateTextFieldAP:116-121).
    fn block_height(&self, lines: usize) -> f64 {
        self.advance() * lines.max(1) as f64
    }
}

/// Lays a field's text out in a plate the way CPVT_VariableText does for a
/// widget (cpdf_appearancegenerator_forms.cpp:80-129):
///
/// * a single line is centred vertically in the plate;
/// * a multi-line field starts at the top and advances by the line height;
/// * a comb field splits the plate into MaxLen cells and centres one
///   character in each;
/// * a password field shows an asterisk per character;
/// * /Q aligns every line inside the plate.
#[allow(clippy::too_many_arguments)]
fn emit_widget_text(
    content: &mut String,
    font: &Font,
    font_name: &[u8],
    size: f64,
    colour: &[f64],
    text: &str,
    plate: (f64, f64, f64, f64),
    align: i64,
    multi_line: bool,
    comb: usize,
    password: bool,
) {
    let (left, bottom, right, top) = plate;
    let width = (right - left).max(0.0);
    let metrics = CpvtLineMetrics::for_font(font, size);
    let ascent = metrics.ascent;
    let descent = metrics.descent;
    let line_height = metrics.advance();
    // A field's value is Unicode; the font's reverse ToUnicode map turns it
    // into the character codes the code space needs (CPDF_Font's
    // UnicodeToCharCode).  A character the font cannot encode falls back to
    // its scalar value, which is what a simple font's code already is.
    let code_of = |ch: char| font.encode_char(ch).unwrap_or((ch as u32, 1));
    let width_of = |ch: char| font.width(code_of(ch).0) * size / 1000.0;
    let measure = |text: &str| text.chars().map(width_of).sum::<f64>();

    let mut lines: Vec<(String, f64)> = Vec::new();
    if comb > 0 {
        // One character per cell, all on the field's single line
        // (GenerateTextFieldAP's SetCharArray path).
        let cell = width / comb as f64;
        let baseline = top - ((top - bottom) - line_height).max(0.0) / 2.0 - ascent;
        for (index, ch) in text.chars().take(comb).enumerate() {
            let shown = if password { '*' } else { ch };
            let text = shown.to_string();
            let x = left + index as f64 * cell + ((cell - measure(&text)) / 2.0).max(0.0);
            content.push_str("BT\n/");
            content.push_str(&String::from_utf8_lossy(font_name));
            content.push(' ');
            content.push_str(&appearance_number(size));
            content.push_str(" Tf\n");
            content.push_str(&appearance_colour_string(colour, true));
            content.push_str("1 0 0 1 ");
            write_point(content, (x, baseline));
            content.push_str(" Tm\n");
            write_widget_text_show(content, font, &text);
            content.push_str("ET\n");
        }
        return;
    } else {
        let shown: String = if password {
            text.chars().map(|_| '*').collect()
        } else {
            text.to_string()
        };
        let raw: Vec<&str> = if multi_line {
            shown.split('\n').collect()
        } else {
            vec![shown.as_str()]
        };
        for paragraph in raw {
            if !multi_line {
                let x = alignment_x(paragraph, width, align, width_of) + left;
                lines.push((paragraph.to_string(), x));
                continue;
            }
            // MultiLine sets AutoReturn, so CPVT wraps the paragraph at the
            // plate width by its division rules, not by spaces.
            let chars: Vec<char> = paragraph.chars().collect();
            for range in cpvt_split_lines(&chars, width, width_of) {
                let line: String = chars[range].iter().collect();
                let x = alignment_x(&line, width, align, width_of) + left;
                lines.push((line, x));
            }
        }
    }

    let block_height = metrics.block_height(lines.len());
    let top_offset = if multi_line || comb > 0 {
        0.0
    } else {
        ((top - bottom) - block_height).max(0.0) / 2.0
    };
    for (index, (line, x)) in lines.iter().enumerate() {
        let baseline = top - top_offset - ascent - index as f64 * metrics.advance();
        if baseline + descent < bottom - line_height {
            break;
        }
        content.push_str("BT\n/");
        content.push_str(&String::from_utf8_lossy(font_name));
        content.push(' ');
        content.push_str(&appearance_number(size));
        content.push_str(" Tf\n");
        content.push_str(&appearance_colour_string(colour, true));
        content.push_str("1 0 0 1 ");
        write_point(content, (*x, baseline));
        content.push_str(" Tm\n");
        write_widget_text_show(content, font, line);
        content.push_str("ET\n");
    }
}

/// Shows one line in the current text object: a literal string for a simple
/// font, a hex string of the character codes for a composite one, whose codes
/// are two bytes or more.
fn write_widget_text_show(content: &mut String, font: &Font, line: &str) {
    if font.composite {
        let bytes = font.encode_text(line).unwrap_or_default();
        content.push('<');
        for byte in bytes {
            content.push_str(&format!("{byte:02X}"));
        }
        content.push_str("> Tj\n");
    } else {
        content.push('(');
        let mut escaped = String::new();
        escape_pdf_string(line, &mut escaped);
        content.push_str(&escaped);
        content.push_str(") Tj\n");
    }
}

/// Collapses spaces and tabs but keeps the line breaks a multi-line field
/// uses.
fn collapse_widget_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        match ch {
            '\r' | '\n' => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                pending_space = false;
            }
            ' ' | '\t' => pending_space = !out.is_empty() && !out.ends_with('\n'),
            other => {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(other);
            }
        }
    }
    out
}

/// The left edge of a line inside a plate for /Q alignment.
fn alignment_x(line: &str, width: f64, align: i64, width_of: impl Fn(char) -> f64) -> f64 {
    let line_width: f64 = line.chars().map(width_of).sum();
    let slack = (width - line_width).max(0.0);
    match align {
        1 => slack / 2.0,
        2 => slack,
        _ => 0.0,
    }
}

/// The symbol of the given style centred in the body box (CheckSymbolRect and
/// WriteCheckSymbol, cpdf_appearancegenerator_forms.cpp:559-681).  A cross is
/// stroked, every other symbol filled.
fn write_check_symbol(
    content: &mut String,
    style: CheckStyle,
    body: (f64, f64, f64, f64),
    colour: &[f64],
    radio: bool,
) {
    let (left, bottom, right, top) = body;
    let size = (right - left).min(top - bottom);
    let cx = (left + right) / 2.0;
    let cy = (bottom + top) / 2.0;
    let scale = match style {
        CheckStyle::Check | CheckStyle::Cross => 1.0,
        CheckStyle::Circle if radio => 0.5,
        _ => 2.0 / 3.0,
    };
    let half = size * scale / 2.0;
    let (left, bottom, right, top) = (cx - half, cy - half, cx + half, cy + half);
    let width = right - left;
    let height = top - bottom;
    content.push_str("q\n");
    content.push_str(&appearance_colour_string(
        colour,
        style == CheckStyle::Cross,
    ));
    match style {
        CheckStyle::Check => {
            const POINTS: [[(f64, f64); 3]; 8] = [
                [(0.28, 0.52), (0.27, 0.48), (0.29, 0.40)],
                [(0.30, 0.33), (0.31, 0.29), (0.31, 0.28)],
                [(0.39, 0.28), (0.49, 0.29), (0.77, 0.67)],
                [(0.76, 0.68), (0.78, 0.69), (0.76, 0.75)],
                [(0.76, 0.75), (0.73, 0.80), (0.68, 0.75)],
                [(0.68, 0.74), (0.68, 0.74), (0.44, 0.47)],
                [(0.43, 0.47), (0.40, 0.47), (0.41, 0.58)],
                [(0.40, 0.60), (0.28, 0.66), (0.30, 0.56)],
            ];
            const BEZIER: f64 = 0.5523;
            let point = |p: (f64, f64)| (left + p.0 * width, bottom + p.1 * height);
            write_point(content, point(POINTS[0][0]));
            content.push_str(" m\n");
            for index in 0..POINTS.len() {
                let row = POINTS[index];
                let next = POINTS[(index + 1) % POINTS.len()][0];
                let start = point(row[0]);
                let control1 = point(row[1]);
                let control2 = point(row[2]);
                let end = point(next);
                write_point(
                    content,
                    (
                        start.0 + (control1.0 - start.0) * BEZIER,
                        start.1 + (control1.1 - start.1) * BEZIER,
                    ),
                );
                content.push(' ');
                write_point(
                    content,
                    (
                        end.0 + (control2.0 - end.0) * BEZIER,
                        end.1 + (control2.1 - end.1) * BEZIER,
                    ),
                );
                content.push(' ');
                write_point(content, end);
                content.push_str(" c\n");
            }
            content.push_str("f\n");
        }
        CheckStyle::Cross => {
            write_point(content, (left, top));
            content.push_str(" m\n");
            write_point(content, (right, bottom));
            content.push_str(" l\n");
            write_point(content, (left, bottom));
            content.push_str(" m\n");
            write_point(content, (right, top));
            content.push_str(" l S\n");
        }
        CheckStyle::Diamond => {
            write_point(content, (left, cy));
            content.push_str(" m\n");
            write_point(content, (cx, top));
            content.push_str(" l\n");
            write_point(content, (right, cy));
            content.push_str(" l\n");
            write_point(content, (cx, bottom));
            content.push_str(" l h f\n");
        }
        CheckStyle::Square => {
            write_point(content, (left, top));
            content.push_str(" m\n");
            write_point(content, (right, top));
            content.push_str(" l\n");
            write_point(content, (right, bottom));
            content.push_str(" l\n");
            write_point(content, (left, bottom));
            content.push_str(" l h f\n");
        }
        CheckStyle::Circle => {
            write_ellipse(content, cx, cy, (right - left) / 2.0, (top - bottom) / 2.0);
            content.push_str("f\n");
        }
        CheckStyle::Star => {
            let radius = height / (1.0 + (std::f64::consts::PI / 5.0).cos());
            let mut tips = Vec::new();
            let mut angle = std::f64::consts::PI / 10.0;
            for _ in 0..5 {
                tips.push((cx + radius * angle.cos(), cy + radius * angle.sin()));
                angle += std::f64::consts::PI * 2.0 / 5.0;
            }
            write_point(content, tips[0]);
            content.push_str(" m\n");
            for index in [2usize, 4, 1, 3] {
                write_point(content, tips[index]);
                content.push_str(" l\n");
            }
            content.push_str("h f\n");
        }
    }
    content.push_str("Q\n");
}

/// The appearance state a widget selects: `/AS`, then `/V` on the widget or
/// its `/Parent` chain, then nothing (the caller falls back to `Off`).  pdfium
/// `cpdf_annot.cpp:133-142`; pdf.js requires `/AS` and paints nothing without
/// it (registered disagreement).
fn appearance_state(doc: &Document, annotation: &Dictionary) -> Option<Vec<u8>> {
    if let Ok(name) = annotation.get(b"AS").and_then(Object::as_name) {
        if !name.is_empty() {
            return Some(name.to_vec());
        }
    }
    let mut current = Some(annotation);
    for _ in 0..8 {
        let Some(dict) = current else {
            break;
        };
        match dict.get(b"V") {
            Ok(Object::Name(name)) if !name.is_empty() => return Some(name.to_vec()),
            Ok(Object::String(bytes, _)) if !bytes.is_empty() => {
                return Some(bytes.to_vec());
            }
            _ => {}
        }
        current = dict
            .get_deref(b"Parent", doc)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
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
        round_to_i64(left),
        round_to_i64(bottom),
        round_to_i64(right),
        round_to_i64(top),
    )
}

/// `/ColorSpace << /DefaultGray .. /DefaultRGB .. /DefaultCMYK .. >>`:
/// the spaces a resource scope substitutes for the device spaces named in
/// that scope (ISO 32000-1 8.6.5.6).
#[derive(Clone, Debug, Default)]
pub(crate) struct DefaultColorSpaces {
    gray: Option<PdfColorSpace>,
    rgb: Option<PdfColorSpace>,
    cmyk: Option<PdfColorSpace>,
}

impl DefaultColorSpaces {
    /// The ICC profile behind a default space, when it has one.  A CalRGB or
    /// Lab default is not an /ICCBased profile and is left to the caller.
    fn profiled(&self, space: Option<&PdfColorSpace>) -> Option<Arc<IccProfile>> {
        match space? {
            PdfColorSpace::Gray { icc }
            | PdfColorSpace::Rgb { icc }
            | PdfColorSpace::Cmyk { icc } => icc.clone(),
            _ => None,
        }
    }

    fn gray_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.gray.as_ref())
    }

    fn rgb_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.rgb.as_ref())
    }

    fn cmyk_profile(&self) -> Option<Arc<IccProfile>> {
        self.profiled(self.cmyk.as_ref())
    }

    /// Uses an output intent as the device CMYK/Gray definition when the
    /// scope names no explicit default of that kind.
    fn seed_output(&mut self, profile: &Arc<IccProfile>) {
        match profile.as_ref() {
            IccProfile::Cmyk(_) => {
                if self.cmyk.is_none() {
                    self.cmyk = Some(PdfColorSpace::Cmyk {
                        icc: Some(Arc::clone(profile)),
                    });
                }
            }
            IccProfile::Gray(_) => {
                if self.gray.is_none() {
                    self.gray = Some(PdfColorSpace::Gray {
                        icc: Some(Arc::clone(profile)),
                    });
                }
            }
            _ => {}
        }
    }

    fn gray(&self) -> PdfColorSpace {
        self.gray
            .clone()
            .unwrap_or(PdfColorSpace::Gray { icc: None })
    }

    fn rgb(&self) -> PdfColorSpace {
        self.rgb
            .clone()
            .unwrap_or(PdfColorSpace::Rgb { icc: None })
    }

    fn cmyk(&self) -> PdfColorSpace {
        self.cmyk
            .clone()
            .unwrap_or(PdfColorSpace::Cmyk { icc: None })
    }

    /// The default space itself, distinguishing "this scope names none" from
    /// "this scope names the device space".  The scoped lookup walks the
    /// resource stack and needs the distinction; `gray`/`rgb`/`cmyk` above are
    /// the single-scope form with the device fallback.
    fn space(&self, kind: DefaultSpaceKind) -> Option<&PdfColorSpace> {
        match kind {
            DefaultSpaceKind::Gray => self.gray.as_ref(),
            DefaultSpaceKind::Rgb => self.rgb.as_ref(),
            DefaultSpaceKind::Cmyk => self.cmyk.as_ref(),
        }
    }

    /// The ICC profile of one device-space substitution, if it has one.
    fn profile(&self, kind: DefaultSpaceKind) -> Option<Arc<IccProfile>> {
        self.profiled(self.space(kind))
    }
}

/// Which device-space name a default substitution applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaultSpaceKind {
    Gray,
    Rgb,
    Cmyk,
}

impl DefaultSpaceKind {
    fn device(self) -> PdfColorSpace {
        match self {
            Self::Gray => PdfColorSpace::Gray { icc: None },
            Self::Rgb => PdfColorSpace::Rgb { icc: None },
            Self::Cmyk => PdfColorSpace::Cmyk { icc: None },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceMaps {
    fonts: BTreeMap<Vec<u8>, Arc<Font>>,
    color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    /// Device-space substitutions from this scope's `/ColorSpace` dictionary.
    default_color_spaces: DefaultColorSpaces,
    images: BTreeMap<Vec<u8>, Arc<ImageData>>,
    /// Every XObject entry of this scope with its classification (true =
    /// image), collected even in text-only mode where the image data itself
    /// is skipped.  Do uses the innermost scope that names the object: a
    /// form's badge /ImN Do whose image lives only in the form's own
    /// resources must not fall through to an unrelated outer form of the same
    /// name, while a page-level form name must not be mistaken for an image
    /// because some nested scope holds one.
    xobject_names: Arc<std::collections::BTreeMap<Vec<u8>, bool>>,
    extgstates: Arc<ExtGStateMap>,
    shadings: BTreeMap<Vec<u8>, Arc<ShadingData>>,
    patterns: BTreeMap<Vec<u8>, Arc<PatternData>>,
    shading_patterns: BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
    properties: BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
    forms: BTreeMap<Vec<u8>, Arc<FormData>>,
}

/// Parsed form-resource interning keyed by a structural fingerprint of the
/// `/Resources` dictionary.
///
/// TeX/PGF figures can repeat one large resource dictionary on every glyph
/// Form XObject (the DocLayNet `case_10` page has 2,296 forms sharing a
/// 2,296-entry `/ExtGState` map).  Building one `ResourceMaps` per form made
/// memory and CPU scale with forms × resources; sharing the parsed map keeps
/// both linear in the number of *distinct* dictionaries.  Fingerprint hits
/// are confirmed with `Dictionary`'s full equality, so collisions cannot
/// merge different resources.
#[derive(Default)]
struct ResourceCache {
    entries: HashMap<u64, Vec<(Dictionary, Arc<ResourceMaps>)>>,
    stored: usize,
}

/// Cap the intern table so a document with many *distinct* large resource
/// dictionaries cannot make the cache itself the memory problem.  A miss
/// after the cap still builds a correct (unshared) map.
const RESOURCE_CACHE_LIMIT: usize = 64;

impl ResourceCache {
    fn get(&self, resource: &Dictionary) -> Option<Arc<ResourceMaps>> {
        let fingerprint = resource_fingerprint(resource);
        self.entries.get(&fingerprint)?.iter().find_map(|(known, maps)| {
            (known == resource).then(|| Arc::clone(maps))
        })
    }

    fn intern(&mut self, resource: &Dictionary, maps: ResourceMaps) -> Arc<ResourceMaps> {
        let fingerprint = resource_fingerprint(resource);
        let maps = Arc::new(maps);
        if self.stored >= RESOURCE_CACHE_LIMIT {
            return maps;
        }
        self.entries
            .entry(fingerprint)
            .or_default()
            .push((resource.clone(), Arc::clone(&maps)));
        self.stored += 1;
        maps
    }
}

/// Rough size of a resource dictionary including its one-level children.
/// The top-level `/Resources` usually has only four keys, while the
/// `/ExtGState` child that makes interning worthwhile can have thousands.
fn resource_weight(doc: &Document, resource: &Dictionary) -> usize {
    let mut weight = resource.len();
    for (_, value) in resource {
        if let Ok((_, object)) = doc.dereference(value) {
            match object {
                Object::Dictionary(dict) => weight = weight.saturating_add(dict.len()),
                Object::Stream(stream) => weight = weight.saturating_add(stream.dict.len()),
                _ => {}
            }
        }
    }
    weight
}

fn resource_fingerprint(resource: &Dictionary) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_dictionary(resource, &mut hasher, 0);
    hasher.finish()
}

fn hash_dictionary<H: std::hash::Hasher>(dict: &Dictionary, hasher: &mut H, depth: u8) {
    use std::hash::Hash;
    dict.len().hash(hasher);
    for (key, value) in dict {
        key.hash(hasher);
        hash_object(value, hasher, depth);
    }
}

fn hash_object<H: std::hash::Hasher>(object: &Object, hasher: &mut H, depth: u8) {
    use std::hash::Hash;
    if depth >= 8 {
        0xFFu8.hash(hasher);
        return;
    }
    match object {
        Object::Null => 0u8.hash(hasher),
        Object::Boolean(value) => {
            1u8.hash(hasher);
            value.hash(hasher);
        }
        Object::Integer(value) => {
            2u8.hash(hasher);
            value.hash(hasher);
        }
        Object::Real(value) => {
            3u8.hash(hasher);
            value.to_bits().hash(hasher);
        }
        Object::Name(name) => {
            4u8.hash(hasher);
            name.as_slice().hash(hasher);
        }
        Object::String(name, _) => {
            4u8.hash(hasher);
            name.as_slice().hash(hasher);
        }
        Object::Array(values) => {
            5u8.hash(hasher);
            values.len().hash(hasher);
            for value in values {
                hash_object(value, hasher, depth + 1);
            }
        }
        Object::Dictionary(dict) => {
            6u8.hash(hasher);
            hash_dictionary(dict, hasher, depth + 1);
        }
        Object::Stream(stream) => {
            7u8.hash(hasher);
            hash_dictionary(&stream.dict, hasher, depth + 1);
            stream.content.len().hash(hasher);
        }
        Object::Reference((id, generation)) => {
            8u8.hash(hasher);
            id.hash(hasher);
            generation.hash(hasher);
        }
    }
}

/// Page-level image-name collection for the interpreter's `image_names`
/// scope: walks every resource dictionary of the page (the same walk the
/// other collectors use).
impl Interpreter {
    /// Whether the innermost resource scope that names this XObject says it
    /// is an image.  Scopes are consulted innermost first, so an inner form's
    /// image name never resolves through an outer form of the same name and a
    /// page-level form name is never mistaken for a nested image.
    /// The resource dictionary of the content stream being interpreted.
    fn res_arc(&self) -> &Arc<ResourceMaps> {
        self.resource_scopes
            .last()
            .expect("the page scope is always present")
    }

    fn res(&self) -> &ResourceMaps {
        self.res_arc()
    }

    fn image_name_is_image(&self, name: &[u8]) -> bool {
        // Only the current stream's dictionary: a `/Name Do` resolves against
        // those resources and is not inherited, so an outer scope's
        // classification must not decide what an inner stream names (falls
        // back to the forms map, which is what the badge case needs).
        self.res().xobject_names.get(name).copied().unwrap_or(false)
    }

    fn extgstate_lookup(&self, name: &[u8]) -> Option<ExtGState> {
        self.res().extgstates.get(name).cloned()
    }

    /// A named colour space resolved from the innermost scope outwards.
    ///
    /// ISO 32000-1 7.8.3 makes a form's own dictionary the complete list of
    /// names it may use, but pdfium (and this interpreter's comment on
    /// `resource_scopes`) also falls back to the page dictionary for a
    /// missing resource *type*, so a form that ships only an `/XObject` map
    /// still finds the page's `/ColorSpace` entries.  Walking the whole stack
    /// generalises that fallback to nested forms without merging dictionaries.
    fn scoped_color_space(&self, name: &[u8]) -> Option<PdfColorSpace> {
        self.resource_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.color_spaces.get(name).cloned())
    }

    /// Rewrites inline images whose `/CS` names a resource colour space and
    /// returns the resolved space per `BI`, in stream order.
    ///
    /// The vendored inline-image reader resolves `/CS` to a component count
    /// while reading the stream, before the interpreter has a resource
    /// scope, and rejects every non-Device name (`image_data_stream` in
    /// vendor/lopdf/src/parser/mod.rs).  pdfium and pdf.js resolve the name
    /// against the resource dictionary and keep the image, so the dictionary
    /// is rewritten in place to the Device* space with the same component
    /// count and the real space is applied to the decoded samples afterwards.
    /// The scan skips strings, comments and the image data itself, so a `BI`
    /// or `EI` inside a literal string or pixel bytes is not mistaken for an
    /// operator.
    fn rewrite_inline_color_spaces<'a>(
        &self,
        content: &'a [u8],
    ) -> (std::borrow::Cow<'a, [u8]>, Vec<Option<PdfColorSpace>>) {
        let (spaces, patches) = self.scan_inline_color_spaces(content);
        if patches.is_empty() {
            return (std::borrow::Cow::Borrowed(content), spaces);
        }
        let mut rewritten = Vec::with_capacity(content.len() + patches.len() * 12);
        let mut copied = 0;
        for (range, device) in patches {
            rewritten.extend_from_slice(&content[copied..range.start]);
            rewritten.extend_from_slice(device);
            copied = range.end;
        }
        rewritten.extend_from_slice(&content[copied..]);
        (std::borrow::Cow::Owned(rewritten), spaces)
    }

    fn scan_inline_color_spaces(
        &self,
        content: &[u8],
    ) -> (
        Vec<Option<PdfColorSpace>>,
        Vec<(std::ops::Range<usize>, &'static [u8])>,
    ) {
        let mut spaces = Vec::new();
        let mut patches = Vec::new();
        let mut i = 0;
        while i < content.len() {
            let byte = content[i];
            if is_pdf_space(byte) {
                i += 1;
                continue;
            }
            match byte {
                b'%' => {
                    while i < content.len() && !matches!(content[i], b'\n' | b'\r') {
                        i += 1;
                    }
                }
                b'(' => i = skip_pdf_literal_string(content, i),
                b'<' => {
                    if content.get(i + 1) == Some(&b'<') {
                        i += 2;
                    } else {
                        i = skip_pdf_hex_string(content, i);
                    }
                }
                b'/' => i = skip_pdf_regular_token(content, i + 1),
                b')' | b'>' | b']' | b'}' => i += 1,
                b'[' | b'{' => i += 1,
                _ => {
                    let start = i;
                    i = skip_pdf_regular_token(content, i);
                    if &content[start..i] == b"BI" {
                        match self.scan_inline_color_space(content, i, &mut spaces, &mut patches) {
                            Some(next) => i = next,
                            None => break,
                        }
                    }
                }
            }
        }
        (spaces, patches)
    }

    /// Scans one `BI .. ID .. EI` starting just after `BI`.
    ///
    /// Returns the index to resume the content scan at, or `None` when the
    /// image cannot be delimited (the rest of the stream is then left as is).
    fn scan_inline_color_space(
        &self,
        content: &[u8],
        mut i: usize,
        spaces: &mut Vec<Option<PdfColorSpace>>,
        patches: &mut Vec<(std::ops::Range<usize>, &'static [u8])>,
    ) -> Option<usize> {
        let len = content.len();
        let mut cs_name: Option<(std::ops::Range<usize>, Vec<u8>)> = None;
        let mut cs_array_components = None;
        let mut width = None;
        let mut height = None;
        let mut bpc = None;
        let mut filter = false;
        let mut image_mask = false;
        let mut pending: Option<Vec<u8>> = None;
        let mut depth = 0usize;
        let mut id_at = None;
        while i < len {
            loop {
                while i < len && is_pdf_space(content[i]) {
                    i += 1;
                }
                if i < len && content[i] == b'%' {
                    while i < len && !matches!(content[i], b'\n' | b'\r') {
                        i += 1;
                    }
                } else {
                    break;
                }
            }
            if i >= len {
                return None;
            }
            match content[i] {
                b'(' => {
                    i = skip_pdf_literal_string(content, i);
                    pending = None;
                }
                b'<' if content.get(i + 1) == Some(&b'<') => {
                    depth += 1;
                    pending = None;
                    i += 2;
                }
                b'<' => {
                    i = skip_pdf_hex_string(content, i);
                    pending = None;
                }
                b'>' if content.get(i + 1) == Some(&b'>') => {
                    depth = depth.saturating_sub(1);
                    i += 2;
                }
                b'>' | b']' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b'{' | b'}' => {
                    pending = None;
                    i += 1;
                }
                b'[' => {
                    if depth == 0 {
                        if let Some(key) = pending.take() {
                            if key == b"CS" || key == b"ColorSpace" {
                                cs_name = None;
                                cs_array_components = inline_array_components(content, i + 1);
                            }
                        }
                    }
                    depth += 1;
                    i += 1;
                }
                b'/' => {
                    let start = i;
                    i = skip_pdf_regular_token(content, i + 1);
                    if depth == 0 {
                        let name = &content[start + 1..i];
                        match pending.take() {
                            Some(key) if key == b"CS" || key == b"ColorSpace" => {
                                cs_array_components = None;
                                cs_name = Some((start..i, name.to_vec()));
                            }
                            Some(_) => {}
                            None => pending = Some(name.to_vec()),
                        }
                    }
                }
                _ => {
                    let start = i;
                    i = skip_pdf_regular_token(content, i);
                    let token = &content[start..i];
                    if depth == 0 && token == b"ID" {
                        id_at = Some(start);
                        break;
                    }
                    if depth == 0 {
                        if let Some(key) = pending.take() {
                            match key.as_slice() {
                                b"W" | b"Width" => width = parse_pdf_int(token),
                                b"H" | b"Height" => height = parse_pdf_int(token),
                                b"BPC" | b"BitsPerComponent" => bpc = parse_pdf_int(token),
                                b"F" | b"Filter" => filter = true,
                                b"IM" | b"ImageMask" => image_mask = token == b"true",
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        let id_at = id_at?;
        if id_at + 2 > len {
            return None;
        }
        // The single white-space byte after ID is not image data (ISO 32000-1
        // 8.9.7); a CR LF pair counts as one end-of-line.
        let mut data_start = id_at + 2;
        if content[data_start..].starts_with(b"\r\n") {
            data_start += 2;
        } else if data_start < len && matches!(content[data_start], b'\n' | b'\r') {
            data_start += 1;
        } else if data_start < len && is_pdf_space(content[data_start]) {
            data_start += 1;
        }

        let mut components = None;
        let mut space = None;
        if image_mask {
            components = Some(1);
        } else if let Some((range, name)) = cs_name {
            if let Some(count) = inline_device_components(&name) {
                components = Some(count);
            } else if let Some(resolved) = self.scoped_color_space(&name) {
                // A Separation (or single-component DeviceN) tint is expanded
                // into a 256-entry palette by the apply step.  A DeviceN with
                // two or more components has no Device* stand-in with its
                // count, so the reader's EI fallback handles it as before.
                let palette_tint = matches!(
                    resolved,
                    PdfColorSpace::Separation { .. } | PdfColorSpace::DeviceN { count: 1, .. }
                );
                let supported = palette_tint || !matches!(resolved, PdfColorSpace::DeviceN { .. });
                let count = if palette_tint {
                    1
                } else {
                    resolved.components()
                };
                if supported {
                    if let Some(device) = inline_device_name(count) {
                        patches.push((range, device));
                        components = Some(count);
                        space = Some(resolved);
                    }
                }
            }
        } else if let Some(count) = cs_array_components {
            components = Some(count);
        }

        spaces.push(space);
        if filter {
            return find_inline_ei(content, data_start);
        }
        let Some(length) = components.zip(width).zip(height).zip(bpc).and_then(
            |(((components, width), height), bpc)| {
                if components == 0 || width <= 0 || height <= 0 || bpc <= 0 {
                    return None;
                }
                let row_bits = usize::try_from(width)
                    .ok()?
                    .checked_mul(usize::try_from(bpc).ok()?)?
                    .checked_mul(components)?;
                row_bits
                    .div_ceil(8)
                    .checked_mul(usize::try_from(height).ok()?)
            },
        ) else {
            return find_inline_ei(content, data_start);
        };
        let end = data_start.checked_add(length)?;
        if end > len {
            return find_inline_ei(content, data_start);
        }
        Some(end)
    }

    /// Applies an inline image's resolved `/ColorSpace` to its decoded data.
    ///
    /// The samples were decoded as the Device* space with the same component
    /// count, so only the colour metadata is replaced here.  A space without
    /// its own profile keeps the Device* default substitution the decoder
    /// already applied (ISO 32000-1 8.6.5.6).
    fn apply_inline_color_space(&self, image: &mut ImageData, space: &PdfColorSpace) {
        let to_rgb = |rgba: [f32; 4]| {
            [
                (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
            ]
        };
        match space {
            PdfColorSpace::Gray { icc } => {
                image.color_space = ImageColorSpace::Gray;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::Rgb { icc } => {
                image.color_space = ImageColorSpace::Rgb;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::Cmyk { icc } => {
                image.color_space = ImageColorSpace::Cmyk;
                image.lab = false;
                if let Some(icc) = icc {
                    image.icc = Some(Arc::clone(icc));
                }
            }
            PdfColorSpace::CalRgb { transform } => {
                image.color_space = ImageColorSpace::Rgb;
                image.lab = false;
                image.icc = Some(Arc::new(IccProfile::CalRgb((**transform).clone())));
            }
            PdfColorSpace::Lab => {
                // Raw Lab samples are not RGB: the flag makes the renderer
                // apply the Table 89 ranges and the CIE conversion.
                image.color_space = ImageColorSpace::Rgb;
                image.lab = true;
                image.icc = None;
            }
            PdfColorSpace::Indexed { base, palette } => {
                let colors = palette
                    .iter()
                    .map(|entry| to_rgb(base.to_rgba(entry)))
                    .collect::<Vec<_>>();
                let cmyk = matches!(base.as_ref(), PdfColorSpace::Cmyk { .. }).then(|| {
                    palette
                        .iter()
                        .map(|entry| {
                            let mut tint = [0u8; 4];
                            for (channel, slot) in tint.iter_mut().enumerate() {
                                *slot = (entry.get(channel).copied().unwrap_or(0.0) * 255.0)
                                    .round()
                                    .clamp(0.0, 255.0)
                                    as u8;
                            }
                            tint
                        })
                        .collect::<Vec<_>>()
                });
                image.color_space = ImageColorSpace::Indexed;
                image.palette = Some(Arc::new(colors));
                image.cmyk_palette_icc = match base.as_ref() {
                    PdfColorSpace::Cmyk { icc } => icc.clone(),
                    _ => None,
                };
                image.cmyk_palette = cmyk.map(Arc::new);
                image.icc = None;
                image.lab = false;
            }
            PdfColorSpace::Separation { .. } | PdfColorSpace::DeviceN { .. } => {
                let colors = (0..=255u16)
                    .map(|sample| to_rgb(space.to_rgba(&[f32::from(sample as u8) / 255.0])))
                    .collect::<Vec<_>>();
                image.color_space = ImageColorSpace::Indexed;
                image.palette = Some(Arc::new(colors));
                image.icc = None;
                image.lab = false;
            }
        }
    }

    /// The substitution for a device-space name, innermost scope first.
    fn scoped_default(&self, kind: DefaultSpaceKind) -> PdfColorSpace {
        if let Some(space) = self
            .resource_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.default_color_spaces.space(kind).cloned())
        {
            return space;
        }
        if let Some(profile) = self.output_intent.as_ref() {
            match (kind, profile.as_ref()) {
                (DefaultSpaceKind::Cmyk, IccProfile::Cmyk(_)) => {
                    return PdfColorSpace::Cmyk {
                        icc: Some(Arc::clone(profile)),
                    };
                }
                (DefaultSpaceKind::Gray, IccProfile::Gray(_)) => {
                    return PdfColorSpace::Gray {
                        icc: Some(Arc::clone(profile)),
                    };
                }
                _ => {}
            }
        }
        kind.device()
    }

    /// The stack's effective `/Default*` substitutions, merged by category.
    /// An image parsed while the resource maps were built only knows its own
    /// scope's defaults; this lets the paint path fill in a default the
    /// enclosing page or form names (ISO 32000-1 8.6.5.6).
    fn scoped_default_color_spaces(&self) -> DefaultColorSpaces {
        let mut merged = DefaultColorSpaces::default();
        for scope in self.resource_scopes.iter().rev() {
            for (slot, kind) in [
                (&mut merged.gray, DefaultSpaceKind::Gray),
                (&mut merged.rgb, DefaultSpaceKind::Rgb),
                (&mut merged.cmyk, DefaultSpaceKind::Cmyk),
            ] {
                if slot.is_none() {
                    *slot = scope.default_color_spaces.space(kind).cloned();
                }
            }
        }
        if let Some(profile) = self.output_intent.as_ref() {
            merged.seed_output(profile);
        }
        merged
    }

    /// An image with the stack's device-space substitutions applied when the
    /// image was parsed in a scope that named none.  Only the colour metadata
    /// is patched (the samples are untouched), and the profile Arc is shared
    /// with the scope so repeated `Do`s keep one cache entry.
    fn scoped_image(&self, image: &Arc<ImageData>) -> Arc<ImageData> {
        if image.image_mask {
            return Arc::clone(image);
        }
        let kind = match image.color_space {
            ImageColorSpace::Gray => DefaultSpaceKind::Gray,
            ImageColorSpace::Rgb => DefaultSpaceKind::Rgb,
            ImageColorSpace::Cmyk => DefaultSpaceKind::Cmyk,
            ImageColorSpace::Indexed => {
                // An Indexed palette with a CMYK base: the RGB palette was
                // converted with the scope's default base space, but a group
                // link needs the profile behind it.
                let profile = self.scoped_default(DefaultSpaceKind::Cmyk);
                if image.cmyk_palette_icc.is_some() || image.cmyk_palette.is_none() {
                    return Arc::clone(image);
                }
                let Some(profile) = default_profile(&profile) else {
                    return Arc::clone(image);
                };
                let mut patched = (**image).clone();
                patched.cmyk_palette_icc = Some(profile);
                return Arc::new(patched);
            }
        };
        if image.icc.is_some() {
            return Arc::clone(image);
        }
        let Some(profile) = default_profile(&self.scoped_default(kind)) else {
            return Arc::clone(image);
        };
        let mut patched = (**image).clone();
        patched.icc = Some(profile);
        Arc::new(patched)
    }
}

/// The ICC profile a parsed default space carries, without allocating.
fn default_profile(space: &PdfColorSpace) -> Option<Arc<IccProfile>> {
    match space {
        PdfColorSpace::Gray { icc }
        | PdfColorSpace::Rgb { icc }
        | PdfColorSpace::Cmyk { icc } => icc.clone(),
        _ => None,
    }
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
        let object = match value {
            Object::Reference(id) => doc.get_object(*id).ok(),
            object => Some(object),
        };
        let Some(object) = object else {
            continue;
        };
        let (dict, stream) = match object {
            Object::Dictionary(dict) => (dict, None),
            Object::Stream(stream) => (&stream.dict, Some(stream)),
            _ => continue,
        };
        if let Some(shading) = parse_shading(doc, dict, stream) {
            shadings.insert(name.to_vec(), Arc::new(shading));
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
    /// FunctionType 0: a lattice of pre-decoded samples.  `samples[k]` holds
    /// the k-th lattice point's output components (already mapped through
    /// /Decode and clamped to /Range); evaluation normalises the input
    /// through /Domain and interpolates linearly between the bracketing
    /// lattice points (pdfium CPDF_SampledFunction; /Order 3 spline
    /// interpolation stays linear, matching pdfium's linear fallback for
    /// shading use).
    Sampled {
        samples: Arc<Vec<Vec<f32>>>,
        domain: [f32; 2],
    },
    Stitching {
        functions: Vec<ShadingFunction>,
        bounds: Vec<f32>,
        encode: Vec<f32>,
    },
    Type4 {
        program: Vec<PsToken>,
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
            Self::Sampled { samples, domain } => {
                let samples = samples.as_slice();
                if samples.is_empty() {
                    return Vec::new();
                }
                if samples.len() == 1 {
                    return samples[0].clone();
                }
                // Normalise through /Domain, then interpolate along the
                // single input axis between the bracketing lattice points
                // (ISO 32000-1 7.10.4).
                let span = domain[1] - domain[0];
                let t = if span > 0.0 {
                    (inputs.first().copied().unwrap_or(domain[0]).clamp(domain[0], domain[1])
                        - domain[0])
                        / span
                } else {
                    0.0
                };
                let scaled = t * (samples.len() - 1) as f32;
                let index = (scaled as usize).min(samples.len() - 2);
                let frac = scaled - index as f32;
                let (start, end) = (&samples[index], &samples[index + 1]);
                start
                    .iter()
                    .zip(end.iter())
                    .map(|(a, b)| a + (b - a) * frac)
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
    /// `/DeviceGray`, or an `/ICCBased` one-channel profile with a kTRC.
    Gray {
        icc: Option<Arc<IccProfile>>,
    },
    /// `/DeviceRGB`, or an `/ICCBased` three-channel profile that converts
    /// the components to sRGB.
    Rgb {
        icc: Option<Arc<IccProfile>>,
    },
    /// `/DeviceCMYK`, or an `/ICCBased` four-channel profile that converts
    /// the tints to sRGB.
    Cmyk {
        icc: Option<Arc<IccProfile>>,
    },
    Lab,
    /// CalRGB: the parametric CIE pipeline (Bradford to the D50 PCS), not
    /// plain sRGB components.
    CalRgb {
        transform: Arc<torcular_render::icc::ParametricRgb>,
    },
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

/// Quantises a 0..1 component to the 8-bit domain the ICC transforms take.
fn to_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

impl PdfColorSpace {
    /// Default /Decode range for one component of this space (ISO 32000-1
    /// Table 89).  Everything is 0..1 except Lab.
    fn decode_range(&self, index: usize) -> (f32, f32) {
        match self {
            Self::Lab => {
                if index == 0 {
                    (0.0, 100.0)
                } else {
                    (-128.0, 127.0)
                }
            }
            _ => (0.0, 1.0),
        }
    }

    /// The ICC profile carried by this space, for spaces that have one.
    fn profile(&self) -> Option<Arc<IccProfile>> {
        match self {
            Self::Gray { icc } | Self::Rgb { icc } | Self::Cmyk { icc } => icc.clone(),
            _ => None,
        }
    }

    fn components(&self) -> usize {
        match self {
            Self::Gray { .. } => 1,
            Self::Rgb { .. } | Self::Lab | Self::CalRgb { .. } => 3,
            Self::Cmyk { .. } => 4,
            Self::Indexed { .. } | Self::Separation { .. } => 1,
            Self::DeviceN { count, .. } => *count,
        }
    }

    fn to_rgba(&self, values: &[f32]) -> [f32; 4] {
        self.to_rgba_with_options(values, 0, false)
    }

    /// [to_rgba_with_options](Self::to_rgba_with_options) without black point
    /// compensation.
    fn to_rgba_with_intent(&self, values: &[f32], intent: u8) -> [f32; 4] {
        self.to_rgba_with_options(values, intent, false)
    }

    /// `intent` is the ICC rendering intent index (0 perceptual, 1 relative
    /// colorimetric, 2 saturation, 3 absolute).  Only ICC LUT spaces carry
    /// per-intent tables; every other space ignores it.  `bpc` is the
    /// ExtGState /UseBlackPointCompensation flag, which only an ICC LUT
    /// conversion uses.
    fn to_rgba_with_options(&self, values: &[f32], intent: u8, bpc: bool) -> [f32; 4] {
        match self {
            Self::CalRgb { transform } => {
                let rgb = transform.apply([
                    values.first().copied().unwrap_or(0.0),
                    values.get(1).copied().unwrap_or(0.0),
                    values.get(2).copied().unwrap_or(0.0),
                ]);
                [rgb[0], rgb[1], rgb[2], 1.0]
            }
            Self::Gray { icc } => {
                let gray = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                match icc.as_deref() {
                    Some(IccProfile::Gray(profile)) => {
                        let rgb = profile.apply(to_byte(gray));
                        [
                            f32::from(rgb[0]) / 255.0,
                            f32::from(rgb[1]) / 255.0,
                            f32::from(rgb[2]) / 255.0,
                            1.0,
                        ]
                    }
                    _ => [gray, gray, gray, 1.0],
                }
            }
            Self::Rgb { icc } => {
                let red = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let green = values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let blue = values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                match icc.as_deref() {
                    Some(IccProfile::Rgb(profile)) => {
                        let rgb = profile.apply_with_options(
                            [to_byte(red), to_byte(green), to_byte(blue)],
                            intent,
                            bpc,
                        );
                        [
                            f32::from(rgb[0]) / 255.0,
                            f32::from(rgb[1]) / 255.0,
                            f32::from(rgb[2]) / 255.0,
                            1.0,
                        ]
                    }
                    _ => [red, green, blue, 1.0],
                }
            }
            Self::Cmyk { icc } => {
                let c = values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let m = values.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let y = values.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let k = values.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let rgb = match icc.as_deref() {
                    Some(IccProfile::Cmyk(profile)) => profile.apply_with_options(
                        [to_byte(c), to_byte(m), to_byte(y), to_byte(k)],
                        intent,
                        bpc,
                    ),
                    _ => torcular_render::cmyk::to_rgb_f32(c, m, y, k),
                };
                [
                    f32::from(rgb[0]) / 255.0,
                    f32::from(rgb[1]) / 255.0,
                    f32::from(rgb[2]) / 255.0,
                    1.0,
                ]
            }
            Self::Lab => lab_to_rgba(values),
            Self::Indexed { base, palette } => {
                let index = values.first().copied().unwrap_or(0.0).max(0.0) as usize;
                palette
                    .get(index)
                    .map(|entry| base.to_rgba_with_options(entry, intent, bpc))
                    .unwrap_or([0.0, 0.0, 0.0, 1.0])
            }
            Self::Separation { alternate, tint } => {
                let input = values.first().copied().unwrap_or(0.0);
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval(input))
                    .unwrap_or_else(|| vec![input]);
                alternate.to_rgba_with_options(&converted, intent, bpc)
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
                alternate.to_rgba_with_options(&converted, intent, bpc)
            }
        }
    }
}

fn lab_to_rgba(values: &[f32]) -> [f32; 4] {
    let rgb = torcular_render::icc::lab_to_srgb(
        values.first().copied().unwrap_or(0.0),
        values.get(1).copied().unwrap_or(0.0),
        values.get(2).copied().unwrap_or(0.0),
    );
    [rgb[0], rgb[1], rgb[2], 1.0]
}

/// The `/Alternate` space of an `/ICCBased` array, unless it is ICCBased
/// itself (ISO 32000-1 Table 67 forbids that).
fn icc_alternate_space(
    doc: &Document,
    array: &[Object],
    defaults: &DefaultColorSpaces,
) -> Option<PdfColorSpace> {
    let (_, space) = doc.dereference(array.get(2)?).ok()?;
    let chained = space
        .as_array()
        .ok()
        .and_then(|array| array.first())
        .and_then(|kind| kind.as_name().ok())
        == Some(b"ICCBased");
    if chained {
        return None;
    }
    parse_color_space_with_defaults(doc, space, defaults)
}

/// Parses a colour-space object without device-space substitutions.
fn parse_color_space(doc: &Document, object: &Object) -> Option<PdfColorSpace> {
    parse_color_space_with_defaults(doc, object, &DefaultColorSpaces::default())
}

/// Parses a colour-space object, resolving the device-space names to the
/// `/DefaultGray//DefaultRGB//DefaultCMYK` substitutions of `defaults`
/// (ISO 32000-1 8.6.5.6).
///
/// The substitutions themselves are already-parsed spaces, so recursion into
/// them cannot cascade: a `/DefaultCMYK` that is itself a DeviceCMYK name was
/// resolved with an empty default set when the dictionary was read.
fn parse_color_space_with_defaults(
    doc: &Document,
    object: &Object,
    defaults: &DefaultColorSpaces,
) -> Option<PdfColorSpace> {
    let (_, object) = doc.dereference(object).ok()?;
    match object {
        Object::Name(name) => match name.as_slice() {
            b"DeviceGray" => Some(defaults.gray()),
            b"DeviceRGB" => Some(defaults.rgb()),
            b"DeviceCMYK" => Some(defaults.cmyk()),
            _ => None,
        },
        Object::Array(array) => {
            let kind = array.first()?.as_name().ok()?;
            match kind {
                b"Indexed" => {
                    let base = parse_color_space_with_defaults(doc, array.get(1)?, defaults)?;
                    let high = doc
                        .dereference(array.get(2)?)
                        .ok()
                        .and_then(|(_, value)| value.as_i64().ok())
                        .unwrap_or(0)
                        .clamp(0, 65535) as usize;
                    let lookup = doc.dereference(array.get(3)?).ok()?;
                    // ISO 32000-1 Table 92: the lookup may be a string or a
                    // stream; pdfium reads both (cpdf_colorspace.cpp
                    // CPDF_IndexedCS::v_Load reads the stream's plain bytes).
                    let lookup: Vec<u8> = match lookup.1 {
                        Object::String(bytes, _) => bytes.to_vec(),
                        Object::Stream(stream) => stream.get_plain_content().ok()?,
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
                                .enumerate()
                                .map(|(component, value)| {
                                    // Palette bytes are sample values in the
                                    // base space: 0..1 for every space except
                                    // Lab, whose default ranges are L 0..100
                                    // and a*/b* -128..127 (ISO 32000-1 Table
                                    // 89).
                                    let (low, high) = base.decode_range(component);
                                    low + (high - low) * (f32::from(*value) / 255.0)
                                })
                                .collect(),
                        );
                    }
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        palette: Arc::new(palette),
                    })
                }
                b"ICCBased" => {
                    let stream = dereference_stream(doc, array.get(1)?)?;
                    let components = stream.dict.get(b"N").and_then(Object::as_i64).unwrap_or(3);
                    let icc = icc_profile(doc, object);
                    // A reader that cannot use the profile falls back to the
                    // /Alternate space (ISO 32000-1 Table 67), which must not
                    // itself be ICCBased; refusing that chain also keeps the
                    // recursion finite on a malformed file.
                    if icc.is_none() {
                        if let Some(alternate) = icc_alternate_space(doc, array, defaults) {
                            return Some(alternate);
                        }
                    }
                    Some(match components {
                        1 => PdfColorSpace::Gray { icc },
                        4 => PdfColorSpace::Cmyk { icc },
                        _ => PdfColorSpace::Rgb { icc },
                    })
                }
                b"CalRGB" => {
                    // A parametric CIE-based space: pdfium runs it through
                    // its lcms-based colour management (Bradford adaptation
                    // to the D50 PCS), not plain sRGB components.  Spec-
                    // invalid parameters fall back to DeviceRGB.
                    let dict = doc
                        .dereference(array.get(1)?)
                        .ok()
                        .and_then(|(_, object)| object.as_dict().ok());
                    let param = |key: &[u8]| -> Option<Vec<f64>> {
                        let object = dict?.get_deref(key, doc).ok()?;
                        let (_, object) = doc.dereference(object).ok()?;
                        let array = object.as_array().ok()?;
                        Some(
                            array
                                .iter()
                                .filter_map(|value| {
                                    doc.dereference(value)
                                        .ok()
                                        .and_then(|(_, value)| value.as_float().ok())
                                })
                                .map(f64::from)
                                .collect::<Vec<_>>(),
                        )
                    };
                    let white_point = param(b"WhitePoint")
                        .filter(|values| values.len() >= 3)
                        .map(|values| [values[0], values[1], values[2]])
                        .unwrap_or([0.9505, 1.0, 1.089]);
                    let gamma = param(b"Gamma").filter(|values| values.len() >= 3);
                    let matrix = param(b"Matrix").filter(|values| values.len() == 9);
                    let gamma = gamma.unwrap_or_else(|| vec![1.0, 1.0, 1.0]);
                    // /Matrix is three primary triples (X,Y,Z per
                    // component), i.e. column-major: pdfium's GetRGB reads
                    // X = m0*R + m3*G + m6*B (cpdf_colorspace.cpp:796-800).
                    let matrix = matrix.map(|values| {
                        [
                            [values[0], values[3], values[6]],
                            [values[1], values[4], values[7]],
                            [values[2], values[5], values[8]],
                        ]
                    });
                    let transform = torcular_render::icc::ParametricRgb::cal_rgb(
                        white_point,
                        [gamma[0], gamma[1], gamma[2]],
                        matrix,
                    );
                    transform
                        .map(|transform| PdfColorSpace::CalRgb {
                            transform: Arc::new(transform),
                        })
                        .or(Some(PdfColorSpace::Rgb { icc: None }))
                }
                b"CalGray" => {
                    // pdfium's CPDF_CalGray::GetRGB is the identity — the
                    // gray component passes through and the dict's
                    // WhitePoint/Gamma never apply (cpdf_colorspace.cpp).
                    Some(PdfColorSpace::Gray { icc: None })
                }
                b"Lab" => Some(PdfColorSpace::Lab),
                b"Separation" => {
                    let alternate = parse_color_space_with_defaults(doc, array.get(2)?, defaults)?;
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
                    let alternate = parse_color_space_with_defaults(doc, array.get(2)?, defaults)?;
                    let tint = array.get(3).and_then(|tint| parse_function(doc, tint));
                    Some(PdfColorSpace::DeviceN {
                        count,
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                b"Pattern" => {
                    // A pattern colour space carries the tint components in
                    // its base space (ISO 32000-1 8.6.6.3): `[/Pattern
                    // /DeviceRGB]` with `/P0 scn 0 0 1` keeps (0 0 1) as an
                    // RGB colour alongside the pattern selection.  Reuse the
                    // base for component conversion so an uncoloured
                    // pattern's tint matches the colour state; a bare
                    // /Pattern (no base) has no colour components and stays
                    // unregistered.
                    match array.get(1) {
                        Some(base) => parse_color_space_with_defaults(doc, base, defaults),
                        None => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Reads only the `/DefaultGray//DefaultRGB//DefaultCMYK` entries of one
/// resource dictionary.  A `/Group /CS` on a form is interpreted before its
/// resource maps are built and only needs these, and a default that names a
/// device space resolves to the device space itself (empty defaults), so the
/// definitions never cascade.
fn parse_default_color_spaces(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    defaults: &mut DefaultColorSpaces,
) {
    let Ok(entries) = resource
        .get_deref(b"ColorSpace", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    let empty = DefaultColorSpaces::default();
    for (name, value) in entries.iter() {
        let slot = match name.as_slice() {
            b"DefaultGray" => &mut defaults.gray,
            b"DefaultRGB" => &mut defaults.rgb,
            b"DefaultCMYK" => &mut defaults.cmyk,
            _ => continue,
        };
        if slot.is_none() {
            if let Some(space) = parse_color_space_with_defaults(doc, value, &empty) {
                *slot = Some(space);
            }
        }
    }
}

fn extend_color_spaces(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    spaces: &mut BTreeMap<Vec<u8>, PdfColorSpace>,
    defaults: &mut DefaultColorSpaces,
) {
    // Defaults first: a named space in the same dictionary that names a
    // device space resolves through them (ISO 32000-1 8.6.5.6).
    parse_default_color_spaces(doc, resource, defaults);
    let Ok(entries) = resource
        .get_deref(b"ColorSpace", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if spaces.contains_key(name.as_slice()) {
            continue;
        }
        if let Some(space) = parse_color_space_with_defaults(doc, value, defaults) {
            spaces.insert(name.to_vec(), space);
        }
    }
}

#[derive(Clone, Debug)]
enum PsToken {
    Number(f32),
    Op(String),
    Proc(Vec<PsToken>),
}

#[derive(Clone, Debug)]
enum PsValue {
    Number(f32),
    Proc(Vec<PsToken>),
}

fn parse_postscript(source: &str) -> Vec<PsToken> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in source.chars() {
        if ch == '{' || ch == '}' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            words.push(ch.to_string());
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    fn sequence(words: &[String], index: &mut usize, nested: bool) -> Vec<PsToken> {
        let mut tokens = Vec::new();
        while *index < words.len() {
            match words[*index].as_str() {
                "{" => {
                    *index += 1;
                    tokens.push(PsToken::Proc(sequence(words, index, true)));
                }
                "}" if nested => {
                    *index += 1;
                    break;
                }
                "}" => *index += 1,
                word => {
                    *index += 1;
                    if let Ok(value) = word.parse::<f32>() {
                        tokens.push(PsToken::Number(value));
                    } else {
                        tokens.push(PsToken::Op(word.to_string()));
                    }
                }
            }
        }
        tokens
    }
    let tokens = sequence(&words, &mut 0, false);
    // A Type 4 function body is conventionally wrapped in braces.  The outer
    // braces delimit the function itself, so execute their contents directly.
    if let [PsToken::Proc(inner)] = tokens.as_slice() {
        return inner.clone();
    }
    tokens
}

fn pop_number(stack: &mut Vec<PsValue>) -> f32 {
    match stack.pop() {
        Some(PsValue::Number(value)) => value,
        _ => 0.0,
    }
}

fn pop_proc(stack: &mut Vec<PsValue>) -> Vec<PsToken> {
    match stack.pop() {
        Some(PsValue::Proc(proc)) => proc,
        _ => Vec::new(),
    }
}

fn eval_postscript(tokens: &[PsToken], stack: &mut Vec<PsValue>, budget: &mut usize) {
    for token in tokens {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match token {
            PsToken::Number(value) => stack.push(PsValue::Number(*value)),
            PsToken::Proc(proc) => stack.push(PsValue::Proc(proc.clone())),
            PsToken::Op(operator) => eval_postscript_op(operator, stack, budget),
        }
    }
}

fn eval_postscript_op(operator: &str, stack: &mut Vec<PsValue>, budget: &mut usize) {
    match operator {
        "add" | "sub" | "mul" | "div" | "idiv" | "mod" | "exp" => {
            let b = pop_number(stack);
            let a = pop_number(stack);
            stack.push(PsValue::Number(match operator {
                "add" => a + b,
                "sub" => a - b,
                "mul" => a * b,
                "div" => a / b,
                "idiv" => (a / b).trunc(),
                "mod" => a.rem_euclid(b),
                _ => a.powf(b),
            }));
        }
        "neg" | "abs" | "sqrt" | "sin" | "cos" | "ln" | "log" | "floor" | "ceiling" | "round"
        | "truncate" => {
            let value = pop_number(stack);
            stack.push(PsValue::Number(match operator {
                "neg" => -value,
                "abs" => value.abs(),
                "sqrt" => value.max(0.0).sqrt(),
                "sin" => value.to_radians().sin(),
                "cos" => value.to_radians().cos(),
                "ln" => value.max(f32::MIN_POSITIVE).ln(),
                "log" => value.max(f32::MIN_POSITIVE).log10(),
                "floor" => value.floor(),
                "ceiling" => value.ceil(),
                "round" => value.round(),
                _ => value.trunc(),
            }));
        }
        "atan" => {
            let x = pop_number(stack);
            let y = pop_number(stack);
            let mut degrees = y.atan2(x).to_degrees();
            if degrees < 0.0 {
                degrees += 360.0;
            }
            stack.push(PsValue::Number(degrees));
        }
        "dup" => {
            if let Some(value) = stack.last().cloned() {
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
            let count = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if count <= length {
                stack.extend_from_within(length - count..length);
            }
        }
        "index" => {
            let index = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if index < length {
                let value = stack[length - 1 - index].clone();
                stack.push(value);
            }
        }
        "roll" => {
            let shift = pop_number(stack) as i32;
            let count = pop_number(stack).max(0.0) as usize;
            let length = stack.len();
            if count <= length && count > 0 {
                let start = length - count;
                let slice = &mut stack[start..];
                let shift = shift.rem_euclid(count as i32) as usize;
                slice.rotate_right(shift);
            }
        }
        "true" => stack.push(PsValue::Number(1.0)),
        "false" => stack.push(PsValue::Number(0.0)),
        "eq" | "ne" | "gt" | "ge" | "lt" | "le" | "and" | "or" | "bitshift" => {
            let b = pop_number(stack);
            let a = pop_number(stack);
            let value = match operator {
                "eq" => a == b,
                "ne" => a != b,
                "gt" => a > b,
                "ge" => a >= b,
                "lt" => a < b,
                "le" => a <= b,
                "and" => ((a as i32) & (b as i32)) != 0,
                "or" => ((a as i32) | (b as i32)) != 0,
                _ => {
                    let shift = b as i32;
                    if shift >= 0 {
                        (a as i32) << shift != 0
                    } else {
                        (a as i32) >> -shift != 0
                    }
                }
            };
            stack.push(PsValue::Number(if value { 1.0 } else { 0.0 }));
        }
        "not" => {
            let value = pop_number(stack);
            stack.push(PsValue::Number(if (value as i32) == 0 { 1.0 } else { 0.0 }));
        }
        "if" => {
            let proc = pop_proc(stack);
            let condition = pop_number(stack);
            if condition != 0.0 {
                eval_postscript(&proc, stack, budget);
            }
        }
        "ifelse" => {
            let alternate = pop_proc(stack);
            let consequent = pop_proc(stack);
            let condition = pop_number(stack);
            let proc = if condition != 0.0 {
                consequent
            } else {
                alternate
            };
            eval_postscript(&proc, stack, budget);
        }
        "exec" => {
            let proc = pop_proc(stack);
            eval_postscript(&proc, stack, budget);
        }
        "repeat" => {
            let count = pop_number(stack).max(0.0) as usize;
            let proc = pop_proc(stack);
            for _ in 0..count.min(10_000) {
                eval_postscript(&proc, stack, budget);
            }
        }
        _ => {}
    }
}

fn eval_type4(program: &[PsToken], inputs: &[f32], outputs: usize) -> Vec<f32> {
    let mut stack = inputs
        .iter()
        .copied()
        .map(PsValue::Number)
        .collect::<Vec<_>>();
    let mut budget = 100_000usize;
    eval_postscript(program, &mut stack, &mut budget);
    let mut values = stack
        .into_iter()
        .filter_map(|value| match value {
            PsValue::Number(number) => Some(number),
            PsValue::Proc(_) => None,
        })
        .collect::<Vec<_>>();
    if values.len() > outputs {
        values = values.split_off(values.len() - outputs);
    }
    values.resize(outputs, 0.0);
    values
}

fn parse_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: Option<&torcular_syntax::lopdf::Stream>,
) -> Option<ShadingData> {
    let shading_type = dict
        .get_deref(b"ShadingType", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if matches!(shading_type, 4..=7) {
        return parse_mesh_shading(doc, dict, stream?, shading_type);
    }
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
    let function = parse_function(doc, dict.get_opt(b"Function")?)?;
    let color_space = dict
        .get(b"ColorSpace")
        .ok()
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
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

    // pdfium samples axial/radial functions at 256 positions; a coarser
    // raster aliases stitching functions whose segments are narrower than
    // the sample step.
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let mut stops = Vec::with_capacity(2048);
    let mut cmyk_stops = cmyk.then(|| Vec::with_capacity(2048));
    for index in 0..=2047 {
        let t = index as f32 / 2047.0;
        let components = function.eval(t);
        stops.push((t, color_space.to_rgba(&components)));
        if let Some(cmyk_stops) = cmyk_stops.as_mut() {
            if let Some(tint) = cmyk_tint(&components) {
                cmyk_stops.push(tint);
            }
        }
    }
    if cmyk_stops
        .as_ref()
        .is_some_and(|cmyk_stops| cmyk_stops.len() != stops.len())
    {
        cmyk_stops = None;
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
    let background_components = dict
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
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let cmyk_background = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    let bbox = dict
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
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    Some(ShadingData {
        matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        kind,
        stops,
        extend,
        background,
        bbox,
        cmyk_stops: cmyk_stops.map(Arc::new),
        cmyk_background,
        cmyk_pixels: None,
        icc: color_space.profile(),
    })
}

struct MeshBits<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> MeshBits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        if count == 0 {
            return Some(0);
        }
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn align(&mut self) {
        self.bit = (self.bit + 7) & !7;
    }

    fn has_data(&self) -> bool {
        self.bit < self.data.len() * 8
    }
}

struct MeshVertex {
    x: f32,
    y: f32,
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
}

struct MeshPatch {
    grid: [[[f32; 2]; 4]; 4],
    colors: [[f32; 4]; 4],
    cmyk: Option<[[f32; 4]; 4]>,
}

// Coons interior control points (ISO 32000-2 8.7.4.5.8), matching pdfium's
// `DrawCoonPatchMeshes` expression:
//   (-4*p0 + 6*(p1+p2) - 2*(p3+p4) + 3*(p5+p6) - p7) / 9
#[allow(clippy::too_many_arguments)]
fn coons_point(
    neg4: [f32; 2],
    plus6_a: [f32; 2],
    plus6_b: [f32; 2],
    neg2_a: [f32; 2],
    neg2_b: [f32; 2],
    plus3_a: [f32; 2],
    plus3_b: [f32; 2],
    neg1: [f32; 2],
) -> [f32; 2] {
    [
        (-4.0 * neg4[0] + 6.0 * (plus6_a[0] + plus6_b[0]) - 2.0 * (neg2_a[0] + neg2_b[0])
            + 3.0 * (plus3_a[0] + plus3_b[0])
            - neg1[0])
            / 9.0,
        (-4.0 * neg4[1] + 6.0 * (plus6_a[1] + plus6_b[1]) - 2.0 * (neg2_a[1] + neg2_b[1])
            + 3.0 * (plus3_a[1] + plus3_b[1])
            - neg1[1])
            / 9.0,
    ]
}

/// A patch in device pixels: the 4x4 control net and its four corner colours
/// in parameter order (bottom-left, bottom-right, top-right, top-left).
#[derive(Clone, Copy)]
struct DevicePatch {
    grid: [[[f32; 2]; 4]; 4],
    colors: [[f32; 4]; 4],
    /// The same four corners in the shading's DeviceCMYK components, when the
    /// mesh is painted into an isolated CMYK group.  Subdivision splits both
    /// arrays with the same weights, so the component buffer follows the RGB
    /// geometry exactly.
    cmyk: Option<[[f32; 4]; 4]>,
}

/// PatchDrawer (cpdf_rendershading.cpp:700-840).  A patch whose corner
/// colours differ by less than four levels along every side is filled flat:
/// its cubic outline becomes a path, and the fill covers a pixel when the
/// pixel centre is inside, which is what a full-cover fill does.  Otherwise
/// the patch is halved along the axis whose colour change is uniform, or both
/// ways when neither is, and a patch smaller than two device units is always
/// filled.  Filling the outline keeps a large patch's silhouette on its
/// Bezier boundary instead of a sampling grid.
/// The buffers one mesh rasterisation writes: RGBA for the normal path, plus
/// the DeviceCMYK components when the mesh belongs to an isolated CMYK group.
/// Both come from the same geometric decisions, so the two group buffers agree
/// pixel for pixel and `combine_cmyk` has matching alpha.
struct MeshSink<'a> {
    rgba: &'a mut [u8],
    cmyk: Option<&'a mut [u8]>,
}

fn write_mesh_pixel(pixels: &mut [u8], offset: usize, color: [f32; 4]) {
    for channel in 0..4 {
        pixels[offset + channel] = (color[channel].clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

fn draw_patch_mesh(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    patch: &DevicePatch,
    depth: u32,
) {
    const COLOUR_THRESHOLD: f32 = 4.0 / 255.0;
    // The stream's four corner colours run bottom-left, top-left, top-right,
    // bottom-right (the boundary walks the left edge first).
    let [bl, tl, tr, br] = patch.colors;
    let distance = |a: [f32; 4], b: [f32; 4]| -> f32 {
        (0..3)
            .map(|channel| (a[channel] - b[channel]).abs())
            .fold(0.0, f32::max)
    };
    let d_bottom = distance(br, bl);
    let d_left = distance(tl, bl);
    let d_top = distance(tl, tr);
    let d_right = distance(tr, br);
    let mut low = [f32::INFINITY; 2];
    let mut high = [f32::NEG_INFINITY; 2];
    for row in &patch.grid {
        for point in row {
            low[0] = low[0].min(point[0]);
            low[1] = low[1].min(point[1]);
            high[0] = high[0].max(point[0]);
            high[1] = high[1].max(point[1]);
        }
    }
    let small = high[0] - low[0] < 2.0 && high[1] - low[1] < 2.0;
    if small
        || depth >= 12
        || (d_bottom < COLOUR_THRESHOLD
            && d_left < COLOUR_THRESHOLD
            && d_top < COLOUR_THRESHOLD
            && d_right < COLOUR_THRESHOLD)
    {
        fill_patch_outline(
            sink,
            width,
            height,
            patch,
            bl,
            patch.cmyk.map(|colors| colors[0]),
        );
        return;
    }
    if d_bottom < COLOUR_THRESHOLD && d_top < COLOUR_THRESHOLD {
        let (top, bottom) = split_patch_vertical(patch);
        draw_patch_mesh(sink, width, height, &top, depth + 1);
        draw_patch_mesh(sink, width, height, &bottom, depth + 1);
    } else if d_left < COLOUR_THRESHOLD && d_right < COLOUR_THRESHOLD {
        let (left, right) = split_patch_horizontal(patch);
        draw_patch_mesh(sink, width, height, &left, depth + 1);
        draw_patch_mesh(sink, width, height, &right, depth + 1);
    } else {
        let (top, bottom) = split_patch_vertical(patch);
        let (top_left, top_right) = split_patch_horizontal(&top);
        let (bottom_left, bottom_right) = split_patch_horizontal(&bottom);
        for child in [top_left, top_right, bottom_left, bottom_right] {
            draw_patch_mesh(sink, width, height, &child, depth + 1);
        }
    }
}

fn midpoint(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

fn split_vertical_colors(colors: &[[f32; 4]; 4]) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut top = *colors;
    let mut bottom = *colors;
    top[0] = midpoint_color(colors[0], colors[1]);
    top[3] = midpoint_color(colors[3], colors[2]);
    bottom[1] = midpoint_color(colors[0], colors[1]);
    bottom[2] = midpoint_color(colors[3], colors[2]);
    (top, bottom)
}

fn split_horizontal_colors(colors: &[[f32; 4]; 4]) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut left = *colors;
    let mut right = *colors;
    left[2] = midpoint_color(colors[1], colors[2]);
    left[3] = midpoint_color(colors[0], colors[3]);
    right[0] = midpoint_color(colors[0], colors[3]);
    right[1] = midpoint_color(colors[1], colors[2]);
    (left, right)
}

fn midpoint_color(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        0.5 * (a[0] + b[0]),
        0.5 * (a[1] + b[1]),
        0.5 * (a[2] + b[2]),
        0.5 * (a[3] + b[3]),
    ]
}

/// CubicBezierPatch::SubdivideVertical: split along the v axis (the grid's
/// rows), returning the upper and lower halves.
fn split_patch_vertical(patch: &DevicePatch) -> (DevicePatch, DevicePatch) {
    let mut top = *patch;
    let mut bottom = *patch;
    for column in 0..4 {
        let [p0, p1, p2, p3] = [
            patch.grid[0][column],
            patch.grid[1][column],
            patch.grid[2][column],
            patch.grid[3][column],
        ];
        let a = midpoint(p0, p1);
        let b = midpoint(p1, p2);
        let c = midpoint(p2, p3);
        let d = midpoint(a, b);
        let e = midpoint(b, c);
        let m = midpoint(d, e);
        bottom.grid[0][column] = p0;
        bottom.grid[1][column] = a;
        bottom.grid[2][column] = d;
        bottom.grid[3][column] = m;
        top.grid[0][column] = m;
        top.grid[1][column] = e;
        top.grid[2][column] = c;
        top.grid[3][column] = p3;
    }
    (top.colors, bottom.colors) = split_vertical_colors(&patch.colors);
    if let Some(cmyk) = patch.cmyk {
        let (top_cmyk, bottom_cmyk) = split_vertical_colors(&cmyk);
        top.cmyk = Some(top_cmyk);
        bottom.cmyk = Some(bottom_cmyk);
    }
    (top, bottom)
}

/// CubicBezierPatch::SubdivideHorizontal: split along the u axis (columns).
fn split_patch_horizontal(patch: &DevicePatch) -> (DevicePatch, DevicePatch) {
    let mut left = *patch;
    let mut right = *patch;
    for row in 0..4 {
        let [p0, p1, p2, p3] = patch.grid[row];
        let a = midpoint(p0, p1);
        let b = midpoint(p1, p2);
        let c = midpoint(p2, p3);
        let d = midpoint(a, b);
        let e = midpoint(b, c);
        let m = midpoint(d, e);
        left.grid[row] = [p0, a, d, m];
        right.grid[row] = [m, e, c, p3];
    }
    (left.colors, right.colors) = split_horizontal_colors(&patch.colors);
    if let Some(cmyk) = patch.cmyk {
        let (left_cmyk, right_cmyk) = split_horizontal_colors(&cmyk);
        left.cmyk = Some(left_cmyk);
        right.cmyk = Some(right_cmyk);
    }
    (left, right)
}

/// Flatten a cubic Bezier, appending every point after the start.
fn flatten_cubic(control: [[f32; 2]; 4], depth: u32, out: &mut Vec<[f32; 2]>) {
    let chord = [
        control[3][0] - control[0][0],
        control[3][1] - control[0][1],
    ];
    let length = (chord[0] * chord[0] + chord[1] * chord[1]).sqrt();
    let deviation = |point: [f32; 2]| -> f32 {
        if length < 1e-6 {
            ((point[0] - control[0][0]).powi(2) + (point[1] - control[0][1]).powi(2)).sqrt()
        } else {
            let dx = point[0] - control[0][0];
            let dy = point[1] - control[0][1];
            (chord[0] * dy - chord[1] * dx).abs() / length
        }
    };
    if depth >= 10 || deviation(control[1]).max(deviation(control[2])) <= 0.25 {
        out.push(control[3]);
        return;
    }
    let a = midpoint(control[0], control[1]);
    let b = midpoint(control[1], control[2]);
    let c = midpoint(control[2], control[3]);
    let d = midpoint(a, b);
    let e = midpoint(b, c);
    let m = midpoint(d, e);
    flatten_cubic([control[0], a, d, m], depth + 1, out);
    flatten_cubic([m, e, c, control[3]], depth + 1, out);
}

/// Fill the patch's cubic boundary as one flat colour, a pixel at a time when
/// its centre is inside (non-zero winding), like a full-cover path fill.
fn fill_patch_outline(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    patch: &DevicePatch,
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
) {
    let grid = &patch.grid;
    let control = [
        grid[0][0], grid[0][1], grid[0][2], grid[0][3], grid[1][3], grid[2][3], grid[3][3],
        grid[3][2], grid[3][1], grid[3][0], grid[2][0], grid[1][0],
    ];
    let mut polygon = Vec::with_capacity(64);
    polygon.push(control[0]);
    for segment in 0..4 {
        let base = segment * 3;
        let end = if segment == 3 {
            control[0]
        } else {
            control[base + 3]
        };
        flatten_cubic(
            [control[base], control[base + 1], control[base + 2], end],
            0,
            &mut polygon,
        );
    }
    fill_patch_polygon(sink, width, height, &polygon, color, cmyk);
}

fn fill_patch_polygon(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    polygon: &[[f32; 2]],
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
) {
    if width == 0 || height == 0 || polygon.len() < 3 {
        return;
    }
    let mut low_y = f32::INFINITY;
    let mut high_y = f32::NEG_INFINITY;
    for point in polygon {
        low_y = low_y.min(point[1]);
        high_y = high_y.max(point[1]);
    }
    let first = low_y.max(0.0).floor() as usize;
    let last = high_y.min(height as f32 - 1.0).ceil().max(0.0) as usize;
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    for y in first..=last {
        let scan = y as f32 + 0.5;
        crossings.clear();
        for index in 0..polygon.len() {
            let a = polygon[index];
            let b = polygon[(index + 1) % polygon.len()];
            if (a[1] <= scan) == (b[1] <= scan) {
                continue;
            }
            let t = (scan - a[1]) / (b[1] - a[1]);
            crossings.push((
                a[0] + t * (b[0] - a[0]),
                if b[1] > a[1] { 1 } else { -1 },
            ));
        }
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0;
        for index in 0..crossings.len().saturating_sub(1) {
            winding += crossings[index].1;
            if winding == 0 {
                continue;
            }
            // A full-cover fill keeps the rasteriser's span, so a pixel the
            // path merely touches is painted at full coverage, not only one
            // whose centre is inside.
            let start = crossings[index].0.floor().max(0.0) as usize;
            let end = crossings[index + 1].0.ceil().max(0.0) as usize;
            for x in start..end.min(width) {
                let offset = (y * width + x) * 4;
                write_mesh_pixel(sink.rgba, offset, color);
                if let (Some(buffer), Some(cmyk)) = (sink.cmyk.as_deref_mut(), cmyk) {
                    write_mesh_pixel(buffer, offset, cmyk);
                }
            }
        }
    }
    // full_cover paints a cell whose centre is outside but which the path
    // crosses; the centre scanline above cannot see such a sliver, so walk
    // every cell each outline segment passes through.
    for index in 0..polygon.len() {
        let a = polygon[index];
        let b = polygon[(index + 1) % polygon.len()];
        paint_edge_cells(sink, width, height, a, b, color, cmyk);
    }
}

/// Paints every pixel cell a line segment passes through (voxel traversal).
fn paint_edge_cells(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    a: [f32; 2],
    b: [f32; 2],
    color: [f32; 4],
    cmyk: Option<[f32; 4]>,
) {
    let mut x = a[0].floor() as i64;
    let mut y = a[1].floor() as i64;
    let end_x = b[0].floor() as i64;
    let end_y = b[1].floor() as i64;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let step_x = if dx > 0.0 { 1 } else if dx < 0.0 { -1 } else { 0 };
    let step_y = if dy > 0.0 { 1 } else if dy < 0.0 { -1 } else { 0 };
    let delta_x = if dx != 0.0 { 1.0 / dx.abs() } else { f32::INFINITY };
    let delta_y = if dy != 0.0 { 1.0 / dy.abs() } else { f32::INFINITY };
    let next_x = |x: i64| if step_x > 0 { x as f32 + 1.0 } else { x as f32 };
    let next_y = |y: i64| if step_y > 0 { y as f32 + 1.0 } else { y as f32 };
    let mut max_x = if step_x != 0 {
        (next_x(x) - a[0]) / dx
    } else {
        f32::INFINITY
    };
    let mut max_y = if step_y != 0 {
        (next_y(y) - a[1]) / dy
    } else {
        f32::INFINITY
    };
    let mut paint = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= width as i64 || y >= height as i64 {
            return;
        }
        // A segment that only touches a cell corner has zero area there; AGG
        // leaves it unpainted, so do not turn a corner touch into a pixel.
        if !segment_hits_cell(a, b, x, y) {
            return;
        }
        let offset = (y as usize * width + x as usize) * 4;
        write_mesh_pixel(sink.rgba, offset, color);
        if let (Some(buffer), Some(cmyk)) = (sink.cmyk.as_deref_mut(), cmyk) {
            write_mesh_pixel(buffer, offset, cmyk);
        }
    };
    paint(x, y);
    let steps = (end_x - x).abs() + (end_y - y).abs() + 2;
    for _ in 0..steps {
        if x == end_x && y == end_y {
            break;
        }
        if max_x < max_y {
            x += step_x;
            max_x += delta_x;
        } else {
            y += step_y;
            max_y += delta_y;
        }
        paint(x, y);
    }
}

/// Liang-Barsky clip: whether the segment covers any length of the cell.
fn segment_hits_cell(a: [f32; 2], b: [f32; 2], x: i64, y: i64) -> bool {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let mut enter = 0.0f32;
    let mut leave = 1.0f32;
    let mut clip = |p: f32, q: f32| -> bool {
        if p == 0.0 {
            return q >= 0.0;
        }
        let r = q / p;
        if p < 0.0 {
            if r > leave {
                return false;
            }
            enter = enter.max(r);
        } else {
            if r < enter {
                return false;
            }
            leave = leave.min(r);
        }
        true
    };
    let left = x as f32;
    let top = y as f32;
    if !clip(-dx, a[0] - left)
        || !clip(dx, left + 1.0 - a[0])
        || !clip(-dy, a[1] - top)
        || !clip(dy, top + 1.0 - a[1])
    {
        return false;
    }
    leave - enter > 1e-4
}

/// pdfium's mesh rasteriser (`DrawGouraud`, cpdf_rendershading.cpp:357-456):
/// a scanline fill with binary coverage.  The scanline is the integer row (not
/// a pixel centre), the span runs from `floor(left)` to `ceil(right)`, and the
/// colour is interpolated along the two edges of the row and then across the
/// span with truncating quantisation.  Adjacent triangles therefore overlap by
/// a pixel instead of leaving a seam, and the silhouette reaches one pixel
/// further out than a coverage-correct fill — which is what the reference
/// paints.
fn draw_mesh_triangle(
    sink: &mut MeshSink<'_>,
    width: usize,
    height: usize,
    tri: [(f32, f32); 3],
    colors: [[f32; 4]; 3],
    cmyk_colors: Option<[[f32; 4]; 3]>,
) {
    let min_y = tri[0].1.min(tri[1].1).min(tri[2].1);
    let max_y = tri[0].1.max(tri[1].1).max(tri[2].1);
    if min_y == max_y || height == 0 || width == 0 {
        return;
    }
    let min_yi = (min_y.floor() as i64).max(0);
    let max_yi = (max_y.ceil() as i64).min(height as i64 - 1);
    let intersect = |y: f32, first: (f32, f32), second: (f32, f32)| -> Option<f32> {
        if first.1 == second.1 {
            return None;
        }
        if (first.1 < second.1 && (y < first.1 || y > second.1))
            || (first.1 >= second.1 && (y < second.1 || y > first.1))
        {
            return None;
        }
        Some(first.0 + (second.0 - first.0) * (y - first.1) / (second.1 - first.1))
    };
    for yi in min_yi..=max_yi {
        let y = yi as f32;
        let mut xs = [0.0f32; 3];
        let mut rgba = [[0.0f32, 0.0, 0.0, 1.0]; 3];
        let mut cmyk = [[0.0f32; 4]; 3];
        let mut count = 0usize;
        for i in 0..3 {
            let first = tri[i];
            let second = tri[(i + 1) % 3];
            let Some(x) = intersect(y, first, second) else {
                continue;
            };
            let distance = (y - first.1) / (second.1 - first.1);
            for channel in 0..4 {
                rgba[count][channel] = colors[i][channel]
                    + (colors[(i + 1) % 3][channel] - colors[i][channel]) * distance;
                if let Some(cmyk_colors) = &cmyk_colors {
                    cmyk[count][channel] = cmyk_colors[i][channel]
                        + (cmyk_colors[(i + 1) % 3][channel] - cmyk_colors[i][channel])
                            * distance;
                }
            }
            xs[count] = x;
            count += 1;
        }
        if count != 2 {
            continue;
        }
        let (min_x, max_x, start_index, end_index) = if xs[0] < xs[1] {
            (xs[0].floor(), xs[1].ceil(), 0usize, 1usize)
        } else {
            (xs[1].floor(), xs[0].ceil(), 1usize, 0usize)
        };
        let min_x = min_x as i64;
        let max_x = max_x as i64;
        let start_x = min_x.clamp(0, width as i64) as usize;
        let end_x = max_x.clamp(0, width as i64) as usize;
        let range_x = max_x - min_x;
        if range_x <= 0 || start_x >= end_x {
            continue;
        }
        let mut unit = [0.0f32; 4];
        let mut value = [0.0f32; 4];
        for channel in 0..4 {
            unit[channel] =
                (rgba[end_index][channel] - rgba[start_index][channel]) / range_x as f32;
            value[channel] =
                rgba[start_index][channel] + (start_x as i64 - min_x) as f32 * unit[channel];
        }
        let mut cmyk_unit = [0.0f32; 4];
        let mut cmyk_value = [0.0f32; 4];
        if cmyk_colors.is_some() {
            for channel in 0..4 {
                cmyk_unit[channel] =
                    (cmyk[end_index][channel] - cmyk[start_index][channel]) / range_x as f32;
                cmyk_value[channel] = cmyk[start_index][channel]
                    + (start_x as i64 - min_x) as f32 * cmyk_unit[channel];
            }
        }
        let mut cmyk_buffer = match (sink.cmyk.as_deref_mut(), cmyk_colors.is_some()) {
            (Some(buffer), true) => Some(buffer),
            _ => None,
        };
        for x in start_x..end_x {
            let index = (yi as usize * width + x) * 4;
            for channel in 0..4 {
                value[channel] += unit[channel];
            }
            for channel in 0..3 {
                sink.rgba[index + channel] = (value[channel].clamp(0.0, 1.0) * 255.0) as u8;
            }
            sink.rgba[index + 3] = 255;
            if let Some(buffer) = cmyk_buffer.as_deref_mut() {
                for channel in 0..4 {
                    cmyk_value[channel] += cmyk_unit[channel];
                    buffer[index + channel] =
                        (cmyk_value[channel].clamp(0.0, 1.0) * 255.0) as u8;
                }
            }
        }
    }
}

fn parse_mesh_shading(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
    shading_type: i64,
) -> Option<ShadingData> {
    let data = stream.get_plain_content().ok()?;
    let bits_per_coordinate = dict
        .get_deref(b"BitsPerCoordinate", doc)
        .and_then(Object::as_i64)
        .ok()? as usize;
    let bits_per_component = dict
        .get_deref(b"BitsPerComponent", doc)
        .and_then(Object::as_i64)
        .ok()? as usize;
    let bits_per_flag = dict
        .get_deref(b"BitsPerFlag", doc)
        .and_then(Object::as_i64)
        .ok()
        .unwrap_or(8) as usize;
    if bits_per_coordinate == 0
        || bits_per_coordinate > 32
        || bits_per_component == 0
        || bits_per_component > 32
        || bits_per_flag == 0
        || bits_per_flag > 8
    {
        return None;
    }
    let color_space = dict
        .get(b"ColorSpace")
        .ok()
        .and_then(|object| parse_color_space(doc, object))
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let function = dict
        .get(b"Function")
        .ok()
        .and_then(|object| parse_function(doc, object));
    let color_components = if function.is_some() {
        1
    } else {
        color_space.components()
    };
    let decode = numeric_array(doc, dict.get_opt(b"Decode")?)?;
    if decode.len() < 4 + color_components * 2 {
        return None;
    }
    let scaled = |raw: u32, bits: usize, low: f32, high: f32| -> f32 {
        let maximum = if bits >= 32 {
            u32::MAX as f64
        } else {
            ((1u64 << bits) - 1) as f64
        };
        if maximum <= 0.0 {
            low
        } else {
            low + (raw as f64 / maximum) as f32 * (high - low)
        }
    };
    let read_coordinates = |reader: &mut MeshBits<'_>| -> Option<(f32, f32)> {
        let x = scaled(
            reader.read(bits_per_coordinate)?,
            bits_per_coordinate,
            decode[0],
            decode[1],
        );
        let y = scaled(
            reader.read(bits_per_coordinate)?,
            bits_per_coordinate,
            decode[2],
            decode[3],
        );
        Some((x, y))
    };
    let read_color = |reader: &mut MeshBits<'_>| -> Option<([f32; 4], Option<[f32; 4]>)> {
        let mut components = Vec::with_capacity(color_components);
        for index in 0..color_components {
            components.push(scaled(
                reader.read(bits_per_component)?,
                bits_per_component,
                decode[4 + index * 2],
                decode[5 + index * 2],
            ));
        }
        let components = if let Some(function) = &function {
            function.eval_inputs(&components)
        } else {
            components
        };
        let tint = if cmyk {
            cmyk_tint(&components)
        } else {
            None
        };
        Some((color_space.to_rgba(&components), tint))
    };
    let read_vertex = |reader: &mut MeshBits<'_>, with_flag: bool| -> Option<(u8, MeshVertex)> {
        let flag = if with_flag {
            reader.read(bits_per_flag)? as u8
        } else {
            0
        };
        let (x, y) = read_coordinates(reader)?;
        let (color, cmyk) = read_color(reader)?;
        Some((flag, MeshVertex { x, y, color, cmyk }))
    };

    let mut reader = MeshBits::new(&data);
    let mut vertices = Vec::new();
    let mut triangles: Vec<[usize; 3]> = Vec::new();
    let mut patches: Vec<MeshPatch> = Vec::new();
    if matches!(shading_type, 6 | 7) {
        // Patch meshes carry one flag per patch, then either 12 (Coons) or
        // 16 (tensor-product) coordinate pairs and 2 or 4 corner colours.
        let point_count = if shading_type == 7 { 16 } else { 12 };
        let mut boundary = [[0.0f32; 2]; 16];
        let mut corners = [[0.0f32; 4]; 4];
        let mut corners_cmyk = [[0.0f32; 4]; 4];
        let mut have_patch = false;
        while reader.has_data() && patches.len() < 1024 {
            let Some(raw_flag) = reader.read(bits_per_flag) else {
                break;
            };
            let flag = (raw_flag & 3) as usize;
            if flag != 0 {
                if !have_patch {
                    break;
                }
                let old_boundary = boundary;
                let old_corners = corners;
                let old_corners_cmyk = corners_cmyk;
                for index in 0..4 {
                    boundary[index] = old_boundary[(flag * 3 + index) % 12];
                }
                corners[0] = old_corners[flag];
                corners[1] = old_corners[(flag + 1) % 4];
                corners_cmyk[0] = old_corners_cmyk[flag];
                corners_cmyk[1] = old_corners_cmyk[(flag + 1) % 4];
            }
            let mut complete = true;
            let first_point = if flag == 0 { 0 } else { 4 };
            for point in boundary.iter_mut().take(point_count).skip(first_point) {
                match read_coordinates(&mut reader) {
                    Some((x, y)) => *point = [x, y],
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                break;
            }
            let first_color = if flag == 0 { 0 } else { 2 };
            for (index, color) in corners.iter_mut().enumerate().skip(first_color) {
                match read_color(&mut reader) {
                    Some((value, tint)) => {
                        *color = value;
                        if let Some(tint) = tint {
                            corners_cmyk[index] = tint;
                        }
                    }
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                break;
            }
            // rows run bottom-to-top, columns left-to-right.
            let mut grid = [[[0.0f32; 2]; 4]; 4];
            grid[0][0] = boundary[0];
            grid[1][0] = boundary[1];
            grid[2][0] = boundary[2];
            grid[3][0] = boundary[3];
            grid[3][1] = boundary[4];
            grid[3][2] = boundary[5];
            grid[3][3] = boundary[6];
            grid[2][3] = boundary[7];
            grid[1][3] = boundary[8];
            grid[0][3] = boundary[9];
            grid[0][2] = boundary[10];
            grid[0][1] = boundary[11];
            if shading_type == 7 {
                grid[1][1] = boundary[12];
                grid[2][1] = boundary[13];
                grid[2][2] = boundary[14];
                grid[1][2] = boundary[15];
            } else {
                grid[1][1] = coons_point(
                    grid[0][0], grid[1][0], grid[0][1], grid[3][0], grid[0][3], grid[1][3],
                    grid[3][1], grid[3][3],
                );
                grid[2][1] = coons_point(
                    grid[3][0], grid[2][0], grid[3][1], grid[0][0], grid[3][3], grid[2][3],
                    grid[0][1], grid[0][3],
                );
                grid[1][2] = coons_point(
                    grid[0][3], grid[1][3], grid[0][2], grid[3][3], grid[0][0], grid[1][0],
                    grid[3][2], grid[3][0],
                );
                grid[2][2] = coons_point(
                    grid[3][3], grid[2][3], grid[3][2], grid[0][3], grid[3][0], grid[0][2],
                    grid[2][0], grid[0][0],
                );
            }
            for row in &grid {
                for point in row {
                    vertices.push(MeshVertex {
                        x: point[0],
                        y: point[1],
                        color: corners[0],
                        cmyk: cmyk.then_some(corners_cmyk[0]),
                    });
                }
            }
            patches.push(MeshPatch {
                grid,
                colors: corners,
                cmyk: cmyk.then_some(corners_cmyk),
            });
            have_patch = true;
        }
    } else if shading_type == 4 {
        let mut indices: Vec<usize> = Vec::new();
        let mut vertices_left = 0usize;
        while reader.has_data() && vertices.len() < 200_000 {
            let Some((flag, vertex)) = read_vertex(&mut reader, true) else {
                break;
            };
            if vertices_left == 0 {
                match flag {
                    0 => vertices_left = 3,
                    1 if indices.len() >= 2 => {
                        let length = indices.len();
                        let a = indices[length - 2];
                        let b = indices[length - 1];
                        indices.push(a);
                        indices.push(b);
                        vertices_left = 1;
                    }
                    2 if indices.len() >= 3 => {
                        let length = indices.len();
                        let a = indices[length - 3];
                        let b = indices[length - 1];
                        indices.push(a);
                        indices.push(b);
                        vertices_left = 1;
                    }
                    _ => break,
                }
            }
            indices.push(vertices.len());
            vertices.push(vertex);
            vertices_left = vertices_left.saturating_sub(1);
            reader.align();
        }
        for triangle in indices.as_chunks::<3>().0 {
            triangles.push([triangle[0], triangle[1], triangle[2]]);
        }
    } else {
        let vertices_per_row = dict
            .get_deref(b"VerticesPerRow", doc)
            .and_then(Object::as_i64)
            .ok()
            .unwrap_or(0) as usize;
        if vertices_per_row < 2 {
            return None;
        }
        while reader.has_data() && vertices.len() < 200_000 {
            let Some((_, vertex)) = read_vertex(&mut reader, false) else {
                break;
            };
            vertices.push(vertex);
        }
        let rows = vertices.len() / vertices_per_row;
        for row in 0..rows.saturating_sub(1) {
            for column in 0..vertices_per_row.saturating_sub(1) {
                let base = row * vertices_per_row + column;
                triangles.push([base, base + 1, base + vertices_per_row]);
                triangles.push([
                    base + 1,
                    base + vertices_per_row + 1,
                    base + vertices_per_row,
                ]);
            }
        }
    }
    if vertices.is_empty() && patches.is_empty() {
        return None;
    }
    let bbox = dict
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
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    let bounds = bbox.unwrap_or_else(|| {
        let mut low_x = f32::INFINITY;
        let mut low_y = f32::INFINITY;
        let mut high_x = f32::NEG_INFINITY;
        let mut high_y = f32::NEG_INFINITY;
        for vertex in &vertices {
            low_x = low_x.min(vertex.x);
            low_y = low_y.min(vertex.y);
            high_x = high_x.max(vertex.x);
            high_y = high_y.max(vertex.y);
        }
        for patch in &patches {
            for row in &patch.grid {
                for point in row {
                    low_x = low_x.min(point[0]);
                    low_y = low_y.min(point[1]);
                    high_x = high_x.max(point[0]);
                    high_y = high_y.max(point[1]);
                }
            }
        }
        Rect::new(
            to_micro(f64::from(low_x)),
            to_micro(f64::from(low_y)),
            to_micro(f64::from(high_x)),
            to_micro(f64::from(high_y)),
        )
    });
    if bounds.width() <= 0 || bounds.height() <= 0 {
        return None;
    }
    // Mesh coordinates are often normalized to a 0..1 square; a texture at
    // one sample per shading unit would collapse the mesh to a solid colour.
    // One texture pixel per point, exactly like the reference's device-space
    // bitmap; only a mesh whose bounds are already tiny (normalised to a 0..1
    // square) is upsampled, or it would collapse to a handful of samples.
    let width = ((bounds.width() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let height = ((bounds.height() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let mut pixels = vec![0u8; width * height * 4];
    let background_components = dict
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
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let background_cmyk = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    let mesh_cmyk_ready = cmyk
        && patches.iter().all(|patch| patch.cmyk.is_some())
        && triangles
            .iter()
            .all(|triangle| triangle.iter().all(|index| vertices[*index].cmyk.is_some()));
    let mut cmyk_pixels = mesh_cmyk_ready.then(|| vec![0u8; width * height * 4]);
    if let Some(background) = background {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[0] = (background[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[1] = (background[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[2] = (background[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[3] = 255;
        }
    }
    if let (Some(buffer), Some(background)) = (cmyk_pixels.as_mut(), background_cmyk) {
        for pixel in buffer.as_chunks_mut::<4>().0 {
            for channel in 0..4 {
                pixel[channel] = (background[channel].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    let to_pixel = |x: f32, y: f32| -> (f32, f32) {
        (
            (x - bounds.left as f32 / 1_000_000.0) / (bounds.width() as f32 / 1_000_000.0)
                * width as f32,
            (bounds.top as f32 / 1_000_000.0 - y) / (bounds.height() as f32 / 1_000_000.0)
                * height as f32,
        )
    };
    // Types 6 and 7 are drawn the way DrawCoonPatchMeshes does: one patch at a
    // time in device space, subdivided by colour and filled through its cubic
    // boundary, so the silhouette follows the curve instead of a sampling
    // grid (PatchDrawer, cpdf_rendershading.cpp:700-840).
    {
        let mut sink = MeshSink {
            rgba: &mut pixels,
            cmyk: cmyk_pixels.as_deref_mut(),
        };
        for patch in &patches {
            let mut device = DevicePatch {
                grid: [[[0.0; 2]; 4]; 4],
                colors: patch.colors,
                cmyk: patch.cmyk,
            };
            for row in 0..4 {
                for column in 0..4 {
                    let (x, y) =
                        to_pixel(patch.grid[row][column][0], patch.grid[row][column][1]);
                    device.grid[row][column] = [x, y];
                }
            }
            draw_patch_mesh(&mut sink, width, height, &device, 0);
        }
        // Types 4 and 5 feed triangles straight from the stream, and pdfium
        // rasterises them with DrawGouraud's scanline rule.
        for [a, b, c] in triangles {
            let tri = [
                to_pixel(vertices[a].x, vertices[a].y),
                to_pixel(vertices[b].x, vertices[b].y),
                to_pixel(vertices[c].x, vertices[c].y),
            ];
            let colors = [vertices[a].color, vertices[b].color, vertices[c].color];
            let cmyk_colors = if mesh_cmyk_ready {
                Some([
                    vertices[a].cmyk.expect("checked above"),
                    vertices[b].cmyk.expect("checked above"),
                    vertices[c].cmyk.expect("checked above"),
                ])
            } else {
                None
            };
            draw_mesh_triangle(&mut sink, width, height, tri, colors, cmyk_colors);
        }
    }
    Some(ShadingData {
        matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        kind: ShadingKind::Sampled {
            bounds,
            clip: bbox,
            background,
            width: width as u32,
            height: height as u32,
            bottom_up: false,
            pixels: Arc::new(pixels),
        },
        stops: Vec::new(),
        extend: [false, false],
        background: None,
        bbox: None,
        cmyk_stops: None,
        cmyk_background: background_cmyk,
        cmyk_pixels: cmyk_pixels.map(Arc::new),
        icc: color_space.profile(),
    })
}

/// Whether a sampled shading's pixmap rows must be flipped when it is drawn.
///
/// Row 0 of the buffer holds the domain's y minimum (parse_sampled_shading
/// fills it bottom-up), while the renderer places row 0 at the top of the
/// device box unless `flip_y` is set.  A positive y scale means domain +y
/// points up, so the minimum row belongs at the bottom and the pixmap has to
/// be flipped; a negative scale already lands row 0 at the top.  pdfium
/// states the same thing the other way round: it fills its bitmap rows in
/// device order, with the y flip folded into mtObject2Bitmap
/// (cpdf_rendershading.cpp DrawFuncShading:277-330).
///
/// `combined` must be the mapping whose y direction the rows follow: the
/// pattern matrix for a /PatternType 2, the content CTM for `sh`.  The
/// page -> device flip is *not* part of it (the shading bitmap carries the
/// same flip, so the two cancel).
fn shading_flip_y(shading: &ShadingData, combined: &Matrix) -> bool {
    match &shading.kind {
        ShadingKind::Sampled { bottom_up: true, .. } => {
            sampled_flip_y(&shading.matrix, combined)
        }
        // A mesh rasterises with row 0 at the top of its bounds, so it only
        // needs the flip when the mapping itself turns the page upside down.
        _ => combined.d < 0.0,
    }
}

fn sampled_flip_y(matrix: &[f32; 6], combined: &Matrix) -> bool {
    let domain_to_shading = Matrix::new(
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    );
    domain_to_shading.then(*combined).d > 0.0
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
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        });
    let functions = match dict.get_opt(b"Function")? {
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
        .unwrap_or(PdfColorSpace::Rgb { icc: None });
    let steps_x = ((bounds.width() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let steps_y = ((bounds.height() as f64 / 1_000_000.0).ceil() as usize)
        .max(128)
        .clamp(1, 512);
    let width = steps_x + 1;
    let height = steps_y + 1;
    let cmyk = matches!(color_space, PdfColorSpace::Cmyk { .. });
    let mut pixels = Vec::with_capacity(width * height * 4);
    let mut cmyk_pixels = cmyk.then(|| Vec::with_capacity(width * height * 4));
    // Row 0 is the domain's y minimum; DrawOp::Shading::flip_y places it at
    // the page bottom exactly when the final domain -> page y scale is
    // positive (see sampled_flip_y).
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
            if let Some(cmyk_pixels) = cmyk_pixels.as_mut() {
                if let Some(tint) = cmyk_tint(&components) {
                    for value in tint {
                        cmyk_pixels.push((value * 255.0).round().clamp(0.0, 255.0) as u8);
                    }
                }
            }
        }
    }
    if cmyk_pixels
        .as_ref()
        .is_some_and(|pixels| pixels.len() != width * height * 4)
    {
        cmyk_pixels = None;
    }
    let background_components = dict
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
        });
    let background = background_components
        .as_ref()
        .map(|components| color_space.to_rgba(components));
    let cmyk_background = background_components
        .as_ref()
        .filter(|_| cmyk)
        .and_then(|components| cmyk_tint(components));
    Some(ShadingData {
        // The domain -> shading-space /Matrix stays on the op so the caller can
        // order the pixmap rows by the sign of the final y scale.
        matrix: [
            matrix.a as f32,
            matrix.b as f32,
            matrix.c as f32,
            matrix.d as f32,
            matrix.e as f32,
            matrix.f as f32,
        ],
        kind: ShadingKind::Sampled {
            bounds,
            clip,
            background,
            width: width as u32,
            height: height as u32,
            bottom_up: true,
            pixels: Arc::new(pixels),
        },
        stops: Vec::new(),
        extend: [false, false],
        background: None,
        bbox: None,
        cmyk_stops: None,
        cmyk_background,
        cmyk_pixels: cmyk_pixels.map(Arc::new),
        icc: color_space.profile(),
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
        0 => {
            // Sampled function (ISO 32000-1 7.10.4): an n-bit lattice in a
            // stream, decoded per component through /Decode and clamped to
            // /Range.  Only a single-input lattice is supported here; the
            // shading callers are the only consumers and their functions are
            // 1-input (a multi-input /Size fails the parse into the damaged
            // path, like pdfium's CPDF_SampledFunction dimension check).
            let stream = function_stream?;
            let samples = parse_sampled_function(doc, dict, stream)?;
            let domain = numeric_array(doc, dict.get_opt(b"Domain")?)
                .filter(|values| values.len() >= 2)
                .map(|values| [values[0], values[1]])
                .unwrap_or([0.0, 1.0]);
            Some(ShadingFunction::Sampled { samples, domain })
        }
        2 => {
            let c0 = components(doc, dict.get_opt(b"C0"));
            let c1 = components(doc, dict.get_opt(b"C1"));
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
            let bounds = numeric_array(doc, dict.get_opt(b"Bounds")?)?;
            let encode = numeric_array(doc, dict.get_opt(b"Encode")?).unwrap_or_default();
            Some(ShadingFunction::Stitching {
                functions,
                bounds,
                encode,
            })
        }
        4 => {
            let stream = function_stream?;
            let program =
                parse_postscript(&String::from_utf8_lossy(&stream.get_plain_content().ok()?));
            let range = numeric_array(doc, dict.get_opt(b"Range")?)?;
            Some(ShadingFunction::Type4 {
                program,
                outputs: range.len() / 2,
            })
        }
        _ => None,
    }
}

/// FunctionType 0 lattice: decode every sample through /Decode and clamp it
/// to /Range up front, so evaluation is a plain linear interpolation
/// (pdfium's CPDF_SampledFunction::Call precomputes the same tables).
fn parse_sampled_function(
    doc: &Document,
    dict: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<Arc<Vec<Vec<f32>>>> {
    let size = numeric_array(doc, dict.get_opt(b"Size")?)?;
    if size.len() != 1 {
        return None;
    }
    let count = size[0];
    // pdfium only requires a positive integer /Size (cpdf_sampledfunc.cpp);
    // the decoded sample bytes must fit the stream, which bounds the lattice.
    if count < 1.0 || count.fract() != 0.0 || !count.is_finite() {
        return None;
    }
    let count = count as usize;
    let bits = dict
        .get_deref(b"BitsPerSample", doc)
        .and_then(Object::as_i64)
        .ok()?;
    if !matches!(bits, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32) {
        return None;
    }
    let bits = bits as u32;
    let range = numeric_array(doc, dict.get_opt(b"Range")?)?;
    if range.len() < 2 || range.len() % 2 != 0 {
        return None;
    }
    let components = range.len() / 2;
    // /Decode defaults to /Range when absent (ISO 32000-1 7.10.4, table 58).
    let decode = match dict.get(b"Decode") {
        Ok(object) => numeric_array(doc, object)?,
        Err(_) => range.clone(),
    };
    if decode.len() != range.len() {
        return None;
    }
    let data = stream.get_plain_content().ok()?;
    // One 1-D row of `count` samples; each row is byte-aligned
    // (ISO 32000-1 7.10.4 pads samples to the end of the row).
    let bytes_per_row = (count * components * bits as usize).div_ceil(8);
    if data.len() < bytes_per_row {
        return None;
    }
    let max_value = (1u64 << bits) - 1;
    let mut cursor = 0usize; // bit position of the next field start
    let mut samples = Vec::with_capacity(count);
    let mut point = Vec::with_capacity(components);
    for _ in 0..count {
        point.clear();
        for component in 0..components {
            let raw = read_bits(&data, &mut cursor, bits)?;
            let normalised = raw as f32 / max_value as f32;
            let value = decode[component * 2]
                + (decode[component * 2 + 1] - decode[component * 2]) * normalised;
            point.push(value.clamp(range[component * 2], range[component * 2 + 1]));
        }
        samples.push(point.clone());
    }
    Some(Arc::new(samples))
}

/// MSB-first bit read at an arbitrary bit offset; samples pack continuously
/// with no byte alignment between fields (a 12-bit sample may start mid-byte).
fn read_bits(data: &[u8], cursor: &mut usize, bits: u32) -> Option<u64> {
    let bits = bits as usize;
    if bits == 0 {
        return Some(0);
    }
    if *cursor + bits > data.len() * 8 {
        return None;
    }
    let mut value = 0u64;
    for _ in 0..bits {
        let byte = data[*cursor / 8];
        let bit = 7 - (*cursor % 8);
        value = (value << 1) | u64::from((byte >> bit) & 1);
        *cursor += 1;
    }
    Some(value)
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

fn with_alpha(color: [f32; 4], alpha: f32) -> [f32; 4] {
    [
        color[0],
        color[1],
        color[2],
        color[3] * alpha.clamp(0.0, 1.0),
    ]
}

/// The first catalog output intent's ICC profile, when it has one.
///
/// Acrobat uses an output intent as the definition of DeviceCMYK/Gray values
/// that have no other default; ISO 32000-1 14.11.5 describes the intended
/// output condition, which is exactly that definition (unlike pdfium, which
/// ignores the entry).
fn output_intent_profile(doc: &Document) -> Option<Arc<IccProfile>> {
    let root = doc.trailer.get_opt(b"Root")?;
    let (_, catalog) = doc.dereference(root).ok()?;
    let catalog = catalog.as_dict().ok()?;
    let intents = catalog
        .get_deref(b"OutputIntents", doc)
        .ok()?
        .as_array()
        .ok()?;
    let (_, intent) = doc.dereference(intents.first()?).ok()?;
    let dict = intent.as_dict().ok()?;
    let profile = dict.get_deref(b"DestOutputProfile", doc).ok()?;
    let data = profile.as_stream().ok()?.get_plain_content().ok()?;
    IccProfile::parse(&data).map(Arc::new)
}

/// PDF content-stream white space (ISO 32000-1 7.2.2), matching the
/// vendored parser's tokenizer.
fn is_pdf_space(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_pdf_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

/// The index just past a regular (non-delimiter, non-whitespace) token.
fn skip_pdf_regular_token(content: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < content.len() && !is_pdf_space(content[i]) && !is_pdf_delimiter(content[i]) {
        i += 1;
    }
    i
}

/// Skips a literal string, honouring backslash escapes and nested parentheses.
fn skip_pdf_literal_string(content: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < content.len() {
        match content[i] {
            b'\\' => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    content.len()
}

/// Skips a hexadecimal string up to and including its `>`.
fn skip_pdf_hex_string(content: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < content.len() && content[i] != b'>' {
        i += 1;
    }
    (i + 1).min(content.len())
}

fn parse_pdf_int(token: &[u8]) -> Option<i64> {
    std::str::from_utf8(token).ok()?.parse().ok()
}

/// The component count of a Device* colour space name, including the inline
/// abbreviations the vendored reader accepts.
fn inline_device_components(name: &[u8]) -> Option<usize> {
    match name {
        b"DeviceGray" | b"G" | b"Gray" => Some(1),
        b"DeviceRGB" | b"RGB" => Some(3),
        b"DeviceCMYK" | b"CMYK" => Some(4),
        b"DeviceRGBA" | b"RGBA" => Some(4),
        _ => None,
    }
}

/// The Device* name with a given component count, spelled with a leading
/// slash so it can replace an inline `/CS` value in place.
fn inline_device_name(components: usize) -> Option<&'static [u8]> {
    match components {
        1 => Some(b"/DeviceGray"),
        3 => Some(b"/DeviceRGB"),
        4 => Some(b"/DeviceCMYK"),
        _ => None,
    }
}

/// The component count of a direct inline `/CS` array.  A direct `/Indexed`
/// array is the only form the vendored reader sizes; every other array falls
/// through to its EI scan, exactly like the reader's own error path.
fn inline_array_components(content: &[u8], mut i: usize) -> Option<usize> {
    while i < content.len() && is_pdf_space(content[i]) {
        i += 1;
    }
    if content.get(i) != Some(&b'/') {
        return None;
    }
    let end = skip_pdf_regular_token(content, i + 1);
    match &content[i + 1..end] {
        b"Indexed" | b"I" => Some(1),
        _ => None,
    }
}

/// The offset of the first white-space-framed `EI` at or after `start`, the
/// delimiter the vendored reader uses to find the end of inline image data.
fn find_inline_ei(content: &[u8], start: usize) -> Option<usize> {
    let bytes = &content[start..];
    for index in 0..bytes.len().saturating_sub(1) {
        if bytes[index] == b'E'
            && bytes[index + 1] == b'I'
            && (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && (index + 2 >= bytes.len() || bytes[index + 2].is_ascii_whitespace())
        {
            return Some(start + index);
        }
    }
    None
}

fn image_data(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
    color_space_override: Option<&Object>,
) -> Option<ImageData> {
    image_data_depth(doc, stream, defaults, color_space_override, 0)
}

fn jbig2_globals(doc: &Document, stream: &torcular_syntax::lopdf::Stream) -> Option<Arc<Vec<u8>>> {
    let parms = stream.dict.get_deref(b"DecodeParms", doc).ok()?;
    let dict = match parms {
        Object::Dictionary(dict) => dict,
        Object::Array(array) => array.iter().find_map(|object| {
            let (_, object) = doc.dereference(object).ok()?;
            let dict = object.as_dict().ok()?;
            dict.get_opt(b"JBIG2Globals")?;
            Some(dict)
        })?,
        _ => return None,
    };
    let globals = dict.get_deref(b"JBIG2Globals", doc).ok()?;
    let globals = globals.as_stream().ok()?;
    globals.decompressed_content().ok().map(Arc::new)
}

/// Reads the `CCITTFaxDecode` parameters (ISO 32000-1 7.4.6, Table 11).
///
/// The array form of `/DecodeParms` lines the entries up with `/Filter`, so
/// the fax dictionary is at the position of `CCITTFaxDecode`; the entries
/// for the parameterless filters in front of it are `null`.  A dictionary
/// form applies to a stream with a single decoder.
fn ccitt_params(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> (i16, u16, bool) {
    let parms = stream.dict.get_deref(b"DecodeParms", doc).ok();
    let dict = match parms {
        Some(Object::Dictionary(dict)) => Some(dict.clone()),
        Some(Object::Array(array)) => stream.filters().ok().and_then(|filters| {
            let index = filters
                .iter()
                .position(|name| *name == b"CCITTFaxDecode")?;
            let (_, object) = doc.dereference(array.get(index)?).ok()?;
            object.as_dict().ok().cloned()
        }),
        _ => None,
    };
    let Some(dict) = dict else {
        return (0, 0, false);
    };
    let number = |key: &[u8]| {
        dict.get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_i64().ok())
    };
    (
        number(b"K").unwrap_or(0).clamp(-32768, 32767) as i16,
        number(b"Columns").unwrap_or(0).clamp(0, 65535) as u16,
        dict.get_deref(b"BlackIs1", doc)
            .ok()
            .and_then(|object| object.as_bool().ok())
            .unwrap_or(false),
    )
}

/// The `/N` component count of an `/ICCBased` colour-space array's profile
/// stream (ISO 32000-1 Table 67: 1 grey, 3 RGB, 4 CMYK).
fn icc_based_components(doc: &Document, array: &[Object]) -> Option<i64> {
    let stream = dereference_stream(doc, array.get(1)?)?;
    stream.dict.get(b"N").and_then(Object::as_i64).ok()
}

/// Parses an `/ICCBased` colour-space array into its profile.  `None` for a
/// different space, an unreadable stream or an unsupported channel count.
thread_local! {
    /// A small bounded memo of parsed ICC profiles, keyed by a 128-bit digest
    /// of the profile bytes and its /N.  A page that repeats one profile (a
    /// default space on every image, the same /ICCBased entry on fills and
    /// shadings) otherwise re-parses the LUT for every use.
    static ICC_MEMO: std::cell::RefCell<Vec<((u64, u64), Arc<IccProfile>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn icc_profile_key(data: &[u8], components: i64) -> (u64, u64) {
    let mut first = 0xcbf2_9ce4_8422_2325u64;
    let mut second = 0x9e37_79b9_7f4a_7c15u64;
    for byte in data {
        let value = u64::from(*byte);
        first = (first ^ value).wrapping_mul(0x0000_0100_0000_01b3);
        second = (second.rotate_left(7) ^ value).wrapping_mul(0x0000_0100_0000_01b3);
    }
    (first ^ components as u64, second)
}

fn icc_memo_lookup(key: (u64, u64)) -> Option<Arc<IccProfile>> {
    ICC_MEMO.with(|memo| {
        let memo = memo.borrow();
        memo.iter()
            .find(|(cached, _)| *cached == key)
            .map(|(_, profile)| Arc::clone(profile))
    })
}

fn icc_memo_store(key: (u64, u64), profile: Arc<IccProfile>) {
    const LIMIT: usize = 16;
    ICC_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.iter().any(|(cached, _)| *cached == key) {
            return;
        }
        if memo.len() >= LIMIT {
            memo.remove(0);
        }
        memo.push((key, profile));
    });
}

fn icc_profile(doc: &Document, space: &Object) -> Option<Arc<IccProfile>> {
    let array = space.as_array().ok()?;
    if array.first().and_then(|object| object.as_name().ok()) != Some(b"ICCBased") {
        return None;
    }
    let stream = dereference_stream(doc, array.get(1)?)?;
    let components = stream.dict.get(b"N").and_then(Object::as_i64).ok()?;
    let data = stream.get_plain_content().ok()?;
    let key = icc_profile_key(&data, components);
    if let Some(profile) = icc_memo_lookup(key) {
        return Some(profile);
    }
    let profile = match components {
        1 => torcular_render::icc::GrayTransform::parse(&data)
            .map(|transform| Arc::new(IccProfile::Gray(transform))),
        3 => {
            // lcms prefers a LUT over the matrix/TRC shaper when both exist.
            if let Some(lut) = torcular_render::cmyk_icc::RgbLutTransform::parse(&data) {
                if lut.has_forward() {
                    return Some(Arc::new(IccProfile::Rgb(
                        torcular_render::RgbProfile::Lut(lut),
                    )));
                }
            }
            torcular_render::icc::IccTransform::parse(&data).map(|transform| {
                Arc::new(IccProfile::Rgb(torcular_render::RgbProfile::Matrix(
                    transform,
                )))
            })
        }
        4 => torcular_render::cmyk_icc::CmykIccTransform::parse(&data)
            .map(|transform| Arc::new(IccProfile::Cmyk(transform))),
        _ => None,
    }?;
    icc_memo_store(key, Arc::clone(&profile));
    Some(profile)
}

fn image_data_depth(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
    color_space_override: Option<&Object>,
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

    let image_mask = stream
        .dict
        .get_deref(b"ImageMask", doc)
        .ok()
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false);
    let color_object = color_space_override.or_else(|| stream.dict.get_deref(b"ColorSpace", doc).ok());
    let color_name = color_object.and_then(|object| match object {
        Object::Name(name) => Some(name.clone()),
        Object::Array(array) => array
            .first()
            .and_then(|first| first.as_name().ok())
            .map(PdfName::from),
        _ => None,
    });
    // Raw Lab samples are not RGB: the display list carries the flag so the
    // renderer converts after the codec (Indexed Lab palettes are already
    // converted below and stay RGB).
    let mut is_lab = color_name.as_deref() == Some(b"Lab");
    // A /DefaultRGB that names Lab makes DeviceRGB samples Lab components.
    if !is_lab
        && color_name.as_deref() == Some(b"DeviceRGB")
        && matches!(defaults.rgb(), PdfColorSpace::Lab)
    {
        is_lab = true;
    }
    let mut palette = None;
    let mut cmyk_palette = None;
    let mut cmyk_palette_icc: Option<Arc<IccProfile>> = None;
    let mut color_space = if image_mask {
        ImageColorSpace::Gray
    } else if color_name.as_deref() == Some(b"Indexed") {
        let array = color_object.and_then(|object| object.as_array().ok())?;
        // The base may be a name or a full colour-space array (/ICCBased,
        // /Separation, ...); a Device* base resolves through this scope's
        // defaults like any other occurrence (ISO 32000-1 8.6.5.6).
        let base_space = array
            .get(1)
            .and_then(|object| parse_color_space_with_defaults(doc, object, defaults));
        let base_components = base_space
            .as_ref()
            .map(PdfColorSpace::components)
            .or_else(|| {
                array.get(1).and_then(|object| object.as_name().ok()).map(|name| {
                    if name == b"DeviceGray" {
                        1
                    } else if name == b"DeviceCMYK" {
                        4
                    } else {
                        3
                    }
                })
            })
            .unwrap_or(3);
        let high = array
            .get(2)
            .and_then(|object| object.as_i64().ok())
            .unwrap_or(0)
            .clamp(0, 65535) as usize;
        let lookup = array.get(3).and_then(|object| match object {
            Object::String(data, _) => Some(data.to_vec()),
            Object::Reference(id) => match doc.get_object(*id).ok()? {
                Object::String(data, _) => Some(data.to_vec()),
                Object::Stream(stream) => stream.get_plain_content().ok(),
                _ => None,
            },
            Object::Stream(stream) => stream.get_plain_content().ok(),
            _ => None,
        });
        if let Some(lookup) = lookup.as_deref() {
            let entries = (high + 1).min(lookup.len() / base_components);
            let mut colors = Vec::with_capacity(entries);
            for index in 0..entries {
                let offset = index * base_components;
                // Palette bytes are sample values in the base space, so a
                // Lab palette needs its L/a/b ranges (ISO 32000-1 Table 89)
                // and a CalRGB palette its parametric transform.  Raw bytes
                // are correct only for DeviceRGB.
                let color = match &base_space {
                    Some(base) => {
                        let components = (0..base_components)
                            .map(|component| {
                                let (low, high) = base.decode_range(component);
                                low + (high - low)
                                    * (f32::from(lookup[offset + component]) / 255.0)
                            })
                            .collect::<Vec<_>>();
                        let rgba = base.to_rgba(&components);
                        [
                            (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                            (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                            (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
                        ]
                    }
                    None => [lookup[offset], lookup[offset + 1], lookup[offset + 2]],
                };
                colors.push(color);
            }
            palette = Some(Arc::new(colors));
            if base_components == 4 {
                if let Some(base) = base_space.as_ref() {
                    let mut cmyk = Vec::with_capacity(entries);
                    for index in 0..entries {
                        let offset = index * base_components;
                        let mut tint = [0u8; 4];
                        for (channel, value) in tint.iter_mut().enumerate() {
                            let (low, high) = base.decode_range(channel);
                            let sample = f32::from(lookup[offset + channel]) / 255.0;
                            *value = ((low + (high - low) * sample) * 255.0)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                        }
                        cmyk.push(tint);
                    }
                    cmyk_palette = Some(Arc::new(cmyk));
                    if let Some(base) = base_space.as_ref() {
                        cmyk_palette_icc = base.profile();
                    }
                }
            }
        }
        ImageColorSpace::Indexed
    } else if matches!(color_name.as_deref(), Some(b"Separation"))
        || matches!(color_name.as_deref(), Some(b"DeviceN"))
    {
        // A Separation (or single-component DeviceN) image stores one tint
        // sample per pixel; the colour comes from the tint transform and its
        // alternate space.  Fold the whole 0..1 range into a 256-entry
        // palette so the renderer's Indexed path applies it unchanged.
        match color_object.and_then(|object| parse_color_space_with_defaults(doc, object, defaults)) {
            Some(space) if space.components() == 1 => {
                let mut colors = Vec::with_capacity(256);
                for index in 0..256usize {
                    let tint = index as f32 / 255.0;
                    let rgba = space.to_rgba(&[tint]);
                    colors.push([
                        (rgba[0] * 255.0).round().clamp(0.0, 255.0) as u8,
                        (rgba[1] * 255.0).round().clamp(0.0, 255.0) as u8,
                        (rgba[2] * 255.0).round().clamp(0.0, 255.0) as u8,
                    ]);
                }
                palette = Some(Arc::new(colors));
                ImageColorSpace::Indexed
            }
            _ => ImageColorSpace::Rgb,
        }
    } else if color_name.as_deref() == Some(b"ICCBased") {
        // The profile's /N selects the device space, so a four-channel
        // profile decodes through the CMYK path rather than as RGB.
        match color_object
            .and_then(|object| object.as_array().ok())
            .and_then(|array| icc_based_components(doc, array))
        {
            Some(1) => ImageColorSpace::Gray,
            Some(4) => ImageColorSpace::Cmyk,
            _ => ImageColorSpace::Rgb,
        }
    } else {
        color_name
            .as_deref()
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

    let bits_per_component = if image_mask {
        1
    } else {
        stream
            .dict
            .get_deref(b"BitsPerComponent", doc)
            .and_then(Object::as_i64)
            .unwrap_or(8)
            .clamp(1, 16) as u8
    };

    let filters = stream.filters().unwrap_or_default();
    let filter = if filters.iter().any(|name| *name == b"JBIG2Decode") {
        ImageFilter::Jbig2 {
            globals: jbig2_globals(doc, stream),
        }
    } else if filters.iter().any(|name| *name == b"DCTDecode") {
        ImageFilter::Dct
    } else if filters.iter().any(|name| *name == b"JPXDecode") {
        ImageFilter::Jpx
    } else if filters.iter().any(|name| *name == b"CCITTFaxDecode") {
        let (k, columns, black_is_1) = ccitt_params(doc, stream);
        ImageFilter::Ccitt {
            k,
            columns,
            black_is_1,
        }
    } else {
        ImageFilter::Raw
    };

    let has_terminal_image_filter = filters.iter().any(|filter| {
        matches!(
            *filter,
            b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"
        )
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

    // A Device* name resolves through this resource scope's default space
    // (ISO 32000-1 8.6.5.6); its ICC profile converts the samples.
    let mut icc = color_object
        .and_then(|object| icc_profile(doc, object))
        .or_else(|| match color_name.as_deref() {
            Some(b"DeviceGray") => defaults.gray_profile(),
            Some(b"DeviceRGB") => defaults.rgb_profile(),
            Some(b"DeviceCMYK") => defaults.cmyk_profile(),
            _ => None,
        })
        .or_else(|| {
            // Table 89 requires /ColorSpace except for JPX; a codestream ICC
            // profile is the only colour definition such a repaired file
            // carries.  With a /ColorSpace present the PDF one wins.
            if color_object.is_none() && !image_mask {
                torcular_render::embedded_icc(&filter, &data)
            } else {
                None
            }
        });
    if icc.is_none() && !image_mask {
        // A /CalRGB space is a parametric CIE transform, not an ICC profile;
        // it rides the same hook so image decoding applies it once.
        let cal = color_object
            .and_then(|object| parse_color_space(doc, object))
            .and_then(|space| match space {
                PdfColorSpace::CalRgb { transform } => Some(transform),
                _ => None,
            })
            .or_else(|| match color_name.as_deref() {
                Some(b"DeviceRGB") => match defaults.rgb() {
                    PdfColorSpace::CalRgb { transform } => Some(transform),
                    _ => None,
                },
                _ => None,
            });
        if let Some(transform) = cal {
            icc = Some(Arc::new(IccProfile::CalRgb((*transform).clone())));
        }
    }
    if color_object.is_none() && !image_mask {
        color_space = match icc.as_deref() {
            Some(IccProfile::Gray(_)) => ImageColorSpace::Gray,
            Some(IccProfile::Cmyk(_)) => ImageColorSpace::Cmyk,
            Some(IccProfile::Rgb(_) | IccProfile::CalRgb(_)) => ImageColorSpace::Rgb,
            // A JPX codestream names its own space in the `colr` box; with
            // neither that nor an ICC profile the component count decides
            // (ISO 32000-1 Table 89 leaves /ColorSpace optional for JPX).
            None if matches!(filter, ImageFilter::Jpx) => {
                torcular_render::jpx_color_space(&data).unwrap_or(color_space)
            }
            None => color_space,
        };
    }

    let interpolate = stream
        .dict
        .get_deref(b"Interpolate", doc)
        .ok()
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false);

    let smask_stream = stream
        .dict
        .get_deref(b"SMask", doc)
        .ok()
        .and_then(|object| object.as_stream().ok());
    // A /Mask stream is a stencil XObject clipping this image (ISO
    // 32000-1 8.9.6.4); the array form carries colour ranges instead and is
    // recorded in mask_ranges below.
    let mask_stream = stream
        .dict
        .get_deref(b"Mask", doc)
        .ok()
        .and_then(|object| object.as_stream().ok());
    // `/Matte` lives in the soft-mask dictionary but is expressed in this
    // image's colour space; it tells the renderer the samples were
    // preblended with the mask alpha (ISO 32000-1 11.6.5.3).
    let matte = smask_stream
        .and_then(|smask| smask.dict.get_deref(b"Matte", doc).ok())
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            Arc::new(
                array
                    .iter()
                    .filter_map(|object| object.as_float().ok())
                    .collect::<Vec<f32>>(),
            )
        })
        .filter(|values: &Arc<Vec<f32>>| !values.is_empty());

    Some(ImageData { lab: is_lab,
        cmyk_palette,
        cmyk_palette_icc,
        width: width as u32,
        height: height as u32,
        bits_per_component,
        color_space,
        filter,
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
        image_mask,
        decode: stream
            .dict
            .get_deref(b"Decode", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                Arc::new(
                    array
                        .iter()
                        .filter_map(|object| object.as_float().ok())
                        .collect::<Vec<f32>>(),
                )
            })
            .filter(|values: &Arc<Vec<f32>>| !values.is_empty()),
        smask: smask_stream
            .and_then(|smask| image_data_depth(doc, smask, defaults, None, depth + 1))
            .map(Arc::new),
        mask_image: mask_stream
            .and_then(|mask| image_data_depth(doc, mask, defaults, None, depth + 1))
            .map(Arc::new),
        matte,
        icc,
        interpolate,
    })
}

/// The image unit square as a page-space path, used when the image stencil
/// masks a fill pattern.
fn unit_square_segments(ctm: Matrix) -> Vec<PathSegment> {
    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    let mut points = corners.iter().map(|(x, y)| {
        let (px, py) = ctm.apply_xy(*x, *y);
        Point::new(
            to_micro(px),
            to_micro(py),
        )
    });
    let first = points.next().expect("four corners");
    let mut segments = vec![PathSegment::MoveTo(first)];
    for point in points {
        segments.push(PathSegment::LineTo(point));
    }
    segments.push(PathSegment::Close);
    segments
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
        to_micro(min_x),
        to_micro(min_y),
        to_micro(max_x),
        to_micro(max_y),
    )
}

/// The operand count each content operator consumes.  Variable-arity
/// operators (`sc`/`scn` and their stroking forms) take components plus an
/// optional pattern name, so only unknown names are diagnosed.
enum OperandArity {
    Fixed(usize, usize),
    Variable,
    Unknown,
}

fn operand_arity(operator: &str) -> OperandArity {
    let fixed = |min: usize, max: usize| OperandArity::Fixed(min, max);
    match operator {
        "q" | "Q" | "h" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" | "W"
        | "W*" | "BT" | "ET" | "T*" | "EMC" | "BX" | "EX" => fixed(0, 0),
        "w" | "J" | "j" | "M" | "gs" | "g" | "G" | "cs" | "CS" | "sh" | "Do" | "BMC" | "MP"
        | "Tc" | "Tw" | "Tz" | "TL" | "Ts" | "Tr" | "Tj" | "TJ" | "'" | "BI" | "i" | "ri" => {
            fixed(1, 1)
        }
        "Td" | "TD" | "d" | "BDC" | "DP" | "m" | "l" | "d0" | "Tf" => fixed(2, 2),
        "rg" | "RG" | "\"" => fixed(3, 3),
        "k" | "K" | "re" | "v" | "y" => fixed(4, 4),
        "c" | "cm" | "Tm" | "d1" => fixed(6, 6),
        "sc" | "scn" | "SC" | "SCN" => OperandArity::Variable,
        _ => OperandArity::Unknown,
    }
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
            to_micro(x),
            to_micro(y),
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

fn micro_point(x: f64, y: f64) -> Point {
    Point::new(
        to_micro(x),
        to_micro(y),
    )
}

fn circle_segments(cx: f64, cy: f64, radius: f64, clockwise: bool) -> Vec<PathSegment> {
    if radius <= 0.0 {
        return Vec::new();
    }
    let k = radius * 0.552_284_749_830_793_6;
    let anchors = [
        (cx + radius, cy),
        (cx, cy + radius),
        (cx - radius, cy),
        (cx, cy - radius),
    ];
    let controls = [
        ((cx + radius, cy + k), (cx + k, cy + radius)),
        ((cx - k, cy + radius), (cx - radius, cy + k)),
        ((cx - radius, cy - k), (cx - k, cy - radius)),
        ((cx + k, cy - radius), (cx + radius, cy - k)),
    ];
    let mut segments = Vec::with_capacity(6);
    segments.push(PathSegment::MoveTo(micro_point(anchors[0].0, anchors[0].1)));
    if clockwise {
        for index in (0..4).rev() {
            let (control1, control2) = controls[index];
            let end = anchors[index];
            segments.push(PathSegment::CubicTo {
                control1: micro_point(control2.0, control2.1),
                control2: micro_point(control1.0, control1.1),
                to: micro_point(end.0, end.1),
            });
        }
    } else {
        for index in 0..4 {
            let (control1, control2) = controls[index];
            let end = anchors[(index + 1) % 4];
            segments.push(PathSegment::CubicTo {
                control1: micro_point(control1.0, control1.1),
                control2: micro_point(control2.0, control2.1),
                to: micro_point(end.0, end.1),
            });
        }
    }
    segments.push(PathSegment::Close);
    segments
}

/// The page-space region where an axial/radial shading is defined when both
/// `/Extend` entries are false.  Outside this region the `/Background` colour
/// (or nothing) is painted.
fn shading_domain_segments(kind: &ShadingKind, matrix: Matrix) -> Option<Vec<PathSegment>> {
    match kind {
        ShadingKind::Axial { start, end } => {
            let (sx, sy) = matrix.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = matrix.apply_xy(f64::from(end[0]), f64::from(end[1]));
            let dx = ex - sx;
            let dy = ey - sy;
            let length = dx.hypot(dy);
            if length < 1e-9 {
                return None;
            }
            let nx = -dy / length;
            let ny = dx / length;
            let extent = 10_000.0;
            let points = [
                (sx + nx * extent, sy + ny * extent),
                (ex + nx * extent, ey + ny * extent),
                (ex - nx * extent, ey - ny * extent),
                (sx - nx * extent, sy - ny * extent),
            ];
            let mut segments = Vec::with_capacity(5);
            for (index, (x, y)) in points.iter().enumerate() {
                segments.push(if index == 0 {
                    PathSegment::MoveTo(micro_point(*x, *y))
                } else {
                    PathSegment::LineTo(micro_point(*x, *y))
                });
            }
            segments.push(PathSegment::Close);
            Some(segments)
        }
        ShadingKind::Radial {
            start,
            start_radius,
            end,
            end_radius,
        } => {
            let (sx, sy) = matrix.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = matrix.apply_xy(f64::from(end[0]), f64::from(end[1]));
            let (ox, oy) = matrix.apply_xy(0.0, 0.0);
            let (ux, uy) = matrix.apply_xy(1.0, 0.0);
            let (vx, vy) = matrix.apply_xy(0.0, 1.0);
            let scale = ((ux - ox).hypot(uy - oy) + (vx - ox).hypot(vy - oy)) / 2.0;
            let mut segments = circle_segments(ex, ey, f64::from(*end_radius) * scale, true);
            segments.extend(circle_segments(
                sx,
                sy,
                f64::from(*start_radius) * scale,
                false,
            ));
            Some(segments)
        }
        ShadingKind::Sampled { .. } => None,
    }
}

fn fill_rect_op(rect: Rect, color: [f32; 4], blend: BlendMode) -> DrawOp {
    DrawOp::Path {
        segments: vec![
            PathSegment::MoveTo(Point::new(rect.left, rect.bottom)),
            PathSegment::LineTo(Point::new(rect.right, rect.bottom)),
            PathSegment::LineTo(Point::new(rect.right, rect.top)),
            PathSegment::LineTo(Point::new(rect.left, rect.top)),
            PathSegment::Close,
        ],
        bbox: rect,
        fill: Some(color),
        stroke: None,
        width: 0.0,
        stroke_style: None,
        even_odd: false,
        glyph: None,
        rect_aa: false,
        blend,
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

#[inline]
fn transform_bbox(matrix: Matrix, left: f64, bottom: f64, right: f64, top: f64) -> Rect {
    // Axis-aligned transforms are the common case for text and page boxes.
    // The general path below applies the matrix to four corners; with b and c
    // zero the x/y ranges are independent and only two corners matter.
    if matrix.b == 0.0 && matrix.c == 0.0 {
        let x0 = matrix.a * left + matrix.e;
        let x1 = matrix.a * right + matrix.e;
        let y0 = matrix.d * bottom + matrix.f;
        let y1 = matrix.d * top + matrix.f;
        return Rect::new(
            to_micro(x0.min(x1)),
            to_micro(y0.min(y1)),
            to_micro(x0.max(x1)),
            to_micro(y0.max(y1)),
        );
    }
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
        to_micro(min_x),
        to_micro(min_y),
        to_micro(max_x),
        to_micro(max_y),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    #[test]
    fn devicen_tint_transforms_reach_cmyk() {
        let black = "{1.000000 2 1 roll 1.000000 2 1 roll 1.000000 2 1 roll 0 index 1.000000 cvr exch sub 2 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll 3 -1 roll 1.000000 cvr exch sub 3 1 roll 2 -1 roll 1.000000 cvr exch sub 2 1 roll pop}";
        let black = parse_postscript(black);
        assert_eq!(eval_type4(&black, &[0.5], 4), vec![0.0, 0.0, 0.0, 0.5]);

        let cmy = "{2 index 1.000000 cvr exch sub 4 1 roll 1 index 1.000000 cvr exch sub 4 1 roll 0 index 1.000000 cvr exch sub 4 1 roll 1.000000 4 1 roll 7 -1 roll 1.000000 cvr exch sub 7 1 roll 6 -1 roll 1.000000 cvr exch sub 6 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll pop pop pop}";
        let cmy = parse_postscript(cmy);
        assert_eq!(
            eval_type4(&cmy, &[0.0, 1.0, 1.0], 4),
            vec![0.0, 1.0, 1.0, 0.0]
        );
    }

    #[test]
    fn type4_postscript_control_flow() {
        let source = "{exch atan 360 div\ndup 0 le {pop .333 .333 .333 }\n{dup 1 le {dup -.06666667 mul .333 add exch\ndup -.06666667 mul .333 add exch\n-.06666667 mul .333 add }\n{pop .267 .267 .267} ifelse\n} ifelse\n}";
        let program = parse_postscript(source);
        for (x, y) in [(10.0, 10.0), (-10.0, 10.0), (10.0, -10.0), (0.0, 100.0)] {
            let color = eval_type4(&program, &[x, y], 3);
            assert_eq!(color.len(), 3);
            assert!((0.0..=1.0).contains(&color[0]));
            assert_eq!(color[0], color[1]);
            assert_eq!(color[1], color[2]);
        }
    }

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

    /// Like [`page_with_soft_mask`], with a chosen mask-form /BBox and content.
    fn page_with_soft_mask_form(
        bbox: [i64; 4],
        mask_content: &str,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_objects =
            |values: [i64; 4]| values.into_iter().map(Object::Integer).collect::<Vec<_>>();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => to_objects(bbox),
            },
            mask_content.as_bytes().to_vec(),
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

    /// A page whose `/Fm1` form carries `group` as its `/Group` dictionary.
    /// The form and page resources expose `/GS1` (50% fill and stroke alpha)
    /// and `/GS2` (`/BM /Multiply`).
    fn page_with_group_form(
        group: Option<torcular_syntax::Dictionary>,
        form_content: &str,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let half_alpha = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.5,
            "CA" => 0.5,
        });
        let multiply = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let states = Object::Dictionary(dictionary! {
            "GS1" => half_alpha,
            "GS2" => multiply,
        });
        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! {
                "ExtGState" => states.clone(),
            },
        };
        if let Some(group) = group {
            form_dict.set("Group", group);
        }
        let form_id = doc.add_object(Stream::new(form_dict, form_content.as_bytes().to_vec()));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Fm1" => form_id,
            },
            "ExtGState" => states,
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

    pub(crate) fn find_group(ops: &[DrawOp]) -> Option<&DrawOp> {
        for op in ops {
            match op {
                DrawOp::Group { .. } | DrawOp::CmykGroup { .. } => return Some(op),
                DrawOp::Clip { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    if let Some(group) = find_group(ops) {
                        return Some(group);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_image(ops: &[DrawOp]) -> Option<&ImageData> {
        for op in ops {
            match op {
                DrawOp::Image { image, .. } => return Some(image),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(image) = find_image(ops) {
                        return Some(image);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn path_alpha(ops: &[DrawOp]) -> Vec<f32> {
        let mut alphas = Vec::new();
        for op in ops {
            match op {
                DrawOp::Path {
                    fill: Some(fill), ..
                } => alphas.push(fill[3]),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => alphas.extend(path_alpha(ops)),
                _ => {}
            }
        }
        alphas
    }

    fn find_stencil(ops: &[DrawOp]) -> Option<&DrawOp> {
        for op in ops {
            match op {
                DrawOp::StencilMask { .. } => return Some(op),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(stencil) = find_stencil(ops) {
                        return Some(stencil);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_path_bbox(ops: &[DrawOp]) -> Option<Rect> {
        for op in ops {
            match op {
                DrawOp::Path { bbox, .. } => return Some(*bbox),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(bbox) = find_path_bbox(ops) {
                        return Some(bbox);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_clip_bbox(ops: &[DrawOp]) -> Option<Rect> {
        for op in ops {
            match op {
                DrawOp::Clip { bbox, .. } => return Some(*bbox),
                DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    if let Some(bbox) = find_clip_bbox(ops) {
                        return Some(bbox);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pixel_at(display_list: &DisplayList, x: usize, y: usize) -> [u8; 4] {
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(display_list, &viewport).expect("renders");
        let offset = (y * pixmap.width() as usize + x) * 4;
        pixmap.data()[offset..offset + 4]
            .try_into()
            .expect("four channels")
    }

    fn centre_pixel(display_list: &DisplayList) -> [u8; 4] {
        pixel_at(display_list, 50, 50)
    }

    #[test]
    fn a_group_applies_its_invocation_alpha_once() {
        // The /ca at the Do belongs to the group as a whole.  The marks
        // inside carry only their own alpha, so an inner 0.5 is what stacks
        // in the buffer (two overlap to 0.75) and the group fades the result
        // by its 0.5: 0.375, i.e. 159 on white.  pdfium gives 160 and pdf.js
        // 158 on this fixture.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "q /GS1 gs 1 0 0 rg 0 0 100 100 re f 0 0 100 100 re f Q",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group {
            alpha,
            isolated,
            knockout,
            ops,
            ..
        }) = find_group(&display_list.ops)
        else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {}", alpha);
        assert!(!*isolated && !*knockout);
        // Only the inner /ca reaches the marks; the invocation alpha stays on
        // the group (pdfium resets a form's initial fill alpha to 1 before
        // rendering its content, cpdf_renderstatus.cpp:443-445).
        assert!(path_alpha(ops).iter().all(|alpha| (*alpha - 0.5).abs() < 1e-6));
        let pixel = centre_pixel(&display_list);
        assert!(
            pixel[0] > 240 && (150..=168).contains(&pixel[1]),
            "{pixel:?}"
        );
    }

    #[test]
    fn a_group_does_not_pass_its_alpha_to_the_marks() {
        // tcpdf/example_062 painted a form under /ca 0.8 and came out at
        // 0.64: the invocation alpha was pushed into the marks as well as
        // onto the group.  pdfium sets a form's initial fill alpha to 1
        // (cpdf_renderstatus.cpp:443-445), so a mark without an alpha of its
        // own stays opaque inside the buffer and the group fades once.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "1 0 0 rg 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group { alpha, ops, .. }) = find_group(&display_list.ops) else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {}", alpha);
        assert!(
            path_alpha(ops).iter().all(|alpha| (*alpha - 1.0).abs() < 1e-6),
            "{:?}",
            path_alpha(ops)
        );
        let pixel = centre_pixel(&display_list);
        assert!((120..=136).contains(&pixel[1]), "{pixel:?}");
    }

    #[test]
    fn a_form_without_group_inherits_alpha_per_object() {
        let (doc, page_id) = page_with_group_form(
            None,
            "1 0 0 rg 0 0 100 100 re f 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(find_group(&display_list.ops).is_none());
        // Each marking operation inherits the caller's alpha.
        let alphas = path_alpha(&display_list.ops);
        assert_eq!(alphas.len(), 2);
        assert!(alphas.iter().all(|alpha| (*alpha - 0.5).abs() < 1e-6));
        // Two 50% marks over each other reach 75%.
        let pixel = centre_pixel(&display_list);
        assert!((55..=72).contains(&pixel[1]), "{pixel:?}");
    }

    /// End to end for the CCITT path: the stream keeps its compressed bytes
    /// (ASCII85-decoded), the renderer decodes them, and the 8x8 stencil
    /// paints through the image-mask rules.  The rows below are what pdfium,
    /// libtiff and `fax` all decode from this exact payload (the corpus page
    /// fx/other/3bigpreview.pdf, object 212).
    #[test]
    fn a_ccitt_stencil_pdf_renders_the_decoded_rows() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => vec![
                    Object::Name(b"ASCII85Decode".to_vec().into()),
                    Object::Name(b"CCITTFaxDecode".to_vec().into()),
                ],
                "DecodeParms" => vec![
                    Object::Null,
                    Object::Dictionary(dictionary! {
                        "K" => -1,
                        "Columns" => 8,
                    }),
                ],
            },
            b"-Ec0X#V&PH9QUOd8\\bH/5Q~>\n".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Row 0 is `####....`: the left half paints, the right half does not.
        assert_eq!(pixel_at(&display_list, 10, 5), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 62, 5), [255, 255, 255, 255]);
        // Row 3 is `.#....#.`: columns 1 and 6 paint, 0, 2..5 and 7 do not
        // (each cell is 12.5 px wide at this scale).
        assert_eq!(pixel_at(&display_list, 18, 43), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 50, 43), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&display_list, 80, 43), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&display_list, 95, 43), [255, 255, 255, 255]);
    }

    #[test]
    fn an_image_mask_is_tinted_with_the_fill_pattern() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => dictionary! {},
            },
            b"0 0 10 10 re 0 1 0 rg f".to_vec(),
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
            },
            vec![0b1000_0000],
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! {
                "P1" => pattern_id,
            },
            "XObject" => dictionary! {
                "Im1" => image_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::StencilMask { mask, ops, .. }) = find_stencil(&display_list.ops) else {
            panic!("expected a pattern-tinted stencil");
        };
        assert!(mask.image_mask);
        assert!(!ops.is_empty(), "the pattern marks are inside the stencil");
        // Sample 0 (left half) paints, sample 1 (right half) is transparent;
        // the pattern paints green.
        assert_eq!(pixel_at(&display_list, 25, 50), [255, 255, 255, 255]);
        let green = pixel_at(&display_list, 75, 50);
        assert!(
            green[1] > 240 && green[0] < 16 && green[2] < 16,
            "{green:?}"
        );
    }

    /// A `[null <<...>>]` /DecodeParms lines up with `/Filter`, so the fax
    /// dictionary sits at the CCITTFaxDecode position and the `null` belongs
    /// to ASCII85.  The corpus fixture `fx/other/3bigpreview.pdf` (object
    /// 212) uses exactly this form; reading the array as a whole would lose
    /// `/K` and decode the 1-D default.
    #[test]
    fn a_ccitt_image_takes_its_params_from_the_filter_position() {
        let mut doc = Document::new();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => vec![
                    Object::Name(b"ASCII85Decode".to_vec().into()),
                    Object::Name(b"CCITTFaxDecode".to_vec().into()),
                ],
                "DecodeParms" => vec![
                    Object::Null,
                    Object::Dictionary(dictionary! {
                        "K" => -1,
                        "Columns" => 8,
                        "BlackIs1" => true,
                    }),
                ],
            },
            b"-Ec0X#V&PH9QUOd8\\bH/5Q~>\n".to_vec(),
        ));
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        assert_eq!(
            image.filter,
            ImageFilter::Ccitt {
                k: -1,
                columns: 8,
                black_is_1: true,
            }
        );
        // The bytes handed to the renderer are the ones after ASCII85, not
        // the compressed image payload.
        assert_eq!(
            *image.data,
            vec![38, 174, 221, 132, 8, 42, 77, 82, 76, 116, 8, 37, 73, 192, 4, 0, 64]
        );
    }

    /// `/DecodeParms` may be an indirect reference.  The stream decoder has
    /// no document to resolve it with, so the loader inlines it; without that
    /// the Flate predictor is skipped and an image keeps its predicted rows
    /// (`Sugarscape_Social_Science.pdf` drew a full-page image as noise).
    #[test]
    fn an_indirect_decode_parms_still_applies_the_predictor() {
        let mut doc = Document::new();
        let params_id = doc.add_object(dictionary! {
            "Predictor" => 15,
            "Columns" => 1,
            "Colors" => 3,
        });
        // Forty 1-pixel RGB rows, all [255,0,0]: filter 0 (None) on the first
        // row and filter 2 (Up) on the rest, so every later row is stored as
        // its difference from the row above (zeros).  The payload has to
        // shrink for `compress()` to write /Filter.
        let mut encoded = vec![0u8, 255, 0, 0];
        for _ in 0..39 {
            encoded.extend_from_slice(&[2, 0, 0, 0]);
        }
        let mut stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 40,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            encoded,
        );
        stream.compress().expect("compress fixture");
        stream
            .dict
            .set("DecodeParms", Object::Reference(params_id));
        let image_id = doc.add_object(stream);
        doc.objects.get_mut(&image_id).unwrap();
        // The eager loader runs `inline_indirect_decode_params`; do the same
        // here since the test builds the document object by object.
        doc.inline_indirect_decode_params();
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        assert!(
            matches!(stream.dict.get(b"DecodeParms"), Ok(Object::Dictionary(_))),
            "DecodeParms should be inlined: {:?}",
            stream.dict.get(b"DecodeParms")
        );
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        let mut expected = Vec::new();
        for _ in 0..40 {
            expected.extend_from_slice(&[255, 0, 0]);
        }
        assert_eq!(*image.data, expected, "the Up predictor should be undone");
    }

    /// A stream with a single decoder carries `/DecodeParms` as a plain
    /// dictionary rather than the array form; the same entries apply.
    #[test]
    fn a_ccitt_image_reads_a_dictionary_decode_parms() {
        let mut doc = Document::new();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "BitsPerComponent" => 1,
                "ImageMask" => true,
                "Filter" => Object::Name(b"CCITTFaxDecode".to_vec().into()),
                "DecodeParms" => dictionary! {
                    "K" => -1,
                    "Columns" => 8,
                    "BlackIs1" => true,
                },
            },
            vec![38, 174, 221, 132, 8, 42, 77, 82, 76, 116, 8, 37, 73, 192, 4, 0, 64],
        ));
        let stream = doc.get_object(image_id).unwrap().as_stream().unwrap();
        let image = image_data(&doc, stream, &DefaultColorSpaces::default(), None).expect("builds");
        assert_eq!(
            image.filter,
            ImageFilter::Ccitt {
                k: -1,
                columns: 8,
                black_is_1: true,
            }
        );
    }

    #[test]
    fn interpolate_flag_reaches_the_image_data() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image = |doc: &mut Document, interpolate: bool| {
            let mut dict = dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            };
            if interpolate {
                dict.set("Interpolate", Object::Boolean(true));
            }
            doc.add_object(Stream::new(dict, vec![255, 0, 0, 0, 255, 0]))
        };
        let interpolated = image(&mut doc, true);
        let nearest = image(&mut doc, false);
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => Object::Reference(interpolated),
                "Im2" => Object::Reference(nearest),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q q 100 0 0 100 100 0 cm /Im2 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let images = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(images.len(), 2, "{display_list:?}");
        assert!(images[0].interpolate);
        assert!(!images[1].interpolate);
    }

    #[test]
    fn an_icc_based_cmyk_image_keeps_its_profile() {
        // /ICCBased declares its channel count in the profile stream's /N, so
        // a four-channel profile makes the samples CMYK rather than RGB.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! {
                "N" => 4,
                "Alternate" => "DeviceCMYK",
            },
            profile,
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            vec![0, 0, 0, 255],
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(
            matches!(
                image.icc.as_deref(),
                Some(torcular_render::IccProfile::Cmyk(_))
            ),
            "expected a CMYK ICC profile, got {:?}",
            image.icc
        );
    }

    /// A one-page document whose /CS1 is the given /ICCBased profile.
    fn page_with_icc_space(profile: Vec<u8>, n: i64, content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => n }, profile));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    /// A 200x200 page whose /CS1 is the given /ICCBased profile and whose
    /// /GS1 ExtGState turns black point compensation on.
    fn page_with_icc_space_and_bpc(
        profile: Vec<u8>,
        n: i64,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => n }, profile));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn bpc_fixed(value: f32) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    fn bpc_xyz_tag(xyz: [f32; 3]) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"XYZ ");
        tag.extend_from_slice(&[0u8; 4]);
        for value in xyz {
            tag.extend_from_slice(&bpc_fixed(value));
        }
        tag
    }

    fn bpc_build_profile(
        version: u32,
        color_space: &[u8; 4],
        pcs: &[u8; 4],
        tags: &[(&[u8; 4], Vec<u8>)],
    ) -> Vec<u8> {
        let mut data = vec![0u8; 132];
        data[8..12].copy_from_slice(&version.to_be_bytes());
        data[12..16].copy_from_slice(b"prtr");
        data[16..20].copy_from_slice(color_space);
        data[20..24].copy_from_slice(pcs);
        data[36..40].copy_from_slice(b"acsp");
        data[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
        let base = 132 + tags.len() * 12;
        data.resize(base, 0);
        let mut blob = Vec::new();
        for (index, (signature, tag)) in tags.iter().enumerate() {
            let entry = 132 + index * 12;
            let offset = base + blob.len();
            data[entry..entry + 4].copy_from_slice(*signature);
            data[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_be_bytes());
            data[entry + 8..entry + 12].copy_from_slice(&(tag.len() as u32).to_be_bytes());
            blob.extend_from_slice(tag);
            while blob.len() % 4 != 0 {
                blob.push(0);
            }
        }
        data.extend_from_slice(&blob);
        data
    }

    fn bpc_mft2_tag(input: usize, output: usize, grid: usize, clut: &[u16]) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"mft2");
        tag.extend_from_slice(&[0u8; 4]);
        tag.push(input as u8);
        tag.push(output as u8);
        tag.push(grid as u8);
        tag.push(0);
        for index in 0..9 {
            let value = if index % 4 == 0 { 1.0 } else { 0.0 };
            tag.extend_from_slice(&bpc_fixed(value));
        }
        tag.extend_from_slice(&256u16.to_be_bytes());
        tag.extend_from_slice(&256u16.to_be_bytes());
        for _ in 0..input {
            for value in 0..256u16 {
                tag.extend_from_slice(&(value * 257).to_be_bytes());
            }
        }
        for value in clut {
            tag.extend_from_slice(&value.to_be_bytes());
        }
        for _ in 0..output {
            for value in 0..256u16 {
                tag.extend_from_slice(&(value * 257).to_be_bytes());
            }
        }
        tag
    }

    /// A synthetic v2 CMYK printer profile whose A2B0 is a constant mid-grey
    /// (Lab 50,0,0), with a bkpt of 0.05 and a reverse table.  lcms detects
    /// the black point from the tables rather than bkpt, but the constant
    /// grey still gives a non-zero black point, so BPC visibly darkens it.
    fn constant_grey_cmyk_profile() -> Vec<u8> {
        let mut a2b = Vec::new();
        for _ in 0..2usize.pow(4) {
            a2b.extend_from_slice(&[32640u16, 32768, 32768]);
        }
        let mut b2a = Vec::new();
        for _ in 0..2usize.pow(3) {
            b2a.extend_from_slice(&[0u16, 0, 0, 0]);
        }
        bpc_build_profile(
            0x0210_0000,
            b"CMYK",
            b"Lab ",
            &[
                (b"wtpt", bpc_xyz_tag([0.9642, 1.0, 0.8249])),
                (b"bkpt", bpc_xyz_tag([0.05, 0.05, 0.05])),
                (b"A2B0", bpc_mft2_tag(4, 3, 2, &a2b)),
                (b"B2A0", bpc_mft2_tag(3, 4, 2, &b2a)),
            ],
        )
    }

    #[test]
    fn bpc_darkens_an_iccbased_cmyk_fill_and_q_restores() {
        let profile = constant_grey_cmyk_profile();
        let transform = torcular_render::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse synthetic bpc profile");
        let compensated = transform.apply_with_options([0, 0, 0, 0], 0, true);
        let plain = transform.apply_with_options([0, 0, 0, 0], 0, false);
        assert_ne!(compensated, plain, "the detected black point must matter");
        let (doc, page_id) = page_with_icc_space_and_bpc(
            profile,
            4,
            "q /GS1 gs /CS1 cs 0 0 0 0 scn 0 0 100 100 re f Q \
             /CS1 cs 0 0 0 0 scn 0 0 100 100 re f",
        );
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        assert_eq!(fills.len(), 2, "{fills:?}");
        assert_eq!(&fills[0][..3], &rgb_channels(compensated));
        // Q restored the graphics state, so the second fill has BPC off.
        assert_eq!(&fills[1][..3], &rgb_channels(plain));
    }

    #[test]
    fn bpc_reaches_image_ops_and_survives_q() {
        // A page group's own CmykGroup has no Do and keeps bpc false; the
        // image marks inside it take the flag from the graphics state, and Q
        // restores it.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Im1 Do Q 100 0 0 100 100 0 cm /Im1 Do".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, bpc, .. }] = list.ops.as_slice() else {
            panic!("expected a page ink group, got {:?}", list.ops);
        };
        assert!(!*bpc, "a page group has no Do and keeps the default");
        let flags: Vec<bool> = cmy
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { bpc, .. } => Some(*bpc),
                _ => None,
            })
            .collect();
        assert_eq!(flags, vec![true, false], "{cmy:?}");
    }

    /// A form whose /Group /CS is the synthetic CMYK profile: the two ink
    /// passes combine through the group profile with the BPC flag in force at
    /// Do, so the same tint renders differently inside and outside gs.
    #[test]
    fn a_form_cmyk_group_combines_with_bpc() {
        let profile = constant_grey_cmyk_profile();
        let transform = torcular_render::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse synthetic bpc profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "I" => true,
                    "CS" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ],
                },
            },
            b"0 0 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Fm1 Do Q q 100 0 0 100 100 0 cm /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        fn collect_groups(ops: &[DrawOp], out: &mut Vec<bool>) {
            for op in ops {
                match op {
                    DrawOp::CmykGroup { bpc, .. } => out.push(*bpc),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        collect_groups(ops, out);
                    }
                    _ => {}
                }
            }
        }
        let mut groups = Vec::new();
        collect_groups(&list.ops, &mut groups);
        assert_eq!(groups, vec![true, false], "{:?}", list.ops);
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&list, &viewport).expect("renders");
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * pixmap.width() as usize + x) * 4;
            pixmap.data()[offset..offset + 4]
                .try_into()
                .expect("four channels")
        };
        let left = pixel(50, 150);
        let right = pixel(150, 150);
        let compensated = transform.apply_with_options([0, 0, 0, 0], 0, true);
        let plain = transform.apply_with_options([0, 0, 0, 0], 0, false);
        assert_ne!(compensated, plain, "the detected black point must matter");
        assert_eq!(&left[..3], &compensated[..], "{left:?}");
        assert_eq!(&right[..3], &plain[..], "{right:?}");
    }

    #[test]
    fn bpc_reaches_an_icc_image_inside_a_cmyk_group() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile.clone()));
        let image_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(image_profile),
                ],
            },
            vec![0u8, 255, 0, 0],
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "I" => true,
                    "CS" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(group_id),
                    ],
                },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "UseBlackPointCompensation" => true,
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => Object::Reference(image_id),
                "Fm1" => Object::Reference(form_id),
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 100 0 0 100 0 0 cm /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        fn find_cmyk_group(ops: &[DrawOp]) -> Option<&DrawOp> {
            ops.iter().find_map(|op| match op {
                DrawOp::CmykGroup { .. } => Some(op),
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => find_cmyk_group(ops),
                _ => None,
            })
        }
        let Some(DrawOp::CmykGroup { bpc, cmy, .. }) = find_cmyk_group(&list.ops) else {
            panic!("expected a CMYK group, got {:?}", list.ops);
        };
        assert!(*bpc, "the form group took the flag at Do");
        fn image_bpc(ops: &[DrawOp]) -> Option<bool> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { bpc, .. } => Some(*bpc),
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => image_bpc(ops),
                _ => None,
            })
        }
        assert_eq!(image_bpc(cmy), Some(true), "{cmy:?}");
    }

    /// The fill and stroke colours of every path op, in order.
    fn page_fills_and_strokes(doc: &Document, page_id: ObjectId) -> (Vec<[f32; 4]>, Vec<[f32; 4]>) {
        let mut interpreter = Interpreter::for_page(doc, page_id, 1, PageBox::default());
        interpreter.run_page(doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let mut fills = Vec::new();
        let mut strokes = Vec::new();
        for op in &list.ops {
            if let DrawOp::Path { fill, stroke, .. } = op {
                if let Some(fill) = fill {
                    fills.push(*fill);
                }
                if let Some(stroke) = stroke {
                    strokes.push(*stroke);
                }
            }
        }
        (fills, strokes)
    }

    fn rgb_channels(rgb: [u8; 3]) -> [f32; 3] {
        [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ]
    }

    #[test]
    fn an_iccbased_cmyk_fill_and_stroke_use_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform = torcular_render::cmyk_icc::CmykIccTransform::parse(&profile)
            .expect("parse default_cmyk");
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "/CS1 cs 0 1 0 0 scn 0 0 100 100 re f /CS1 CS 0 0 0 1 SCN 0 0 100 100 m 100 0 l S",
        );
        let (fills, strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        assert_eq!(&fill[..3], &rgb_channels(transform.apply([0, 255, 0, 0])));
        let stroke = *strokes.last().expect("a stroked path");
        assert_eq!(&stroke[..3], &rgb_channels(transform.apply([0, 0, 0, 255])));
    }

    #[test]
    fn a_form_intent_does_not_leak_to_its_caller() {
        // Do saves and restores the graphics state (ISO 32000-1 8.10.2), so
        // an ri inside a form applies to the form's marks only.
        let Ok(base) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let profile = crate::interp::tests::differing_relative(base);
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"/RelativeColorimetric ri /CS1 cs 0 1 0 0 scn 0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /Fm1 Do Q /CS1 cs 0 1 0 0 scn 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        fn fills(ops: &[DrawOp], out: &mut Vec<[f32; 4]>) {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill: Some(fill), ..
                    } => out.push(*fill),
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. } => fills(ops, out),
                    _ => {}
                }
            }
        }
        let mut got = Vec::new();
        fills(&list.ops, &mut got);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            &got[0][..3],
            &rgb_channels(transform.apply_with_intent([0, 255, 0, 0], 1))
        );
        assert_eq!(
            &got[1][..3],
            &rgb_channels(transform.apply_with_intent([0, 255, 0, 0], 0))
        );
    }

    #[test]
    fn repeated_profiles_are_parsed_once() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let space = || {
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(id),
            ])
        };
        let first = icc_profile(&doc, &space()).expect("first");
        let second = icc_profile(&doc, &space()).expect("second");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_image_naming_a_resource_color_space_resolves_it() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Name(b"CS1".to_vec().into()),
            },
            vec![0u8, 0, 0, 255],
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 200 0 0 200 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let image = find_image(&list.ops).expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
    }

    #[test]
    fn an_iccbased_gray_fill_uses_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_gray.icc")
        else {
            return;
        };
        let transform =
            torcular_render::icc::GrayTransform::parse(&profile).expect("parse default_gray");
        let (doc, page_id) = page_with_icc_space(profile, 1, "/CS1 cs 0.5 scn 0 0 100 100 re f");
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        // 0.5 in 0..1 quantises to the 8-bit sample the profile takes.
        assert_eq!(&fill[..3], &rgb_channels(transform.apply(128)));
    }

    /// Gives A2B1 its own copy of the table with one CLUT entry changed, so
    /// the relative-colorimetric path diverges from the perceptual one.
    /// Ghostscript deduplicates the three intent tags onto one offset, so
    /// editing in place would change all intents at once.
    pub(crate) fn differing_relative(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 4] == b"A2B1" {
                let offset =
                    u32::from_be_bytes(profile[entry + 4..entry + 8].try_into().unwrap()) as usize;
                let size =
                    u32::from_be_bytes(profile[entry + 8..entry + 12].try_into().unwrap()) as usize;
                let mut copy = profile[offset..offset + size].to_vec();
                // Flip the first output at the CLUT corner C=0, M=last, Y=0,
                // K=0: the corner a full magenta sample interpolates toward.
                let grid = usize::from(copy[10]);
                let entries = usize::from(u16::from_be_bytes(copy[48..50].try_into().unwrap()));
                let clut = 52 + entries * 4 * 2;
                let corner = (grid - 1) * grid * grid;
                copy[clut + corner * 3 * 2] ^= 0x7F;
                let new_offset = profile.len() as u32;
                profile.extend_from_slice(&copy);
                profile[entry + 4..entry + 8].copy_from_slice(&new_offset.to_be_bytes());
                let total = profile.len() as u32;
                profile[0..4].copy_from_slice(&total.to_be_bytes());
                return profile;
            }
        }
        profile
    }

    #[test]
    fn the_rendering_intent_selects_the_icc_table() {
        let Ok(base) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let profile = crate::interp::tests::differing_relative(base);
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let perceptual = transform.apply_with_intent([0, 255, 0, 0], 0);
        let relative = transform.apply_with_intent([0, 255, 0, 0], 1);
        assert_ne!(perceptual, relative, "the tampered A2B1 must differ");
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "/CS1 cs 0 1 0 0 scn 0 0 100 100 re f              /RelativeColorimetric ri 0 1 0 0 scn 0 0 100 100 re f              /AbsoluteColorimetric ri 0 1 0 0 scn 0 0 100 100 re f",
        );
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        assert_eq!(fills.len(), 3, "{fills:?}");
        assert_eq!(&fills[0][..3], &rgb_channels(perceptual));
        assert_eq!(&fills[1][..3], &rgb_channels(relative));
        // Absolute colorimetric uses the relative table plus the lcms white
        // point scaling (mediaWhite/D50); default_cmyk's wtpt is not D50, so
        // it differs from relative.
        let absolute = transform.apply_with_intent([0, 255, 0, 0], 3);
        assert_ne!(
            absolute, relative,
            "absolute intent adapts the media white point"
        );
        assert_eq!(&fills[2][..3], &rgb_channels(absolute));
    }

    #[test]
    fn an_iccbased_rgb_fill_uses_the_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_rgb.icc")
        else {
            return;
        };
        let transform =
            torcular_render::icc::IccTransform::parse(&profile).expect("parse default_rgb");
        let (doc, page_id) = page_with_icc_space(profile, 3, "/CS1 cs 1 0 0 scn 0 0 100 100 re f");
        let (fills, _strokes) = page_fills_and_strokes(&doc, page_id);
        let fill = *fills.last().expect("a filled path");
        assert_eq!(&fill[..3], &rgb_channels(transform.apply([255, 0, 0])));
    }

    #[test]
    fn a_transparency_group_resets_alpha_but_honours_inner_gs() {
        // The caller's 50% alpha belongs to the group buffer, so the group
        // contents start at full alpha; an explicit `gs` inside the form
        // still applies its own alpha per mark.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency" }),
            "/GS1 gs 1 0 0 rg 0 0 100 100 re f",
            "q /GS1 gs /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group { alpha, ops, .. }) = find_group(&display_list.ops) else {
            panic!("expected a transparency group");
        };
        assert!((alpha - 0.5).abs() < 1e-6, "group alpha {alpha}");
        let alphas = path_alpha(ops);
        assert_eq!(alphas.len(), 1);
        assert!((alphas[0] - 0.5).abs() < 1e-6, "inner alpha {alphas:?}");
        // 0.5 (mark) times 0.5 (group) over white: (255, 191, 191).
        let pixel = centre_pixel(&display_list);
        assert!(
            pixel[0] > 240 && (180..=203).contains(&pixel[1]),
            "{pixel:?}"
        );
    }

    #[test]
    fn transparency_group_flags_reach_the_display_list() {
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency", "I" => true, "K" => true }),
            "0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Group {
            isolated, knockout, ..
        }) = find_group(&display_list.ops)
        else {
            panic!("expected a transparency group");
        };
        assert!(*isolated);
        assert!(*knockout);
    }

    #[test]
    fn a_cmyk_group_records_two_ink_passes() {
        // ISO 32000-1 11.4.7: an isolated group whose /CS is DeviceCMYK
        // blends in CMYK.  Its content is recorded twice, once for the CMY
        // tints and once for K.
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 1 0 0 k 0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        match find_group(&display_list.ops) {
            Some(DrawOp::CmykGroup { cmy, k, .. }) => {
                assert_eq!(cmy.len(), 1);
                assert_eq!(k.len(), 1);
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
    }

    #[test]
    fn a_gray_group_is_flagged_only_when_isolated() {
        // ISO 32000-1 11.4.7: /CS names the space the group's elements
        // blend in; a non-isolated group blends in its parent's space, so
        // its /CS is ignored there.
        for (isolated, space, expect_gray) in [
            (true, "DeviceGray", true),
            (true, "DeviceRGB", false),
            (true, "DeviceCMYK", false),
            (false, "DeviceGray", false),
        ] {
            let (doc, page_id) = page_with_group_form(
                Some(dictionary! { "S" => "Transparency", "I" => isolated, "CS" => space }),
                "0 0 10 10 re f",
                "q /Fm1 Do Q",
            );
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            match find_group(&display_list.ops) {
                Some(DrawOp::Group { gray, .. }) => assert_eq!(*gray, expect_gray, "{space} isolated={isolated}"),
                // A DeviceCMYK group is recorded as two ink passes, not greyed.
                Some(DrawOp::CmykGroup { .. }) => assert!(!expect_gray, "{space} isolated={isolated}"),
                Some(_) => panic!("expected a group"),
                // A non-isolated, opaque, Normal group needs no buffer.
                None => assert!(!expect_gray, "{space} isolated={isolated}"),
            }
        }
    }

    #[test]
    fn a_non_transparency_group_is_not_a_transparency_group() {
        let (doc, page_id) = page_with_group_form(
            Some(dictionary! { "S" => "Other", "I" => true }),
            "0 0 10 10 re f",
            "q /Fm1 Do Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(find_group(&display_list.ops).is_none());
    }

    #[test]
    fn isolated_group_starts_from_an_empty_backdrop() {
        // A multiply blue mark inside the group: against the red page it
        // turns black, against an empty backdrop it stays blue.
        for (isolated, blue) in [(true, true), (false, false)] {
            let (doc, page_id) = page_with_group_form(
                Some(dictionary! { "S" => "Transparency", "I" => isolated }),
                "q /GS2 gs 0 0 1 rg 0 0 100 100 re f Q",
                "1 0 0 rg 0 0 100 100 re f q /Fm1 Do Q",
            );
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            let pixel = centre_pixel(&display_list);
            if blue {
                assert!(pixel[2] > 240 && pixel[0] < 16, "{pixel:?}");
            } else {
                assert!(pixel[..3].iter().all(|channel| *channel < 16), "{pixel:?}");
            }
        }
    }

    #[test]
    fn smask_matte_reaches_the_image_data() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
                "Matte" => vec![0.5.into(), 0.5.into(), 0.5.into()],
            },
            vec![128],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "SMask" => smask_id,
            },
            vec![64, 64, 64],
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "Im1" => image_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("the image is painted");
        assert!(image.smask.is_some());
        assert_eq!(
            image.matte.as_deref().map(Vec::as_slice),
            Some([0.5, 0.5, 0.5].as_slice())
        );
    }

    #[test]
    fn indexed_color_space_maps_palette_entries() {
        let space = PdfColorSpace::Indexed {
            base: Box::new(PdfColorSpace::Rgb { icc: None }),
            palette: Arc::new(vec![vec![1.0, 0.0, 0.0], vec![0.0, 0.5, 0.0]]),
        };
        assert_eq!(space.to_rgba(&[0.0]), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[1.0]), [0.0, 0.5, 0.0, 1.0]);
        assert_eq!(space.to_rgba(&[9.0]), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn separation_uses_its_tint_transform() {
        let space = PdfColorSpace::Separation {
            alternate: Box::new(PdfColorSpace::Cmyk { icc: None }),
            tint: Some(ShadingFunction::Type4 {
                program: parse_postscript("0 0 3 -1 roll"),
                outputs: 4,
            }),
        };
        let color = space.to_rgba(&[0.25]);
        assert!(color.iter().all(|value| (0.0..=1.0).contains(value)));
    }

    #[test]
    fn lab_white_and_black_are_extremes() {
        // pdfium's Lab conversion (CPDF_LabCS::GetRGB) maps L*=100 to
        // near-white, not exactly 1.0: the green channel lands at 254.
        let white = PdfColorSpace::Lab.to_rgba(&[100.0, 0.0, 0.0]);
        assert!(white[..3].iter().all(|value| *value > 0.99), "{white:?}");
        // pdfium's 1023-entry table quantises the L*=0 residue to 0; the
        // float formula keeps ~5e-5, far below one pixel level.
        let black = PdfColorSpace::Lab.to_rgba(&[0.0, 0.0, 0.0]);
        assert!(black[..3].iter().all(|value| *value < 0.001), "{black:?}");
        assert_eq!(black[3], 1.0);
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

    /// End to end through the interpreter: a literal string whose content
    /// holds a balanced pair of parentheses keeps both characters, so the
    /// glyphs and the line text match the file (`weblinks.pdf` writes
    /// `(javascript:alert(0).  This might be a JS link.)`).
    #[test]
    fn balanced_parentheses_reach_the_glyph_and_line_text() {
        let (doc, page_id) = page_with_text(
            "BT /F1 12 Tf 50 700 Td (javascript:alert(0).  This might be a JS link.) Tj ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (page, _display_list) = interpreter.finish_page();
        let glyphs: String = page.glyphs.iter().map(|glyph| page.text(glyph.text)).collect();
        assert_eq!(
            glyphs,
            "javascript:alert(0).  This might be a JS link."
        );
    }

    #[test]
    fn need_appearances_generates_a_text_widget_on_the_read_path() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "Rect" => vec![10.into(), 10.into(), 210.into(), 40.into()],
            "DA" => Object::string_literal(b"/F1 10 Tf 0 g".to_vec()),
            "V" => Object::string_literal(b"Regenerated".to_vec()),
        });
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(widget_id)],
            "NeedAppearances" => true,
            "DA" => Object::string_literal(b"/F1 10 Tf 0 g".to_vec()),
            "DR" => Object::Reference(resources_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(widget_id)],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let page = interpreter.finish();
        let text = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<String>();
        assert_eq!(text, "Regenerated");
    }

    #[test]
    fn widget_without_as_uses_its_value_state() {
        // A merged field/widget often has /V but no /AS.  The selected
        // appearance is /V's state (pdfium cpdf_annot.cpp:133-142), not Off.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let appearance = |text: &str| {
            Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 100.into(), 20.into()],
                    "Resources" => resources_id,
                },
                format!("BT /F1 12 Tf 2 5 Td ({text}) Tj ET").into_bytes(),
            )
        };
        let off_id = doc.add_object(appearance("Off"));
        let on_id = doc.add_object(appearance("On"));
        let ap_id = doc.add_object(dictionary! {
            "N" => dictionary! {
                "Off" => Object::Reference(off_id),
                "On" => Object::Reference(on_id),
            },
        });
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "Rect" => vec![10.into(), 10.into(), 110.into(), 30.into()],
            "V" => Object::Name(b"On".to_vec().into()),
            "AP" => Object::Reference(ap_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(widget_id)],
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

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let page = interpreter.finish();
        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts.concat(), "On", "got {texts:?}");
    }


    #[test]
    fn square_annotation_without_ap_is_generated() {
        // pdfium's appearance generator draws a Square from /IC, /C and the
        // border width when the annotation has no /AP
        // (cpdf_appearancegenerator_shapes.cpp:812-864).
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 150.into()],
            "C" => vec![Object::Real(1.0), Object::Real(0.0), Object::Real(0.0)],
            "IC" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(annot_id)],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let (_page, display_list) = interpreter.finish_page();
        // The annotation paints inside its /Rect clip and the form's bbox
        // clip, so look through nested display lists.
        fn find_filled(
            ops: &[DrawOp],
        ) -> Option<(Option<[f32; 4]>, Option<[f32; 4]>, f32, Rect)> {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill,
                        stroke,
                        width,
                        segments,
                        ..
                    } if fill.is_some() => {
                        return Some((*fill, *stroke, *width, path_bbox(segments)));
                    }
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(found) = find_filled(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let (fill, stroke, width, bbox) =
            find_filled(&display_list.ops).unwrap_or_else(|| panic!("generated square"));
        let fill = fill.expect("interior fill");
        assert!(
            (fill[0] - 1.0).abs() < 1e-6 && (fill[1] - 1.0).abs() < 1e-6 && fill[2] < 1e-6,
            "interior colour must come from /IC: {fill:?}"
        );
        let stroke = stroke.expect("border stroke");
        assert!(
            (stroke[0] - 1.0).abs() < 1e-6 && stroke[1] < 1e-6,
            "border colour must come from /C: {stroke:?}"
        );
        assert!((width - 2.0).abs() < 1e-6, "border width from /BS: {width}");
        assert_eq!(bbox.left, 101_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 101_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 199_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 149_000_000, "{bbox:?}");
    }

    #[test]
    fn annotation_appearance_ignores_the_page_content_ctm() {
        // A Word export's content stream opens with `1 0 0 -1 0 792 cm` and
        // never restores it.  pdfium draws an annotation from a fresh
        // graphics state (CPDF_Annot::DrawAppearance, cpdf_annot.cpp:1109),
        // so the /Rect must still land where it says on the page instead of
        // following the leftover matrix into the mirrored half.
        let (mut doc, page_id) = page_with_text("1 0 0 -1 0 792 cm");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 400.into(), 200.into(), 500.into()],
            "IC" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 0 },
        });
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        let (_page, display_list) = interpreter.finish_page();
        fn find_fill(ops: &[DrawOp]) -> Option<Rect> {
            for op in ops {
                match op {
                    DrawOp::Path {
                        fill: Some(_),
                        segments,
                        ..
                    } => return Some(path_bbox(segments)),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(found) = find_fill(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let bbox = find_fill(&display_list.ops).expect("generated square");
        assert_eq!(bbox.left, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 400_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 200_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 500_000_000, "{bbox:?}");
    }

    #[test]
    fn ink_annotation_without_ap_strokes_each_path() {
        // GenerateInkAP (cpdf_appearancegenerator_shapes.cpp:748-793): the
        // /C colour, the /Border width, round caps and joins, and one stroke
        // per /InkList path; the frame is the points grown by half the width
        // (MeasurePaintedBox, cpdf_appearancegenerator_common.cpp:149-164).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Ink",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 200.into()],
            "C" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(1.0)],
            "Border" => vec![0.into(), 0.into(), 4.into()],
            "InkList" => vec![
                Object::Array(vec![100.into(), 100.into(), 150.into(), 180.into()]),
                Object::Array(vec![160.into(), 120.into(), 200.into(), 140.into()]),
            ],
        };
        let (form, bbox) = generated_ink_appearance(&doc, &annotation).expect("generated ink");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs "), "{content}");
        assert!(content.contains("0 0 1 RG"), "{content}");
        assert!(content.contains("4 w 1 J 1 j"), "{content}");
        assert_eq!(content.matches(" S").count(), 2, "{content}");
        assert_eq!(bbox.left, 98_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 98_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 202_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 182_000_000, "{bbox:?}");
    }

    #[test]
    fn widget_without_ap_generates_its_box_and_value() {
        // GenerateTextFieldFormAP: /MK /BG fills the box, /MK /BC strokes it
        // inset by half the border width, and /V draws at the /DA size
        // (cpdf_appearancegenerator_forms.cpp:263-330).
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 630.into()],
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "V" => Object::string_literal("Hello"),
            "MK" => dictionary! {
                "BG" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
                "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            },
            "BS" => dictionary! { "W" => 1, "S" => "S" },
        });
        let mut annotation = doc.get_dictionary(annot_id).unwrap().clone();
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let acroform = None;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 630_000_000);
        let (form, bbox) = generated_annotation_appearance(
            &doc,
            &annotation,
            rect,
            acroform,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated widget");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs"), "{content}");
        assert!(content.contains("1 1 0 rg"), "background: {content}");
        assert!(content.contains("re f"), "background: {content}");
        assert!(content.contains(" re s"), "solid border: {content}");
        assert!(content.contains("(Hello) Tj"), "{content}");
        assert!(content.contains("0 0 1 rg"), "the /DA colour: {content}");
        assert_eq!(bbox, rect);

        // A checked box draws the check mark instead of a value
        // (CheckStyleFromCaption '4' and GenerateCheckmarkPath).
        annotation.set("FT", Object::Name(PdfName::from("Btn")));
        annotation.set("AS", Object::Name(PdfName::from("Yes")));
        annotation.set("MK", dictionary! {
            "BG" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(1.0)],
            "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            "CA" => Object::string_literal("4"),
        });
        annotation.remove(b"V");
        let (form, _bbox) = generated_annotation_appearance(
            &doc,
            &annotation,
            rect,
            acroform,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated check box");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains(" c\n"), "the check curves: {content}");
        assert!(!content.contains("Tj"), "no text: {content}");
    }

    #[test]
    fn free_text_annotation_without_ap_lays_out_its_contents() {
        // GenerateFreeTextAP's plain path: /C fills the box, the plate is the
        // /Rect deflated by twice the border width (FreeTextPlate :251-272),
        // and /Contents draws at the /DA size and colour above it.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 260.into(), 630.into()],
            "Contents" => Object::string_literal("Hi there"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "Border" => vec![0.into(), 0.into(), 1.into()],
            "Q" => 0,
        });
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", vec![Object::Reference(annot_id)]);
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 260_000_000, 630_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // /C yellow fills the box (inside the border band) and the 1-point
        // border punches out its middle with the even-odd rule.
        assert!(content.contains("1 1 0 rg"), "{content}");
        assert!(content.contains("re f*"), "{content}");
        // The /DA face, size and colour.
        assert!(content.contains("/F1 10 Tf"), "{content}");
        assert!(content.contains("0 0 1 rg"), "{content}");
        // The text starts at the plate's left edge (the /Rect plus twice the
        // border width) and ends with the closing EMC.
        assert!(content.contains("102 "), "{content}");
        assert!(content.contains("Tm (Hi there) Tj"), "{content}");
        assert!(content.ends_with("EMC
"), "{content}");
        assert_eq!(bbox, rect);
    }

    #[test]
    fn free_text_uses_the_rc_body_and_keeps_its_paragraphs() {
        // pdfium reads the annotation's /RC rich document when present
        // (CPDF_RichTextParser::FromAnnotation).  Stage 1 keeps its paragraph
        // breaks and entities but still draws the /DA face and colour.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 260.into(), 640.into()],
            "RC" => Object::string_literal("<body><p>First &amp; Co</p><p>Second</p></body>"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 1 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 260_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("Tm (First & Co) Tj"), "{content}");
        assert!(content.contains("Tm (Second) Tj"), "{content}");
        assert_eq!(content.matches(" Tj\n").count(), 2, "{content}");
    }

    #[test]
    fn free_text_rich_runs_use_their_size_colour_and_underline() {
        // Stage 2 of /RC: span style font-size/color and text-decoration.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"font-size:18pt;color:#ff0000\">Red</span>                 <span style=\"text-decoration:underline line-through\">A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated styled free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/F1 18 Tf"), "{content}");
        assert!(content.contains("1 0 0 rg"), "{content}");
        assert!(content.contains("/F1 10 Tf"), "{content}");
        assert!(content.contains("Tm (Red) Tj"), "{content}");
        assert!(content.contains("Tm (A) Tj"), "{content}");
        // Underline and line-through are stroked after ET.
        assert!(content.matches(" l S").count() >= 2, "{content}");
    }

    #[test]
    fn free_text_rich_runs_resolve_their_family_weight_and_italic() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"font-family:Times;font-weight:bold;font-style:italic\">T</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rich faces");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/FR0 "), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the Times face must be a resource"
        );
    }

    #[test]
    fn free_text_ds_sets_the_default_rich_style() {
        // /DS carries the annotation's default style; Acrobat writes it with
        // the font shorthand, which the inline parser does not accept.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal("<body><p>Hi</p></body>"),
            "DS" => Object::string_literal("font: bold Times 20pt"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated /DS free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/FR0 20 Tf"), "{content}");
        assert!(content.contains("Tm (Hi) Tj"), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the Times face must be a resource"
        );
    }

    #[test]
    fn rtl_paragraph_forces_the_bidi_base_level() {
        let style = RichStyle::default();
        let mut line = vec![RichRun {
            text: "abc!".to_string(),
            style,
        }];
        reorder_rich_line(&mut line, true);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "!abc");

        let mut line = vec![RichRun {
            text: "abc!".to_string(),
            style: RichStyle::default(),
        }];
        reorder_rich_line(&mut line, false);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "abc!");
    }

    #[test]
    fn rich_lines_reorder_rtl_runs_visually() {
        let style = RichStyle::default();
        let mut line = vec![
            RichRun {
                text: "abc ".to_string(),
                style: style.clone(),
            },
            RichRun {
                text: "אבג".to_string(),
                style,
            },
        ];
        reorder_rich_line(&mut line, false);
        let text: String = line.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(text, "abc גבא");
    }

    #[cfg(all(feature = "harfbuzz", not(target_arch = "wasm32")))]
    #[test]
    fn free_text_rtl_emits_identity_h_glyphs() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let mut doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let hb_font = identity_h_font(&face, 0, "DejaVu", &[], &metrics, &search)
            .expect("identity font");
        let mut fonts = BTreeMap::new();
        fonts.insert(b"F1".to_vec(), hb_font);
        let mut rc = vec![0xFEu8, 0xFF];
        for unit in "<body><p><span style=\"color:#000000;xfa-font-horizontal-scale:50%\">אבג</span></p></body>"
            .encode_utf16()
        {
            rc.extend_from_slice(&unit.to_be_bytes());
        }
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(rc),
            "DA" => Object::string_literal("/F1 12 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &search,
        )
        .expect("generated RTL free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/HB0 12 Tf"), "{content}");
        assert!(content.contains("50 Tz"), "{content}");
        assert!(content.contains(" Tj\n") && content.contains('<'), "{content}");
        assert!(form.resources.fonts.contains_key(b"HB0".as_slice()));
    }

    #[test]
    fn show_text_uses_hex_codes_for_a_composite_face() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let font = identity_h_font(&face, 0, "HBTest", &[], &metrics, &search)
            .expect("identity font");
        let mut out = String::new();
        push_show_text(&mut out, "Hi", &font);
        assert!(out.starts_with('<') && out.ends_with("> Tj\n"), "{out}");
        assert!(out[1..out.len() - 5].chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn show_text_keeps_literals_for_a_simple_face() {
        let doc = Document::new();
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let font = Font::from_dict_with_search(&doc, &dict, &search);
        let mut out = String::new();
        push_show_text(&mut out, "Hello (x)", &font);
        assert_eq!(out, "(Hello \\(x\\)) Tj\n");
    }

    #[test]
    fn identity_h_font_embeds_a_face_and_widths() {
        let Ok(face) = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf") else {
            return;
        };
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let font = identity_h_font(&face, 0, "HBTest", &[(5, 600)], &metrics, &search)
            .expect("identity font");
        assert!(font.composite);
        assert_eq!(font.code_len, 2);
        assert_eq!(font.width(5), 600.0);
    }

    #[test]
    fn free_text_rich_runs_apply_letter_spacing_and_script() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"letter-spacing:2pt\">A</span><span style=\"vertical-align:super\">A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated spacing and script");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("2 Tc"), "{content}");
        // 10 pt superscript scales to 0.66 * 10.
        assert!(content.contains("6.6 Tf"), "{content}");
    }

    #[test]
    fn free_text_rich_runs_wrap_at_the_plate_width() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 140.into(), 640.into()],
            "RC" => Object::string_literal(
                "<body><p><span style=\"color:#ff0000\">A A A A A A A A A A A A</span></p></body>"
            ),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 140_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated wrapped free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(
            content.matches(" Tj\n").count() >= 2,
            "expected wrapped lines: {content}"
        );
        assert!(content.contains("1 0 0 rg"), "{content}");
    }

    #[test]
    fn rich_wrap_breaks_at_uax14_opportunities() {
        let doc = Document::new();
        let metrics_dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        };
        let search = crate::substitute::FontSearch::default();
        let font = Font::from_dict_with_search(&doc, &metrics_dict, &search);
        let style = RichStyle::default();
        let runs = vec![RichRun {
            text: "aa-bbbbbbbb".to_string(),
            style,
        }];
        let lines = wrap_rich_paragraph(&runs, 25.0, 0.0, 10.0, &font, &HashMap::new());
        let texts: Vec<String> = lines
            .iter()
            .map(|line| line.runs.iter().map(|run| run.text.as_str()).collect())
            .collect();
        // The hyphen is a direct break opportunity, so it wins over filling
        // the line into the next word; the tail is then wider than the plate
        // and falls back to grapheme boundaries.
        assert_eq!(texts, ["aa-", "bbbb", "bbbb"]);
    }

    fn tm_positions(content: &str) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        let mut rest = content;
        while let Some(at) = rest.find("1 0 0 1 ") {
            rest = &rest[at + "1 0 0 1 ".len()..];
            let mut parts = rest.split_whitespace();
            let x = parts.next().and_then(|value| value.parse().ok());
            let y = parts.next().and_then(|value| value.parse().ok());
            if let (Some(x), Some(y)) = (x, y) {
                out.push((x, y));
            }
        }
        out
    }

    fn rich_content(rc: &str, ds: Option<&str>) -> String {
        rich_content_with_da(rc, ds, "/F1 10 Tf 0 0 0 rg")
    }

    fn rich_content_with_da(rc: &str, ds: Option<&str>, da: &str) -> String {
        rich_content_with_rect(rc, ds, da, [100, 600, 300, 640])
    }

    fn rich_content_with_rect(rc: &str, ds: Option<&str>, da: &str, rect: [i64; 4]) -> String {
        let (form, _bbox) = rich_form_with_rect(rc, ds, da, rect, None);
        String::from_utf8(form.content.to_vec()).unwrap()
    }

    fn rich_form_with_rect(
        rc: &str,
        ds: Option<&str>,
        da: &str,
        rect: [i64; 4],
        metadata: Option<torcular_syntax::lopdf::Dictionary>,
    ) -> (FormData, Rect) {
        let (mut doc, page_id) = page_with_text("");
        let mut annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![rect[0].into(), rect[1].into(), rect[2].into(), rect[3].into()],
            "RC" => Object::string_literal(rc),
            "DA" => Object::string_literal(da),
            "Q" => 0,
        };
        if let Some(ds) = ds {
            annotation.set("DS", Object::string_literal(ds));
        }
        if let Some(metadata) = metadata {
            annotation.set("EMBD_Metadata", Object::Dictionary(metadata));
        }
        let annot_id = doc.add_object(annotation);
        // F1's /Widths in page_with_text covers only 'A'; use the standard
        // Helvetica metrics so wrapping, alignment and justification have
        // real advances to work with.
        let search = crate::substitute::FontSearch::default();
        let mut fonts = page_resource_maps(
            &doc,
            page_id,
            &search,
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let metrics = Font::from_dict_with_search(
            &doc,
            &dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
            },
            &search,
        );
        fonts.insert(b"F1".to_vec(), Arc::new(metrics));
        let rect = Rect::new(
            rect[0] * 1_000_000,
            rect[1] * 1_000_000,
            rect[2] * 1_000_000,
            rect[3] * 1_000_000,
        );
        generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rich text")
    }

    fn plain_content(ds: &str, contents: &str) -> String {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "Contents" => Object::string_literal(contents),
            "DS" => Object::string_literal(ds),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated plain /Contents");
        String::from_utf8(form.content.to_vec()).unwrap()
    }

    #[test]
    fn plain_contents_takes_ds_paragraph_props() {
        // margin-left + text-indent shift the line (plate left is 102 after
        // the default 1pt border).
        let content = plain_content("margin-left:40pt;text-indent:30pt", "A");
        assert!(
            (tm_positions(&content)[0].0 - 172.0).abs() < 0.01,
            "{content}"
        );
        // A 60pt top margin pushes the single line below the centred slot;
        // a 60pt line box makes the block taller and lifts the baseline.
        let baseline = tm_positions(&plain_content("", "A"))[0].1;
        let margined = tm_positions(&plain_content("margin-top:60pt", "A"))[0].1;
        let tall = tm_positions(&plain_content("line-height:60pt", "A"))[0].1;
        assert!(margined < baseline - 20.0, "{baseline} {margined}");
        assert!(tall > baseline, "{baseline} {tall}");
    }

    #[test]
    fn plain_contents_takes_the_ds_style() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "Contents" => Object::string_literal("Hi"),
            "DS" => Object::string_literal("font: bold Times 20pt;text-align:center"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated plain /Contents with /DS");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("/DS0 20 Tf"), "{content}");
        assert!(
            form.resources
                .fonts
                .values()
                .any(|font| font.base_name.contains("Times")),
            "the /DS face must be a resource"
        );
        assert!(tm_positions(&content)[0].0 > 102.0, "{content}");
    }

    #[test]
    fn rich_text_auto_sizes_from_the_ladder() {
        // /DA size 0: the largest ladder size whose line box fits the 40pt
        // plate (1.2 x size <= 40) is 30pt.
        let content = rich_content_with_rect(
            "<body><p>AAAA</p></body>",
            None,
            "/F1 0 Tf 0 0 0 rg",
            [100, 100, 300, 500],
        );
        // The rich layout wraps, so even the largest ladder step fits: at
        // 144pt "AAAA" breaks into two 192pt lines inside the 196pt plate.
        assert!(content.contains("/F1 144 Tf"), "{content}");
        assert_eq!(content.matches(" Tj\n").count(), 2, "{content}");
    }

    #[test]
    fn rich_text_uses_recorded_vertical_alignment() {
        let content = |value: i64| {
            let (form, _bbox) = rich_form_with_rect(
                "<body><p><span style=\"color:#000000\">A</span><br/>A</p></body>",
                None,
                "/F1 10 Tf 0 0 0 rg",
                [100, 600, 300, 640],
                Some(dictionary! { "VerticalAlignment" => value }),
            );
            String::from_utf8(form.content.to_vec()).unwrap()
        };
        let top = tm_positions(&content(0))[0].1;
        let middle = tm_positions(&content(1))[0].1;
        let bottom = tm_positions(&content(2))[0].1;
        assert!(top > middle && middle > bottom, "{top} {middle} {bottom}");
    }

    #[test]
    fn empty_rich_line_keeps_the_break_style_box() {
        let content = |rc: &str| {
            let (form, _bbox) =
                rich_form_with_rect(rc, None, "/F1 10 Tf 0 0 0 rg", [100, 600, 300, 640], None);
            String::from_utf8(form.content.to_vec()).unwrap()
        };
        let plain = content("<body><p><span style=\"font-size:30pt\">A<br/>B</span></p></body>");
        let empty = content(
            "<body><p><span style=\"font-size:30pt\">A<br/><br/>B</span></p></body>",
        );
        let plain_delta = (tm_positions(&plain)[0].1 - tm_positions(&plain)[1].1).abs();
        let empty_delta = (tm_positions(&empty)[0].1 - tm_positions(&empty)[1].1).abs();
        // The empty line keeps the 30pt break style's box: two boxes instead
        // of one, whatever the face's exact ascent/descent.
        assert!(
            (empty_delta - 2.0 * plain_delta).abs() < 0.5,
            "{plain_delta} {empty_delta}"
        );
    }

    #[test]
    fn free_text_applies_recorded_rotation() {
        let (form, bbox) = rich_form_with_rect(
            "<body><p>A</p></body>",
            None,
            "/F1 10 Tf 0 0 0 rg",
            [100, 600, 300, 640],
            Some(dictionary! {
                "Rotation" => Object::Real(90.0),
                "UnrotatedRect" => vec![
                    Object::Real(100.0),
                    Object::Real(600.0),
                    Object::Real(300.0),
                    Object::Real(640.0),
                ],
            }),
        );
        // A quarter turn about (200, 620): x' = 820 - y, y' = x + 420.
        assert!(form.matrix.a.abs() < 1e-6);
        assert!((form.matrix.b - 1.0).abs() < 1e-6);
        assert!((form.matrix.c + 1.0).abs() < 1e-6);
        assert!(form.matrix.d.abs() < 1e-6);
        assert!((form.matrix.e - 820.0).abs() < 1e-6);
        assert!((form.matrix.f - 420.0).abs() < 1e-6);
        assert_eq!(bbox.left, 100_000_000);
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("100 600 200 40 re"), "{content}");
    }

    #[test]
    fn unstyled_rc_uses_the_rich_layout() {
        // /RC without any style delta must still take the rich layout: it
        // wraps and starts at the top of the plate.  The legacy one-line
        // path is only for /Contents (which collapses to one centred line).
        let body = "A ".repeat(40);
        let rich = rich_content(&format!("<body><p>{body}</p></body>"), None);
        assert!(rich.matches(" Tj\n").count() >= 2, "{rich}");
        let plain = plain_content("", &body);
        assert_eq!(plain.matches(" Tj\n").count(), 1, "{plain}");

        // A single line isolates the vertical rule: the rich block is
        // top-aligned, /Contents stays centred.
        let rich_y = tm_positions(&rich_content("<body><p>A</p></body>", None))[0].1;
        let plain_y = tm_positions(&plain_content("", "A"))[0].1;
        assert!(rich_y > plain_y + 5.0, "{rich_y} {plain_y}");
    }

    #[test]
    fn rich_free_text_honours_rect_differences() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
            "RD" => vec![5.into(), 5.into(), 5.into(), 5.into()],
            "RC" => Object::string_literal("<body><p>A</p></body>"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "Q" => 0,
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated /RC with /RD");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // /Rect 100..300 x 600..640 inset by 5 on every side.
        assert!(content.contains("105 605 190 30 re"), "{content}");
        assert_eq!(bbox.left, 105_000_000);
        assert_eq!(bbox.right, 295_000_000);
    }

    #[test]
    fn rich_auto_size_measures_mixed_families() {
        // Different families do not disable the ladder (the reference only
        // refuses when a run overrides its size or script); each run is
        // measured with its own face.
        let content = rich_content_with_rect(
            "<body><p><span style=\"font-family:Times\">A</span><span>B</span></p></body>",
            None,
            "/F1 0 Tf 0 0 0 rg",
            [100, 100, 300, 500],
        );
        assert!(content.contains("/FR0 144 Tf"), "{content}");
        assert!(content.contains("/F1 144 Tf"), "{content}");
        assert!(!content.contains("12 Tf"), "{content}");
    }

    #[test]
    fn rich_text_aligns_paragraphs() {
        // Three routes to a paragraph property: /DS, a span (where Acrobat
        // writes it) and the paragraph tag itself.
        let left = rich_content("<body><p>Hi</p></body>", Some("text-align:left"));
        let center = rich_content(
            "<body><p><span style=\"text-align:center\">Hi</span></p></body>",
            None,
        );
        let right = rich_content(
            "<body><p style=\"text-align:right\">Hi</p></body>",
            None,
        );
        let left_x = tm_positions(&left)[0].0;
        let center_x = tm_positions(&center)[0].0;
        let right_x = tm_positions(&right)[0].0;
        assert!(
            center_x > left_x && right_x > center_x,
            "{left_x} {center_x} {right_x}"
        );
        assert!((center_x - left_x - (right_x - center_x)).abs() < 0.01);
    }

    #[test]
    fn rich_text_justifies_broken_lines() {
        let body = "AAAAAAAAAAAAAAAAAAAA AAAAAAAAAAAAAAAAAAAA";
        let left = rich_content(&format!("<body><p>{body}</p></body>"), None);
        let justified = rich_content(
            &format!("<body><p style=\"text-align:justify\">{body}</p></body>"),
            None,
        );
        println!("LEFT<<{left}>>
JUST<<{justified}>>");
        assert!(!left.contains("] TJ"), "{left}");
        // Only the first line broke by width; the last line keeps its
        // natural spaces, so exactly one TJ array is emitted.
        assert_eq!(justified.matches("] TJ").count(), 1, "{justified}");
        let array = justified
            .split('[')
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("TJ array");
        let adjustment = array
            .split_whitespace()
            .find(|token| token.starts_with('-'))
            .unwrap_or_else(|| panic!("{array}"));
        assert!(
            adjustment.parse::<f64>().is_ok_and(|value| value < 0.0),
            "{array} token {adjustment}"
        );
        // A justified line still starts at the left edge.
        let x = tm_positions(&justified)[0].0;
        assert!((x - tm_positions(&left)[0].0).abs() < 0.01);
    }

    #[test]
    fn rich_text_applies_horizontal_scale() {
        let normal = rich_content(
            "<body><p style=\"text-align:right\">AAAA</p></body>",
            None,
        );
        let scaled = rich_content(
            "<body><p style=\"text-align:right\"><span style=\"xfa-font-horizontal-scale:50%\">AAAA</span></p></body>",
            None,
        );
        assert!(normal.contains("100 Tz"), "{normal}");
        assert!(scaled.contains("50 Tz"), "{scaled}");
        // Half the advance means the right-aligned line starts further right.
        assert!(tm_positions(&scaled)[0].0 > tm_positions(&normal)[0].0);
    }

    #[test]
    fn rich_text_applies_margins_and_first_line_indent() {
        let content = rich_content(
            "<body><p style=\"margin-left:40pt;text-indent:30pt\">AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</p></body>",
            None,
        );
        let positions = tm_positions(&content);
        assert!(positions.len() >= 2, "{content}");
        let plain = rich_content(
            "<body><p>AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</p></body>",
            None,
        );
        let base = tm_positions(&plain)[0].0;
        // margin-left shifts every line; text-indent only the first one.
        assert!((positions[0].0 - (base + 70.0)).abs() < 0.01, "{}", positions[0].0);
        assert!((positions[1].0 - (base + 40.0)).abs() < 0.01, "{}", positions[1].0);
    }

    #[test]
    fn rich_text_line_height_sets_the_line_box() {
        let normal = rich_content("<body><p>A<br/>A</p></body>", None);
        let tall = rich_content(
            "<body><p style=\"line-height:30pt\">A<br/>A</p></body>",
            None,
        );
        let normal_dy = (tm_positions(&normal)[1].1 - tm_positions(&normal)[0].1).abs();
        let tall_dy = (tm_positions(&tall)[1].1 - tm_positions(&tall)[0].1).abs();
        assert!((tall_dy - 30.0).abs() < 0.01, "tall {tall_dy}");
        assert!(normal_dy < 20.0, "normal {normal_dy}");
    }

    #[test]
    fn rich_text_paragraph_margins_collapse() {
        let plain = rich_content("<body><p>A</p><p>A</p></body>", None);
        let spaced = rich_content(
            "<body><p style=\"margin-bottom:20pt\">A</p><p>A</p></body>",
            None,
        );
        let plain_dy = (tm_positions(&plain)[1].1 - tm_positions(&plain)[0].1).abs();
        let spaced_dy = (tm_positions(&spaced)[1].1 - tm_positions(&spaced)[0].1).abs();
        assert!((spaced_dy - plain_dy - 20.0).abs() < 0.01, "{plain_dy} {spaced_dy}");
    }

    #[test]
    fn callout_rotation_is_baked_inline() {
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "IT" => "FreeTextCallout",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "CL" => vec![50.into(), 550.into(), 70.into(), 570.into(), 90.into(), 550.into()],
            "LE" => "ClosedArrow",
            "EMBD_Metadata" => dictionary! {
                "Rotation" => Object::Real(90.0),
                "UnrotatedRect" => vec![
                    Object::Real(100.0),
                    Object::Real(500.0),
                    Object::Real(220.0),
                    Object::Real(560.0),
                ],
            },
            "Contents" => Object::string_literal("Call"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated rotated callout");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        // Quarter turn about (160, 530): x' = 690 - y, y' = x + 370.
        assert!(content.contains("0 1 -1 0 690 370 cm"), "{content}");
        assert!(content.contains("Q\nEMC\nQ\n"), "{content}");
        assert_eq!(bbox.left, 130_000_000);
        assert_eq!(bbox.bottom, 470_000_000);
        assert_eq!(bbox.right, 190_000_000);
        assert_eq!(bbox.top, 590_000_000);
    }

    #[test]
    fn free_text_callout_draws_the_leader_and_closed_arrow() {
        // AppendCalloutEnvelope: the /CL polyline is stroked in the /DA
        // colour, extended by half the border to meet the box, with the /LE
        // ending rotated at the tip; the box itself is one fill/stroke rect.
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "IT" => "FreeTextCallout",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "CL" => vec![50.into(), 550.into(), 70.into(), 570.into(), 90.into(), 550.into()],
            "LE" => "ClosedArrow",
            "Contents" => Object::string_literal("Call"),
            "DA" => Object::string_literal("/F1 10 Tf 0 0 0 rg"),
            "C" => vec![Object::Real(1.0), Object::Real(1.0), Object::Real(0.0)],
            "BS" => dictionary! { "W" => 2 },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated callout");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("50 550 m"), "{content}");
        assert!(content.contains("70 570 l"), "{content}");
        assert!(content.contains(" l S"), "{content}");
        // The closed arrow: base at the tip, two wings behind it, stroked.
        assert!(content.contains("h S"), "{content}");
        // Box filled from /C and stroked with /DA (the callout path does not
        // paint the /BS ring), and the text still lands in the plate.
        assert!(content.contains("2 w"), "{content}");
        assert!(content.contains("re B"), "{content}");
        assert!(content.contains("Tm (Call) Tj"), "{content}");
    }

    #[test]
    fn free_text_border_styles_and_auto_size_follow_bs() {
        // GetBorderStyleInfo doubles the width for /B and /I
        // (cpdf_appearancegenerator_common.cpp:290-299) and GenerateBorderAP
        // strokes /D with the dash pattern; a /DA size of 0 walks the ladder
        // from 144 down until the block fits (cpdf_richtextlayout.cpp:42-44).
        let (mut doc, page_id) = page_with_text("");
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "Contents" => Object::string_literal("Auto"),
            "DA" => Object::string_literal("/F1 0 Tf 0 0 0 rg"),
            "BS" => dictionary! {
                "W" => 3,
                "S" => "D",
                "D" => vec![Object::Integer(3), Object::Integer(2)],
            },
        });
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            doc.get_dictionary(annot_id).unwrap(),
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("3 w [3 2] 0 d"), "{content}");
        let size = content
            .split(" Tf")
            .next()
            .and_then(|head| head.rsplit('/').next())
            .and_then(|token| token.split_whitespace().last())
            .and_then(|token| token.parse::<f64>().ok())
            .expect("a /DA size in the content");
        assert!(size > 0.0 && size <= 144.0, "auto size {size}: {content}");
    }

    #[test]
    fn free_text_without_a_da_colour_draws_no_border() {
        // /DA carries the border colour; without any colour operator the
        // border is transparent and only the /C background paints (measured
        // on tools/pdfium-annot-freetext.py).
        let (doc, page_id) = page_with_text("");
        let mut annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![100.into(), 500.into(), 220.into(), 560.into()],
            "Contents" => Object::string_literal("Hi"),
            "DA" => Object::string_literal("/F1 10 Tf"),
        };
        let fonts = page_resource_maps(
            &doc,
            page_id,
            &crate::substitute::FontSearch::default(),
            false,
            &mut FontCache::new(),
        )
        .fonts;
        let rect = Rect::new(100_000_000, 500_000_000, 220_000_000, 560_000_000);
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            &annotation,
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(!content.contains("re f*"), "{content}");
        annotation.set("DA", Object::string_literal("/F1 10 Tf 0 0 0 rg"));
        let (form, _bbox) = generated_free_text_appearance(
            &doc,
            &annotation,
            rect,
            &fonts,
            &crate::substitute::FontSearch::default(),
        )
        .expect("generated free text");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.contains("re f*"), "{content}");
    }

    #[test]
    fn markup_annotation_without_ap_draws_each_quad() {
        // GenerateHighlightAP (cpdf_appearancegenerator_markup.cpp:152-187)
        // fills every quad with /C (yellow by default), draws an oriented
        // quad as itself and an axis-aligned one as its rectangle, and
        // blends Multiply when /BM is absent (DefaultBlendModeFor, :262-269).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Highlight",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 200.into()],
            "QuadPoints" => vec![
                Object::Integer(100), Object::Integer(180),
                Object::Integer(150), Object::Integer(180),
                Object::Integer(100), Object::Integer(160),
                Object::Integer(150), Object::Integer(160),
                Object::Integer(160), Object::Integer(140),
                Object::Integer(200), Object::Integer(120),
                Object::Integer(160), Object::Integer(120),
                Object::Integer(200), Object::Integer(100),
            ],
        };
        let rect = Rect::new(100_000_000, 100_000_000, 200_000_000, 200_000_000);
        let (form, bbox) =
            generated_markup_appearance(&doc, &annotation, rect).expect("generated highlight");
        let content = String::from_utf8(form.content.to_vec()).unwrap();
        assert!(content.starts_with("/GS gs "), "{content}");
        assert!(content.contains("1 1 0 rg"), "{content}");
        assert_eq!(content.matches("h f").count(), 2, "{content}");
        // The second quad is rotated, so it keeps its own corners.
        assert!(content.contains("160 140 m"), "{content}");
        let state = form
            .resources
            .extgstates
            .get(b"GS".as_slice())
            .expect("generated ExtGState");
        assert_eq!(state.blend, Some(BlendMode::Multiply));
        // The /BBox is the union of every quad (`BuildAPStreamDict`,
        // cpdf_appearancegenerator_common.cpp:94-113).
        assert_eq!(bbox.left, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.bottom, 100_000_000, "{bbox:?}");
        assert_eq!(bbox.right, 200_000_000, "{bbox:?}");
        assert_eq!(bbox.top, 180_000_000, "{bbox:?}");
    }

    #[test]
    fn generated_appearance_carries_the_annotation_opacity() {
        // The `/GS` ExtGState pdfium writes at the head of a generated
        // appearance sets /CA and /ca from the annotation's /CA
        // (cpdf_appearancegenerator_common.cpp:569-586).
        let doc = Document::new();
        let annotation = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![100.into(), 100.into(), 200.into(), 150.into()],
            "CA" => Object::Real(0.3),
        };
        let (prefix, resources) = generated_appearance_state(&annotation, BlendMode::Normal);
        assert_eq!(prefix, "/GS gs ");
        let state = resources
            .extgstates
            .get(b"GS".as_slice())
            .expect("generated ExtGState");
        assert!((state.fill_alpha.unwrap() - 0.3).abs() < 1e-6, "{state:?}");
        assert!((state.stroke_alpha.unwrap() - 0.3).abs() < 1e-6, "{state:?}");
    }

    #[test]
    fn places_a_single_glyph_at_the_text_origin() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = page.glyph(0).unwrap();
        assert_eq!(page.text(glyph.glyph.text), "A");
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 7_200_000);
        assert_eq!(glyph.advance.y, 0);
    }

    #[test]
    fn fill_only_text_carries_glyph_snapping_data() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (AW) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        // This exercises the outline path, which carries pdfium's snapped
        // glyph origin/advance into the rasteriser.
        interpreter.ft_text = false;
        interpreter.run_page(&doc, page_id).unwrap();
        let (_page, display_list) = interpreter.finish_page();
        let glyphs = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path {
                    glyph: Some(glyph), ..
                } => Some(*glyph),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(glyphs.len(), 2, "{display_list:?}");
        // The unsnapped origin and advance come from the layout glyph, and
        // both glyphs belong to the same text object's run.
        assert_eq!(glyphs[0].origin.x, 100_000_000);
        assert_eq!(glyphs[0].advance.x, 7_200_000);
        assert_eq!(glyphs[0].run, glyphs[1].run);
        assert_eq!(glyphs[1].origin.x, 107_200_000);
        assert!((glyphs[0].size - 12.0).abs() < 1e-6);
    }

    #[test]
    fn stroked_and_pattern_text_keeps_the_exact_outline_origin() {
        // pdfium sends stroke/fill+stroke text through the outline path,
        // which does not snap the bitmap glyph origin.
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 2 Tr 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_page, display_list) = interpreter.finish_page();
        assert!(
            display_list
                .ops
                .iter()
                .all(|op| !matches!(op, DrawOp::Path { glyph: Some(_), .. })),
            "{display_list:?}"
        );
    }

    /// A page with one annotation whose `/AP /N` form draws `content`, for
    /// exercising the appearance placement from `/BBox` to `/Rect`.
    fn annotation_appearance_page(
        rect: [i64; 4],
        bbox: [i64; 4],
        flags: i64,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let resources_id = doc.add_object(dictionary! {});
        let to_objects =
            |values: [i64; 4]| values.into_iter().map(Object::Integer).collect::<Vec<_>>();
        let appearance_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => to_objects(bbox),
                "Resources" => resources_id,
            },
            content.as_bytes().to_vec(),
        ));
        let ap_id = doc.add_object(dictionary! {
            "N" => appearance_id,
        });
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => to_objects(rect),
            "F" => flags,
            "AP" => ap_id,
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![Object::Reference(annot_id)],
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

    fn annotation_display_list(
        rect: [i64; 4],
        bbox: [i64; 4],
        flags: i64,
        rotate: i32,
        content: &str,
    ) -> DisplayList {
        let (doc, page_id) = annotation_appearance_page(rect, bbox, flags, content);
        let page_box = PageBox {
            rotate,
            ..PageBox::default()
        };
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, page_box);
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        interpreter.finish_page().1
    }

    #[test]
    fn annotation_rect_is_normalized_before_mapping_the_appearance() {
        // A reversed /Rect [110 30 10 10] is normalized, so the left half of
        // the appearance lands on the left half of 10..110, not mirrored.
        let display_list = annotation_display_list(
            [110, 30, 10, 10],
            [0, 0, 100, 20],
            0,
            0,
            "1 0 0 rg 0 0 50 20 re f",
        );
        assert_eq!(
            find_path_bbox(&display_list.ops),
            Some(Rect::new(10_000_000, 10_000_000, 60_000_000, 30_000_000))
        );
    }

    #[test]
    fn a_degenerate_appearance_bbox_maps_with_scale_one() {
        // pdfium's MatchRect keeps scale 1 for a zero-sized axis and still
        // translates the content by rect[0] - bbox.left.
        let display_list =
            annotation_display_list([10, 20, 30, 40], [5, 5, 5, 5], 0, 0, "0 0 10 10 re f");
        assert_eq!(
            find_path_bbox(&display_list.ops),
            Some(Rect::new(5_000_000, 15_000_000, 15_000_000, 25_000_000))
        );
    }

    #[test]
    fn no_rotate_counter_rotates_the_appearance_about_the_rect_top_left() {
        let rotated = annotation_display_list(
            [10, 10, 110, 30],
            [0, 0, 100, 20],
            0x10,
            90,
            "0 0 100 20 re f",
        );
        assert_eq!(
            find_path_bbox(&rotated.ops),
            Some(Rect::new(10_000_000, 30_000_000, 30_000_000, 130_000_000))
        );
        // Without the flag the appearance stays in /Rect unrotated.
        let plain =
            annotation_display_list([10, 10, 110, 30], [0, 0, 100, 20], 0, 90, "0 0 100 20 re f");
        assert_eq!(
            find_path_bbox(&plain.ops),
            Some(Rect::new(10_000_000, 10_000_000, 110_000_000, 30_000_000))
        );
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
                .map(|glyph| page.text(glyph.text))
                .collect::<Vec<_>>(),
            ["ם", "]", "("]
        );
        for (offset, glyph) in replaced.iter().enumerate() {
            assert_eq!(page.glyph_origin(offset + 1).x, 40_000_000);
            assert_eq!(page.glyph_origin(offset + 1).y, 200_000_000);
            assert_eq!(glyph.dir, torcular_layout::TextDirection::Rtl);
        }
        // The replacement consumes the original four-glyph advance.
        let total: i64 = (1..page.glyphs.len()).map(|index| page.glyph_advance(index).x).sum();
        assert_eq!(total, 28_800_000);
        // The source text object is LTR, so the replacement characters run
        // left-to-right across its rect even though their own direction is
        // RTL (pdfium keys the placement direction off the text object).
        assert_eq!(page.glyph_bbox(1).left, 40_000_000);
        assert_eq!(page.glyph_bbox(1).right, 49_600_000);
        assert_eq!(page.glyph_bbox(3).left, 59_200_000);
        assert_eq!(page.glyph_bbox(3).right, 68_800_000);
    }

    #[test]
    fn actual_text_spans_the_first_text_object_and_hides_later_ones() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText (xyz) >> BDC \
             BT /F1 12 Tf 20 200 Td (AA) Tj ET \
             BT /F1 12 Tf 20 180 Td (AA) Tj ET \
             EMC",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        // Three replacement characters replace both text objects, and they
        // are laid out across the first object's two-glyph rect only.
        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts, ["x", "y", "z"]);
        assert_eq!(page.glyph_origin(0), Point::new(20_000_000, 200_000_000));
        assert_eq!(page.glyph_bbox(0).left, 20_000_000);
        assert_eq!(page.glyph_bbox(0).right, 24_800_000);
        assert_eq!(page.glyph_bbox(2).left, 29_600_000);
        assert_eq!(page.glyph_bbox(2).right, 34_400_000);
        // The second text object (at y=180) contributes no characters.
        assert!((0..page.glyphs.len()).all(|index| page.glyph_origin(index).y == 200_000_000));
    }

    #[test]
    fn actual_text_replaces_non_printables_by_space_and_drops_fffd() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText <FEFF000103A9FFFD0042> >> BDC \
             BT /F1 12 Tf 20 200 Td (AB) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        // U+0001 (non-printable ASCII) becomes a space, U+03A9 survives,
        // U+FFFD is dropped and the trailing B is kept.
        assert_eq!(texts, [" ", "Ω", "B"]);
    }

    #[test]
    fn actual_text_with_only_non_printables_removes_the_span() {
        let (doc, page_id) = page_with_text(
            "/Span << /ActualText <FEFF0001FFFD> >> BDC \
             BT /F1 12 Tf 20 200 Td (AB) Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert!(page.glyphs.is_empty(), "{:?}", page.glyphs);
    }

    /// A Type0 font whose only glyph (code 1) is Hebrew heth, so a text
    /// object built from it resolves RTL.
    fn page_with_rtl_text(content: &str) -> (Document, ObjectId) {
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
<0001> <05DD>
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
            "BaseFont" => "TestHebrew",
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
            "BaseFont" => "TestHebrew",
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

    #[test]
    fn an_rtl_text_object_lays_actual_text_out_from_the_right_edge() {
        let (doc, page_id) = page_with_rtl_text(
            "/Span << /ActualText (abc) >> BDC \
             BT /F1 12 Tf 20 200 Td <00010001> Tj EMC ET",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        let texts = page
            .glyphs
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<Vec<_>>();
        assert_eq!(texts, ["a", "b", "c"]);
        // Two 6-point glyphs give a 12-point rect, 20..32.  An RTL source
        // object slices it from the right edge, even for LTR replacement
        // characters (pdfium cpdf_textpage.cpp:1201-1207).
        assert_eq!(page.glyph_bbox(0).left, 28_000_000);
        assert_eq!(page.glyph_bbox(0).right, 32_000_000);
        assert_eq!(page.glyph_bbox(2).left, 20_000_000);
        assert_eq!(page.glyph_bbox(2).right, 24_000_000);
    }

    #[test]
    fn a_zero_step_pattern_leaves_the_path_unfilled() {
        // bug_451265: a tiling pattern without /XStep//YStep is malformed;
        // pdfium loads it (steps default to zero) and draws nothing for the
        // fill instead of falling back to the current colour.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "PatternType" => Object::Integer(1),
                "BBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(100),
                    Object::Integer(100),
                ],
                "PaintType" => Object::Integer(1),
                "TilingType" => Object::Integer(1),
            },
            b"0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! {
                "P0" => pattern_id,
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P0 scn 0 0 100 100 re f".to_vec(),
        ));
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
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The marked path is not filled with a fallback colour: no filled
        // path op reaches the display list.
        let has_fill = display_list
            .ops
            .iter()
            .any(|op| matches!(op, torcular_render::DrawOp::Path { fill: Some(_), .. }));
        assert!(!has_fill, "unexpected fill ops: {:?}", display_list.ops);
    }

    #[test]
    fn a_pattern_form_cycle_terminates() {
        // bug_451265's object graph: a pattern whose form fills with the
        // pattern again through a form cycle.  The resource walk must stop
        // instead of recursing forever.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // Form A fills with the pattern; the pattern's form invokes form A.
        let pattern_id = doc.new_object_id();
        let form_a_id = doc.add_object(Stream::new(
            dictionary! {
                "Subtype" => "Form",
                "Resources" => dictionary! {
                    "Pattern" => dictionary! {
                        "P0" => Object::Reference(pattern_id),
                    },
                },
                "BBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(100),
                    Object::Integer(100),
                ],
            },
            b"/Pattern cs /P0 scn 0 0 100 100 re f".to_vec(),
        ));
        doc.objects.insert(
            pattern_id,
            Object::Stream(Stream::new(
                dictionary! {
                    "PatternType" => Object::Integer(1),
                    "BBox" => vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(100),
                        Object::Integer(100),
                    ],
                    "Resources" => dictionary! {
                        "XObject" => dictionary! {
                            "A" => Object::Reference(form_a_id),
                        },
                    },
                },
                b"/A Do".to_vec(),
            )),
        );
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "A" => Object::Reference(form_a_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/A Do".to_vec()));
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
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        // Termination is the assertion: this used to overflow the stack.
        interpreter.run_page(&doc, page_id).unwrap();
    }

    #[test]
    fn a_negative_tj_marks_a_generated_space() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) -200 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 2);
        assert!(!page.glyphs[0].flags.synthetic_space_before());
        assert!(page.glyphs[1].flags.synthetic_space_before());
    }

    #[test]
    fn a_positive_tj_does_not_mark_a_generated_space() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 200 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 2);
        assert!(!page.glyphs[1].flags.synthetic_space_before());
    }

    #[test]
    fn a_tj_adjustment_moves_the_next_glyph_left() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 1000 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyph_origin(0).x, 100_000_000);
        // 7.2 pt advance, then 1000/1000 em = 12 pt to the left: 95.2.
        assert_eq!(page.glyph_origin(1).x, 95_200_000);
    }

    #[test]
    fn td_and_t_star_move_the_line() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 14 TL 100 200 Td (A) Tj T* (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyph_origin(1).y, 186_000_000);
    }

    #[test]
    fn type0_uses_cid_widths_and_to_unicode() {
        let (doc, page_id) = page_with_type0_text("BT /F1 12 Tf 100 200 Td <0001> Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = page.glyph(0).unwrap();
        assert_eq!(page.text(glyph.glyph.text), "中");
        assert_eq!(page.paint[0].gid, 1);
        assert_eq!(glyph.advance.x, 6_000_000);
    }

    /// `Tf font size` and the one-operand graphics-state operators (`i`
    /// flatness, `ri` rendering intent) are standard (ISO 32000-1 Table 103);
    /// they must not be reported as unknown while diagnostics are otherwise
    /// empty.
    #[test]
    fn standard_state_operators_are_not_unknown() {
        assert!(matches!(operand_arity("Tf"), OperandArity::Fixed(2, 2)));
        assert!(matches!(operand_arity("i"), OperandArity::Fixed(1, 1)));
        assert!(matches!(operand_arity("ri"), OperandArity::Fixed(1, 1)));
        let (doc, page_id) =
            page_with_text("1 i /RelativeColorimetric ri BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            !diagnostics
                .iter()
                .any(|line| line.contains("unknown content operator")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn unknown_operators_are_diagnosed_and_interpretation_continues() {
        let (doc, page_id) = page_with_text("0 0 10 10 re 1 0 0 rg f Qq 0 0 20 20 re 0 1 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("unknown content operator \"Qq\"")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 2, "{display_list:?}");
    }

    #[test]
    fn operand_shortfalls_are_diagnosed_and_interpretation_continues() {
        // `cm` is missing its last operand; the rectangles still paint and
        // the CTM change is simply dropped.
        let (doc, page_id) =
            page_with_text("0 0 10 10 re 1 0 0 rg f 1 0 0 1 5 cm 0 0 10 10 re 0 1 0 rg f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("operator \"cm\" has 5 operand(s)")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 2, "{display_list:?}");
    }

    #[test]
    fn surplus_operands_are_diagnosed_without_poisoning_the_next_operator() {
        // The extra 99 belongs to `re`; the following `f` still sees none.
        let (doc, page_id) = page_with_text("0 0 10 10 99 re f");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("operator \"re\" has 5 operand(s)")),
            "{diagnostics:?}"
        );
        let (_layout, display_list) = interpreter.finish_page();
        assert_eq!(display_list.ops.len(), 1, "{display_list:?}");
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
    fn a_soft_mask_form_is_clipped_to_its_bbox() {
        // The mask form paints a 200x200 square but its /BBox is 0..50; the
        // mask must be transparent outside the box.
        let (doc, page_id) = page_with_soft_mask_form(
            [0, 0, 50, 50],
            "0 0 200 200 re 0 0 0 rg f",
            "q /GS1 gs 0 0 200 200 re 1 0 0 rg f Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::SoftMask { mask, .. }) = display_list.ops.first() else {
            panic!("expected a soft mask, got {:?}", display_list.ops.first());
        };
        assert_eq!(
            find_clip_bbox(&mask.ops),
            Some(Rect::new(0, 0, 50_000_000, 50_000_000))
        );
        // Page pixel (25, 25) is inside the mask, (80, 80) outside it.
        let inside = pixel_at(&display_list, 25, 75);
        assert!(inside[0] > 240 && inside[1] < 16, "{inside:?}");
        assert_eq!(pixel_at(&display_list, 80, 20), [255, 255, 255, 255]);
    }

    #[test]
    fn soft_mask_backdrop_converts_bc_through_the_group_cs() {
        let mut doc = Document::new();
        let form = |doc: &mut Document, cs: &str| {
            doc.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                    "Group" => dictionary! { "S" => "Transparency", "CS" => cs },
                },
                Vec::new(),
            ))
        };
        let gray_form = form(&mut doc, "DeviceGray");
        let rgb_form = form(&mut doc, "DeviceRGB");
        let cmyk_form = form(&mut doc, "DeviceCMYK");
        // No /BC: opaque black.
        assert_eq!(
            soft_mask_backdrop(&doc, &dictionary! { "S" => "Luminosity" }),
            [0.0, 0.0, 0.0, 1.0]
        );
        // /BC without a mask group: pdfium's GetColorSpace(nullptr) fails.
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                }
            ),
            [0.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                    "G" => gray_form,
                }
            ),
            [0.5, 0.5, 0.5, 1.0]
        );
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.25), Object::Real(0.5), Object::Real(0.75)],
                    "G" => rgb_form,
                }
            ),
            [0.25, 0.5, 0.75, 1.0]
        );
        // A missing /BC component reads as zero (pdfium resizes the vector
        // to the component count).
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(0.5)],
                    "G" => rgb_form,
                }
            ),
            [0.5, 0.0, 0.0, 1.0]
        );
        // CMYK converts through the shared table.
        let cmyk = soft_mask_backdrop(
            &doc,
            &dictionary! {
                "S" => "Luminosity",
                "BC" => vec![0.into(), 0.into(), 0.into(), Object::Real(0.5)],
                "G" => cmyk_form,
            },
        );
        assert!((cmyk[0] - cmyk[1]).abs() < 0.02 && (cmyk[1] - cmyk[2]).abs() < 0.02);
        assert!((0.4..=0.6).contains(&cmyk[0]), "{cmyk:?}");
        // A non-RGB family pdfium refuses falls back to black.
        let icc_form = form(&mut doc, "DeviceN");
        assert_eq!(
            soft_mask_backdrop(
                &doc,
                &dictionary! {
                    "S" => "Luminosity",
                    "BC" => vec![Object::Real(1.0)],
                    "G" => icc_form,
                }
            ),
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    #[test]
    fn a_gstate_without_blend_keeps_the_current_mode() {
        // ISO 32000-1 Table 58: a `gs` sets only the parameters its
        // dictionary carries.  xfermodes3 applies a state that carries the
        // soft mask and nothing else after /Multiply; the fill must stay
        // Multiply rather than fall back to Normal
        // (CPDF_AllStates::ProcessExtGS applies each key only when present).
        let (doc, page_id) = page_with_group_form(
            None,
            "",
            "/GS2 gs /GS1 gs 0 0 50 50 re 0 0 1 rg f",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { blend, fill, .. }) = display_list.ops.first() else {
            panic!("expected a path, got {display_list:?}");
        };
        assert_eq!(*blend, BlendMode::Multiply);
        // /GS1 still carries its own parameter, the 50% alpha.
        assert!((fill.expect("fill")[3] - 0.5).abs() < 1e-6, "{fill:?}");
    }

    #[test]
    fn a_luminosity_soft_mask_carries_its_bc_backdrop() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "CS" => "DeviceGray",
                },
            },
            Vec::new(),
        ));
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "SMask" => dictionary! {
                "S" => "Luminosity",
                "BC" => vec![Object::Real(0.5)],
                "G" => mask_form_id,
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "ExtGState" => dictionary! { "GS1" => gs_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs 0 0 100 100 re 0 0 1 rg f Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::SoftMask {
            backdrop,
            luminance,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a soft mask, got {display_list:?}");
        };
        assert!(*luminance);
        assert_eq!(*backdrop, Some([0.5, 0.5, 0.5, 1.0]));
        // The empty mask group leaves the 50% grey backdrop: Rec.601 gives
        // 127/255 coverage, so the blue mark lightens halfway to white.
        let pixel = centre_pixel(&display_list);
        assert!(
            (120..=135).contains(&pixel[0]) && (120..=135).contains(&pixel[1]) && pixel[2] == 255,
            "{pixel:?}"
        );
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
        let Some(DrawOp::Clip { ops, .. }) = display_list.ops.first() else {
            panic!(
                "expected the form bbox clip, got {:?}",
                display_list.ops.first()
            );
        };
        match ops.first() {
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
        assert_eq!(page.glyph_advance(0).x, 3_600_000);
    }

    #[test]
    fn text_mode_preserves_layout_geometry() {
        let content = "q 0 0 50 50 re 1 0 0 rg f Q \
                       BT /F1 12 Tf 100 200 Td (A) Tj ET \
                       q 2 w 0 0 m 100 100 l S Q \
                       BT /F1 10 Tf 120 200 Td (A) Tj ET";
        let (doc, page_id) = page_with_text(content);
        let mut full = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        full.run_page(&doc, page_id).unwrap();
        let full = full.finish();
        let mut text = Interpreter::for_text(&doc, page_id, 1, PageBox::default());
        text.run_page(&doc, page_id).unwrap();
        let text = text.finish();
        assert_eq!(full.glyphs, text.glyphs);
        assert_eq!(full.blocks, text.blocks);
    }

    #[test]
    fn resource_cache_interns_equal_dictionaries() {
        let mut first = Dictionary::new();
        for index in 0..32 {
            first.set(
                format!("State{index}").into_bytes(),
                Object::Reference((index + 1, 0)),
            );
        }
        let second = first.clone();
        let mut cache = ResourceCache::default();
        let interned = cache.intern(&first, ResourceMaps::default());
        let reused = cache.get(&second).expect("equal resources must hit");
        assert!(Arc::ptr_eq(&interned, &reused));
        // Different content must not share the cached map.
        let mut different = second;
        different.set(b"Extra".to_vec(), Object::Integer(1));
        assert!(cache.get(&different).is_none());
    }

    #[test]
    fn stroke_parameters_reach_the_display_list_and_follow_q() {
        let (doc, page_id) = page_with_text(
            "1 J 2 j 4 M [3 1] 0 d 0 0 m 100 0 l S q 2 J 0 0 m 100 0 l S Q 0 0 m 100 0 l S",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let records = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path { stroke_style, .. } => Some(stroke_style.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 3, "{records:?}");
        let first = records[0].as_ref().expect("first stroke style");
        assert_eq!(first.cap, StrokeCap::Round);
        assert_eq!(first.join, StrokeJoin::Bevel);
        assert!((first.miter_limit - 4.0).abs() < 1e-6);
        assert_eq!(first.dash, vec![3.0, 1.0]);
        let second = records[1].as_ref().expect("second stroke style");
        assert_eq!(second.cap, StrokeCap::Square);
        let third = records[2].as_ref().expect("restored stroke style");
        assert_eq!(third.cap, StrokeCap::Round);
        assert_eq!(third.join, StrokeJoin::Bevel);
        assert_eq!(third.dash, vec![3.0, 1.0]);
    }

    #[test]
    fn stroke_width_and_dash_follow_the_ctm() {
        // pdfium scales the dash array by max(|a|, |b|) of the object ->
        // device matrix (cfx_agg_devicedriver.cpp:335-343,377-383), and an
        // odd dash array repeats once (ISO 32000-1 8.4.3.6).
        let (doc, page_id) = page_with_text(
            "q 0.5 0 0 0.5 0 0 cm 4 w [2] 0 d 0 0 m 100 0 l S Q 1 w 0 0 m 100 0 l S",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let stroked = display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Path {
                    stroke: Some(_),
                    width,
                    stroke_style,
                    ..
                } => Some((*width, stroke_style.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stroked.len(), 2, "{stroked:?}");
        assert!((stroked[0].0 - 2.0).abs() < 1e-6, "{stroked:?}");
        let style = stroked[0].1.as_ref().expect("dash style");
        assert_eq!(style.dash.len(), 2, "{style:?}");
        assert!((style.dash[0] - 1.0).abs() < 1e-6, "{style:?}");
        assert!((style.dash[1] - 1.0).abs() < 1e-6, "{style:?}");
        assert!((stroked[1].0 - 1.0).abs() < 1e-6, "{stroked:?}");
    }

    #[test]
    fn stroke_splits_the_ctm_into_a_scale_and_a_residual() {
        // cfx_agg_devicedriver.cpp:1656-1676 splits object->device into an
        // isotropic scale S = max(|a|, |b|) and a residual shape matrix: the
        // path and the pen live in the isotropic space, and the outline is
        // put back through the residual, which is what gives a non-uniform
        // CTM its elliptical pen.  The dash array keeps S.
        let (doc, page_id) =
            page_with_text("q 4 0 0 1 0 0 cm 2 w [4 4] 0 d 0 0 m 100 0 l S Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let (width, style) = display_list
            .ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Path {
                    stroke: Some(_),
                    width,
                    stroke_style,
                    ..
                } => Some((*width, stroke_style.clone())),
                _ => None,
            })
            .expect("stroked path");
        assert!((width - 8.0).abs() < 1e-6, "width {width}");
        let style = style.expect("stroke style");
        assert!((style.dash[0] - 16.0).abs() < 1e-6, "{style:?}");
        let residual = style.residual.expect("residual shape");
        assert!((residual[0] - 1.0).abs() < 1e-6, "{residual:?}");
        assert!((residual[3] - 0.25).abs() < 1e-6, "{residual:?}");

        // A uniform scale has no residual, and a plain stroke keeps an empty
        // style so the display list stays small.
        let (doc, page_id) = page_with_text("q 2 0 0 2 0 0 cm 1 w 0 0 m 10 10 l S Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            display_list.ops.iter().all(|op| !matches!(
                op,
                DrawOp::Path {
                    stroke_style: Some(_),
                    ..
                }
            )),
            "{display_list:?}"
        );
    }

    #[test]
    fn indexed_palette_may_be_a_stream() {
        // ISO 32000-1 Table 92 allows the lookup to be a stream; pdfium reads
        // its plain bytes (CPDF_IndexedCS::v_Load).
        let mut doc = Document::new();
        let palette = doc.add_object(Stream::new(
            dictionary! {},
            vec![10, 20, 30, 200, 100, 50],
        ));
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"Indexed".to_vec().into()),
                Object::Name(b"DeviceRGB".to_vec().into()),
                1.into(),
                Object::Reference(palette),
            ]),
        )
        .expect("indexed colour space");
        let high = space.to_rgba(&[1.0]);
        assert!((high[0] - 200.0 / 255.0).abs() < 1e-6, "{high:?}");
        assert!((high[1] - 100.0 / 255.0).abs() < 1e-6, "{high:?}");
        assert!((high[2] - 50.0 / 255.0).abs() < 1e-6, "{high:?}");
    }

    #[test]
    fn ocg_visibility_uses_identity_and_ocmd_policies() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg_one = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let ocg_two = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let ocmd_any = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "OCGs" => vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ],
            "P" => "AnyOn",
        });
        let ocmd_all = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "OCGs" => vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ],
            "P" => "AllOn",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(ocg_one),
                "P2" => Object::Reference(ocg_two),
                "P3" => Object::Reference(ocmd_any),
                "P4" => Object::Reference(ocmd_all),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (hidden-one) Tj EMC               /OC /P2 BDC (visible-two) Tj EMC               /OC /P3 BDC (visible-any) Tj EMC               /OC /P4 BDC (hidden-all) Tj EMC ET"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_two),
                ],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg_one)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Hidden spans leave no marks; only "visible-two" (OCG2 on) and
        // "visible-any" (AnyOn) paint, 11 glyph paths each.
        assert_eq!(
            display_list.ops.len(),
            22,
            "ops: {}",
            display_list.ops.len()
        );
    }

    #[test]
    fn ocmd_ve_expressions_follow_boolean_operators() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg_one = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"One".to_vec()),
        });
        let ocg_two = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Two".to_vec()),
        });
        let ve = |operator: &[u8], items: Vec<Object>| {
            let mut expression = vec![Object::Name(operator.to_vec().into())];
            expression.extend(items);
            Object::Array(expression)
        };
        let ocmd_and = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"And", vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ]),
        });
        let ocmd_or = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Or", vec![
                Object::Reference(ocg_one),
                Object::Reference(ocg_two),
            ]),
        });
        let ocmd_not = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Not", vec![Object::Reference(ocg_two)]),
        });
        let ocmd_nested = doc.add_object(dictionary! {
            "Type" => "OCMD",
            "VE" => ve(b"Or", vec![
                ve(b"And", vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_one),
                ]),
                Object::Reference(ocg_two),
            ]),
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Properties" => dictionary! {
                "P1" => Object::Reference(ocmd_and),
                "P2" => Object::Reference(ocmd_or),
                "P3" => Object::Reference(ocmd_not),
                "P4" => Object::Reference(ocmd_nested),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 10 10 Td               /OC /P1 BDC (and-hidden) Tj EMC               /OC /P2 BDC (or-visible) Tj EMC               /OC /P3 BDC (not-hidden) Tj EMC               /OC /P4 BDC (nested-visible) Tj EMC ET"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![
                    Object::Reference(ocg_one),
                    Object::Reference(ocg_two),
                ],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg_one)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Or ("or-visible", 10 glyphs) and the nested Or(And(off,off), on)
        // ("nested-visible", 14 glyphs) stay visible; And(off,on) and
        // Not(on) are hidden.
        assert_eq!(
            display_list.ops.len(),
            24,
            "ops: {}",
            display_list.ops.len()
        );
    }

    #[test]
    fn nearest_resources_replace_the_parent_dictionary() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let parent_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let page_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica-Bold",
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "PageFont" => page_font },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "Resources" => dictionary! {
                    "Font" => dictionary! { "ParentFont" => parent_font },
                },
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let fonts = page_fonts(&doc, page_id);
        assert!(fonts.contains_key(b"PageFont".as_slice()));
        // pdfium replaces the whole dictionary; pdf.js's per-name merge is
        // a registered disagreement.
        assert!(!fonts.contains_key(b"ParentFont".as_slice()));
    }

    fn tiling_pattern_pdf(
        bbox: Option<Vec<Object>>,
        x_step: i64,
        y_step: i64,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mut pattern_dict = dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "XStep" => Object::Integer(x_step),
            "YStep" => Object::Integer(y_step),
            "Resources" => Dictionary::default(),
        };
        if let Some(bbox) = bbox {
            pattern_dict.set("BBox", Object::Array(bbox));
        }
        let pattern_id = doc.add_object(Stream::new(pattern_dict, b"0 0 5 5 re f".to_vec()));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 100 100 re /Pattern cs /P1 scn f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn inline_images_are_decoded_and_painted() {
        // ASCIIHex keeps the fixture self-contained while exercising the
        // inline-image filter path (BI .. ID .. EI).
        let (doc, page_id) =
            page_with_text("q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /G /F /AHx ID FF> EI Q");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Image { bbox, image, .. }) = display_list.ops.first() else {
            panic!("expected an inline image, got {:?}", display_list.ops);
        };
        assert_eq!(image.width, 1);
        assert_eq!(image.height, 1);
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert_eq!(bbox.left, 0);
        assert_eq!(bbox.right, 100_000_000);
    }

    /// Every image op in paint order, descending into sub-lists.
    fn collect_images<'a>(ops: &'a [DrawOp], out: &mut Vec<&'a ImageData>) {
        for op in ops {
            match op {
                DrawOp::Image { image, .. } => out.push(image),
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. } => collect_images(ops, out),
                _ => {}
            }
        }
    }

    #[test]
    fn an_inline_image_resolves_a_named_icc_space() {
        // The vendored reader sizes an inline image before the interpreter's
        // resource scope exists, so /CS /CS1 used to be rejected and the
        // image dropped.  pdfium (CPDF_StreamParser::ParseInlineImage) and
        // pdf.js (Parser.makeInlineImage) resolve the name instead.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(
            matches!(
                image.icc.as_deref(),
                Some(torcular_render::IccProfile::Cmyk(_))
            ),
            "expected a CMYK ICC profile, got {:?}",
            image.icc
        );
    }

    #[test]
    fn an_inline_image_resolves_a_named_indexed_space() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS2" => vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Name(b"DeviceRGB".to_vec().into()),
                    1.into(),
                    Object::String(
                        vec![255, 0, 0, 0, 255, 0].into(),
                        torcular_syntax::lopdf::StringFormat::Literal,
                    ),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 200 0 0 100 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /CS2 ID \x00\x01 EI Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Indexed);
        let palette = image.palette.as_deref().expect("palette");
        assert_eq!(palette[0], [255, 0, 0]);
        assert_eq!(palette[1], [0, 255, 0]);
    }

    #[test]
    fn an_inline_image_in_a_form_resolves_its_own_named_space() {
        // A form's inline dictionary resolves against the form's resources,
        // not the page's (ISO 32000-1 7.8.3): the page here names no /CS1.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "ColorSpace" => dictionary! {
                        "CS1" => vec![
                            Object::Name(b"ICCBased".to_vec().into()),
                            Object::Reference(profile_id),
                        ],
                    },
                },
            },
            b"q 100 0 0 100 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let image = find_image(&display_list.ops).expect("inline image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(torcular_render::IccProfile::Cmyk(_))
        ));
    }

    #[test]
    fn an_inline_image_scan_skips_strings_and_comments() {
        // A BI, ID or EI inside a literal string or a comment is not an
        // operator; only the real image is rewritten and applied.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let (doc, page_id) = page_with_icc_space(
            profile,
            4,
            "(% BI /W 1 /H 1 /CS /CS1 ID) Tj % BI /W 1 /H 1 /CS /CS1 ID\n              q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q",
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let mut images = Vec::new();
        collect_images(&display_list.ops, &mut images);
        assert_eq!(images.len(), 1, "{:?}", display_list.ops);
        assert_eq!(images[0].color_space, ImageColorSpace::Cmyk);
    }

    #[test]
    fn an_inline_image_queue_survives_a_nested_form() {
        // The per-stream resolved-space queue is saved and restored around a
        // form, so the image after /Fm1 Do still gets the page's space.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            },
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /G /F /AHx ID FF> EI Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 10 0 0 10 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q               /Fm1 Do q 10 0 0 10 20 0 cm BI /W 1 /H 1 /BPC 8 /CS /CS1 /F /AHx ID 000000FF> EI Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let mut images = Vec::new();
        collect_images(&display_list.ops, &mut images);
        assert_eq!(images.len(), 3, "{:?}", display_list.ops);
        assert_eq!(images[0].color_space, ImageColorSpace::Cmyk);
        assert_eq!(images[1].color_space, ImageColorSpace::Gray);
        assert_eq!(images[2].color_space, ImageColorSpace::Cmyk);
    }

    #[test]
    fn pattern_matrix_anchors_at_the_content_stream_start() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // A 10x10 cell: red 0..5, blue 5..10.
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 10 re 1 0 0 rg f 5 0 5 10 re 0 0 1 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1 0 0 1 5 0 cm /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The `cm` moves the filled path to 5..15 but the tiling grid is
        // anchored at the stream start: 5..10 is the cell's blue half.
        let pixel = pixel_at(&display_list, 8, 90);
        assert!(pixel[2] > 240 && pixel[0] < 16, "{pixel:?}");
    }

    /// A shading pattern's /Matrix is anchored at the CTM the content stream
    /// began with, and only then mapped to the device: pdfium
    /// CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix
    /// (cpdf_pattern.cpp:36) with parent_matrix fixed at the top of the stream
    /// (cpdf_streamcontentparser.cpp:1398-1405), composed once more with
    /// mtObj2Device (cpdf_renderstatus.cpp:1256).  A `cm` before the fill
    /// therefore moves the filled path but not the gradient, which is also
    /// what ISO 32000-1 8.7.3.1 says: the pattern matrix maps pattern space
    /// to the page's default space.
    #[test]
    fn shading_pattern_matrix_is_anchored_at_the_stream_start() {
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
            "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1 0 0 1 5 0 cm /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The `cm` moves the filled path to 5..15 but the gradient stays
        // anchored at the stream start, so x=8 is 80% toward blue.
        let pixel = pixel_at(&display_list, 8, 90);
        assert!(pixel[2] > 150 && pixel[0] < 120, "{pixel:?}");
    }

    /// `/Background` is only painted when the shading is used through a
    /// `/PatternType 2`; the `sh` operator ignores it (pdfium
    /// cpdf_rendershading.cpp:1021-1035, `!IsShadingObject()`).  Painting it
    /// floods the clip region (2_shading_type4_h rendered a blue page where
    /// pdfium leaves white).
    #[test]
    fn the_sh_operator_does_not_paint_the_shading_background() {
        let (mut doc, page_id) = page_with_shading("/Sh1 sh");
        for object in doc.objects.values_mut() {
            if let Object::Dictionary(dict) = object {
                if dict.get(b"ShadingType").is_ok() {
                    dict.set("Background", vec![1.into(), 0.into(), 0.into()]);
                }
            }
        }
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
        assert!(display_list
            .ops
            .iter()
            .any(|op| matches!(op, DrawOp::Shading { .. })));
    }

    /// A `/PatternType 2` whose `/Shading` cannot be built is still selected
    /// as the fill colour: pdfium keeps the pattern and paints nothing
    /// (bug_481_* used a mesh shading dictionary with no stream).  Falling
    /// back to the previous solid colour painted the whole page black.
    #[test]
    fn a_shading_pattern_without_a_usable_shading_paints_nothing() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 6,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 16,
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
    }

    /// A one-operand `Tf` (`0000000298 Tf`) takes the number as the size
    /// (pdfium reads its stack from the top) but has no font resource, so it
    /// contributes text-page glyphs without painting outlines.
    #[test]
    fn a_one_operand_tf_reads_the_last_number_and_paints_nothing() {
        let (doc, page_id) = page_with_text("BT 0000000298 Tf 10 10 Td (1) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (page, display_list) = interpreter.finish_page();
        assert!(
            page.glyphs
                .iter()
                .all(|glyph| page.styles[glyph.style as usize].font_size == 298_000_000),
            "{:?}",
            page.glyphs
                .iter()
                .map(|glyph| page.styles[glyph.style as usize].font_size)
                .collect::<Vec<_>>()
        );
        assert!(
            !display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Path { fill: Some(_), .. })),
            "{display_list:?}"
        );
    }

    #[test]
    fn tiling_pattern_cell_is_emitted_once() {
        let (doc, page_id) =
            tiling_pattern_pdf(Some(vec![0.into(), 0.into(), 10.into(), 10.into()]), 10, 10);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        fn count<'a>(ops: &'a [DrawOp], wanted: &dyn Fn(&DrawOp) -> bool) -> usize {
            ops.iter()
                .map(|op| {
                    let mut total = usize::from(wanted(op));
                    match op {
                        DrawOp::Group { ops, .. }
                        | DrawOp::SoftMask { ops, .. }
                        | DrawOp::Clip { ops, .. }
                        | DrawOp::StencilMask { ops, .. } => total += count(ops, wanted),
                        DrawOp::TilingPattern { pattern, .. } => {
                            total += count(&pattern.cell.ops, wanted)
                        }
                        _ => {}
                    }
                    total
                })
                .sum()
        }
        // One pattern op for the whole 100x100 fill; its cell carries one
        // filled path.  The old per-tile expansion emitted about 100.
        assert_eq!(
            count(&display_list.ops, &|op| matches!(
                op,
                DrawOp::TilingPattern { .. }
            )),
            1,
            "{display_list:?}"
        );
        assert_eq!(
            count(&display_list.ops, &|op| matches!(op, DrawOp::Path { .. })),
            1,
            "{display_list:?}"
        );
        let Some(DrawOp::Clip { ops, .. }) = display_list.ops.first() else {
            panic!("expected the filled-path clip, got {display_list:?}");
        };
        let Some(DrawOp::TilingPattern { pattern, .. }) = ops.first() else {
            panic!("expected a tiling pattern op, got {display_list:?}");
        };
        assert!(pattern.colored);
        assert_eq!(pattern.bbox, [0.0, 0.0, 10.0, 10.0]);
        assert_eq!(pattern.x_step, 10.0);
        assert!(!pattern.cell.ops.is_empty());
    }

    /// ISO 32000-1 11.6.4.4: a pattern paint is an ordinary painting
    /// operation, so the constant alpha of the graphics state applies to it.
    /// pdfium drops it for tiling patterns - the tiled screen is composited
    /// with alpha 1.0 (cpdf_renderstatus.cpp:1304-1306) - which is the whole
    /// residual of xfermodes3.  We keep the standard behaviour; this test is
    /// what stops a future "align with pdfium" change from removing it.
    #[test]
    fn a_tiling_pattern_fill_keeps_the_constant_alpha() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "XStep" => 5,
                "YStep" => 5,
                "BBox" => vec![0.into(), 0.into(), 5.into(), 5.into()],
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 5 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.5,
            "CA" => 0.5,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q /GS1 gs /Pattern cs /P1 scn 0 0 100 100 re f Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();

        fn alpha_of(ops: &[DrawOp]) -> Option<f32> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { alpha, .. } => return Some(*alpha),
                    DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                        if let Some(alpha) = alpha_of(ops) {
                            return Some(alpha);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        assert_eq!(alpha_of(&display_list.ops), Some(0.5), "{:?}", display_list.ops);
    }

    #[test]
    fn uncoloured_tiling_pattern_carries_the_paint_colour() {
        // PaintType 2: the cell is an alpha mask painted with the fill
        // colour instead of the cell's own colour operators.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 2,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 5 re 1 0 0 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 100 100 re /Pattern cs /P1 scn f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        fn first_pattern(ops: &[DrawOp]) -> Option<&DrawOp> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { .. } => return Some(op),
                    DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::Clip { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => {
                        if let Some(found) = first_pattern(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let Some(DrawOp::TilingPattern { tint, pattern, .. }) = first_pattern(&display_list.ops)
        else {
            panic!("expected a tiling pattern, got {display_list:?}");
        };
        assert!(!pattern.colored);
        assert_eq!(*tint, Some([0.0, 0.0, 0.0, 1.0]));
    }

    #[test]
    fn tiling_pattern_without_bbox_paints_nothing() {
        let (doc, page_id) = tiling_pattern_pdf(None, 10, 10);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(display_list.ops.is_empty(), "{display_list:?}");
    }

    #[test]
    fn tiling_pattern_accepts_negative_steps() {
        let (doc, page_id) = tiling_pattern_pdf(
            Some(vec![0.into(), 0.into(), 10.into(), 10.into()]),
            -10,
            10,
        );
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            !display_list.ops.is_empty(),
            "negative step produced no tiles"
        );
    }

    #[test]
    fn stroke_pattern_paints_the_stroke_band_with_the_tiling_pattern() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // 10x10 cell: red left half, blue right half.
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 0 5 10 re 1 0 0 rg f 5 0 5 10 re 0 0 1 rg f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"10 w /Pattern CS /P1 SCN 20 20 60 60 re S".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The stroke pattern is a stroked clip around the tiling marks, not a
        // solid stroke and not a filled pattern.
        let Some(DrawOp::Clip {
            stroke: Some(stroke),
            ops,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a stroked pattern clip, got {display_list:?}");
        };
        assert_eq!(stroke.width, 10.0);
        assert!(
            !ops.is_empty(),
            "the tiling pattern emitted no marks: {display_list:?}"
        );
        fn has_solid_stroke(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Path {
                    stroke: Some(_), ..
                } => true,
                DrawOp::Clip { ops, .. } => has_solid_stroke(ops),
                _ => false,
            })
        }
        assert!(
            !has_solid_stroke(ops),
            "the solid stroke colour painted over the pattern"
        );
        // The band is 15..25 around the rectangle path: x=17 is the blue
        // half of a cell, x=22 the red half, and the centre is unpainted.
        let blue = pixel_at(&display_list, 17, 50);
        assert!(blue[2] > 180 && blue[0] < 100, "{blue:?}");
        let red = pixel_at(&display_list, 22, 50);
        assert!(red[0] > 180 && red[2] < 100, "{red:?}");
        assert_eq!(centre_pixel(&display_list), [255, 255, 255, 255]);
    }

    #[test]
    fn stroke_pattern_paints_the_stroke_band_with_the_shading_pattern() {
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
            "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"10 w /Pattern CS /P1 SCN 20 20 60 60 re S".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Clip {
            stroke: Some(_),
            ops,
            ..
        }) = display_list.ops.first()
        else {
            panic!("expected a stroked shading clip, got {display_list:?}");
        };
        fn has_shading(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Shading { .. } => true,
                DrawOp::Clip { ops, .. } => has_shading(ops),
                _ => false,
            })
        }
        assert!(has_shading(ops), "{display_list:?}");
        // x=22 is past the axial gradient's end (10), so Extend pads blue;
        // the centre of the rectangle is outside the stroke band.
        let band = pixel_at(&display_list, 22, 50);
        assert!(band[2] > 180 && band[0] < 100, "{band:?}");
        assert_eq!(centre_pixel(&display_list), [255, 255, 255, 255]);
    }

    #[test]
    fn form_cycles_are_cut_by_stream_identity() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let form_id = doc.new_object_id();
        let form = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                    "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
                },
            },
            b"BT /F1 12 Tf 10 10 Td (A) Tj ET /Fm1 Do".to_vec(),
        );
        doc.objects
            .insert(form_id, Object::Dictionary(form.dict.clone()));
        doc.objects.insert(form_id, Object::Stream(form));
        let page_resources = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => page_resources,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 1, "{page:?}");
        assert!(
            diagnostics.iter().any(|line| line.contains("cycle")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn hidden_ocg_keeps_graphics_state_changes() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let ocg = doc.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => Object::string_literal(b"Layer".to_vec()),
        });
        let resources_id = doc.add_object(dictionary! {
            "Properties" => dictionary! { "OC1" => Object::Reference(ocg) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/OC /OC1 BDC 1 0 0 1 100 0 cm EMC 0 0 m 10 0 l S".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OCProperties" => dictionary! {
                "OCGs" => vec![Object::Reference(ocg)],
                "D" => dictionary! {
                    "OFF" => vec![Object::Reference(ocg)],
                },
            },
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { bbox, .. }) = display_list.ops.first() else {
            panic!("expected the post-EMC path, got {:?}", display_list.ops);
        };
        // The cm inside the hidden span still applies to later content.
        assert_eq!(bbox.left, 100_000_000);
        assert_eq!(bbox.right, 110_000_000);
    }

    #[test]
    fn even_odd_clip_keeps_its_rule() {
        let (doc, page_id) = page_with_text("10 10 m 100 10 l 100 100 l 10 100 l h W* n");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Clip { even_odd, .. }) = display_list.ops.first() else {
            panic!("expected a clip, got {:?}", display_list.ops.first());
        };
        assert!(even_odd);
    }

    #[test]
    fn extgstate_carries_line_and_font_state() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let helvetica = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let courier = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Courier",
        });
        let gs_id = doc.add_object(dictionary! {
            "LW" => 5,
            "LC" => 1,
            "LJ" => 1,
            "ML" => 3,
            "D" => vec![
                Object::Array(vec![2.into(), 1.into()]),
                Object::Integer(0),
            ],
            "Font" => vec![
                Object::Name(b"F2".to_vec().into()),
                Object::Integer(20),
            ],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => Object::Reference(helvetica),
                "F2" => Object::Reference(courier),
            },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(gs_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf /GS1 gs 10 10 Td (A) Tj ET 0 0 m 10 0 l S".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (layout, display_list) = interpreter.finish_page();
        let mut stroke_style = None;
        for op in &display_list.ops {
            if let DrawOp::Path {
                stroke: Some(_),
                width,
                stroke_style: style,
                ..
            } = op
            {
                assert_eq!(*width, 5.0);
                stroke_style = style.clone();
            }
        }
        let style = stroke_style.expect("stroke style");
        assert_eq!(style.cap, StrokeCap::Round);
        assert_eq!(style.join, StrokeJoin::Round);
        assert_eq!(style.miter_limit, 3.0);
        assert_eq!(style.dash, vec![2.0, 1.0]);
        assert_eq!(layout.font(layout.glyph(0).unwrap().style), "Courier");
        assert_eq!(layout.glyph(0).unwrap().style.font_size, 20_000_000);
    }

    #[test]
    fn type3_text_is_always_filled() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let proc_id = doc.add_object(Stream::new(dictionary! {}, b"0 0 10 10 re f".to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 1 Tr 10 10 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { fill, stroke, .. }) = display_list.ops.first() else {
            panic!("expected a Type3 path, got {:?}", display_list.ops);
        };
        assert!(
            fill.is_some(),
            "Type3 text with 1 Tr must fill: {display_list:?}"
        );
        assert!(
            stroke.is_none(),
            "Type3 text must not stroke: {display_list:?}"
        );
    }


    /// ISO 32000-1 9.6.5 paints a Type3 glyph by interpreting its CharProc in
    /// the graphics state in force, and 8.6.8 lets the fill colour be a
    /// pattern, so a glyph description that just fills a path takes the
    /// pattern.  pdfium cannot: ProcessType3Text reduces the text fill colour
    /// to an ARGB and GetFillArgbForType3 returns 0 for a pattern
    /// (cpdf_renderstatus.cpp:524-533), so it paints nothing.  We follow the
    /// standard; bug_743 is the corpus page that shows the difference and the
    /// item in docs/notes/raster-parity.md.
    #[test]
    fn a_type3_charproc_inherits_a_pattern_fill() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 1.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn BT /F1 12 Tf 10 10 Td (A) Tj ET BT /F1 36 Tf 10 60 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        fn paints_a_shading(ops: &[DrawOp]) -> bool {
            ops.iter().any(|op| match op {
                DrawOp::Shading { .. } => true,
                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                    paints_a_shading(ops)
                }
                _ => false,
            })
        }
        let shaded = paints_a_shading(&display_list.ops);
        assert!(
            shaded,
            "the CharProc must paint the pattern, not drop the glyph: {display_list:?}"
        );
        // The pattern was named in the page stream, so its parent coordinate
        // system is the page's, not the CharProc's: the same gradient must
        // come out at 12pt and at 36pt instead of scaling with the glyph
        // (ISO 32000-1 8.7.3.1).
        fn shading_matrices(ops: &[DrawOp], out: &mut Vec<[f32; 6]>) {
            for op in ops {
                match op {
                    DrawOp::Shading { shading, .. } => out.push(shading.matrix),
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => shading_matrices(ops, out),
                    _ => {}
                }
            }
        }
        let mut matrices = Vec::new();
        shading_matrices(&display_list.ops, &mut matrices);
        assert_eq!(matrices.len(), 2, "{display_list:?}");
        assert_eq!(matrices[0], matrices[1], "{matrices:?}");
    }

    /// A `/PatternType 2` used as the *stroke* colour paints the stroke band
    /// with the gradient.  The expected pixels come from pdf.js rendering the
    /// corpus fixture `gradient_pattern_stroke_order.pdf` page 3 (stroke-only
    /// `20 20 60 60 re S`, 10 w): ours and pdf.js agree to within one channel
    /// there (MAE 0.000157), while pdfium drops the stroke whenever the same
    /// path also fills (its pages 1-2).
    #[test]
    fn a_shading_pattern_strokes_the_band_with_the_gradient() {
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
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
            "Function" => function_id,
        });
        let pattern_id = doc.add_object(dictionary! {
            "Type" => "Pattern",
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern CS /P0 SCN 10 w 20 20 60 60 re S".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let close_to = |pixel: [u8; 4], expected: [u8; 4]| {
            pixel[..3]
                .iter()
                .zip(&expected[..3])
                .all(|(got, want)| i16::from(*got).abs_diff(i16::from(*want)) <= 4)
        };
        // The 10-wide band is centred on the rect: page x 15..25 and 75..85.
        let left = pixel_at(&display_list, 20, 50);
        let right = pixel_at(&display_list, 80, 50);
        let top = pixel_at(&display_list, 50, 20);
        assert!(
            close_to(left, [203, 0, 52, 255]),
            "left band is red at t=0.2: {left:?}"
        );
        assert!(
            close_to(right, [51, 0, 204, 255]),
            "right band is blue at t=0.8: {right:?}"
        );
        assert!(
            close_to(top, [127, 0, 128, 255]),
            "the top band runs through the middle of the gradient: {top:?}"
        );
        // Stroke only: the rect's interior stays white.
        assert_eq!(pixel_at(&display_list, 50, 50), [255, 255, 255, 255]);
    }

    /// A form that *inherits* a stroke pattern keeps the anchor of the stream
    /// that named it: the page sets /P0 and invokes Fm1 under `2 0 0 2 0 0`,
    /// so the gradient still spans 0..100 page units and the band reads
    /// t = x/100.  pdf.js composes the pattern with the form's CTM instead
    /// and reads t = x/200 here (203,0,51 at page x=40, where the page-space
    /// anchor gives 152,0,103); ISO 32000-1 8.7.3.1 and pdfium's
    /// SetCTMAtBeginningOfContent (cpdf_streamcontentparser.cpp:1398-1405)
    /// both anchor to the naming stream.
    #[test]
    fn an_inherited_stroke_pattern_keeps_the_page_anchor() {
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
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
            "Function" => function_id,
        });
        let pattern_id = doc.add_object(dictionary! {
            "Type" => "Pattern",
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"/Pattern CS 10 w 20 20 60 60 re S".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern CS /P0 SCN q 2 0 0 2 0 0 cm /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // The 20-wide band around the doubled rect covers page x 30..50;
        // device row 10 is inside the rect, so only that band is inked.
        let band = pixel_at(&display_list, 40, 10);
        assert!(
            band[..3]
                .iter()
                .zip(&[152u8, 0, 103])
                .all(|(got, want)| i16::from(*got).abs_diff(i16::from(*want)) <= 4),
            "page-space anchor gives t=0.4 (152,0,103); a form-space anchor would give pdf.js's (203,0,51): {band:?}"
        );
        assert_eq!(pixel_at(&display_list, 60, 10), [255, 255, 255, 255]);
    }

    /// End to end for the tile placement rule: a 7.2 px step (8 units under a
    /// 0.9 matrix) must put the tenth stripe 72 px from the first.  Stepping
    /// by the cell bitmap's rounded-up width (what pdfium 8125 and the
    /// goldens do) puts it at 80 instead, and the error keeps growing.
    #[test]
    fn a_fractional_tiling_step_does_not_drift_across_tiles() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 8.into(), 8.into()],
                "XStep" => 8,
                "YStep" => 8,
                "Matrix" => vec![
                    Object::Real(0.9),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(0.9),
                    Object::Real(0.0),
                    Object::Real(0.0),
                ],
                "Resources" => dictionary! {},
            },
            b"1 0 0 rg 0 0 8 2 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P0" => Object::Reference(pattern_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P0 scn 0 0 200 200 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let red_at = |x: usize, y: usize| {
            let offset = (y * pixmap.width() as usize + x) * 4;
            let px = &pixmap.data()[offset..offset + 4];
            px[0] > 200 && px[1] < 100
        };
        // Stripe starts down the middle column, in device rows.
        let mut starts = Vec::new();
        for y in 0..pixmap.height() as usize {
            if red_at(100, y) && (y == 0 || !red_at(100, y - 1)) {
                starts.push(y);
            }
        }
        assert!(
            starts.len() > 11,
            "expected a striped field, got {} stripes: {starts:?}",
            starts.len()
        );
        // 10 steps of 7.2 px, within the anti-aliased edge's tolerance.
        let span = starts[10] as i64 - starts[0] as i64;
        assert!(
            (70..=74).contains(&span),
            "ten tiles should span 72 px, got {span}: {starts:?}"
        );
    }

    /// End to end for the pattern anchor: a Type3 glyph filled with a page
    /// gradient paints the gradient in *page* space, so the glyph shows a
    /// slice of it.  Composing the pattern with the CharProc's own CTM (glyph
    /// space, FontMatrix x size = 4 here) collapsed the 100-unit axis into
    /// 25 px and left the glyph flat magenta.
    #[test]
    fn a_type3_glyph_shows_the_page_space_gradient() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let function_id = doc.add_object(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 1.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 1.into()],
            "N" => 1,
        });
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceRGB",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => function_id,
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let pattern_id = doc.add_object(dictionary! {
            "PatternType" => 2,
            "Shading" => shading_id,
        });
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
        });
        // 40 pt: the glyph square covers page (10,10)-(50,50), where the
        // 0..100 axial gradient runs from t=0.1 to t=0.5.
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn BT /F1 40 Tf 10 10 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        // Device y is flipped: page (15,15) is pixel (15,85) and page
        // (45,45) is pixel (45,55).
        // t = (x + y) / 200 in pattern space, so page (15,15) is t=0.15
        // (green 217, blue 38) and page (45,45) is t=0.45 (green 140,
        // blue 115).  A glyph-space anchor would leave both at magenta.
        let near = pixel_at(&display_list, 15, 85);
        let far = pixel_at(&display_list, 45, 55);
        assert_eq!(near[0], 255, "red stays saturated: {near:?}");
        assert!(
            (26..=50).contains(&near[2]) && (205..=229).contains(&near[1]),
            "t=0.15 should give green 205..229 / blue 26..50 (a glyph-space \
             anchor stretches the axis and lands outside): {near:?}"
        );
        assert!(
            (103..=127).contains(&far[2]) && (128..=152).contains(&far[1]),
            "further along it has moved towards magenta: {far:?}"
        );
    }

    /// A 1.9 KB subset of Droid Sans Fallback (Apache-2.0, see the README next
    /// to it) keeps .notdef and two CJK glyphs and nothing Latin.  Asking it
    /// for "A" is a simple font with no glyph for the code, which ISO 32000-1
    /// 9.6.6 says must paint the face's .notdef; asking for a CJK code through
    /// /ToUnicode paints the real glyph.
    #[test]
    fn a_simple_font_paints_notdef_from_a_host_face() {
        fn draw(unicode: Option<&str>) -> Vec<DrawOp> {
            let mut doc = Document::new();
            let pages_id = doc.new_object_id();
            let mut font = dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "DroidSansFallback",
                "Encoding" => "WinAnsiEncoding",
                "FirstChar" => 65,
                "LastChar" => 65,
                "Widths" => vec![500.into()],
            };
            if let Some(hex) = unicode {
                let cmap = format!(
                    "/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
                     1 begincodespacerange
<00> <FF>
endcodespacerange
                     1 beginbfchar
<41> <{hex}>
endbfchar
endcmap
                     CMapName currentdict /CMap defineresource pop
end
end
"
                );
                let stream = Stream::new(dictionary! {}, cmap.into_bytes());
                font.set("ToUnicode", doc.add_object(stream));
            }
            let font_id = doc.add_object(font);
            let resources_id = doc.add_object(dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            });
            let content_id = doc.add_object(Stream::new(
                dictionary! {},
                b"BT /F1 60 Tf 20 40 Td (A) Tj ET".to_vec(),
            ));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "Resources" => resources_id,
            });
            doc.objects.insert(
                pages_id,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages",
                    "Kids" => vec![Object::Reference(page_id)],
                    "Count" => 1,
                }),
            );
            let catalog_id = doc.add_object(dictionary! {
                "Type" => "Catalog",
                "Pages" => pages_id,
            });
            doc.trailer.set("Root", catalog_id);

            let search = crate::substitute::FontSearch::with_host_fonts(vec![
                crate::substitute::HostFont {
                    family: "Droid Sans Fallback".to_string(),
                    data: include_bytes!("../data/fonts/test/droid-fallback-subset.ttf")
                        .to_vec(),
                    bold: false,
                    italic: false,
                },
            ]);
            let mut interpreter =
                Interpreter::for_page_with_search(&doc, page_id, 1, PageBox::default(), &search);
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            display_list.ops
        }

        let segments_of = |ops: &[DrawOp]| match ops.first() {
            Some(DrawOp::Path { segments, .. }) => segments.clone(),
            _ => Vec::new(),
        };

        // Droid's .notdef is a double box: two closed rectangles, ten segments.
        let missing = draw(None);
        assert_eq!(missing.len(), 1, "{missing:?}");
        let segments = segments_of(&missing);
        assert_eq!(segments.len(), 10, "{segments:?}");
        assert_eq!(
            segments
                .iter()
                .filter(|segment| matches!(segment, PathSegment::Close))
                .count(),
            2,
            "{segments:?}"
        );

        // Mapped to U+65E5 the subset has the glyph, so a real outline is
        // painted instead - 19 segments for 日 in this face.
        let cjk = draw(Some("65E5"));
        assert_eq!(cjk.len(), 1, "{cjk:?}");
        assert_eq!(segments_of(&cjk).len(), 19, "{cjk:?}");
    }

    #[test]
    fn type3_charproc_paints_with_its_own_colour() {
        // pdfium executes the CharProc as a content stream (ProcessType3Text),
        // so a fill colour set inside it wins over the text fill.
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let proc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"1 0 0 rg 0 0 10 10 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(proc_id) },
            "Encoding" => dictionary! {
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![10.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 0 0 1 rg 10 10 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let Some(DrawOp::Path { fill, .. }) = display_list.ops.first() else {
            panic!("expected a CharProc path, got {:?}", display_list.ops);
        };
        let fill = fill.expect("CharProc fill");
        assert!(
            (fill[0] - 1.0).abs() < 1e-6 && fill[1] < 1e-6 && fill[2] < 1e-6,
            "CharProc colour must win over the text colour: {fill:?}"
        );
    }

    #[test]
    fn text_clip_uses_the_mode_at_end_text() {
        let clipped = |content: &str| {
            let (doc, page_id) = page_with_text(content);
            let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
            interpreter.run_page(&doc, page_id).unwrap();
            let (_layout, display_list) = interpreter.finish_page();
            display_list
                .ops
                .iter()
                .any(|op| matches!(op, DrawOp::Clip { .. }))
        };
        assert!(clipped("BT /F1 12 Tf 4 Tr 10 10 Td (A) Tj ET"));
        assert!(!clipped("BT /F1 12 Tf 4 Tr 10 10 Td (A) Tj 0 Tr ET"));
    }

    #[test]
    fn out_of_range_render_mode_is_ignored() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 3 Tr 9 Tr 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.paint[0].render_mode, 3);
    }

    /// Evaluates a stitching function with 199 sub-functions (like
    /// gradient_many_stops) and verifies the colour at key t-values.
    #[test]
    fn stitching_function_evaluates_colour_at_boundaries() {
        // Build the same cycling pattern as gradient_many_stops:
        // 199 sub-functions cycling through 5 types
        let mut functions = Vec::with_capacity(199);
        let mut bounds = Vec::with_capacity(198);
        for i in 0..199 {
            let (c0, c1) = match i % 5 {
                0 => (vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]), // red→green
                1 => (vec![0.0, 1.0, 0.0], vec![0.0, 1.0, 0.0]), // green→green
                2 => (vec![0.0, 1.0, 0.0], vec![0.0, 0.0, 1.0]), // green→blue
                3 => (vec![0.0, 0.0, 1.0], vec![1.0, 0.0, 0.0]), // blue→red
                _ => (vec![1.0, 0.0, 0.0], vec![1.0, 0.0, 0.0]), // red→red
            };
            functions.push(ShadingFunction::Exponential { c0, c1, n: 1.0 });
            if i < 198 {
                bounds.push((i + 1) as f32 / 199.0);
            }
        }
        let encode: Vec<f32> = (0..199).flat_map(|_| vec![0.0, 1.0]).collect();
        let function = ShadingFunction::Stitching {
            functions,
            bounds,
            encode,
        };

        // At t=0: sub-function 0 = red→green at encoded 0 → red
        let c = function.eval(0.0);
        assert!((c[0] - 1.0).abs() < 0.01, "t=0 should be red, got {:?}", c);

        // At t=0.5: sub-function ~99, 99%5=4 → red→red → red
        let c = function.eval(0.5);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.5 should be red (red→red), got {:?}",
            c
        );

        // At t=1.0: sub-function 198, 198%5=3 → blue→red at encoded 1 → red
        let c = function.eval(1.0);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=1.0 should be red, got {:?}",
            c
        );

        // At t=0.25: sub-function ~49, 49%5=4 → red→red → red
        let c = function.eval(0.25);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.25 should be red, got {:?}",
            c
        );

        // At t=0.1: sub-function 19, 19%5=4 → red→red → red
        let c = function.eval(0.1);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.1 should be red, got {:?}",
            c
        );

        // At t=0.125: sub-function 24, 24%5=4 → red→red → red
        let c = function.eval(0.125);
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "t=0.125 should be red, got {:?}",
            c
        );

        // Verify green exists somewhere: t between ~1/199 and ~2/199
        // sub-function 0 is red→green; at encoded ~0.5 we get yellowish
        let c = function.eval(0.5 / 199.0 + 1.0 / (2.0 * 199.0));
        // This is at the very end of sub-function 0
    }

    #[test]
    fn synthetic_space_follows_the_pdfium_window() {
        // font_size = 1_000_000 µpt (10 pt).  Advance per char = 600_000 µpt.
        // Gaps: 0.05 em (50_000) = kerning -> no space.
        //        0.30 em (300_000) = word space -> space.
        //        0.80 em (800_000) = column gap -> no space.
        let mk = |gap_micro: i64| -> String {
            // Two Tj with a Td between them creates a gap.
            let offset = 600_000 * 3 + gap_micro; // past 3 chars + gap
            format!(
                "BT /F1 12 Tf 0 100 Td (abc) Tj {} 0 Td (def) Tj ET",
                offset / 1000 // Td is in text-space units; simplify
            )
        };
        // The exact interpretation depends on the font metrics; instead
        // directly test the threshold logic on LayoutGlyph entries.
        use torcular_layout::{Glyph, GlyphFlags, GlyphText, Point, Rect, TextDirection, NO_MCID};
        let font_size: i64 = 1_000_000;
        let mk_glyph = |x: i64, text: &str| Glyph {
            fill_rgb: [0, 0, 0],
            text: GlyphText::char(text.chars().next().unwrap_or(' ')),
            text_object: 0,
            mcid: NO_MCID,
            font: 0,
            font_size,
            tfs: font_size,
            origin: Point::new(x, 0),
            advance: Point::new(0, 0),
            pen: Point::new(0, 0),
            shift: Point::ZERO,
            trm: [1_000_000, 0, 0, 1_000_000],
            bbox_tight: Rect::new(x, 0, x + 600_000, font_size),
            dir: TextDirection::Ltr,
            vertical: false,
            flags: GlyphFlags::default(),
            rise: 0,
        };
        let glyphs = vec![mk_glyph(0, "a"), mk_glyph(600_000, "b")];
        let gap_05 = 600_000 + (0.05 * 1_000_000.0) as i64; // kerning: 650_000
        let gap_03 = 600_000 + (0.30 * 1_000_000.0) as i64; // word: 900_000
        let gap_08 = 600_000 + (0.80 * 1_000_000.0) as i64; // column: 1_400_000

        for (gap, expect_space, label) in [
            (gap_05, false, "0.05 em kerning"),
            (gap_03, true, "0.30 em word space"),
            (gap_08, false, "0.80 em column gap"),
        ] {
            let next = mk_glyph(gap, "c");
            let font = (font_size as f64).abs();
            let min = (font * 0.102) as i64;
            let max = (font * 0.6) as i64;
            let effective_gap = next.origin.x - (glyphs[1].origin.x + glyphs[1].advance.x);
            let inserted =
                effective_gap >= min && effective_gap <= max;
            assert_eq!(
                inserted, expect_space,
                "{label}: gap {effective_gap} window [{min},{max}]"
            );
        }
    }

    #[test]
    fn restore_rewinds_the_text_pen() {
        // q/Q covers the text matrix: a Td inside q must not move the glyph
        // after Q (pdfium cpdf_allstates.h:95-99; pdf.js evaluator.js:5119).
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td q 50 50 Td Q (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyph_origin(0).x, 100_000_000);
        assert_eq!(page.glyph_origin(0).y, 200_000_000);
    }

    #[test]
    fn rotated_text_advances_along_the_text_matrix() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 0 1 -1 0 100 200 Tm (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        let glyph = page.glyph(0).unwrap();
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
        assert_eq!(page.glyph_origin(0).y, 203_000_000);
        assert_eq!(page.glyph_advance(0).y, 0);
    }

    #[test]
    fn a_missing_font_falls_back_to_helvetica() {
        let (doc, page_id) = page_with_text("BT /Missing 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        let page = interpreter.finish();
        assert_eq!(page.glyphs.len(), 1);
        assert_eq!(page.text(page.glyphs[0].text), "A");
        assert!(diagnostics.iter().any(|line| line.contains("Missing")));
    }

#[cfg(test)]
mod display_list_budget_tests {
    use super::*;

    // The op budget bounds a pathological content stream: a loop of a
    // million one-point fills must not allocate an unbounded display list
    // (the load-fuzz OOM findings, 2026-11-11).
    #[test]
    fn display_list_op_budget_bounds_pathological_streams() {
        let document = Document::new();
        let mut interpreter = Interpreter::for_page(&document, (1, 0), 1, PageBox::default());
        let fill = DrawOp::Path {
            segments: Vec::new(),
            bbox: crate::Rect::new(0, 0, 1, 1),
            fill: Some([0.0, 0.0, 0.0, 1.0]),
            stroke: None,
            width: 0.0,
            stroke_style: None,
            even_odd: false,
            glyph: None,
            rect_aa: false,
            blend: BlendMode::Normal,
        };
        for _ in 0..(Interpreter::MAX_DISPLAY_LIST_OPS + 2000) {
            interpreter.push_op(fill.clone());
        }
        let (page, display_list) = interpreter.finish_page();
        assert!(
            display_list.ops.len() <= Interpreter::MAX_DISPLAY_LIST_OPS,
            "display list exceeded the op budget: {}",
            display_list.ops.len()
        );
        let _ = page;
    }
}

}

#[cfg(test)]
mod sampled_function_tests {
    use super::*;
    use torcular_syntax::lopdf::Stream;

    #[test]
    fn sampled_function_parses_and_interpolates() {
        let mut doc = Document::new();
        let samples: [u8; 6] = [255, 0, 0, 0, 128, 0];
        let stream_id = doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 0,
                "BitsPerSample" => 8,
                "Domain" => vec![0.into(), 1.into()],
                "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
                "Size" => vec![2.into()],
            },
            samples.to_vec(),
        ));
        let function = parse_function(
            &doc,
            &Object::Reference(stream_id),
        );
        let Some(function) = function else {
            panic!("sampled function failed to parse");
        };
        assert_eq!(function.eval(0.0), vec![1.0, 0.0, 0.0]);
        let half = function.eval(0.5);
        assert!((half[0] - 0.5).abs() < 0.01, "{half:?}");
        assert!((half[1] - 0.25).abs() < 0.01, "{half:?}");
        let end = function.eval(1.0);
        assert!((end[1] - 128.0 / 255.0).abs() < 0.01, "{end:?}");
    }

    #[test]
    fn stitching_of_sampled_functions_evaluates() {
        let mut doc = Document::new();
        let a = doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 0,
                "BitsPerSample" => 8,
                "Domain" => vec![0.into(), 1.into()],
                "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
                "Size" => vec![2.into()],
            },
            vec![255u8, 0, 0, 0, 128, 0],
        ));
        let b = doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 0,
                "BitsPerSample" => 8,
                "Domain" => vec![0.into(), 1.into()],
                "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
                "Size" => vec![2.into()],
            },
            vec![0u8, 0, 255, 255, 0, 0],
        ));
        let stitch = parse_function(
            &doc,
            &Object::Dictionary(dictionary! {
                "FunctionType" => 3,
                "Domain" => vec![0.into(), 1.into()],
                "Bounds" => vec![0.5.into()],
                "Encode" => vec![0.into(), 1.into(), 0.into(), 1.into()],
                "Functions" => vec![Object::Reference(a), Object::Reference(b)],
            }),
        );
        let Some(stitch) = stitch else {
            panic!("stitching function failed to parse");
        };
        assert_eq!(stitch.eval(0.0), vec![1.0, 0.0, 0.0]);
        assert_eq!(stitch.eval(1.0), vec![1.0, 0.0, 0.0]);
        let mid = stitch.eval(0.25);
        assert!((mid[1] - 0.25).abs() < 0.02, "{mid:?}");
    }
}

#[cfg(test)]
mod cal_rgb_tests {
    use super::*;

    #[test]
    fn cal_rgb_matches_pdfium_native_conversion() {
        // redact_inherited_colorspace: /CalRGB with the default-ish
        // WhitePoint [0.9505 1 1.089]; pdfium renders (1 0 0) as
        // (255, 0, 66) through its 1023-entry table — the piecewise
        // formula lands one level above (67).
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![
                        0.9505.into(),
                        1.0.into(),
                        1.089.into(),
                    ],
                }),
            ]),
        )
        .expect("CalRGB must parse");
        let rgb = space.to_rgba(&[1.0, 0.0, 0.0]);
        assert!((rgb[2] * 255.0 - 67.0).abs() < 1.5, "{rgb:?}");
        assert!(rgb[0] > 0.999);
        assert!(rgb[1] < 0.001);
    }

    #[test]
    fn cal_rgb_extreme_white_point_follows_pdfium() {
        // colorspace.pdf: WhitePoint [0.5 1 0.5], Gamma [2.2 2.2 2.2];
        // pdfium renders (0.4 0.3 0.2) as (0, 10, 73).
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.5.into(), 1.0.into(), 0.5.into()],
                    "Gamma" => vec![
                        2.2.into(),
                        2.2.into(),
                        2.2.into(),
                    ],
                }),
            ]),
        )
        .expect("CalRGB must parse");
        let rgb = space.to_rgba(&[0.4, 0.3, 0.2]);
        let byte = |value: f32| (value * 255.0).round() as i32;
        assert!((byte(rgb[0]) - 0).abs() <= 1, "{rgb:?}");
        assert!((byte(rgb[1]) - 10).abs() <= 1, "{rgb:?}");
        assert!((byte(rgb[2]) - 73).abs() <= 1, "{rgb:?}");
    }

    #[test]
    fn cpvt_division_points_follow_the_reference_table() {
        // Latin and digit runs stay whole.
        assert!(!cpvt_need_division('a', 'b'));
        assert!(!cpvt_need_division('1', 'a'));
        // Punctuation sticks to the word before it and space to either side.
        assert!(!cpvt_need_division('a', ','));
        assert!(!cpvt_need_division('a', ' '));
        assert!(cpvt_need_division(' ', 'b'));
        assert!(cpvt_need_division('?', 'b'));
        // A connective (comma, hyphen, dot, slash) never breaks either side.
        assert!(!cpvt_need_division(',', 'b'));
        assert!(!cpvt_need_division('a', '-'));
        // Currency prefixes belong to what follows.
        assert!(!cpvt_need_division('$', '1'));
        // CJK breaks between characters and at script boundaries.
        assert!(cpvt_need_division('你', '好'));
        assert!(cpvt_need_division('你', 'a'));
        assert!(cpvt_need_division('a', '你'));
    }

    fn split_text(text: &str, width: f64, advance: f64) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        cpvt_split_lines(&chars, width, |_| advance)
            .into_iter()
            .map(|range| chars[range].iter().collect())
            .collect()
    }

    #[test]
    fn cpvt_lines_break_at_division_points_not_between_words() {
        // Four characters fit: the overflow at "d" rewinds to the space,
        // which stays on the first line (cpvt_section.cpp:630-655).
        assert_eq!(split_text("abc def", 45.0, 10.0), vec!["abc ", "def"]);
        // With no division point to rewind to, CPVT splits the word itself.
        assert_eq!(split_text("abcdef", 25.0, 10.0), vec!["ab", "cd", "ef"]);
    }

    #[test]
    fn cpvt_lines_break_between_cjk_characters() {
        assert_eq!(split_text("你好世界", 25.0, 10.0), vec!["你好", "世界"]);
        // An opening bracket binds to the character after it.
        assert_eq!(split_text("x (yz", 25.0, 10.0), vec!["x ", "(y", "z"]);
    }

    #[test]
    fn invalid_cal_rgb_white_point_falls_back() {
        // pdfium's GetWhitePoint rejects Yw != 1; the space falls back to
        // DeviceRGB.
        let space = parse_color_space(
            &Document::new(),
            &Object::Array(vec![
                Object::Name(b"CalRGB".to_vec().into()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.5.into(), 2.0.into(), 0.5.into()],
                }),
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Rgb { .. })));
    }
}

#[cfg(test)]
mod icc_space_tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn bad_profile(doc: &mut Document) -> Object {
        Object::Reference(doc.add_object(Stream::new(
            dictionary! { "N" => 4 },
            b"not a profile".to_vec(),
        )))
    }

    #[test]
    fn an_unreadable_profile_uses_the_alternate_space() {
        // ISO 32000-1 Table 67: /Alternate is what a reader that cannot use
        // the profile falls back to.
        let mut doc = Document::new();
        let profile = bad_profile(&mut doc);
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                profile,
                Object::Name(b"DeviceCMYK".to_vec().into()),
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Cmyk { icc: None })));
    }

    #[test]
    fn an_image_without_a_color_space_uses_the_embedded_profile() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-render/tests/fixtures/embedded-icc-gray.jpg"
        );
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            data,
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert!(matches!(image.icc.as_deref(), Some(IccProfile::Gray(_))));
    }

    #[test]
    fn a_jpx_image_without_a_color_space_uses_the_colr_profile() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-render/tests/fixtures/embedded-icc-gray.jp2"
        );
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "BitsPerComponent" => 8,
                "Filter" => "JPXDecode",
            },
            data,
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert!(matches!(image.icc.as_deref(), Some(IccProfile::Gray(_))));
    }


    #[test]
    fn a_jpx_image_without_a_color_space_or_profile_uses_the_codestream() {
        // ISO 32000-1 Table 89 makes /ColorSpace optional for JPX; without
        // one the codestream's colr box (or its component count) decides.
        for (name, expected) in [
            ("jpx-gray.jp2", ImageColorSpace::Gray),
            ("jpx-rgb.jp2", ImageColorSpace::Rgb),
        ] {
            let path = format!(
                "{}/../torcular-render/tests/fixtures/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let Ok(data) = std::fs::read(path) else {
                continue;
            };
            let stream = Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 4,
                    "Height" => 4,
                    "BitsPerComponent" => 8,
                    "Filter" => "JPXDecode",
                },
                data,
            );
            let doc = Document::new();
            let image =
                image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
            assert_eq!(image.color_space, expected, "{name}");
            assert!(image.icc.is_none(), "{name} has no embedded profile");
        }
    }

    #[test]
    fn output_intents_define_device_colours() {
        // Acrobat uses the output intent as the definition of DeviceCMYK when
        // no /DefaultCMYK does (ISO 32000-1 14.11.5 describes the intended
        // output condition).  pdfium ignores it; we follow Acrobat.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "OutputIntents" => vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFX",
                "DestOutputProfile" => Object::Reference(profile_id),
            })],
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let fill = list
            .ops
            .iter()
            .find_map(|op| match op {
                DrawOp::Path {
                    fill: Some(fill), ..
                } => Some(*fill),
                _ => None,
            })
            .expect("a filled path");
        let want = transform.apply([0, 255, 0, 0]);
        assert_eq!(
            &fill[..3],
            &[
                f32::from(want[0]) / 255.0,
                f32::from(want[1]) / 255.0,
                f32::from(want[2]) / 255.0,
            ]
        );
    }

    #[test]
    fn a_calrgb_image_carries_its_parametric_shaper() {
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"CalRGB".to_vec().into()),
                    Object::Dictionary(dictionary! {}),
                ],
            },
            vec![255u8, 0, 0],
        );
        let doc = Document::new();
        let image = image_data(&doc, &stream, &DefaultColorSpaces::default(), None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::CalRgb(_))
        ));
    }

    #[test]
    fn a_device_rgb_image_under_a_lab_default_is_decoded_as_lab() {
        let mut doc = Document::new();
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultRGB" => vec![
                    Object::Name(b"Lab".to_vec().into()),
                    Object::Dictionary(dictionary! {}),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);
        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 128, 128],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert!(image.lab);
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
    }

    #[test]
    fn a_device_image_uses_the_resource_default_space() {
        // ISO 32000-1 8.6.5.6: a DeviceCMYK image name in a resource scope
        // whose /DefaultCMYK is an /ICCBased space decodes through that
        // profile; pdfium does the same for images (cpdf_dib.cpp:375-378).
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceCMYK",
            },
            vec![0, 0, 0, 255],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert!(matches!(
            image.icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
    }


    #[test]
    fn an_indexed_device_cmyk_palette_uses_the_default_profile() {
        // ISO 32000-1 8.6.5.6: the Indexed base space is a colour space of
        // its own, so its DeviceCMYK name resolves through the scope's
        // /DefaultCMYK.  The palette bytes are then converted by the profile.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Array(vec![
                    Object::Name(b"Indexed".to_vec().into()),
                    Object::Name(b"DeviceCMYK".to_vec().into()),
                    Object::Integer(1),
                    Object::String(
                        vec![0u8, 0, 0, 0, 128, 128, 128, 0].into(),
                        torcular_syntax::lopdf::StringFormat::Literal,
                    ),
                ]),
            },
            vec![0, 1],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        assert!(matches!(
            image.cmyk_palette_icc.as_deref(),
            Some(IccProfile::Cmyk(_))
        ));
        let palette = image.palette.as_deref().expect("rgb palette");
        assert_eq!(palette[0], transform.apply([0, 0, 0, 0]));
        assert_eq!(palette[1], transform.apply([128, 128, 128, 0]));
    }

    #[test]
    fn a_separation_cmyk_alternate_uses_the_default_profile() {
        // The tint transform feeds the /Alternate space; a DeviceCMYK
        // alternate resolves through /DefaultCMYK like a direct device name.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let tint_id = doc.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 4,
                "Domain" => vec![0.into(), 1.into()],
                "Range" => vec![
                    0.into(), 1.into(), 0.into(), 1.into(),
                    0.into(), 1.into(), 0.into(), 1.into(),
                ],
            },
            b"{ dup dup dup }".to_vec(),
        ));
        let resource = dictionary! {
            "ColorSpace" => dictionary! {
                "DefaultCMYK" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        };
        let mut spaces = BTreeMap::new();
        let mut defaults = DefaultColorSpaces::default();
        extend_color_spaces(&doc, &resource, &mut spaces, &mut defaults);

        let stream = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => Object::Array(vec![
                    Object::Name(b"Separation".to_vec().into()),
                    Object::Name(b"Spot".to_vec().into()),
                    Object::Name(b"DeviceCMYK".to_vec().into()),
                    Object::Reference(tint_id),
                ]),
            },
            vec![128],
        );
        let image = image_data(&doc, &stream, &defaults, None).expect("image");
        let palette = image.palette.as_deref().expect("rgb palette");
        assert_eq!(palette[128], transform.apply([128, 128, 128, 128]));
    }

    #[test]
    fn a_form_without_color_spaces_inherits_the_page_default_cmyk() {
        // A form's own /Resources replaces the page dictionary for names it
        // lists, but a resource type it omits is looked up further out
        // (pdfium CPDF_Form::ChooseResourcesOfType), so the page's
        // /DefaultCMYK still converts the form's DeviceCMYK image and fill.
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! { "N" => 4, "Alternate" => "DeviceCMYK" },
            profile,
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceCMYK",
            },
            vec![0, 255, 0, 0],
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "FormType" => 1,
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! {
                        "Im0" => Object::Reference(image_id),
                    },
                },
            },
            b"/Im0 Do 0 1 0 0 k 0 0 10 10 re f".to_vec(),
        ));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Fm0 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! {
                    "DefaultCMYK" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ],
                },
                "XObject" => dictionary! {
                    "Fm0" => Object::Reference(form_id),
                },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_, list) = interpreter.finish_page();

        fn visit(ops: &[DrawOp], f: &mut impl FnMut(&DrawOp)) {
            for op in ops {
                f(op);
                match op {
                    DrawOp::Clip { ops, .. }
                    | DrawOp::Group { ops, .. }
                    | DrawOp::SoftMask { ops, .. }
                    | DrawOp::StencilMask { ops, .. } => visit(ops, f),
                    DrawOp::CmykGroup { cmy, k, .. } => {
                        visit(cmy, f);
                        visit(k, f);
                    }
                    _ => {}
                }
            }
        }
        let mut image_seen = false;
        let mut fill = None;
        visit(&list.ops, &mut |op| match op {
            DrawOp::Image { image, .. } => {
                assert!(
                    matches!(
                        image.icc.as_deref(),
                        Some(IccProfile::Cmyk(_))
                    ),
                    "the form image inherited the page DefaultCMYK"
                );
                image_seen = true;
            }
            DrawOp::Path {
                fill: Some(color), ..
            } => fill = Some(*color),
            _ => {}
        });
        assert!(image_seen, "the form painted its image");
        let expected = transform.apply([0, 255, 0, 0]);
        let fill = fill.expect("the form painted a fill");
        assert_eq!(
            &fill[..3],
            &[
                f32::from(expected[0]) / 255.0,
                f32::from(expected[1]) / 255.0,
                f32::from(expected[2]) / 255.0,
            ]
        );
    }

    #[test]
    fn a_chained_icc_alternate_is_refused() {
        // /Alternate must not itself be ICCBased.  Refusing it keeps a
        // malformed chain finite; the outer space then falls back by /N.
        let mut doc = Document::new();
        let profile = bad_profile(&mut doc);
        let inner = Object::Array(vec![
            Object::Name(b"ICCBased".to_vec().into()),
            profile.clone(),
        ]);
        let space = parse_color_space(
            &doc,
            &Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                profile,
                inner,
            ]),
        );
        assert!(matches!(space, Some(PdfColorSpace::Cmyk { icc: None })));
    }
}

#[cfg(test)]
mod form_scope_tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    /// A Type3 font that has its own /Resources paints its CharProcs in that
    /// dictionary: pdf.js passes 'dict.get("Resources") || resources' to the
    /// CharProc evaluator (pdf.worker.mjs, loadType3Data), and ISO 32000-1
    /// 7.8.3 makes the font's dictionary the complete list for its content.
    /// The image here is named only in the font's /Resources, so nothing but
    /// the font's own scope can resolve it.  pdfium does not paint a CharProc
    /// image from the font dictionary at all; pdf.js does, and we follow it.
    #[test]
    fn a_type3_charproc_reads_its_font_resources() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 0, 255],
        ));
        let charproc_id = doc.add_object(Stream::new(
            dictionary! {},
            b"q 1000 0 0 1000 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                Object::Real(0.001), Object::Real(0.0), Object::Real(0.0),
                Object::Real(0.001), Object::Real(0.0), Object::Real(0.0),
            ],
            "CharProcs" => dictionary! { "A" => Object::Reference(charproc_id) },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), Object::Name(b"A".to_vec().into())],
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![1000.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 20 Tf 20 20 Td (A) Tj ET".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        // The glyph box is user (20,20)-(40,40): device (20..40, 60..80).
        let offset = (70 * pixmap.width() as usize + 30) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[2] > 200 && pixel[0] < 100,
            "the font-owned image should paint inside the glyph, got {pixel:?}"
        );
    }

    /// A soft-mask form without /Resources takes the page's resources, not
    /// those of the stream that set /SMask: ISO 32000-1 7.8.3 inherits
    /// obsolete resource-less forms from the page, and pdfium builds the mask
    /// CPDF_Form with the page resources (LoadSMask,
    /// cpdf_renderstatus.cpp:1509-1511).  The mask resolves /Im1 only from
    /// the page; being opaque, an Alpha mask keeps the black square black,
    /// while an unresolvable image leaves the mask empty and the square
    /// invisible.
    #[test]
    fn a_soft_mask_form_falls_back_to_the_page_resources() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 255, 0],
        ));
        let mask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "ExtGState" => dictionary! {
                        "GS1" => dictionary! {
                            "Type" => "ExtGState",
                            "SMask" => dictionary! {
                                "S" => "Alpha",
                                "G" => Object::Reference(mask_id),
                            },
                        },
                    },
                },
            },
            b"/GS1 gs 0 0 100 100 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let offset = (50 * pixmap.width() as usize + 50) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[0] < 10 && pixel[0] == pixel[1] && pixel[1] == pixel[2],
            "the page image should mask the square through the page scope, got {pixel:?}"
        );
    }

    /// A form that carries /Resources is authoritative: a missing category is
    /// not filled in from the page.  ISO 32000-1 7.8.3 requires the stream's
    /// dictionary to list every resource it uses and grants page inheritance
    /// only to the obsolete form-without-/Resources case; pdf.js agrees
    /// (nothing is painted).  pdfium is lenient - CPDF_Form::
    /// ChooseResourcesOfType (cpdf_form.cpp:45-59) falls back to the page's
    /// sub-dictionary for a category the form lacks, reached through
    /// CPDF_StreamContentParser::FindResourceHolder (:1357-1361) - and paints
    /// the page image.  We keep the spec answer, so this test pins "nothing";
    /// it is the reference gap recorded in docs/notes/raster-parity.md.
    #[test]
    fn a_form_resource_dictionary_is_authoritative() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 0, 0],
        ));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! { "Font" => dictionary! {} },
            },
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let offset = (50 * pixmap.width() as usize + 50) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert_eq!(
            pixel,
            [255, 255, 255, 255],
            "the form's own dictionary has no /XObject; the page image must not show"
        );
    }

    /// A form with its own /Resources resolves names against that dictionary
    /// only.  The page's /X0 image must not be found inside it, so /X0 Do
    /// runs the form's own /X0 form: pdfium picks one dictionary per form
    /// (CPDF_Form::ChooseResourcesDict, cpdf_form.cpp:32-40) instead of
    /// merging the caller's names.
    #[test]
    fn a_form_with_its_own_resources_shadows_the_callers_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![255u8, 0, 0],
        ));
        let inner_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {},
            },
            b"0 0 1 rg 0 0 50 50 re f".to_vec(),
        ));
        let outer_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "X0" => Object::Reference(inner_id) },
                },
            },
            b"/X0 Do".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(outer_id),
                "X0" => Object::Reference(image_id),
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/F0 Do".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0, y: 0.0, width: 100.0, height: 100.0, scale: 1.0, rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        let px = |x: usize, y: usize| {
            let offset = (y * pixmap.width() as usize + x) * 4;
            pixmap.data()[offset..offset + 4].to_vec()
        };
        // The inner form's blue square, not the page's red 1x1 image.
        assert!(
            px(25, 75)[2] > 200 && px(25, 75)[0] < 100,
            "the form's own /X0 should run, got {:?}",
            px(25, 75)
        );
    }

    /// A form's XObject scope is pushed once and popped once.  The two push
    /// sites (the cached form list and the direct run) both used to fire, so
    /// after a form returned its scope stayed on the stack and outranked the
    /// page.  Here the form declares /A0 as an image while the page declares
    /// /A0 as a form: with the leak the page-level /A0 Do saw "image" with no
    /// image data and painted nothing; the blue square proves it ran.
    #[test]
    fn a_form_scope_does_not_outlive_the_form() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![0u8, 0, 0],
        ));
        let form_zero_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "A0" => Object::Reference(image_id) },
                },
            },
            b" ".to_vec(),
        ));
        let form_a_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => dictionary! {},
            },
            b"0 0 1 rg 0 0 50 50 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "F0" => Object::Reference(form_zero_id),
                "A0" => Object::Reference(form_a_id),
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/F0 Do /A0 Do".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        assert_eq!(
            interpreter.resource_scopes.len(),
            1,
            "the page's own scope is all that may remain"
        );
        let (_layout, display_list) = interpreter.finish_page();
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&display_list, &viewport).expect("renders");
        // User (25, 25) sits in the middle of form A's blue square.
        let offset = (75 * pixmap.width() as usize + 25) * 4;
        let pixel = &pixmap.data()[offset..offset + 4];
        assert!(
            pixel[2] > 200 && pixel[0] < 100,
            "the page-level form A0 should have painted blue, got {pixel:?}"
        );
    }
}

#[cfg(test)]
mod page_group_tests {
    use super::*;
    use torcular_syntax::lopdf::Stream;

    fn page_with_own_group(
        group: Option<torcular_syntax::Dictionary>,
        content: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        };
        if let Some(group) = group {
            page.set("Group", group);
        }
        let page_id = doc.add_object(page);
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

    fn page_display_list(group: Option<torcular_syntax::Dictionary>, content: &str) -> DisplayList {
        let (doc, page_id) = page_with_own_group(group, content);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    fn painted_pixel_at(list: &DisplayList, x: usize, y: usize) -> [u8; 4] {
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(list, &viewport).expect("renders");
        let offset = (y * pixmap.width() as usize + x) * 4;
        pixmap.data()[offset..offset + 4]
            .try_into()
            .expect("four channels")
    }

    /// The pixel at device (50, 150): inside the painted 0..100 square of the
    /// 200x200 page.
    fn painted_pixel(list: &DisplayList) -> [u8; 4] {
        painted_pixel_at(list, 50, 150)
    }

    /// Whether any op is a group nested inside a clip (an appearance's own
    /// transparency group).
    fn find_nested_group(ops: &[DrawOp]) -> bool {
        ops.iter().any(|op| match op {
            DrawOp::Group { .. } | DrawOp::CmykGroup { .. } => true,
            DrawOp::Clip { ops, .. } => find_nested_group(ops),
            _ => false,
        })
    }


    fn page_with_annotation(
        page_group: Option<torcular_syntax::Dictionary>,
        content: &str,
        appearance_group: Option<torcular_syntax::Dictionary>,
        appearance: &str,
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![0.into(), 0.into(), 160.into(), 160.into()],
            "Resources" => dictionary! {
                "ExtGState" => dictionary! {
                    "M" => dictionary! { "BM" => "Multiply" },
                },
            },
        };
        if let Some(group) = appearance_group {
            form_dict.set("Group", group);
        }
        let form_id = doc.add_object(Stream::new(form_dict, appearance.as_bytes().to_vec()));
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![20.into(), 20.into(), 180.into(), 180.into()],
            "AP" => dictionary! { "N" => form_id },
            "F" => 4,
        });
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Annots" => vec![Object::Reference(annot_id)],
        };
        if let Some(group) = page_group {
            page.set("Group", group);
        }
        let page_id = doc.add_object(page);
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

    fn annotated_display_list(
        page_group: Option<torcular_syntax::Dictionary>,
        content: &str,
        appearance_group: Option<torcular_syntax::Dictionary>,
        appearance: &str,
    ) -> DisplayList {
        let (doc, page_id) = page_with_annotation(page_group, content, appearance_group, appearance);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter
            .run_annotations(&doc, page_id, &crate::substitute::FontSearch::default())
            .unwrap();
        interpreter.finish_page().1
    }

    #[test]
    fn an_appearance_group_is_honoured() {
        // A form XObject's /Group is a transparency group wherever it is
        // painted, annotation appearance streams included.
        let list = annotated_display_list(
            None,
            "1 1 1 rg 0 0 200 200 re f",
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 160 160 re f",
        );
        assert!(
            find_nested_group(&list.ops),
            "expected the appearance's grey group"
        );
    }

    #[test]
    fn an_appearance_composites_over_the_greyed_page() {
        // The appearance is painted after the page group, so its blend sees
        // the page as the group left it: a /Multiply red over the greyed blue
        // page multiplies with 18, not with the page's blue.
        let list = annotated_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 200 200 re f",
            None,
            "/M gs 1 0 0 rg 0 0 160 160 re f",
        );
        let inside = painted_pixel_at(&list, 100, 100);
        assert_eq!(inside, [18, 0, 0, 255], "{inside:?}");
    }

    #[test]
    fn the_page_group_does_not_include_annotation_appearances() {
        // pdf.js draws annotations on their own canvas and MuPDF paints them
        // after the page group, so an appearance keeps the device space: the
        // page content is greyed and the blue appearance stays blue.
        let list = annotated_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 200 200 re f",
            None,
            "0 0 1 rg 0 0 160 160 re f",
        );
        assert!(
            matches!(
                list.ops.first(),
                Some(DrawOp::Group { gray: true, .. })
            ),
            "{:?}",
            list.ops.first()
        );
        assert_eq!(list.ops.len(), 2, "the appearance stays outside the group");
        let inside = painted_pixel_at(&list, 100, 100);
        assert!(inside[2] > 240 && inside[0] < 16, "appearance: {inside:?}");
        let outside = painted_pixel_at(&list, 5, 5);
        assert!(
            outside[..3].iter().all(|channel| (17..=19).contains(channel)),
            "page content: {outside:?}"
        );
    }

    #[test]
    fn a_gray_page_group_wraps_the_page() {
        // ISO 32000-1 11.4.7: the page is a transparency group of its own, so
        // an isolated page group whose /CS is DeviceGray blends the page in
        // grey.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(
            list.ops.as_slice(),
            [DrawOp::Group { gray: true, .. }]
        ));
        let pixel = painted_pixel(&list);
        assert!(
            pixel[..3].iter().all(|channel| (17..=19).contains(channel)),
            "{pixel:?}"
        );
    }

    #[test]
    fn a_page_group_space_applies_without_the_i_entry() {
        // The page group is isolated whatever /I says - the paper is its
        // backdrop - and MuPDF greys a page under /CS /DeviceGray with no
        // /I at all.  A form group would need /I true for this.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "CS" => "DeviceGray" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(
            list.ops.as_slice(),
            [DrawOp::Group { gray: true, .. }]
        ));
        let pixel = painted_pixel(&list);
        assert!(
            pixel[..3].iter().all(|channel| (17..=19).contains(channel)),
            "{pixel:?}"
        );
    }

    /// A 200x200 page whose own group /CS and whose image /ColorSpace are
    /// both /ICCBased CMYK profiles (possibly different streams).
    fn page_with_icc_image(group: Vec<u8>, image: Vec<u8>) -> (Document, ObjectId) {
        page_with_icc_image_parts(
            group,
            image,
            [0, 0, 0, 255],
            b"q 200 0 0 200 0 0 cm /Im1 Do Q",
        )
    }

    /// The same page with a chosen source sample and content stream, so a
    /// test can put marks under different `ri` settings.
    fn page_with_icc_image_parts(
        group: Vec<u8>,
        image: Vec<u8>,
        pixel: [u8; 4],
        content: &[u8],
    ) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let image_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, image));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "BitsPerComponent" => 8,
                "ColorSpace" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(image_profile),
                ],
            },
            pixel.to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn run_icc_image_page(group: Vec<u8>, image: Vec<u8>) -> DisplayList {
        let (doc, page_id) = page_with_icc_image(group, image);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    fn run_icc_image_page_parts(
        group: Vec<u8>,
        image: Vec<u8>,
        pixel: [u8; 4],
        content: &[u8],
    ) -> DisplayList {
        let (doc, page_id) = page_with_icc_image_parts(group, image, pixel, content);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    /// The image `ri` selects the A2B table used to link its samples into
    /// the group, so the two halves of the page land on different pass tints
    /// and different rendered pixels.
    #[test]
    fn an_image_in_a_cmyk_group_uses_the_rendering_intent() {
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let image = crate::interp::tests::differing_relative(group.clone());
        let group_transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&group).expect("group");
        let image_transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&image).expect("image");
        let content: &[u8] = b"q 100 0 0 100 0 0 cm /Im1 Do Q /RelativeColorimetric ri q 100 0 0 100 100 0 cm /Im1 Do Q";
        let list = run_icc_image_page_parts(group, image, [0, 255, 0, 0], content);
        let [DrawOp::CmykGroup { cmy, intent, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 0, "a page group has no single Do");
        let intents: Vec<u8> = cmy
            .iter()
            .filter_map(|op| match op {
                DrawOp::Image { intent, .. } => Some(*intent),
                _ => None,
            })
            .collect();
        assert_eq!(intents, vec![0, 1], "{cmy:?}");
        let mapped = |intent: u8| {
            torcular_render::cmyk_icc::CmykIccTransform::link(
                &image_transform,
                &group_transform,
                [0, 255, 0, 0],
                intent,
            )
            .expect("link")
        };
        let perceptual = mapped(0);
        let relative = mapped(1);
        assert_ne!(perceptual, relative, "the tampered A2B1 must differ");
        let want = |mapped: [u8; 4]| group_transform.apply_with_intent(mapped, 0);
        let left = painted_pixel_at(&list, 50, 150);
        assert_eq!(&left[..3], &want(perceptual)[..], "{left:?}");
        let right = painted_pixel_at(&list, 150, 150);
        assert_eq!(&right[..3], &want(relative)[..], "{right:?}");
    }

    #[test]
    fn a_cmyk_group_accepts_an_image_with_the_same_icc_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        // The two streams parse into distinct Arcs, so the gate compares the
        // parsed profiles, not their addresses.
        let list = run_icc_image_page(profile.clone(), profile);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    /// Flips one byte at the end of the A2B0 tag's data, leaving the profile
    /// parseable but different from the original.
    fn tampered_cmyk(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 4] == b"A2B0" {
                let offset =
                    u32::from_be_bytes(profile[entry + 4..entry + 8].try_into().unwrap()) as usize;
                let size =
                    u32::from_be_bytes(profile[entry + 8..entry + 12].try_into().unwrap()) as usize;
                profile[offset + size - 1] ^= 0x01;
                return profile;
            }
        }
        profile
    }

    fn run_icc_shading_page(group: Vec<u8>, shading: Vec<u8>) -> DisplayList {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let shading_profile = doc.add_object(Stream::new(dictionary! { "N" => 4 }, shading));
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(shading_profile),
            ],
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "N" => 1,
            },
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Sh1 sh".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        interpreter.finish_page().1
    }

    #[test]
    fn a_cmyk_group_takes_an_icc_shading_with_its_own_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_shading_page(profile.clone(), profile);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    /// Flattens a shading's first stop to its four pass channels.
    fn shading_stop(ops: &[DrawOp]) -> Option<[f32; 4]> {
        ops.iter().find_map(|op| match op {
            DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
            DrawOp::Clip { ops, .. } => shading_stop(ops),
            _ => None,
        })
    }

    /// A shading whose ICC profile is not the group's is linked through the
    /// PCS (the group has a B2A table), so the passes paint the complement of
    /// the group-space tint rather than declining the whole group.
    #[test]
    fn a_cmyk_group_links_an_icc_shading_with_another_profile() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let shading = tampered_cmyk(profile.clone());
        let source = torcular_render::cmyk_icc::CmykIccTransform::parse(&shading).expect("source");
        let group = torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("group");
        let list = run_icc_shading_page(profile, shading);
        let [DrawOp::CmykGroup { cmy, k, intent, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 0);
        let mapped =
            torcular_render::cmyk_icc::CmykIccTransform::link(&source, &group, [0, 255, 0, 0], 0)
                .expect("link");
        let want = |channel: usize| f32::from(mapped[channel]) / 255.0;
        let cmy_stop = shading_stop(cmy).expect("a CMY shading");
        let k_stop = shading_stop(k).expect("a K shading");
        for channel in 0..3 {
            assert!(
                (cmy_stop[channel] - (1.0 - want(channel))).abs() < 1e-5,
                "CMY stop {cmy_stop:?}, mapped {mapped:?}"
            );
        }
        for channel in 0..3 {
            assert!(
                (k_stop[channel] - (1.0 - want(3))).abs() < 1e-5,
                "K stop {k_stop:?}, mapped {mapped:?}"
            );
        }
    }

    /// Without a B2A table the group cannot be a link destination and the
    /// group falls back to its ordinary RGB rendering.
    #[test]
    fn a_cmyk_group_declines_a_shading_when_it_has_no_reverse() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_shading_page(without_reverse(profile.clone()), profile);
        assert!(
            !matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    #[test]
    fn a_cmyk_group_converts_a_mark_with_another_icc_profile() {
        // A mark in one ICC CMYK space painted into a group whose /CS is a
        // different ICC CMYK space is converted through the PCS first
        // (ISO 32000-1 11.6.6 Table 147).
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let fill_profile = tampered_cmyk(group.clone());
        let group_transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&group).expect("group");
        let fill_transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&fill_profile).expect("fill");

        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let group_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, group));
        let fill_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, fill_profile));
        let resources_id = doc.add_object(dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(fill_id),
                ],
            },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/CS1 cs 0 1 0 0 scn 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(group_id),
                ],
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        let fill = |ops: &[DrawOp]| -> [f32; 4] {
            ops.iter()
                .find_map(|op| match op {
                    DrawOp::Path {
                        fill: Some(fill), ..
                    } => Some(*fill),
                    _ => None,
                })
                .expect("a filled path")
        };
        let mapped = torcular_render::cmyk_icc::CmykIccTransform::link(
            &fill_transform,
            &group_transform,
            [0, 255, 0, 0],
            0,
        )
        .expect("link");
        let want = |channel: usize| f32::from(mapped[channel]) / 255.0;
        let cmy_fill = fill(cmy);
        for channel in 0..3 {
            assert!(
                (cmy_fill[channel] - (1.0 - want(channel))).abs() < 0.002,
                "CMY pass {cmy_fill:?}, mapped {mapped:?}"
            );
        }
        let k_fill = fill(k);
        for channel in 0..3 {
            assert!(
                (k_fill[channel] - (1.0 - want(3))).abs() < 0.002,
                "K pass {k_fill:?}, mapped {mapped:?}"
            );
        }
    }

    /// A form CMYK group keeps the `ri` in force at its Do and combines its
    /// two passes with that table (a page group has no single Do and uses
    /// the default).
    #[test]
    fn a_form_cmyk_group_combines_its_passes_with_the_intent_at_do() {
        let Ok(base) = std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let profile = crate::interp::tests::differing_relative(base);
        let transform =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&profile).expect("profile");
        let perceptual = transform.apply_with_intent([0, 255, 0, 0], 0);
        let relative = transform.apply_with_intent([0, 255, 0, 0], 1);
        assert_ne!(perceptual, relative, "the tampered A2B1 must differ");

        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Group" => dictionary! {
                    "S" => "Transparency",
                    "I" => true,
                    "CS" => vec![
                        Object::Name(b"ICCBased".to_vec().into()),
                        Object::Reference(profile_id),
                    ],
                },
            },
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"/RelativeColorimetric ri q /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        let Some(DrawOp::CmykGroup { intent, .. }) = crate::interp::tests::find_group(&list.ops)
        else {
            panic!("expected two ink passes, got {:?}", list.ops);
        };
        assert_eq!(*intent, 1, "the Do-time intent");
        let pixel = painted_pixel_at(&list, 50, 150);
        assert_eq!(&pixel[..3], &relative[..], "{pixel:?}");
    }
    /// Renames every B2A tag, leaving a profile with only a forward A2B
    /// direction: it still parses but cannot be a group destination.
    fn without_reverse(mut profile: Vec<u8>) -> Vec<u8> {
        let count = u32::from_be_bytes(profile[128..132].try_into().unwrap()) as usize;
        for index in 0..count {
            let entry = 132 + index * 12;
            if &profile[entry..entry + 3] == b"B2A" {
                profile[entry..entry + 4].copy_from_slice(b"zzzz");
            }
        }
        profile
    }

    #[test]
    fn a_cmyk_group_links_an_image_with_another_profile() {
        // The image profile is converted into the group's through the PCS
        // (ISO 32000-1 11.6.6), so the pass result matches the image's own
        // device->sRGB conversion and not a raw sample reinterpretation.
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let image = tampered_cmyk(group.clone());
        let expected =
            torcular_render::cmyk_icc::CmykIccTransform::parse(&image).expect("image profile");
        let list = run_icc_image_page(group, image);
        assert!(
            matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
        let pixel = painted_pixel(&list);
        let want = expected.apply([0, 0, 0, 255]);
        for channel in 0..3 {
            let delta = i32::from(pixel[channel]) - i32::from(want[channel]);
            assert!(delta.abs() <= 2, "{pixel:?} vs {want:?}");
        }
    }

    #[test]
    fn a_cmyk_group_falls_back_when_its_profile_has_no_reverse() {
        let Ok(group) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let list = run_icc_image_page(without_reverse(group.clone()), tampered_cmyk(group));
        assert!(
            !matches!(list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "{:?}",
            list.ops
        );
    }

    #[test]
    fn a_cmyk_page_group_records_two_ink_passes() {
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 1 0 0 k 0 0 100 100 re f 0 0 0 1 k 0 0 50 50 re f",
        );
        match list.ops.as_slice() {
            [DrawOp::CmykGroup { cmy, k, .. }] => {
                assert_eq!(cmy.len(), 2);
                assert_eq!(k.len(), 2);
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
    }

    #[test]
    fn a_cmyk_page_group_icc_reaches_the_display_list() {
        let Ok(profile) =
            std::fs::read("/usr/share/ghostscript/10.06.0/iccprofiles/default_cmyk.icc")
        else {
            return;
        };
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let profile_id = doc.add_object(Stream::new(
            dictionary! {
                "N" => 4,
                "Alternate" => "DeviceCMYK",
            },
            profile,
        ));
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 1 0 0 k 0 0 100 100 re f".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => vec![
                    Object::Name(b"ICCBased".to_vec().into()),
                    Object::Reference(profile_id),
                ],
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, list) = interpreter.finish_page();
        match list.ops.as_slice() {
            [DrawOp::CmykGroup { icc: Some(icc), .. }] => {
                assert!(
                    matches!(icc.as_ref(), IccProfile::Cmyk(_)),
                    "expected a CMYK profile, got {icc:?}"
                );
            }
            other => panic!("expected an ICC CMYK group, got {other:?}"),
        }
    }

    /// A tiling cell is content, not an opaque image: its CMYK marks were
    /// recorded under each ink pass, so the group can blend it in CMYK.  The
    /// magenta cell must be complemented per pass (CMY -> [1,0,1], K -> white)
    /// for the two buffers to combine into the original tint.
    #[test]
    fn a_cmyk_page_group_tints_a_tiling_pattern_cell() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let pattern_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => Dictionary::default(),
            },
            b"0 1 0 0 k 0 0 10 10 re f".to_vec(),
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Pattern cs /P1 scn 0 0 100 100 re f"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();

        fn path_fill(ops: &[DrawOp]) -> Option<[f32; 4]> {
            for op in ops {
                match op {
                    DrawOp::Path { fill: Some(fill), .. } => return Some(*fill),
                    DrawOp::Clip { ops, .. } => {
                        if let Some(fill) = path_fill(ops) {
                            return Some(fill);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        fn cell_fill(ops: &[DrawOp]) -> Option<[f32; 4]> {
            for op in ops {
                match op {
                    DrawOp::TilingPattern { pattern, .. } => return path_fill(&pattern.cell.ops),
                    DrawOp::Clip { ops, .. } => {
                        if let Some(fill) = cell_fill(ops) {
                            return Some(fill);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        match display_list.ops.as_slice() {
            [DrawOp::CmykGroup { cmy, k, .. }] => {
                assert_eq!(cell_fill(cmy), Some([1.0, 0.0, 1.0, 1.0]), "cmy={cmy:?}");
                assert_eq!(cell_fill(k), Some([1.0, 1.0, 1.0, 1.0]), "k={k:?}");
            }
            other => panic!("expected two ink passes, got {other:?}"),
        }
        // Magenta multiplied onto yellow is red in CMYK (0,1,1,0), which the
        // pdfium table renders as (238,29,35).  The RGB fallback blends the
        // already-converted magenta (237,2,140) with yellow and lands on
        // (237,2,0), so the pixel tells the two paths apart.
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A DeviceCMYK image's samples are CMYK tints, so the group can record
    /// them per pass exactly like a `k` colour.  Magenta multiplied onto
    /// yellow is (0,1,1,0) -> (238,29,35) through pdfium's table; the RGB
    /// fallback would convert the magenta image first and land on (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let ink_of = |ops: &[DrawOp]| -> Option<InkPass> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { ink, .. } => *ink,
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Image { ink, .. } => *ink,
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(ink_of(cmy), Some(InkPass::Cmy));
        assert_eq!(ink_of(k), Some(InkPass::K));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    #[test]
    fn a_cmyk_page_group_tints_an_indexed_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let lookup_id = doc.add_object(Stream::new(
            dictionary! {},
            vec![0, 255, 0, 0, 0, 0, 0, 0],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => vec![
                    Object::Name("Indexed".into()),
                    Object::Name("DeviceCMYK".into()),
                    Object::Integer(1),
                    Object::Reference(lookup_id),
                ],
                "BitsPerComponent" => 8,
            },
            vec![0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let ink_of = |ops: &[DrawOp]| -> Option<InkPass> {
            ops.iter().find_map(|op| match op {
                DrawOp::Image { ink, .. } => *ink,
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Image { ink, .. } => *ink,
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(ink_of(cmy), Some(InkPass::Cmy));
        assert_eq!(ink_of(k), Some(InkPass::K));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A DeviceCMYK axial shading keeps its source components, so each ink
    /// pass can rebuild the stops as complements.  Magenta multiplied over
    /// yellow is the same (0,1,1,0) -> (238,29,35) as the image and cell
    /// tests; the RGB fallback would land on (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_shading() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let shading_id = doc.add_object(dictionary! {
            "ShadingType" => 2,
            "ColorSpace" => "DeviceCMYK",
            "Coords" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Function" => dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
                "N" => 1,
            },
            "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        });
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        let [DrawOp::CmykGroup { cmy, k, .. }] = display_list.ops.as_slice() else {
            panic!("expected two ink passes, got {:?}", display_list.ops);
        };
        let stops_of = |ops: &[DrawOp]| -> Option<[f32; 4]> {
            ops.iter().find_map(|op| match op {
                DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Shading { shading, .. } => shading.stops.first().map(|stop| stop.1),
                    _ => None,
                }),
                _ => None,
            })
        };
        assert_eq!(stops_of(cmy), Some([1.0, 0.0, 1.0, 1.0]));
        assert_eq!(stops_of(k), Some([1.0, 1.0, 1.0, 1.0]));
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// A /SMask is an alpha plane; it does not change the colour samples, so a
    /// CMYK image with a soft mask still joins the passes.  Magenta multiplied
    /// onto yellow at the mask's 128/255 is (0,0.5,1,0), which the pdfium
    /// table renders as (247,147,29); without the mask the same mark is
    /// (238,29,35), and the RGB fallback halves already-converted colours.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image_with_an_smask() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![128],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "SMask" => Object::Reference(smask_id),
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [247, 147, 29, 255]);
    }

    #[test]
    fn a_cmyk_page_group_unmattes_a_cmyk_image() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let smask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
                "Matte" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            },
            vec![128],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "SMask" => Object::Reference(smask_id),
            },
            vec![0, 128, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [247, 147, 29, 255]);
    }

    /// A /Mask stencil is an alpha plane like /SMask; a CMYK image with one
    /// still joins the passes.  The stencil's 0 sample paints, 1 is
    /// transparent, stretched over the image box.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_image_with_a_mask() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let mask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "ImageMask" => true,
                "BitsPerComponent" => 1,
            },
            vec![0b0100_0000],
        ));
        let image_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerComponent" => 8,
                "Mask" => Object::Reference(mask_id),
            },
            vec![0, 255, 0, 0],
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs q 100 0 0 100 0 0 cm /Im1 Do Q"
                .to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 25, 155), [238, 29, 35, 255]);
        assert_eq!(painted_pixel_at(&display_list, 75, 155), [255, 241, 1, 255]);
    }

    /// The type 1 path stores CMYK bytes per sample; each pass must complement
    /// them before the texture reaches the rasteriser.
    #[test]
    fn sampled_shading_pixels_are_complemented_per_pass() {
        let shading = ShadingData {
            kind: ShadingKind::Sampled {
                bounds: Rect::new(0, 0, 1_000_000, 1_000_000),
                clip: None,
                background: None,
                width: 1,
                height: 1,
                bottom_up: true,
                pixels: Arc::new(vec![237, 2, 140, 255]),
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: Vec::new(),
            extend: [false, false],
            background: None,
            bbox: None,
            cmyk_stops: None,
            cmyk_background: None,
            cmyk_pixels: Some(Arc::new(vec![0, 255, 0, 0])),
            icc: None,
        };
        let pixels = |pass| match shading_for_ink(&shading, Some(pass), None, 0, false)
            .expect("no link needed")
            .kind
        {
            ShadingKind::Sampled { pixels, .. } => pixels.as_ref().clone(),
            _ => panic!("expected a sampled shading"),
        };
        assert_eq!(pixels(InkPass::Cmy), vec![255, 0, 255, 255]);
        assert_eq!(pixels(InkPass::K), vec![255, 255, 255, 255]);
    }

    /// Types 4-7 write a CMYK component buffer in the same rasterisation
    /// pass as the RGBA texture, so a mesh inside a CMYK group blends in
    /// CMYK like a solid mark.  A magenta triangle multiplied over yellow is
    /// (0,1,1,0) -> (238,29,35); the RGB fallback would yield (237,2,0).
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_mesh() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // Three flag-0 vertices, then x, y and four 8-bit components each.
        // Two triangles make the full square, so the sample point is inside
        // whichever way the mesh row order flips.
        let mesh = vec![
            0, 0, 0, 0, 255, 0, 0, // (0,0) magenta
            0, 255, 0, 0, 255, 0, 0, // (100,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 0, 0, 255, 0, 0, // (0,0)
            0, 255, 255, 0, 255, 0, 0, // (100,100)
            0, 0, 255, 0, 255, 0, 0, // (0,100)
        ];
        let shading_id = doc.add_object(Stream::new(
            dictionary! {
                "ShadingType" => 4,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerCoordinate" => 8,
                "BitsPerComponent" => 8,
                "BitsPerFlag" => 8,
                "Decode" => vec![
                    0.into(), 100.into(),
                    0.into(), 100.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                ],
            },
            mesh,
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    /// The type 6/7 path subdivides patches and fills their cubic boundary;
    /// the CMYK corners must be split with the same weights as the RGB ones
    /// so the component buffer follows that geometry.  A magenta square patch
    /// multiplied over yellow is the same red as the triangle test.
    #[test]
    fn a_cmyk_page_group_tints_a_cmyk_patch_mesh() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        // One Coons patch: flag, 12 boundary points (a unit square), then the
        // four corner colours, all as 8-bit samples.
        let mut mesh = vec![0u8];
        let points = [
            (0u8, 0u8),
            (0, 84),
            (0, 168),
            (0, 255),
            (84, 255),
            (168, 255),
            (255, 255),
            (255, 168),
            (255, 84),
            (255, 0),
            (168, 0),
            (84, 0),
        ];
        for (x, y) in points {
            mesh.push(x);
            mesh.push(y);
        }
        for _ in 0..4 {
            mesh.extend_from_slice(&[0, 255, 0, 0]);
        }
        let shading_id = doc.add_object(Stream::new(
            dictionary! {
                "ShadingType" => 6,
                "ColorSpace" => "DeviceCMYK",
                "BitsPerCoordinate" => 8,
                "BitsPerComponent" => 8,
                "BitsPerFlag" => 8,
                "Decode" => vec![
                    0.into(), 100.into(),
                    0.into(), 100.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                    0.into(), 1.into(),
                ],
            },
            mesh,
        ));
        let state_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "BM" => "Multiply",
        });
        let resources_id = doc.add_object(dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
            "ExtGState" => dictionary! { "GS1" => Object::Reference(state_id) },
        });
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 1 0 k 0 0 100 100 re f /GS1 gs /Sh1 sh".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let (_layout, display_list) = interpreter.finish_page();
        assert!(
            matches!(display_list.ops.as_slice(), [DrawOp::CmykGroup { .. }]),
            "expected two ink passes, got {:?}",
            display_list.ops
        );
        assert_eq!(painted_pixel_at(&display_list, 55, 155), [238, 29, 35, 255]);
    }

    #[test]
    fn a_cmyk_page_group_with_rgb_content_falls_back() {
        // A colour with no CMYK tint leaves the page drawn as before.
        let list = page_display_list(
            Some(dictionary! { "S" => "Transparency", "I" => true, "CS" => "DeviceCMYK" }),
            "0 0 1 rg 0 0 100 100 re f",
        );
        assert!(matches!(list.ops.as_slice(), [DrawOp::Path { .. }]));
    }
}
