use crate::ps_vm::FontMetrics;
use crate::Matrix;

use super::ops::{ps_string, write_numbers};

#[derive(Clone)]
pub(super) struct TextState {
    pub(super) a: f32,
    pub(super) b: f32,
    pub(super) c: f32,
    pub(super) d: f32,
    pub(super) e: f32,
    pub(super) f: f32,
    pub(super) line_a: f32,
    pub(super) line_b: f32,
    pub(super) line_c: f32,
    pub(super) line_d: f32,
    pub(super) line_e: f32,
    pub(super) line_f: f32,
    pub(super) leading: f32,
    pub(super) size: f32,
    pub(super) scale: f32,
    pub(super) char_spacing: f32,
    pub(super) word_spacing: f32,
    pub(super) render_mode: u8,
    pub(super) font: Option<(u32, FontMetrics)>,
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
    pub(super) fn set_matrix(&mut self, values: &[f32]) {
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

    pub(super) fn reset_matrices(&mut self) {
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

    pub(super) fn set_font(&mut self, id: u32, size: f32, metrics: FontMetrics) {
        self.size = size;
        self.font = Some((id, metrics));
    }

    pub(super) fn set_render_mode(&mut self, value: f32) {
        if (0.0..=7.0).contains(&value) {
            self.render_mode = value as u8;
        }
    }

    pub(super) fn set_char_spacing(&mut self, value: f32) {
        self.char_spacing = value;
    }

    pub(super) fn set_word_spacing(&mut self, value: f32) {
        self.word_spacing = value;
    }

    pub(super) fn set_scale(&mut self, value: f32) {
        self.scale = value;
    }

    pub(super) fn set_leading(&mut self, value: f32) {
        self.leading = value;
    }

    pub(super) fn next_line(&mut self) {
        let leading = self.leading;
        self.translate(0.0, -leading);
    }

    pub(super) fn adjust_tj(&mut self, adjustment: f32) {
        let tx = -adjustment / 1000.0 * self.size * self.scale / 100.0;
        self.e += tx * self.a;
        self.f += tx * self.b;
    }

    pub(super) fn set_quote_spacing(&mut self, word: f32, character: f32) {
        self.word_spacing = word;
        self.char_spacing = character;
    }

    pub(super) fn font_id(&self) -> Option<u32> {
        self.font.as_ref().map(|(id, _)| *id)
    }

    pub(super) fn split_codes(&self, bytes: &[u8]) -> Vec<u32> {
        match self.font.as_ref() {
            Some((_, metrics)) => metrics.split_codes(bytes).collect(),
            None => bytes.iter().map(|byte| u32::from(*byte)).collect(),
        }
    }

    pub(super) fn code_bytes(&self) -> u8 {
        self.font
            .as_ref()
            .map_or(1, |(_, metrics)| metrics.code_bytes())
    }

    pub(super) fn render_mode(&self) -> u8 {
        self.render_mode
    }

    pub(super) fn width_for_code(&self, code: u32) -> f32 {
        self.font
            .as_ref()
            .map_or(0.0, |(_, metrics)| metrics.width_for_code(code))
    }

    pub(super) fn advance_type3_code(&mut self, code: u32, width: f32) {
        let code_bytes = self.code_bytes();
        self.advance_one(code, code_bytes, false, width);
    }

    pub(super) fn type3_matrix(&self, fm: [f32; 6]) -> Matrix {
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

    pub(super) fn enter_type3(&mut self) {
        self.reset_matrices();
        self.font = None;
    }

    pub(super) fn write_matrix(&self, out: &mut String) {
        write_numbers(out, &[self.a, self.b, self.c, self.d, self.e, self.f]);
        out.push_str("settextmatrix\n");
    }

    pub(super) fn translate(&mut self, tx: f32, ty: f32) {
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

    pub(super) fn advance_one(&mut self, code: u32, code_bytes: u8, vertical: bool, width: f32) {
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

    pub(super) fn advance(&mut self, bytes: &[u8]) -> Result<(), String> {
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

    pub(super) fn show_simple(&mut self, bytes: &[u8], out: &mut String) -> Result<(), String> {
        if self.font.is_none() {
            return Err("pdf text uses show before a resolved Tf".to_string());
        }
        self.write_matrix(out);
        ps_string(bytes, out);
        out.push_str(" show\n");
        self.advance(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TextSeed {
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
    font_id: Option<u32>,
    font_code_bytes: Option<u8>,
    font_vertical: Option<bool>,
    font_default_width_bits: Option<u32>,
    font_width_count: Option<usize>,
}

impl TextState {
    pub(super) fn seed(&self) -> TextSeed {
        let (font_id, code_bytes, vertical, default_width_bits, width_count) =
            match self.font.as_ref() {
                Some((id, metrics)) => (
                    Some(*id),
                    Some(metrics.code_bytes()),
                    Some(metrics.is_vertical()),
                    Some(metrics.default_width.to_bits()),
                    Some(metrics.widths.len()),
                ),
                None => (None, None, None, None, None),
            };
        TextSeed {
            a: self.a,
            b: self.b,
            c: self.c,
            d: self.d,
            e: self.e,
            f: self.f,
            line_a: self.line_a,
            line_b: self.line_b,
            line_c: self.line_c,
            line_d: self.line_d,
            line_e: self.line_e,
            line_f: self.line_f,
            leading: self.leading,
            size: self.size,
            scale: self.scale,
            char_spacing: self.char_spacing,
            word_spacing: self.word_spacing,
            render_mode: self.render_mode,
            font_id,
            font_code_bytes: code_bytes,
            font_vertical: vertical,
            font_default_width_bits: default_width_bits,
            font_width_count: width_count,
        }
    }
}
