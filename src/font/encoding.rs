//! Encodings: built-in tables, Type1 overlays, descendant and descriptor reading.

use super::*;

impl Font {
    /// The character code whose extraction text is `ch`: the reverse
    /// ToUnicode entry first (it preserves the logical text), then the
    /// embedded face's own cmap with the Identity code = glyph-id identity.
    pub(crate) fn reverse_code_for_char(&self, ch: char) -> Option<u32> {
        if let Some(map) = &self.to_unicode {
            let mut units = [0u16; 2];
            let units = ch.encode_utf16(&mut units);
            if let Some(entries) = map.get_source_codes_for_unicode(units) {
                if let Some(entry) = entries
                    .iter()
                    .find(|entry| entry.code_len == self.code_len.max(1))
                    .or_else(|| entries.first())
                {
                    if (1..=4).contains(&entry.code_len) {
                        return Some(entry.source_code);
                    }
                }
            }
        }
        if !self.composite {
            // Reverse through the SIMPLE font's own decode ladder: the
            // /Differences glyph-name table and built-in encodings reach
            // characters the ToUnicode reverse map lacks (a ł that the
            // producer only encoded through the glyph name).  The scan
            // returns the code whose extraction text round-trips, i.e. the
            // same code the source page painted.
            let code_len = self.code_len.max(1);
            let mut buffer = [0u8; 4];
            let target = ch.encode_utf8(&mut buffer);
            for code in 0u32..=255 {
                let matches = match self.decode_text(code, code_len) {
                    DecodedText::Char(candidate) => {
                        candidate.encode_utf8(&mut [0u8; 4]) == target
                    }
                    DecodedText::Shared(text) => text.as_ref() == &*target,
                    DecodedText::Owned(text) => text.as_str() == &*target,
                    DecodedText::Unmapped => false,
                };
                if matches {
                    return Some(code);
                }
            }
        }
        if self.identity_encoding {
            // An Identity encoding extracts a code with no ToUnicode entry as
            // the code value itself (pdfium CPDF_Font semantics), so a
            // character whose own value decodes back to it has exactly that
            // code.  Subset fonts carry Latin residue glyphs this way: the
            // producer never gave the glyph a ToUnicode entry, extraction
            // reads '~' (U+007E) or 'ı' (U+0131), and the embedded cmap has
            // no such character — only the identity round-trip recovers the
            // code that paints the original glyph.
            let candidate = ch as u32;
            if candidate <= u32::from(u16::MAX)
                && self.decode(candidate, self.code_len.max(1)) == ch.to_string()
            {
                return Some(candidate);
            }
            let data = self.font_data.as_ref()?;
            let face = FontRef::new(data).ok()?;
            let gid = face.charmap().map(ch)?.to_u32();
            if gid == 0 {
                return None;
            }
            let code = match &self.cid_to_gid {
                None => gid,
                Some(map) => map
                    .iter()
                    .position(|&candidate| u32::from(candidate) == gid)
                    .map(|cid| cid as u32)?,
            };
            if code <= u32::from(u16::MAX) && self.glyph_id(&face, code, self.code_len.max(1)) == Some(gid) {
                return Some(code);
            }
        }
        None
    }

    /// A Type1 font without `/Encoding` uses its font program's built-in
    /// encoding.  Prefer those glyph names over the StandardEncoding fallback.
    pub(crate) fn apply_builtin_encoding(&mut self, dict: &Dictionary) {
        if dict.get(b"Encoding").is_ok() {
            return;
        }
        if let Some(font) = &self.parsed_type1 {
            for (code, name) in font.encoding.iter().enumerate() {
                if name.is_empty() {
                    continue;
                }
                let Some(glyph) = Glyph::from_name(name.as_bytes()) else {
                    continue;
                };
                let Some(ch) = char::decode_utf16([glyph.utf16_code_unit()])
                    .next()
                    .and_then(Result::ok)
                else {
                    continue;
                };
                self.simple_text
                    .insert(code as u8, Arc::from(ch.to_string()));
            }
            return;
        }
        if let Some(font) = &self.parsed_cff {
            if font.is_cid {
                return;
            }
            for code in 0..=255usize {
                let Some(gid) = font.encoding.get(code).copied().map(usize::from) else {
                    continue;
                };
                let Some(name) = font.charset.get(gid) else {
                    continue;
                };
                let Some(glyph) = Glyph::from_name(name.as_bytes()) else {
                    continue;
                };
                let Some(ch) = char::decode_utf16([glyph.utf16_code_unit()])
                    .next()
                    .and_then(Result::ok)
                else {
                    continue;
                };
                self.simple_text
                    .insert(code as u8, Arc::from(ch.to_string()));
            }
        }
    }

