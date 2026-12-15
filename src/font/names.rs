//! Glyph names: symbol tables, dingbat/Agl names, Differences text, cmap probes, pens.

use super::*;

pub(crate) fn builtin_symbol_table(base_name: &str) -> Option<&'static [u16; 256]> {
    let name = base_name
        .split_once('+')
        .map_or(base_name, |(_, rest)| rest)
        .to_ascii_lowercase();
    // Wingdings joins the exact-name rule with a twist: pdf.js's ladder
    // routes a non-embedded Wingdings-named font to WinAnsiEncoding
    // (evaluator.js:3827-3837, the /Wingdings/i branch), so its codes are
    // Latin/WinAnsi text (issue7454: Wingdings-Regular code 0xFE is 'þ',
    // not the Wingdings glyph ˛).  The builtin table applies to nothing
    // here — return None and let the ladder/encoding decide.
    if name.contains("wingdings") {
        return None;
    }
    if name.contains("zapfdingbats") || name.contains("dingbat") {
        Some(&ZAPF)
    } else if name == "symbol" {
        // Exact name only: pdfium's builtin Symbol table applies to the
        // Adobe Symbol font itself (cpdf_fontencoding.cpp:1750-1790), not
        // to Unicode fonts whose name merely contains "Symbol" — pdf.js
        // issue8697.pdf's non-embedded 'SegoeUISymbol' with explicit
        // /WinAnsiEncoding extracts Latin text, not the Symbol table.
        Some(&MSSYMBOL)
    } else {
        None
    }
}

