//! Simple-font metrics for the first text-layout slice.
//!
//! Only the parts that decide glyph advance are here: `/FirstChar`,
//! `/Widths`, `/MissingWidth`, `/FontMatrix` and the ascent/descent used for
//! the loose box.  Composite fonts, encoding and ToUnicode are later work; a
//! composite font is flagged so the interpreter does not silently treat its
//! bytes as one-byte codes.

use torcular_syntax::{Dictionary, Document, Object};

#[derive(Clone, Debug)]
pub struct Font {
    pub base_name: String,
    pub first_char: u16,
    pub widths: Vec<f64>,
    pub missing_width: f64,
    /// Ascent in em units (1.0 = one em).
    pub ascent: f64,
    /// Descent in em units, normally negative.
    pub descent: f64,
    /// The font bounding box in em units: `[left, bottom, right, top]`.
    pub bbox: [f64; 4],
    /// `FontMatrix[0]`; 0.001 for ordinary fonts, different for Type3.
    pub font_matrix_a: f64,
    /// A Type0/CID font needs its CMap and descendant widths before its bytes
    /// can be treated as character codes.
    pub composite: bool,
}

impl Default for Font {
    fn default() -> Self {
        Self {
            base_name: String::new(),
            first_char: 0,
            widths: Vec::new(),
            missing_width: 0.0,
            ascent: 0.8,
            descent: -0.2,
            bbox: [0.0, -0.2, 1.0, 0.8],
            font_matrix_a: 0.001,
            composite: false,
        }
    }
}

impl Font {
    pub fn from_dict(doc: &Document, dict: &Dictionary) -> Self {
        let mut font = Self::default();

        if let Ok(name) = dict.get_deref(b"BaseFont", doc).and_then(Object::as_name) {
            font.base_name = String::from_utf8_lossy(name).into_owned();
        }

        if let Ok(subtype) = dict.get_deref(b"Subtype", doc).and_then(Object::as_name) {
            font.composite = subtype == b"Type0";
        }

        font.first_char = dict
            .get_deref(b"FirstChar", doc)
            .and_then(Object::as_i64)
            .unwrap_or(0)
            .clamp(0, u16::MAX as i64) as u16;

        if let Ok(widths) = dict.get_deref(b"Widths", doc).and_then(Object::as_array) {
            font.widths = widths
                .iter()
                .filter_map(|object| doc.dereference(object).ok())
                .filter_map(|(_, object)| object.as_float().ok())
                .map(f64::from)
                .collect();
        }

        if let Ok(matrix) = dict
            .get_deref(b"FontMatrix", doc)
            .and_then(Object::as_array)
        {
            if let Some(value) = matrix
                .first()
                .and_then(|object| doc.dereference(object).ok())
                .and_then(|(_, object)| object.as_float().ok())
            {
                if value.is_finite() && value != 0.0 {
                    font.font_matrix_a = f64::from(value);
                }
            }
        }

        if let Ok(descriptor) = dict
            .get_deref(b"FontDescriptor", doc)
            .and_then(Object::as_dict)
        {
            font.missing_width = descriptor
                .get_deref(b"MissingWidth", doc)
                .and_then(Object::as_float)
                .map(f64::from)
                .unwrap_or(0.0);

            if let Ok(ascent) = descriptor
                .get_deref(b"Ascent", doc)
                .and_then(Object::as_float)
            {
                font.ascent = f64::from(ascent) / 1000.0;
            }
            if let Ok(descent) = descriptor
                .get_deref(b"Descent", doc)
                .and_then(Object::as_float)
            {
                font.descent = f64::from(descent) / 1000.0;
            }
            if let Ok(bbox) = descriptor
                .get_deref(b"FontBBox", doc)
                .and_then(Object::as_array)
            {
                let mut values = [0.0; 4];
                let mut found = 0;
                for (slot, object) in values.iter_mut().zip(bbox.iter()) {
                    if let Ok((_, object)) = doc.dereference(object) {
                        if let Ok(value) = object.as_float() {
                            *slot = f64::from(value) / 1000.0;
                            found += 1;
                        }
                    }
                }
                if found == 4 {
                    font.bbox = values;
                }
            }
        }

        // A font with no descriptor still needs a sensible ink box; use the
        // ascent/descent rather than a zero-height box.
        if font.bbox == [0.0, -0.2, 1.0, 0.8] {
            font.bbox = [0.0, font.descent, 1.0, font.ascent];
        }

        font
    }

    /// The glyph width in glyph space (1/1000 em for ordinary fonts).
    pub fn width(&self, code: u8) -> f64 {
        let index = (u16::from(code)).wrapping_sub(self.first_char) as usize;
        self.widths
            .get(index)
            .copied()
            .unwrap_or(self.missing_width)
    }
}
