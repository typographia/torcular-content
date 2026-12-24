//! PDF resource resolution for the content-stream lowering.
//!
//! Resolves `/ColorSpace`, `/ExtGState`, `/Font`, `/XObject` (images and
//! forms), `/Shading`, `/Pattern` (tiling and shading patterns) and
//! `/Resources` inheritance once per page so the lowered PostScript source
//! can address concrete colour operators, graphics-state operators, inlined
//! form content and pattern cells.  Unsupported or malformed resource kinds
//! are recorded as `Unsupported` and make lowering reject the page, leaving
//! it to the legacy interpreter.

use std::collections::BTreeMap;
use std::sync::Arc;

use torcular_display::{Bpc, ImageRasterizer, ShadingData, ShadingKind};
use torcular_syntax::lopdf::{Dictionary, Object};
use torcular_syntax::{Document, ObjectId};

use super::pdf::{
    annotation_bbox, annotation_has_generated_widget, annotation_hidden_by_oc,
    annotation_need_appearances, annotation_needs_generated_appearance,
    annotation_normal_appearance_stream, annotation_rect, annotation_stream_matrix, find_font_dict,
    page_rotation, transform_annotation_bbox,
};
use super::{
    CodespaceRange, FontMetrics, ImageFilter, ImageSpec, VmShading, VmShadingKind,
    SHADING_RASTER_MAX_PIXELS,
};

mod image;
mod tiling;
use crate::interp::{image_xobject_data, parse_default_color_spaces, DefaultColorSpaces};
use image::image_spec;
pub(crate) use image::{
    decode_image_request, ImageDecodeRequest, ImageMaskSpec, MaskStencilSpec, SoftMaskSpec,
};
pub use image::{inline_image_spec, rasterizer_inline_image};

fn deref<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    document
        .dereference(object)
        .map(|(_, resolved)| resolved)
        .unwrap_or(object)
}

fn number(operator: &str, operand: &Object) -> Result<f32, String> {
    match operand {
        Object::Integer(value) => Ok(*value as f32),
        Object::Real(value) => Ok(*value),
        other => Err(format!(
            "pdf resource {operator:?} expects a number, got {other:?}"
        )),
    }
}

fn name_bytes(operand: &Object) -> Option<Vec<u8>> {
    match operand {
        Object::Name(name) => Some(name.as_slice().to_vec()),
        _ => None,
    }
}

/// A tint transform stored opaquely so colour-space resolution does not
/// couple the VM image path back to the shading evaluator.
pub struct PdfTintFunction {
    eval: Arc<dyn Fn(&[f32]) -> Vec<f32> + Send + Sync>,
}

impl Clone for PdfTintFunction {
    fn clone(&self) -> Self {
        Self {
            eval: Arc::clone(&self.eval),
        }
    }
}

impl std::fmt::Debug for PdfTintFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PdfTintFunction")
    }
}

impl PdfTintFunction {
    fn new<F>(eval: F) -> Arc<Self>
    where
        F: Fn(&[f32]) -> Vec<f32> + Send + Sync + 'static,
    {
        Arc::new(Self {
            eval: Arc::new(eval),
        })
    }

    fn eval(&self, t: f32) -> Vec<f32> {
        (self.eval)(&[t])
    }

    fn eval_inputs(&self, inputs: &[f32]) -> Vec<f32> {
        (self.eval)(inputs)
    }
}

/// A resolved PDF colour space.  Device spaces keep their native component
/// model; ICC/Cal spaces degrade to the nearest device model, `/Lab` converts
/// to sRGB at component-resolution time, `/Indexed` keeps its palette or raw
/// lookup table, and `/Separation`/`/DeviceN` carry their tint transform and
/// alternate space so tints can resolve to device components.  Spaces that
/// cannot be evaluated degrade to a gray tint (Separation) or the average
/// tint (DeviceN) rather than rejecting the page.
#[derive(Clone, Debug)]
pub enum PdfColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Lab,
    Indexed {
        base: Box<PdfColorSpace>,
        hival: u32,
        lookup: Vec<u8>,
    },
    /// `/Indexed` palette already decoded to base-space component values
    /// (needed when the base is `Lab`, whose ranges are not 0..1).
    IndexedPalette {
        base: Box<PdfColorSpace>,
        palette: Arc<[Vec<f32>]>,
    },
    Separation {
        alternate: Box<PdfColorSpace>,
        tint: Option<Arc<PdfTintFunction>>,
    },
    DeviceN {
        count: usize,
        alternate: Box<PdfColorSpace>,
        tint: Option<Arc<PdfTintFunction>>,
    },
    Pattern {
        base: Option<Box<PdfColorSpace>>,
    },
}

impl PdfColorSpace {
    /// Resolves a PDF colour-space name directly (device or well-known
    /// compatibility name).
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"DeviceGray" | b"G" | b"CalGray" | b"Gray" => Some(Self::Gray),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(Self::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(Self::Cmyk),
            b"Pattern" => Some(Self::Pattern { base: None }),
            _ => None,
        }
    }

    /// Number of operands taken by `sc`/`scn` for this space.  An `Indexed`
    /// space always takes a single index operand.
    #[must_use]
    pub fn components(&self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb | Self::Lab => 3,
            Self::Cmyk => 4,
            Self::Indexed { .. } | Self::IndexedPalette { .. } | Self::Separation { .. } => 1,
            Self::DeviceN { count, .. } => *count,
            Self::Pattern { base } => base.as_ref().map_or(0, |base| base.components()),
        }
    }

    /// Resolves `sc`/`scn` operands to a concrete device space and component
    /// values in `0..=1`.
    pub fn resolve(&self, operands: &[f32]) -> Result<(Self, Vec<f32>), String> {
        match self {
            Self::Gray | Self::Rgb | Self::Cmyk => {
                let expected = self.components();
                if operands.len() != expected {
                    return Err(format!(
                        "pdf colour space expects {expected} components, got {}",
                        operands.len()
                    ));
                }
                Ok((self.clone(), operands.to_vec()))
            }
            Self::Lab => {
                let [lightness, a, b] = operands else {
                    return Err(format!(
                        "pdf Lab colour space expects 3 components, got {}",
                        operands.len()
                    ));
                };
                let rgba = crate::interp::lab_to_rgba(&[*lightness, *a, *b]);
                Ok((
                    Self::Rgb,
                    vec![
                        rgba[0].clamp(0.0, 1.0),
                        rgba[1].clamp(0.0, 1.0),
                        rgba[2].clamp(0.0, 1.0),
                    ],
                ))
            }
            Self::Indexed {
                base,
                hival,
                lookup,
            } => {
                let [value] = operands else {
                    return Err(format!(
                        "pdf Indexed colour space expects 1 index operand, got {}",
                        operands.len()
                    ));
                };
                if matches!(**base, Self::Indexed { .. } | Self::IndexedPalette { .. }) {
                    return Err("pdf nested Indexed colour space is unsupported".to_string());
                }
                let index = value.max(0.0).round().min(*hival as f32) as usize;
                let components = base.components();
                let offset = index.saturating_mul(components);
                let Some(bytes) = lookup.get(offset..offset + components) else {
                    return Err(format!(
                        "pdf Indexed lookup table is too short for index {index}"
                    ));
                };
                let values = bytes.iter().map(|byte| f32::from(*byte) / 255.0).collect();
                self.resolve_lookup_value(base, values)
            }
            Self::IndexedPalette { base, palette } => {
                let [value] = operands else {
                    return Err(format!(
                        "pdf Indexed colour space expects 1 index operand, got {}",
                        operands.len()
                    ));
                };
                let index = value.max(0.0).round() as usize;
                let Some(values) = palette.get(index).cloned() else {
                    return Err(format!(
                        "pdf Indexed palette has no entry for index {index}"
                    ));
                };
                self.resolve_lookup_value(base, values)
            }
            Self::Separation { alternate, tint } => {
                let [tint_value] = operands else {
                    return Err(format!(
                        "pdf Separation colour space expects 1 tint operand, got {}",
                        operands.len()
                    ));
                };
                let input = tint_value.clamp(0.0, 1.0);
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval(input))
                    .unwrap_or_else(|| vec![input]);
                match alternate.resolve(&converted) {
                    Ok(resolved) => Ok(resolved),
                    Err(_) => Ok((Self::Gray, vec![input])),
                }
            }
            Self::Pattern { .. } => {
                Err("pdf Pattern colour space requires a pattern name".to_string())
            }
            Self::DeviceN {
                count,
                alternate,
                tint,
            } => {
                if operands.len() != *count {
                    return Err(format!(
                        "pdf DeviceN colour space expects {count} tint operands, got {}",
                        operands.len()
                    ));
                }
                let inputs: Vec<f32> = operands.iter().map(|value| value.clamp(0.0, 1.0)).collect();
                let converted = tint
                    .as_ref()
                    .map(|function| function.eval_inputs(&inputs))
                    .unwrap_or_else(|| inputs.clone());
                match alternate.resolve(&converted) {
                    Ok(resolved) => Ok(resolved),
                    Err(_) => {
                        let total = inputs
                            .iter()
                            .fold(0.0f32, |accumulator, value| accumulator + *value);
                        let average = if inputs.is_empty() {
                            0.0
                        } else {
                            total / inputs.len() as f32
                        };
                        Ok((Self::Gray, vec![average.clamp(0.0, 1.0)]))
                    }
                }
            }
        }
    }

    fn resolve_lookup_value(
        &self,
        base: &PdfColorSpace,
        values: Vec<f32>,
    ) -> Result<(Self, Vec<f32>), String> {
        let (resolved_base, components) = base.resolve(&values)?;
        match resolved_base {
            Self::Gray | Self::Rgb | Self::Cmyk => Ok((resolved_base, components)),
            other => Ok((other, components)),
        }
    }
}

