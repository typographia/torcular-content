//! PDF resource resolution for the content-stream lowering.
//!
//! Resolves `/ColorSpace`, `/ExtGState`, `/Font`, `/XObject` (images and
//! forms) and `/Resources` inheritance once per page so the lowered
//! PostScript source can address concrete colour operators, graphics-state
//! operators and inlined form content.  Unsupported resource kinds (missing
//! device fallbacks, patterns, etc.) resolve to `None` and make lowering
//! reject the page, leaving it to the legacy interpreter.

use std::collections::BTreeMap;
use std::sync::Arc;

use torcular_display::{Bpc, ImageRasterizer, ShadingData, ShadingKind};
use torcular_syntax::lopdf::{Dictionary, Object};
use torcular_syntax::{Document, ObjectId};

use super::{
    CodespaceRange, FontMetrics, ImageFilter, ImageSpec, VmShading, VmShadingKind,
    SHADING_RASTER_MAX_PIXELS,
};
use crate::interp::{
    image_xobject_data, parse_default_color_spaces, DefaultColorSpaces, ShadingFunction,
};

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
        tint: Option<Arc<ShadingFunction>>,
    },
    DeviceN {
        count: usize,
        alternate: Box<PdfColorSpace>,
        tint: Option<Arc<ShadingFunction>>,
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
            tint: tint.clone().map(Arc::new),
        },
        crate::interp::PdfColorSpace::DeviceN {
            count,
            alternate,
            tint,
        } => PdfColorSpace::DeviceN {
            count: *count,
            alternate: Box::new(from_interp_space(alternate)?),
            tint: tint.clone().map(Arc::new),
        },
    })
}

/// Parses a FunctionType 2 (exponential interpolation) dictionary without a
/// document, which is what inline images can carry.
fn parse_inline_exponential_function(object: &Object) -> Option<Arc<ShadingFunction>> {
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
    Some(Arc::new(ShadingFunction::Exponential { c0, c1, n }))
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

#[derive(Clone, Debug)]
pub enum PdfPatternResource {
    Shading(PdfShadingPattern),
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

fn build_page_resources_inner(
    document: &Document,
    page_id: ObjectId,
    rasterizer: Option<&dyn ImageRasterizer>,
) -> (ResourceMaps, Vec<(u32, FontMetrics)>, Vec<(u32, ImageSpec)>) {
    let page_fonts = crate::interp::page_fonts(document, page_id);
    let mut maps = ResourceMaps::default();
    let mut fonts = Vec::new();
    for (index, (name, font)) in page_fonts.iter().enumerate() {
        let id = index as u32 + 1;
        let metrics = font_metrics(font);
        maps.fonts.insert(name.clone(), (id, metrics.clone()));
        fonts.push((id, metrics));
    }
    let mut builder = Builder {
        document,
        rasterizer,
        next_font_id: fonts.len() as u32 + 1,
        next_image_id: 1,
        next_shading_id: 1,
        fonts,
        images: Vec::new(),
        visiting: Vec::new(),
        seen_images: Vec::new(),
    };
    let dicts = page_resource_dicts(document, page_id);
    let built = builder.build_maps(&dicts, 0);
    maps.images = built.images;
    maps.color_spaces = built.color_spaces;
    maps.ext_gstates = built.ext_gstates;
    maps.shadings = built.shadings;
    maps.patterns = built.patterns;
    maps.forms = built.forms;
    (maps, builder.fonts, builder.images)
}

fn font_metrics(font: &crate::Font) -> FontMetrics {
    let vertical = font.vertical && font.composite;
    // Shift-JIS/GBK-style CMaps use mixed one/two-byte source codes; fixed
    // Identity/other CID fonts use two-byte codes.  Embedded CMap streams use
    // their codespace ranges when every code fits the exact ShowText f32
    // argument range; four-byte ranges keep the legacy one-byte fallback.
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
    if vertical {
        metrics.default_horizontal_width = (default_horizontal_raw * font.font_matrix_a) as f32;
        metrics.default_vertical_origin_y = (font.default_vertical_origin_y / 1000.0) as f32;
    }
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
                }
            } else {
                let width = (font.width(code) * font.font_matrix_a) as f32;
                if width.to_bits() != default_width.to_bits() {
                    width_overrides.push((code, width));
                }
            }
        }
    }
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
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    visiting: Vec<ObjectId>,
    seen_images: Vec<(ObjectId, u32)>,
}

