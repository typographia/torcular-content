//! PDF content-stream lowering to the shared PostScript VM.
//!
//! Supports path construction/painting, graphics-state stack, line state,
//! dash, matrix concatenation, device colours, resource colour spaces
//! (`cs`/`CS`/`sc`/`scn`/`SC`/`SCN`), ExtGState (`gs`), simple (one-byte)
//! text with host-supplied glyph metrics, image XObjects and Form XObjects
//! (inlined with an implicit `q`/`Q`).  Alpha and blend-mode ExtGState entries
//! are parsed but not lowerable because the shared IR has no operator for
//! them; those pages still lower with the other ExtGState fields applied.

mod api;
pub use api::{
    compile_pdf_content, compile_pdf_content_with_fonts, compile_pdf_content_with_resources,
    lower_pdf_content_to_ps, lower_pdf_content_with_fonts, lower_pdf_content_with_resources,
    pdf_page_content, pdf_page_content_with_rasterizer,
};
pub(crate) use api::{
    lower_full, lower_full_with_ctm, lower_full_with_ctm_and_annotations, lower_with_fonts,
    lower_with_provider, LowerOutput,
};

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::Object;
use torcular_syntax::{Document, ObjectId};

#[cfg(test)]
use super::pdf_resources::build_page_resources;
use super::pdf_resources::{
    build_page_resources_with_annotations, inline_image_spec, merged_page_resources,
    page_transparency_group, rasterizer_inline_image, resolve_inline_color_space, ExtGState,
    PdfAnnotationAppearance, PdfColorSpace, PdfForm, PdfFormGroup, PdfPatternResource,
    PdfResourceProvider, PdfShadingResource, PdfSoftMaskSource, PdfTilingPattern, PdfType3Font,
    ResourceMaps,
};
use crate::ps_ir::PsProgram;
use crate::ps_vm::{
    blend_mode_code, compile_program, parse_ps_program, ContextRegisters, FontMetrics,
    HostCommandOpcode, ImageSpec, PageContent, StepOutcome, Vm, VmMode, VmPattern, VmShading,
    VmSoftMask, VmTileCommand, VmTileStyle, TILE_PATTERN_MAX_COMMANDS,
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
    page_maps: Option<&ResourceMaps>,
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
            out.push_str("endtext\n");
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
            state.show_bytes(&bytes, provider, page_maps, out, inline)?;
        }
        "TJ" => {
            let [Object::Array(items)] = operation.operands.as_slice() else {
                return Err("pdf operator \"TJ\" expects an array".to_string());
            };
            for item in items {
                match item {
                    Object::String(value, _) => {
                        let bytes = value.as_slice();
                        state.show_bytes(bytes, provider, page_maps, out, inline)?;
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
            state.show_bytes(&bytes, provider, page_maps, out, inline)?;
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
            state.show_bytes(&bytes, provider, page_maps, out, inline)?;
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
    soft_mask: Option<u32>,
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
    patterns: BTreeMap<u32, VmPattern>,
    soft_masks: Vec<(u32, VmSoftMask)>,
    fonts: Vec<(u32, FontMetrics)>,
    images: Vec<(u32, ImageSpec)>,
    next_image_id: u32,
    next_soft_mask_id: u32,
    form_depth: u8,
    type3_depth: u8,
    pattern_depth: u8,
    soft_mask_depth: u8,
    active_soft_mask: Option<u32>,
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
            patterns: BTreeMap::new(),
            soft_masks: Vec::new(),
            fonts: Vec::new(),
            images: Vec::new(),
            next_image_id: 1,
            next_soft_mask_id: 1,
            form_depth: 0,
            type3_depth: 0,
            pattern_depth: 0,
            soft_mask_depth: 0,
            active_soft_mask: None,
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

    fn record_pattern(&mut self, id: u32, pattern: &VmPattern) -> Result<(), String> {
        if let Some(existing) = self.patterns.get(&id) {
            if existing != pattern {
                return Err(format!("pdf tiling pattern id {id} is registered twice"));
            }
        } else {
            self.patterns.insert(id, pattern.clone());
        }
        Ok(())
    }

    fn register_soft_mask(&mut self, mask: VmSoftMask) -> u32 {
        let id = self.next_soft_mask_id;
        self.next_soft_mask_id = self.next_soft_mask_id.saturating_add(1);
        self.soft_masks.push((id, mask));
        id
    }

    fn restore_gstate(&mut self, entry: GStateEntry) {
        self.fill_space = entry.fill_space;
        self.stroke_space = entry.stroke_space;
        self.ctm = entry.ctm;
        self.stream_ctm = entry.stream_ctm;
        self.text = entry.text;
        self.active_soft_mask = entry.soft_mask;
    }

    fn push_gstate(&mut self, out: &mut String, barrier: bool) {
        self.space_stack.push(GStateEntry {
            fill_space: self.fill_space.clone(),
            stroke_space: self.stroke_space.clone(),
            ctm: self.ctm,
            stream_ctm: self.stream_ctm,
            text: self.text.clone(),
            soft_mask: self.active_soft_mask,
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
        page_maps: Option<&ResourceMaps>,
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
                    self.paint_type3_glyph(type3, code, provider, page_maps, out, inline)?;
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
        page_maps: Option<&ResourceMaps>,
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
            lower_operations(data, resources, page_maps, self, out, scope)
        } else {
            lower_operations(data, provider, page_maps, self, out, inline)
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
            patterns: self.patterns.into_iter().collect(),
            soft_masks: self.soft_masks,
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
    page_maps: Option<&ResourceMaps>,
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
        lower_operation(operation, provider, page_maps, state, out, inline)?;
    }
    Ok(())
}

fn lower_operation<P>(
    operation: &Operation,
    provider: &P,
    page_maps: Option<&ResourceMaps>,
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
            return lower_text_operation(operation, state, provider, page_maps, out, inline)
                .map(|_| ());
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
            if let PdfColorSpace::Pattern { base } = &space {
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
                        if !components.is_empty() {
                            let _ = numbers(operator, components)?;
                        }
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
                    PdfPatternResource::Tiling(pattern) => {
                        lower_tiling_pattern(
                            state,
                            out,
                            operator,
                            stroke,
                            base.as_deref(),
                            name,
                            components,
                            &pattern,
                            page_maps,
                        )?;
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
                    "pdf ExtGState resource {name:?} uses an unsupported soft mask"
                ));
            }
            if gstate.soft_mask_specified && state.soft_mask_depth >= 4 {
                return Err("nested soft masks are too deep".to_string());
            }
            emit_ext_gstate(&gstate, out);
            if gstate.soft_mask_specified {
                if let Some(mask) = &gstate.soft_mask {
                    let (
                        vm_mask,
                        fonts,
                        images,
                        shadings,
                        patterns,
                        soft_masks,
                        next_soft_mask_id,
                        next_image_id,
                    ) = state
                        .capture_soft_mask_group(mask, page_maps, inline)
                        .map_err(|reason| format!("pdf ExtGState resource {name:?}: {reason}"))?;
                    for (id, metrics) in fonts {
                        state.record_font(id, &metrics);
                    }
                    for (id, image) in images {
                        if !state.images.iter().any(|(existing, _)| *existing == id) {
                            state.images.push((id, image));
                        }
                    }
                    let mut shading_error = None;
                    for (id, shading) in shadings {
                        if let Err(reason) = state.record_shading(id, &shading) {
                            shading_error = Some(reason);
                            break;
                        }
                    }
                    if let Some(reason) = shading_error {
                        return Err(ext_gstate_resource_error(&name, reason));
                    }
                    let mut pattern_error = None;
                    for (id, pattern) in patterns {
                        if let Err(reason) = state.record_pattern(id, &pattern) {
                            pattern_error = Some(reason);
                            break;
                        }
                    }
                    if let Some(reason) = pattern_error {
                        return Err(ext_gstate_resource_error(&name, reason));
                    }
                    for (id, nested_mask) in soft_masks {
                        if !state.soft_masks.iter().any(|(existing, _)| *existing == id) {
                            state.soft_masks.push((id, nested_mask));
                        }
                    }
                    state.next_soft_mask_id = state.next_soft_mask_id.max(next_soft_mask_id);
                    state.next_image_id = state.next_image_id.max(next_image_id);
                    let mask_id = state.register_soft_mask(vm_mask);
                    state.active_soft_mask = Some(mask_id);
                    write_numbers(out, &[mask_id as f32]);
                    out.push_str("setsoftmask\n");
                } else {
                    out.push_str("clearsoftmask\n");
                    state.active_soft_mask = None;
                }
            }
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
        "B" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("fillstroke\n");
        }
        "B*" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("eofillstroke\n");
        }
        "b" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("closepath fillstroke\n");
        }
        "b*" => {
            exact(operator, &operation.operands, 0)?;
            out.push_str("closepath eofillstroke\n");
        }
        "BMC" => {
            if operation.operands.len() != 1 {
                return Err(format!(
                    "pdf operator {operator:?} expects 1 operand, got {}",
                    operation.operands.len()
                ));
            }
            if operation.operands[0].as_name().is_err() {
                return Err(format!("pdf operator {operator:?} expects a name tag"));
            }
        }
        "EMC" => {
            exact(operator, &operation.operands, 0)?;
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
                lower_form(form, state, out, inline, page_maps)?;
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
    page_maps: Option<&ResourceMaps>,
) -> Result<(), String> {
    if state.form_depth >= 8 {
        return Err("pdf Form XObject nesting is too deep".to_string());
    }
    if let Some(group) = &form.group {
        if state.soft_mask_depth > 0 || state.pattern_depth > 0 {
            return Err(
                "transparency groups inside pattern or soft mask cells are not supported"
                    .to_string(),
            );
        }
        if group.knockout {
            return Err("knockout transparency groups are not supported".to_string());
        }
        if group.cmyk {
            return Err("DeviceCMYK transparency groups are not supported".to_string());
        }
    }
    let mask_group = form.group.is_none()
        && state.active_soft_mask.is_some()
        && state.soft_mask_depth == 0
        && state.pattern_depth == 0;
    let has_group = form.group.is_some() || mask_group;
    state.form_depth += 1;
    state.push_gstate(out, true);
    if let Some(group) = &form.group {
        let flags = u32::from(group.isolated) | (u32::from(group.isolated && group.gray) << 1);
        write_numbers(out, &[flags as f32]);
        out.push_str("begingroup\n");
        out.push_str("clearsoftmask\n1 setfillalpha\n1 setstrokealpha\n0 setblendmode\n");
        state.active_soft_mask = None;
    } else if mask_group {
        out.push_str("4 begingroup\n");
        state.active_soft_mask = None;
    }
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
    let result = lower_operations(
        &form.content,
        &form.resources,
        page_maps,
        state,
        out,
        inline,
    );
    if has_group {
        out.push_str("endgroup\n");
    }
    state.end_isolated_gstate(out);
    state.form_depth -= 1;
    result
}

#[cold]
fn tile_vm_error(error: impl std::fmt::Display) -> String {
    format!("tiling pattern cell VM: {error}")
}

#[cold]
fn pattern_resource_error(name: &str, reason: String) -> String {
    format!("pdf Pattern resource {name:?}: {reason}")
}

#[cold]
fn ext_gstate_resource_error(name: &str, reason: String) -> String {
    format!("pdf ExtGState resource {name:?}: {reason}")
}

fn tile_opcode_error(opcode: u16) -> String {
    format!("tiling pattern cell emitted unknown opcode {opcode}")
}

fn lower_tiling_pattern(
    state: &mut LowerState,
    out: &mut String,
    operator: &str,
    stroke: bool,
    base: Option<&PdfColorSpace>,
    name: &str,
    components: &[Object],
    pattern: &PdfTilingPattern,
    page_maps: Option<&ResourceMaps>,
) -> Result<(), String> {
    if state.pattern_depth >= 8 {
        return Err("tiling pattern nesting is too deep".to_string());
    }
    if pattern.colored {
        if !components.is_empty() {
            let _ = numbers(operator, components)?;
        }
    } else {
        let Some(base) = base else {
            return Err(format!(
                "pdf Pattern resource {name:?}: uncolored tiling pattern requires a /Pattern base colour space"
            ));
        };
        let values = numbers(operator, components)?;
        let (resolved, resolved_values) = base.resolve(&values)?;
        if resolved_values.len() != resolved.components() {
            return Err(format!(
                "pdf operator {operator:?} resolved {} components, expected {}",
                resolved_values.len(),
                resolved.components()
            ));
        }
        if !matches!(
            resolved,
            PdfColorSpace::Gray | PdfColorSpace::Rgb | PdfColorSpace::Cmyk
        ) {
            return Err("pdf tiling pattern tint colour space is not lowered".to_string());
        }
        write_color_operator(out, &resolved, &resolved_values, stroke);
    }
    let (tile, fonts, images, shadings, patterns, soft_masks, next_soft_mask_id, next_image_id) =
        capture_tiling_pattern(
            pattern,
            state.next_image_id,
            state.next_soft_mask_id,
            state.pattern_depth + 1,
            page_maps,
        )
        .map_err(|reason| format!("pdf Pattern resource {name:?}: {reason}"))?;
    for (id, metrics) in fonts {
        state.record_font(id, &metrics);
    }
    for (id, image) in images {
        if !state.images.iter().any(|(existing, _)| *existing == id) {
            state.images.push((id, image));
        }
    }
    let mut shading_error = None;
    for (id, shading) in shadings {
        if let Err(reason) = state.record_shading(id, &shading) {
            shading_error = Some(reason);
            break;
        }
    }
    if let Some(reason) = shading_error {
        return Err(pattern_resource_error(name, reason));
    }
    let mut pattern_error = None;
    for (id, nested) in patterns {
        if let Err(reason) = state.record_pattern(id, &nested) {
            pattern_error = Some(reason);
            break;
        }
    }
    if let Some(reason) = pattern_error {
        return Err(pattern_resource_error(name, reason));
    }
    for (id, mask) in soft_masks {
        if !state.soft_masks.iter().any(|(existing, _)| *existing == id) {
            state.soft_masks.push((id, mask));
        }
    }
    state.next_soft_mask_id = state.next_soft_mask_id.max(next_soft_mask_id);
    state.next_image_id = state.next_image_id.max(next_image_id);
    state.record_pattern(pattern.id, &tile)?;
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
            pattern.id as f32,
            combined.a as f32,
            combined.b as f32,
            combined.c as f32,
            combined.d as f32,
            combined.e as f32,
            combined.f as f32,
        ],
    );
    out.push_str(if stroke {
        "setstrokepattern\n"
    } else {
        "setfillpattern\n"
    });
    Ok(())
}

