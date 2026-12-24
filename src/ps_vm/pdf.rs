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
use torcular_syntax::lopdf::{Dictionary, Object};

use torcular_syntax::{Document, ObjectId};

use super::pdf_resources::{
    build_page_resources, build_page_resources_with_annotations, inline_image_spec,
    merged_page_resources, rasterizer_inline_image, resolve_inline_color_space, ExtGState,
    PdfAnnotationAppearance, PdfColorSpace, PdfForm, PdfPatternResource, PdfResourceProvider,
    PdfShadingResource, PdfType3Font,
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

#[derive(Clone)]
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
    render_mode: u8,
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
            render_mode: 0,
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

    fn reset_matrices(&mut self) {
        self.a = 1.0;
        self.b = 0.0;
        self.c = 0.0;
        self.d = 1.0;
        self.e = 0.0;
        self.f = 0.0;
        self.line_a = 1.0;
        self.line_b = 0.0;
        self.line_c = 0.0;
        self.line_d = 1.0;
        self.line_e = 0.0;
        self.line_f = 0.0;
    }

    fn set_font(&mut self, id: u32, size: f32, metrics: FontMetrics) {
        self.size = size;
        self.font = Some((id, metrics));
    }

    fn set_render_mode(&mut self, value: f32) {
        if (0.0..=7.0).contains(&value) {
            self.render_mode = value as u8;
        }
    }

    fn set_char_spacing(&mut self, value: f32) {
        self.char_spacing = value;
    }

    fn set_word_spacing(&mut self, value: f32) {
        self.word_spacing = value;
    }

    fn set_scale(&mut self, value: f32) {
        self.scale = value;
    }

    fn set_leading(&mut self, value: f32) {
        self.leading = value;
    }

    fn next_line(&mut self) {
        let leading = self.leading;
        self.translate(0.0, -leading);
    }

    fn adjust_tj(&mut self, adjustment: f32) {
        let tx = -adjustment / 1000.0 * self.size * self.scale / 100.0;
        self.e += tx * self.a;
        self.f += tx * self.b;
    }

    fn set_quote_spacing(&mut self, word: f32, character: f32) {
        self.word_spacing = word;
        self.char_spacing = character;
    }

    fn font_id(&self) -> Option<u32> {
        self.font.as_ref().map(|(id, _)| *id)
    }

    fn split_codes(&self, bytes: &[u8]) -> Vec<u32> {
        match self.font.as_ref() {
            Some((_, metrics)) => metrics.split_codes(bytes).collect(),
            None => bytes.iter().map(|byte| u32::from(*byte)).collect(),
        }
    }

    fn code_bytes(&self) -> u8 {
        self.font
            .as_ref()
            .map_or(1, |(_, metrics)| metrics.code_bytes())
    }

    fn render_mode(&self) -> u8 {
        self.render_mode
    }

    fn width_for_code(&self, code: u32) -> f32 {
        self.font
            .as_ref()
            .map_or(0.0, |(_, metrics)| metrics.width_for_code(code))
    }

    fn advance_type3_code(&mut self, code: u32, width: f32) {
        let code_bytes = self.code_bytes();
        self.advance_one(code, code_bytes, false, width);
    }

    fn type3_matrix(&self, fm: [f32; 6]) -> Matrix {
        let size = f64::from(self.size);
        let glyph_to_text = Matrix::new(
            f64::from(fm[0]) * size,
            f64::from(fm[1]) * size,
            f64::from(fm[2]) * size,
            f64::from(fm[3]) * size,
            f64::from(fm[4]) / 1000.0 * size,
            f64::from(fm[5]) / 1000.0 * size,
        );
        let pen = Matrix::new(f64::from(self.scale) / 100.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        let text_matrix = Matrix::new(
            f64::from(self.a),
            f64::from(self.b),
            f64::from(self.c),
            f64::from(self.d),
            f64::from(self.e),
            f64::from(self.f),
        );
        glyph_to_text.then(pen).then(text_matrix)
    }

    fn enter_type3(&mut self) {
        self.reset_matrices();
        self.font = None;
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

    fn advance_one(&mut self, code: u32, code_bytes: u8, vertical: bool, width: f32) {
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

    fn advance(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some((_, metrics)) = &self.font else {
            return Err("pdf text uses show before a resolved Tf".to_string());
        };
        let code_bytes = metrics.code_bytes();
        let vertical = metrics.is_vertical();
        let size = self.size;
        let scale = self.scale;
        let char_spacing = self.char_spacing;
        let word_spacing = self.word_spacing;
        let [a, b, c, d] = [self.a, self.b, self.c, self.d];
        let mut e = self.e;
        let mut f = self.f;
        for code in metrics.split_codes(bytes) {
            let width = metrics.width_for_code(code);
            let word = if code_bytes == 1 && code == 0x20 {
                word_spacing
            } else {
                0.0
            };
            let advance = if vertical {
                width * size + char_spacing + word
            } else {
                (width * size + char_spacing + word) * scale / 100.0
            };
            if vertical {
                e += advance * c;
                f += advance * d;
            } else {
                e += advance * a;
                f += advance * b;
            }
        }
        self.e = e;
        self.f = f;
        Ok(())
    }

    fn show_simple(&mut self, bytes: &[u8], out: &mut String) -> Result<(), String> {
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
    state: &mut LowerState,
    provider: &P,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<bool, String>
where
    P: PdfResourceProvider + ?Sized,
{
    let operator = operation.operator.as_ref();
    match operator {
        "BT" => {
            exact(operator, &operation.operands, 0)?;
            state.text.reset_matrices();
            state.text.write_matrix(out);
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
            state.record_font(id, &metrics);
            state.text.set_font(id, size, metrics);
            write_numbers(out, &[id as f32, size]);
            out.push_str("setfontsize setfontid\n");
        }
        "Tr" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.text.set_render_mode(value);
            write_numbers(out, &[value]);
            out.push_str("settextrendermode\n");
        }
        "Tc" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.text.set_char_spacing(value);
            write_numbers(out, &[value]);
            out.push_str("setcharspacing\n");
        }
        "Tw" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.text.set_word_spacing(value);
            write_numbers(out, &[value]);
            out.push_str("setwordspacing\n");
        }
        "Tz" => {
            let value = exact(operator, &operation.operands, 1)?[0];
            state.text.set_scale(value);
            write_numbers(out, &[value]);
            out.push_str("sethorizontalscale\n");
        }
        "TL" => {
            state
                .text
                .set_leading(exact(operator, &operation.operands, 1)?[0]);
        }
        "Tm" => {
            let values = exact(operator, &operation.operands, 6)?;
            state.text.set_matrix(&values);
            state.text.write_matrix(out);
        }
        "Td" => {
            let values = exact(operator, &operation.operands, 2)?;
            state.text.translate(values[0], values[1]);
            state.text.write_matrix(out);
        }
        "TD" => {
            let values = exact(operator, &operation.operands, 2)?;
            state.text.set_leading(-values[1]);
            state.text.translate(values[0], values[1]);
            state.text.write_matrix(out);
        }
        "T*" => {
            exact(operator, &operation.operands, 0)?;
            state.text.next_line();
            state.text.write_matrix(out);
        }
        "Tj" => {
            let [value] = operation.operands.as_slice() else {
                return Err("pdf operator \"Tj\" expects one string".to_string());
            };
            let bytes = operand_string(operator, value)?;
            state.show_bytes(&bytes, provider, out, inline)?;
        }
        "TJ" => {
            let [Object::Array(items)] = operation.operands.as_slice() else {
                return Err("pdf operator \"TJ\" expects an array".to_string());
            };
            for item in items {
                match item {
                    Object::String(value, _) => {
                        let bytes = value.as_slice();
                        state.show_bytes(bytes, provider, out, inline)?;
                    }
                    Object::Integer(_) | Object::Real(_) => {
                        let adjustment = operand_number(operator, item)?;
                        state.text.adjust_tj(adjustment);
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
            state.text.next_line();
            let bytes = operand_string(operator, value)?;
            state.show_bytes(&bytes, provider, out, inline)?;
        }
        "\"" => {
            let [word, character, value] = operation.operands.as_slice() else {
                return Err("pdf operator '\"' expects aw ac string".to_string());
            };
            let word = operand_number(operator, word)?;
            let character = operand_number(operator, character)?;
            state.text.set_quote_spacing(word, character);
            write_numbers(out, &[word]);
            out.push_str("setwordspacing\n");
            write_numbers(out, &[character]);
            out.push_str("setcharspacing\n");
            state.text.next_line();
            let bytes = operand_string(operator, value)?;
            state.show_bytes(&bytes, provider, out, inline)?;
        }
        other => return Err(format!("pdf text operator {other:?} is not lowered yet")),
    }
    Ok(true)
}

#[derive(Clone)]
struct GStateEntry {
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    ctm: Matrix,
    stream_ctm: Matrix,
    text: TextState,
    barrier: bool,
}

struct LowerState {
    text: TextState,
    fill_space: PdfColorSpace,
    stroke_space: PdfColorSpace,
    space_stack: Vec<GStateEntry>,
    ctm: Matrix,
    stream_ctm: Matrix,
    shadings: BTreeMap<u32, VmShading>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    next_image_id: u32,
    form_depth: u8,
    type3_depth: u8,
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
            type3_depth: 0,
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

    fn restore_gstate(&mut self, entry: GStateEntry) {
        self.fill_space = entry.fill_space;
        self.stroke_space = entry.stroke_space;
        self.ctm = entry.ctm;
        self.stream_ctm = entry.stream_ctm;
        self.text = entry.text;
    }

    fn push_gstate(&mut self, out: &mut String, barrier: bool) {
        self.space_stack.push(GStateEntry {
            fill_space: self.fill_space.clone(),
            stroke_space: self.stroke_space.clone(),
            ctm: self.ctm,
            stream_ctm: self.stream_ctm,
            text: self.text.clone(),
            barrier,
        });
        out.push_str("gsave\n");
    }

    fn pop_gstate(&mut self, out: &mut String) {
        match self.space_stack.last() {
            Some(entry) if entry.barrier => {}
            Some(_) => {
                let entry = self.space_stack.pop().expect("checked above");
                self.restore_gstate(entry);
                out.push_str("grestore\n");
            }
            None => out.push_str("grestore\n"),
        }
    }

    fn end_isolated_gstate(&mut self, out: &mut String) {
        while self.space_stack.last().is_some_and(|entry| !entry.barrier) {
            self.space_stack.pop();
            out.push_str("grestore\n");
        }
        if let Some(entry) = self.space_stack.pop() {
            if entry.barrier {
                self.restore_gstate(entry);
            }
            out.push_str("grestore\n");
        }
    }

    fn apply_matrix(&mut self, matrix: Matrix, out: &mut String) {
        write_numbers(
            out,
            &[
                matrix.a as f32,
                matrix.b as f32,
                matrix.c as f32,
                matrix.d as f32,
                matrix.e as f32,
                matrix.f as f32,
            ],
        );
        out.push_str("concat\n");
        self.ctm = matrix.then(self.ctm);
    }

    fn show_bytes<P>(
        &mut self,
        bytes: &[u8],
        provider: &P,
        out: &mut String,
        inline: Option<&InlineRaster<'_, '_>>,
    ) -> Result<(), String>
    where
        P: PdfResourceProvider + ?Sized,
    {
        let Some(font_id) = self.text.font_id() else {
            return Err("pdf text uses show before a resolved Tf".to_string());
        };
        if let Some(type3) = provider.type3_font(font_id) {
            let codes = self.text.split_codes(bytes);
            let had_codes = !codes.is_empty();
            for code in codes {
                if self.text.render_mode() != 3 {
                    self.paint_type3_glyph(type3, code, provider, out, inline)?;
                }
                let width = self.text.width_for_code(code);
                self.text.advance_type3_code(code, width);
            }
            if had_codes {
                self.text.write_matrix(out);
            }
            return Ok(());
        }
        self.text.show_simple(bytes, out)
    }

    fn paint_type3_glyph<P>(
        &mut self,
        font: &PdfType3Font,
        code: u32,
        provider: &P,
        out: &mut String,
        inline: Option<&InlineRaster<'_, '_>>,
    ) -> Result<(), String>
    where
        P: PdfResourceProvider + ?Sized,
    {
        if self.type3_depth >= 8 {
            return Err("pdf Type3 glyph nesting is too deep".to_string());
        }
        let Some(data) = font.charproc(code) else {
            return Ok(());
        };
        let delta = self.text.type3_matrix(font.font_matrix);
        self.push_gstate(out, true);
        self.apply_matrix(delta, out);
        self.stream_ctm = self.ctm;
        self.text.enter_type3();
        self.type3_depth += 1;
        let result = if let Some(resources) = &font.resources {
            let child_inline;
            let scope = if let (Some(parent), Some(raw)) = (inline, font.raw_resources.as_ref()) {
                child_inline = InlineRaster {
                    document: parent.document,
                    resources: raw.clone(),
                    rasterizer: parent.rasterizer,
                };
                Some(&child_inline)
            } else {
                None
            };
            lower_operations(data, resources, self, out, scope)
        } else {
            lower_operations(data, provider, self, out, inline)
        };
        self.type3_depth -= 1;
        self.end_isolated_gstate(out);
        result
    }

    fn new_for_page(ctm: Matrix, next_image_id: u32) -> Self {
        let mut state = Self::default();
        state.ctm = ctm;
        state.stream_ctm = ctm;
        state.next_image_id = next_image_id;
        state
    }

    fn into_output(self, source: String) -> LowerOutput {
        LowerOutput {
            source,
            fonts: self.fonts,
            images: self.images,
            shadings: self.shadings.into_iter().collect(),
        }
    }

    fn record_font(&mut self, id: u32, metrics: &FontMetrics) {
        if !self.fonts.iter().any(|(candidate, _)| *candidate == id) {
            self.fonts.push((id, metrics.clone()));
        }
    }

    fn register_image(&mut self, image: ImageSpec) -> u32 {
        let id = self.next_image_id;
        self.next_image_id = self.next_image_id.saturating_add(1);
        self.images.push((id, image));
        id
    }

    fn apply_annotation_placement(&mut self, placement: [f32; 6], out: &mut String) {
        let matrix = Matrix::new(
            f64::from(placement[0]),
            f64::from(placement[1]),
            f64::from(placement[2]),
            f64::from(placement[3]),
            f64::from(placement[4]),
            f64::from(placement[5]),
        );
        write_numbers(out, &placement);
        out.push_str("concat\n");
        self.ctm = matrix.then(self.ctm);
        self.stream_ctm = self.ctm;
    }

    fn reset_for_annotation(&mut self) {
        self.text = TextState::default();
        self.fill_space = PdfColorSpace::Gray;
        self.stroke_space = PdfColorSpace::Gray;
        self.space_stack.clear();
        self.ctm = Matrix::IDENTITY;
        self.stream_ctm = Matrix::IDENTITY;
        self.type3_depth = 0;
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
            return lower_text_operation(operation, state, provider, out, inline).map(|_| ());
        }
        _ => {}
    }
    match operator {
        "q" => {
            exact(operator, &operation.operands, 0)?;
            state.push_gstate(out, false);
        }
        "Q" => {
            exact(operator, &operation.operands, 0)?;
            state.pop_gstate(out);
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
        "d0" | "d1" => {
            // Type3 glyph metrics operators describe width/bbox only; they
            // paint nothing and are skipped while executing a CharProc.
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
            let id = state.register_image(image);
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
    state.push_gstate(out, true);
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
    state.end_isolated_gstate(out);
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
    lower_full_with_ctm_and_annotations(data, provider, next_image_id, inline, ctm, &[])
}

const ANNOTATION_DEFAULT_STATE: &str = "0 setfillgray\n0 setstrokegray\n1 setlinewidth\n0 setlinecap\n0 setlinejoin\n10 setmiterlimit\n[] 0 setdash\n0 setflat\nfalse setoverprint\nfalse setstrokeadjust\n1 setfillalpha\n1 setstrokealpha\n0 setblendmode\n0 settextrendermode\n0 setcharspacing\n0 setwordspacing\n100 sethorizontalscale\n1 0 0 1 0 0 settextmatrix\n0 setfontsize\n0 setfontid\n";

fn lower_annotation_appearances(
    annotations: &[PdfAnnotationAppearance],
    state: &mut LowerState,
    out: &mut String,
    inline: Option<&InlineRaster<'_, '_>>,
) -> Result<(), String> {
    for annotation in annotations {
        state.reset_for_annotation();
        state.push_gstate(out, true);
        out.push_str(ANNOTATION_DEFAULT_STATE);
        let [x0, y0, x1, y1] = annotation.rect;
        write_numbers(out, &[x0, y0, x1 - x0, y1 - y0]);
        out.push_str("rect clip newpath\n");
        state.apply_annotation_placement(annotation.placement, out);
        let result = lower_form(&annotation.form, state, out, inline);
        state.end_isolated_gstate(out);
        result?;
    }
    Ok(())
}

fn lower_full_with_ctm_and_annotations<P>(
    data: &[u8],
    provider: &P,
    next_image_id: u32,
    inline: Option<&InlineRaster<'_, '_>>,
    ctm: Matrix,
    annotations: &[PdfAnnotationAppearance],
) -> Result<LowerOutput, String>
where
    P: PdfResourceProvider + ?Sized,
{
    let mut state = LowerState::new_for_page(ctm, next_image_id);
    let mut out = String::new();
    let wrap_page = !annotations.is_empty();
    if wrap_page {
        state.push_gstate(&mut out, true);
    }
    let result = lower_operations(data, provider, &mut state, &mut out, inline);
    if wrap_page {
        state.end_isolated_gstate(&mut out);
    }
    result?;
    if wrap_page {
        lower_annotation_appearances(annotations, &mut state, &mut out, inline)?;
    }
    Ok(state.into_output(out))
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
    let (resources, fonts, mut images, annotations) = match rasterizer {
        Some(rasterizer) => {
            build_page_resources_with_annotations(document, page_id, Some(rasterizer))?
        }
        None => build_page_resources_with_annotations(document, page_id, None)?,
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
    let lowered = lower_full_with_ctm_and_annotations(
        &content,
        &resources,
        next_image_id,
        inline_scope.as_ref(),
        initial_matrix,
        &annotations,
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

pub(crate) fn find_font_dict<'a>(
    document: &'a Document,
    dicts: &[&'a Dictionary],
    name: &[u8],
) -> Option<&'a Dictionary> {
    for dict in dicts {
        let Ok(fonts_object) = dict.get_deref(b"Font", document) else {
            continue;
        };
        let Ok(fonts) = fonts_object.as_dict() else {
            continue;
        };
        let Some(entry) = fonts.get_opt(name) else {
            continue;
        };
        if let Ok(dict) = document
            .dereference(entry)
            .map(|(_, object)| object)
            .unwrap_or(entry)
            .as_dict()
        {
            return Some(dict);
        }
    }
    None
}

pub(crate) fn annotation_need_appearances(document: &Document) -> bool {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", document).ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|acroform| acroform.get_opt(b"NeedAppearances"))
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false)
}

pub(crate) fn annotation_rect(
    document: &Document,
    annotation: &Dictionary,
) -> Option<torcular_layout::Rect> {
    let array = annotation
        .get_deref(b"Rect", document)
        .ok()?
        .as_array()
        .ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return None;
    }
    let left = f64::from(values[0].min(values[2]));
    let bottom = f64::from(values[1].min(values[3]));
    let right = f64::from(values[0].max(values[2]));
    let top = f64::from(values[1].max(values[3]));
    Some(torcular_layout::Rect::new(
        crate::to_micro(left),
        crate::to_micro(bottom),
        crate::to_micro(right),
        crate::to_micro(top),
    ))
}

pub(crate) fn annotation_bbox(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<[f32; 4]> {
    let values = stream
        .dict
        .get_deref(b"BBox", document)
        .ok()?
        .as_array()
        .ok()?;
    if values.len() != 4 {
        return None;
    }
    let mut bbox = [0.0f32; 4];
    for (slot, value) in bbox.iter_mut().zip(values.iter()) {
        *slot = document
            .dereference(value)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?;
    }
    Some(bbox)
}

pub(crate) fn annotation_stream_matrix(
    document: &Document,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<[f32; 6]> {
    let values = stream
        .dict
        .get_deref(b"Matrix", document)
        .ok()?
        .as_array()
        .ok()?;
    if values.len() != 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (slot, value) in matrix.iter_mut().zip(values.iter()) {
        *slot = document
            .dereference(value)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?;
    }
    Some(matrix)
}

pub(crate) fn page_rotation(document: &Document, page_id: ObjectId) -> i32 {
    let mut current = Some(page_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 64 {
            break;
        }
        depth += 1;
        let Ok(page) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(rotate) = page.get_deref(b"Rotate", document) {
            if let Ok(value) = rotate.as_i64() {
                let normalized = value.rem_euclid(360);
                return if normalized % 90 == 0 {
                    normalized as i32
                } else {
                    0
                };
            }
        }
        current = page
            .get_opt(b"Parent")
            .and_then(|object| object.as_reference().ok());
    }
    0
}

pub(crate) fn transform_annotation_bbox(
    bbox: torcular_layout::Rect,
    matrix: crate::Matrix,
) -> torcular_layout::Rect {
    let corners = [
        matrix.apply(torcular_layout::Point::new(bbox.left, bbox.bottom)),
        matrix.apply(torcular_layout::Point::new(bbox.left, bbox.top)),
        matrix.apply(torcular_layout::Point::new(bbox.right, bbox.bottom)),
        matrix.apply(torcular_layout::Point::new(bbox.right, bbox.top)),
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
    torcular_layout::Rect::new(
        crate::round_to_i64(left),
        crate::round_to_i64(bottom),
        crate::round_to_i64(right),
        crate::round_to_i64(top),
    )
}

fn annotation_field_type<'a>(
    document: &'a Document,
    annotation: &'a Dictionary,
) -> Option<&'a [u8]> {
    let mut current = Some(annotation);
    for _ in 0..32 {
        let dict = current?;
        if let Some(name) = dict.get_opt(b"FT").and_then(|object| object.as_name().ok()) {
            return Some(name);
        }
        current = dict
            .get_deref(b"Parent", document)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
}

pub(crate) fn annotation_has_generated_widget(
    document: &Document,
    annotation: &Dictionary,
) -> bool {
    annotation_field_type(document, annotation).is_some_and(|field_type| {
        field_type == b"Tx" || field_type == b"Btn" || field_type == b"Ch"
    })
}

pub(crate) fn annotation_needs_generated_appearance(
    document: &Document,
    annotation: &Dictionary,
) -> bool {
    if annotation_has_generated_widget(document, annotation) {
        return true;
    }
    let subtype = annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok());
    subtype.is_some_and(|subtype| {
        subtype == b"Text"
            || subtype == b"FreeText"
            || subtype == b"Ink"
            || subtype == b"Redact"
            || subtype == b"Highlight"
            || subtype == b"Underline"
            || subtype == b"Squiggly"
            || subtype == b"StrikeOut"
            || subtype == b"Square"
            || subtype == b"Circle"
    })
}

fn annotation_appearance_state(document: &Document, annotation: &Dictionary) -> Option<Vec<u8>> {
    if let Some(name) = annotation
        .get_opt(b"AS")
        .and_then(|object| object.as_name().ok())
    {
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
            Ok(Object::String(bytes, _)) if !bytes.is_empty() => return Some(bytes.to_vec()),
            _ => {}
        }
        current = dict
            .get_deref(b"Parent", document)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
}

fn annotation_deref_stream<'a>(
    document: &'a Document,
    object: &'a Object,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    match object {
        Object::Stream(stream) => Some(stream),
        Object::Reference(id) => document.get_object(*id).and_then(Object::as_stream).ok(),
        _ => None,
    }
}

pub(crate) fn annotation_normal_appearance_stream<'a>(
    document: &'a Document,
    annotation: &'a Dictionary,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    let appearance = annotation.get_deref(b"AP", document).ok()?.as_dict().ok()?;
    let normal = appearance.get_deref(b"N", document).ok()?;
    match normal {
        Object::Dictionary(states) => match annotation_appearance_state(document, annotation) {
            Some(state) => states
                .get(state.as_slice())
                .ok()
                .and_then(|value| annotation_deref_stream(document, value)),
            None => states
                .get_opt(b"Off")
                .and_then(|value| annotation_deref_stream(document, value))
                .or_else(|| {
                    states
                        .iter()
                        .find_map(|(_, value)| annotation_deref_stream(document, value))
                }),
        },
        _ => annotation_deref_stream(document, normal),
    }
}

pub(crate) fn annotation_hidden_by_oc(
    document: &Document,
    annotation: &Dictionary,
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
) -> bool {
    let Some(object) = annotation.get_opt(b"OC") else {
        return false;
    };
    !annotation_oc_visible(document, object, states, hidden_names, 0)
}

fn annotation_oc_visible(
    document: &Document,
    object: &Object,
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
    level: usize,
) -> bool {
    if level > 32 {
        return true;
    }
    if let Object::Array(array) = object {
        return annotation_ve_visible(document, array, states, hidden_names, level + 1);
    }
    let id = object.as_reference().ok();
    let resolved = match object {
        Object::Reference(_) => document.dereference(object).ok().map(|(_, value)| value),
        other => Some(other),
    };
    let Some(resolved) = resolved else {
        return true;
    };
    let Ok(dict) = resolved.as_dict() else {
        return true;
    };
    let node_type = dict
        .get_opt(b"Type")
        .and_then(|object| object.as_name().ok());
    if node_type == Some(b"OCMD") {
        if let Some(expression) = dict
            .get_opt(b"VE")
            .and_then(|object| object.as_array().ok())
        {
            return annotation_ve_visible(document, expression, states, hidden_names, level + 1);
        }
        let policy = dict
            .get_opt(b"P")
            .and_then(|object| object.as_name().ok())
            .unwrap_or(b"AnyOn");
        let member_states = dict
            .get_opt(b"OCGs")
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|object| object.as_reference().ok())
                    .map(|member| states.get(&member).copied().unwrap_or(true))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if member_states.is_empty() {
            return true;
        }
        let any_on = member_states.iter().any(|on| *on);
        let all_on = member_states.iter().all(|on| *on);
        return match policy {
            b"AllOn" => all_on,
            b"AnyOff" => member_states.iter().any(|on| !*on),
            b"AllOff" => member_states.iter().all(|on| !*on),
            _ => any_on,
        };
    }
    if let Some(id) = id {
        if let Some(visible) = states.get(&id) {
            return *visible;
        }
    }
    if let Some(name) = dict
        .get_opt(b"Name")
        .and_then(|object| object.as_str().ok())
    {
        if hidden_names.contains(name) {
            return false;
        }
    }
    true
}

fn annotation_ve_visible(
    document: &Document,
    expression: &[Object],
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
    level: usize,
) -> bool {
    if level > 32 {
        return false;
    }
    let Some(operator) = expression.first().and_then(|object| object.as_name().ok()) else {
        return false;
    };
    if operator == b"Not" {
        return expression
            .get(1)
            .map(|item| !annotation_oc_visible(document, item, states, hidden_names, level + 1))
            .unwrap_or(false);
    }
    if operator != b"Or" && operator != b"And" {
        return false;
    }
    let mut value = None;
    for item in &expression[1..] {
        let visible = annotation_oc_visible(document, item, states, hidden_names, level + 1);
        value = Some(match value {
            None => visible,
            Some(current) if operator == b"Or" => current || visible,
            Some(current) => current && visible,
        });
    }
    value.unwrap_or(false)
}
