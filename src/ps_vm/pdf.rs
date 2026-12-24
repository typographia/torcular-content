//! PDF content-stream lowering to the shared PostScript VM.
//!
//! Supports path construction/painting, graphics-state stack, line state,
//! dash, matrix concatenation, device colours, resource colour spaces
//! (`cs`/`CS`/`sc`/`scn`/`SC`/`SCN`), ExtGState (`gs`), simple (one-byte)
//! text with host-supplied glyph metrics, image XObjects and Form XObjects
//! (inlined with an implicit `q`/`Q`).  Alpha and blend-mode ExtGState entries
//! are parsed but not lowerable because the shared IR has no operator for
//! them; those pages still lower with the other ExtGState fields applied.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::Object;

use torcular_syntax::{Document, ObjectId};

use super::pdf_resources::{
    build_page_resources, build_page_resources_with_rasterizer, inline_image_spec,
    merged_page_resources, rasterizer_inline_image, resolve_inline_color_space, ExtGState,
    PdfColorSpace, PdfForm, PdfPatternResource, PdfResourceProvider, PdfShadingResource,
};
use crate::ps_ir::PsProgram;
use crate::ps_vm::{
    blend_mode_code, compile_program, parse_ps_program, ContextRegisters, FontMetrics, ImageSpec,
    PageContent, VmMode, VmShading,
};
use crate::Matrix;
use torcular_display::ImageRasterizer;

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

