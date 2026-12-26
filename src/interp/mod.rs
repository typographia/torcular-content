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
use skrifa::MetadataProvider;
use torcular_display::{
    BlendMode, Bpc, ClipPoint, ClipStroke, DisplayList, DrawOp, GlyphOutline, GlyphSnap,
    IccProfile, ImageColorSpace, ImageData, ImageFilter, InkPass, PathSegment, ShadingData,
    ShadingKind, ShadingSource, StrokeCap, StrokeJoin, StrokeStyle, TilingPatternData,
};
use torcular_layout::{LayoutPage, PageBox, Point, Rect};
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
pub(crate) struct ActiveSoftMask {
    list: Arc<DisplayList>,
    luminosity: bool,
    transfer: Option<Arc<[u8; 256]>>,
    backdrop: Option<[f32; 4]>,
}

pub(crate) struct GraphicsState {
    pub(crate) ctm: Matrix,
    pub(crate) text_state: TextState,
    /// Text and line matrices are part of the graphics state (ISO 32000-1
    /// 8.4.4/9.3.1): `Q` restores the pen position, not just the font.
    pub(crate) text_matrix: Matrix,
    pub(crate) line_matrix: Matrix,
    pub(crate) font: Option<Arc<Font>>,
    pub(crate) fill: [f32; 4],
    pub(crate) stroke: [f32; 4],
    pub(crate) fill_alpha: f32,
    pub(crate) stroke_alpha: f32,
    pub(crate) line_width: f32,
    pub(crate) line_cap: StrokeCap,
    pub(crate) line_join: StrokeJoin,
    pub(crate) miter_limit: f32,
    pub(crate) dash: Vec<f32>,
    pub(crate) dash_offset: f32,
    pub(crate) frame_depth: usize,
    pub(crate) blend: BlendMode,
    pub(crate) soft_mask: Option<ActiveSoftMask>,
    pub(crate) fill_space: PdfColorSpace,
    pub(crate) stroke_space: PdfColorSpace,
    pub(crate) fill_pattern: Option<Arc<PatternData>>,
    pub(crate) stroke_pattern: Option<Arc<PatternData>>,
    pub(crate) fill_shading_pattern: Option<Arc<ShadingPatternData>>,
    pub(crate) stroke_shading_pattern: Option<Arc<ShadingPatternData>>,
    /// The CTM at the start of the content stream that *named* each pattern.
    /// A CharProc or form that inherits the fill keeps the pattern anchored in
    /// the coordinate system where `scn` ran, not in its own stream's space
    /// (ISO 32000-1 8.7.3.1: the parent content stream is the one that names
    /// the pattern).
    pub(crate) fill_pattern_ctm: Matrix,
    pub(crate) stroke_pattern_ctm: Matrix,
    /// Rendering intent in force (from `ri` or `/RI`); 0 = perceptual.
    pub(crate) render_intent: u8,
    /// Black point compensation in force (ExtGState
    /// /UseBlackPointCompensation or /UseBlackPtComp).  `None` is the
    /// implementation default: lcms forces BPC for a v4 profile under the
    /// perceptual/saturation intent.
    pub(crate) black_point: Option<bool>,
}