/// Adobe's ZapfDingbats glyph-name list (a1..a202).  The AGL consulted by
/// glyph_name_unicode does not cover these names, so text extraction and the
/// bundled CFF face both need this table (pdf.js glyphlist.js).
pub(crate) fn dingbat_name_unicode(name: &[u8]) -> Option<char> {
    match name {
        b"a1" => Some('\u{2701}'),
        b"a2" => Some('\u{2702}'),
        b"a202" => Some('\u{2703}'),
        b"a3" => Some('\u{2704}'),
        b"a4" => Some('\u{260E}'),
        b"a5" => Some('\u{2706}'),
        b"a119" => Some('\u{2707}'),
        b"a118" => Some('\u{2708}'),
        b"a117" => Some('\u{2709}'),
        b"a11" => Some('\u{261B}'),
        b"a12" => Some('\u{261E}'),
        b"a13" => Some('\u{270C}'),
        b"a14" => Some('\u{270D}'),
        b"a15" => Some('\u{270E}'),
        b"a16" => Some('\u{270F}'),
        b"a105" => Some('\u{2710}'),
        b"a17" => Some('\u{2711}'),
        b"a18" => Some('\u{2712}'),
        b"a19" => Some('\u{2713}'),
        b"a20" => Some('\u{2714}'),
        b"a21" => Some('\u{2715}'),
        b"a22" => Some('\u{2716}'),
        b"a23" => Some('\u{2717}'),
        b"a24" => Some('\u{2718}'),
        b"a25" => Some('\u{2719}'),
        b"a26" => Some('\u{271A}'),
        b"a27" => Some('\u{271B}'),
        b"a28" => Some('\u{271C}'),
        b"a6" => Some('\u{271D}'),
        b"a7" => Some('\u{271E}'),
        b"a8" => Some('\u{271F}'),
        b"a9" => Some('\u{2720}'),
        b"a10" => Some('\u{2721}'),
        b"a29" => Some('\u{2722}'),
        b"a30" => Some('\u{2723}'),
        b"a31" => Some('\u{2724}'),
        b"a32" => Some('\u{2725}'),
        b"a33" => Some('\u{2726}'),
        b"a34" => Some('\u{2727}'),
        b"a35" => Some('\u{2605}'),
        b"a36" => Some('\u{2729}'),
        b"a37" => Some('\u{272A}'),
        b"a38" => Some('\u{272B}'),
        b"a39" => Some('\u{272C}'),
        b"a40" => Some('\u{272D}'),
        b"a41" => Some('\u{272E}'),
        b"a42" => Some('\u{272F}'),
        b"a43" => Some('\u{2730}'),
        b"a44" => Some('\u{2731}'),
        b"a45" => Some('\u{2732}'),
        b"a46" => Some('\u{2733}'),
        b"a47" => Some('\u{2734}'),
        b"a48" => Some('\u{2735}'),
        b"a49" => Some('\u{2736}'),
        b"a50" => Some('\u{2737}'),
        b"a51" => Some('\u{2738}'),
        b"a52" => Some('\u{2739}'),
        b"a53" => Some('\u{273A}'),
        b"a54" => Some('\u{273B}'),
        b"a55" => Some('\u{273C}'),
        b"a56" => Some('\u{273D}'),
        b"a57" => Some('\u{273E}'),
        b"a58" => Some('\u{273F}'),
        b"a59" => Some('\u{2740}'),
        b"a60" => Some('\u{2741}'),
        b"a61" => Some('\u{2742}'),
        b"a62" => Some('\u{2743}'),
        b"a63" => Some('\u{2744}'),
        b"a64" => Some('\u{2745}'),
        b"a65" => Some('\u{2746}'),
        b"a66" => Some('\u{2747}'),
        b"a67" => Some('\u{2748}'),
        b"a68" => Some('\u{2749}'),
        b"a69" => Some('\u{274A}'),
        b"a70" => Some('\u{274B}'),
        b"a71" => Some('\u{25CF}'),
        b"a72" => Some('\u{274D}'),
        b"a73" => Some('\u{25A0}'),
        b"a74" => Some('\u{274F}'),
        b"a203" => Some('\u{2750}'),
        b"a75" => Some('\u{2751}'),
        b"a204" => Some('\u{2752}'),
        b"a76" => Some('\u{25B2}'),
        b"a77" => Some('\u{25BC}'),
        b"a78" => Some('\u{25C6}'),
        b"a79" => Some('\u{2756}'),
        b"a81" => Some('\u{25D7}'),
        b"a82" => Some('\u{2758}'),
        b"a83" => Some('\u{2759}'),
        b"a84" => Some('\u{275A}'),
        b"a97" => Some('\u{275B}'),
        b"a98" => Some('\u{275C}'),
        b"a99" => Some('\u{275D}'),
        b"a100" => Some('\u{275E}'),
        b"a101" => Some('\u{2761}'),
        b"a102" => Some('\u{2762}'),
        b"a103" => Some('\u{2763}'),
        b"a104" => Some('\u{2764}'),
        b"a106" => Some('\u{2765}'),
        b"a107" => Some('\u{2766}'),
        b"a108" => Some('\u{2767}'),
        b"a112" => Some('\u{2663}'),
        b"a111" => Some('\u{2666}'),
        b"a110" => Some('\u{2665}'),
        b"a109" => Some('\u{2660}'),
        b"a120" => Some('\u{2460}'),
        b"a121" => Some('\u{2461}'),
        b"a122" => Some('\u{2462}'),
        b"a123" => Some('\u{2463}'),
        b"a124" => Some('\u{2464}'),
        b"a125" => Some('\u{2465}'),
        b"a126" => Some('\u{2466}'),
        b"a127" => Some('\u{2467}'),
        b"a128" => Some('\u{2468}'),
        b"a129" => Some('\u{2469}'),
        b"a130" => Some('\u{2776}'),
        b"a131" => Some('\u{2777}'),
        b"a132" => Some('\u{2778}'),
        b"a133" => Some('\u{2779}'),
        b"a134" => Some('\u{277A}'),
        b"a135" => Some('\u{277B}'),
        b"a136" => Some('\u{277C}'),
        b"a137" => Some('\u{277D}'),
        b"a138" => Some('\u{277E}'),
        b"a139" => Some('\u{277F}'),
        b"a140" => Some('\u{2780}'),
        b"a141" => Some('\u{2781}'),
        b"a142" => Some('\u{2782}'),
        b"a143" => Some('\u{2783}'),
        b"a144" => Some('\u{2784}'),
        b"a145" => Some('\u{2785}'),
        b"a146" => Some('\u{2786}'),
        b"a147" => Some('\u{2787}'),
        b"a148" => Some('\u{2788}'),
        b"a149" => Some('\u{2789}'),
        b"a150" => Some('\u{278A}'),
        b"a151" => Some('\u{278B}'),
        b"a152" => Some('\u{278C}'),
        b"a153" => Some('\u{278D}'),
        b"a154" => Some('\u{278E}'),
        b"a155" => Some('\u{278F}'),
        b"a156" => Some('\u{2790}'),
        b"a157" => Some('\u{2791}'),
        b"a158" => Some('\u{2792}'),
        b"a159" => Some('\u{2793}'),
        b"a160" => Some('\u{2794}'),
        b"a161" => Some('\u{2192}'),
        b"a163" => Some('\u{2194}'),
        b"a164" => Some('\u{2195}'),
        b"a196" => Some('\u{2798}'),
        b"a165" => Some('\u{2799}'),
        b"a192" => Some('\u{279A}'),
        b"a166" => Some('\u{279B}'),
        b"a167" => Some('\u{279C}'),
        b"a168" => Some('\u{279D}'),
        b"a169" => Some('\u{279E}'),
        b"a170" => Some('\u{279F}'),
        b"a171" => Some('\u{27A0}'),
        b"a172" => Some('\u{27A1}'),
        b"a173" => Some('\u{27A2}'),
        b"a162" => Some('\u{27A3}'),
        b"a174" => Some('\u{27A4}'),
        b"a175" => Some('\u{27A5}'),
        b"a176" => Some('\u{27A6}'),
        b"a177" => Some('\u{27A7}'),
        b"a178" => Some('\u{27A8}'),
        b"a179" => Some('\u{27A9}'),
        b"a193" => Some('\u{27AA}'),
        b"a180" => Some('\u{27AB}'),
        b"a199" => Some('\u{27AC}'),
        b"a181" => Some('\u{27AD}'),
        b"a200" => Some('\u{27AE}'),
        b"a182" => Some('\u{27AF}'),
        b"a201" => Some('\u{27B1}'),
        b"a183" => Some('\u{27B2}'),
        b"a184" => Some('\u{27B3}'),
        b"a197" => Some('\u{27B4}'),
        b"a185" => Some('\u{27B5}'),
        b"a194" => Some('\u{27B6}'),
        b"a198" => Some('\u{27B7}'),
        b"a186" => Some('\u{27B8}'),
        b"a195" => Some('\u{27B9}'),
        b"a187" => Some('\u{27BA}'),
        b"a188" => Some('\u{27BB}'),
        b"a189" => Some('\u{27BC}'),
        b"a190" => Some('\u{27BD}'),
        b"a191" => Some('\u{27BE}'),
        b"a89" => Some('\u{2768}'),
        b"a90" => Some('\u{2769}'),
        b"a93" => Some('\u{276A}'),
        b"a94" => Some('\u{276B}'),
        b"a91" => Some('\u{276C}'),
        b"a92" => Some('\u{276D}'),
        b"a205" => Some('\u{276E}'),
        b"a85" => Some('\u{276F}'),
        b"a206" => Some('\u{2770}'),
        b"a86" => Some('\u{2771}'),
        b"a87" => Some('\u{2772}'),
        b"a88" => Some('\u{2773}'),
        b"a95" => Some('\u{2774}'),
        b"a96" => Some('\u{2775}'),
        _ => None,
    }
}