/// Converts a parsed interpreter colour space into the lowering model.
fn from_interp_space(space: &crate::interp::PdfColorSpace) -> Option<PdfColorSpace> {
    Some(match space {
        crate::interp::PdfColorSpace::Gray { .. } => PdfColorSpace::Gray,
        crate::interp::PdfColorSpace::Rgb { .. } | crate::interp::PdfColorSpace::CalRgb { .. } => {
            PdfColorSpace::Rgb
        }
        crate::interp::PdfColorSpace::Cmyk { .. } => PdfColorSpace::Cmyk,
        crate::interp::PdfColorSpace::Lab => PdfColorSpace::Lab,
        crate::interp::PdfColorSpace::Indexed { base, palette } => PdfColorSpace::IndexedPalette {
            base: Box::new(from_interp_space(base)?),
            palette: Arc::from(palette.as_ref().clone()),
        },
        crate::interp::PdfColorSpace::Separation { alternate, tint } => PdfColorSpace::Separation {
            alternate: Box::new(from_interp_space(alternate)?),
            tint: tint.as_ref().map(|function| {
                let function = function.clone();
                PdfTintFunction::new(move |inputs| function.eval_inputs(inputs))
            }),
        },
        crate::interp::PdfColorSpace::DeviceN {
            count,
            alternate,
            tint,
        } => PdfColorSpace::DeviceN {
            count: *count,
            alternate: Box::new(from_interp_space(alternate)?),
            tint: tint.as_ref().map(|function| {
                let function = function.clone();
                PdfTintFunction::new(move |inputs| function.eval_inputs(inputs))
            }),
        },
    })
}

/// Parses a FunctionType 2 (exponential interpolation) dictionary without a
/// document, which is what inline images can carry.
fn parse_inline_exponential_function(object: &Object) -> Option<Arc<PdfTintFunction>> {
    let dict = match object {
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    let function_type = dict
        .get(b"FunctionType")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(2);
    if function_type != 2 {
        return None;
    }
    let vector = |key: &[u8], default: f32| -> Option<Vec<f32>> {
        match dict.get(key) {
            Ok(Object::Array(items)) => items
                .iter()
                .map(|item| number("function", item))
                .collect::<Result<Vec<_>, _>>()
                .ok(),
            Ok(value) => Some(vec![number("function", value).ok()?]),
            Err(_) => Some(vec![default]),
        }
    };
    let c0 = vector(b"C0", 0.0)?;
    let c1 = vector(b"C1", 1.0)?;
    if c0.len() != c1.len() {
        return None;
    }
    let n = dict
        .get(b"N")
        .ok()
        .and_then(|value| value.as_float().ok())
        .unwrap_or(1.0);
    Some(PdfTintFunction::new(move |inputs| {
        let t = inputs.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
        let factor = t.powf(n);
        c0.iter()
            .zip(c1.iter())
            .map(|(start, end)| start + (end - start) * factor)
            .collect()
    }))
}

/// Resolves an inline-image colour-space object (name or array) without a
/// document.  Resource names go through `lookup`; the rest uses the inline
/// grammar (device names, Indexed, ICCBased streams, CalGray/CalRGB, Lab,
/// Separation/DeviceN with FunctionType 2 tint transforms).
pub fn resolve_inline_color_space(
    object: &Object,
    lookup: &dyn Fn(&[u8]) -> Option<PdfColorSpace>,
) -> Option<PdfColorSpace> {
    match object {
        Object::Name(name) => {
            // Inline-images abbreviate the device spaces as `/G`, `/RGB` and
            // `/CMYK`; those abbreviations are device spaces, not resource
            // names, even if a resource dictionary happens to define a name
            // that collides with them.
            if let Some(space) = PdfColorSpace::from_name(name.as_slice()) {
                return Some(space);
            }
            lookup(name.as_slice())
        }
        Object::Array(items) => {
            let kind = items.first()?.as_name().ok()?;
            resolve_inline_color_space_array(kind, items, lookup)
        }
        _ => None,
    }
}

fn resolve_inline_color_space_array(
    kind: &[u8],
    items: &[Object],
    lookup: &dyn Fn(&[u8]) -> Option<PdfColorSpace>,
) -> Option<PdfColorSpace> {
    match kind {
        b"DeviceGray" | b"G" | b"CalGray" | b"Gray" => Some(PdfColorSpace::Gray),
        b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(PdfColorSpace::Rgb),
        b"DeviceCMYK" | b"CMYK" => Some(PdfColorSpace::Cmyk),
        b"Lab" => Some(PdfColorSpace::Lab),
        b"ICCBased" => {
            let n = match items.get(1)? {
                Object::Stream(stream) => stream
                    .dict
                    .get(b"N")
                    .ok()
                    .and_then(|value| value.as_i64().ok())
                    .unwrap_or(0),
                _ => return None,
            };
            match n {
                1 => Some(PdfColorSpace::Gray),
                3 => Some(PdfColorSpace::Rgb),
                4 => Some(PdfColorSpace::Cmyk),
                _ => None,
            }
        }
        b"Indexed" | b"I" => {
            let base = resolve_inline_color_space(items.get(1)?, lookup)?;
            let hival = items
                .get(2)?
                .as_i64()
                .ok()
                .and_then(|value| u32::try_from(value).ok())?;
            let lookup_bytes = match items.get(3)? {
                Object::String(bytes, _) => bytes.as_slice().to_vec(),
                _ => return None,
            };
            match &base {
                PdfColorSpace::Gray | PdfColorSpace::Rgb | PdfColorSpace::Cmyk => {
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        hival,
                        lookup: lookup_bytes,
                    })
                }
                PdfColorSpace::Lab => {
                    let components = 3usize;
                    let entries = ((hival as usize) + 1).min(lookup_bytes.len() / components);
                    let mut palette = Vec::with_capacity(entries);
                    for chunk in lookup_bytes.chunks_exact(components).take(entries) {
                        palette.push(vec![
                            f32::from(chunk[0]) / 255.0 * 100.0,
                            f32::from(chunk[1]) - 128.0,
                            f32::from(chunk[2]) - 128.0,
                        ]);
                    }
                    Some(PdfColorSpace::IndexedPalette {
                        base: Box::new(base),
                        palette: Arc::from(palette),
                    })
                }
                _ => None,
            }
        }
        b"Separation" => {
            let alternate = resolve_inline_color_space(items.get(2)?, lookup)?;
            let tint = items.get(3).and_then(parse_inline_exponential_function);
            Some(PdfColorSpace::Separation {
                alternate: Box::new(alternate),
                tint,
            })
        }
        b"DeviceN" => {
            let count = match items.get(1)? {
                Object::Array(names) => names.len(),
                _ => return None,
            };
            let alternate = resolve_inline_color_space(items.get(2)?, lookup)?;
            let tint = items.get(3).and_then(parse_inline_exponential_function);
            Some(PdfColorSpace::DeviceN {
                count,
                alternate: Box::new(alternate),
                tint,
            })
        }
        _ => None,
    }
}

