//! The content-stream interpreter for text operators.
//!
//! This is deliberately a slice: text state and text placement only.  Graphics
//! operators are recognised and ignored until M2, and a Type0/CID font is
//! flagged rather than guessed at.  The output is a [`LayoutPage`] in PDF user
//! space, ready for the pdfium/pdf.js diff harness.

use std::collections::BTreeMap;

use torcular_layout::{LayoutPage, PageBox, Rect};
use torcular_syntax::lopdf::content::Content;
use torcular_syntax::{Document, Object, ObjectId};

use crate::font::Font;
use crate::{ContentInterpreter, GlyphInput, Matrix, TextState};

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

struct GraphicsState {
    ctm: Matrix,
    text_state: TextState,
    font: Option<Font>,
}

pub struct Interpreter {
    core: ContentInterpreter,
    line_matrix: Matrix,
    fonts: BTreeMap<Vec<u8>, Font>,
    current_font: Option<Font>,
    stack: Vec<GraphicsState>,
    diagnostics: Vec<String>,
}

impl Interpreter {
    /// Builds an interpreter for one page.  Font resources are resolved once,
    /// before the content stream runs, and stored as owned metrics.
    pub fn for_page(doc: &Document, page_id: ObjectId, page_index: u32, page_box: PageBox) -> Self {
        let fonts = doc
            .get_page_fonts(page_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(name, dict)| (name, Font::from_dict(doc, dict)))
            .collect();

        Self {
            core: ContentInterpreter::new(LayoutPage::new(page_index, page_box)),
            line_matrix: Matrix::IDENTITY,
            fonts,
            current_font: None,
            stack: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    pub fn run(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        let content = Content::decode(content).map_err(|err| InterpretError {
            message: format!("content stream decode failed: {err}"),
        })?;
        self.run_operations(&content.operations)
    }

    pub fn run_page(&mut self, doc: &Document, page_id: ObjectId) -> Result<(), InterpretError> {
        let content = doc.get_page_content(page_id);
        self.run(&content)
    }

    pub fn finish(mut self) -> LayoutPage {
        self.core.page.group();
        self.core.page
    }

    fn run_operations(
        &mut self,
        operations: &[torcular_syntax::lopdf::content::Operation],
    ) -> Result<(), InterpretError> {
        for operation in operations {
            self.run_operation(operation);
        }
        Ok(())
    }

    fn run_operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        match operation.operator.as_str() {
            "q" => self.stack.push(GraphicsState {
                ctm: self.core.ctm,
                text_state: self.core.text_state,
                font: self.current_font.clone(),
            }),
            "Q" => {
                if let Some(state) = self.stack.pop() {
                    self.core.ctm = state.ctm;
                    self.core.text_state = state.text_state;
                    self.current_font = state.font;
                }
            }
            "cm" => {
                if let Some(matrix) = matrix_from_operands(&operation.operands) {
                    self.core.ctm = matrix.then(self.core.ctm);
                }
            }
            "BT" => {
                self.core.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {}
            "Tf" => {
                let size = number(&operation.operands, 1).unwrap_or(0.0);
                self.core.text_state.font_size = size;
                if let Some(Object::Name(name)) = operation.operands.first() {
                    match self.fonts.get(name) {
                        Some(font) => self.current_font = Some(font.clone()),
                        None => {
                            self.current_font = None;
                            self.diagnostics.push(format!(
                                "font resource /{} is not in the page resources",
                                String::from_utf8_lossy(name)
                            ));
                        }
                    }
                }
            }
            "Tc" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.char_spacing = value;
                }
            }
            "Tw" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
            }
            "Tz" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.h_scale = value / 100.0;
                }
            }
            "TL" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.leading = value;
                }
            }
            "Ts" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.rise = value;
                }
            }
            "Tr" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.render_mode = value.clamp(0.0, 7.0) as u8;
                }
            }
            "Td" => {
                let tx = number(&operation.operands, 0).unwrap_or(0.0);
                let ty = number(&operation.operands, 1).unwrap_or(0.0);
                self.move_text_line(tx, ty);
            }
            "TD" => {
                let tx = number(&operation.operands, 0).unwrap_or(0.0);
                let ty = number(&operation.operands, 1).unwrap_or(0.0);
                self.core.text_state.leading = -ty;
                self.move_text_line(tx, ty);
            }
            "Tm" => {
                if let Some(matrix) = matrix_from_operands(&operation.operands) {
                    self.line_matrix = matrix;
                    self.core.text_matrix = matrix;
                }
            }
            "T*" => self.next_line(),
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_string(bytes);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operation.operands.first() {
                    self.show_array(items);
                }
            }
            "'" => {
                self.next_line();
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_string(bytes);
                }
            }
            "\"" => {
                if let Some(value) = number(&operation.operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
                if let Some(value) = number(&operation.operands, 1) {
                    self.core.text_state.char_spacing = value;
                }
                self.next_line();
                if let Some(Object::String(bytes, _)) = operation.operands.get(2) {
                    self.show_string(bytes);
                }
            }
            _ => {}
        }
    }

    fn move_text_line(&mut self, tx: f64, ty: f64) {
        self.line_matrix = Matrix::translate(tx, ty).then(self.line_matrix);
        self.core.text_matrix = self.line_matrix;
    }

    fn next_line(&mut self) {
        self.move_text_line(0.0, -self.core.text_state.leading);
    }

    fn show_array(&mut self, items: &[Object]) {
        for item in items {
            match item {
                Object::String(bytes, _) => self.show_string(bytes),
                Object::Integer(_) | Object::Real(_) => {
                    if let Ok(value) = item.as_float() {
                        let dx = -f64::from(value) / 1000.0
                            * self.core.text_state.font_size
                            * self.core.text_state.h_scale;
                        self.core.text_matrix =
                            Matrix::translate(dx, 0.0).then(self.core.text_matrix);
                    }
                }
                _ => {}
            }
        }
    }

    fn show_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.current_font.clone() else {
            return;
        };
        let code_len = usize::from(font.code_len.max(1));
        for chunk in bytes.chunks(code_len) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let actual_len = chunk.len() as u8;
            let w_glyph = font.width(code);
            let w_text = w_glyph * font.font_matrix_a;
            let trm = self
                .core
                .text_state
                .rendering_matrix(self.core.text_matrix, self.core.ctm);

            let bbox_tight = transform_bbox(trm, 0.0, font.descent, w_text, font.ascent);
            let bbox_loose = transform_bbox(trm, 0.0, font.bbox[1], w_text, font.bbox[3]);

            self.core.record_glyph(GlyphInput {
                text: font.decode(code, actual_len),
                gid: code,
                font: font.base_name.clone(),
                w_glyph,
                font_matrix_a: font.font_matrix_a,
                tj: 0.0,
                bbox_tight,
                bbox_loose,
                word_space: !font.composite && code == 32,
                vertical: font.vertical,
                w_vertical: font.vertical_width(code),
            });
        }
    }
}