pub(crate) fn glyph_name_unicode(name: &str) -> Option<char> {
    if let Some(hex) = name.strip_prefix("uni") {
        if hex.len() == 4 {
            if let Ok(value) = u32::from_str_radix(hex, 16) {
                return char::from_u32(value);
            }
        }
    }
    if let Some(hex) = name.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) {
            if let Ok(value) = u32::from_str_radix(hex, 16) {
                return char::from_u32(value);
            }
        }
    }
    let glyph = Glyph::from_name(name.as_bytes())?;
    char::decode_utf16([glyph.utf16_code_unit()])
        .next()
        .and_then(Result::ok)
}

/// The result of one /Differences glyph name for *text* extraction.
pub(crate) enum DifferencesText {
    /// An explicit text string (AGL name, uni/u prefix, ligature).
    Unicode(String),
    /// A char-code heuristic (Gxx/gxxxx/Cdd/cdd); may lose to the base
    /// encoding when it equals the char code.
    CharCode(u32),
    /// A non-standard ligature spelled out ("f_h" → "fh").
    Ligature(&'static str),
}

/// pdf.js `_simpleFontToUnicode` (evaluator.js:3861-3961): resolve a
/// /Differences glyph name for text, using the standard AGL only and the
/// documented char-code fallback heuristics.  Unlike `glyph_name_unicode`
/// this must not consult the broader glyph-name superset: names unknown to
/// the standard AGL (e.g. "triangle") leave the base-encoding text in place.
/// `force_hex` selects pdf.js's retry mode: the whole simple-font text map
/// re-parses its C/c char-code names as hex when any of them fails decimal
/// (evaluator.js:3907-3925, `forceGlyphs`).
pub(crate) fn differences_name_text(name: &str, force_hex: bool) -> Option<DifferencesText> {
    // a) Standard AGL (pdf.js `getGlyphsUnicode`).
    if let Some(unicode) = crate::glyphnames_agl::agl_name_unicode(name.as_bytes()) {
        return char::from_u32(unicode).map(|ch| DifferencesText::Unicode(ch.to_string()));
    }

    // c) pdf.js's undocumented heuristics for unknown glyph names.
    match name.as_bytes().first() {
        Some(b'G') if name.len() == 3 => u32::from_str_radix(&name[1..], 16)
            .ok()
            .map(DifferencesText::CharCode),
        Some(b'g') if name.len() == 5 => u32::from_str_radix(&name[1..], 16)
            .ok()
            .map(DifferencesText::CharCode),
        // C/c names are char codes: decimal normally, hex throughout the
        // font once a name proves hex-only (issue9655_reduced.pdf: a Type3
        // font names every code Cxx with xx the code in hex — 'C2c' fails
        // decimal, so 'C50' must read 0x50 'P', not decimal 50 '2').
        Some(b'C') | Some(b'c') if (3..=4).contains(&name.len()) => {
            let digits = &name[1..];
            let code = if force_hex {
                u32::from_str_radix(digits, 16).ok()
            } else {
                digits.parse::<u32>().ok()
            };
            code.map(DifferencesText::CharCode)
        }
        Some(b'u') => glyph_name_unicode(name).map(|ch| DifferencesText::Unicode(ch.to_string())),
        Some(_) => match name {
            "f_h" => Some(DifferencesText::Ligature("fh")),
            "f_t" => Some(DifferencesText::Ligature("ft")),
            "T_h" => Some(DifferencesText::Ligature("Th")),
            _ => None,
        },
        None => None,
    }
}

/// pdf.js `_simpleFontToUnicode`'s forceGlyphs trigger: any C/c char-code
/// name (3-4 chars) that fails decimal but parses as hex flips the whole
/// font's C/c names to hex (evaluator.js:3917-3922 — `+codeStr` is NaN and
/// `parseInt(codeStr, 16)` is an integer, so the map is rebuilt in hex
/// mode).
pub(crate) fn differences_names_need_hex(names: &[String]) -> bool {
    names.iter().any(|name| {
        (3..=4).contains(&name.len())
            && matches!(name.as_bytes().first(), Some(b'C') | Some(b'c'))
            && name[1..].parse::<u32>().is_err()
            && u32::from_str_radix(&name[1..], 16).is_ok()
    })
}

/// Scales and/or shifts a substitute glyph's x coordinates so its natural
/// advance matches the PDF `/Widths` entry (pdfium
/// `cpdf_font.cpp:451-475`).
pub(crate) struct SpacingPen<'a, P: OutlinePen> {
    pub(crate) inner: &'a mut P,
    pub(crate) dx: f32,
    pub(crate) scale_x: f32,
}