/// The ICC rendering intent index for a PDF intent name (`/RI`, `ri`).
pub(crate) fn render_intent_index(name: &[u8]) -> Option<u8> {
    match name {
        b"Perceptual" => Some(0),
        b"RelativeColorimetric" => Some(1),
        b"Saturation" => Some(2),
        b"AbsoluteColorimetric" => Some(3),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ExtGState {
    /// ISO 32000-1 Table 58: a `gs` changes only the parameters its
    /// dictionary carries.  An omitted /ca, /CA or /BM leaves the current
    /// value, which is why a mask-only state keeps an earlier /BM.
    pub(crate) fill_alpha: Option<f32>,
    pub(crate) stroke_alpha: Option<f32>,
    pub(crate) blend: Option<BlendMode>,
    /// `/SMask` was present.  `/SMask /None` clears the mask; an absent key
    /// keeps it.
    pub(crate) soft_mask_specified: bool,
    pub(crate) soft_mask: Option<FormData>,
    pub(crate) soft_mask_luminosity: bool,
    pub(crate) soft_mask_transfer: Option<ShadingFunction>,
    /// `/SMask /BC` converted to RGB through the mask group's `/CS`; the
    /// default is opaque black (pdfium `GetBackgroundColor`).
    pub(crate) soft_mask_backdrop: Option<[f32; 4]>,
    pub(crate) line_width: Option<f32>,
    pub(crate) line_cap: Option<StrokeCap>,
    pub(crate) line_join: Option<StrokeJoin>,
    pub(crate) miter_limit: Option<f32>,
    pub(crate) dash: Option<(Vec<f32>, f32)>,
    pub(crate) font: Option<(Vec<u8>, f32)>,
    /// `/RI`: the rendering intent for this state (ISO 32000-1 Table 58).
    pub(crate) render_intent: Option<u8>,
    /// `/UseBlackPointCompensation` (ISO 32000-1 Table 58, a boolean) or
    /// `/UseBlackPtComp` (PDF 2.0, a name).  The outer `None` means the key
    /// is absent and the current value is kept; the inner `None` is the
    /// explicit `/Default` name, which resets the policy to the engine
    /// default.
    pub(crate) black_point: Option<Option<bool>>,
}

pub(crate) type ExtGStateMap = FxHashMap<Vec<u8>, ExtGState>;

#[derive(Clone, Debug)]
pub(crate) struct FormGroup {
    /// `/Group /I`: the group starts from an empty backdrop.
    pub(crate) isolated: bool,
    /// `/Group /K`: each child composites against the group's initial
    /// backdrop instead of the running group result.
    pub(crate) knockout: bool,
    /// `/Group /CS` is a one-component space and the group is isolated, so
    /// its elements blend in DeviceGray (ISO 32000-1 11.4.7).  A
    /// non-isolated group ignores /CS: it blends in its parent's space.
    pub(crate) gray: bool,
    /// `/Group /CS` is DeviceCMYK and the group is isolated: its elements
    /// blend in CMYK, which the interpreter records as two ink passes.
    pub(crate) cmyk: bool,
    /// The `/ICCBased` profile behind `cmyk`, when the group's /CS is one.
    /// The combined tints convert through it instead of the device table.
    pub(crate) icc: Option<Arc<IccProfile>>,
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
pub(crate) enum PageGroup {
    Gray,
    Cmyk,
}

/// Reads the page dictionary's `/Group` (ISO 32000-1 Table 145).
pub(crate) fn page_group(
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
pub(crate) fn ink_pass_color(pass: InkPass, components: &[f32]) -> [f32; 4] {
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
pub(crate) fn cmyk_tint(components: &[f32]) -> Option<[f32; 4]> {
    (components.len() >= 4).then(|| {
        [
            components[0].clamp(0.0, 1.0),
            components[1].clamp(0.0, 1.0),
            components[2].clamp(0.0, 1.0),
            components[3].clamp(0.0, 1.0),
        ]
    })
}

/// Above this many texels a sampled/mesh shading keeps only its parse-time
/// pixels.  Retaining the source components doubles the texture's memory, so
/// the guard bounds it; the current rasters are capped at 513x513 and this
/// limit only matters if those caps grow.
pub(crate) const SHADING_SOURCE_PIXEL_LIMIT: usize = 1 << 20;

/// Re-converts an ICC shading's stops/pixels and background for the current
/// intent/BPC when the parse-time values (intent 0, BPC off) are not what the
/// state asks for.  The Arc in the resource cache is never mutated.
pub(crate) fn shading_with_policy(
    shading: &ShadingData,
    intent: u8,
    bpc: Bpc,
) -> Option<ShadingData> {
    let Some(source) = shading.source.as_ref() else {
        return Some(shading.clone());
    };
    if intent == 0 && bpc == Bpc::Off {
        return Some(shading.clone());
    }
    let mut out = shading.clone();
    for (stop, components) in out.stops.iter_mut().zip(source.stops.iter()) {
        stop.1 = source.profile.convert_components(components, intent, bpc)?;
    }
    if let Some(components) = source.background {
        let color = source
            .profile
            .convert_components(&components, intent, bpc)?;
        out.background = Some(color);
        if let ShadingKind::Sampled { background, .. } = &mut out.kind {
            *background = Some(color);
        }
    }
    if let Some(source_pixels) = source.pixels.as_deref() {
        let ShadingKind::Sampled { pixels: rgba, .. } = &mut out.kind else {
            return Some(out);
        };
        if source_pixels.len() == rgba.len() {
            // A mesh reuses its component values heavily; memoise the byte
            // mapping so a large texture does not evaluate the ICC tables
            // once per pixel.
            let mut memo: std::collections::HashMap<[u8; 4], [f32; 4]> =
                std::collections::HashMap::new();
            let mut converted = Vec::with_capacity(rgba.len());
            for pixel in source_pixels.chunks_exact(4) {
                let key = [pixel[0], pixel[1], pixel[2], pixel[3]];
                let color = match memo.get(&key) {
                    Some(color) => *color,
                    None => {
                        let components = [
                            f32::from(key[0]) / 255.0,
                            f32::from(key[1]) / 255.0,
                            f32::from(key[2]) / 255.0,
                            f32::from(key[3]) / 255.0,
                        ];
                        let color = source
                            .profile
                            .convert_components(&components, intent, bpc)?;
                        if memo.len() >= 65_536 {
                            memo.clear();
                        }
                        memo.insert(key, color);
                        color
                    }
                };
                converted.extend_from_slice(&[
                    (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                    255,
                ]);
            }
            *rgba = Arc::new(converted);
        }
    }
    Some(out)
}

/// Rewrites a shading's RGB samples into one ink pass's complements.
///
/// A DeviceCMYK shading keeps its source samples (`cmyk_stops` for an
/// axial/radial gradient, `cmyk_pixels` for a type 1 function) because
/// `to_rgba` is many-to-one.  The pass is applied when the op is emitted,
/// so the display list carries the same pixels the renderer would have
/// composited in the group buffer.
pub(crate) fn shading_for_ink(
    shading: &ShadingData,
    ink: Option<InkPass>,
    group: Option<&Arc<IccProfile>>,
    intent: u8,
    bpc: Bpc,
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
        let mapped = torcular_display::cmyk_icc::CmykIccTransform::link_with_policy(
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
pub(crate) fn image_ink_supported(image: &ImageData, group: Option<&Arc<IccProfile>>) -> bool {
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
    // A JPX codestream carries its own component precision and the renderer
    // reads it as u16 before quantising, so /BitsPerComponent cannot reject
    // it (ISO 32000-1 Table 89 leaves the entry optional for JPX); every
    // other filter needs an 8-bit view.
    let depth_ok = image.bits_per_component == 8 || matches!(image.filter, ImageFilter::Jpx);
    if !(direct || indexed)
        || image.image_mask
        || image.lab
        || !depth_ok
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

pub(crate) fn shading_ink_matches(
    icc: Option<&Arc<IccProfile>>,
    group: Option<&Arc<IccProfile>>,
) -> bool {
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

pub(crate) fn ink_pass_supported(ops: &[DrawOp], group: Option<&Arc<IccProfile>>) -> bool {
    ops.iter().all(|op| match op {
        DrawOp::Path { .. } | DrawOp::Glyph { .. } | DrawOp::GlyphPath { .. } => true,
        DrawOp::Clip { ops, .. } => ink_pass_supported(ops, group),
        DrawOp::Group { gray, ops, .. } => !*gray && ink_pass_supported(ops, group),
        DrawOp::Image { image, ink, .. } => ink.is_some() && image_ink_supported(image, group),
        // A DeviceCMYK shading carries the samples it was converted from, so
        // the emitted op can be repainted per pass.  An ICCBased shading is
        // only in the group's space when it carries the group's profile.
        DrawOp::Shading { shading, .. } => {
            shading.ink_supported() && shading_ink_matches(shading.icc.as_ref(), group)
        }
        // A soft mask is an alpha plane composited identically in both
        // passes; only the masked marks need CMYK tints.
        DrawOp::SoftMask { ops, .. } => ink_pass_supported(ops, group),
        // A tiling cell is content like any other: it was recorded under this
        // pass, so its CMYK marks already carry the pass's tint.  An RGB
        // colour, image or shading inside the cell still rejects the pass.
        DrawOp::TilingPattern { pattern, .. } => ink_pass_supported(&pattern.cell.ops, group),
        _ => false,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct FormData {
    /// Stream object id when the form came from an indirect reference; used
    /// for cycle detection independent of resource-map copies.
    pub(crate) object_id: Option<ObjectId>,
    pub(crate) content: Arc<Vec<u8>>,
    pub(crate) matrix: Matrix,
    pub(crate) bbox: Option<Rect>,
    /// `/Group` with `/S /Transparency`; `None` for an ordinary form.
    pub(crate) group: Option<FormGroup>,
    /// The form's resource maps.  PGF/TikZ output can repeat one huge
    /// `/Resources` dictionary on thousands of glyph forms; interning the
    /// parsed maps keeps that to one copy.
    pub(crate) resources: Arc<ResourceMaps>,
    /// Whether the stream carries its own `/Resources`.  A form without one
    /// runs in the resources of the stream that invoked it (pdfium
    /// `fallback_resources_`, cpdf_form.cpp:82); a form with one uses that
    /// dictionary alone, because resource dictionaries are not merged name by
    /// name (ISO 32000-1 7.8.3; CPDF_Form::RebindFormStream, cpdf_form.cpp:335).
    pub(crate) own_resources: bool,
    /// A form without `/Resources` normally runs in its caller's resources,
    /// but a soft-mask form takes the page's: ISO 32000-1 7.8.3 inherits
    /// obsolete resource-less forms from the page, and pdfium's LoadSMask
    /// builds the mask form with the page resources
    /// (cpdf_renderstatus.cpp:1509-1511).
    pub(crate) page_fallback: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PatternData {
    pub(crate) form: Arc<FormData>,
    pub(crate) bbox: [f64; 4],
    pub(crate) x_step: f64,
    pub(crate) y_step: f64,
    pub(crate) colored: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ShadingPatternData {
    /// `None` for a `/PatternType 2` whose `/Shading` cannot be built (a
    /// dictionary of a mesh type, a missing `/Function`, ...).  The pattern is
    /// still registered so selecting it makes the fill paint nothing, as in
    /// pdfium, rather than falling back to the previous solid colour.
    pub(crate) shading: Option<Arc<ShadingData>>,
    pub(crate) matrix: Matrix,
}

pub(crate) type PatternMaps = (
    BTreeMap<Vec<u8>, Arc<PatternData>>,
    BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
);

/// Cache key for a normalised glyph outline: same face, glyph code, text
/// matrix linear part, font size, horizontal scale and rise produce the same
/// page-relative outline.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphOutlineKey {
    font: usize,
    code: u32,
    code_len: u8,
    linear: [u64; 4],
    font_size: u64,
    h_scale: u64,
    rise: u64,
}

impl GlyphOutlineKey {
    pub(crate) fn new(
        font: &Font,
        code: u32,
        code_len: u8,
        glyph_to_user: Matrix,
        font_size: f64,
        h_scale: f64,
        rise: f64,
    ) -> Self {
        Self {
            font: font as *const Font as usize,
            code,
            code_len,
            linear: [
                glyph_to_user.a.to_bits(),
                glyph_to_user.b.to_bits(),
                glyph_to_user.c.to_bits(),
                glyph_to_user.d.to_bits(),
            ],
            font_size: font_size.to_bits(),
            h_scale: h_scale.to_bits(),
            rise: rise.to_bits(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct GlyphOutlineCacheEntry {
    pub(crate) outline: Arc<GlyphOutline>,
    pub(crate) bbox: Rect,
}

pub(crate) struct Frame {
    pub(crate) clip: Option<Rect>,
    pub(crate) clip_segments: Option<Vec<PathSegment>>,
    pub(crate) clip_even_odd: bool,
    pub(crate) alpha: Option<f32>,
    pub(crate) blend: BlendMode,
    /// `/Group /I` for a transparency group frame.
    pub(crate) isolated: bool,
    /// `/Group /K` for a transparency group frame.
    pub(crate) knockout: bool,
    /// The group blends in DeviceGray (ISO 32000-1 11.4.7: `/CS` names a
    /// one-component space and the group is isolated).  Its buffer is
    /// converted to grey before it is composited.
    pub(crate) gray: bool,
    pub(crate) ops: Vec<DrawOp>,
}

/// An `ActualText` replacement spanning one `BDC`/`EMC` pair.  The glyphs are
/// kept until the span closes so the replacement replaces the whole run,
/// including any glyphs emitted by nested text operators.
pub(crate) struct MarkedSpan {
    pub(crate) start: usize,
    pub(crate) actual: String,
    pub(crate) origin: Option<Point>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormKey {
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
    pub(crate) fonts: FxHashMap<ObjectId, (Arc<Font>, usize)>,
    order: VecDeque<ObjectId>,
    bytes: usize,
}

pub(crate) const FONT_CACHE_LIMIT: usize = 256;
/// Byte budget for retained parsed fonts (embedded programs plus their
/// parsed encodings/metrics).  Documents with hundreds of subset fonts must
/// not pin every program for the lifetime of the wasm viewer.
pub(crate) const FONT_CACHE_BYTES: usize = 8 * 1024 * 1024;

fn font_cache_bytes(font: &Font) -> usize {
    let strings = font
        .simple_text
        .values()
        .map(|text| text.len() + 24)
        .sum::<usize>()
        + font
            .simple_glyph_names
            .iter()
            .map(|name| name.capacity() + 24)
            .sum::<usize>()
        + font
            .type3_charprocs
            .values()
            .map(|proc| proc.len() + 24)
            .sum::<usize>();
    std::mem::size_of::<Font>()
        + font.base_name.len()
        + font.widths.capacity() * std::mem::size_of::<f64>()
        + font.cid_widths.len() * (std::mem::size_of::<u32>() + std::mem::size_of::<f64>())
        + font.vertical_widths.len() * (std::mem::size_of::<u32>() + 3 * std::mem::size_of::<f64>())
        + font.font_data.as_ref().map_or(0, |data| data.capacity())
        + font.type1_data.as_ref().map_or(0, |data| data.capacity())
        + font.cid_to_gid.as_ref().map_or(0, |map| map.capacity() * 2)
        + strings
}

/// Maximum nesting of Type3 CharProc executions.  A CharProc may draw text in
/// another Type3 font; a self-referential one must not recurse forever.
pub(crate) const MAX_TYPE3_RUN_DEPTH: usize = 8;

impl FontCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> usize {
        self.fonts.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn get(&self, id: ObjectId) -> Option<Arc<Font>> {
        self.fonts.get(&id).map(|(font, _)| Arc::clone(font))
    }

    pub(crate) fn insert(&mut self, id: ObjectId, font: &Arc<Font>) {
        if self.fonts.contains_key(&id) {
            return;
        }
        let bytes = font_cache_bytes(font);
        if bytes > FONT_CACHE_BYTES {
            return;
        }
        while !self.order.is_empty()
            && (self.fonts.len() >= FONT_CACHE_LIMIT
                || self.bytes.saturating_add(bytes) > FONT_CACHE_BYTES)
        {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_bytes)) = self.fonts.remove(&old) {
                self.bytes = self.bytes.saturating_sub(old_bytes);
            }
        }
        self.fonts.insert(id, (Arc::clone(font), bytes));
        self.order.push_back(id);
        self.bytes += bytes;
    }
}

/// Cross-page cache of parsed image XObjects.
///
/// An image XObject referenced from several pages is decompressed, colour
/// resolved and parsed once; later pages reuse the `Arc<ImageData>`.  The key
/// includes the page scope's default colour-space identities (pinned `Arc`s
/// so their addresses cannot be reused) and the cache only accepts entries
/// whose defaults are plain gray/RGB/CMYK/ICCBased spaces.  Bounded by entry
/// count and total bytes (FIFO eviction); documents with an image carrying a
/// resource-named colour space bypass the cache (its resolution depends on
/// the resource dictionary).
#[derive(Default)]
pub struct ImageCache {
    entries: Vec<ImageCacheEntry>,
    bytes: usize,
}

const IMAGE_CACHE_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_CACHE_MAX_ENTRIES: usize = 256;
const IMAGE_CACHE_MAX_ENTRY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
struct ImageCacheEntry {
    key: ImageCacheKey,
    image: Arc<ImageData>,
    bytes: usize,
}

#[derive(Clone)]
struct ProfileIdentity(Option<Arc<IccProfile>>);

impl PartialEq for ProfileIdentity {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
impl Eq for ProfileIdentity {}
impl std::hash::Hash for ProfileIdentity {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match &self.0 {
            None => 0usize.hash(state),
            Some(profile) => (Arc::as_ptr(profile) as *const () as usize).hash(state),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DefaultSpaceIdentity {
    tag: u8,
    profile: ProfileIdentity,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ImageCacheKey {
    object: ObjectId,
    gray: DefaultSpaceIdentity,
    rgb: DefaultSpaceIdentity,
    cmyk: DefaultSpaceIdentity,
}

fn default_space_identity(space: Option<&PdfColorSpace>, kind: u8) -> Option<DefaultSpaceIdentity> {
    match space {
        None => Some(DefaultSpaceIdentity {
            tag: 0,
            profile: ProfileIdentity(None),
        }),
        Some(PdfColorSpace::Gray { icc }) if kind == 1 => Some(DefaultSpaceIdentity {
            tag: u8::from(icc.is_some()),
            profile: ProfileIdentity(icc.clone()),
        }),
        Some(PdfColorSpace::Rgb { icc }) if kind == 3 => Some(DefaultSpaceIdentity {
            tag: u8::from(icc.is_some()),
            profile: ProfileIdentity(icc.clone()),
        }),
        Some(PdfColorSpace::Cmyk { icc }) if kind == 4 => Some(DefaultSpaceIdentity {
            tag: u8::from(icc.is_some()),
            profile: ProfileIdentity(icc.clone()),
        }),
        _ => None,
    }
}

fn image_cache_key(object: ObjectId, defaults: &DefaultColorSpaces) -> Option<ImageCacheKey> {
    Some(ImageCacheKey {
        object,
        gray: default_space_identity(defaults.gray.as_ref(), 1)?,
        rgb: default_space_identity(defaults.rgb.as_ref(), 3)?,
        cmyk: default_space_identity(defaults.cmyk.as_ref(), 4)?,
    })
}

fn image_estimated_bytes(image: &ImageData) -> usize {
    let mut bytes = std::mem::size_of::<ImageData>() + image.data.len();
    if let Some(palette) = &image.palette {
        bytes += palette.len() * 3;
    }
    if let Some(palette) = &image.cmyk_palette {
        bytes += palette.len() * 4;
    }
    if let Some(palette) = &image.palette_src {
        bytes += palette.len() * 4;
    }
    if let Some(ranges) = &image.mask_ranges {
        bytes += ranges.len() * 8;
    }
    if let Some(decode) = &image.decode {
        bytes += decode.len() * 4;
    }
    if let Some(matte) = &image.matte {
        bytes += matte.len() * 4;
    }
    if let Some(smask) = &image.smask {
        bytes += image_estimated_bytes(smask);
    }
    if let Some(mask) = &image.mask_image {
        bytes += image_estimated_bytes(mask);
    }
    bytes
}

impl ImageCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    pub(crate) fn get(&self, key: &ImageCacheKey) -> Option<Arc<ImageData>> {
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| Arc::clone(&entry.image))
    }

    pub(crate) fn insert(&mut self, key: ImageCacheKey, image: Arc<ImageData>) {
        if self.entries.iter().any(|entry| entry.key == key) {
            return;
        }
        let bytes = image_estimated_bytes(&image);
        if bytes > IMAGE_CACHE_MAX_ENTRY_BYTES {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= IMAGE_CACHE_MAX_ENTRIES
                || self.bytes.saturating_add(bytes) > IMAGE_CACHE_BYTES)
        {
            let evicted = self.entries.remove(0);
            self.bytes = self.bytes.saturating_sub(evicted.bytes);
        }
        if self.bytes.saturating_add(bytes) > IMAGE_CACHE_BYTES {
            return;
        }
        self.bytes += bytes;
        self.entries.push(ImageCacheEntry { key, image, bytes });
    }
}

/// pdfium's `CalculateSpaceThreshold` width normalization.
pub(crate) fn normalize_width_threshold(width: f64) -> f64 {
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

/// Which annotation flags suppress painting.
///
/// ISO 32000-1 12.5.3: Invisible (1) and Hidden (2) are never displayed;
/// NoView (32) is hidden on screen but may print.  pdfium's bitmap path and
/// pdf.js ignore the flags entirely, so a caller that wants to reproduce
/// their output can select `All`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnnotationVisibility {
    /// Hide Invisible, Hidden and NoView (the specification's screen rule).
    #[default]
    Screen,
    /// Hide Invisible and Hidden, but print NoView annotations.
    Print,
    /// Paint every annotation appearance, ignoring the /F bits.
    All,
}

pub struct Interpreter {
    pub(crate) core: ContentInterpreter,
    pub(crate) annotation_visibility: AnnotationVisibility,
    pub(crate) line_matrix: Matrix,
    /// Layout-only mode: no image decoding, patterns, shadings or display
    /// list.  Text geometry is identical to a full run.
    pub(crate) text_only: bool,
    /// Run the paint-duplicate pass in `finish_page`; only layout glyph
    /// geometry consumers (layout-diff) read the flag.
    pub(crate) flag_duplicates: bool,
    /// Build the joined, bidi-reordered `Line::text`.  Plain line-text
    /// consumers read runs directly and can skip it.
    pub(crate) build_line_text: bool,
    /// Emit fill-only glyphs as FreeType bitmap ops (TORCULAR_FT_TEXT).
    pub(crate) ft_text: bool,
    /// A show operator painted a glyph since the last line advance.  The
    /// next T*/Td/TD/Tm line move marks that glyph's EOL flag.
    pub(crate) showed_since_eol: bool,
    /// Resource environments, innermost last.  Each entry is one content
    /// stream's complete name -> object dictionary; a lookup never falls back
    /// to an outer entry (ISO 32000-1 7.8.3; pdfium chooses a single
    /// dictionary per form, `CPDF_Form::ChooseResourcesDict`,
    /// cpdf_form.cpp:32-40).  The page is entry 0; a form pushes its own
    /// dictionary, or its caller's when it has none.
    pub(crate) resource_scopes: Vec<Arc<ResourceMaps>>,
    /// The resolved `/ColorSpace` of each inline image in the content stream
    /// being interpreted, in `BI` order.  The vendored inline-image reader
    /// needs the component count before the interpreter can see the resource
    /// scope, so [`InlineColorSpaceResolver`] records the space here while the
    /// stream is decoded; the `BI` handler applies it to the decoded image.
    pub(crate) inline_spaces: VecDeque<Option<PdfColorSpace>>,
    pub(crate) fill_pattern: Option<Arc<PatternData>>,
    pub(crate) stroke_pattern: Option<Arc<PatternData>>,
    pub(crate) fill_shading_pattern: Option<Arc<ShadingPatternData>>,
    pub(crate) stroke_shading_pattern: Option<Arc<ShadingPatternData>>,
    /// See `GraphicsState::fill_pattern_ctm`: the stream-start CTM of the
    /// stream that named the fill and stroke patterns.
    pub(crate) fill_pattern_ctm: Matrix,
    pub(crate) stroke_pattern_ctm: Matrix,
    pub(crate) fill_space: PdfColorSpace,
    pub(crate) stroke_space: PdfColorSpace,
    pub(crate) current_font: Option<Arc<Font>>,
    pub(crate) stack: Vec<GraphicsState>,
    pub(crate) diagnostics: Vec<String>,
    /// Image-parse notes already reported from a resource scope; a form's
    /// resource maps are shared, so without this a repeated `Do` would push
    /// the same note on every paint.
    pub(crate) reported_image_notes: std::collections::HashSet<String>,

    pub(crate) ocg_states: BTreeMap<ObjectId, bool>,
    pub(crate) hidden_ocg_names: BTreeSet<Vec<u8>>,
    pub(crate) property_ids: BTreeMap<Vec<u8>, ObjectId>,
    /// CTM at the start of the page/form content stream; tiling patterns
    /// anchor their `/Matrix` here (pdfium `parent_matrix`).
    pub(crate) stream_ctm: Matrix,
    pub(crate) hidden_depth: usize,
    pub(crate) hidden_frame_depth: Option<usize>,
    pub(crate) form_depth: usize,
    /// Nesting depth of Type3 CharProc executions (a CharProc may draw text
    /// in another Type3 font).
    pub(crate) type3_depth: usize,
    pub(crate) active_forms: Vec<FormKey>,
    pub(crate) marked_stack: Vec<Option<MarkedSpan>>,
    pub(crate) frames: Vec<Frame>,
    /// Marked-content ids of the open `/P <</MCID ..>> BDC .. EMC` spans,
    /// innermost last; joined against the structure tree downstream.
    pub(crate) mcid_stack: Vec<Option<u32>>,
    /// Monotonic marked-content boundary epoch.  Every BMC/BDC/EMC bumps it,
    /// so glyphs on either side never share a text chunk (pdf.js flushes at
    /// each marked-content operator, with or without an MCID).
    pub(crate) marked_epoch: u32,
    pub(crate) blend: BlendMode,
    /// Rendering intent for colour conversions (`ri`, ExtGState `/RI`);
    /// 0 = perceptual.  pdfium ignores it (cpdf_streamcontentparser.cpp:1238)
    /// but ISO 32000-1 Table 58 makes it a graphics-state parameter.
    pub(crate) render_intent: u8,
    /// ExtGState /UseBlackPointCompensation / /UseBlackPtComp for ICC
    /// colour conversions.  `None` is the implementation default (v4
    /// perceptual/saturation compensate, per lcms).
    pub(crate) black_point: Option<bool>,
    /// The page's own transparency group, when it is isolated and names a
    /// non-RGB space (ISO 32000-1 11.4.7; Table 145).
    pub(crate) page_group: Option<PageGroup>,
    /// The catalog output intent, used as the DeviceCMYK/Gray definition
    /// when no scope names a /Default* of that kind.
    pub(crate) output_intent: Option<Arc<IccProfile>>,
    /// The `/ICCBased` profile behind a CMYK page group, if it has one.
    pub(crate) page_group_icc: Option<Arc<IccProfile>>,
    /// The page content's two ink recordings, when the page group is CMYK.
    pub(crate) page_ink: Option<(Vec<DrawOp>, Vec<DrawOp>)>,
    /// How many ops the page content contributed before the annotation
    /// appearances, which are painted after it and outside the page group.
    pub(crate) page_content_ops: usize,
    /// Whether the page so far can be recorded as CMYK ink passes at all:
    /// a page with an image, a shading or a non-CMYK colour falls back, and
    /// the two extra interpretations are skipped.
    pub(crate) page_ink_possible: bool,
    /// Set while one ink pass of an isolated DeviceCMYK group is being
    /// recorded (`DrawOp::CmykGroup`); colours are then painted as that
    /// pass's tints instead of their RGB values.
    pub(crate) ink: Option<InkPass>,
    /// The `/ICCBased` profile of the CMYK group being recorded, if any.
    /// Marks whose own space differs are converted into it through the PCS.
    pub(crate) ink_group: Option<Arc<IccProfile>>,
    /// A colour in this pass has no CMYK tint (a DeviceRGB or DeviceGray
    /// colour, an image, a shading): the group is drawn as before.
    pub(crate) ink_unsupported: bool,
    /// The soft mask of the current graphics state, wrapped around every op
    /// pushed while it is in force.
    pub(crate) soft_mask: Option<ActiveSoftMask>,
    /// The CTM at the beginning of the content stream being interpreted.
    /// A pattern's `/Matrix` maps pattern space to this coordinate system, not
    /// to the live CTM: `cm` operators after the stream began move the filled
    /// path but not the pattern's anchor (ISO 32000-1 8.7.3.1; pdfium
    /// `CPDF_StreamContentParser::SetCTMAtBeginningOfContent` and
    /// `CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix`).
    pub(crate) pending_clip: Option<(Rect, Vec<PathSegment>, bool)>,
    /// Shared normalised glyph outlines for this page, keyed by face/glyph/
    /// transform.  Repeated characters point at one Arc instead of copying a
    /// segment vector into every glyph op.
    glyph_outlines: FxHashMap<GlyphOutlineKey, GlyphOutlineCacheEntry>,
    /// TJ adjustment accumulated since the last string item.  pdfium turns a
    /// sufficiently large positive gap into a generated space.
    pub(crate) pending_tj: Option<f64>,
    pub(crate) text_clip: Vec<PathSegment>,
    pub(crate) path: Vec<PathSegment>,
    /// User→page matrix in force when the current path began.  PDF path
    /// coordinates are painted with the CTM at paint time (all reference
    /// engines rotate a path after a later `cm`), so the page-space buffer
    /// is re-mapped by `current ∘ begin⁻¹` when it is emitted.
    pub(crate) path_ctm: Option<Matrix>,
    pub(crate) current_point: Option<Point>,
    pub(crate) subpath_start: Option<Point>,
    pub(crate) fill: [f32; 4],
    pub(crate) stroke: [f32; 4],
    pub(crate) fill_alpha: f32,
    pub(crate) stroke_alpha: f32,
    pub(crate) line_width: f32,
    pub(crate) line_cap: StrokeCap,
    pub(crate) line_join: StrokeJoin,
    pub(crate) miter_limit: f32,
    pub(crate) dash: Vec<f32>,
    pub(crate) dash_offset: f32,
}

mod api;
pub(crate) mod appearance;
mod color;
mod ops;
mod resources;
mod run;
mod text;
mod util;
pub(crate) use util::simplify_clip_segments;

pub use api::*;
pub use appearance::*;
pub use color::*;
pub use ops::*;
pub use resources::*;
pub use run::*;
pub use text::*;
pub use util::*;

#[cfg(test)]
mod cal_rgb_tests;
#[cfg(test)]
mod form_scope_tests;
#[cfg(test)]
mod icc_space_tests;
#[cfg(test)]
mod page_group_tests;
#[cfg(test)]
mod sampled_function_tests;
#[cfg(test)]
mod tests;

/// Page font resources for the VM/PDF lowering bridge.
pub use resources::page_fonts;
