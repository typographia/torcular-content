//! Narrow PDF content-stream lowering to the shared PostScript VM.
//!
//! This is the Phase-3 slice: path construction/painting, graphics-state
//! stack, line state, dash, matrix concatenation, device colours and simple
//! (one-byte) text with host-supplied glyph metrics.  Text uses the VM's
//! `setfontid`/`setfontsize`/`show` operators and its `ShowText` host command.
//! Resource colour spaces/ExtGState, images, XObjects, forms, CID fonts and
//! font files are deliberately rejected so the caller keeps the legacy
//! interpreter for those pages.

use std::fmt::Write;
use std::sync::Arc;

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::Object;

use torcular_syntax::{Document, ObjectId};

use crate::ps_ir::PsProgram;
use crate::ps_vm::{
    compile_program, parse_ps_program, ContextRegisters, FontMetrics, ImageFilter, ImageSpec,
    PageContent, VmMode,
};

fn operand_number(operator: &str, operand: &Object) -> Result<f32, String> {
    match operand {
        Object::Integer(value) => Ok(*value as f32),
        Object::Real(value) => Ok(*value),
        other => Err(format!(
            "pdf operator {operator:?} expects numbers, got {other:?}"
        )),
    }
}

fn numbers(operator: &str, operands: &[Object]) -> Result<Vec<f32>, String> {
    operands
        .iter()
        .map(|operand| operand_number(operator, operand))
        .collect()
}

fn exact(operator: &str, operands: &[Object], count: usize) -> Result<Vec<f32>, String> {
    if operands.len() != count {
        return Err(format!(
            "pdf operator {operator:?} expects {count} operands, got {}",
            operands.len()
        ));
    }
    numbers(operator, operands)
}

fn write_numbers(out: &mut String, values: &[f32]) {
    for value in values {
        let _ = write!(out, "{value} ");
    }
}

fn operand_string(operator: &str, operand: &Object) -> Result<Vec<u8>, String> {
    match operand {
        Object::String(value, _) => Ok(value.as_slice().to_vec()),
        other => Err(format!(
            "pdf operator {operator:?} expects a string, got {other:?}"
        )),
    }
}

fn ps_string(bytes: &[u8], out: &mut String) {
    out.push('(');
    for byte in bytes {
        match *byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(*byte));
            }
            0x20..=0x7e => out.push(char::from(*byte)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out.push(')');
}

struct TextState {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
    line_a: f32,
    line_b: f32,
    line_c: f32,
    line_d: f32,
    line_e: f32,
    line_f: f32,
    leading: f32,
    size: f32,
    scale: f32,
    char_spacing: f32,
    word_spacing: f32,
    font: Option<(u32, FontMetrics)>,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
            line_a: 1.0,
            line_b: 0.0,
            line_c: 0.0,
            line_d: 1.0,
            line_e: 0.0,
            line_f: 0.0,
            leading: 0.0,
            size: 1.0,
            scale: 100.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            font: None,
        }
    }
}

impl TextState {
    fn set_matrix(&mut self, values: &[f32]) {
        self.a = values[0];
        self.b = values[1];
        self.c = values[2];
        self.d = values[3];
        self.e = values[4];
        self.f = values[5];
        self.line_a = values[0];
        self.line_b = values[1];
        self.line_c = values[2];
        self.line_d = values[3];
        self.line_e = values[4];
        self.line_f = values[5];
    }

    fn write_matrix(&self, out: &mut String) {
        write_numbers(out, &[self.a, self.b, self.c, self.d, self.e, self.f]);
        out.push_str("settextmatrix\n");
    }

    fn translate(&mut self, tx: f32, ty: f32) {
        let e = tx * self.line_a + ty * self.line_c + self.line_e;
        let f = tx * self.line_b + ty * self.line_d + self.line_f;
        self.line_e = e;
        self.line_f = f;
        self.e = e;
        self.f = f;
        self.a = self.line_a;
        self.b = self.line_b;
        self.c = self.line_c;
        self.d = self.line_d;
    }