/// Resolves a colour-space object (name, array or stream) to the lowering
/// model.  The interpreter's colour-space parser is consulted first, so
/// Lab, ICCBased/CalRGB alternates, Indexed palettes and Separation/DeviceN
/// tint transforms share one implementation; a small fallback covers PDF
/// abbreviations such as `/I` and `/G`.
pub fn resolve_color_space(
    document: &Document,
    object: &Object,
    depth: u8,
) -> Option<PdfColorSpace> {
    if depth > 8 {
        return None;
    }
    match deref(document, object) {
        Object::Name(name) => PdfColorSpace::from_name(name.as_slice()),
        Object::Array(items) => {
            if items
                .first()
                .and_then(|item| deref(document, item).as_name().ok())
                == Some(b"Pattern".as_slice())
            {
                let base = if let Some(base_object) = items.get(1) {
                    let base = resolve_color_space(document, base_object, depth + 1)?;
                    if matches!(base, PdfColorSpace::Pattern { .. }) {
                        return None;
                    }
                    Some(Box::new(base))
                } else {
                    None
                };
                return Some(PdfColorSpace::Pattern { base });
            }
            if let Some(space) = crate::interp::parse_color_space(document, object) {
                if let Some(converted) = from_interp_space(&space) {
                    return Some(converted);
                }
            }
            resolve_color_space_fallback(document, object, depth)
        }
        _ => None,
    }
}

fn resolve_color_space_fallback(
    document: &Document,
    object: &Object,
    depth: u8,
) -> Option<PdfColorSpace> {
    let Object::Array(items) = deref(document, object) else {
        return None;
    };
    let first = items.first().and_then(name_bytes)?;
    if first == b"I" {
        let mut renamed = items.clone();
        renamed[0] = Object::Name("Indexed".into());
        if let Some(space) = crate::interp::parse_color_space(document, &Object::Array(renamed)) {
            if let Some(converted) = from_interp_space(&space) {
                return Some(converted);
            }
        }
        return None;
    }
    match first.as_slice() {
        b"Pattern" => Some(PdfColorSpace::Pattern { base: None }),
        b"DeviceGray" | b"G" | b"CalGray" | b"Gray" => Some(PdfColorSpace::Gray),
        b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(PdfColorSpace::Rgb),
        b"DeviceCMYK" | b"CMYK" => Some(PdfColorSpace::Cmyk),
        b"Lab" => Some(PdfColorSpace::Lab),
        b"ICCBased" => {
            let stream = items.get(1).map(|item| deref(document, item))?;
            let n = stream
                .as_stream()
                .ok()
                .and_then(|stream| stream.dict.get(b"N").ok())
                .and_then(|value| value.as_i64().ok())
                .unwrap_or(0);
            match n {
                1 => Some(PdfColorSpace::Gray),
                3 => Some(PdfColorSpace::Rgb),
                4 => Some(PdfColorSpace::Cmyk),
                _ => None,
            }
        }
        b"Indexed" => {
            let base = resolve_color_space(document, items.get(1)?, depth + 1)?;
            let hival = items
                .get(2)
                .and_then(|value| deref(document, value).as_i64().ok())
                .and_then(|value| u32::try_from(value).ok())?;
            let lookup = match deref(document, items.get(3)?) {
                Object::String(bytes, _) => bytes.as_slice().to_vec(),
                Object::Stream(stream) => stream.decompressed_content().ok()?,
                _ => return None,
            };
            match &base {
                PdfColorSpace::Gray | PdfColorSpace::Rgb | PdfColorSpace::Cmyk => {
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        hival,
                        lookup,
                    })
                }
                PdfColorSpace::Lab => {
                    let entries = ((hival as usize) + 1).min(lookup.len() / 3);
                    let mut palette = Vec::with_capacity(entries);
                    for chunk in lookup.chunks_exact(3).take(entries) {
                        palette.push(vec![
                            f32::from(chunk[0]) / 255.0 * 100.0,
                            f32::from(chunk[1]) - 128.0,
                            f32::from(chunk[2]) - 128.0,
                        ]);
                    }
                    Some(PdfColorSpace::IndexedPalette {
                        base: Box::new(base),
                        palette: Arc::from(palette),
                    })
                }
                _ => None,
            }
        }
        b"Separation" | b"DeviceN" => Some(PdfColorSpace::Gray),
        _ => None,
    }
}

/// A parsed ExtGState dictionary.  Alpha/blend fields are retained for
/// diagnostics even though the shared PS VM has no alpha/blend operator yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtGState {
    pub line_width: Option<f32>,
    pub line_cap: Option<f32>,
    pub line_join: Option<f32>,
    pub miter_limit: Option<f32>,
    pub dash: Option<(Vec<f32>, f32)>,
    pub overprint: Option<bool>,
    pub fill_alpha: Option<f32>,
    pub stroke_alpha: Option<f32>,
    pub blend_mode: Option<Vec<u8>>,
    pub unsupported_soft_mask: bool,
}

impl ExtGState {
    /// Returns true when the state has at least one field the VM can lower.
    #[must_use]
    pub fn has_lowerable_fields(&self) -> bool {
        self.line_width.is_some()
            || self.line_cap.is_some()
            || self.line_join.is_some()
            || self.miter_limit.is_some()
            || self.dash.is_some()
            || self.overprint.is_some()
    }
}

/// Parses an ExtGState object.
pub fn parse_ext_gstate(document: &Document, object: &Object) -> ExtGState {
    let mut state = ExtGState::default();
    let Ok(dict) = deref(document, object).as_dict() else {
        return state;
    };
    let float = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|value| value.as_float().ok())
    };
    let boolean = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|value| value.as_bool().ok())
    };
    state.line_width = float(b"LW");
    state.line_cap = float(b"LC");
    state.line_join = float(b"LJ");
    state.miter_limit = float(b"ML");
    state.fill_alpha = float(b"ca");
    state.stroke_alpha = float(b"CA");
    // OP covers stroking and op covers non-stroking; the VM has one overprint
    // flag, so either being true wins.  A false OP must not mask a true op.
    state.overprint = match (boolean(b"OP"), boolean(b"op")) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    };
    state.unsupported_soft_mask = match dict.get_deref(b"SMask", document) {
        Ok(Object::Name(name)) => name.as_slice() != b"None",
        Ok(_) => true,
        Err(_) => false,
    };
    if let Ok(value) = dict.get_deref(b"BM", document) {
        match value {
            Object::Name(name) => state.blend_mode = Some(name.as_slice().to_vec()),
            Object::Array(items) => {
                state.blend_mode = items.first().and_then(name_bytes);
            }
            _ => {}
        }
    }
    if let Ok(value) = dict.get_deref(b"D", document) {
        if let Ok(items) = value.as_array() {
            if let Some(Object::Array(dashes)) = items.first() {
                let values = dashes
                    .iter()
                    .filter_map(|item| number("D", item).ok())
                    .map(|value| value.max(0.0))
                    .collect();
                let phase = items
                    .get(1)
                    .and_then(|item| number("D", item).ok())
                    .unwrap_or(0.0);
                state.dash = Some((values, phase));
            }
        }
    }
    state
}

#[derive(Clone, Debug)]
pub struct PdfShadingDef {
    pub id: u32,
    pub shading: VmShading,
}

#[derive(Clone, Debug)]
pub enum PdfShadingResource {
    Supported(PdfShadingDef),
    Unsupported(String),
}

#[derive(Clone, Debug)]
pub struct PdfShadingPattern {
    pub shading: PdfShadingDef,
    pub matrix: [f32; 6],
}

/// A `/PatternType 1` tiling pattern ready for lowering.  The cell content
/// and its resolved resources are kept in `form`; the cell is captured into a
/// `VmPattern` command list when the pattern is selected by `scn`/`SCN`.
#[derive(Clone, Debug)]
pub struct PdfTilingPattern {
    pub id: u32,
    pub form: PdfForm,
    pub matrix: [f32; 6],
    pub bbox: [f32; 4],
    pub x_step: f32,
    pub y_step: f32,
    pub colored: bool,
}

