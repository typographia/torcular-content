//! Widths, spacing and vertical metrics, code chunking and legacy decoding.

use super::*;

impl Font {
    /// The face's own ascender and descender in em units.  pdfium's
    /// ProgramMetrics takes these over the descriptor's /Ascent and /Descent
    /// for an embedded program (cpdf_annotfontmap.cpp:228-242).
    pub fn program_metrics(&self) -> Option<(f64, f64)> {
        let data = self.font_data.as_ref()?;
        let font = FontRef::new(data).ok()?;
        let metrics = font.metrics(Size::unscaled(), LocationRef::default());
        let upem = f64::from(metrics.units_per_em.max(1));
        Some((
            f64::from(metrics.ascent) / upem,
            f64::from(metrics.descent) / upem,
        ))
    }

    /// The glyph width in glyph space (1/1000 em for ordinary fonts).
    pub fn width(&self, code: u32) -> f64 {
        if self.type3 {
            // pdfium uses a non-zero /Widths entry first, then the CharProc's
            // d0/d1 width, and 0 when neither exists
            // (cpdf_type3font.cpp:186-198, cpdf_type3char.cpp:58-84).
            let index = (code as u16).wrapping_sub(self.first_char) as usize;
            if let Some(value) = self.widths.get(index) {
                if *value != 0.0 {
                    return *value;
                }
            }
            if let Some(name) = self.type3_encoding.get(code as usize) {
                if let Some(value) = self.type3_char_widths.get(name) {
                    return (value * 1000.0).round() / 1000.0;
                }
            }
            return 0.0;
        }
        if !self.composite {
            if self.has_widths {
                // pdfium fills every code with /MissingWidth and then lets
                // the /Widths array override it; a zero entry stays zero.
                let index = (code as u16).wrapping_sub(self.first_char) as usize;
                return self
                    .widths
                    .get(index)
                    .copied()
                    .unwrap_or(self.missing_width);
            }
            if let Some(substitute) = &self.substitute {
                let name = self.base_name.to_ascii_lowercase();
                if name.contains("zapfdingbats") || name.contains("symbol") {
                    // Width comes from the symbol face's glyph, not the PDF
                    // code (code 0x41 is Alpha, not Latin 'A').
                    let text = self.decode(code, self.code_len);
                    if let Some(ch) = text.chars().next() {
                        if let Some(width) = substitute.width(ch) {
                            return width;
                        }
                    }
                    if let Some(width) = substitute.cff_code_width(code) {
                        return width;
                    }
                }
                if !is_base14_width_name(&self.base_name) {
                    let text = self.decode(code, self.code_len);
                    if let Some(ch) = text.chars().next() {
                        if let Some(width) = substitute.width(ch) {
                            return width;
                        }
                    }
                    // A missing glyph in a non-embedded font takes the space
                    // advance (cpdf_facebasedsimplefont.cpp:55-64).
                    if let Some(width) = substitute.width(' ') {
                        return width;
                    }
                }
            }
            // No /Widths: use the embedded face's own advance
            // (cpdf_facebasedsimplefont.cpp:106-166).
            if let Some(data) = &self.font_data {
                if let Ok(font) = FontRef::new(data) {
                    if let Some(gid) = self.glyph_id(&font, code, self.code_len) {
                        let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
                        if let Some(width) = metrics.advance_width(skrifa::GlyphId::new(gid)) {
                            return f64::from(width);
                        }
                    }
                }
            }
            // A /Differences name is authoritative for glyph identity, and
            // both oracles measure standard-14 advances by glyph, not by raw
            // code: pdf.js keys its built-in AFM width tables by glyph name
            // and pdfium maps the code through the encoding before the
            // base-14 lookup (cpdf_simplefont.cpp LoadGlyphMap).
            // bug1815476.pdf: a non-embedded Times-Roman carries /Encoding
            // /Differences [... 243 /oacute ...] with no /BaseEncoding, so
            // the code 0xF3 width took the StandardEncoding slot
            // (osuperior, 250) while the same code decodes 'oacute' (500).
            // The one-space-width shortfall left the following glyph past
            // the run-gap space threshold — extraction read 'abo nada'
            // where both oracles read 'abonada'.
            let named = self
                .simple_glyph_names
                .get(code.min(255) as usize)
                .filter(|name| !name.is_empty())
                .and_then(|name| glyph_name_unicode(name));
            if let Some(ch) = named {
                let text = ch.encode_utf8(&mut [0u8; 4]).to_owned();
                let mut bytes = Vec::new();
                torcular_syntax::lopdf::encodings::write_to_bytes(
                    &WIN_ANSI_ENCODING,
                    &text,
                    &mut bytes,
                );
                if bytes.len() == 1 {
                    return standard_width(&self.base_name, u32::from(bytes[0]), true);
                }
                bytes.clear();
                torcular_syntax::lopdf::encodings::write_to_bytes(
                    &STANDARD_ENCODING,
                    &text,
                    &mut bytes,
                );
                if bytes.len() == 1 {
                    return standard_width(&self.base_name, u32::from(bytes[0]), false);
                }
            }
            return standard_width(&self.base_name, code, self.win_ansi);
        }
        if self.gb2312 && code < 0x80 {
            // LoadGB2312 sets ansi_widths_fixed_: ASCII is 500, controls 0
            // (cpdf_cidfont.cpp:573-586).
            return if (0x20..=0x7e).contains(&code) {
                500.0
            } else {
                0.0
            };
        }
        self.cid_widths
            .get(&self.cid(code))
            .copied()
            .unwrap_or(self.default_width)
    }