    fn advance(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some((_, metrics)) = &self.font else {
            return Err("pdf text uses show before a resolved Tf".to_string());
        };
        for byte in bytes {
            let width = metrics.width(u16::from(*byte));
            let word = if *byte == b' ' {
                self.word_spacing
            } else {
                0.0
            };
            let advance = (width * self.size + self.char_spacing + word) * self.scale / 100.0;
            self.e += advance * self.a;
            self.f += advance * self.b;
        }
        Ok(())
    }

    fn show(&mut self, bytes: &[u8], out: &mut String) -> Result<(), String> {
        if self.font.is_none() {
            return Err("pdf text uses show before a resolved Tf".to_string());
        }
        self.write_matrix(out);
        ps_string(bytes, out);
        out.push_str(" show\n");
        self.advance(bytes)
    }

    fn show_adjusted(
        &mut self,
        bytes: &[u8],
        adjustment: f32,
        out: &mut String,
    ) -> Result<(), String> {
        self.show(bytes, out)?;
        let tx = -adjustment / 1000.0 * self.size * self.scale / 100.0;
        self.e += tx * self.a;
        self.f += tx * self.b;
        Ok(())
    }
}

fn font_name(operand: &Object, operator: &str) -> Result<String, String> {
    match operand {
        Object::Name(name) => std::str::from_utf8(name)
            .map(str::to_string)
            .map_err(|_| format!("pdf operator {operator:?} has a non-UTF-8 font name")),
        other => Err(format!(
            "pdf operator {operator:?} expects a font name, got {other:?}"
        )),
    }
}

fn lower_text_operation<F>(
    operation: &Operation,
    state: &mut TextState,
    fonts: &mut Vec<(u32, FontMetrics)>,
    font_for: &F,
    out: &mut String,
) -> Result<bool, String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
{
    let operator = operation.operator.as_ref();
    match operator {
        "BT" => {
            exact(operator, &operation.operands, 0)?;
            *state = TextState::default();
            state.write_matrix(out);
        }
        "ET" => {
            exact(operator, &operation.operands, 0)?;
        }
        "Tf" => {
            let [name, size] = operation.operands.as_slice() else {
                return Err("pdf operator \"Tf\" expects name size".to_string());
            };
            let name = font_name(name, operator)?;
            let size = operand_number(operator, size)?.max(0.0);
            let (id, metrics) = font_for(&name)
                .ok_or_else(|| format!("pdf font resource {name:?} is not resolved"))?;
            if !fonts.iter().any(|(candidate, _)| *candidate == id) {
                fonts.push((id, metrics.clone()));
            }
            state.size = size;
            state.font = Some((id, metrics));
            write_numbers(out, &[id as f32, size]);
            out.push_str("setfontsize setfontid\n");
        }
        "Tc" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.char_spacing = value;
            write_numbers(out, &[value]);
            out.push_str("setcharspacing\n");
        }
        "Tw" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.word_spacing = value;
            write_numbers(out, &[value]);
            out.push_str("setwordspacing\n");
        }
        "Tz" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.scale = value;
            write_numbers(out, &[value]);
            out.push_str("sethorizontalscale\n");
        }
        "TL" => {
            state.leading = exact(operator, &operation.operands, 1)?[0];
        }
        "Tm" => {
            let values = exact(operator, &operation.operands, 6)?;
            state.set_matrix(&values);
            state.write_matrix(out);
        }
        "Td" => {
            let values = exact(operator, &operation.operands, 2)?;
            state.translate(values[0], values[1]);
            state.write_matrix(out);
        }
        "TD" => {
            let values = exact(operator, &operation.operands, 2)?;
            state.leading = -values[1];
            state.translate(values[0], values[1]);
            state.write_matrix(out);
        }
        "T*" => {
            exact(operator, &operation.operands, 0)?;
            let leading = state.leading;
            state.translate(0.0, -leading);
            state.write_matrix(out);
        }
        "Tj" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"Tj\" expects one string".to_string());
            };
            let bytes = operand_string(operator, value)?;
            state.show(&bytes, out)?;
        }
        "TJ" => {
            let [Object::Array(items)] = operation.operands.as_slice() else {
                return Err("pdf operator \"TJ\" expects an array".to_string());
            };
            for item in items {
                match item {
                    Object::String(value, _) => {
                        let bytes = value.as_slice();
                        state.show(bytes, out)?;
                    }
                    Object::Integer(_) | Object::Real(_) => {
                        let adjustment = operand_number(operator, item)?;
                        let tx = -adjustment / 1000.0 * state.size * state.scale / 100.0;
                        state.e += tx * state.a;
                        state.f += tx * state.b;
                    }
                    other => {
                        return Err(format!(
                            "pdf operator \"TJ\" has unsupported array item {other:?}"
                        ))
                    }
                }
            }
        }
        "'" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"'\" expects one string".to_string());
            };
            let leading = state.leading;
            state.translate(0.0, -leading);
            let bytes = operand_string(operator, value)?;
            state.show(&bytes, out)?;
        }
        "\"" => {
            let [word, character, value] = operation.operands.as_slice() else {
                return Err("pdf operator '\"' expects aw ac string".to_string());
            };
            let word = operand_number(operator, word)?;
            let character = operand_number(operator, character)?;
            state.word_spacing = word;
            state.char_spacing = character;
            write_numbers(out, &[word]);
            out.push_str("setwordspacing\n");
            write_numbers(out, &[character]);
            out.push_str("setcharspacing\n");
            let leading = state.leading;
            state.translate(0.0, -leading);
            let bytes = operand_string(operator, value)?;
            state.show(&bytes, out)?;
        }
        other => return Err(format!("pdf text operator {other:?} is not lowered yet")),
    }
    Ok(true)
}