    /// Overlays the embedded Type1/CFF font program's built-in encoding onto
    /// the text map for codes `/Differences` does not name (pdf.js
    /// `adjustType1ToUnicode`, worker 25204).  Only names the standard AGL
    /// resolves apply — pdf.js skips unmappable names here — and the overlay
    /// overwrites the base-encoding text, matching `CharCodeMap.amend`.
    pub(crate) fn overlay_type1_builtin_encoding(&mut self, named_codes: &[bool; 256]) {
        if let Some(font) = &self.parsed_type1 {
            for (code, name) in font.encoding.iter().enumerate() {
                if named_codes[code] || name.is_empty() {
                    continue;
                }
                if let Some(DifferencesText::Unicode(text)) = differences_name_text(name, false) {
                    self.simple_text.insert(code as u8, Arc::from(text));
                }
            }
            return;
        }
        if let Some(font) = &self.parsed_cff {
            if font.is_cid {
                return;
            }
            for code in 0..=255usize {
                if named_codes[code] {
                    continue;
                }
                let Some(gid) = font.encoding.get(code).copied().map(usize::from) else {
                    continue;
                };
                let Some(name) = font.charset.get(gid) else {
                    continue;
                };
                if let Some(DifferencesText::Unicode(text)) = differences_name_text(name, false) {
                    self.simple_text.insert(code as u8, Arc::from(text));
                }
            }
        }
    }

    pub(crate) fn read_descendant(&mut self, doc: &Document, dict: &Dictionary) {
        let Ok(descendants) = dict
            .get_deref(b"DescendantFonts", doc)
            .and_then(Object::as_array)
        else {
            return;
        };
        let Some(first) = descendants.first() else {
            return;
        };
        let Some(descendant) = doc
            .dereference(first)
            .ok()
            .and_then(|(_, object)| object.as_dict().ok())
        else {
            return;
        };

        if let Ok(info) = descendant
            .get_deref(b"CIDSystemInfo", doc)
            .and_then(Object::as_dict)
        {
            let registry = info
                .get_deref(b"Registry", doc)
                .ok()
                .and_then(|object| object.as_name().or_else(|_| object.as_str()).ok())
                .unwrap_or_default();
            let ordering = info
                .get_deref(b"Ordering", doc)
                .ok()
                .and_then(|object| object.as_name().or_else(|_| object.as_str()).ok())
                .unwrap_or_default();
            if !ordering.is_empty() {
                self.cid_ordering = Some(String::from_utf8_lossy(ordering).into_owned().into());
            }
            if registry == b"Adobe" || registry.is_empty() {
                self.cid_unicode = match ordering {
                    b"Japan1" => cmap::adobe_japan1_ucs2(),
                    b"GB1" => cmap::adobe_gb1_ucs2(),
                    b"CNS1" => cmap::adobe_cns1_ucs2(),
                    b"Korea1" => cmap::adobe_korea1_ucs2(),
                    _ => None,
                };
            }
        }

        if let Ok(default) = descendant.get_deref(b"DW", doc).and_then(Object::as_float) {
            self.default_width = f64::from(default);
        }

        if let Ok(widths) = descendant.get_deref(b"W", doc).and_then(Object::as_array) {
            self.cid_widths = parse_cid_widths(doc, widths);
        }
        if let Ok(default) = descendant.get_deref(b"DW2", doc).and_then(Object::as_array) {
            if let Some(value) = default
                .first()
                .and_then(|object| doc.dereference(object).ok())
                .and_then(|(_, object)| object.as_float().ok())
            {
                self.default_vertical_origin_y = f64::from(value);
            }
            if let Some(value) = default
                .get(1)
                .and_then(|object| doc.dereference(object).ok())
                .and_then(|(_, object)| object.as_float().ok())
            {
                self.default_vertical_width = f64::from(value);
            }
        }
        if let Ok(widths) = descendant.get_deref(b"W2", doc).and_then(Object::as_array) {
            self.vertical_widths = parse_vertical_widths(doc, widths);
        }
        if let Ok(map) = descendant
            .get_deref(b"CIDToGIDMap", doc)
            .and_then(Object::as_stream)
        {
            if let Ok(data) = map.get_plain_content() {
                let (pairs, _) = data.as_chunks::<2>();
                self.cid_to_gid =
                    Some(pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect());
            }
        }

        if let Ok(descriptor) = descendant
            .get_deref(b"FontDescriptor", doc)
            .and_then(Object::as_dict)
        {
            self.read_descriptor(doc, descriptor);
        }
        self.parse_legacy_program();
    }