    /// pdfium's substitute spacing heuristic: when a real substitute face's
    /// natural advance differs from the declared `/Widths` entry, shift the
    /// origin by half the excess or scale x, so the painted glyph ends at the
    /// declared advance.  Standard-14 names and vertical writing keep nominal
    /// outlines (cpdf_font.cpp:242-266,451-475).
    pub(crate) fn spacing_adjust(
        &self,
        code: u32,
        font_width: Option<f64>,
        size: f64,
    ) -> Option<(f64, f64)> {
        if self.is_embedded()
            || self.vertical
            || !self.has_widths
            || is_base14_width_name(&self.base_name)
        {
            return None;
        }
        let font_width = font_width?;
        if font_width <= 0.0 {
            return None;
        }
        let pdf_width = self.width(code);
        if pdf_width > font_width + 1.0 {
            Some(((pdf_width - font_width) * size / 2000.0, 1.0))
        } else if pdf_width > 0.0 && pdf_width < font_width {
            Some((0.0, pdf_width / font_width))
        } else {
            None
        }
    }

    /// The vertical displacement (`w1`) for a CID.
    pub fn vertical_width(&self, code: u32) -> f64 {
        self.vertical_widths
            .get(&self.cid(code))
            .map(|metrics| metrics.0)
            .unwrap_or(self.default_vertical_width)
    }

    /// `(v1x, v1y)` for a vertical glyph origin, in 1/1000 em.  A `/W2`
    /// entry supplies both values; otherwise pdfium uses half the horizontal
    /// width and the `/DW2` default y (`cpdf_cidfont.cpp:599-616`).
    pub fn vertical_origin(&self, code: u32) -> (f64, f64) {
        self.vertical_widths
            .get(&self.cid(code))
            .map(|metrics| (metrics.1, metrics.2))
            .unwrap_or((self.width(code) / 2.0, self.default_vertical_origin_y))
    }

    /// Split a PDF string into source-code sized chunks.  Shift-JIS uses
    /// variable-length codes; every other supported composite font uses a
    /// fixed two-byte code.
    pub fn code_chunks<'a>(&self, bytes: &'a [u8]) -> Vec<&'a [u8]> {
        if let Some(cmap) = &self.embedded_cmap {
            return cmap.split(bytes);
        }
        if !self.shift_jis && !self.gbk {
            let code_len = usize::from(self.code_len.max(1));
            return bytes.chunks(code_len).collect();
        }
        let mut chunks = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            let length = if self.shift_jis {
                if (0x81..=0x9f).contains(&byte) || (0xe0..=0xfc).contains(&byte) {
                    2
                } else {
                    1
                }
            } else if (0x81..=0xfe).contains(&byte) {
                2
            } else {
                1
            };
            let end = (index + length).min(bytes.len());
            chunks.push(&bytes[index..end]);
            index = end;
        }
        chunks
    }

    /// Decode one source-code chunk using the font's legacy encoding.
    pub fn decode_legacy(&self, chunk: &[u8]) -> String {
        if self.shift_jis {
            encoding_rs::SHIFT_JIS.decode(chunk).0.into_owned()
        } else if self.gbk {
            encoding_rs::GBK.decode(chunk).0.into_owned()
        } else {
            String::new()
        }
    }

    /// True when a font program is present, either as TrueType/OpenType or
    /// as a Type1/CFF program.
    pub fn is_embedded(&self) -> bool {
        self.font_data.is_some() || self.type1_data.is_some() || self.parsed_cff.is_some()
    }

    /// The CID for a character code.  Identity encodings and ordinary
    /// composite fonts use the code itself; a predefined CMap maps it and a
    /// miss is CID 0 (notdef), not the raw code (pdfium
    /// cpdf_cidfont.cpp:360-380; pdf.js falls back to the code, which stays a
    /// registered text-side disagreement).
    pub fn cid(&self, code: u32) -> u32 {
        if let Some(cmap) = &self.embedded_cmap {
            return u32::from(cmap.cid(code).unwrap_or(0));
        }
        if let Some(mapping) = &self.cid_from_code {
            return mapping.get(&code).copied().map(u32::from).unwrap_or(0);
        }
        code
    }
}