fn lower_operation<F, I>(
    operation: &Operation,
    state: &mut TextState,
    fonts: &mut Vec<(u32, FontMetrics)>,
    font_for: &F,
    image_for: &I,
    out: &mut String,
) -> Result<(), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    let operator = operation.operator.as_ref();
    // Text operators are disjoint from path/state operators.
    match operator {
        "BT" | "ET" | "Tf" | "Tc" | "Tw" | "Tz" | "TL" | "Tm" | "Td" | "TD" | "T*" | "Tj"
        | "TJ" | "'" | "\"" => {
            return lower_text_operation(operation, state, fonts, font_for, out).map(|_| ());
        }
        _ => {}
    }
    match operator {
        "q" => out.push_str("gsave\n"),
        "Q" => out.push_str("grestore\n"),
        "cm" => {
            write_numbers(out, &exact(operator, &operation.operands, 6)?);
            out.push_str("concat\n");
        }
        "g" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setfillgray\n");
        }
        "G" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setstrokegray\n");
        }
        "rg" => {
            write_numbers(out, &exact(operator, &operation.operands, 3)?);
            out.push_str("setfillrgbcolor\n");
        }
        "RG" => {
            write_numbers(out, &exact(operator, &operation.operands, 3)?);
            out.push_str("setstrokergbcolor\n");
        }
        "k" => {
            write_numbers(out, &exact(operator, &operation.operands, 4)?);
            out.push_str("setfillcmykcolor\n");
        }
        "K" => {
            write_numbers(out, &exact(operator, &operation.operands, 4)?);
            out.push_str("setstrokecmykcolor\n");
        }
        "w" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setlinewidth\n");
        }
        "J" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setlinecap\n");
        }
        "j" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setlinejoin\n");
        }
        "M" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setmiterlimit\n");
        }
        "i" => {
            write_numbers(out, &exact(operator, &operation.operands, 1)?);
            out.push_str("setflat\n");
        }
        "d" => {
            let [Object::Array(dashes), phase] = operation.operands.as_slice() else {
                return Err("pdf operator \"d\" expects [array] phase".to_string());
            };
            out.push('[');
            write_numbers(out, &numbers(operator, dashes)?);
            out.push_str("] ");
            write_numbers(out, &[operand_number(operator, phase)?]);
            out.push_str("setdash\n");
        }
        "m" => {
            write_numbers(out, &exact(operator, &operation.operands, 2)?);
            out.push_str("moveto\n");
        }
        "l" => {
            write_numbers(out, &exact(operator, &operation.operands, 2)?);
            out.push_str("lineto\n");
        }
        "c" => {
            write_numbers(out, &exact(operator, &operation.operands, 6)?);
            out.push_str("curveto\n");
        }
        "v" => {
            write_numbers(out, &exact(operator, &operation.operands, 4)?);
            out.push_str("currentpoint 6 -4 roll curveto\n");
        }
        "y" => {
            write_numbers(out, &exact(operator, &operation.operands, 4)?);
            out.push_str("2 copy curveto\n");
        }
        "h" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("closepath\n");
        }
        "re" => {
            write_numbers(out, &exact(operator, &operation.operands, 4)?);
            out.push_str("rect\n");
        }
        "n" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("newpath\n");
        }
        "f" | "F" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("fill\n");
        }
        "f*" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("eofill\n");
        }
        "S" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("stroke\n");
        }
        "s" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("closepath stroke\n");
        }
        "W" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("clip\n");
        }
        "W*" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("eoclip\n");
        }
        "Do" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"Do\" expects an XObject name".to_string());
            };
            let name = font_name(value, operator)?;
            let id = image_for(&name)
                .ok_or_else(|| format!("pdf image XObject {name:?} is not resolved"))?;
            write_numbers(out, &[id as f32]);
            out.push_str("showimageid\n");
        }
        other => {
            return Err(format!(
                "pdf content operator {other:?} is not lowered to the PS VM yet"
            ))
        }
    }
    Ok(())
}