#[derive(Clone, Debug)]
pub enum PdfPatternResource {
    Shading(PdfShadingPattern),
    Tiling(PdfTilingPattern),
    Unsupported(String),
}

fn matrix_values(document: &Document, object: &Object) -> Option<[f32; 6]> {
    let array = deref(document, object).as_array().ok()?;
    if array.len() != 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (slot, value) in matrix.iter_mut().zip(array.iter()) {
        *slot = deref(document, value).as_float().ok()?;
    }
    Some(matrix)
}

fn rect_to_points(rect: &torcular_layout::Rect) -> [f32; 4] {
    [
        rect.left as f32 / 1_000_000.0,
        rect.bottom as f32 / 1_000_000.0,
        rect.right as f32 / 1_000_000.0,
        rect.top as f32 / 1_000_000.0,
    ]
}

fn vm_shading_from_data(data: &ShadingData, sampled_domain: Option<[f32; 4]>) -> Option<VmShading> {
    match &data.kind {
        ShadingKind::Axial { start, end } => Some(VmShading {
            kind: VmShadingKind::Axial {
                start: *start,
                end: *end,
            },
            matrix: data.matrix,
            stops: data.stops.clone(),
            extend: data.extend,
            background: data.background,
            bbox: data.bbox.as_ref().map(rect_to_points),
        }),
        ShadingKind::Radial {
            start,
            start_radius,
            end,
            end_radius,
        } => Some(VmShading {
            kind: VmShadingKind::Radial {
                start: *start,
                start_radius: *start_radius,
                end: *end,
                end_radius: *end_radius,
            },
            matrix: data.matrix,
            stops: data.stops.clone(),
            extend: data.extend,
            background: data.background,
            bbox: data.bbox.as_ref().map(rect_to_points),
        }),
        ShadingKind::Sampled {
            bounds,
            clip,
            background,
            width,
            height,
            bottom_up,
            pixels,
        } => {
            let pixels_len = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|count| count.checked_mul(4))?;
            if *width == 0
                || *height == 0
                || pixels_len / 4 > SHADING_RASTER_MAX_PIXELS
                || pixels.len() != pixels_len
            {
                return None;
            }
            let bounds = sampled_domain.unwrap_or_else(|| rect_to_points(bounds));
            if !bounds.iter().all(|value| value.is_finite())
                || bounds[0] == bounds[2]
                || bounds[1] == bounds[3]
                || !data.matrix.iter().all(|value| value.is_finite())
            {
                return None;
            }
            let bbox = clip.as_ref().map(rect_to_points);
            if bbox.is_some_and(|bbox| !bbox.iter().all(|value| value.is_finite())) {
                return None;
            }
            Some(VmShading {
                kind: VmShadingKind::Raster {
                    width: *width,
                    height: *height,
                    bottom_up: *bottom_up,
                    bounds,
                    pixels: Arc::from(pixels.as_slice()),
                },
                matrix: data.matrix,
                stops: Vec::new(),
                extend: data.extend,
                background: data.background.or(*background),
                bbox,
            })
        }
    }
}

/// The resource dictionary categories needed by the lowering.
#[derive(Clone, Debug, Default)]
pub struct ResourceMaps {
    pub fonts: BTreeMap<Vec<u8>, (u32, FontMetrics)>,
    pub images: BTreeMap<Vec<u8>, u32>,
    pub color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    pub ext_gstates: BTreeMap<Vec<u8>, ExtGState>,
    pub shadings: BTreeMap<Vec<u8>, PdfShadingResource>,
    pub patterns: BTreeMap<Vec<u8>, PdfPatternResource>,
    pub forms: BTreeMap<Vec<u8>, PdfForm>,
    pub type3_fonts: BTreeMap<u32, PdfType3Font>,
}

/// A PDF Form XObject ready for inlining by the lowering.
#[derive(Clone, Debug)]
pub struct PdfForm {
    pub content: Vec<u8>,
    pub matrix: Option<[f32; 6]>,
    pub resources: ResourceMaps,
    pub bbox: Option<[f32; 4]>,
    /// The form's effective raw `/Resources` dictionary (its own, or the
    /// inherited parent dictionaries), kept so inline images inside the form
    /// can be rasterized with the same resource scope.
    pub raw_resources: Option<Dictionary>,
}

/// One Type3 font's glyph programs and resource scope for lowering.
#[derive(Clone, Debug)]
pub struct PdfType3Font {
    pub font_matrix: [f32; 6],
    pub charprocs: BTreeMap<u32, Vec<u8>>,
    /// The font's own `/Resources` scope; `None` means CharProcs inherit the
    /// stream that showed the glyph (pdf.js `Resources || resources`).
    pub resources: Option<ResourceMaps>,
    pub raw_resources: Option<Dictionary>,
}

impl PdfType3Font {
    #[must_use]
    pub fn charproc(&self, code: u32) -> Option<&[u8]> {
        self.charprocs.get(&code).map(Vec::as_slice)
    }
}

/// One annotation appearance stream ready to append after page content.
#[derive(Clone, Debug)]
pub struct PdfAnnotationAppearance {
    pub form: PdfForm,
    /// Normalized `/Rect` in page user-space points.
    pub rect: [f32; 4],
    /// Placement matrix mapping the appearance `/BBox` into `/Rect`.
    pub placement: [f32; 6],
}

/// Interface used by the lowering to resolve resource names.  Implemented by
/// the concrete resource maps (page and forms) and by the closure adapter used
/// by the older public entry points.
pub trait PdfResourceProvider {
    fn font(&self, name: &str) -> Option<(u32, FontMetrics)>;
    fn image(&self, name: &str) -> Option<u32>;
    fn color_space(&self, name: &str) -> Option<PdfColorSpace>;
    fn ext_gstate(&self, name: &str) -> Option<ExtGState>;
    fn form(&self, name: &str) -> Option<&PdfForm>;
    fn shading(&self, _name: &str) -> Option<PdfShadingResource> {
        None
    }
    fn pattern(&self, _name: &str) -> Option<PdfPatternResource> {
        None
    }
    fn type3_font(&self, _font_id: u32) -> Option<&PdfType3Font> {
        None
    }
}

impl PdfResourceProvider for ResourceMaps {
    fn font(&self, name: &str) -> Option<(u32, FontMetrics)> {
        self.fonts.get(name.as_bytes()).cloned()
    }
    fn image(&self, name: &str) -> Option<u32> {
        self.images.get(name.as_bytes()).copied()
    }
    fn color_space(&self, name: &str) -> Option<PdfColorSpace> {
        self.color_spaces
            .get(name.as_bytes())
            .cloned()
            .or_else(|| PdfColorSpace::from_name(name.as_bytes()))
    }
    fn ext_gstate(&self, name: &str) -> Option<ExtGState> {
        self.ext_gstates.get(name.as_bytes()).cloned()
    }
    fn form(&self, name: &str) -> Option<&PdfForm> {
        self.forms.get(name.as_bytes())
    }
    fn shading(&self, name: &str) -> Option<PdfShadingResource> {
        self.shadings.get(name.as_bytes()).cloned()
    }
    fn pattern(&self, name: &str) -> Option<PdfPatternResource> {
        self.patterns.get(name.as_bytes()).cloned()
    }
    fn type3_font(&self, font_id: u32) -> Option<&PdfType3Font> {
        self.type3_fonts.get(&font_id)
    }
}

/// Builds the page-level resource maps, collecting font/image tables with
/// process-unique numeric IDs.
pub fn build_page_resources(
    document: &Document,
    page_id: ObjectId,
) -> (ResourceMaps, Vec<(u32, FontMetrics)>, Vec<(u32, ImageSpec)>) {
    build_page_resources_inner(document, page_id, None)
}

/// Like [`build_page_resources`], but pre-decodes image XObjects through the
/// supplied rasterizer so terminal codecs (CCITT/JBIG2/DCT/JPX) and host-
/// managed colour spaces/masks become raw RGBA `ImageSpec`s.  When the
/// rasterizer cannot decode an image, the existing compressed/raw spec is
/// used as the fallback.
pub fn build_page_resources_with_rasterizer(
    document: &Document,
    page_id: ObjectId,
    rasterizer: &dyn ImageRasterizer,
) -> (ResourceMaps, Vec<(u32, FontMetrics)>, Vec<(u32, ImageSpec)>) {
    build_page_resources_inner(document, page_id, Some(rasterizer))
}