fn number(operands: &[Object], index: usize) -> Option<f64> {
    operands
        .get(index)
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
}

fn matrix_from_operands(operands: &[Object]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        number(operands, 0)?,
        number(operands, 1)?,
        number(operands, 2)?,
        number(operands, 3)?,
        number(operands, 4)?,
        number(operands, 5)?,
    ))
}

fn transform_bbox(matrix: Matrix, left: f64, bottom: f64, right: f64, top: f64) -> Rect {
    let corners = [(left, bottom), (right, bottom), (left, top), (right, top)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let (px, py) = matrix.apply_xy(x, y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Rect::new(
        (min_x * 1_000_000.0).round() as i64,
        (min_y * 1_000_000.0).round() as i64,
        (max_x * 1_000_000.0).round() as i64,
        (max_y * 1_000_000.0).round() as i64,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn page_with_type0_text(content: &str) -> (Document, ObjectId) {
        let to_unicode = r#"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<0001> <4E2D>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let to_unicode_id =
            doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestCJK",
            "CIDSystemInfo" => dictionary! {
                "Registry" => "Adobe",
                "Ordering" => "Identity",
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                Object::Integer(1),
                Object::Array(vec![Object::Integer(500)]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestCJK",
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn page_with_text(content: &str) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn places_a_single_glyph_at_the_text_origin() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.text, "A");
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 7_200_000);
        assert_eq!(glyph.advance.y, 0);
    }

    #[test]
    fn a_tj_adjustment_moves_the_next_glyph_left() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 100 200 Td [(A) 1000 (A)] TJ ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyphs[0].origin.x, 100_000_000);
        // 7.2 pt advance, then 1000/1000 em = 12 pt to the left: 95.2.
        assert_eq!(page.glyphs[1].origin.x, 95_200_000);
    }

    #[test]
    fn td_and_t_star_move_the_line() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 14 TL 100 200 Td (A) Tj T* (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 2);
        assert_eq!(page.glyphs[1].origin.y, 186_000_000);
    }

    #[test]
    fn type0_uses_cid_widths_and_to_unicode() {
        let (doc, page_id) = page_with_type0_text("BT /F1 12 Tf 100 200 Td <0001> Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();

        assert_eq!(page.glyphs.len(), 1);
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.text, "中");
        assert_eq!(glyph.gid, 1);
        assert_eq!(glyph.advance.x, 6_000_000);
    }

    #[test]
    fn horizontal_scaling_scales_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 50 Tz 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs[0].advance.x, 3_600_000);
    }

    #[test]
    fn rotated_text_advances_along_the_text_matrix() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 0 1 -1 0 100 200 Tm (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        let glyph = &page.glyphs[0];
        assert_eq!(glyph.origin.x, 100_000_000);
        assert_eq!(glyph.origin.y, 200_000_000);
        assert_eq!(glyph.advance.x, 0);
        assert_eq!(glyph.advance.y, 7_200_000);
    }

    #[test]
    fn text_rise_moves_the_origin_but_not_the_advance() {
        let (doc, page_id) = page_with_text("BT /F1 12 Tf 3 Ts 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let page = interpreter.finish();
        assert_eq!(page.glyphs[0].origin.y, 203_000_000);
        assert_eq!(page.glyphs[0].advance.y, 0);
    }

    #[test]
    fn a_missing_font_is_a_diagnostic_not_a_panic() {
        let (doc, page_id) = page_with_text("BT /Missing 12 Tf 100 200 Td (A) Tj ET");
        let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
        interpreter.run_page(&doc, page_id).unwrap();
        let diagnostics = interpreter.diagnostics().to_vec();
        assert!(interpreter.finish().glyphs.is_empty());
        assert!(diagnostics.iter().any(|line| line.contains("Missing")));
    }
}