impl<'a, 'r> Builder<'a, 'r> {
    fn build_maps(&mut self, dicts: &[&Dictionary], depth: u8) -> ResourceMaps {
        let mut maps = ResourceMaps::default();
        if depth > 8 {
            return maps;
        }
        for dict in dicts {
            if depth > 0 {
                self.collect_fonts(dict, &mut maps.fonts);
            }
            self.collect_color_spaces(dict, &mut maps.color_spaces);
            self.collect_ext_gstates(dict, &mut maps.ext_gstates);
            self.collect_shadings(dict, &mut maps.shadings);
            self.collect_patterns(dict, &mut maps.patterns);
        }
        for dict in dicts {
            let color_spaces = &maps.color_spaces;
            self.collect_images(dict, &mut maps.images, color_spaces);
        }
        for dict in dicts {
            self.collect_forms(dict, &mut maps.forms, dicts, depth);
        }
        maps
    }

    fn collect_fonts(
        &mut self,
        dict: &Dictionary,
        out: &mut BTreeMap<Vec<u8>, (u32, FontMetrics)>,
    ) {
        let mut resolved = BTreeMap::new();
        crate::interp::extend_fonts(
            self.document,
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
            out.insert(name, (id, metrics.clone()));
            self.fonts.push((id, metrics));
        }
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
        out: &mut BTreeMap<Vec<u8>, PdfPatternResource>,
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
            out.insert(name.to_vec(), self.pattern_resource(value));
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

    fn pattern_resource(&mut self, object: &Object) -> PdfPatternResource {
        let object = deref(self.document, object);
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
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
            Some(1) => PdfPatternResource::Unsupported(
                "pdf tiling pattern (PatternType 1) is not lowered".to_string(),
            ),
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

fn device_components(space: &PdfColorSpace) -> Option<u8> {
    match space {
        PdfColorSpace::Gray => Some(1),
        PdfColorSpace::Rgb => Some(3),
        PdfColorSpace::Cmyk => Some(4),
        _ => None,
    }
}

fn image_filter_from_names(names: &[&[u8]]) -> ImageFilter {
    if names.iter().any(|name| *name == b"DCTDecode") {
        ImageFilter::Dct
    } else if names.iter().any(|name| *name == b"JPXDecode") {
        ImageFilter::Jpx
    } else if names.iter().any(|name| *name == b"CCITTFaxDecode") {
        ImageFilter::Ccitt
    } else if names.iter().any(|name| *name == b"JBIG2Decode") {
        ImageFilter::Jbig2
    } else {
        ImageFilter::Raw
    }
}

fn image_space(
    document: &Document,
    object: &Object,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Option<PdfColorSpace> {
    match deref(document, object) {
        Object::Name(name) => color_spaces
            .get(name.as_slice())
            .cloned()
            .or_else(|| PdfColorSpace::from_name(name.as_slice()))
            .or_else(|| resolve_color_space(document, object, 0)),
        _ => resolve_color_space(document, object, 0),
    }
}

fn convert_raw_samples(
    width: i64,
    height: i64,
    space: &PdfColorSpace,
    data: Vec<u8>,
    context: &str,
) -> Result<ImageSpec, String> {
    let source_components = space.components();
    let expected = width
        .saturating_mul(height)
        .saturating_mul(source_components as i64);
    if width <= 0 || height <= 0 || expected <= 0 || data.len() < expected as usize {
        return Err(format!(
            "pdf {context} data is {} bytes, expected {expected}",
            data.len()
        ));
    }
    if let Some(components) = device_components(space) {
        return Ok(ImageSpec {
            width: width as u32,
            height: height as u32,
            components,
            filter: ImageFilter::Raw,
            data,
        });
    }
    let pixels = (width as usize).saturating_mul(height as usize);
    let mut converted = Vec::with_capacity(pixels.saturating_mul(4));
    let mut output_components: Option<usize> = None;
    let indexed = matches!(
        space,
        PdfColorSpace::Indexed { .. } | PdfColorSpace::IndexedPalette { .. }
    );
    for pixel in 0..pixels {
        let offset = pixel * source_components;
        let raw = &data[offset..offset + source_components];
        let values: Vec<f32> = if indexed {
            vec![f32::from(raw[0])]
        } else if matches!(space, PdfColorSpace::Lab) {
            vec![
                f32::from(raw[0]) / 255.0 * 100.0,
                f32::from(raw[1]) - 128.0,
                f32::from(raw[2]) - 128.0,
            ]
        } else {
            raw.iter().map(|byte| f32::from(*byte) / 255.0).collect()
        };
        let (base, components) = space
            .resolve(&values)
            .map_err(|error| colour_conversion_error(context, error))?;
        let Some(count) = device_components(&base) else {
            return Err(format!(
                "pdf {context} colour space does not reduce to a device space"
            ));
        };
        if let Some(existing) = output_components {
            if existing != count as usize {
                return Err(format!(
                    "pdf {context} colour conversion has inconsistent arity"
                ));
            }
        } else {
            output_components = Some(count as usize);
        }
        for value in components.iter().take(count as usize) {
            converted.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    Ok(ImageSpec {
        width: width as u32,
        height: height as u32,
        components: output_components.unwrap_or(1) as u8,
        filter: ImageFilter::Raw,
        data: converted,
    })
}

#[cold]
fn colour_conversion_error(context: &str, error: String) -> String {
    format!("pdf {context} colour conversion: {error}")
}

fn image_spec(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    color_spaces: &BTreeMap<Vec<u8>, PdfColorSpace>,
) -> Option<ImageSpec> {
    let width = stream.dict.get(b"Width").and_then(Object::as_i64).ok()?;
    let height = stream.dict.get(b"Height").and_then(Object::as_i64).ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let bits = stream
        .dict
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8);
    if bits != 8 {
        return None;
    }
    let color_space = stream
        .dict
        .get(b"ColorSpace")
        .or_else(|_| stream.dict.get(b"CS"))
        .ok()?;
    let space = image_space(document, color_space, color_spaces)?;
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if filter != ImageFilter::Raw {
        let components = device_components(&space)?;
        let data = stream.decompressed_before_image_filter().ok()?;
        return Some(ImageSpec {
            width: width as u32,
            height: height as u32,
            components,
            filter,
            data,
        });
    }
    let data = stream.decompressed_content().ok()?;
    convert_raw_samples(width, height, &space, data, "image XObject").ok()
}

/// Decodes one inline image's stream (created by the reader from a `BI`/`ID`/
/// `EI` sequence) into an [`ImageSpec`].  Device colour spaces keep their raw
/// samples; non-device spaces (Indexed/Lab/Separation/DeviceN) are converted
/// to device components per pixel for raw/Flate payloads.  DCT/JPX/CCITT/
/// JBIG2 payloads are passed through untouched and require a device colour
/// space.  Image masks and non-8-bit samples reject.
pub fn inline_image_spec(
    stream: &torcular_syntax::lopdf::Stream,
    lookup: &dyn Fn(&[u8]) -> Option<PdfColorSpace>,
) -> Result<ImageSpec, String> {
    let dict = &stream.dict;
    if matches!(dict.get(b"ImageMask").ok(), Some(Object::Boolean(true))) {
        return Err("pdf inline image mask is not lowered".to_string());
    }
    let width = dict
        .get(b"Width")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .ok_or_else(|| "pdf inline image has no Width".to_string())?;
    let height = dict
        .get(b"Height")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .ok_or_else(|| "pdf inline image has no Height".to_string())?;
    let bits = dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(8);
    if bits != 8 {
        return Err(format!(
            "pdf inline image {width}x{height} uses {bits} bits per component"
        ));
    }
    let color_space = dict
        .get(b"ColorSpace")
        .or_else(|_| dict.get(b"CS"))
        .map_err(|_| "pdf inline image has no ColorSpace".to_string())?;
    let space = resolve_inline_color_space(color_space, lookup)
        .ok_or_else(|| "pdf inline image colour space is not resolved".to_string())?;
    let filter = image_filter_from_names(&stream.filters().unwrap_or_default());
    if filter != ImageFilter::Raw {
        let components = device_components(&space).ok_or_else(|| {
            "pdf inline image with an image filter needs a device colour space".to_string()
        })?;
        let data = stream
            .decompressed_before_image_filter()
            .map_err(|error| format!("pdf inline image decode: {error}"))?;
        return Ok(ImageSpec {
            width: width as u32,
            height: height as u32,
            components,
            filter,
            data,
        });
    }
    let data = stream
        .decompressed_content()
        .map_err(|error| format!("pdf inline image decode: {error}"))?;
    convert_raw_samples(width, height, &space, data, "inline image")
}

/// Decodes one inline image stream (`BI`/`ID`/`EI`) through a host
/// rasterizer into a straight-RGBA [`ImageSpec`].  This covers terminal
/// codecs, image masks, non-8-bit samples and non-device colour spaces that
/// the content-side inline converter cannot handle.  `None` means the caller
/// should use the existing inline path instead.
pub fn rasterizer_inline_image(
    document: &Document,
    resources: &Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
    rasterizer: &dyn ImageRasterizer,
) -> Option<ImageSpec> {
    let mut defaults = DefaultColorSpaces::default();
    parse_default_color_spaces(document, resources, &mut defaults);
    let (image, _note) = image_xobject_data(document, resources, stream, &defaults)?;
    let (width, height, rgba) = rasterizer.decode(&image, 0, Bpc::Off)?;
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))?;
    if rgba.len() != expected {
        return None;
    }
    Some(ImageSpec {
        width,
        height,
        components: 4,
        filter: ImageFilter::Raw,
        data: rgba,
    })
}
