//! Text decoding and encoding: bytes to text, code picking, faithful encoding.

use super::*;

impl Font {
    pub fn decode(&self, code: u32, code_len: u8) -> String {
        match self.decode_text(code, code_len) {
            DecodedText::Char(ch) => ch.to_string(),
            DecodedText::Shared(text) => text.to_string(),
            DecodedText::Owned(text) => text,
            DecodedText::Unmapped => String::new(),
        }
    }

    /// The first character of the decoded text, without building a `String`
    /// for the common single-character case.
    pub fn decode_char(&self, code: u32, code_len: u8) -> Option<char> {
        match self.decode_text(code, code_len) {
            DecodedText::Char(ch) => Some(ch),
            DecodedText::Shared(text) => text.chars().next(),
            DecodedText::Owned(text) => text.chars().next(),
            DecodedText::Unmapped => None,
        }
    }

    /// Decode one character code, keeping single-character mappings as a
    /// `char` and simple-font table entries shared.
    pub fn decode_text(&self, code: u32, code_len: u8) -> DecodedText {
        if let Some(map) = &self.to_unicode {
            if let Some(units) = map.get(code, code_len) {
                return DecodedText::from_utf16(&units);
            }
        }
        if !self.unicode_utf16 {
            if let Some(map) = &self.cid_unicode {
                // Values are full codepoints, including non-BMP
                // (Adobe-Japan1 CID 13706 = U+20BB7; the Japan1-UCS2 CMap
                // carries multi-unit entries that pdf.js reads as
                // surrogate pairs — pdf.js issue16176.pdf).
                if let Some(unicode) = map.get(&self.cid(code)) {
                    if let Some(ch) = char::from_u32(*unicode) {
                        return DecodedText::Char(ch);
                    }
                }
            }
        }
        if (self.shift_jis || self.gbk) && code_len > 0 {
            let bytes = code.to_be_bytes();
            let start = 4usize.saturating_sub(usize::from(code_len));
            return DecodedText::Owned(self.decode_legacy(&bytes[start..]));
        }
        if self.standard_font_cid {
            // Arial Black descendants diverge from the Helvetica glyph
            // order at three slots; pdf.js overlays a supplemental map
            // (issue5801.pdf: 'Rozkład', 'poniedziałek', 'ą', 'Ś').
            if let Some(ch) = unicode_for_cid(
                code,
                is_arial_black(&self.base_name),
                is_calibri(&self.base_name),
            ) {
                return DecodedText::Char(ch);
            }
        }
        if (self.unicode_utf16 || self.identity_encoding) && code <= u32::from(u16::MAX) {
            return DecodedText::Char(char::from_u32(code).unwrap_or('\u{FFFD}'));
        }
        if !self.composite {
            // /Differences explicitly names this code /.notdef: the font has
            // no glyph here, so the code contributes no printable text.
            // pdfium resolves the code to a space through the /Differences
            // table; without this branch the raw-char fallback printed "Â"
            // for code 0xC2 (pdf.js issue11403_reduced.pdf).
            if self
                .simple_glyph_names
                .get(code as usize)
                .is_some_and(|name| name == ".notdef")
            {
                return DecodedText::Char(' ');
            }
            if let Some(text) = self.simple_text.get(&(code as u8)) {
                return DecodedText::Shared(Arc::clone(text));
            }
        }
        if self.composite {
            DecodedText::Char('\u{FFFD}')
        } else if self.base_encoding_table.is_some() {
            // A known base encoding (WinAnsi/Standard/MacRoman) that does not
            // name this code has no character here: ISO 32000-1 9.6.6.2 and
            // Annex D define the table, and an undefined code is not a text
            // character.  pdfium's text page drops these glyphs (the
            // example_055 character grid draws bytes 0x00-0x1F); emitting the
            // raw code (previous behaviour) and pdf.js's fallback characters
            // are both inventions.
            DecodedText::Unmapped
        } else {
            match code as u8 {
                0 => DecodedText::Char('\u{FFFD}'),
                byte => DecodedText::Char(char::from(byte)),
            }
        }
    }

    /// The font's code for one Unicode character and that code's byte length:
    /// the reverse ToUnicode map, which is how a field's Unicode value reaches
    /// a composite font (CPDF_Font::UnicodeToCharCode).
    pub fn encode_char(&self, ch: char) -> Option<(u32, u8)> {
        let map = self.to_unicode.as_ref()?;
        let mut units = [0u16; 2];
        let units = ch.encode_utf16(&mut units);
        let entries = map.get_source_codes_for_unicode(units)?;
        let entry = entries
            .iter()
            .find(|entry| entry.code_len == self.code_len.max(1))
            .or_else(|| entries.first())?;
        (entry.code_len != 0 && entry.code_len <= 4).then_some((entry.source_code, entry.code_len))
    }