fn capture_tiling_pattern(
    pattern: &PdfTilingPattern,
    next_image_id: u32,
    next_soft_mask_id: u32,
    pattern_depth: u8,
    page_maps: Option<&ResourceMaps>,
) -> Result<
    (
        VmPattern,
        Vec<(u32, FontMetrics)>,
        Vec<(u32, ImageSpec)>,
        BTreeMap<u32, VmShading>,
        BTreeMap<u32, VmPattern>,
        Vec<(u32, VmSoftMask)>,
        u32,
        u32,
    ),
    String,
> {
    let mut cell_state = LowerState::default();
    cell_state.pattern_depth = pattern_depth;
    cell_state.next_image_id = next_image_id;
    cell_state.next_soft_mask_id = next_soft_mask_id;
    let mut source = String::new();
    source.push_str("gsave\n");
    let [left, bottom, right, top] = pattern.bbox;
    write_numbers(&mut source, &[left, bottom, right - left, top - bottom]);
    source.push_str("rect clip newpath\n");
    lower_operations(
        &pattern.form.content,
        &pattern.form.resources,
        page_maps,
        &mut cell_state,
        &mut source,
        None,
    )?;
    source.push_str("grestore\n");
    let tokens =
        parse_ps_program(&source).map_err(|error| format!("tiling pattern cell PS: {error}"))?;
    let program = compile_program(&tokens);
    let mut vm = Vm::<()>::default();
    for (id, metrics) in &cell_state.fonts {
        vm.define_font(*id, metrics.clone());
    }
    vm.push_compiled(program);
    let mut commands = Vec::new();
    let mut steps = 0u64;
    loop {
        let outcome = vm.step().map_err(tile_vm_error)?;
        steps = steps.saturating_add(1);
        if steps > 1_000_000 {
            return Err("tiling pattern cell exceeded its step limit".to_string());
        }
        let emitted = vm.take_host_commands();
        if !emitted.is_empty() {
            let mut cached_style: Option<VmTileStyle> = None;
            for command in emitted {
                let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
                    return Err(tile_opcode_error(command.opcode));
                };
                let needs_style = match opcode {
                    HostCommandOpcode::MoveTo
                    | HostCommandOpcode::LineTo
                    | HostCommandOpcode::CurveTo
                    | HostCommandOpcode::ClosePath
                    | HostCommandOpcode::Rect
                    | HostCommandOpcode::NewPath
                    | HostCommandOpcode::SaveState
                    | HostCommandOpcode::RestoreState
                    | HostCommandOpcode::SetFillShading
                    | HostCommandOpcode::SetStrokeShading
                    | HostCommandOpcode::SetFillPattern
                    | HostCommandOpcode::SetStrokePattern
                    | HostCommandOpcode::SetSoftMask
                    | HostCommandOpcode::ClearSoftMask
                    | HostCommandOpcode::SetTextMatrix => Some(false),
                    HostCommandOpcode::Fill
                    | HostCommandOpcode::Eofill
                    | HostCommandOpcode::Stroke
                    | HostCommandOpcode::FillStroke
                    | HostCommandOpcode::EofillStroke
                    | HostCommandOpcode::Clip
                    | HostCommandOpcode::Eoclip
                    | HostCommandOpcode::ShowText
                    | HostCommandOpcode::ShowTextWide
                    | HostCommandOpcode::EndText
                    | HostCommandOpcode::ShowImage
                    | HostCommandOpcode::ShowShading => Some(true),
                    HostCommandOpcode::BeginText
                    | HostCommandOpcode::SetFont
                    | HostCommandOpcode::Concat
                    | HostCommandOpcode::SetFillColorSpace
                    | HostCommandOpcode::SetStrokeColorSpace
                    | HostCommandOpcode::SetFillColor
                    | HostCommandOpcode::SetStrokeColor
                    | HostCommandOpcode::SetLineWidth
                    | HostCommandOpcode::SetLineCap
                    | HostCommandOpcode::SetLineJoin
                    | HostCommandOpcode::SetMiterLimit
                    | HostCommandOpcode::SetDash
                    | HostCommandOpcode::SetFlat
                    | HostCommandOpcode::SetStrokeAdjust
                    | HostCommandOpcode::SetOverprint => None,
                    HostCommandOpcode::BeginGroup | HostCommandOpcode::EndGroup => {
                        return Err(
                            "transparency groups inside a tiling pattern cell are not supported"
                                .to_string(),
                        );
                    }
                    HostCommandOpcode::SetPageDevice | HostCommandOpcode::ShowPage => {
                        return Err(
                            "page-device commands inside a tiling pattern cell are not supported"
                                .to_string(),
                        );
                    }
                };
                let Some(needs_style) = needs_style else {
                    continue;
                };
                let style = if needs_style {
                    Some(
                        cached_style
                            .get_or_insert_with(|| vm.tile_style_snapshot())
                            .clone(),
                    )
                } else {
                    None
                };
                commands.push(VmTileCommand {
                    opcode: opcode as u16,
                    args: command.args,
                    style,
                });
                if commands.len() > TILE_PATTERN_MAX_COMMANDS {
                    return Err("tiling pattern cell has too many commands".to_string());
                }
            }
        }
        match outcome {
            StepOutcome::Executed => {}
            StepOutcome::Completed => break,
            StepOutcome::PageBoundary => {
                return Err("showpage inside a tiling pattern cell is not supported".to_string())
            }
            StepOutcome::Breakpoint => {
                return Err("tiling pattern cell stopped at a breakpoint".to_string())
            }
        }
    }
    Ok((
        VmPattern {
            matrix: pattern.matrix,
            bbox: pattern.bbox,
            x_step: pattern.x_step,
            y_step: pattern.y_step,
            colored: pattern.colored,
            commands,
        },
        cell_state.fonts,
        cell_state.images,
        cell_state.shadings,
        cell_state.patterns,
        cell_state.soft_masks,
        cell_state.next_soft_mask_id,
        cell_state.next_image_id,
    ))
}