/// Builds page resources together with lowerable annotation appearances.
pub(crate) fn build_page_resources_with_annotations(
    document: &Document,
    page_id: ObjectId,
    rasterizer: Option<&dyn ImageRasterizer>,
) -> Result<
    (
        ResourceMaps,
        Vec<(u32, FontMetrics)>,
        Vec<(u32, ImageSpec)>,
        Vec<PdfAnnotationAppearance>,
    ),
    String,
> {
    build_page_resources_core(document, page_id, rasterizer, true)
}

fn build_page_resources_inner(
    document: &Document,
    page_id: ObjectId,
    rasterizer: Option<&dyn ImageRasterizer>,
) -> (ResourceMaps, Vec<(u32, FontMetrics)>, Vec<(u32, ImageSpec)>) {
    match build_page_resources_core(document, page_id, rasterizer, false) {
        Ok((maps, fonts, images, _)) => (maps, fonts, images),
        Err(_) => unreachable!("annotation-free resource build cannot fail"),
    }
}

fn build_page_resources_core(
    document: &Document,
    page_id: ObjectId,
    rasterizer: Option<&dyn ImageRasterizer>,
    include_annotations: bool,
) -> Result<
    (
        ResourceMaps,
        Vec<(u32, FontMetrics)>,
        Vec<(u32, ImageSpec)>,
        Vec<PdfAnnotationAppearance>,
    ),
    String,
> {
    let page_fonts = crate::interp::page_fonts(document, page_id);
    let mut maps = ResourceMaps::default();
    let mut fonts = Vec::new();
    for (index, (name, font)) in page_fonts.iter().enumerate() {
        let id = index as u32 + 1;
        let metrics = font_metrics(font);
        maps.fonts.insert(name.clone(), (id, metrics.clone()));
        fonts.push((id, metrics));
    }
    let dicts = page_resource_dicts(document, page_id);
    let mut builder = Builder {
        document,
        rasterizer,
        next_font_id: fonts.len() as u32 + 1,
        next_image_id: 1,
        next_shading_id: 1,
        next_pattern_id: 1,
        page_fonts: maps.fonts.clone(),
        fonts,
        images: Vec::new(),
        visiting: Vec::new(),
        seen_images: Vec::new(),
    };
    let mut page_type3 = BTreeMap::new();
    for (index, (name, font)) in page_fonts.iter().enumerate() {
        if !font.type3 {
            continue;
        }
        let font_dict = find_font_dict(document, &dicts, name);
        let info = builder.type3_font_info(font, font_dict, 0);
        page_type3.insert(index as u32 + 1, info);
    }
    let built = builder.build_maps(&dicts, 0);
    maps.images = built.images;
    maps.color_spaces = built.color_spaces;
    maps.ext_gstates = built.ext_gstates;
    maps.shadings = built.shadings;
    maps.patterns = built.patterns;
    maps.forms = built.forms;
    maps.type3_fonts = page_type3;
    let mut annotations = Vec::new();
    if include_annotations {
        let page_raw = merge_resource_dicts(&dicts);
        builder.collect_annotations(document, page_id, &maps, &page_raw, &mut annotations)?;
    }
    Ok((maps, builder.fonts, builder.images, annotations))
}

pub(crate) fn font_metrics(font: &crate::Font) -> FontMetrics {
    let vertical = font.vertical && font.composite;
    // Shift-JIS/GBK-style CMaps use mixed one/two-byte source codes; fixed
    // Identity/other CID fonts use two-byte codes.  Embedded CMap streams use
    // their codespace ranges over 1..=4 byte codes; codes above the exact
    // ShowText f32 range lower to ShowTextWide.
    let code_bytes = if font.composite {
        if font.shift_jis {
            3
        } else if font.gbk {
            4
        } else if font.code_len >= 2 && font.embedded_cmap.is_none() {
            2
        } else {
            1
        }
    } else {
        1
    };
    let embedded_codespaces = if font.shift_jis || font.gbk {
        None
    } else {
        font.embedded_cmap.as_ref().and_then(|cmap| {
            let ranges = cmap.codespaces();
            if ranges.is_empty() {
                return None;
            }
            let ranges: Vec<CodespaceRange> = ranges
                .iter()
                .map(|&(low, high, bytes)| CodespaceRange::new(low, high, bytes))
                .collect();
            ranges
                .iter()
                .all(CodespaceRange::is_supported)
                .then_some(ranges)
        })
    };

    if let Some(codespaces) = embedded_codespaces {
        if codespaces.iter().any(|range| range.high > 0xffff) {
            return font_metrics_sparse_codespaces(font, codespaces, vertical, code_bytes);
        }
        let max_high = codespaces.iter().map(|range| range.high).max().unwrap_or(0);
        let count = if max_high <= 0xff { 256 } else { 65536 };
        let mut widths = Vec::with_capacity(count);
        for code in 0..count {
            let code = code as u32;
            let advance = if vertical {
                font.vertical_width(code)
            } else {
                font.width(code)
            };
            widths.push((advance * font.font_matrix_a) as f32);
        }
        let default_width = if vertical {
            (font.default_vertical_width * font.font_matrix_a) as f32
        } else {
            (font.default_width * font.font_matrix_a) as f32
        };
        let mut metrics =
            FontMetrics::new_with_encoding(widths, default_width, code_bytes, vertical)
                .with_codespaces(codespaces);
        if vertical {
            populate_dense_vertical_metrics(
                &mut metrics,
                font,
                count,
                font.cid_widths
                    .get(&0)
                    .copied()
                    .unwrap_or(font.default_width),
            );
        }
        return metrics;
    }

    let count = if code_bytes >= 2 { 65536 } else { 256 };
    let mut widths = Vec::with_capacity(count);
    for code in 0..count {
        let code = code as u32;
        let advance = if vertical {
            font.vertical_width(code)
        } else {
            font.width(code)
        };
        widths.push((advance * font.font_matrix_a) as f32);
    }
    let default_width = if vertical {
        (font.default_vertical_width * font.font_matrix_a) as f32
    } else if code_bytes >= 2 {
        (font.default_width * font.font_matrix_a) as f32
    } else {
        0.0
    };
    let mut metrics = FontMetrics::new_with_encoding(widths, default_width, code_bytes, vertical);
    if vertical {
        let mapped = font.embedded_cmap.is_some() || font.cid_from_code.is_some();
        let fallback = if mapped {
            font.cid_widths
                .get(&0)
                .copied()
                .unwrap_or(font.default_width)
        } else {
            font.default_width
        };
        populate_dense_vertical_metrics(&mut metrics, font, count, fallback);
    }
    metrics
}

fn populate_dense_vertical_metrics(
    metrics: &mut FontMetrics,
    font: &crate::Font,
    count: usize,
    fallback_horizontal_width: f64,
) {
    let default_horizontal = (fallback_horizontal_width * font.font_matrix_a) as f32;
    let default_y = (font.default_vertical_origin_y / 1000.0) as f32;
    metrics.default_horizontal_width = default_horizontal;
    metrics.default_vertical_origin_y = default_y;
    let mut origins = Vec::new();
    let mut horizontal_overrides = Vec::new();
    for index in 0..count {
        let code = index as u32;
        let horizontal = (font.width(code) * font.font_matrix_a) as f32;
        if horizontal.to_bits() != default_horizontal.to_bits() {
            horizontal_overrides.push((code, horizontal));
        }
        let cid = font.cid(code);
        if let Some(&(_, v1x, v1y)) = font.vertical_widths.get(&cid) {
            origins.push((code, (v1x / 1000.0) as f32, (v1y / 1000.0) as f32));
        }
    }
    metrics.vertical_origins = origins;
    metrics.horizontal_width_overrides = horizontal_overrides;
}