fn lower_with_fonts<F, I>(
    data: &[u8],
    font_for: F,
    image_for: I,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    let content = Content::decode(data).map_err(|error| format!("pdf content decode: {error}"))?;
    let mut out = String::new();
    let mut state = TextState::default();
    let mut fonts = Vec::new();
    for operation in &content.operations {
        lower_operation(
            operation, &mut state, &mut fonts, &font_for, &image_for, &mut out,
        )?;
    }
    Ok((out, fonts))
}

/// Lowers a PDF content stream's path/state subset to PostScript source.
/// Text operators are rejected because no font resolver is supplied.
pub fn lower_pdf_content_to_ps(data: &[u8]) -> Result<String, String> {
    lower_with_fonts(data, |_| None, |_| None).map(|(source, _)| source)
}

/// Lowers a PDF content stream, resolving `Tf` names through `font_for`.
/// The returned table must be registered on the VM before running the program.
pub fn lower_pdf_content_with_fonts<F>(
    data: &[u8],
    font_for: F,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
{
    lower_with_fonts(data, font_for, |_| None)
}

/// Lowers a PDF content stream with both font and image XObject resolvers.
pub fn lower_pdf_content_with_resources<F, I>(
    data: &[u8],
    font_for: F,
    image_for: I,
) -> Result<String, String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    lower_with_fonts(data, font_for, image_for).map(|(source, _)| source)
}