fn operand_name(operator: &str, operand: &Object) -> Result<String, String> {
    match operand {
        Object::Name(name) => std::str::from_utf8(name)
            .map(str::to_string)
            .map_err(|_| format!("pdf operator {operator:?} has a non-UTF-8 name")),
        other => Err(format!(
            "pdf operator {operator:?} expects a name, got {other:?}"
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
        let code_bytes = metrics.code_bytes();
        let vertical = metrics.is_vertical();
        for code in metrics.split_codes(bytes) {
            let width = metrics.width_for_code(code);
            let word = if code_bytes == 1 && code == 0x20 {
                self.word_spacing
            } else {
                0.0
            };
            let advance = if vertical {
                width * self.size + self.char_spacing + word
            } else {
                (width * self.size + self.char_spacing + word) * self.scale / 100.0
            };
            if vertical {
                self.e += advance * self.c;
                self.f += advance * self.d;
            } else {
                self.e += advance * self.a;
                self.f += advance * self.b;
            }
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
}

fn lower_text_operation<P>(
    operation: &Operation,
    state: &mut TextState,
    fonts: &mut Vec<(u32, FontMetrics)>,
    provider: &P,
    out: &mut String,
) -> Result<bool, String>
where
    P: PdfResourceProvider + ?Sized,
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
            let name = operand_name(operator, name)?;
            let size = operand_number(operator, size)?.max(0.0);
            let (id, metrics) = provider
                .font(&name)
                .ok_or_else(|| format!("pdf font resource {name:?} is not resolved"))?;
            if !fonts.iter().any(|(candidate, _)| *candidate == id) {
                fonts.push((id, metrics.clone()));
            }
            state.size = size;
            state.font = Some((id, metrics));
            write_numbers(out, &[id as f32, size]);
            out.push_str("setfontsize setfontid\n");
        }
        "Tr" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            write_numbers(out, &[value]);
            out.push_str("settextrendermode\n");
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

struct LowerState {
    text: TextState,
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    space_stack: Vec<(PdfColorSpace, PdfColorSpace, Matrix)>,
    ctm: Matrix,
    stream_ctm: Matrix,
    shadings: BTreeMap<u32, VmShading>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    next_image_id: u32,
    form_depth: u8,
}

impl Default for LowerState {
    fn default() -> Self {
        Self {
            text: TextState::default(),
            fill_space: PdfColorSpace::Gray,
            stroke_space: PdfColorSpace::Gray,
            space_stack: Vec::new(),
            ctm: Matrix::IDENTITY,
            stream_ctm: Matrix::IDENTITY,
            shadings: BTreeMap::new(),
            fonts: Vec::new(),
            images: Vec::new(),
            next_image_id: 1,
            form_depth: 0,
        }
    }
}

impl LowerState {
    fn color_space<P>(&self, name: &str, provider: &P) -> Result<PdfColorSpace, String>
    where
        P: PdfResourceProvider + ?Sized,
    {
        provider
            .color_space(name)
            .or_else(|| PdfColorSpace::from_name(name.as_bytes()))
            .ok_or_else(|| format!("pdf colour space resource {name:?} is not resolved"))
    }

    fn record_shading(&mut self, id: u32, shading: &VmShading) -> Result<(), String> {
        if let Some(existing) = self.shadings.get(&id) {
            if existing != shading {
                return Err(format!("pdf shading id {id} is registered twice"));
            }
        } else {
            self.shadings.insert(id, shading.clone());
        }
        Ok(())
    }
}

fn write_color_operator(out: &mut String, space: &PdfColorSpace, values: &[f32], stroke: bool) {
    let (count, operator) = match space {
        PdfColorSpace::Gray => (
            1,
            if stroke {
                "setstrokegray\n"
            } else {
                "setfillgray\n"
            },
        ),
        PdfColorSpace::Rgb => (
            3,
            if stroke {
                "setstrokergbcolor\n"
            } else {
                "setfillrgbcolor\n"
            },
        ),
        PdfColorSpace::Cmyk => (
            4,
            if stroke {
                "setstrokecmykcolor\n"
            } else {
                "setfillcmykcolor\n"
            },
        ),
        _ => return,
    };
    write_numbers(out, &values[..count.min(values.len())]);
    out.push_str(operator);
}

fn emit_ext_gstate(state: &ExtGState, out: &mut String) {
    if let Some(value) = state.line_width {
        write_numbers(out, &[value]);
        out.push_str("setlinewidth\n");
    }
    if let Some(value) = state.line_cap {
        write_numbers(out, &[value]);
        out.push_str("setlinecap\n");
    }
    if let Some(value) = state.line_join {
        write_numbers(out, &[value]);
        out.push_str("setlinejoin\n");
    }
    if let Some(value) = state.miter_limit {
        write_numbers(out, &[value]);
        out.push_str("setmiterlimit\n");
    }
    if let Some((dashes, phase)) = &state.dash {
        out.push('[');
        write_numbers(out, dashes);
        out.push_str("] ");
        write_numbers(out, &[*phase]);
        out.push_str("setdash\n");
    }
    if let Some(overprint) = state.overprint {
        out.push_str(if overprint { "true " } else { "false " });
        out.push_str("setoverprint\n");
    }
    if let Some(alpha) = state.fill_alpha {
        write_numbers(out, &[alpha]);
        out.push_str("setfillalpha\n");
    }
    if let Some(alpha) = state.stroke_alpha {
        write_numbers(out, &[alpha]);
        out.push_str("setstrokealpha\n");
    }
    if let Some(blend) = &state.blend_mode {
        write_numbers(out, &[blend_mode_code(blend)]);
        out.push_str("setblendmode\n");
    }
}

fn inline_colorspace_components<P>(object: &Object, provider: &P) -> Option<usize>
where
    P: PdfResourceProvider + ?Sized,
{
    let lookup = |name: &[u8]| -> Option<PdfColorSpace> {
        std::str::from_utf8(name)
            .ok()
            .and_then(|name| provider.color_space(name))
    };
    resolve_inline_color_space(object, &lookup).map(|space| space.components())
}

/// Resource scope for rasterizing inline images: the document and the
/// effective raw `/Resources` dictionary of the page or form being lowered.
struct InlineRaster<'a, 'r> {
    document: &'a Document,
    resources: torcular_syntax::Dictionary,
    rasterizer: &'r dyn ImageRasterizer,
}

fn inline_image<P>(
    stream: &torcular_syntax::lopdf::Stream,
    provider: &P,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<ImageSpec, String>
where
    P: PdfResourceProvider + ?Sized,
{
    if let Some(scope) = inline {
        if let Some(image) =
            rasterizer_inline_image(scope.document, &scope.resources, stream, scope.rasterizer)
        {
            return Ok(image);
        }
    }
    let lookup = |name: &[u8]| -> Option<PdfColorSpace> {
        std::str::from_utf8(name)
            .ok()
            .and_then(|name| provider.color_space(name))
    };
    inline_image_spec(stream, &lookup)
}

fn lower_operations<P>(
    data: &[u8],
    provider: &P,
    state: &mut LowerState,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<(), String>
where
    P: PdfResourceProvider + ?Sized,
{
    let resolver = |object: &Object| inline_colorspace_components(object, provider);
    let content = Content::decode_with_inline_colorspaces(data, &resolver)
        .map_err(|error| format!("pdf content decode: {error}"))?;
    for operation in &content.operations {
        lower_operation(operation, provider, state, out, inline)?;
    }
    Ok(())
}

fn lower_operation<P>(
    operation: &Operation,
    provider: &P,
    state: &mut LowerState,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<(), String>
where
    P: PdfResourceProvider + ?Sized,
{
    let operator = operation.operator.as_ref();
    // Text operators are disjoint from path/state operators.
    match operator {
        "BT" | "ET" | "Tf" | "Tr" | "Tc" | "Tw" | "Tz" | "TL" | "Tm" | "Td" | "TD" | "T*"
        | "Tj" | "TJ" | "'" | "\"" => {
            return lower_text_operation(
                operation,
                &mut state.text,
                &mut state.fonts,
                provider,
                out,
            )
            .map(|_| ());
        }
        _ => {}
    }
    match operator {
        "q" => {
            exact(operator, &operation.operands, 0)?;
            state.space_stack.push((
                state.fill_space.clone(),
                state.stroke_space.clone(),
                state.ctm,
            ));
            out.push_str("gsave\n");
        }
        "Q" => {
            exact(operator, &operation.operands, 0)?;
            if let Some((fill, stroke, ctm)) = state.space_stack.pop() {
                state.fill_space = fill;
                state.stroke_space = stroke;
                state.ctm = ctm;
            }
            out.push_str("grestore\n");
        }
        "cm" => {
            let values = exact(operator, &operation.operands, 6)?;
            write_numbers(out, &values);
            out.push_str("concat\n");
            let matrix = Matrix::new(
                f64::from(values[0]),
                f64::from(values[1]),
                f64::from(values[2]),
                f64::from(values[3]),
                f64::from(values[4]),
                f64::from(values[5]),
            );
            state.ctm = matrix.then(state.ctm);
        }
        "cs" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"cs\" expects one name".to_string());
            };
            let name = operand_name(operator, value)?;
            state.fill_space = state.color_space(&name, provider)?;
        }
        "CS" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"CS\" expects one name".to_string());
            };
            let name = operand_name(operator, value)?;
            state.stroke_space = state.color_space(&name, provider)?;
        }
        "sc" | "scn" | "SC" | "SCN" => {
            let stroke = operator.starts_with('S');
            let space = if stroke {
                state.stroke_space.clone()
            } else {
                state.fill_space.clone()
            };
            if matches!(space, PdfColorSpace::Pattern { .. }) {
                if matches!(operator, "sc" | "SC") {
                    return Err(format!(
                        "pdf operator {operator:?} cannot select a pattern; use scn/SCN"
                    ));
                }
                let Some((name_object, components)) = operation.operands.split_last() else {
                    return Err(format!(
                        "pdf operator {operator:?} with a Pattern colour space expects a pattern name"
                    ));
                };
                let Object::Name(name) = name_object else {
                    return Err(format!(
                        "pdf operator {operator:?} with a Pattern colour space expects a pattern name"
                    ));
                };
                if !components.is_empty() {
                    let _ = numbers(operator, components)?;
                }
                let name = std::str::from_utf8(name)
                    .map_err(|_| "pdf pattern name is not UTF-8".to_string())?;
                let pattern = provider
                    .pattern(name)
                    .ok_or_else(|| format!("pdf Pattern resource {name:?} is not resolved"))?;
                match pattern {
                    PdfPatternResource::Unsupported(reason) => {
                        return Err(format!("pdf Pattern resource {name:?}: {reason}"));
                    }
                    PdfPatternResource::Shading(pattern) => {
                        state.record_shading(pattern.shading.id, &pattern.shading.shading)?;
                        let combined = Matrix::new(
                            f64::from(pattern.matrix[0]),
                            f64::from(pattern.matrix[1]),
                            f64::from(pattern.matrix[2]),
                            f64::from(pattern.matrix[3]),
                            f64::from(pattern.matrix[4]),
                            f64::from(pattern.matrix[5]),
                        )
                        .then(state.stream_ctm);
                        write_numbers(
                            out,
                            &[
                                pattern.shading.id as f32,
                                combined.a as f32,
                                combined.b as f32,
                                combined.c as f32,
                                combined.d as f32,
                                combined.e as f32,
                                combined.f as f32,
                            ],
                        );
                        out.push_str(if stroke {
                            "setstrokeshading\n"
                        } else {
                            "setfillshading\n"
                        });
                    }
                }
                return Ok(());
            }
            let values = numbers(operator, &operation.operands)?;
            let (base, components) = space.resolve(&values)?;
            if components.len() != base.components() {
                return Err(format!(
                    "pdf operator {operator:?} resolved {} components, expected {}",
                    components.len(),
                    base.components()
                ));
            }
            write_color_operator(out, &base, &components, stroke);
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
        "gs" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"gs\" expects one name".to_string());
            };
            let name = operand_name(operator, value)?;
            let gstate = provider
                .ext_gstate(&name)
                .ok_or_else(|| format!("pdf ExtGState resource {name:?} is not resolved"))?;
            if gstate.unsupported_soft_mask {
                return Err(format!(
                    "pdf ExtGState resource {name:?} uses a soft mask, which the PS VM does not lower"
                ));
            }
            emit_ext_gstate(&gstate, out);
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
        "sh" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"sh\" expects a shading name".to_string());
            };
            let name = operand_name(operator, value)?;
            match provider.shading(&name) {
                Some(PdfShadingResource::Supported(shading)) => {
                    state.record_shading(shading.id, &shading.shading)?;
                    write_numbers(out, &[shading.id as f32]);
                    out.push_str("showshading\n");
                }
                Some(PdfShadingResource::Unsupported(reason)) => {
                    return Err(format!("pdf shading resource {name:?}: {reason}"));
                }
                None => {
                    return Err(format!("pdf shading resource {name:?} is not resolved"));
                }
            }
        }
        "BI" => {
            let [Object::Stream(stream)] = operation.operands.as_slice() else {
                return Err("pdf inline image BI has no decoded stream".to_string());
            };
            let image = inline_image(stream, provider, inline)?;
            let id = state.next_image_id;
            state.next_image_id = state.next_image_id.saturating_add(1);
            state.images.push((id, image));
            write_numbers(out, &[id as f32]);
            out.push_str("showimageid\n");
        }
        "Do" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"Do\" expects an XObject name".to_string());
            };
            let name = operand_name(operator, value)?;
            if let Some(form) = provider.form(&name) {
                lower_form(form, state, out, inline)?;
            } else if let Some(id) = provider.image(&name) {
                write_numbers(out, &[id as f32]);
                out.push_str("showimageid\n");
            } else {
                return Err(format!("pdf XObject {name:?} is not resolved"));
            }
        }
        other => {
            return Err(format!(
                "pdf content operator {other:?} is not lowered to the PS VM yet"
            ))
        }
    }
    Ok(())
}