fn font_metrics_sparse_codespaces(
    font: &crate::Font,
    codespaces: Vec<CodespaceRange>,
    vertical: bool,
    code_bytes: u8,
) -> FontMetrics {
    let default_horizontal_raw = font
        .cid_widths
        .get(&0)
        .copied()
        .unwrap_or(font.default_width);
    let default_vertical_raw = font
        .vertical_widths
        .get(&0)
        .map(|metrics| metrics.0)
        .unwrap_or(font.default_vertical_width);
    let default_width = if vertical {
        (default_vertical_raw * font.font_matrix_a) as f32
    } else {
        (default_horizontal_raw * font.font_matrix_a) as f32
    };
    let mut metrics =
        FontMetrics::new_with_encoding(Vec::new(), default_width, code_bytes, vertical)
            .with_codespaces(codespaces);
    let dw2_default_y = (font.default_vertical_origin_y / 1000.0) as f32;
    if vertical {
        if let Some(&(_, v1x, v1y)) = font.vertical_widths.get(&0) {
            let origin_x = (v1x / 1000.0) as f32;
            metrics.default_horizontal_width = origin_x * 2.0;
            metrics.default_vertical_origin_y = (v1y / 1000.0) as f32;
        } else {
            metrics.default_horizontal_width = (default_horizontal_raw * font.font_matrix_a) as f32;
            metrics.default_vertical_origin_y = dw2_default_y;
        }
    }
    let materialize_fallback_origins = vertical && font.vertical_widths.get(&0).is_some();
    let mut width_overrides = Vec::new();
    let mut origins = Vec::new();
    let mut horizontal_overrides = Vec::new();
    if let Some(cmap) = &font.embedded_cmap {
        for code in cmap.mapped_codes() {
            if vertical {
                let width = (font.vertical_width(code) * font.font_matrix_a) as f32;
                if width.to_bits() != default_width.to_bits() {
                    width_overrides.push((code, width));
                }
                let horizontal = (font.width(code) * font.font_matrix_a) as f32;
                if horizontal.to_bits() != metrics.default_horizontal_width.to_bits() {
                    horizontal_overrides.push((code, horizontal));
                }
                let cid = font.cid(code);
                if let Some(&(_, v1x, v1y)) = font.vertical_widths.get(&cid) {
                    origins.push((code, (v1x / 1000.0) as f32, (v1y / 1000.0) as f32));
                } else if materialize_fallback_origins {
                    origins.push((code, horizontal / 2.0, dw2_default_y));
                }
            } else {
                let width = (font.width(code) * font.font_matrix_a) as f32;
                if width.to_bits() != default_width.to_bits() {
                    width_overrides.push((code, width));
                }
            }
        }
    }
    origins.sort_by_key(|(code, _, _)| *code);
    origins.dedup_by_key(|(code, _, _)| *code);
    horizontal_overrides.sort_by_key(|(code, _)| *code);
    horizontal_overrides.dedup_by_key(|(code, _)| *code);
    metrics.width_overrides = width_overrides;
    metrics.vertical_origins = origins;
    metrics.horizontal_width_overrides = horizontal_overrides;
    metrics
}

fn page_resource_dicts(document: &Document, page_id: ObjectId) -> Vec<&Dictionary> {
    let mut dicts = Vec::new();
    let Ok((resource_dict, resource_ids)) = document.get_page_resources(page_id) else {
        return dicts;
    };
    if let Some(dict) = resource_dict {
        dicts.push(dict);
    }
    for id in resource_ids {
        if let Ok(dict) = document.get_dictionary(id) {
            dicts.push(dict);
        }
    }
    dicts
}

/// Merges resource dictionaries (nearest first) into one owned dictionary for
/// inline-image decoding.  The category dictionaries (`/ColorSpace`,
/// `/ExtGState`, `/XObject`, `/Font`, etc.) are merged entry-by-entry with
/// the nearest scope winning; other keys keep the first value seen.
pub fn merged_page_resources(document: &Document, page_id: ObjectId) -> Dictionary {
    merge_resource_dicts(&page_resource_dicts(document, page_id))
}

fn merge_resource_dicts(dicts: &[&Dictionary]) -> Dictionary {
    let mut merged = Dictionary::new();
    for dict in dicts {
        for (key, value) in dict.iter() {
            let key_slice: &[u8] = key.as_slice();
            let category = matches!(
                key_slice,
                b"ColorSpace"
                    | b"ExtGState"
                    | b"XObject"
                    | b"Font"
                    | b"Shading"
                    | b"Pattern"
                    | b"Properties"
            );
            if !category {
                if merged.get_opt(key_slice).is_none() {
                    merged.set(key_slice, value.clone());
                }
                continue;
            }
            let Object::Dictionary(incoming) = value else {
                if merged.get_opt(key_slice).is_none() {
                    merged.set(key_slice, value.clone());
                }
                continue;
            };
            let mut combined = match merged.get_opt(key_slice) {
                Some(Object::Dictionary(existing)) => existing.clone(),
                _ => Dictionary::new(),
            };
            for (entry_key, entry_value) in incoming.iter() {
                if combined.get_opt(entry_key.as_slice()).is_none() {
                    combined.set(entry_key.as_slice(), entry_value.clone());
                }
            }
            merged.set(key_slice, Object::Dictionary(combined));
        }
    }
    merged
}

struct Builder<'a, 'r> {
    document: &'a Document,
    rasterizer: Option<&'r dyn ImageRasterizer>,
    next_font_id: u32,
    next_image_id: u32,
    next_shading_id: u32,
    next_pattern_id: u32,
    page_fonts: BTreeMap<Vec<u8>, (u32, FontMetrics)>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    visiting: Vec<ObjectId>,
    seen_images: Vec<(ObjectId, u32)>,
}

impl<'a, 'r> Builder<'a, 'r> {
    fn build_maps(&mut self, dicts: &[&Dictionary], depth: u8) -> ResourceMaps {
        let mut maps = ResourceMaps::default();
        if depth == 0 {
            maps.fonts = self.page_fonts.clone();
        }
        if depth > 8 {
            return maps;
        }
        for dict in dicts {
            if depth > 0 {
                self.collect_fonts(dict, &mut maps.fonts, &mut maps.type3_fonts, depth);
            }
            self.collect_color_spaces(dict, &mut maps.color_spaces);
            self.collect_ext_gstates(dict, &mut maps.ext_gstates);
            self.collect_shadings(dict, &mut maps.shadings);
        }
        for dict in dicts {
            let color_spaces = &maps.color_spaces;
            self.collect_images(dict, &mut maps.images, color_spaces);
        }
        for dict in dicts {
            self.collect_forms(dict, &mut maps.forms, dicts, depth);
        }
        // Collect patterns last so a cell without its own /Resources can
        // inherit a snapshot of the enclosing scope instead of recursively
        // reparsing the same /Pattern dictionary.
        let base_maps = maps.clone();
        let mut patterns = BTreeMap::new();
        for dict in dicts {
            self.collect_patterns(dict, dicts, &base_maps, &mut patterns, depth);
        }
        maps.patterns = patterns;
        maps
    }

    fn collect_fonts(
        &mut self,
        dict: &Dictionary,
        out: &mut BTreeMap<Vec<u8>, (u32, FontMetrics)>,
        type3_out: &mut BTreeMap<u32, PdfType3Font>,
        depth: u8,
    ) {
        let doc = self.document;
        let font_entries = dict
            .get_deref(b"Font", doc)
            .ok()
            .and_then(|object| object.as_dict().ok())
            .cloned();
        let mut resolved = BTreeMap::new();
        crate::interp::extend_fonts(
            doc,
            dict,
            &crate::substitute::FontSearch::default(),
            &mut resolved,
        );
        for (name, font) in resolved {
            if out.contains_key(&name) {
                continue;
            }
            let id = self.next_font_id;
            self.next_font_id = self.next_font_id.saturating_add(1);
            let metrics = font_metrics(&font);
            out.insert(name.clone(), (id, metrics.clone()));
            self.fonts.push((id, metrics));
            if font.type3 {
                let font_dict = font_entries
                    .as_ref()
                    .and_then(|entries| entries.get(name.as_slice()).ok())
                    .map(|object| deref(doc, object))
                    .and_then(|object| object.as_dict().ok());
                let info = self.type3_font_info(&font, font_dict, depth);
                type3_out.insert(id, info);
            }
        }
    }