impl<P: OutlinePen> OutlinePen for SpacingPen<'_, P> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.inner.move_to(x * self.scale_x + self.dx, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.inner.line_to(x * self.scale_x + self.dx, y);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.inner.quad_to(
            cx * self.scale_x + self.dx,
            cy,
            x * self.scale_x + self.dx,
            y,
        );
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.inner.curve_to(
            cx0 * self.scale_x + self.dx,
            cy0,
            cx1 * self.scale_x + self.dx,
            cy1,
            x * self.scale_x + self.dx,
            y,
        );
    }

    fn close(&mut self) {
        self.inner.close();
    }
}

/// The five GBK-encoded Chinese family names pdfium promotes to a GBK CID
/// font when a simple TrueType font has no `/FontFile2`
/// (`cpdf_font.cpp:43-50,316-330`).
pub(crate) fn chinese_gb2312_name(bytes: &[u8]) -> Option<&'static str> {
    const NAMES: [(&[u8], &str); 5] = [
        (b"\xCB\xCE\xCC\xE5", "SimSun"),
        (b"\xBF\xAC\xCC\xE5", "KaiTi"),
        (b"\xBA\xDA\xCC\xE5", "SimHei"),
        (b"\xB7\xC2\xCB\xCE", "FangSong"),
        (b"\xD0\xC2\xCB\xCE", "NSimSun"),
    ];
    NAMES
        .iter()
        .find(|(prefix, _)| bytes.starts_with(prefix))
        .map(|(_, name)| *name)
}