    pub(crate) fn read_encoding(&mut self, doc: &Document, dict: &Dictionary) {
        // `/ToUnicode` is the authoritative text mapping, even when the font
        // also has an `/Encoding` dictionary (Type3 and subset fonts commonly
        // have both).
        if let Ok(stream) = dict
            .get_deref(b"ToUnicode", doc)
            .and_then(Object::as_stream)
        {
            if let Ok(content) = stream.get_plain_content() {
                if let Ok(map) = ToUnicodeCMap::parse(content) {
                    self.to_unicode = Some(Arc::new(map));
                }
            }
        }

        if let Ok(stream) = dict.get_deref(b"Encoding", doc).and_then(Object::as_stream) {
            if let Ok(data) = stream.get_plain_content() {
                if let Some(cmap) = EmbeddedCmap::parse(&data) {
                    self.embedded_cmap = Some(Arc::new(cmap));
                }
            }
        }
        // A simple font with no /Encoding entry falls back by construction:
        // StandardEncoding normally, WinAnsiEncoding for a TrueType without
        // the Nonsymbolic flag, and MacRomanEncoding for a symbolic font —
        // the same ladder pdf.js applies (evaluator.js:3818-3839).  Without
        // this, a symbolic TrueType like TSCInaimathi extracts Latin-1 chars
        // (code identity) where pdf.js and pdfium show MacRomanEncoding text
        // (pdf.js bug894572.pdf: 0xC0 -> "¿", 0xC3 -> "√", not "À"/"Ã").
        let mut applied_default_encoding = false;
        // A /ToUnicode CMap suppresses the default ladder entirely: pdf.js
        // returns the ToUnicode as-is and only builds an encoding fallback
        // when an explicit /Encoding exists (evaluator.js:3973-3981 gates
        // fallbackToUnicode on hasEncoding).  Without an /Encoding the
        // codes the ToUnicode omits extract as the raw char — issue6721:
        // code 0xE0 stays U+00E0, not MacRoman's dagger-double.
        // The gate is the map's size, not its presence
        // (hasIncludedToUnicodeMap = !!properties.toUnicode?.size,
        // evaluator.js:36929): an empty shell CMap — producers emit
        // `0 beginbfchar` headers with no entries — does not suppress the
        // ladder.  issue1350: embedded symbolic Arial subsets with an empty
        // ToUnicode extracted raw Latin-1 code points (0xA5 '¥', 0xD5 'Õ')
        // where pdf.js and pdfium resolve the codes through the symbolic
        // default (MacRoman: 0xA5 -> U+2022 bullet, 0xD5 -> U+2019).
        let to_unicode_maps = self.to_unicode.as_ref().is_some_and(|map| !map.is_empty());
        // pdf.js's baseEncodingName (evaluator.js:3693-3737): a bare
        // /Encoding name or a dict /BaseEncoding name counts only when it
        // names a predefined encoding (table-114 whitelist); anything else
        // (issue5070's sibling cNNN dicts, bug859204's /Encoding /NULL)
        // normalizes to null and the flags ladder decides.  The base table
        // REPLACES the ladder as the default encoding, and the base-rescue
        // in the /Differences overlay consults it per code.
        let base_table: Option<&'static torcular_syntax::lopdf::encodings::CodedCharacterSet> =
            dict.get_deref(b"Encoding", doc)
                .ok()
                .and_then(|object| match &object {
                    Object::Name(name) => Some(name.as_slice()),
                    Object::Dictionary(encoding_dict) => encoding_dict
                        .get(b"BaseEncoding")
                        .ok()
                        .and_then(|base| Object::as_name(&base).ok()),
                    _ => None,
                })
                .and_then(|name| match name {
                    b"MacRomanEncoding" => Some(&MAC_ROMAN_ENCODING),
                    b"WinAnsiEncoding" => Some(&WIN_ANSI_ENCODING),
                    b"StandardEncoding" => Some(&STANDARD_ENCODING),
                    _ => None,
                });

        self.base_encoding_table = base_table;
        let mut applied_default_encoding = false;
        // Prefill only when a predefined base table replaces the ladder
        // (issue5070: /BaseEncoding /WinAnsiEncoding behind a cNNN
        // /Differences dict) or when the font has no /Encoding at all
        // (the plain ladder).  A dict /Encoding with /Differences and no
        // base name (Type3 specimen fonts naming glyphs aNN, or
        // issue9655's Cxx-hex family) resolves through its own overlay —
        // a default-table prefill would leak Standard/Latin text into
        // codes the differences deliberately leave unmapped.
        let prefill = base_table.is_some() || dict.get(b"Encoding").is_err();
        if !self.composite && !self.type3 && prefill && !to_unicode_maps {
            let symbolic = self.flags & 0x4 != 0;
            let nonsymbolic = self.flags & 0x20 != 0;
            let truetype = dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|name| name == b"TrueType");
            // The Symbol/Dingbats/Wingdings name heuristic applies only to
            // non-embedded fonts (pdf.js evaluator.js:3827-3837).
            let symbols_named = !self.is_embedded()
                && (self.base_name.to_ascii_lowercase().contains("symbol")
                    || self.base_name.to_ascii_lowercase().contains("dingbats")
                    || self.base_name.to_ascii_lowercase().contains("wingdings"));
            let default_table: &torcular_syntax::lopdf::encodings::CodedCharacterSet =
                if !self.is_embedded() && self.base_name.to_ascii_lowercase().contains("wingdings")
                {
                    // pdf.js's /Wingdings/i override (evaluator.js:3834-3836):
                    // a non-embedded Wingdings-named font codes WinAnsi text
                    // regardless of the dictionary's encoding or the flags —
                    // issue7454: Wingdings-Regular code 0xFE extracts 'þ'
                    // (WinAnsi thorn), not MacRoman's ogonek.
                    &WIN_ANSI_ENCODING
                } else if let Some(table) = base_table {
                    table
                } else if symbolic || symbols_named {
                    &MAC_ROMAN_ENCODING
                } else if truetype && !nonsymbolic {
                    &WIN_ANSI_ENCODING
                } else {
                    &STANDARD_ENCODING
                };
            for (code, glyph) in default_table.iter().enumerate() {
                if let Some(glyph) = glyph {
                    if let Some(ch) = char::from_u32(u32::from(glyph.utf16_code_unit())) {
                        self.simple_text
                            .insert(code as u8, Arc::from(ch.to_string()));
                    }
                }
            }
            applied_default_encoding = true;
        }
        let Ok(encoding) = dict.get_font_encoding(doc) else {
            return;
        };
        match encoding {
            Encoding::UnicodeMapEncoding(map) => {
                if self.to_unicode.is_none() {
                    self.to_unicode = Some(Arc::new(map));
                }
            }
            Encoding::SimpleEncoding(name)
                if name.starts_with(b"UniGB-UCS2")
                    || name.starts_with(b"UniGB-UTF16")
                    || name.starts_with(b"UniJIS-UCS2")
                    || name.starts_with(b"UniJIS-UTF16")
                    || name.starts_with(b"UniCNS-UCS2")
                    || name.starts_with(b"UniCNS-UTF16")
                    || name.starts_with(b"UniKR-UCS2")
                    || name.starts_with(b"UniKR-UTF16") =>
            {
                // Predefined Uni* UCS2/UTF16 CMaps carry the unicode value
                // itself in the 2-byte codes: decode is identity (pdf.js
                // treats UniJIS-UCS2 as unicode-capable the same way; the
                // CID round-trip through Japan1-UCS2 drops CIDs whose UCS2
                // entry is absent — pdf.js perf_text_cjk_nonembedded.pdf).
                self.unicode_utf16 = true;
            }
            other => {
                // `/ToUnicode` (and composite fonts) are authoritative for
                // *text*, but a partial ToUnicode map must fall back to the
                // encoding for the codes it omits (pdfium
                // cpdf_simplefont.cpp:123-133, pdf.js evaluator.js:3973-3981).
                // Build the base text map unconditionally; decode consults
                // ToUnicode first.  The /Differences glyph-name parse below
                // is independent and feeds outlines.
                //
                // Skipped when the no-/Encoding default ladder above already
                // populated the map — get_font_encoding would otherwise fall
                // back to StandardEncoding and overwrite it.
                // (the map stays when the default ladder above ran — the
                // Symbol/ZapfDingbats builtin tables below still override).
                //
                // When the encoding carries /Differences, build the text map
                // from the *base* encoding only: Differences names enter text
                // through the standard-AGL/heuristic rule in the loop below.
                // Mapping them here through the broader glyph-name table
                // would turn an unknown name like "triangle" into U+25B3
                // where both pdf.js and pdfium keep the char-code text "b".
                let text_encoding: &Encoding = match &other {
                    Encoding::Differences(diffs) => diffs.base.as_ref(),
                    _ => &other,
                };
                // Codes named by /Differences take their text from the
                // Differences name (standard-AGL rule below) or from
                // char-code identity — never from the base encoding.  pdf.js
                // merges the Differences over the default encoding, so an
                // unmappable name like "LW010000" leaves the code unmapped
                // and the raw char shows; keeping the base entry would print
                // StandardEncoding[0xA6]="florin" where both pdf.js and
                // pdfium show U+00A6 (pdf.js bug1011159.pdf).  Scan the raw
                // array: lopdf's merged map drops unknown names, but pdf.js
                // keeps their codes.
                let mut named_codes = [false; 256];
                if let Ok(encoding_dict) =
                    dict.get_deref(b"Encoding", doc).and_then(Object::as_dict)
                {
                    if let Ok(differences) = encoding_dict
                        .get_deref(b"Differences", doc)
                        .and_then(Object::as_array)
                    {
                        let mut code = 0usize;
                        for item in differences {
                            if let Ok(value) = item.as_i64() {
                                code = value.clamp(0, 255) as usize;
                            } else if item.as_name().is_ok() {
                                named_codes[code] = true;
                                code = (code + 1).min(255);
                            }
                        }
                    }
                }
                if !self.composite
                    && !applied_default_encoding
                    && !(self.to_unicode.is_some() && dict.get(b"Encoding").is_err())
                {
                    for code in 0u8..=255 {
                        if named_codes[code as usize] {
                            continue;
                        }
                        // A SimpleEncoding for an unrecognized name (e.g.
                        // /NULL from a buggy producer) has no byte mapping;
                        // fall back to Standard (pdfium's cpdf_fontencoding
                        // falls to the default for unrecognized names too —
                        // pdf.js issue8697).
                        let text = text_encoding
                            .bytes_to_string(&[code])
                            .ok()
                            .filter(|text| !text.is_empty())
                            .or_else(|| {
                                Encoding::OneByteEncoding(&STANDARD_ENCODING)
                                    .bytes_to_string(&[code])
                                    .ok()
                            });
                        if let Some(text) = text {
                            if !text.is_empty() {
                                self.simple_text.insert(code, Arc::from(text));
                            }
                        }
                    }
                }
                // pdf.js `adjustType1ToUnicode` (worker 25204-25230): an
                // embedded Type1/CFF font program carries its own /Encoding;
                // when the font dict's /Encoding dictionary has /Differences
                // but names no /BaseEncoding, the codes the Differences do
                // not name take their text from the font program's built-in
                // encoding, and the amend overwrites the default-encoding
                // text.  issue6132: TeX cmr ligature slots (0x0B ff, 0x0C fi,
                // 0x0D fl, 0x0E ffi, 0x0F ffl) sit outside both the
                // /Differences array [0 /Gamma 9 /Psi 10 /Omega 13 /fl 127
                // /dieresis] and StandardEncoding, so code 0x0E extracted as
                // the raw char where pdf.js maps it through the built-in
                // encoding to U+FB03.  Only mappable names apply — pdf.js's
                // `getUnicodeForGlyph` returns -1 for the Gxx/gxx/Cdd
                // heuristics and those codes keep the base text.
                let differences_without_base = dict
                    .get_deref(b"Encoding", doc)
                    .and_then(Object::as_dict)
                    .is_ok_and(|encoding_dict| {
                        encoding_dict.get(b"BaseEncoding").is_err()
                            && encoding_dict.get(b"Differences").is_ok()
                    });
                let has_differences_named = !named_codes.iter().all(|named| !*named);
                // pdf.js adjustType1ToUnicode (fonts.js:189-221), called
                // from CFF convert()/type1 checkAndRepair when the program
                // carries a built-in encoding:
                //   - isInternalFont only gates XFA substitutions — a
                //     normal font is never "internal";
                //   - a ToUnicode in the dict skips (to_unicode_maps);
                //   - per code, the dictionary's own mapping wins when the
                //     font names a predefined /BaseEncoding or the
                //     /Differences names that code (hasEncoding branch) —
                //     named_codes carries that;
                //   - otherwise (no effective encoding — key absent, an
                //     unrecognized name like bug859204's /Encoding /NULL,
                //     or a non-whitelisted base) EVERY built-in code
                //     amends, replacing the flags-ladder prefill
                //     ('bullet' at 0x95 over MacRoman's idieresis).
                // A standard-14 base name makes the font internal
                // (fetchStandardFontData) only for the base-14 set —
                // is_standard_base_name covers it, so those keep the
                // ladder text (french_diacritics-class safety).
                let amend_all = !(base_table.is_some() || has_differences_named);
                if !self.composite
                    && !to_unicode_maps
                    && !is_standard_base_name(&self.base_name)
                    && (differences_without_base || amend_all)
                {
                    self.overlay_type1_builtin_encoding(&named_codes);
                }
            }
        }
        // Symbol and ZapfDingbats use their own built-in encodings; a PDF
        // /Encoding name (often WinAnsi) must not map these codes through
        // StandardEncoding-style Latin text (pdfium
        // cpdf_simplefont.cpp:70-94, cpdf_fontencoding.cpp:1750-1790).
        if let Some(table) = builtin_symbol_table(&self.base_name) {
            self.simple_text.clear();
            for (code, unicode) in table.iter().enumerate() {
                if *unicode != 0 {
                    if let Some(ch) = char::from_u32(u32::from(*unicode)) {
                        self.simple_text
                            .insert(code as u8, Arc::from(ch.to_string()));
                    }
                }
            }
        }
        if self.base_name.to_ascii_lowercase().contains("zapfdingbats") {
            self.read_dingbat_differences(doc, dict);
        }
        if let Ok(encoding) = dict.get_deref(b"Encoding", doc).and_then(Object::as_dict) {
            if let Ok(differences) = encoding
                .get_deref(b"Differences", doc)
                .and_then(Object::as_array)
            {
                // pdf.js `_simpleFontToUnicode` (evaluator.js:3861): when a
                // /Differences name is not in the standard AGL, text falls
                // back through Gxx/gxxxx/Cdd/cdd char-code heuristics and
                // then to the base encoding — it does *not* consult the
                // broader glyph-name superset.  A name like "triangle" is
                // unknown to both pdf.js and pdfium, so code 98 must stay
                // "b" (pdf.js ContentStream*Type3insideType3.pdf).
                let base_encoding_name = encoding
                    .get_deref(b"BaseEncoding", doc)
                    .and_then(Object::as_name)
                    .is_ok();
                // Collect the names first: the C/c char-code heuristics are
                // decided for the whole font, not per name — pdf.js retries
                // the entire map in hex mode when any C/c name fails decimal
                // (evaluator.js:3917-3922).
                let mut named: Vec<(usize, String)> = Vec::new();
                let mut code = 0usize;
                for item in differences {
                    if let Ok(value) = item.as_i64() {
                        code = value.clamp(0, 255) as usize;
                    } else if let Ok(name) = item.as_name() {
                        named.push((code, String::from_utf8_lossy(name).into_owned()));
                        code = (code + 1).min(255);
                    }
                }
                let force_hex = differences_names_need_hex(
                    &named
                        .iter()
                        .map(|(_, name)| name.clone())
                        .collect::<Vec<_>>(),
                );
                for (code, name) in named {
                    self.simple_glyph_names[code] = name.clone();
                    // ".notdef" is skipped for text so boxes do not
                    // replace spaces (pdf.js evaluator.js:3868-3871).
                    if name != ".notdef" {
                        if let Some(text) = differences_name_text(&name, force_hex) {
                            match text {
                                DifferencesText::Unicode(text) => {
                                    self.simple_text.insert(code as u8, Arc::from(text));
                                }
                                DifferencesText::CharCode(fallback) => {
                                    // pdf.js evaluator.js:3943-3954: when
                                    // the fallback code equals the char
                                    // code and the font names a predefined
                                    // /BaseEncoding, the BASE table's glyph
                                    // name at that code wins — resolved
                                    // through the AGL fresh, not kept from
                                    // a prefill (issue5070: /c128 with
                                    // /BaseEncoding /WinAnsiEncoding
                                    // extracts Euro, not the flags
                                    // ladder's MacRoman Adieresis and not
                                    // the raw U+0080).
                                    // The table's entry IS the unicode
                                    // (Glyph = UTF-16 code unit).
                                    let base_rescue = (fallback == code as u32)
                                        .then(|| {
                                            if self
                                                .base_name
                                                .to_ascii_lowercase()
                                                .contains("wingdings")
                                            {
                                                return None;
                                            }
                                            self.base_encoding_table
                                                .and_then(|table| table.get(code as usize))
                                                .and_then(|glyph| glyph.as_ref())
                                                .and_then(|glyph| {
                                                    char::from_u32(u32::from(
                                                        glyph.utf16_code_unit(),
                                                    ))
                                                    .map(|ch| ch.to_string())
                                                })
                                        })
                                        .flatten();
                                    match base_rescue {
                                        Some(text) => {
                                            self.simple_text.insert(code as u8, Arc::from(text));
                                        }
                                        None => {
                                            if let Some(ch) = char::from_u32(fallback) {
                                                self.simple_text
                                                    .insert(code as u8, Arc::from(ch.to_string()));
                                            }
                                        }
                                    }
                                }
                                DifferencesText::Ligature(text) => {
                                    self.simple_text.insert(code as u8, Arc::from(text));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn read_dingbat_differences(&mut self, doc: &Document, dict: &Dictionary) {
        let Ok(encoding) = dict.get_deref(b"Encoding", doc).and_then(Object::as_dict) else {
            return;
        };
        let Ok(differences) = encoding
            .get_deref(b"Differences", doc)
            .and_then(Object::as_array)
        else {
            return;
        };
        let mut code = 0u8;
        for item in differences {
            if let Ok(value) = item.as_i64() {
                code = value.clamp(0, 255) as u8;
            } else if let Ok(name) = item.as_name() {
                let character = dingbat_name_unicode(name);
                if let Some(character) = character {
                    self.simple_text
                        .insert(code, Arc::from(character.to_string()));
                }
                code = code.wrapping_add(1);
            }
        }
    }

    pub(crate) fn read_descriptor(&mut self, doc: &Document, descriptor: &Dictionary) {
        self.has_descriptor = true;
        if let Ok(flags) = descriptor.get_deref(b"Flags", doc).and_then(Object::as_i64) {
            self.flags = flags.clamp(0, i64::from(u32::MAX)) as u32;
        }
        if let Ok(weight) = descriptor
            .get_deref(b"FontWeight", doc)
            .and_then(Object::as_float)
        {
            self.font_weight = Some(f64::from(weight));
        }
        if let Ok(angle) = descriptor
            .get_deref(b"ItalicAngle", doc)
            .and_then(Object::as_float)
        {
            self.italic_angle = Some(f64::from(angle));
        }
        if let Ok(stream) = descriptor
            .get_deref(b"FontFile", doc)
            .and_then(Object::as_stream)
        {
            if let Ok(data) = stream.get_plain_content() {
                self.type1_data = Some(Arc::new(data));
            }
        }
        for key in [b"FontFile2".as_slice(), b"FontFile3".as_slice()] {
            if let Ok(stream) = descriptor.get_deref(key, doc).and_then(Object::as_stream) {
                if let Ok(data) = stream.get_plain_content() {
                    self.font_data = Some(Arc::new(data));
                    break;
                }
            }
        }
        if let Ok(missing) = descriptor
            .get_deref(b"MissingWidth", doc)
            .and_then(Object::as_float)
        {
            self.missing_width = f64::from(missing);
        }
        if let Ok(ascent) = descriptor
            .get_deref(b"Ascent", doc)
            .and_then(Object::as_float)
        {
            self.ascent = f64::from(ascent) / 1000.0;
        }
        if let Ok(descent) = descriptor
            .get_deref(b"Descent", doc)
            .and_then(Object::as_float)
        {
            self.descent = f64::from(descent) / 1000.0;
        }
        if !self.type3 {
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
                    self.bbox = values;
                }
            }
        }
    }
}
