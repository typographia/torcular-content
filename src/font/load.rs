//! Font construction: standard 14, dictionary loading, substitution and the font request.

use super::*;

impl Font {
    /// The standard Helvetica fallback used when a file references a missing
    /// or null font resource.
    pub fn helvetica() -> Self {
        Self {
            base_name: std::sync::Arc::from("Helvetica"),
            ..Self::default()
        }
    }

    pub fn from_dict(doc: &Document, dict: &Dictionary) -> Self {
        Self::from_dict_with_search(doc, dict, &FontSearch::bundled())
    }

    /// Like [`Font::from_dict`], but with an explicit font search
    /// configuration.  A [`FontSearch`] is cheap to clone and shares its scan
    /// and font caches.
    pub fn from_dict_with_search(doc: &Document, dict: &Dictionary, search: &FontSearch) -> Self {
        let mut font = Self::default();

        let mut base_bytes: &[u8] = b"";
        if let Ok(name) = dict.get_deref(b"BaseFont", doc).and_then(Object::as_name) {
            base_bytes = name;
            font.base_name = String::from_utf8_lossy(name).into_owned().into();
        }

        if let Ok(subtype) = dict.get_deref(b"Subtype", doc).and_then(Object::as_name) {
            font.composite = subtype == b"Type0";
            font.type3 = subtype == b"Type3";
            if subtype == b"TrueType" {
                if let Some(name) = chinese_gb2312_name(base_bytes) {
                    let has_font_file2 = dict
                        .get_deref(b"FontDescriptor", doc)
                        .and_then(Object::as_dict)
                        .is_ok_and(|descriptor| descriptor.get(b"FontFile2").is_ok());
                    if !has_font_file2 {
                        font.composite = true;
                        font.gb2312 = true;
                        font.code_len = 2;
                        font.gbk = true;
                        font.cid_from_code = cmap::predefined(b"GBK-EUC-H");
                        font.cid_unicode = cmap::adobe_gb1_ucs2();
                        font.base_name = name.to_string().into();
                    }
                }
            }
        }

        if let Ok(matrix) = dict
            .get_deref(b"FontMatrix", doc)
            .and_then(Object::as_array)
        {
            let values = matrix
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            if values.len() == 6 && values[0].is_finite() && values[0] != 0.0 {
                font.font_matrix = [
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                    f64::from(values[3]),
                    f64::from(values[4]),
                    f64::from(values[5]),
                ];
                font.font_matrix_a = f64::from(values[0]);
            }
        }

        if font.type3 {
            font.read_type3(doc, dict);
        }

        if font.gb2312 {
            // Configured as GBK-EUC-H above; there is no descendant dict.
        } else if font.composite {
            font.code_len = 2;
            let encoding = dict
                .get_deref(b"Encoding", doc)
                .and_then(Object::as_name)
                .ok();
            font.vertical = encoding.is_some_and(|name| name.ends_with(b"-V"));
            font.identity_encoding = encoding.is_some_and(|name| name.starts_with(b"Identity"));
            if let Some(name) = encoding {
                // Shift-JIS and GBK legacy decoders also decide the byte
                // chunking; the CMap table itself supplies code -> CID.
                font.shift_jis = name.windows(4).any(|window| window == b"RKSJ");
                font.gbk = name.starts_with(b"GBK");
            }
            font.cid_from_code = encoding.and_then(cmap::predefined);
            font.read_descendant(doc, dict);
        } else {
            font.first_char = dict
                .get_deref(b"FirstChar", doc)
                .and_then(Object::as_i64)
                .unwrap_or(0)
                .clamp(0, u16::MAX as i64) as u16;

            if let Ok(widths) = dict.get_deref(b"Widths", doc).and_then(Object::as_array) {
                font.has_widths = true;
                font.widths = widths
                    .iter()
                    .filter_map(|object| doc.dereference(object).ok())
                    .filter_map(|(_, object)| object.as_float().ok())
                    // pdfium stores non-Type3 simple-font widths as integer
                    // glyph units; fractional /Widths entries are truncated.
                    // Type3 keeps the exact value because the FontMatrix
                    // scale is applied afterwards.
                    .map(|value| {
                        if font.type3 {
                            f64::from(value)
                        } else {
                            f64::from(value).trunc()
                        }
                    })
                    .collect();
            }
        }

        // The descriptor's /Flags decide the no-/Encoding default ladder in
        // read_encoding, so it must be parsed first (pdf.js
        // evaluator.js:3818-3839 reads flags before defaulting the encoding).
        if let Ok(descriptor) = dict
            .get_deref(b"FontDescriptor", doc)
            .and_then(Object::as_dict)
        {
            font.read_descriptor(doc, descriptor);
        }
        // Parse the embedded Type1/CFF program before the encoding so
        // read_encoding's built-in-encoding overlay (pdf.js
        // adjustType1ToUnicode) can consult the parsed program.
        font.parse_legacy_program();
        font.read_encoding(doc, dict);
        font.win_ansi = uses_win_ansi(doc, dict);

        // A font with no descriptor still needs a sensible ink box; use the
        // ascent/descent rather than a zero-height box.
        if font.bbox == [0.0, -0.2, 1.0, 0.8] {
            font.bbox = [0.0, font.descent, 1.0, font.ascent];
        }

        // The base glyph-order table stays the text base even when a partial
        // /ToUnicode is present; `decode` consults ToUnicode per code first
        // and falls back here (pdfium cpdf_cidfont.cpp:318-333, pdf.js
        // standard_fonts.js:getGlyphMapForStandardFonts).  A /CIDToGIDMap
        // stream breaks the assumption: CIDs no longer index the standard
        // glyph order, so the glyph-order text table would map them to
        // unrelated chars (pdf.js issue11915.pdf — Arial-ItalicMT Identity-H
        // with CIDToGIDMap extracts as the raw chars, like pdfium).
        font.standard_font_cid = font.composite
            && font.identity_encoding
            && !font.is_embedded()
            && font.cid_to_gid.is_none()
            && is_standard_base_name(&font.base_name);
        font.apply_builtin_encoding(dict);
        font.resolve_substitute(search);
        font
    }

