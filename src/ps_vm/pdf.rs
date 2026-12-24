//! PDF content-stream lowering to the shared PostScript VM.
//!
//! Supports path construction/painting, graphics-state stack, line state,
//! dash, matrix concatenation, device colours, resource colour spaces
//! (`cs`/`CS`/`sc`/`scn`/`SC`/`SCN`), ExtGState (`gs`), simple (one-byte)
//! text with host-supplied glyph metrics, image XObjects and Form XObjects
//! (inlined with an implicit `q`/`Q`).  Alpha and blend-mode ExtGState entries
//! are parsed but not lowerable because the shared IR has no operator for
//! them; those pages still lower with the other ExtGState fields applied.

use std::fmt::Write;
use std::sync::Arc;

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::Object;

use torcular_syntax::{Document, ObjectId};

use super::pdf_resources::{
    build_page_resources, build_page_resources_with_rasterizer, inline_image_spec,
    resolve_inline_color_space, ExtGState, PdfColorSpace, PdfForm, PdfResourceProvider,
};
use crate::ps_ir::PsProgram;
use crate::ps_vm::{
    compile_program, parse_ps_program, ContextRegisters, FontMetrics, ImageSpec, PageContent,
    VmMode,
};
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
    space_stack: Vec<(PdfColorSpace, PdfColorSpace)>,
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

fn lower_operations<P>(
    data: &[u8],
    provider: &P,
    state: &mut LowerState,
    out: &mut String,
) -> Result<(), String>
where
    P: PdfResourceProvider + ?Sized,
{
    let resolver = |object: &Object| inline_colorspace_components(object, provider);
    let content = Content::decode_with_inline_colorspaces(data, &resolver)
        .map_err(|error| format!("pdf content decode: {error}"))?;
    for operation in &content.operations {
        lower_operation(operation, provider, state, out)?;
    }
    Ok(())
}