fn lower_form(
    form: &PdfForm,
    state: &mut LowerState,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<(), String> {
    if state.form_depth >= 8 {
        return Err("pdf Form XObject nesting is too deep".to_string());
    }
    state.form_depth += 1;
    let previous_stream_ctm = state.stream_ctm;
    state.space_stack.push((
        state.fill_space.clone(),
        state.stroke_space.clone(),
        state.ctm,
    ));
    out.push_str("gsave\n");
    if let Some(matrix) = form.matrix {
        write_numbers(out, &matrix);
        out.push_str("concat\n");
        state.ctm = Matrix::new(
            f64::from(matrix[0]),
            f64::from(matrix[1]),
            f64::from(matrix[2]),
            f64::from(matrix[3]),
            f64::from(matrix[4]),
            f64::from(matrix[5]),
        )
        .then(state.ctm);
    }
    state.stream_ctm = state.ctm;
    if let Some([x0, y0, x1, y1]) = form.bbox {
        write_numbers(out, &[x0, y0, x1 - x0, y1 - y0]);
        out.push_str("rect clip newpath\n");
    }
    let child_inline;
    let inline = if let (Some(parent), Some(resources)) = (inline, &form.raw_resources) {
        child_inline = InlineRaster {
            document: parent.document,
            resources: resources.clone(),
            rasterizer: parent.rasterizer,
        };
        Some(&child_inline)
    } else {
        None
    };
    let result = lower_operations(&form.content, &form.resources, state, out, inline);
    out.push_str("grestore\n");
    if let Some((fill, stroke, ctm)) = state.space_stack.pop() {
        state.fill_space = fill;
        state.stroke_space = stroke;
        state.ctm = ctm;
    }
    state.stream_ctm = previous_stream_ctm;
    state.form_depth -= 1;
    result
}

struct ClosureProvider<F, I> {
    font_for: F,
    image_for: I,
}

impl<F, I> PdfResourceProvider for ClosureProvider<F, I>
where
    F: Fn(&str) -> Option<(u32, FontMetrics)>,
    I: Fn(&str) -> Option<u32>,
{
    fn font(&self, name: &str) -> Option<(u32, FontMetrics)> {
        (self.font_for)(name)
    }
    fn image(&self, name: &str) -> Option<u32> {
        (self.image_for)(name)
    }
    fn color_space(&self, name: &str) -> Option<PdfColorSpace> {
        PdfColorSpace::from_name(name.as_bytes())
    }
    fn ext_gstate(&self, _name: &str) -> Option<ExtGState> {
        None
    }
    fn form(&self, _name: &str) -> Option<&PdfForm> {
        None
    }
}

struct LowerOutput {
    source: String,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    shadings: Vec<(u32, VmShading)>,
}

fn lower_full<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full_with_ctm(data, provider, next_image_id, inline, Matrix::IDENTITY)
}