    /// Resolve a non-embedded font to a bundled or installed substitute.
    /// Embedded programs always win; Type3 glyphs are procedures, not fonts.
    pub(crate) fn resolve_substitute(&mut self, search: &FontSearch) {
        if self.type3 || self.is_embedded() {
            return;
        }
        let mut request = self.font_request();
        // pdfium chooses a CJK face from the CIDSystemInfo ordering; the
        // document's base name is often a subset tag or a vendor name that no
        // Latin substitution face covers.
        let cjk = if self.gb2312 || self.gbk {
            Some("SimSun")
        } else if self.shift_jis {
            Some("MS Mincho")
        } else {
            self.cid_ordering
                .as_deref()
                .and_then(|ordering| match ordering {
                    "GB1" => Some("SimSun"),
                    "Japan1" => Some("MS Mincho"),
                    "CNS1" => Some("MingLiU"),
                    "Korea1" => Some("Batang"),
                    _ => None,
                })
        };
        // The charset follows the font's encoding / CID ordering, not its
        // name (cfx_fontmapper.cpp GetCharset): a simple font with a Latin
        // encoding is ANSI even when its family name is a CJK one.
        request.cjk = if self.gb2312 || self.gbk {
            CjkCharset::Gb
        } else if self.shift_jis {
            CjkCharset::Japan
        } else {
            match self.cid_ordering.as_deref() {
                Some("GB1") => CjkCharset::Gb,
                Some("Japan1") => CjkCharset::Japan,
                Some("CNS1") => CjkCharset::Big5,
                Some("Korea1") => CjkCharset::Hangul,
                _ => CjkCharset::None,
            }
        };
        if let Some(family) = cjk {
            request.family = family.to_string();
        }
        // pdfium keeps the built-in Foxit standard-14 faces for these names
        // even when the host has metric-compatible system fonts; use the same
        // faces so the per-character bboxes and rasterisation match.
        let substitute = if is_standard_base_name(&self.base_name) {
            FontSearch::bundled().resolve(&request)
        } else {
            search.resolve(&request)
        };
        let Some(substitute) = substitute else {
            return;
        };
        if !self.has_descriptor {
            self.ascent = substitute.ascent;
            self.descent = substitute.descent;
            self.bbox = substitute.bbox;
        }
        // A Type 1 substitute (the generic Chrome Sans/Serif faces) has no
        // sfnt program, so its glyphs come from the Type 1 charstring
        // interpreter and are addressed by name, exactly like an embedded
        // Type 1 font.
        if let Some(type1) = substitute.type1_program() {
            self.parsed_type1 = Some(type1);
        }
        // A substituted bare-CFF face (the bundled Foxit standard-14 and
        // generic faces) also feeds the outline path: large text and text with
        // a pattern colour draw outlines, and they must use the same face the
        // bitmap path would.
        if self.parsed_cff.is_none() {
            if let Some(cff) = substitute.cff_program() {
                self.parsed_cff = Some(cff);
            }
        }
        self.substitute = Some(substitute);
    }

    pub(crate) fn font_request(&self) -> FontRequest {
        // pdf.js treats a missing /FontDescriptor as simulated flags and skips
        // the name-based serif guess; only a real descriptor lets the /Flags
        // Serif bit or the serif family table decide (Font in fonts.js).
        let flags = self.has_descriptor.then_some(self.flags as i32);
        let mut request = FontRequest::from_base_font_with_flags(&self.base_name, flags);
        request.bold |=
            self.font_weight.is_some_and(|weight| weight >= 600.0) || self.flags & (1 << 18) != 0;
        request.italic |=
            self.italic_angle.is_some_and(|angle| angle != 0.0) || self.flags & 0x40 != 0;
        request
    }

}