    fn type3_font_info(
        &mut self,
        font: &crate::Font,
        font_dict: Option<&Dictionary>,
        depth: u8,
    ) -> PdfType3Font {
        let mut charprocs = BTreeMap::new();
        for (code, name) in font.type3_encoding.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            if let Some(data) = font.type3_charprocs.get(name) {
                charprocs.insert(code as u32, data.as_slice().to_vec());
            }
        }
        let mut resources = None;
        let mut raw_resources = None;
        if depth < 8 {
            let doc = self.document;
            let own = font_dict.and_then(|dict| {
                dict.get_deref(b"Resources", doc)
                    .ok()
                    .and_then(|object| object.as_dict().ok())
                    .cloned()
            });
            if let Some(own) = own {
                let maps = self.build_maps(&[&own], depth + 1);
                resources = Some(maps);
                raw_resources = Some(own);
            }
        }
        PdfType3Font {
            font_matrix: font.font_matrix.map(|value| value as f32),
            charprocs,
            resources,
            raw_resources,
        }
    }

    fn collect_annotations(
        &mut self,
        document: &Document,
        page_id: ObjectId,
        page_maps: &ResourceMaps,
        page_raw: &Dictionary,
        out: &mut Vec<PdfAnnotationAppearance>,
    ) -> Result<(), String> {
        let Ok(page) = document.get_dictionary(page_id) else {
            return Ok(());
        };
        let Ok(annots_object) = page.get_deref(b"Annots", document) else {
            return Ok(());
        };
        let Ok(annots) = annots_object.as_array() else {
            return Ok(());
        };
        let need_appearances = annotation_need_appearances(document);
        let (ocg_states, hidden_ocg_names) = crate::interp::ocg_visibility(document);
        let rotation = page_rotation(document, page_id);
        for object in annots {
            let annotation = match object {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(annotation) = annotation else {
                continue;
            };
            let flags = annotation
                .get_opt(b"F")
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(0);
            // Screen visibility: Invisible, Hidden and NoView suppress the
            // annotation exactly like AnnotationVisibility::Screen.
            if flags & 0x23 != 0 {
                continue;
            }
            if annotation_hidden_by_oc(document, annotation, &ocg_states, &hidden_ocg_names) {
                continue;
            }
            let Some(rect) = annotation_rect(document, annotation) else {
                continue;
            };
            if need_appearances && annotation_has_generated_widget(document, annotation) {
                return Err(
                    "pdf annotation needs a generated appearance under /NeedAppearances"
                        .to_string(),
                );
            }
            let Some(stream) = annotation_normal_appearance_stream(document, annotation) else {
                if annotation_needs_generated_appearance(document, annotation) {
                    return Err("pdf annotation needs a generated appearance".to_string());
                }
                continue;
            };
            // Stored /AP /N appearance.  The placement bbox keeps the stream's
            // raw corner order; the form clip uses normalized min/max.
            let raw_bbox = annotation_bbox(document, stream)
                .ok_or_else(|| "pdf annotation appearance has no valid /BBox".to_string())?;
            let bbox_rect = torcular_layout::Rect::new(
                crate::to_micro(f64::from(raw_bbox[0])),
                crate::to_micro(f64::from(raw_bbox[1])),
                crate::to_micro(f64::from(raw_bbox[2])),
                crate::to_micro(f64::from(raw_bbox[3])),
            );
            let parsed_matrix = annotation_stream_matrix(document, stream);
            let matrix = parsed_matrix.unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
            let matrix_micro = crate::Matrix::new(
                f64::from(matrix[0]),
                f64::from(matrix[1]),
                f64::from(matrix[2]),
                f64::from(matrix[3]),
                f64::from(matrix[4]) * 1_000_000.0,
                f64::from(matrix[5]) * 1_000_000.0,
            );
            let transformed = transform_annotation_bbox(bbox_rect, matrix_micro);
            let rect_left = rect.left as f64 / 1_000_000.0;
            let rect_bottom = rect.bottom as f64 / 1_000_000.0;
            let rect_top = rect.top as f64 / 1_000_000.0;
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
            let mut extra = crate::Matrix::new(
                scale_x,
                0.0,
                0.0,
                scale_y,
                rect_left - transformed.left as f64 / 1_000_000.0 * scale_x,
                rect_bottom - transformed.bottom as f64 / 1_000_000.0 * scale_y,
            );
            if flags & 0x10 != 0 && rotation % 360 != 0 {
                let angle = std::f64::consts::PI / 2.0 * f64::from(rotation / 90);
                let (sin, cos) = angle.sin_cos();
                extra = extra
                    .then(crate::Matrix::translate(-rect_left, -rect_top))
                    .then(crate::Matrix::new(cos, sin, -sin, cos, 0.0, 0.0))
                    .then(crate::Matrix::translate(rect_left, rect_top));
            }
            let content = stream
                .decompressed_content()
                .map_err(|_| "pdf annotation appearance decode failed".to_string())?;
            let own_resources = stream
                .dict
                .get_deref(b"Resources", document)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .cloned();
            let (resources, raw_resources) = match own_resources {
                Some(own) => {
                    let maps = self.build_maps(&[&own], 1);
                    (maps, own)
                }
                None => (page_maps.clone(), page_raw.clone()),
            };
            let min_x = raw_bbox[0].min(raw_bbox[2]);
            let min_y = raw_bbox[1].min(raw_bbox[3]);
            let max_x = raw_bbox[0].max(raw_bbox[2]);
            let max_y = raw_bbox[1].max(raw_bbox[3]);
            let form = PdfForm {
                content,
                matrix: parsed_matrix,
                resources,
                bbox: Some([min_x, min_y, max_x, max_y]),
                raw_resources: Some(raw_resources),
            };
            out.push(PdfAnnotationAppearance {
                form,
                rect: [
                    rect.left as f32 / 1_000_000.0,
                    rect.bottom as f32 / 1_000_000.0,
                    rect.right as f32 / 1_000_000.0,
                    rect.top as f32 / 1_000_000.0,
                ],
                placement: [
                    extra.a as f32,
                    extra.b as f32,
                    extra.c as f32,
                    extra.d as f32,
                    extra.e as f32,
                    extra.f as f32,
                ],
            });
        }
        Ok(())
    }

    fn collect_color_spaces(&self, dict: &Dictionary, out: &mut BTreeMap<Vec<u8>, PdfColorSpace>) {
        let Ok(spaces) = dict
            .get_deref(b"ColorSpace", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        for (name, value) in spaces.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            if let Some(space) = resolve_color_space(self.document, value, 0) {
                out.insert(name.to_vec(), space);
            }
        }
    }

    fn collect_ext_gstates(&self, dict: &Dictionary, out: &mut BTreeMap<Vec<u8>, ExtGState>) {
        let Ok(states) = dict
            .get_deref(b"ExtGState", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        for (name, value) in states.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            out.insert(name.to_vec(), parse_ext_gstate(self.document, value));
        }
    }

    fn collect_shadings(
        &mut self,
        dict: &Dictionary,
        out: &mut BTreeMap<Vec<u8>, PdfShadingResource>,
    ) {
        let Ok(entries) = dict
            .get_deref(b"Shading", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        for (name, value) in entries.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            out.insert(name.to_vec(), self.shading_resource(value));
        }
    }

    fn collect_patterns(
        &mut self,
        dict: &Dictionary,
        parent_dicts: &[&Dictionary],
        base_maps: &ResourceMaps,
        out: &mut BTreeMap<Vec<u8>, PdfPatternResource>,
        depth: u8,
    ) {
        let Ok(entries) = dict
            .get_deref(b"Pattern", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        for (name, value) in entries.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            out.insert(
                name.to_vec(),
                self.pattern_resource(value, parent_dicts, base_maps, depth),
            );
        }
    }

    fn shading_resource(&mut self, object: &Object) -> PdfShadingResource {
        let object = deref(self.document, object);
        let (dict, stream) = match object {
            Object::Dictionary(dict) => (dict, None),
            Object::Stream(stream) => (&stream.dict, Some(stream)),
            _ => {
                return PdfShadingResource::Unsupported(
                    "pdf shading resource is not a dictionary or stream".to_string(),
                )
            }
        };
        let shading_type = dict
            .get_deref(b"ShadingType", self.document)
            .ok()
            .and_then(|value| value.as_i64().ok());
        let Some(shading_type) = shading_type else {
            return PdfShadingResource::Unsupported("pdf shading has no ShadingType".to_string());
        };
        if !(1..=7).contains(&shading_type) {
            return PdfShadingResource::Unsupported(format!(
                "pdf shading type {shading_type} is not supported"
            ));
        }
        let Some(data) = crate::interp::parse_shading(self.document, dict, stream) else {
            let reason = match shading_type {
                1 => "pdf sampled shading (ShadingType 1) could not be parsed".to_string(),
                4..=7 => {
                    format!("pdf mesh shading (ShadingType {shading_type}) could not be parsed")
                }
                _ => "pdf shading dictionary could not be parsed".to_string(),
            };
            return PdfShadingResource::Unsupported(reason);
        };
        let sampled_domain = if shading_type == 1 {
            let values = dict
                .get_opt(b"Domain")
                .and_then(|object| crate::interp::numeric_array(self.document, object))
                .unwrap_or_else(|| vec![0.0, 1.0, 0.0, 1.0]);
            (values.len() >= 4).then(|| [values[0], values[2], values[1], values[3]])
        } else {
            None
        };
        let Some(shading) = vm_shading_from_data(&data, sampled_domain) else {
            return PdfShadingResource::Unsupported(
                "pdf shading raster is invalid or too large".to_string(),
            );
        };
        let id = self.next_shading_id;
        self.next_shading_id = self.next_shading_id.saturating_add(1);
        PdfShadingResource::Supported(PdfShadingDef { id, shading })
    }

    fn pattern_resource(
        &mut self,
        value: &Object,
        parent_dicts: &[&Dictionary],
        base_maps: &ResourceMaps,
        depth: u8,
    ) -> PdfPatternResource {
        let object_id = value.as_reference().ok();
        let object = deref(self.document, value);
        let (dict, stream) = match object {
            Object::Dictionary(dict) => (dict, None),
            Object::Stream(stream) => (&stream.dict, Some(stream)),
            _ => {
                return PdfPatternResource::Unsupported(
                    "pdf pattern resource is not a dictionary or stream".to_string(),
                )
            }
        };
        let pattern_type = dict
            .get_deref(b"PatternType", self.document)
            .ok()
            .and_then(|value| value.as_i64().ok());
        match pattern_type {
            Some(1) => {
                let Some(stream) = stream else {
                    return PdfPatternResource::Unsupported(
                        "pdf tiling pattern (PatternType 1) is not a stream".to_string(),
                    );
                };
                self.tiling_pattern_resource(object_id, stream, parent_dicts, base_maps, depth)
            }
            Some(2) => {
                let Ok(shading_object) = dict.get_deref(b"Shading", self.document) else {
                    return PdfPatternResource::Unsupported(
                        "pdf shading pattern has no Shading".to_string(),
                    );
                };
                let shading = match self.shading_resource(shading_object) {
                    PdfShadingResource::Supported(shading) => shading,
                    PdfShadingResource::Unsupported(reason) => {
                        return PdfPatternResource::Unsupported(reason)
                    }
                };
                let matrix = dict
                    .get_deref(b"Matrix", self.document)
                    .ok()
                    .and_then(|object| matrix_values(self.document, object))
                    .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                PdfPatternResource::Shading(PdfShadingPattern { shading, matrix })
            }
            Some(other) => {
                PdfPatternResource::Unsupported(format!("pdf pattern type {other} is not lowered"))
            }
            None => PdfPatternResource::Unsupported("pdf pattern has no PatternType".to_string()),
        }
    }

    fn collect_images(
        &mut self,
        dict: &Dictionary,
        out: &mut BTreeMap<Vec<u8>, u32>,
        color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
    ) {
        let Ok(xobjects) = dict
            .get_deref(b"XObject", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        let mut defaults = DefaultColorSpaces::default();
        parse_default_color_spaces(self.document, dict, &mut defaults);
        for (name, value) in xobjects.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            let Some(stream) = stream_for(self.document, value) else {
                continue;
            };
            if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image") {
                continue;
            }
            let object_id = value.as_reference().ok();
            if let Some(id) = object_id {
                if let Some((_, existing)) = self.seen_images.iter().find(|(seen, _)| *seen == id) {
                    out.insert(name.to_vec(), *existing);
                    continue;
                }
            }
            if let Some(image) = self.xobject_image(dict, stream, &defaults, color_spaces) {
                let id = self.next_image_id;
                self.next_image_id = self.next_image_id.saturating_add(1);
                if let Some(object_id) = object_id {
                    self.seen_images.push((object_id, id));
                }
                out.insert(name.to_vec(), id);
                self.images.push((id, image));
            }
        }
    }

    fn xobject_image(
        &self,
        resource: &Dictionary,
        stream: &torcular_syntax::lopdf::Stream,
        defaults: &DefaultColorSpaces,
        color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
    ) -> Option<ImageSpec> {
        if let Some(rasterizer) = self.rasterizer {
            if let Some((image, _note)) =
                image_xobject_data(self.document, resource, stream, defaults)
            {
                if let Some((width, height, rgba)) = rasterizer.decode(&image, 0, Bpc::Off) {
                    let expected = (width as usize)
                        .checked_mul(height as usize)
                        .and_then(|pixels| pixels.checked_mul(4));
                    if width > 0 && height > 0 && expected == Some(rgba.len()) {
                        return Some(ImageSpec {
                            width,
                            height,
                            components: 4,
                            filter: ImageFilter::Raw,
                            data: rgba,
                        });
                    }
                }
            }
        }
        image_spec(self.document, stream, color_spaces)
    }

    fn collect_forms(
        &mut self,
        dict: &Dictionary,
        out: &mut BTreeMap<Vec<u8>, PdfForm>,
        parent_dicts: &[&Dictionary],
        depth: u8,
    ) {
        if depth >= 8 {
            return;
        }
        let Ok(xobjects) = dict
            .get_deref(b"XObject", self.document)
            .and_then(Object::as_dict)
        else {
            return;
        };
        for (name, value) in xobjects.iter() {
            if out.contains_key(name.as_slice()) {
                continue;
            }
            let Some(stream) = stream_for(self.document, value) else {
                continue;
            };
            if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Form") {
                continue;
            }
            let object_id = value.as_reference().ok();
            if let Some(id) = object_id {
                if self.visiting.contains(&id) {
                    continue;
                }
            }
            let Ok(content) = stream.decompressed_content() else {
                continue;
            };
            let matrix = matrix_from_stream(stream);
            let bbox = bbox_from_stream(stream);
            let mut child_dicts: Vec<&Dictionary> = Vec::new();
            if let Ok(resources) = stream.dict.get_deref(b"Resources", self.document) {
                if let Ok(resource_dict) = resources.as_dict() {
                    child_dicts.push(resource_dict);
                }
            }
            if child_dicts.is_empty() {
                child_dicts = parent_dicts.to_vec();
            }
            let raw_resources = merge_resource_dicts(&child_dicts);
            if let Some(id) = object_id {
                self.visiting.push(id);
            }
            let resources = self.build_maps(&child_dicts, depth + 1);
            if object_id.is_some() {
                self.visiting.pop();
            }
            out.insert(
                name.to_vec(),
                PdfForm {
                    content,
                    matrix,
                    resources,
                    bbox,
                    raw_resources: Some(raw_resources),
                },
            );
        }
    }
}

fn stream_for<'a>(
    document: &'a Document,
    object: &'a Object,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    match deref(document, object) {
        Object::Stream(stream) => Some(stream),
        _ => None,
    }
}

fn matrix_from_stream(stream: &torcular_syntax::lopdf::Stream) -> Option<[f32; 6]> {
    let values = stream.dict.get(b"Matrix").ok()?.as_array().ok()?;
    if values.len() != 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (slot, value) in matrix.iter_mut().zip(values.iter()) {
        *slot = number("Matrix", value).ok()?;
    }
    Some(matrix)
}

fn bbox_from_stream(stream: &torcular_syntax::lopdf::Stream) -> Option<[f32; 4]> {
    let values = stream.dict.get(b"BBox").ok()?.as_array().ok()?;
    if values.len() != 4 {
        return None;
    }
    let mut bbox = [0.0f32; 4];
    for (slot, value) in bbox.iter_mut().zip(values.iter()) {
        *slot = number("BBox", value).ok()?;
    }
    Some(bbox)
}