    /// Encodes `text` back into this font's character codes.  Simple fonts
    /// use their code-to-text map; composite fonts use the reverse ToUnicode
    /// map.  Returns `None` when any character is outside the font's existing
    /// repertoire, which is the signal for a caller to fall back to an
    /// overlay with a substitute font.
    pub fn encode_text(&self, text: &str) -> Option<Vec<u8>> {
        // A ToUnicode map is the authoritative character mapping for text
        // extraction; prefer it so an in-place edit preserves the logical
        // text even when the font's base encoding disagrees.
        if let Some(map) = &self.to_unicode {
            let mut bytes = Vec::with_capacity(text.len() * usize::from(self.code_len.max(1)));
            let mut complete = true;
            for ch in text.chars() {
                let mut units = [0u16; 2];
                let units = ch.encode_utf16(&mut units);
                let Some(entries) = map.get_source_codes_for_unicode(units) else {
                    complete = false;
                    break;
                };
                let Some(entry) = entries
                    .iter()
                    .find(|entry| entry.code_len == self.code_len.max(1))
                    .or_else(|| entries.first())
                else {
                    complete = false;
                    break;
                };
                let len = usize::from(entry.code_len);
                if len == 0 || len > 4 {
                    complete = false;
                    break;
                }
                let be = entry.source_code.to_be_bytes();
                bytes.extend_from_slice(&be[4 - len..]);
            }
            if complete {
                return Some(bytes);
            }
        }

        if self.composite && self.to_unicode.is_some() {
            // Second chance per character: an incomplete ToUnicode map must
            // never fall through to the codepoint-as-code identity branch —
            // for an Identity-H font that turns a space into 0x0020 (which
            // the ToUnicode map extracts as '=') and a non-BMP character
            // into UTF-16 surrogates (extracted as U+FFFD).  The embedded
            // face's own cmap reaches characters the map omits; whitespace
            // has no code at all and stays None here (callers that emit
            // text use [`Self::encode_text_pieces`] to turn it into an
            // advance instead).
            let mut bytes = Vec::with_capacity(text.len() * usize::from(self.code_len.max(1)));
            for ch in text.chars() {
                let code = self.reverse_code_for_char(ch)?;
                let be = code.to_be_bytes();
                bytes.extend_from_slice(&be[4 - usize::from(self.code_len.max(1))..]);
            }
            return Some(bytes);
        }

        if !self.composite && !self.simple_text.is_empty() {
            let mut bytes = Vec::with_capacity(text.len());
            for ch in text.chars() {
                let mut encoded = None;
                for code in 0u8..=255 {
                    if self.simple_text.get(&code).is_some_and(|mapped| {
                        let mut buf = [0u8; 4];
                        mapped.as_ref() == ch.encode_utf8(&mut buf)
                    }) {
                        encoded = Some(code);
                        break;
                    }
                }
                bytes.push(encoded?);
            }
            return Some(bytes);
        }

        if !self.composite && self.simple_text.is_empty() && self.to_unicode.is_none() {
            // A missing font resource falls back to Helvetica metrics with no
            // parsed encoding table.  ASCII maps directly for that case.
            if text.is_ascii() {
                return Some(text.bytes().collect());
            }
            return None;
        }

        if self.shift_jis || self.gbk {
            let (bytes, _, had_errors) = if self.shift_jis {
                encoding_rs::SHIFT_JIS.encode(text)
            } else {
                encoding_rs::GBK.encode(text)
            };
            if had_errors {
                return None;
            }
            return Some(bytes.into_owned());
        }

        if self.composite && self.unicode_utf16 {
            // A predefined UTF16 CMap stores UTF-16BE code units directly.
            let mut bytes = Vec::with_capacity(text.len() * 2);
            for ch in text.chars() {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    bytes.extend_from_slice(&unit.to_be_bytes());
                }
            }
            return Some(bytes);
        }