impl LowerState {
    fn capture_soft_mask_group(
        &mut self,
        mask: &PdfSoftMaskSource,
        page_maps: Option<&ResourceMaps>,
        inline: Option<&InlineRaster<'_, '_>>,
    ) -> Result<
        (
            VmSoftMask,
            Vec<(u32, FontMetrics)>,
            Vec<(u32, ImageSpec)>,
            BTreeMap<u32, VmShading>,
            BTreeMap<u32, VmPattern>,
            Vec<(u32, VmSoftMask)>,
            u32,
            u32,
        ),
        String,
    > {
        let provider: &ResourceMaps = if mask.page_fallback {
            page_maps.ok_or_else(|| {
                "soft mask form without /Resources requires page resources".to_string()
            })?
        } else {
            &mask.form.resources
        };
        let bbox = mask
            .form
            .bbox
            .ok_or_else(|| "soft mask form has no /BBox".to_string())?;
        let form_matrix = mask
            .form
            .matrix
            .map(|matrix| {
                Matrix::new(
                    f64::from(matrix[0]),
                    f64::from(matrix[1]),
                    f64::from(matrix[2]),
                    f64::from(matrix[3]),
                    f64::from(matrix[4]),
                    f64::from(matrix[5]),
                )
            })
            .unwrap_or(Matrix::IDENTITY);
        let placement = form_matrix.then(self.ctm);
        let mut cell_state = LowerState::default();
        cell_state.soft_mask_depth = self.soft_mask_depth + 1;
        cell_state.next_soft_mask_id = self.next_soft_mask_id;
        cell_state.ctm = placement;
        cell_state.stream_ctm = placement;
        cell_state.next_image_id = self.next_image_id;
        let mut source = String::new();
        write_numbers(
            &mut source,
            &[
                placement.a as f32,
                placement.b as f32,
                placement.c as f32,
                placement.d as f32,
                placement.e as f32,
                placement.f as f32,
            ],
        );
        source.push_str("concat\n");
        let [left, bottom, right, top] = bbox;
        write_numbers(&mut source, &[left, bottom, right - left, top - bottom]);
        source.push_str("rect clip newpath\n");
        let child_inline;
        let inline_scope = if let (Some(parent), Some(raw)) = (inline, &mask.form.raw_resources) {
            child_inline = InlineRaster {
                document: parent.document,
                resources: raw.clone(),
                rasterizer: parent.rasterizer,
            };
            Some(&child_inline)
        } else {
            None
        };
        lower_operations(
            &mask.form.content,
            provider,
            page_maps,
            &mut cell_state,
            &mut source,
            inline_scope,
        )?;
        let tokens =
            parse_ps_program(&source).map_err(|error| format!("soft mask group PS: {error}"))?;
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::default();
        for (id, metrics) in &cell_state.fonts {
            vm.define_font(*id, metrics.clone());
        }
        vm.push_compiled(program);
        let mut commands = Vec::new();
        let mut steps = 0u64;
        loop {
            let outcome = vm.step().map_err(tile_vm_error)?;
            steps = steps.saturating_add(1);
            if steps > 1_000_000 {
                return Err("soft mask group exceeded its step limit".to_string());
            }
            let emitted = vm.take_host_commands();
            if !emitted.is_empty() {
                let mut cached_style: Option<VmTileStyle> = None;
                for command in emitted {
                    let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
                        return Err(tile_opcode_error(command.opcode));
                    };
                    let needs_style = match opcode {
                        HostCommandOpcode::MoveTo
                        | HostCommandOpcode::LineTo
                        | HostCommandOpcode::CurveTo
                        | HostCommandOpcode::ClosePath
                        | HostCommandOpcode::Rect
                        | HostCommandOpcode::NewPath
                        | HostCommandOpcode::SaveState
                        | HostCommandOpcode::RestoreState
                        | HostCommandOpcode::SetFillShading
                        | HostCommandOpcode::SetStrokeShading
                        | HostCommandOpcode::SetFillPattern
                        | HostCommandOpcode::SetStrokePattern
                        | HostCommandOpcode::SetSoftMask
                        | HostCommandOpcode::ClearSoftMask
                        | HostCommandOpcode::SetTextMatrix => Some(false),
                        HostCommandOpcode::Fill
                        | HostCommandOpcode::Eofill
                        | HostCommandOpcode::Stroke
                        | HostCommandOpcode::FillStroke
                        | HostCommandOpcode::EofillStroke
                        | HostCommandOpcode::Clip
                        | HostCommandOpcode::Eoclip
                        | HostCommandOpcode::ShowText
                        | HostCommandOpcode::ShowTextWide
                        | HostCommandOpcode::EndText
                        | HostCommandOpcode::ShowImage
                        | HostCommandOpcode::ShowShading => Some(true),
                        HostCommandOpcode::BeginText
                        | HostCommandOpcode::SetFont
                        | HostCommandOpcode::Concat
                        | HostCommandOpcode::SetFillColorSpace
                        | HostCommandOpcode::SetStrokeColorSpace
                        | HostCommandOpcode::SetFillColor
                        | HostCommandOpcode::SetStrokeColor
                        | HostCommandOpcode::SetLineWidth
                        | HostCommandOpcode::SetLineCap
                        | HostCommandOpcode::SetLineJoin
                        | HostCommandOpcode::SetMiterLimit
                        | HostCommandOpcode::SetDash
                        | HostCommandOpcode::SetFlat
                        | HostCommandOpcode::SetStrokeAdjust
                        | HostCommandOpcode::SetOverprint => None,
                        HostCommandOpcode::BeginGroup | HostCommandOpcode::EndGroup => {
                            return Err(
                                "transparency groups inside a soft mask group are not supported"
                                    .to_string(),
                            );
                        }
                        HostCommandOpcode::SetPageDevice | HostCommandOpcode::ShowPage => {
                            return Err(
                                "page-device commands inside a soft mask group are not supported"
                                    .to_string(),
                            );
                        }
                    };
                    let Some(needs_style) = needs_style else {
                        continue;
                    };
                    let style = if needs_style {
                        Some(
                            cached_style
                                .get_or_insert_with(|| vm.tile_style_snapshot())
                                .clone(),
                        )
                    } else {
                        None
                    };
                    commands.push(VmTileCommand {
                        opcode: opcode as u16,
                        args: command.args,
                        style,
                    });
                    if commands.len() > TILE_PATTERN_MAX_COMMANDS {
                        return Err("soft mask group has too many commands".to_string());
                    }
                }
            }
            match outcome {
                StepOutcome::Executed => {}
                StepOutcome::Completed => break,
                StepOutcome::PageBoundary => {
                    return Err("showpage inside a soft mask group is not supported".to_string())
                }
                StepOutcome::Breakpoint => {
                    return Err("soft mask group stopped at a breakpoint".to_string())
                }
            }
        }
        Ok((
            VmSoftMask {
                bbox,
                luminosity: mask.luminosity,
                backdrop: mask.backdrop,
                transfer: mask.transfer,
                commands,
            },
            cell_state.fonts,
            cell_state.images,
            cell_state.shadings,
            cell_state.patterns,
            cell_state.soft_masks,
            cell_state.next_soft_mask_id,
            cell_state.next_image_id,
        ))
    }
}

#[cfg(test)]
mod tests;
