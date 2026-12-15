//! Glyph id lookup for CFF and sfnt fonts.

use super::*;

impl Font {
    /// The glyph index an embedded CFF program uses for a character code.
    ///
    /// The PDF /Encoding /Differences is authoritative over the CFF's own
    /// /Encoding, which producers often leave as a standard encoding unrelated
    /// to the subset codes, and subset charsets spell glyphs uniXXXX often
    /// enough that the ToUnicode text is tried as well.
    pub(crate) fn cff_glyph_index(&self, code: u32, code_len: u8) -> Option<u32> {
        let font = self.parsed_cff.as_ref()?;
        let cid = self.cid(code) as usize;
        let gid = if font.is_cid {
            font.cid_to_gid.get(cid).copied()
        } else {
                // The PDF `/Encoding /Differences` is authoritative over the
                // CFF's built-in `/Encoding`, which PDF producers often leave
                // as a standard encoding unrelated to the subset codes.
                let by_name = self
                    .simple_glyph_names
                    .get(cid)
                    .filter(|name| !name.is_empty())
                    .and_then(|name| {
                        font.charset
                            .iter()
                            .position(|candidate| candidate == name)
                            .map(|gid| gid as u16)
                    });
                // Subset charsets frequently use Adobe's `uniXXXX`/`uXXXXX`
                // naming: resolve through the ToUnicode text so a code whose
                // Differences name is `lessequal` still finds the charset
                // entry `uni2264`.
                let by_unicode = self
                    .decode(code, code_len)
                    .chars()
                    .find_map(|ch| charset_pos_by_unicode(&font.charset, u32::from(ch)));
            by_name
                .or(by_unicode)
                .or_else(|| font.encoding.get(cid).copied())
                .filter(|gid| *gid != 0)
        };
        gid.map(u32::from)
    }

    pub(crate) fn glyph_id(&self, font: &FontRef<'_>, code: u32, code_len: u8) -> Option<u32> {
        if self.composite {
            if self.substitute.is_some() {
                let text = self.decode(code, code_len);
                let ch = text.chars().next()?;
                return font.charmap().map(ch).map(|gid| gid.to_u32());
            }
            let cid = self.cid(code);
            if let Some(map) = &self.cid_to_gid {
                return map.get(cid as usize).copied().map(u32::from);
            }
            // An sfnt-wrapped CID-keyed CFF selects through its charset
            // position, not CID as GID (ISO 32000-2 9.7.4.2; pdfium
            // cpdf_cidfont.cpp:806-815).
            if let Some(cff) = &self.parsed_cff {
                if cff.is_cid {
                    if let Some(gid) = cff.cid_to_gid.get(cid as usize) {
                        return Some(u32::from(*gid));
                    }
                }
            }
            // An embedded TrueType CID font with a predefined non-Identity
            // CMap and no CIDToGIDMap selects through the face's charmap,
            // not through CID=GID (cpdf_cidfont.cpp:817-846).  An Identity
            // CMap keeps CID=GID: looking the decoded Unicode up in the
            // subset's cmap can return the ORIGINAL face's gid, which the
            // subset no longer carries (the writer's TranslateOut face
            // renumbers its glyphs, so every re-emitted glyph lost its
            // outline while MuPDF's CID path rendered it).
            if !self.identity_encoding
                && self.cid_from_code.is_some()
                && font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf)
            {
                if let Some(ch) = self.decode_char(code, code_len) {
                    if let Some(gid) = font.charmap().map(ch) {
                        return Some(gid.to_u32());
                    }
                }
            }
            return Some(cid);
        }
        // A symbolic TrueType face selects glyphs through its Windows
        // Symbol (3,0) or MacRoman (1,0) cmap, not through Unicode text
        // (pdfium cpdf_truetypefont.cpp:58-145).
        if self.is_embedded()
            && !self.type3
            && font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf)
            && self.flags & 0x4 != 0
            && self.flags & 0x20 == 0
        {
            if let Some(gid) = symbolic_glyph_id(font, self.first_char, code) {
                return Some(gid);
            }
        }
        // A simple embedded TrueType font resolves the code through its
        // /Encoding name first, then the name's Unicode value, then the cmap
        // (pdfium cpdf_truetypefont.cpp:60-113).  This keeps ligature and
        // math names independent of a possibly contradictory ToUnicode map.
        if self.is_embedded() && !self.type3 {
            // A face with only a Windows Symbol (3,0) table masks the code
            // through the 0xF000-family prefixes even when the PDF font is
            // not declared symbolic (cpdf_truetypefont.cpp:58-78).
            if !cmap_has_unicode(font) && cmap_has_symbol(font) {
                if let Some(gid) = symbolic_glyph_id(font, self.first_char, code) {
                    return Some(gid);
                }
            }
            if let Some(name) = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
            {
                let ch = if name == ".notdef" {
                    Some(' ')
                } else {
                    glyph_name_unicode(name)
                };
                if let Some(ch) = ch {
                    if let Some(gid) = font.charmap().map(ch) {
                        if gid.to_u32() != 0 {
                            return Some(gid.to_u32());
                        }
                    }
                }
                if name != ".notdef" {
                    if let Some(gid) = glyph_id_by_name(font, name) {
                        if gid != 0 {
                            return Some(gid);
                        }
                    }
                    // skrifa's name table needs a well-formed post; a
                    // truncated stringData array (Apple Keynote exports write
                    // two extra bytes) leaves it empty, and the glyph then
                    // fell through to "unsupported" and was drawn as a
                    // layout box.  FreeType tolerates the same table, and the
                    // index it returns is the face's, so the skrifa outline
                    // path agrees (KernelRecipes_Perf_Events page 1).
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(data) = &self.font_data {
                        if let Some(gid) = torcular_freetype::glyph_index_by_name(data, 0, name) {
                            if gid != 0 {
                                return Some(gid);
                            }
                        }
                    }
                }
            }
        }
        // A TrueType subset with no cmap still carries post names.  Apple
        // exports (Keynote) strip the cmap and keep MacRomanEncoding, so the
        // code has no glyph through the charmap; pdfium resolves the
        // encoding's glyph name and asks the face for it
        // (cpdf_truetypefont.cpp:60-113).  Match the encoded character's
        // Unicode against the name table instead.
        if self.is_embedded() && !self.type3 && !cmap_has_unicode(font) {
            if let Some(ch) = self.decode_char(code, code_len) {
                for (gid, name) in font.glyph_names().iter() {
                    if glyph_name_unicode(name.as_str()) == Some(ch) {
                        return Some(gid.to_u32());
                    }
                }
            }
        }
        let text = self.decode(code, code_len);
        let ch = text.chars().next()?;
        font.charmap().map(ch).map(|gid| gid.to_u32())
    }

}