        if self.composite && self.identity_encoding && self.to_unicode.is_none() {
            // An Identity-H font with no ToUnicode map extracts the CID
            // itself as a UTF-16 code unit (pdfium CPDF_Font semantics), so
            // the codepoint is the code.  With a ToUnicode map present the
            // code is a CID, not a codepoint — the per-character ladder
            // above already failed and emitting codepoints here would paint
            // unrelated glyphs.
            let mut bytes = Vec::with_capacity(text.len() * 2);
            for ch in text.chars() {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    bytes.extend_from_slice(&unit.to_be_bytes());
                }
            }
            return Some(bytes);
        }

        None
    }

    /// Encodes `text` into code runs and advances for callers that emit a
    /// show operation.  Characters outside the font's repertoire become a
    /// [`TextPiece::Gap`] when they are whitespace (subset fonts routinely
    /// omit the space glyph from their ToUnicode map, so a line laid out
    /// with spaces has no code for them); any other missing character
    /// returns `None` and the caller falls back to a substitute font.
    pub fn encode_text_pieces(&self, text: &str) -> Option<Vec<TextPiece>> {
        // A pure non-whitespace string takes the whole-string fast path.
        // Whitespace never does: TeX fonts map ' ' to the VISIBLESPACE glyph
        // (U+2423), so encoding a space paints a box — whitespace must become
        // an advance unless the font's own code decodes back to it.
        if !text.chars().any(char::is_whitespace) {
            if let Some(bytes) = self.encode_text(text) {
                return Some(vec![TextPiece::Codes(bytes)]);
            }
        }
        if !self.composite {
            // Fall through to the per-character path below too: simple fonts
            // cover the same ground through `reverse_code_for_char`.
        }
        let code_len = usize::from(self.code_len.max(1).min(4));
        let mut pieces = Vec::new();
        let mut codes: Vec<u8> = Vec::new();
        for ch in text.chars() {
            let candidate = self.reverse_code_for_char(ch);
            // A whitespace code is usable only when it decodes back to the
            // SAME whitespace (a real space glyph, not TeX's visiblespace).
            let code = candidate.filter(|code| {
                !ch.is_whitespace()
                    || matches!(
                        self.decode_text(*code, self.code_len.max(1)),
                        DecodedText::Char(decoded) if decoded == ch
                    )
            });
            match code {
                Some(code) => {
                    let be = code.to_be_bytes();
                    codes.extend_from_slice(&be[4 - code_len..]);
                }
                None if ch.is_whitespace() => {
                    if !codes.is_empty() {
                        pieces.push(TextPiece::Codes(std::mem::take(&mut codes)));
                    }
                    let advance = candidate
                        .map(|code| self.width(code))
                        .filter(|width| *width > 0.0)
                        .unwrap_or(if ch == '\t' { 500.0 } else { 250.0 });
                    pieces.push(TextPiece::Gap(advance));
                }
                None => return None,
            }
        }
        if !codes.is_empty() {
            pieces.push(TextPiece::Codes(codes));
        }
        if pieces.is_empty() {
            return None;
        }
        Some(pieces)
    }

    /// Whether re-encoding `text` through this font and decoding the codes
    /// back yields the same non-whitespace characters.  Verbatim
    /// re-emission uses this to decide between the ORIGINAL face and the
    /// substitute output font: a font whose encode/decode ladder is lossy
    /// (ligature tables, one-way Differences names) would change the
    /// clone's readback text, so such runs stay in the output font —
    /// typography (size, baseline) is carried separately either way.
    pub fn encodes_text_faithfully(&self, text: &str) -> bool {
        let Some(pieces) = self.encode_text_pieces(text) else {
            return false;
        };
        let code_len = self.code_len.max(1);
        let step = usize::from(code_len);
        if step == 0 {
            return false;
        }
        let mut decoded = String::new();
        for piece in pieces {
            match piece {
                TextPiece::Gap(_) => decoded.push(' '),
                TextPiece::Codes(bytes) => {
                    for chunk in bytes.chunks(step) {
                        if chunk.len() < step {
                            return false;
                        }
                        let mut code = 0u32;
                        for byte in chunk {
                            code = (code << 8) | u32::from(*byte);
                        }
                        match self.decode_text(code, code_len) {
                            DecodedText::Char(ch) => decoded.push(ch),
                            DecodedText::Shared(text) => decoded.push_str(&text),
                            DecodedText::Owned(text) => decoded.push_str(&text),
                            // A code with no character contributes nothing here.
                            DecodedText::Unmapped => {}
                        }
                    }
                }
            }
        }
        let normalize =
            |value: &str| -> String { value.chars().filter(|ch| !ch.is_whitespace()).collect() };
        normalize(&decoded) == normalize(text)
    }

    /// The best source code for `ch` when the caller knows the glyph's
    /// expected advance: math faces contain several visually different
    /// variants of the same character (sized braces/parens/operators share
    /// one ToUnicode destination), and the reverse map's first entry can be
    /// the wrong variant.  Among the codes that decode to `ch`, pick the one
    /// whose width matches `advance_pt` at `size_pt`.
    pub fn pick_code_for_char(
        &self,
        ch: char,
        advance_pt: Option<f64>,
        size_pt: f64,
    ) -> Option<u32> {
        let mut candidates: Vec<u32> = Vec::new();
        if let Some(map) = &self.to_unicode {
            let mut units = [0u16; 2];
            let units = ch.encode_utf16(&mut units);
            if let Some(entries) = map.get_source_codes_for_unicode(units) {
                for entry in entries {
                    if (1..=4).contains(&entry.code_len) {
                        candidates.push(entry.source_code);
                    }
                }
            }
        }
        if candidates.is_empty() {
            if let Some(code) = self.reverse_code_for_char(ch) {
                candidates.push(code);
            }
        }
        if candidates.len() <= 1 {
            return candidates.first().copied();
        }
        match (advance_pt, size_pt > 0.0) {
            (Some(advance), true) if advance > 0.0 => {
                let target = advance / size_pt * 1000.0;
                candidates.sort_by(|a, b| {
                    let da = (self.width(*a) - target).abs();
                    let db = (self.width(*b) - target).abs();
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            _ => {}
        }
        candidates.first().copied()
    }
}