fn lower_operation<P>(
    operation: &Operation,
    provider: &P,
    state: &mut LowerState,
    out: &mut String,
) -> Result<(), String>
where
    P: PdfResourceProvider + ?Sized,
{
    let operator = operation.operator.as_ref();
    // Text operators are disjoint from path/state operators.
    match operator {
        "BT" | "ET" | "Tf" | "Tc" | "Tw" | "Tz" | "TL" | "Tm" | "Td" | "TD" | "T*" | "Tj"
        | "TJ" | "'" | "\"" => {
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
            state
                .space_stack
                .push((state.fill_space.clone(), state.stroke_space.clone()));
            out.push_str("gsave\n");
        }
        "Q" => {
            exact(operator, &operation.operands, 0)?;
            if let Some((fill, stroke)) = state.space_stack.pop() {
                state.fill_space = fill;
                state.stroke_space = stroke;
            }
            out.push_str("grestore\n");
        }
        "cm" => {
            write_numbers(out, &exact(operator, &operation.operands, 6)?);
            out.push_str("concat\n");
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
            let values = numbers(operator, &operation.operands)?;
            let space = if stroke {
                state.stroke_space.clone()
            } else {
                state.fill_space.clone()
            };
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
        "BI" => {
            let [Object::Stream(stream)] = operation.operands.as_slice() else {
                return Err("pdf inline image BI has no decoded stream".to_string());
            };
            let lookup = |name: &[u8]| -> Option<PdfColorSpace> {
                std::str::from_utf8(name)
                    .ok()
                    .and_then(|name| provider.color_space(name))
            };
            let image = inline_image_spec(stream, &lookup)?;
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
                lower_form(form, state, out)?;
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

fn lower_form(form: &PdfForm, state: &mut LowerState, out: &mut String) -> Result<(), String> {
    if state.form_depth >= 8 {
        return Err("pdf Form XObject nesting is too deep".to_string());
    }
    state.form_depth += 1;
    state
        .space_stack
        .push((state.fill_space.clone(), state.stroke_space.clone()));
    out.push_str("gsave\n");
    if let Some(matrix) = form.matrix {
        write_numbers(out, &matrix);
        out.push_str("concat\n");
    }
    if let Some([x0, y0, x1, y1]) = form.bbox {
        write_numbers(out, &[x0, y0, x1 - x0, y1 - y0]);
        out.push_str("rect clip newpath\n");
    }
    let result = lower_operations(&form.content, &form.resources, state, out);
    out.push_str("grestore\n");
    if let Some((fill, stroke)) = state.space_stack.pop() {
        state.fill_space = fill;
        state.stroke_space = stroke;
    }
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
}

fn lower_full<P>(data: &[u8], provider: &P, next_image_id: u32) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    let mut state = LowerState::default();
    state.next_image_id = next_image_id;
    let mut out = String::new();
    lower_operations(data, provider, &mut state, &mut out)?;
    Ok(LowerOutput {
        source: out,
        fonts: state.fonts,
        images: state.images,
    })
}

fn lower_with_provider<P>(
    data: &[u8],
    provider: &P,
) -> Result<(String, Vec<(u32, FontMetrics)>), String>
where
    P: PdfResourceProvider + ?Sized,
{
    lower_full(data, provider, 1).map(|lowered| (lowered.source, lowered.fonts))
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
    let next_image_id = images
        .iter()
        .map(|(id, _)| *id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let lowered = lower_full(&content, &resources, next_image_id)?;
    images.extend(lowered.images);
    let tokens =
        parse_ps_program(&lowered.source).map_err(|error| format!("pdf-lowered PS: {error}"))?;
    Ok(
        PageContent::from_page_program(compile_program(&tokens), context, mode)
            .with_fonts(fonts)
            .with_images(images),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps_vm::pdf_resources::resolve_color_space;
    use crate::ps_vm::{HostCommand, HostCommandOpcode, RunOutcome, Vm};
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn run_source(source: &str) -> Vm<()> {
        let tokens = parse_ps_program(source).expect("parse lowered pdf");
        let mut vm = Vm::<()>::default();
        vm.push_program(&tokens);
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        vm
    }

    fn opcode_names(vm: &Vm<()>) -> Vec<&'static str> {
        vm.host_commands()
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect()
    }

    #[test]
    fn resource_colour_spaces_lower_to_device_operators() {
        let mut resources = super::super::pdf_resources::ResourceMaps::default();
        resources
            .color_spaces
            .insert(b"CS1".to_vec(), PdfColorSpace::Rgb);
        resources
            .color_spaces
            .insert(b"CS2".to_vec(), PdfColorSpace::Cmyk);
        resources.color_spaces.insert(
            b"Idx".to_vec(),
            PdfColorSpace::Indexed {
                base: Box::new(PdfColorSpace::Rgb),
                hival: 1,
                lookup: vec![255, 0, 0, 0, 0, 255],
            },
        );
        resources
            .color_spaces
            .insert(b"Icc".to_vec(), PdfColorSpace::Gray);
        let content =
            b"/CS1 cs 1 0 0 sc /CS2 CS 0 0 0 1 SC /Idx cs 1 sc /Icc CS 0.5 SCN 0 0 10 10 re f";
        let source = lower_with_provider(content, &resources).expect("lower").0;
        assert!(source.contains("1 0 0 setfillrgbcolor"), "{source}");
        assert!(source.contains("0 0 0 1 setstrokecmykcolor"), "{source}");
        assert!(source.contains("0 0 1 setfillrgbcolor"), "{source}");
        assert!(source.contains("0.5 setstrokegray"), "{source}");
        let vm = run_source(&source);
        let names = opcode_names(&vm);
        assert!(names.contains(&"set_fill_color"));
        assert!(names.contains(&"set_stroke_color"));
        assert!(names.contains(&"rect"));
        assert!(names.contains(&"fill"));
    }

    #[test]
    fn ext_gstate_emits_line_and_dash_operators_and_keeps_alpha_parseable() {
        let mut resources = super::super::pdf_resources::ResourceMaps::default();
        resources.ext_gstates.insert(
            b"GS1".to_vec(),
            ExtGState {
                line_width: Some(2.5),
                line_cap: Some(1.0),
                line_join: Some(2.0),
                miter_limit: Some(8.0),
                dash: Some((vec![3.0, 1.0], 0.5)),
                overprint: Some(true),
                fill_alpha: Some(0.5),
                stroke_alpha: Some(0.25),
                blend_mode: Some(b"Multiply".to_vec()),
            },
        );
        let source = lower_with_provider(b"/GS1 gs 0 0 m 10 10 l S", &resources)
            .expect("lower")
            .0;
        assert!(source.contains("2.5 setlinewidth"), "{source}");
        assert!(source.contains("1 setlinecap"), "{source}");
        assert!(source.contains("2 setlinejoin"), "{source}");
        assert!(source.contains("8 setmiterlimit"), "{source}");
        assert!(source.contains("[3 1 ] 0.5 setdash"), "{source}");
        assert!(source.contains("true setoverprint"), "{source}");
        let vm = run_source(&source);
        assert_eq!(
            vm.read_context(crate::ps_vm::ContextRegister::LineWidth),
            2.5
        );
        assert_eq!(vm.read_host(crate::ps_vm::HostRegister::LineCap), 1.0);
        assert_eq!(vm.read_host(crate::ps_vm::HostRegister::DashCount), 2.0);
        let names = opcode_names(&vm);
        assert_eq!(
            names,
            vec![
                "set_line_width",
                "set_line_cap",
                "set_line_join",
                "set_miter_limit",
                "set_dash",
                "set_overprint",
                "moveto",
                "lineto",
                "stroke",
            ]
        );
    }

    #[test]
    fn form_xobject_is_inlined_between_implicit_save_and_restore() {
        let mut resources = super::super::pdf_resources::ResourceMaps::default();
        let mut inner = super::super::pdf_resources::ResourceMaps::default();
        inner
            .color_spaces
            .insert(b"CS".to_vec(), PdfColorSpace::Rgb);
        resources.forms.insert(
            b"Fm1".to_vec(),
            PdfForm {
                content: b"/CS cs 1 0 0 sc 1 1 3 3 re f".to_vec(),
                matrix: Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
                resources: inner,
                bbox: Some([0.0, 0.0, 10.0, 20.0]),
            },
        );
        let source = lower_with_provider(b"/Fm1 Do", &resources)
            .expect("lower")
            .0;
        assert!(source.starts_with("gsave\n"), "{source}");
        assert!(source.contains("2 0 0 2 5 6 concat"), "{source}");
        assert!(source.contains("0 0 10 20 rect clip newpath"), "{source}");
        assert!(source.contains("1 0 0 setfillrgbcolor"), "{source}");
        assert!(source.trim_end().ends_with("grestore"), "{source}");
        let vm = run_source(&source);
        let names = opcode_names(&vm);
        assert_eq!(
            names,
            vec![
                "save_state",
                "concat",
                "rect",
                "clip",
                "newpath",
                "set_fill_color_space",
                "set_fill_color",
                "rect",
                "fill",
                "restore_state",
            ]
        );
    }

    #[test]
    fn pdf_page_resources_resolve_icc_colour_space_extgstate_and_form() {
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"/CS1 cs 1 0 0 sc /GS1 gs /Fm1 Do /Im1 Do 0 0 10 10 re f".to_vec(),
        ));
        let icc = Stream::new(dictionary! { "N" => 3 }, Vec::new());
        let icc_object = Object::Array(vec![Object::Name("ICCBased".into()), Object::Stream(icc)]);
        let form_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 4.into(), 4.into()],
                "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 2.into(), 2.into()],
                "Resources" => dictionary! {
                    "ColorSpace" => dictionary! { "FCS" => "DeviceCMYK" }
                },
            },
            b"/FCS cs 0 0 0 1 sc 0 0 4 4 re f".to_vec(),
        ));
        let image_id = document.add_object(Stream::new(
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
        let resources = dictionary! {
            "ColorSpace" => dictionary! { "CS1" => icc_object },
            "ExtGState" => dictionary! {
                "GS1" => dictionary! {
                    "LW" => 2,
                    "LC" => 1,
                    "LJ" => 1,
                    "D" => vec![vec![3.into(), 1.into()].into(), 0.into()],
                }
            },
            "XObject" => dictionary! { "Fm1" => form_id, "Im1" => image_id },
        };
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => resources,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);

        let content = pdf_page_content(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("pdf page content");
        assert_eq!(content.images().len(), 1);
        let bytes = content.encode().expect("encode page content");
        let decoded = PageContent::decode(&bytes).expect("decode page content");
        let mut vm = Vm::<()>::default();
        decoded.restore_vm(&mut vm).expect("restore page content");
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let commands = vm.host_commands();
        let names: Vec<&str> = commands
            .iter()
            .filter_map(HostCommand::opcode_name)
            .collect();
        let fill_colors: Vec<&HostCommand> = names
            .iter()
            .zip(commands.iter())
            .filter_map(|(name, command)| (*name == "set_fill_color").then_some(command))
            .collect();
        assert_eq!(fill_colors.len(), 2);
        assert_eq!(
            fill_colors[0].args[..4],
            [crate::ps_vm::COLOR_SPACE_RGB, 1.0, 0.0, 0.0]
        );
        assert_eq!(
            fill_colors[1].args[..5],
            [crate::ps_vm::COLOR_SPACE_CMYK, 0.0, 0.0, 0.0, 1.0]
        );
        assert!(names.contains(&"set_line_width"));
        assert!(names.contains(&"set_line_cap"));
        assert!(names.contains(&"set_line_join"));
        assert!(names.contains(&"set_dash"));
        assert!(names.contains(&"show_image"));
        assert!(names.contains(&"save_state"));
        assert!(names.contains(&"restore_state"));
        assert_eq!(vm.read_context(crate::ps_vm::ContextRegister::FillRed), 1.0);
        assert_eq!(
            vm.read_context(crate::ps_vm::ContextRegister::LineWidth),
            2.0
        );
        assert_eq!(vm.read_host(crate::ps_vm::HostRegister::FillCyan), 0.0);
    }

    #[test]
    fn unresolved_resource_colour_space_rejects_the_page() {
        assert!(lower_pdf_content_to_ps(b"/Missing cs 0 0 0 sc 0 0 m 1 1 l S").is_err());
    }

    #[test]
    fn lab_separation_and_device_n_resolve_to_device_components() {
        let document = torcular_syntax::Document::with_version("1.7");
        let lab = Object::Array(vec![
            Object::Name("Lab".into()),
            Object::Dictionary(dictionary! {
                "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
                "Range" => vec![
                    (-100).into(),
                    100.into(),
                    (-100).into(),
                    100.into()
                ],
            }),
        ]);
        let lab_space = resolve_color_space(&document, &lab, 0).expect("Lab space");
        assert!(matches!(lab_space, PdfColorSpace::Lab));
        let (space, components) = lab_space
            .resolve(&[50.0, 0.0, 0.0])
            .expect("Lab resolves to RGB");
        assert!(matches!(space, PdfColorSpace::Rgb));
        let expected = crate::interp::lab_to_rgba(&[50.0, 0.0, 0.0]);
        for (got, want) in components.iter().zip(expected.iter().take(3)) {
            assert!((got - want).abs() < 1e-5, "{got} vs {want}");
        }

        let separation = Object::Array(vec![
            Object::Name("Separation".into()),
            Object::Name("Spot".into()),
            Object::Name("DeviceCMYK".into()),
            Object::Dictionary(dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
                "C1" => vec![1.into(), 0.into(), 0.into(), 0.into()],
                "N" => 1,
            }),
        ]);
        let separation_space =
            resolve_color_space(&document, &separation, 0).expect("Separation space");
        assert_eq!(separation_space.components(), 1);
        let (space, components) = separation_space
            .resolve(&[0.5])
            .expect("Separation alternate resolves");
        assert!(matches!(space, PdfColorSpace::Cmyk));
        assert_eq!(components, vec![0.5, 0.0, 0.0, 0.0]);

        let mut document = torcular_syntax::Document::with_version("1.7");
        let function_id = document.add_object(Stream::new(
            dictionary! {
                "FunctionType" => 4,
                "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
                "Range" => vec![
                    0.into(),
                    1.into(),
                    0.into(),
                    1.into(),
                    0.into(),
                    1.into(),
                    0.into(),
                    1.into()
                ],
            },
            b"{ pop pop 0.25 0.5 0.25 0.5 }".to_vec(),
        ));
        let device_n = Object::Array(vec![
            Object::Name("DeviceN".into()),
            Object::Array(vec![
                Object::Name("Cyan".into()),
                Object::Name("Magenta".into()),
            ]),
            Object::Name("DeviceCMYK".into()),
            Object::Reference(function_id),
        ]);
        let device_n_space = resolve_color_space(&document, &device_n, 0).expect("DeviceN space");
        assert_eq!(device_n_space.components(), 2);
        let (space, components) = device_n_space
            .resolve(&[0.25, 0.75])
            .expect("DeviceN alternate resolves");
        assert!(matches!(space, PdfColorSpace::Cmyk));
        assert_eq!(components, vec![0.25, 0.5, 0.25, 0.5]);
    }

    #[test]
    fn extgstate_fill_overprint_is_not_masked_by_false_stroke_overprint() {
        use super::super::pdf_resources::parse_ext_gstate;
        let document = torcular_syntax::Document::with_version("1.7");
        let object = Object::Dictionary(dictionary! { "OP" => false, "op" => true });
        assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(true));
        let object = Object::Dictionary(dictionary! { "OP" => true, "op" => false });
        assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(true));
        let object = Object::Dictionary(dictionary! { "OP" => false, "op" => false });
        assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(false));
    }

    #[test]
    fn inline_images_raw_flate_dct_jpx_and_indexed_register_and_emit_show_image() {
        let resources = super::super::pdf_resources::ResourceMaps::default();

        let raw = lower_full(
            b"q 10 0 0 10 5 6 cm BI /W 1 /H 1 /BPC 8 /CS /RGB ID \xff\x00\x00 EI Q",
            &resources,
            1,
        )
        .expect("raw inline image");
        assert_eq!(raw.images.len(), 1);
        let (id, spec) = &raw.images[0];
        assert_eq!(*id, 1);
        assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
        assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(spec.data, vec![255, 0, 0]);
        let low_level_vm = run_source(&raw.source);
        let names = opcode_names(&low_level_vm);
        assert_eq!(
            names,
            vec!["save_state", "concat", "show_image", "restore_state"]
        );
        let show = low_level_vm
            .host_commands()
            .iter()
            .find(|command| command.opcode_name() == Some("show_image"))
            .expect("show_image command");
        assert_eq!(show.args[0], 1.0);
        assert_eq!(show.args[1..7], [10.0, 0.0, 0.0, 10.0, 5.0, 6.0]);

        let flate = lower_full(
            b"BI /W 2 /H 1 /BPC 8 /CS /G /F /Fl ID \x78\x01\x01\x02\x00\xfd\xff\x80\xff\x02\x01\x01\x80 EI",
            &resources,
            1,
        )
        .expect("flate inline image");
        assert_eq!(flate.images.len(), 1);
        assert_eq!(flate.images[0].1.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(flate.images[0].1.data, vec![128, 255]);

        let dct = lower_full(
            b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /DCT ID \xff\xd8\xff\xd9 EI",
            &resources,
            1,
        )
        .expect("dct inline image");
        assert_eq!(dct.images.len(), 1);
        assert_eq!(dct.images[0].1.filter, crate::ps_vm::ImageFilter::Dct);
        assert_eq!(dct.images[0].1.components, 3);
        assert_eq!(dct.images[0].1.data, vec![0xff, 0xd8, 0xff, 0xd9]);

        let jpx = lower_full(
            b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /JPX ID \x00\x00\x00\x0c\x6a\x50\x00 EI",
            &resources,
            1,
        )
        .expect("jpx inline image");
        assert_eq!(jpx.images.len(), 1);
        assert_eq!(jpx.images[0].1.filter, crate::ps_vm::ImageFilter::Jpx);
        assert_eq!(jpx.images[0].1.components, 3);
        assert_eq!(
            jpx.images[0].1.data,
            vec![0x00, 0x00, 0x00, 0x0c, 0x6a, 0x50, 0x00]
        );

        let indexed = lower_full(
            b"BI /W 2 /H 1 /BPC 8 /CS [/Indexed /RGB 1 <FF00000000FF>] ID \x00\x01 EI",
            &resources,
            1,
        )
        .expect("indexed inline image");
        assert_eq!(indexed.images.len(), 1);
        assert_eq!(indexed.images[0].1.components, 3);
        assert_eq!(indexed.images[0].1.data, vec![255, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn inline_image_uses_resource_colour_space_name() {
        let mut resources = super::super::pdf_resources::ResourceMaps::default();
        resources
            .color_spaces
            .insert(b"CS1".to_vec(), PdfColorSpace::Rgb);
        let lowered = lower_full(
            b"BI /W 1 /H 1 /BPC 8 /CS /CS1 ID \x00\xff\x00 EI",
            &resources,
            1,
        )
        .expect("inline image with resource colour space");
        assert_eq!(lowered.images.len(), 1);
        let spec = &lowered.images[0].1;
        assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
        assert_eq!(spec.data, vec![0, 255, 0]);
    }

    #[test]
    fn pdf_page_content_registers_inline_and_xobject_image_ids_without_collision() {
        let (document, page_id) = {
            let mut document = torcular_syntax::Document::with_version("1.7");
            let pages_id = document.new_object_id();
            let image_id = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                vec![64],
            ));
            let content_id = document.add_object(Stream::new(
                dictionary! {},
                b"BI /W 1 /H 1 /BPC 8 /CS /G ID \x80 EI /Im1 Do".to_vec(),
            ));
            let page_id = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => content_id,
                "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => image_id } },
            });
            document.objects.insert(
                pages_id,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages",
                    "Kids" => vec![page_id.into()],
                    "Count" => 1,
                }),
            );
            let catalog_id = document.add_object(dictionary! {
                "Type" => "Catalog",
                "Pages" => pages_id,
            });
            document.trailer.set("Root", catalog_id);
            (document, page_id)
        };
        let content = pdf_page_content(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("page content");
        assert_eq!(content.images().len(), 2);
        let mut ids: Vec<u32> = content.images().iter().map(|(id, _)| *id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
        let bytes = content.encode().expect("encode");
        let decoded = PageContent::decode(&bytes).expect("decode");
        let mut vm = Vm::<()>::default();
        decoded.restore_vm(&mut vm).expect("restore");
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let show_ids: Vec<u32> = vm
            .host_commands()
            .iter()
            .filter(|command| command.opcode_name() == Some("show_image"))
            .map(|command| command.args[0] as u32)
            .collect();
        assert_eq!(show_ids.len(), 2);
        let mut sorted = show_ids.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![1, 2]);
    }

    #[test]
    fn xobject_image_resolves_resource_colour_space_and_icc_components() {
        let icc = Stream::new(dictionary! { "N" => 3 }, Vec::new());
        let icc_object = Object::Array(vec![Object::Name("ICCBased".into()), Object::Stream(icc)]);
        let (document, page_id) = {
            let mut document = torcular_syntax::Document::with_version("1.7");
            let pages_id = document.new_object_id();
            let image_id = document.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => 1,
                    "Height" => 1,
                    "ColorSpace" => "CS1",
                    "BitsPerComponent" => 8,
                },
                vec![10, 20, 30],
            ));
            let content_id = document.add_object(Stream::new(dictionary! {}, b"/Im1 Do".to_vec()));
            let page_id = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => content_id,
                "Resources" => dictionary! {
                    "ColorSpace" => dictionary! { "CS1" => icc_object },
                    "XObject" => dictionary! { "Im1" => image_id },
                },
            });
            document.objects.insert(
                pages_id,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages",
                    "Kids" => vec![page_id.into()],
                    "Count" => 1,
                }),
            );
            let catalog_id = document.add_object(dictionary! {
                "Type" => "Catalog",
                "Pages" => pages_id,
            });
            document.trailer.set("Root", catalog_id);
            (document, page_id)
        };
        let (resources, _, images) = build_page_resources(&document, page_id);
        assert!(resources.images.contains_key(b"Im1".as_slice()));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].1.components, 3);
        assert_eq!(images[0].1.data, vec![10, 20, 30]);
    }

    struct FakeRasterizer {
        result: Option<(u32, u32, Vec<u8>)>,
    }

    impl torcular_display::ImageRasterizer for FakeRasterizer {
        fn decode(
            &self,
            image: &torcular_display::ImageData,
            _intent: u8,
            _bpc: torcular_display::Bpc,
        ) -> Option<(u32, u32, Vec<u8>)> {
            assert_eq!((image.width, image.height), (2, 2));
            self.result.clone()
        }
    }

    fn dct_page_document() -> (torcular_syntax::Document, ObjectId) {
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            vec![0xff, 0xd8, 0xff, 0xd9],
        ));
        let content_id = document.add_object(Stream::new(dictionary! {}, b"/Im1 Do".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => image_id } },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        (document, page_id)
    }

    #[test]
    fn rasterizer_page_content_predecodes_xobject_images_to_raw_rgba() {
        let (document, page_id) = dct_page_document();
        let rgba: Vec<u8> = (1..=24).collect();
        let rasterizer = FakeRasterizer {
            result: Some((3, 2, rgba.clone())),
        };
        let content = pdf_page_content_with_rasterizer(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
            &rasterizer,
        )
        .expect("rasterized page content");
        assert_eq!(content.images().len(), 1);
        let spec = &content.images()[0].1;
        assert_eq!((spec.width, spec.height, spec.components), (3, 2, 4));
        assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(spec.data, rgba);
    }

    #[test]
    fn rasterizer_page_content_falls_back_to_compressed_spec_on_decode_failure() {
        let (document, page_id) = dct_page_document();
        let rasterizer = FakeRasterizer { result: None };
        let content = pdf_page_content_with_rasterizer(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
            &rasterizer,
        )
        .expect("fallback page content");
        assert_eq!(content.images().len(), 1);
        let spec = &content.images()[0].1;
        assert_eq!((spec.width, spec.height, spec.components), (2, 2, 3));
        assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Dct);
        assert_eq!(spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);

        let plain = pdf_page_content(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("plain page content");
        let plain_spec = &plain.images()[0].1;
        assert_eq!(plain_spec.filter, crate::ps_vm::ImageFilter::Dct);
        assert_eq!(plain_spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);
    }

    #[test]
    fn xobject_indexed_and_lab_images_convert_to_device_samples() {
        let indexed = Object::Array(vec![
            Object::Name("Indexed".into()),
            Object::Name("DeviceRGB".into()),
            Object::Integer(1),
            Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
        ]);
        let lab = Object::Array(vec![
            Object::Name("Lab".into()),
            Object::Dictionary(dictionary! {
                "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
                "Range" => vec![
                    (-100).into(),
                    100.into(),
                    (-100).into(),
                    100.into()
                ],
            }),
        ]);
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let indexed_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 1,
                "ColorSpace" => "CSIdx",
                "BitsPerComponent" => 8,
            },
            vec![0, 1],
        ));
        let lab_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "CSLab",
                "BitsPerComponent" => 8,
            },
            vec![255, 0, 0],
        ));
        let content_id =
            document.add_object(Stream::new(dictionary! {}, b"/ImIdx Do /ImLab Do".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! { "CSIdx" => indexed, "CSLab" => lab },
                "XObject" => dictionary! { "ImIdx" => indexed_id, "ImLab" => lab_id },
            },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);

        let (resources, _, images) = build_page_resources(&document, page_id);
        let indexed_spec = &images
            .iter()
            .find(|(id, _)| Some(id) == resources.images.get(b"ImIdx".as_slice()))
            .expect("indexed image")
            .1;
        assert_eq!(
            (
                indexed_spec.width,
                indexed_spec.height,
                indexed_spec.components
            ),
            (2, 1, 3)
        );
        assert_eq!(indexed_spec.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(indexed_spec.data, vec![255, 0, 0, 0, 0, 255]);

        let lab_spec = &images
            .iter()
            .find(|(id, _)| Some(id) == resources.images.get(b"ImLab".as_slice()))
            .expect("lab image")
            .1;
        let expected_rgba = crate::interp::lab_to_rgba(&[100.0, -128.0, -128.0]);
        let expected: Vec<u8> = expected_rgba
            .iter()
            .take(3)
            .map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
            .collect();
        assert_eq!(
            (lab_spec.width, lab_spec.height, lab_spec.components),
            (1, 1, 3)
        );
        assert_eq!(lab_spec.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(lab_spec.data, expected);
    }
}
