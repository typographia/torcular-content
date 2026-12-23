//! PDF resource resolution for the content-stream lowering.
//!
//! Resolves `/ColorSpace`, `/ExtGState`, `/Font`, `/XObject` (images and
//! forms) and `/Resources` inheritance once per page so the lowered
//! PostScript source can address concrete colour operators, graphics-state
//! operators and inlined form content.  Unsupported resource kinds (missing
//! device fallbacks, patterns, etc.) resolve to `None` and make lowering
//! reject the page, leaving it to the legacy interpreter.

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{Dictionary, Object};
use torcular_syntax::{Document, ObjectId};

use super::{FontMetrics, ImageFilter, ImageSpec};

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
/// model; ICC/Cal/Separation spaces degrade to the nearest device model, and
/// `/Indexed` spaces keep their lookup table so `sc`/`scn` can resolve to
/// concrete base components at lowering time.
#[derive(Clone, Debug, PartialEq)]
pub enum PdfColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Indexed {
        base: Box<PdfColorSpace>,
        hival: u32,
        lookup: Vec<u8>,
    },
}

impl PdfColorSpace {
    /// Resolves a PDF colour-space name directly (device or well-known
    /// compatibility name).
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"DeviceGray" | b"G" | b"CalGray" => Some(Self::Gray),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(Self::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(Self::Cmyk),
            _ => None,
        }
    }

    /// Number of operands taken by `sc`/`scn` for this space.  An `Indexed`
    /// space always takes a single index operand.
    #[must_use]
    pub fn components(&self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
            Self::Indexed { .. } => 1,
        }
    }

    /// Resolves `sc`/`scn` operands to a concrete device space and component
    /// values in `0..=1`.  `Indexed` spaces are expanded through their lookup
    /// table; the returned space is never `Indexed`.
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
                if matches!(**base, Self::Indexed { .. }) {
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
                Ok(((**base).clone(), values))
            }
        }
    }
}

/// Resolves a colour-space object (name, array or stream) to a device space.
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
            let first = items.first().and_then(name_bytes)?;
            match first.as_slice() {
                b"DeviceGray" | b"G" | b"CalGray" => Some(PdfColorSpace::Gray),
                b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(PdfColorSpace::Rgb),
                b"DeviceCMYK" | b"CMYK" => Some(PdfColorSpace::Cmyk),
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
                b"Indexed" | b"I" => {
                    let base = resolve_color_space(document, items.get(1)?, depth + 1)?;
                    if matches!(base, PdfColorSpace::Indexed { .. }) {
                        return None;
                    }
                    let hival = items
                        .get(2)
                        .and_then(|value| deref(document, value).as_i64().ok())
                        .and_then(|value| u32::try_from(value).ok())?;
                    let lookup = match deref(document, items.get(3)?) {
                        Object::String(bytes, _) => bytes.as_slice().to_vec(),
                        Object::Stream(stream) => stream.decompressed_content().ok()?,
                        _ => return None,
                    };
                    Some(PdfColorSpace::Indexed {
                        base: Box::new(base),
                        hival,
                        lookup,
                    })
                }
                b"Separation" => Some(PdfColorSpace::Gray),
                b"DeviceN" => Some(PdfColorSpace::Gray),
                b"Pattern" => None,
                _ => None,
            }
        }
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
    state.overprint = boolean(b"OP").or_else(|| boolean(b"op"));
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

/// The resource dictionary categories needed by the lowering.
#[derive(Clone, Debug, Default)]
pub struct ResourceMaps {
    pub fonts: BTreeMap<Vec<u8>, (u32, FontMetrics)>,
    pub images: BTreeMap<Vec<u8>, u32>,
    pub color_spaces: BTreeMap<Vec<u8>, PdfColorSpace>,
    pub ext_gstates: BTreeMap<Vec<u8>, ExtGState>,
    pub forms: BTreeMap<Vec<u8>, PdfForm>,
}

/// A PDF Form XObject ready for inlining by the lowering.
#[derive(Clone, Debug)]
pub struct PdfForm {
    pub content: Vec<u8>,
    pub matrix: Option<[f32; 6]>,
    pub resources: ResourceMaps,
    pub bbox: Option<[f32; 4]>,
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
}

/// Builds the page-level resource maps, collecting font/image tables with
/// process-unique numeric IDs.
pub fn build_page_resources(
    document: &Document,
    page_id: ObjectId,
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
        next_font_id: fonts.len() as u32 + 1,
        next_image_id: 1,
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
    maps.forms = built.forms;
    (maps, builder.fonts, builder.images)
}

fn font_metrics(font: &crate::Font) -> FontMetrics {
    let mut widths = Vec::with_capacity(256);
    for code in 0..256u32 {
        widths.push((font.width(code) * font.font_matrix_a) as f32);
    }
    FontMetrics::new(widths, 0.0)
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

struct Builder<'a> {
    document: &'a Document,
    next_font_id: u32,
    next_image_id: u32,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    visiting: Vec<ObjectId>,
    seen_images: Vec<(ObjectId, u32)>,
}

impl<'a> Builder<'a> {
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
            self.collect_images(dict, &mut maps.images);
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

    fn collect_images(&mut self, dict: &Dictionary, out: &mut BTreeMap<Vec<u8>, u32>) {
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
            if let Some(image) = image_spec(stream) {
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

fn image_components(color_space: Option<&Object>) -> Option<u8> {
    match color_space {
        Some(Object::Name(name)) => match name.as_slice() {
            b"DeviceGray" | b"G" => Some(1),
            b"DeviceRGB" | b"RGB" => Some(3),
            b"DeviceCMYK" | b"CMYK" => Some(4),
            _ => None,
        },
        _ => None,
    }
}

fn image_spec(stream: &torcular_syntax::lopdf::Stream) -> Option<ImageSpec> {
    let width = stream.dict.get(b"Width").and_then(Object::as_i64).ok()?;
    let height = stream.dict.get(b"Height").and_then(Object::as_i64).ok()?;
    let bits = stream
        .dict
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8);
    let components = image_components(stream.dict.get(b"ColorSpace").ok())?;
    if bits != 8 {
        return None;
    }
    let filters = stream.filters().unwrap_or_default();
    let filter = if filters.iter().any(|name| *name == b"DCTDecode") {
        ImageFilter::Dct
    } else if filters.iter().any(|name| *name == b"JPXDecode") {
        ImageFilter::Jpx
    } else if filters.iter().any(|name| *name == b"CCITTFaxDecode") {
        ImageFilter::Ccitt
    } else if filters.iter().any(|name| *name == b"JBIG2Decode") {
        ImageFilter::Jbig2
    } else {
        ImageFilter::Raw
    };
    let data = if filter == ImageFilter::Raw {
        stream.decompressed_content().ok()?
    } else {
        stream.decompressed_before_image_filter().ok()?
    };
    if filter == ImageFilter::Raw {
        let expected = width
            .saturating_mul(height)
            .saturating_mul(i64::from(components));
        if expected <= 0 || data.len() < expected as usize {
            return None;
        }
    }
    Some(ImageSpec {
        width: width as u32,
        height: height as u32,
        components,
        filter,
        data,
    })
}