/// Whether the face has a Unicode-capable cmap (platform 0, or Windows
/// encoding other than the symbolic (3,0) one).
pub(crate) fn cmap_has_unicode(font: &FontRef<'_>) -> bool {
    let Ok(cmap) = font.cmap() else {
        return false;
    };
    cmap.encoding_records().iter().any(|record| {
        record.platform_id() == PlatformId::Unicode
            || (record.platform_id() == PlatformId::Windows && record.encoding_id() != 0)
    })
}

pub(crate) fn cmap_has_symbol(font: &FontRef<'_>) -> bool {
    font.cmap()
        .map(|cmap| {
            cmap.encoding_records()
                .iter()
                .any(|record| record.is_symbol())
        })
        .unwrap_or(false)
}

/// A glyph id from the `post` (or CFF charset) name table.  pdfium falls
/// back to `GetNameIndex` when the cmap has no Unicode entry
/// (`cpdf_truetypefont.cpp:105-112`).
pub(crate) fn glyph_id_by_name(font: &FontRef<'_>, name: &str) -> Option<u32> {
    font.glyph_names()
        .iter()
        .find_map(|(gid, candidate)| (candidate.as_str() == name).then_some(gid.to_u32()))
}

/// pdfium's Windows Symbol mapping: try the 0x00/0xF0/0xF1/0xF2 high-byte
/// prefixes in the font's (3,0) cmap (`cpdf_truetypefont.cpp:20-30`).
pub(crate) fn symbolic_glyph_id(font: &FontRef<'_>, first_char: u16, code: u32) -> Option<u32> {
    let Ok(cmap) = font.cmap() else {
        return Some(first_char_glyph(first_char, code));
    };
    let records = cmap.encoding_records();
    if records.is_empty() {
        return Some(first_char_glyph(first_char, code));
    }
    if let Some(record) = records.iter().find(|record| record.is_symbol()) {
        let Ok(subtable) = record.subtable(cmap.offset_data()) else {
            return None;
        };
        let low = (code & 0xff) as u16;
        for prefix in [0x00u16, 0xf0, 0xf1, 0xf2] {
            if let Some(gid) = subtable.map_codepoint(prefix * 256 + low) {
                if gid.to_u32() != 0 {
                    return Some(gid.to_u32());
                }
            }
        }
        return Some(0);
    }
    if let Some(record) = records.iter().find(|record| record.is_mac_roman()) {
        let Ok(subtable) = record.subtable(cmap.offset_data()) else {
            return None;
        };
        return subtable.map_codepoint(code & 0xff).map(|gid| gid.to_u32());
    }
    None
}