/// Lowers and compiles a PDF content stream with font and image resolvers.
pub fn compile_pdf_content_with_resources<F, I>(
    data: &[u8],
    _mode: VmMode,
    font_for: F,
    image_for: I,
) -> Result<(Arc<PsProgram>, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    let (source, fonts) = lower_with_fonts(data, font_for, image_for)?;
    let tokens = parse_ps_program(&source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok((compile_program(&tokens), fonts))
}

/// Lowers and compiles a PDF content stream for the shared VM.
pub fn compile_pdf_content(data: &[u8], mode: VmMode) -> Result<Arc<PsProgram>, String> {
    compile_pdf_content_with_fonts(data, mode, |_| None).map(|(program, _)| program)
}

/// Lowers and compiles a PDF content stream with a font resolver.
pub fn compile_pdf_content_with_fonts<F>(
    data: &[u8],
    _mode: VmMode,
    font_for: F,
) -> Result<(Arc<PsProgram>, Vec<(u32, FontMetrics)>), String>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
{
    let (source, fonts) = lower_with_fonts(data, font_for, |_| None)?;
    let tokens = parse_ps_program(&source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok((compile_program(&tokens), fonts))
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

fn page_image_table(document: &Document, page_id: ObjectId) -> Vec<(Vec<u8>, u32, ImageSpec)> {
    let mut images = Vec::new();
    let Ok((resource_dict, resource_ids)) = document.get_page_resources(page_id) else {
        return images;
    };
    let mut resources: Vec<&torcular_syntax::Dictionary> = Vec::new();
    if let Some(dict) = resource_dict {
        resources.push(dict);
    }
    for id in resource_ids {
        if let Ok(dict) = document.get_dictionary(id) {
            resources.push(dict);
        }
    }
    let mut next_id = 1u32;
    for resource in resources {
        let Ok(xobjects) = resource
            .get_deref(b"XObject", document)
            .and_then(Object::as_dict)
        else {
            continue;
        };
        for (name, value) in xobjects.iter() {
            if images
                .iter()
                .any(|(candidate, _, _)| candidate.as_slice() == name.as_slice())
            {
                continue;
            }
            let stream = match value {
                Object::Reference(id) => document.get_object(*id).and_then(Object::as_stream).ok(),
                Object::Stream(stream) => Some(stream),
                _ => None,
            };
            let Some(stream) = stream else { continue };
            if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image") {
                continue;
            }
            let width = stream.dict.get(b"Width").and_then(Object::as_i64).ok();
            let height = stream.dict.get(b"Height").and_then(Object::as_i64).ok();
            let bits = stream
                .dict
                .get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .unwrap_or(8);
            let components = image_components(stream.dict.get(b"ColorSpace").ok());
            let (Some(width), Some(height), 8, Some(components)) =
                (width, height, bits, components)
            else {
                continue;
            };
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
                let Ok(data) = stream.decompressed_content() else {
                    continue;
                };
                data
            } else {
                let Ok(data) = stream.decompressed_before_image_filter() else {
                    continue;
                };
                data
            };
            if filter == ImageFilter::Raw {
                let expected = width
                    .saturating_mul(height)
                    .saturating_mul(i64::from(components));
                if expected <= 0 || data.len() < expected as usize {
                    continue;
                }
            }
            let image = ImageSpec {
                width: width as u32,
                height: height as u32,
                components,
                filter,
                data,
            };
            images.push((name.to_vec(), next_id, image));
            next_id = next_id.saturating_add(1);
        }
    }
    images
}

/// Builds minimal page content for a PDF page, resolving page `/Font`
/// resources through the legacy `Font` table and lowering the content stream
/// to the VM.  Simple unfiltered/Flate image XObjects with device colour
/// spaces are resolved too; unsupported images/resource colour spaces reject
/// so the caller falls back to the legacy interpreter for those pages.
pub fn pdf_page_content(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
) -> Result<PageContent, String> {
    let content = document.get_page_content(page_id);
    let page_fonts = crate::interp::page_fonts(document, page_id);
    let mut names = Vec::new();
    for (index, (name, font)) in page_fonts.iter().enumerate() {
        let id = index as u32 + 1;
        let mut widths = Vec::with_capacity(256);
        for code in 0..256u32 {
            widths.push((font.width(code) * font.font_matrix_a) as f32);
        }
        names.push((name.clone(), id, FontMetrics::new(widths, 0.0)));
    }
    let font_for = |name: &str| {
        names
            .iter()
            .find(|(resource, _, _)| resource.as_slice() == name.as_bytes())
            .map(|(_, id, metrics)| (*id, metrics.clone()))
    };
    let images = page_image_table(document, page_id);
    let image_for = |name: &str| {
        images
            .iter()
            .find(|(resource, _, _)| resource.as_slice() == name.as_bytes())
            .map(|(_, id, _)| *id)
    };
    let (source, fonts) = lower_with_fonts(&content, font_for, image_for)?;
    let tokens = parse_ps_program(&source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    let page_images: Vec<(u32, ImageSpec)> = images
        .into_iter()
        .map(|(_, id, image)| (id, image))
        .collect();
    Ok(
        PageContent::from_page_program(compile_program(&tokens), context, mode)
            .with_fonts(fonts)
            .with_images(page_images),
    )
}