fn lower_full_with_ctm<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
    ctm: Matrix,
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    let mut state = LowerState::default();
    state.ctm = ctm;
    state.stream_ctm = ctm;
    state.next_image_id = next_image_id;
    let mut out = String::new();
    lower_operations(data, provider, &mut state, &mut out, inline)?;
    Ok(LowerOutput {
        source: out,
        fonts: state.fonts,
        images: state.images,
        shadings: state.shadings.into_iter().collect(),
    })
}

fn lower_with_provider<P>(
    data: &[u8],
    provider: &P,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full(data, provider, 1, None).map(|lowered| (lowered.source, lowered.fonts))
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
    let provider = ClosureProvider {
        font_for,
        image_for,
    };
    lower_with_provider(data, &provider)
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

/// Builds page content for a PDF page using the page's full resource
/// dictionaries: fonts, images (including form-scoped images), resource
/// colour spaces, ExtGState and Form XObjects.
pub fn pdf_page_content(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
) -> Result<PageContent, String> {
    build_pdf_page_content(document, page_id, context, mode, None)
}

/// Like [`pdf_page_content`], but pre-decodes image XObjects through
/// `rasterizer` so terminal codecs (CCITT/JBIG2/DCT/JPX) and host-managed
/// colour spaces/masks become raw RGBA `ImageSpec`s (components = 4,
/// filter = Raw) for the page renderer.  Images the rasterizer cannot decode
/// keep the existing compressed/raw spec as the fallback.
pub fn pdf_page_content_with_rasterizer(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
    rasterizer: &dyn ImageRasterizer,
) -> Result<PageContent, String> {
    build_pdf_page_content(document, page_id, context, mode, Some(rasterizer))
}

fn build_pdf_page_content(
    document: &Document,
    page_id: ObjectId,
    context: ContextRegisters,
    mode: VmMode,
    rasterizer: Option<&dyn ImageRasterizer>,
) -> Result<PageContent, String> {
    let content = document.get_page_content(page_id);
    let (resources, fonts, mut images) = match rasterizer {
        Some(rasterizer) => build_page_resources_with_rasterizer(document, page_id, rasterizer),
        None => build_page_resources(document, page_id),
    };
    let inline_scope = rasterizer.map(|rasterizer| InlineRaster {
        document,
        resources: merged_page_resources(document, page_id),
        rasterizer,
    });
    let next_image_id = images
        .iter()
        .map(|(id, _)| *id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let initial_matrix = Matrix::new(
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixA)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixB)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixC)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixD)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixE)),
        f64::from(context.read(crate::ps_vm::ContextRegister::MatrixF)),
    );
    let lowered = lower_full_with_ctm(
        &content,
        &resources,
        next_image_id,
        inline_scope.as_ref(),
        initial_matrix,
    )?;
    images.extend(lowered.images);
    let tokens =
        parse_ps_program(&lowered.source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok(
        PageContent::from_page_program(compile_program(&tokens), context, mode)
            .with_fonts(fonts)
            .with_images(images)
            .with_shadings(lowered.shadings),
    )
}

#[cfg(test)]
mod tests;