/// A TrueType face with no usable cmap maps glyph IDs from `/FirstChar`
/// (pdfium `SetGlyphIndicesFromFirstChar`, cpdf_truetypefont.cpp:242-253).
pub(crate) fn first_char_glyph(first_char: u16, code: u32) -> u32 {
    if code >= u32::from(first_char) {
        code - u32::from(first_char) + 3
    } else {
        0
    }
}

/// `uniXXXX`/`uXXXXX` glyph-name convention (PDFlib-style subsets name their
/// entries that way while the PDF /Differences uses AGL names).
pub(crate) fn charset_pos_by_unicode(charset: &[String], scalar: u32) -> Option<u16> {
    let uni = charset.iter().position(|candidate| {
        candidate
            .strip_prefix("uni")
            .or_else(|| candidate.strip_prefix("u"))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(|value| value == scalar)
            .unwrap_or(false)
    });
    if uni.is_some() {
        return uni.map(|pos| pos as u16);
    }
    // Subset charsets normally spell glyphs with their AGL names (`A`,
    // `percent`, `parenleft`), not `uniXXXX`.  A font whose PDF /Encoding is
    // a base encoding with sparse /Differences (for example only the fi/ff
    // ligatures) has no /Differences name for the ASCII codes, so resolve the
    // decoded character through the charset's own names (Shaker2Lancet in the
    // BabelDOC dual-page fixtures).
    let character = char::from_u32(scalar)?;
    charset
        .iter()
        .position(|name| glyph_name_unicode(name) == Some(character))
        .map(|pos| pos as u16)
}

/// Records the control-point bounds of a glyph outline at 1 em.  Used as the
/// last-resort metric for fonts whose program has no direct table bbox.
#[derive(Default)]
pub(crate) struct BoundsPen {
    pub(crate) min_x: f32,
    pub(crate) min_y: f32,
    pub(crate) max_x: f32,
    pub(crate) max_y: f32,
    pub(crate) seen: bool,
}

impl BoundsPen {
    pub(crate) fn take(&mut self, x: f32, y: f32) {
        if !self.seen {
            self.min_x = x;
            self.max_x = x;
            self.min_y = y;
            self.max_y = y;
            self.seen = true;
        } else {
            self.min_x = self.min_x.min(x);
            self.max_x = self.max_x.max(x);
            self.min_y = self.min_y.min(y);
            self.max_y = self.max_y.max(y);
        }
    }

    pub(crate) fn bbox(&self) -> Option<[f64; 4]> {
        self.seen.then_some([
            f64::from(self.min_x),
            f64::from(self.min_y),
            f64::from(self.max_x),
            f64::from(self.max_y),
        ])
    }
}

impl OutlinePen for BoundsPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.take(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.take(x, y);
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.take(cx, cy);
        self.take(x, y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.take(cx0, cy0);
        self.take(cx1, cy1);
        self.take(x, y);
    }
    fn close(&mut self) {}
}

thread_local! {
    static TYPE3_PARSE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
