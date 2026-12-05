//! Font metrics for the text-layout slice.
//!
//! Simple fonts use `/FirstChar` + `/Widths`; Type0/CID fonts use the
//! descendant font's `/W` + `/DW`.  Type0 byte strings are split into 2-byte
//! codes (Identity-H/V and the common CJK CMaps), and text is decoded through
//! `/ToUnicode` when it is present.  A Type0 font without a ToUnicode map is
//! still positioned correctly, but its text is marked with U+FFFD rather than
//! guessed.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex, OnceLock};

use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{
    DrawSettings, HintingInstance, HintingOptions, OutlineGlyphFormat, OutlinePen,
};
use skrifa::raw::tables::cmap::PlatformId;
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use stet_fonts::cff_parser::CffFont;
use stet_fonts::charstring::execute_charstring_ex;
use stet_fonts::encoding::STANDARD_ENCODING as TYPE1_STANDARD_ENCODING;
use stet_fonts::type1_parser::Type1Font;
use stet_fonts::type2_charstring::execute_type2_charstring;
use stet_fonts::{PathSegment as StetSegment, PsPath};

use torcular_syntax::lopdf::content::Content;
use torcular_syntax::lopdf::encodings::{
    Glyph, MAC_ROMAN_ENCODING, STANDARD_ENCODING, WIN_ANSI_ENCODING,
};
use torcular_syntax::lopdf::{Encoding, ToUnicodeCMap};
use torcular_syntax::{Dictionary, Document, Object};

use crate::cmap::EmbeddedCmap;
use crate::standard_font_cid::{is_arial_black, is_calibri, unicode_for_cid};
use crate::substitute::{CjkCharset, FontRequest, FontSearch, SubstituteFont};
use crate::symbol_encoding::{MSSYMBOL, ZAPF};
use crate::{cmap, DecodedText, Matrix};

/// The FreeType bridge gate: the `freetype-hinting` feature, flopped by
/// TORCULAR_NO_FREETYPE=0 for comparison runs.
#[cfg(feature = "freetype-hinting")]
fn freetype_hinting_enabled() -> bool {
    std::env::var_os("TORCULAR_NO_FREETYPE").is_none()
}

/// Hint **all** TrueType outlines, not just FreeType's TRICKY faces.  This is
/// the old A/B switch (TORCULAR_HINTING=1); the default is to hint only faces
/// pdfium's `LoadGlyphPath` hints (cfx_face.cpp:1326-1329).
#[cfg(feature = "freetype-hinting")]
fn all_outline_hinting_enabled() -> bool {
    freetype_hinting_enabled()
        && std::env::var("TORCULAR_HINTING")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// TORCULAR_NOTDEF=1 extends the .notdef mark to composite (CID) fonts, which
/// the standard leaves unpainted.
fn notdef_for_composite_enabled() -> bool {
    std::env::var("TORCULAR_NOTDEF")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

/// Whether a missing glyph paints the face's .notdef: always for a simple
/// font (ISO 32000-1 9.6.6), only on request for a composite one, where the
/// standard has no such rule and pdfium paints nothing.
pub(crate) fn notdef_gate(composite: bool, forced: bool) -> bool {
    !composite || forced
}

fn hinting_enabled() -> bool {
    std::env::var("TORCULAR_HINTING")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

/// One piece of re-encoded text from [`Font::encode_text_pieces`]: character
/// codes, or a pure advance for whitespace the font has no code for.
#[derive(Clone, Debug, PartialEq)]
pub enum TextPiece {
    Codes(Vec<u8>),
    /// Rightward advance in 1/1000 em (the magnitude of a TJ number).
    Gap(f64),
}

#[derive(Clone)]
pub struct Font {
    pub base_name: std::sync::Arc<str>,
    pub first_char: u16,
    pub widths: Vec<f64>,
    /// `/Widths` was present, even if it was empty.  A missing `/Widths`
    /// permits a substitute font to supply the advances.
    pub has_widths: bool,
    pub missing_width: f64,
    /// Ascent in em units (1.0 = one em).
    pub ascent: f64,
    /// Descent in em units, normally negative.
    pub descent: f64,
    /// The font bounding box in em units: `[left, bottom, right, top]`.
    pub bbox: [f64; 4],
    /// `FontMatrix[0]`; 0.001 for ordinary fonts, different for Type3.
    pub font_matrix_a: f64,
    /// The full Type3/Type1 font matrix.
    pub font_matrix: [f64; 6],
    /// A Type0/CID font splits its string into multi-byte codes.
    pub composite: bool,
    /// Vertical writing mode (Identity-V or a `-V` CMap).
    pub vertical: bool,
    /// 1 for simple fonts, 2 for the Identity/CMap families we handle.
    pub code_len: u8,
    /// Explicit CID widths from `/W`, keyed by CID.
    pub cid_widths: BTreeMap<u32, f64>,
    /// Source code → CID mapping for a predefined CMap (`UniGB-UTF16-H/V`,
    /// `90ms-RKSJ-H`).
    pub cid_from_code: Option<Arc<BTreeMap<u32, u32>>>,
    /// `/CIDSystemInfo /Ordering` (GB1, Japan1, CNS1, Korea1), used to pick a
    /// CJK substitute face when the font is not embedded.
    pub cid_ordering: Option<Arc<str>>,
    /// CID → Unicode mapping for an Adobe character collection.  Used when a
    /// composite font has no `/ToUnicode` map.
    pub cid_unicode: Option<Arc<BTreeMap<u32, u32>>>,
    /// Shift-JIS variable-length source codes.  The CMap maps the byte codes
    /// to CIDs; text extraction decodes the same bytes as Shift-JIS.
    pub shift_jis: bool,
    /// GBK/GB18030 variable-length source codes.
    pub gbk: bool,
    /// A simple `/Subtype /TrueType` font with one of the five Chinese
    /// family names but no `/FontFile2`; pdfium treats it as GBK-EUC-H over
    /// Adobe-GB1 (`cpdf_font.cpp:316-330`, `cpdf_cidfont.cpp:887-901`).
    pub gb2312: bool,
    /// `/DW`, in 1/1000 em.
    pub default_width: f64,
    /// Vertical metrics from `/W2`, keyed by CID.  Each entry is
    /// `(w1, v1x, v1y)`; `w1` is normally negative.
    pub vertical_widths: BTreeMap<u32, (f64, f64, f64)>,
    /// The second element of `/DW2`, normally -1000.
    pub default_vertical_width: f64,
    /// The first element of `/DW2`, the default vertical origin y, normally
    /// 880 (`cpdf_cidfont.h:107`).
    pub default_vertical_origin_y: f64,
    /// An owned ToUnicode map, shared by cloned font handles.
    pub to_unicode: Option<Arc<ToUnicodeCMap>>,
    /// The /BaseEncoding table the font dictionary names (a bare
    /// /Encoding name or a dict /BaseEncoding, table-114 whitelist).
    /// pdf.js's `baseEncodingName`: the default encoding replaces the
    /// flags ladder with this table, and the /Differences char-code
    /// fallback defers to it when the fallback code equals the char code
    /// (evaluator.js:3943-3954).
    pub(crate) base_encoding_table:
        Option<&'static torcular_syntax::lopdf::encodings::CodedCharacterSet>,
    /// `/Encoding` as a CMap stream (codespace ranges + code->CID).
    pub(crate) embedded_cmap: Option<Arc<EmbeddedCmap>>,
    /// The predefined `UniGB-UCS2-*` / `UniGB-UTF16-*` CMaps store UTF-16BE
    /// code units directly, with no ToUnicode stream.
    pub unicode_utf16: bool,
    /// `/Encoding /Identity-H` or `/Identity-V`.  When no ToUnicode map is
    /// present, pdfium extracts the CID value itself as a UTF-16 code unit.
    pub identity_encoding: bool,
    /// A simple-font code → text map built from its encoding.
    pub simple_text: FxHashMap<u8, Arc<str>>,
    /// A simple-font code → glyph-name map from `/Encoding /Differences`.
    /// The PDF encoding is authoritative over the font program's built-in
    /// encoding, and outline lookups need the names, not just the text.
    pub simple_glyph_names: Vec<String>,
    /// The simple font declares `/Encoding /WinAnsiEncoding` (or a
    /// dictionary whose `/BaseEncoding` does), so widths follow WinAnsi.
    pub win_ansi: bool,
    /// Embedded OpenType/TrueType program (`/FontFile2` or `/FontFile3`).
    pub font_data: Option<Arc<Vec<u8>>>,
    /// CID → GID map; `None` means Identity.
    pub cid_to_gid: Option<Vec<u16>>,
    /// Raw Type1 `/FontFile` program.
    pub type1_data: Option<Arc<Vec<u8>>>,
    /// Parsed bare CFF or Type1 program, used when skrifa cannot load it.
    pub parsed_cff: Option<Arc<CffFont>>,
    pub parsed_type1: Option<Arc<Type1Font>>,
    /// Type3 glyph programs and their code → glyph-name encoding.
    pub type3: bool,
    pub type3_encoding: Vec<String>,
    pub type3_charprocs: BTreeMap<String, Arc<Vec<u8>>>,
    /// Widths from each Type3 CharProc's `d0`/`d1` operator, keyed by the
    /// CharProc name.  Used when `/Widths` is absent, zero or out of range.
    pub type3_char_widths: BTreeMap<String, f64>,
    /// `/Resources /XObject` boxes used by Type3 CharProcs.  Images use the
    /// unit square; forms use their `/BBox`.  Used for the text band only.
    pub type3_xobject_boxes: BTreeMap<String, [f64; 4]>,
    /// `/Resources /Font` used by text operators inside Type3 CharProcs.
    pub type3_text_fonts: BTreeMap<String, Arc<Font>>,
    /// The font's own `/Resources` as the resource scope of its CharProcs.
    /// pdf.js passes `dict.get("Resources") || resources` to the CharProc
    /// evaluator (pdf.worker.mjs, loadType3Data), so a font that has one is
    /// authoritative; the page build fills this because a CharProc runs when
    /// the document is no longer in hand.
    pub(crate) type3_scope:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::interp::ResourceMaps>>>,
    /// A non-embedded font resolved to an installed or bundled program.
    pub substitute: Option<Arc<SubstituteFont>>,
    /// Cached outline bbox for codes without a font-program metric.
    pub(crate) outline_bbox_cache: Arc<Mutex<FxHashMap<u32, Option<[f64; 4]>>>>,
    /// Whole-show ink-box cache; repeated strings are common in page text.
    pub(crate) show_ink_cache: Arc<Mutex<FxHashMap<Vec<u8>, Option<[f64; 4]>>>>,
    /// Per-code glyph ink box in em units, `[x_min, y_min, x_max, y_max]`.
    /// The same code recurs across show strings, and the font-program lookup
    /// is much more expensive than the hash hit.
    pub(crate) glyph_box_cache: Arc<Mutex<FxHashMap<(u32, u8), Option<[f64; 4]>>>>,
    /// An Identity-H standard-font Type0 font without a font program or
    /// `/ToUnicode`; CIDs are standard-font glyph indices.
    pub standard_font_cid: bool,
    /// Whether the font dictionary has a `/FontDescriptor`.
    pub has_descriptor: bool,
    /// The descriptor flags, or 0 when there is no `/FontDescriptor`.
    pub flags: u32,
    /// `/FontWeight` from the descriptor, if present.
    pub font_weight: Option<f64>,
    /// `/ItalicAngle` from the descriptor, if present.
    pub italic_angle: Option<f64>,
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font")
            .field("base_name", &self.base_name)
            .field("composite", &self.composite)
            .field("vertical", &self.vertical)
            .finish()
    }
}

impl Default for Font {
    fn default() -> Self {
        Self {
            base_name: std::sync::Arc::from(""),
            first_char: 0,
            widths: Vec::new(),
            has_widths: false,
            missing_width: 0.0,
            ascent: 0.8,
            descent: -0.2,
            bbox: [0.0, -0.2, 1.0, 0.8],
            font_matrix_a: 0.001,
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            composite: false,
            vertical: false,
            code_len: 1,
            cid_widths: BTreeMap::new(),
            cid_from_code: None,
            cid_ordering: None,
            cid_unicode: None,
            shift_jis: false,
            gbk: false,
            gb2312: false,
            default_width: 1000.0,
            vertical_widths: BTreeMap::new(),
            default_vertical_width: -1000.0,
            default_vertical_origin_y: 880.0,
            to_unicode: None,
            base_encoding_table: None,
            embedded_cmap: None,
            unicode_utf16: false,
            identity_encoding: false,
            simple_text: FxHashMap::default(),

            simple_glyph_names: vec![String::new(); 256],
            win_ansi: false,
            font_data: None,
            cid_to_gid: None,
            type1_data: None,
            parsed_cff: None,
            parsed_type1: None,
            type3: false,
            type3_encoding: Vec::new(),
            type3_charprocs: BTreeMap::new(),
            type3_char_widths: BTreeMap::new(),
            type3_xobject_boxes: BTreeMap::new(),
            type3_text_fonts: BTreeMap::new(),
            type3_scope: std::sync::Arc::new(std::sync::OnceLock::new()),
            substitute: None,
            outline_bbox_cache: Arc::new(Mutex::new(FxHashMap::default())),
            show_ink_cache: Arc::new(Mutex::new(FxHashMap::default())),
            glyph_box_cache: Arc::new(Mutex::new(FxHashMap::default())),
            standard_font_cid: false,
            has_descriptor: false,
            flags: 0,
            font_weight: None,
            italic_angle: None,
        }
    }
}

/// Resolves a ToUnicode scalar against a CFF charset using Adobe's
fn builtin_symbol_table(base_name: &str) -> Option<&'static [u16; 256]> {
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

fn glyph_name_unicode(name: &str) -> Option<char> {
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
enum DifferencesText {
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
fn differences_name_text(name: &str, force_hex: bool) -> Option<DifferencesText> {
    // a) Standard AGL (pdf.js `getGlyphsUnicode`).
    if let Some(unicode) = super::glyphnames_agl::agl_name_unicode(name.as_bytes()) {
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
fn differences_names_need_hex(names: &[String]) -> bool {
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
struct SpacingPen<'a, P: OutlinePen> {
    inner: &'a mut P,
    dx: f32,
    scale_x: f32,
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
fn chinese_gb2312_name(bytes: &[u8]) -> Option<&'static str> {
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
fn cmap_has_unicode(font: &FontRef<'_>) -> bool {
    let Ok(cmap) = font.cmap() else {
        return false;
    };
    cmap.encoding_records().iter().any(|record| {
        record.platform_id() == PlatformId::Unicode
            || (record.platform_id() == PlatformId::Windows && record.encoding_id() != 0)
    })
}

fn cmap_has_symbol(font: &FontRef<'_>) -> bool {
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
fn glyph_id_by_name(font: &FontRef<'_>, name: &str) -> Option<u32> {
    font.glyph_names()
        .iter()
        .find_map(|(gid, candidate)| (candidate.as_str() == name).then_some(gid.to_u32()))
}

/// pdfium's Windows Symbol mapping: try the 0x00/0xF0/0xF1/0xF2 high-byte
/// prefixes in the font's (3,0) cmap (`cpdf_truetypefont.cpp:20-30`).
fn symbolic_glyph_id(font: &FontRef<'_>, first_char: u16, code: u32) -> Option<u32> {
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
fn first_char_glyph(first_char: u16, code: u32) -> u32 {
    if code >= u32::from(first_char) {
        code - u32::from(first_char) + 3
    } else {
        0
    }
}

/// `uniXXXX`/`uXXXXX` glyph-name convention (PDFlib-style subsets name their
/// entries that way while the PDF /Differences uses AGL names).
fn charset_pos_by_unicode(charset: &[String], scalar: u32) -> Option<u16> {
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
struct BoundsPen {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    seen: bool,
}

impl BoundsPen {
    fn take(&mut self, x: f32, y: f32) {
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

    fn bbox(&self) -> Option<[f64; 4]> {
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
const MAX_TYPE3_PARSE_DEPTH: usize = 4;

/// Families tried for a character the selected substitute lacks, in pdfium's
/// substitution order.  Han and Hangul chains end on the bundled Noto Serif
/// CJK face, so a host without Batang/SimSun still yields a real glyph box
/// rather than `/FontBBox`; Latin lands on the bundled Liberation face behind
/// the `Arial` alias.
pub(crate) fn fallback_families(ch: char) -> &'static [&'static str] {
    match ch as u32 {
        0xAC00..=0xD7AF | 0x1100..=0x11FF => &["Batang", "Malgun Gothic", "Noto Serif CJK SC"],
        0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x3134F => {
            &["SimSun", "Noto Serif CJK SC"]
        }
        _ => &["Arial"],
    }
}

/// Last-resort glyph box from an installed/bundled face when the selected
/// substitute lacks the character.  Cached per character; the environment
/// search is a process-wide `OnceLock`.
fn fallback_glyph_bbox(ch: char) -> Option<[f64; 4]> {
    static CACHE: OnceLock<Mutex<FxHashMap<char, Option<[f64; 4]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(FxHashMap::default()));
    if let Ok(cache) = cache.lock() {
        if let Some(cached) = cache.get(&ch) {
            return *cached;
        }
    }
    let search = FontSearch::from_environment();
    let bbox = fallback_families(ch).iter().find_map(|family| {
        search
            .resolve(&FontRequest::from_base_font(family))
            .and_then(|face| face.glyph_bbox(ch))
    });
    if let Ok(mut cache) = cache.lock() {
        cache.insert(ch, bbox);
    }
    bbox
}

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
    fn resolve_substitute(&mut self, search: &FontSearch) {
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

    fn font_request(&self) -> FontRequest {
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
    fn spacing_adjust(&self, code: u32, font_width: Option<f64>, size: f64) -> Option<(f64, f64)> {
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

    /// Outline-derived bbox at 1 em, cached per code.  This is the fallback
    /// when a font program has no direct glyph metric (Type1, Type3, or a
    /// substitute face that lacks the character).
    fn outline_bbox(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        if let Ok(cache) = self.outline_bbox_cache.lock() {
            if let Some(cached) = cache.get(&code) {
                return *cached;
            }
        }
        let mut pen = BoundsPen::default();
        let result = self.outline_to(code, code_len, 1.0, &mut pen);
        let bbox = result.then(|| pen.bbox()).flatten();
        if let Ok(mut cache) = self.outline_bbox_cache.lock() {
            cache.insert(code, bbox);
        }
        bbox
    }

    /// pdfium's Type3 `GetCharBBox`: a valid `d1` bbox wins over the painted
    /// path and is transformed by the font matrix (`CPDF_Type3Char::Transform`).
    fn type3_box(&self, code: u32) -> Option<[f64; 4]> {
        let name = self.type3_encoding.get(code as usize)?;
        let data = self.type3_charprocs.get(name)?;
        let [left, bottom, right, top] = type3_charproc_bbox(data)?;
        let fm = self.font_matrix;
        let corners = [(left, bottom), (right, bottom), (left, top), (right, top)];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in corners {
            // pdfium scales the bbox to glyph units (x1000) before applying
            // the font matrix, so the translation is in glyph units too.
            let tx = fm[0] * (x * 1000.0) + fm[2] * (y * 1000.0) + fm[4];
            let ty = fm[1] * (x * 1000.0) + fm[3] * (y * 1000.0) + fm[5];
            min_x = min_x.min(tx / 1000.0);
            max_x = max_x.max(tx / 1000.0);
            min_y = min_y.min(ty / 1000.0);
            max_y = max_y.max(ty / 1000.0);
        }
        Some([min_x, min_y, max_x, max_y])
    }

    /// Glyph ink box for one code, in em units, cached per code.  This is
    /// pdfium's `GetCharBBox` value: the font program's glyph bounds, a
    /// bare-CFF substitute's charstring bounds, or the outline fallback when
    /// the face has no direct metric.
    fn glyph_box(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        let key = (code, code_len);
        if let Ok(cache) = self.glyph_box_cache.lock() {
            if let Some(cached) = cache.get(&key) {
                return *cached;
            }
        }
        let bbox = self.glyph_box_uncached(code, code_len);
        if let Ok(mut cache) = self.glyph_box_cache.lock() {
            cache.insert(key, bbox);
        }
        bbox
    }

    /// Vertical band for one code, in em units.
    fn glyph_band(&self, code: u32, code_len: u8) -> Option<[f64; 2]> {
        self.glyph_box(code, code_len)
            .map(|bbox| [bbox[1], bbox[3]])
    }

    fn glyph_box_uncached(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        if self.type3 {
            if let Some(bbox) = self.type3_box(code) {
                return Some(bbox);
            }
            if let Some(bbox) = self.type3_bbox(code, 1.0) {
                return Some(bbox);
            }
        }
        let font = if let Some(data) = &self.font_data {
            FontRef::new(data).ok()
        } else {
            self.substitute.as_ref().and_then(|sub| sub.font_ref())
        };
        let bbox = if let Some(font) = font.as_ref() {
            let Some(gid) = self.glyph_id(font, code, code_len) else {
                return None;
            };
            let upem = f64::from(
                font.metrics(Size::unscaled(), LocationRef::default())
                    .units_per_em
                    .max(1),
            );
            font.glyph_metrics(Size::unscaled(), LocationRef::default())
                .bounds(GlyphId::new(gid))
                .map(|bbox| {
                    [
                        f64::from(bbox.x_min) / upem,
                        f64::from(bbox.y_min) / upem,
                        f64::from(bbox.x_max) / upem,
                        f64::from(bbox.y_max) / upem,
                    ]
                })
        } else {
            self.substitute.as_ref().and_then(|sub| {
                let text = self.decode(code, code_len);
                let ch = text.chars().next()?;
                sub.glyph_bbox(ch)
            })
        };
        bbox.or_else(|| {
            let text = self.decode(code, code_len);
            let ch = text.chars().next()?;
            fallback_glyph_bbox(ch)
        })
        .or_else(|| {
            self.outline_bbox(code, code_len)
                .or_else(|| self.outline_bbox(0, code_len))
        })
    }

    /// Ink-box union for a shown string, in em units, cached per string.
    ///
    /// This is pdfium's `CPDF_TextObject::CalcPositionDataInternal` value:
    /// the union of the per-character `GetCharBBox` values for the codes in
    /// `bytes`.  `/FontBBox` is only the fallback when no program is
    /// available.
    pub fn show_ink_box(&self, bytes: &[u8]) -> Option<[f64; 4]> {
        if let Ok(cache) = self.show_ink_cache.lock() {
            if let Some(cached) = cache.get(bytes) {
                return *cached;
            }
        }
        let mut bbox: Option<[f64; 4]> = None;
        let mut take = |code: u32, code_len: u8| {
            let Some([x_min, y_min, x_max, y_max]) = self.glyph_box(code, code_len) else {
                return;
            };
            bbox = Some(bbox.map_or([x_min, y_min, x_max, y_max], |bbox| {
                [
                    bbox[0].min(x_min),
                    bbox[1].min(y_min),
                    bbox[2].max(x_max),
                    bbox[3].max(y_max),
                ]
            }));
        };
        if self.embedded_cmap.is_none() && !self.shift_jis && !self.gbk {
            let code_len = usize::from(self.code_len.max(1));
            for chunk in bytes.chunks(code_len) {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                take(code, code_len as u8);
            }
        } else {
            for chunk in self.code_chunks(bytes) {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                take(code, chunk.len() as u8);
            }
        }
        if let Ok(mut cache) = self.show_ink_cache.lock() {
            if cache.len() < 4096 {
                cache.insert(bytes.to_vec(), bbox);
            }
        }
        bbox
    }

    /// Vertical band for a shown string, in em units.
    ///
    /// `/FontBBox` is the fallback when no code has a program metric.
    pub fn show_band(&self, bytes: &[u8]) -> (f64, f64) {
        match self.show_ink_box(bytes) {
            Some([_, y_min, _, y_max]) => (y_max, y_min),
            None => (self.bbox[3], self.bbox[1]),
        }
    }


    /// Face bytes, glyph id and hinting flag for the FreeType bitmap
    /// rasteriser.  Substitutes return their bundled/system face; embedded
    /// CFF faces without an sfnt wrapper return None.
    pub fn render_face(
        &self,
        code: u32,
        code_len: u8,
    ) -> Option<(Arc<Vec<u8>>, u32, u32, bool)> {
        if self.type3 {
            return None;
        }
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                let gid = self.glyph_id(&font, code, code_len)?;
                let hinted = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
                return Some((Arc::clone(data), 0, gid, hinted));
            }
            // A bare CFF (/Type1C) is not an sfnt, so skrifa cannot open it.
            // FreeType can, and pdfium rasterises such a face through it with
            // FT_LOAD_NO_HINTING (cfx_face.cpp), addressing the glyph through
            // the CFF charset - the same index the outline path uses.
            #[cfg(not(target_arch = "wasm32"))]
            {
                // A CID-keyed CFF is not addressable by FreeType's glyph
                // index here: FT_Load_Glyph answers kInvalid_GlyphIndex
                // (0x06) for every glyph of the face, so no bitmap comes
                // back and the text would vanish.  The outline path resolves
                // the CID through the CFF charset and the per-FD local subrs
                // instead, so those glyphs are drawn as outlines.
                if self.composite && self.parsed_cff.as_ref().is_some_and(|cff| cff.is_cid) {
                    return None;
                }
                let gid = self.cff_glyph_index(code, code_len)?;
                return Some((Arc::clone(data), 0, gid, false));
            }
        }
        // A bare Type 1 program (/FontFile) has no sfnt tables, so skrifa
        // cannot open it and the glyph used to fall back to an outline.  pdfium
        // rasterises it with FreeType and addresses the glyph by the name the
        // encoding produced (cpdf_type1font.cpp, FT_Get_Name_Index), with
        // FT_LOAD_NO_HINTING for a Type 1 face (cfx_face.cpp).  Handing it to
        // the same bitmap path is what makes the text gamma apply; without it
        // every Type 1 stem came out about 1.5% lighter than the reference.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(data) = &self.type1_data {
            // Without /Encoding /Differences the code has no name from the
            // PDF side; pdfium then falls back to the program's built-in
            // encoding (cpdf_type1font.cpp), which is what the outline path
            // already uses.
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| {
                    self.parsed_type1
                        .as_ref()
                        .and_then(|font| font.encoding.get(code as usize))
                        .filter(|name| !name.is_empty())
                        .cloned()
                })?;
            let gid = torcular_freetype::glyph_index_by_name(data, 0, &name)?;
            return Some((Arc::clone(data), 0, gid, false));
        }
        let substitute = self.substitute.as_ref()?;
        let index = substitute.face_index();
        #[cfg(not(target_arch = "wasm32"))]
        if substitute.type1_program().is_some() {
            // A Type 1 substitute (the generic Chrome Sans/Serif faces) has no
            // charmap: pdfium addresses its glyphs by the name the font
            // encoding produced (FT_Get_Name_Index), and the face is a Type 1
            // program, so FreeType never hints it.
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| substitute.type1_encoding_name(code))?;
            let gid = torcular_freetype::glyph_index_by_name(
                substitute.raw_data(),
                index,
                &name,
            )?;
            return Some((substitute.face_data(), index, gid, false));
        }
        if let Some(font) = substitute.font_ref() {
            let ch = self.decode_char(code, code_len)?;
            let gid = font.charmap().map(ch)?;
            let gid = gid.to_u32();
            if gid == 0 {
                return None;
            }
            let hinted = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
            Some((substitute.face_data(), index, gid, hinted))
        } else {
            let ch = self.decode_char(code, code_len);
            let gid = substitute.cff_gid(ch, code)?;
            Some((substitute.face_data(), index, u32::from(gid), false))
        }
    }
    /// Draws one glyph outline into `pen`, scaled to `size` points, with the
    /// baseline origin at (0, 0).  Returns false when the font is not
    /// embedded, has no outline table, or the code has no glyph.
    pub fn outline_to(
        &self,
        code: u32,
        code_len: u8,
        size: f64,
        pen: &mut impl OutlinePen,
    ) -> bool {
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                if let Some(gid) = self.glyph_id(&font, code, code_len) {
                    // pdfium parity (`cfx_face.cpp`): TrueType faces load
                    // hinted through FreeType's interpreter, CFF/Type1 faces
                    // load with FT_LOAD_NO_HINTING.  skrifa's embedded
                    // interpreter is wired but OFF by default: it diverges
                    // from pdfium's FreeType build (two corpus fixtures flip
                    // to fail), so the unhinted outlines stay the default and
                    // TORCULAR_HINTING=1 opts in for comparison runs.
                    let is_tt = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
                    // The FreeType bridge behind `freetype-hinting` mirrors
                    // pdfium's glyph pipeline exactly (64px face, the size
                    // riding the transform, TT bytecode hinting).
                    #[cfg(feature = "freetype-hinting")]
                    if is_tt
                        && freetype_hinting_enabled()
                        && (torcular_freetype::face_is_tricky(data, 0)
                            || all_outline_hinting_enabled())
                    {
                        if std::env::var_os("TORCULAR_FT_DEBUG").is_some() {
                            std::eprintln!("ft: gid={gid} size={size} len={}", data.len());
                        }
                        let events = torcular_freetype::glyph_outline_events(data, gid, size, true);
                        if let Some(events) = events {
                            for event in events {
                                match event {
                                    torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                        pen.move_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                        pen.line_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                        pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::CubicTo(
                                        c1x,
                                        c1y,
                                        c2x,
                                        c2y,
                                        x,
                                        y,
                                    ) => pen.curve_to(
                                        c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                        y as f32,
                                    ),
                                }
                            }
                            pen.close();
                            return true;
                        }
                    }
                    if is_tt && hinting_enabled() {
                        if let Ok(instance) = HintingInstance::new(
                            &font.outline_glyphs(),
                            Size::new(size as f32),
                            LocationRef::default(),
                            HintingOptions::default(),
                        ) {
                            if let Some(glyph) =
                                font.outline_glyphs().get(skrifa::GlyphId::new(gid))
                            {
                                let settings = DrawSettings::hinted(&instance, false);
                                if glyph.draw(settings, pen).is_ok() {
                                    return true;
                                }
                            }
                        }
                    }
                    // Unhinted path (the default; also the fallback for CFF
                    // faces and hinting failures).
                    if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                        let settings =
                            DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                        if glyph.draw(settings, pen).is_ok() {
                            return true;
                        }
                    }
                }
            }
        }
        if let Some(cff) = self.parsed_cff.clone() {
            let bare = self
                .font_data
                .as_deref()
                .is_some_and(|data| FontRef::new(data).is_err());
            if bare && self.composite && cff.is_cid {
                let cid = self.cid(code);
                if let Some(gid) = cff.cid_to_gid.get(cid as usize).copied() {
                    if self.cff_outline_to(&cff, u32::from(gid), size, pen) {
                        return true;
                    }
                }
            }
        }
        if let Some(substitute) = &self.substitute {
            // The substitute faces (Foxit CFF) are the same files pdfium
            // bundles, so the outline source matches; run it through the
            // FreeType bridge for pdfium's 64px-face + 16.16-transform
            // coordinate pipeline (CFF substitutes load unhinted, like
            // pdfium's non-TT faces).
            #[cfg(feature = "freetype-hinting")]
            if all_outline_hinting_enabled() {
                let gid = match FontRef::from_index(substitute.raw_data(), substitute.face_index())
                {
                    Ok(font) => self
                        .glyph_id(&font, code, code_len)
                        .map(|gid| u32::from(gid)),
                    Err(_) => substitute
                        .cff_gid(self.decode_char(code, code_len), code)
                        .map(|gid| u32::from(gid)),
                };
                if let Some(gid) = gid {
                    let events = torcular_freetype::glyph_outline_events(
                        substitute.raw_data(),
                        gid,
                        size,
                        false,
                    );
                    if let Some(events) = events {
                        for event in events {
                            match event {
                                torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                    pen.move_to(x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                    pen.line_to(x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                    pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::CubicTo(
                                    c1x,
                                    c1y,
                                    c2x,
                                    c2y,
                                    x,
                                    y,
                                ) => pen.curve_to(
                                    c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                    y as f32,
                                ),
                            }
                        }
                        pen.close();
                        return true;
                    }
                }
            }
            // A Type 1 substitute (the generic Chrome Sans/Serif faces) has
            // multiple-master charstrings our own interpreter cannot blend, so
            // its outline comes from FreeType, addressed by glyph name.
            #[cfg(not(target_arch = "wasm32"))]
            if substitute.type1_program().is_some() {
                let name = self
                    .simple_glyph_names
                    .get(code as usize)
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .or_else(|| substitute.type1_encoding_name(code));
                if let Some(name) = name {
                    if let Some(gid) = torcular_freetype::glyph_index_by_name(
                        substitute.raw_data(),
                        substitute.face_index(),
                        &name,
                    ) {
                        if let Some(events) = torcular_freetype::glyph_outline_events(
                            substitute.raw_data(),
                            gid,
                            size,
                            false,
                        ) {
                            for event in events {
                                match event {
                                    torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                        pen.move_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                        pen.line_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                        pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::CubicTo(
                                        c1x,
                                        c1y,
                                        c2x,
                                        c2y,
                                        x,
                                        y,
                                    ) => pen.curve_to(
                                        c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                        y as f32,
                                    ),
                                }
                            }
                            pen.close();
                            return true;
                        }
                    }
                }
            }
            if let Some(font) = substitute.font_ref() {
                if let Some(gid) = self.glyph_id(&font, code, code_len) {
                    if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                        let settings =
                            DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                        let font_width = font
                            .glyph_metrics(Size::new(1000.0), LocationRef::default())
                            .advance_width(skrifa::GlyphId::new(gid))
                            .map(f64::from);
                        if let Some((dx, scale_x)) = self.spacing_adjust(code, font_width, size) {
                            let mut spacing = SpacingPen {
                                inner: &mut *pen,
                                dx: dx as f32,
                                scale_x: scale_x as f32,
                            };
                            if glyph.draw(settings, &mut spacing).is_ok() {
                                return true;
                            }
                        } else if glyph.draw(settings, pen).is_ok() {
                            return true;
                        }
                    }
                }
            }
            if let Some(font) = substitute.cff_font() {
                let ch = self.decode_char(code, code_len);
                if let Some(gid) = substitute.cff_gid(ch, code) {
                    let font_width = substitute.cff_gid_width(gid);
                    if let Some((dx, scale_x)) = self.spacing_adjust(code, font_width, size) {
                        let mut spacing = SpacingPen {
                            inner: &mut *pen,
                            dx: dx as f32,
                            scale_x: scale_x as f32,
                        };
                        if self.cff_outline_to(font, u32::from(gid), size, &mut spacing) {
                            return true;
                        }
                    } else if self.cff_outline_to(font, u32::from(gid), size, pen) {
                        return true;
                    }
                }
            }
        }
        if self.stet_outline_to(code, size, pen) {
            return true;
        }
        if self.type3_outline_to(code, size, pen) {
            return true;
        }
        // ISO 32000-1 9.6.6: a *simple* font paints its .notdef glyph for a
        // character code it has no glyph for, so a missing character shows the
        // face's box instead of nothing.  A composite (CID) font has no such
        // rule, and pdfium paints nothing there, which is what the caller sees
        // when this returns false.  TORCULAR_NOTDEF=1 asks for the mark in the
        // composite case too.
        if notdef_gate(self.composite, notdef_for_composite_enabled()) {
            return self.notdef_outline_to(size, pen);
        }
        false
    }

    /// The face's own .notdef outline (glyph 0), the mark 9.6.6 prescribes
    /// for a simple font with no glyph for a code.
    fn notdef_outline_to(&self, size: f64, pen: &mut impl OutlinePen) -> bool {
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                let settings =
                    DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(0)) {
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        if let Some(substitute) = &self.substitute {
            if let Some(font) = substitute.font_ref() {
                let settings =
                    DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(0)) {
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn parse_legacy_program(&mut self) {
        if let Some(data) = &self.type1_data {
            if let Ok(font) = stet_fonts::type1_parser::parse_type1(data) {
                self.parsed_type1 = Some(Arc::new(font));
            }
        }
        if let Some(data) = &self.font_data {
            // A bare CFF program parses directly; an sfnt-wrapped CFF needs
            // its `CFF ` table extracted first so CID-keyed faces can map
            // CIDs through the charset (pdfium cpdf_cidfont.cpp:806-815).
            let parsed = stet_fonts::cff_parser::parse_cff(data)
                .ok()
                .and_then(|mut fonts| (!fonts.is_empty()).then(|| fonts.remove(0)))
                .or_else(|| {
                    let font = FontRef::new(data).ok()?;
                    let cff = font.data_for_tag(skrifa::Tag::new(b"CFF "))?;
                    let mut fonts = stet_fonts::cff_parser::parse_cff(cff.as_bytes()).ok()?;
                    (!fonts.is_empty()).then(|| fonts.remove(0))
                });
            if let Some(font) = parsed {
                self.parsed_cff = Some(Arc::new(font));
            }
        }
    }

    /// The CharProc program for a character code (Type3 fonts only).
    pub fn type3_charproc(&self, code: u32) -> Option<Arc<Vec<u8>>> {
        let name = self.type3_encoding.get(code as usize)?;
        self.type3_charprocs.get(name).cloned()
    }

    fn type3_outline_to(&self, code: u32, size: f64, pen: &mut impl OutlinePen) -> bool {
        if !self.type3 {
            return false;
        }
        let Some(name) = self.type3_encoding.get(code as usize) else {
            return false;
        };
        let Some(data) = self.type3_charprocs.get(name) else {
            return false;
        };
        let Ok(content) = Content::decode(data) else {
            return false;
        };
        let mut interpreter = Type3Path::new(self.font_matrix, size);
        for operation in &content.operations {
            interpreter.operation(operation);
        }
        interpreter.emit(pen);
        true
    }

    /// Type3 band including `/Do` image/form boxes.  The renderer still
    /// emits only path segments; this is the pdfium form-bounds equivalent
    /// for `GetCharBBox`.
    fn type3_bbox(&self, code: u32, size: f64) -> Option<[f64; 4]> {
        if !self.type3 {
            return None;
        }
        let name = self.type3_encoding.get(code as usize)?;
        let data = self.type3_charprocs.get(name)?;
        let content = Content::decode(data).ok()?;
        let mut interpreter = Type3Path::new(self.font_matrix, size)
            .with_resources(&self.type3_xobject_boxes, &self.type3_text_fonts);
        for operation in &content.operations {
            interpreter.operation(operation);
        }
        interpreter.bounds()
    }

    fn read_type3(&mut self, doc: &Document, dict: &Dictionary) {
        self.type3_encoding = vec![String::new(); 256];
        if let Ok(encoding) = dict.get_deref(b"Encoding", doc).and_then(Object::as_dict) {
            if let Ok(differences) = encoding
                .get_deref(b"Differences", doc)
                .and_then(Object::as_array)
            {
                let mut code = 0usize;
                for item in differences {
                    if let Ok(value) = item.as_i64() {
                        code = value.max(0) as usize;
                    } else if let Ok(name) = item.as_name() {
                        if code < 256 {
                            self.type3_encoding[code] = String::from_utf8_lossy(name).into_owned();
                            code += 1;
                        }
                    }
                }
            }
        }
        if let Ok(procs) = dict.get_deref(b"CharProcs", doc).and_then(Object::as_dict) {
            for (name, value) in procs.iter() {
                let stream = match value {
                    Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
                    Object::Stream(stream) => Some(stream),
                    _ => None,
                };
                if let Some(stream) = stream {
                    if let Ok(data) = stream.get_plain_content() {
                        self.type3_charprocs
                            .insert(String::from_utf8_lossy(name).into_owned(), Arc::new(data));
                    }
                }
            }
        }
        for (name, data) in &self.type3_charprocs {
            if let Some(width) = type3_charproc_width(data) {
                self.type3_char_widths.insert(name.clone(), width);
            }
        }
        // A CharProc may be reachable only through the base encoding when
        // `/Differences` does not name its code (pdfium
        // cpdf_simplefont.cpp:66-120, cpdf_type3font.cpp:116-126).
        let names_by_unicode: FxHashMap<char, String> = self
            .type3_charprocs
            .keys()
            .filter_map(|name| glyph_name_unicode(name).map(|ch| (ch, name.clone())))
            .collect();
        let encoding = dict
            .get_font_encoding(doc)
            .unwrap_or(Encoding::OneByteEncoding(&STANDARD_ENCODING));
        for code in 0u16..=255 {
            if !self.type3_encoding[code as usize].is_empty() {
                continue;
            }
            let Ok(text) = encoding.bytes_to_string(&[code as u8]) else {
                continue;
            };
            let Some(ch) = text.chars().next() else {
                continue;
            };
            if let Some(name) = names_by_unicode.get(&ch) {
                self.type3_encoding[code as usize] = name.clone();
            }
        }
        if let Ok(resources) = dict.get_deref(b"Resources", doc).and_then(Object::as_dict) {
            if let Ok(fonts) = resources.get_deref(b"Font", doc).and_then(Object::as_dict) {
                for (name, value) in fonts.iter() {
                    let object = match value {
                        Object::Reference(id) => doc.get_object(*id).ok(),
                        other => Some(other),
                    };
                    let Some(dict) = object.and_then(|object| object.as_dict().ok()) else {
                        continue;
                    };
                    let nested_type3 = dict
                        .get(b"Subtype")
                        .and_then(Object::as_name)
                        .is_ok_and(|subtype| subtype == b"Type3");
                    if nested_type3
                        && TYPE3_PARSE_DEPTH.with(|depth| depth.get()) >= MAX_TYPE3_PARSE_DEPTH
                    {
                        continue;
                    }
                    if nested_type3 {
                        TYPE3_PARSE_DEPTH.with(|depth| depth.set(depth.get() + 1));
                    }
                    let font = Font::from_dict(doc, dict);
                    if nested_type3 {
                        TYPE3_PARSE_DEPTH.with(|depth| depth.set(depth.get() - 1));
                    }
                    self.type3_text_fonts
                        .insert(String::from_utf8_lossy(name).into_owned(), Arc::new(font));
                }
            }
            if let Ok(xobjects) = resources
                .get_deref(b"XObject", doc)
                .and_then(Object::as_dict)
            {
                for (name, value) in xobjects.iter() {
                    let object = match value {
                        Object::Reference(id) => doc.get_object(*id).ok(),
                        other => Some(other),
                    };
                    let Some(stream) = object.and_then(|object| object.as_stream().ok()) else {
                        continue;
                    };
                    let mut bbox = [0.0, 0.0, 1.0, 1.0];
                    if let Ok(array) = stream
                        .dict
                        .get_deref(b"BBox", doc)
                        .and_then(Object::as_array)
                    {
                        let mut values = [0.0f64; 4];
                        let mut found = 0;
                        for (slot, object) in values.iter_mut().zip(array.iter()) {
                            if let Ok((_, object)) = doc.dereference(object) {
                                if let Ok(value) = object.as_float() {
                                    *slot = f64::from(value);
                                    found += 1;
                                }
                            }
                        }
                        if found == 4 {
                            bbox = values;
                        }
                    }
                    self.type3_xobject_boxes
                        .insert(String::from_utf8_lossy(name).into_owned(), bbox);
                }
            }
        }
        // Type3 glyph space is FontMatrix-scaled; its ink box follows the
        // font dictionary's /FontBBox (cpdf_type3font.cpp:76-86).
        if let Ok(bbox) = dict.get_deref(b"FontBBox", doc).and_then(Object::as_array) {
            let mut values = [0.0f64; 4];
            let mut found = 0;
            for (slot, object) in values.iter_mut().zip(bbox.iter()) {
                if let Ok((_, object)) = doc.dereference(object) {
                    if let Ok(value) = object.as_float() {
                        *slot = f64::from(value);
                        found += 1;
                    }
                }
            }
            if found == 4 {
                let fm = self.font_matrix;
                let corners = [
                    (values[0], values[1]),
                    (values[2], values[1]),
                    (values[0], values[3]),
                    (values[2], values[3]),
                ];
                let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
                let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for (x, y) in corners {
                    let tx = fm[0] * x + fm[2] * y + fm[4];
                    let ty = fm[1] * x + fm[3] * y + fm[5];
                    min_x = min_x.min(tx);
                    min_y = min_y.min(ty);
                    max_x = max_x.max(tx);
                    max_y = max_y.max(ty);
                }
                if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()
                {
                    self.bbox = [min_x, min_y, max_x, max_y];
                }
            }
        }
    }

    /// Draws one CFF glyph, composing the deprecated four-argument `endchar`
    /// seac from its StandardEncoding base and accent components
    /// (Type 2 charstring spec, `endchar`; stet reports both codes).
    fn cff_outline_to(
        &self,
        font: &CffFont,
        gid: u32,
        size: f64,
        pen: &mut impl OutlinePen,
    ) -> bool {
        let Some(charstring) = font.char_strings.get(gid as usize) else {
            return false;
        };
        // A CID-keyed font selects its Private DICT (and therefore its local
        // subroutines) per glyph through /FDSelect (CFF spec, FDSelect).  The
        // top-level local subrs are empty for such a face, so using them makes
        // every charstring that calls a subroutine come out wrong
        // (2404.02827.pdf's FandolSong: glyphs drew, faint and incomplete).
        let fd = if font.is_cid {
            font.fd_select
                .get(gid as usize)
                .copied()
                .and_then(|index| font.fd_array.get(index as usize))
        } else {
            None
        };
        let (local_subrs, default_width_x, nominal_width_x) = match fd {
            Some(entry) => (
                &entry.local_subrs,
                entry.default_width_x,
                entry.nominal_width_x,
            ),
            None => (
                &font.local_subrs,
                font.default_width_x,
                font.nominal_width_x,
            ),
        };
        let Ok(result) = execute_type2_charstring(
            charstring,
            local_subrs,
            &font.global_subrs,
            default_width_x,
            nominal_width_x,
            false,
        ) else {
            return false;
        };
        if let Some((adx, ady, bchar, achar)) = result.seac {
            let base_gid = type1_standard_name(bchar)
                .and_then(|name| font.charset.iter().position(|candidate| candidate == name));
            let accent_gid = type1_standard_name(achar)
                .and_then(|name| font.charset.iter().position(|candidate| candidate == name));
            let (Some(base_gid), Some(accent_gid)) = (base_gid, accent_gid) else {
                // A component is genuinely unresolvable: draw nothing.
                return false;
            };
            let base = execute_type2_charstring(
                &font.char_strings[base_gid],
                &font.local_subrs,
                &font.global_subrs,
                font.default_width_x,
                font.nominal_width_x,
                false,
            );
            let accent = execute_type2_charstring(
                &font.char_strings[accent_gid],
                &font.local_subrs,
                &font.global_subrs,
                font.default_width_x,
                font.nominal_width_x,
                false,
            );
            let (Ok(base), Ok(accent)) = (base, accent) else {
                return false;
            };
            emit_stet_path(
                &base.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (0.0, 0.0),
                pen,
            );
            emit_stet_path(
                &accent.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (adx, ady),
                pen,
            );
            return true;
        }
        emit_stet_path(
            &result.path,
            font.font_matrix[0],
            font.font_matrix[3],
            size,
            (0.0, 0.0),
            pen,
        );
        true
    }

    fn stet_outline_to(&self, code: u32, size: f64, pen: &mut impl OutlinePen) -> bool {
        if let Some(font) = &self.parsed_type1 {
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| font.encoding.get(code as usize).cloned());
            let Some(name) = name else {
                return false;
            };
            let Some(charstring) = font.charstrings.get(&name) else {
                return false;
            };
            let lookup = |name: &str| font.charstrings.get(name).cloned();
            let Ok(result) =
                execute_charstring_ex(charstring, &font.subrs, font.len_iv, false, Some(&lookup))
            else {
                return false;
            };
            emit_stet_path(
                &result.path,
                font.font_matrix[0],
                font.font_matrix[3],
                size,
                (0.0, 0.0),
                pen,
            );
            return true;
        }
        if let Some(font) = &self.parsed_cff {
            let Some(gid) = self.cff_glyph_index(code, 1) else {
                return false;
            };
            return self.cff_outline_to(font, gid, size, pen);
        }
        false
    }

    /// The glyph index an embedded CFF program uses for a character code.
    ///
    /// The PDF /Encoding /Differences is authoritative over the CFF's own
    /// /Encoding, which producers often leave as a standard encoding unrelated
    /// to the subset codes, and subset charsets spell glyphs uniXXXX often
    /// enough that the ToUnicode text is tried as well.
    fn cff_glyph_index(&self, code: u32, code_len: u8) -> Option<u32> {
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
        (entry.code_len != 0 && entry.code_len <= 4)
            .then_some((entry.source_code, entry.code_len))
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
        let normalize = |value: &str| -> String {
            value.chars().filter(|ch| !ch.is_whitespace()).collect()
        };
        normalize(&decoded) == normalize(text)
    }

    /// The best source code for `ch` when the caller knows the glyph's
    /// expected advance: math faces contain several visually different
    /// variants of the same character (sized braces/parens/operators share
    /// one ToUnicode destination), and the reverse map's first entry can be
    /// the wrong variant.  Among the codes that decode to `ch`, pick the one
    /// whose width matches `advance_pt` at `size_pt`.
    pub fn pick_code_for_char(&self, ch: char, advance_pt: Option<f64>, size_pt: f64) -> Option<u32> {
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
    fn apply_builtin_encoding(&mut self, dict: &Dictionary) {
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
    fn overlay_type1_builtin_encoding(&mut self, named_codes: &[bool; 256]) {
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

    fn read_descendant(&mut self, doc: &Document, dict: &Dictionary) {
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

    fn read_encoding(&mut self, doc: &Document, dict: &Dictionary) {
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

    fn read_dingbat_differences(&mut self, doc: &Document, dict: &Dictionary) {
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

    fn read_descriptor(&mut self, doc: &Document, descriptor: &Dictionary) {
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

/// The `wx` operand of a Type3 CharProc's first `d0`/`d1` operator.
fn type3_charproc_width(data: &[u8]) -> Option<f64> {
    let content = Content::decode(data).ok()?;
    for operation in &content.operations {
        let expected = match operation.operator.as_ref() {
            "d0" => 2,
            "d1" => 6,
            _ => continue,
        };
        if operation.operands.len() < expected {
            continue;
        }
        return operation.operands[0].as_float().ok().map(f64::from);
    }
    None
}

/// The bbox operands of a Type3 CharProc's first `d1` operator, in glyph
/// space.  pdfium treats a missing or inverted bbox as absent and falls back
/// to the form's painted bounds (cpdf_type3char.cpp:54-82).
fn type3_charproc_bbox(data: &[u8]) -> Option<[f64; 4]> {
    let content = Content::decode(data).ok()?;
    for operation in &content.operations {
        if operation.operator.as_ref() != "d1" || operation.operands.len() < 6 {
            continue;
        }
        let mut values = [0.0f64; 4];
        for (slot, operand) in values.iter_mut().zip(&operation.operands[2..6]) {
            *slot = operand.as_float().ok().map(f64::from)?;
        }
        let [left, bottom, right, top] = values;
        if right <= left || top <= bottom {
            return None;
        }
        return Some(values);
    }
    None
}

#[derive(Clone, Copy, Debug)]
enum Type3Segment {
    Move(f64, f64),
    Line(f64, f64),
    Curve(f64, f64, f64, f64, f64, f64),
    Close,
}

struct Type3Path<'a> {
    ctm: Matrix,
    stack: Vec<Matrix>,
    font_matrix: [f64; 6],
    size: f64,
    current: Option<(f64, f64)>,
    subpath: Option<(f64, f64)>,
    segments: Vec<Type3Segment>,
    xobjects: Option<&'a BTreeMap<String, [f64; 4]>>,
    text_fonts: Option<&'a BTreeMap<String, Arc<Font>>>,
    extra_bounds: Vec<(f64, f64)>,
    text_matrix: Matrix,
    line_matrix: Matrix,
    text_font: Option<&'a Arc<Font>>,
    text_size: f64,
    char_space: f64,
    word_space: f64,
    h_scale: f64,
    leading: f64,
    rise: f64,
}

impl<'a> Type3Path<'a> {
    fn new(font_matrix: [f64; 6], size: f64) -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            stack: Vec::new(),
            font_matrix,
            size,
            current: None,
            subpath: None,
            segments: Vec::new(),
            xobjects: None,
            text_fonts: None,
            extra_bounds: Vec::new(),
            text_matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            text_font: None,
            text_size: 0.0,
            char_space: 0.0,
            word_space: 0.0,
            h_scale: 1.0,
            leading: 0.0,
            rise: 0.0,
        }
    }

    fn with_resources(
        mut self,
        xobjects: &'a BTreeMap<String, [f64; 4]>,
        text_fonts: &'a BTreeMap<String, Arc<Font>>,
    ) -> Self {
        self.xobjects = Some(xobjects);
        self.text_fonts = Some(text_fonts);
        self
    }

    fn next_type3_line(&mut self) {
        self.line_matrix = Matrix::translate(0.0, -self.leading).then(self.line_matrix);
        self.text_matrix = self.line_matrix;
    }

    fn show_type3_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.text_font else {
            return;
        };
        let font = font.clone();
        for chunk in font.code_chunks(bytes) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let width = font.width(code) * font.font_matrix_a * self.text_size * self.h_scale;
            let bottom = self.rise + font.descent * self.text_size;
            let top = self.rise + font.ascent * self.text_size;
            let total = self.text_matrix.then(self.ctm);
            for (x, y) in [(0.0, bottom), (width, bottom), (0.0, top), (width, top)] {
                let (x, y) = total.apply_xy(x, y);
                let (x, y) = self.point(x, y);
                self.extra_bounds.push((f64::from(x), f64::from(y)));
            }
            let advance = width + self.char_space + if code == 32 { self.word_space } else { 0.0 };
            self.text_matrix = Matrix::translate(advance, 0.0).then(self.text_matrix);
        }
    }

    fn operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        let n = |index: usize| {
            operation
                .operands
                .get(index)
                .and_then(|object| object.as_float().ok())
                .map(f64::from)
        };
        // Apply the CTM when the path point is recorded.  A `q ... Q` around
        // a CharProc would otherwise stamp every earlier point with the final
        // matrix, unlike pdfium's form interpreter.
        let map = |ctm: Matrix, x: f64, y: f64| ctm.apply_xy(x, y);
        match operation.operator.as_ref() {
            "BT" => {
                self.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {}
            "Tf" => {
                if let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_name().ok())
                {
                    let name = String::from_utf8_lossy(name).into_owned();
                    self.text_font = self.text_fonts.and_then(|fonts| fonts.get(&name));
                    if let Some(size) = n(1) {
                        self.text_size = size;
                    }
                }
            }
            "Tm" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    let matrix = Matrix::new(a, b, c, d, e, f);
                    self.text_matrix = matrix;
                    self.line_matrix = matrix;
                }
            }
            "Td" | "TD" => {
                if let (Some(tx), Some(ty)) = (n(0), n(1)) {
                    if operation.operator.as_ref() == "TD" {
                        self.leading = -ty;
                    }
                    self.line_matrix = Matrix::translate(tx, ty).then(self.line_matrix);
                    self.text_matrix = self.line_matrix;
                }
            }
            "T*" => self.next_type3_line(),
            "TL" => {
                if let Some(value) = n(0) {
                    self.leading = value;
                }
            }
            "Tc" => {
                if let Some(value) = n(0) {
                    self.char_space = value;
                }
            }
            "Tw" => {
                if let Some(value) = n(0) {
                    self.word_space = value;
                }
            }
            "Tz" => {
                if let Some(value) = n(0) {
                    self.h_scale = value / 100.0;
                }
            }
            "Ts" => {
                if let Some(value) = n(0) {
                    self.rise = value;
                }
            }
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_type3_string(bytes);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operation.operands.first() {
                    for item in items {
                        match item {
                            Object::String(bytes, _) => self.show_type3_string(bytes),
                            Object::Integer(_) | Object::Real(_) => {
                                if let Ok(value) = item.as_float() {
                                    let dx =
                                        -f64::from(value) / 1000.0 * self.text_size * self.h_scale;
                                    self.text_matrix =
                                        Matrix::translate(dx, 0.0).then(self.text_matrix);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "'" => {
                self.next_type3_line();
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_type3_string(bytes);
                }
            }
            "\"" => {
                if let Some(value) = n(0) {
                    self.word_space = value;
                }
                if let Some(value) = n(1) {
                    self.char_space = value;
                }
                self.next_type3_line();
                if let Some(Object::String(bytes, _)) = operation.operands.get(2) {
                    self.show_type3_string(bytes);
                }
            }
            "q" => self.stack.push(self.ctm),
            "Q" => {
                if let Some(matrix) = self.stack.pop() {
                    self.ctm = matrix;
                }
            }
            "cm" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    self.ctm = Matrix::new(a, b, c, d, e, f).then(self.ctm);
                }
            }
            "m" => {
                if let (Some(x), Some(y)) = (n(0), n(1)) {
                    let (x, y) = map(self.ctm, x, y);
                    self.segments.push(Type3Segment::Move(x, y));
                    self.current = Some((x, y));
                    self.subpath = Some((x, y));
                }
            }
            "l" => {
                if let (Some(x), Some(y)) = (n(0), n(1)) {
                    let (x, y) = map(self.ctm, x, y);
                    self.segments.push(Type3Segment::Line(x, y));
                    self.current = Some((x, y));
                }
            }
            "c" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    let (a, b) = map(self.ctm, a, b);
                    let (c, d) = map(self.ctm, c, d);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments.push(Type3Segment::Curve(a, b, c, d, e, f));
                    self.current = Some((e, f));
                }
            }
            "v" => {
                if let (Some(p), Some(c), Some(d), Some(e), Some(f)) =
                    (self.current, n(0), n(1), n(2), n(3))
                {
                    let (c, d) = map(self.ctm, c, d);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments
                        .push(Type3Segment::Curve(p.0, p.1, c, d, e, f));
                    self.current = Some((e, f));
                }
            }
            "y" => {
                if let (Some(a), Some(b), Some(e), Some(f)) = (n(0), n(1), n(2), n(3)) {
                    let (a, b) = map(self.ctm, a, b);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments.push(Type3Segment::Curve(a, b, e, f, e, f));
                    self.current = Some((e, f));
                }
            }
            "h" => self.close(),
            "re" => {
                if let (Some(rx), Some(ry), Some(w), Some(h)) = (n(0), n(1), n(2), n(3)) {
                    let (x, y) = map(self.ctm, rx, ry);
                    let (x1, y1) = map(self.ctm, rx + w, ry);
                    let (x2, y2) = map(self.ctm, rx + w, ry + h);
                    let (x3, y3) = map(self.ctm, rx, ry + h);
                    self.segments.push(Type3Segment::Move(x, y));
                    self.segments.push(Type3Segment::Line(x1, y1));
                    self.segments.push(Type3Segment::Line(x2, y2));
                    self.segments.push(Type3Segment::Line(x3, y3));
                    self.segments.push(Type3Segment::Close);
                    self.current = Some((x, y));
                    self.subpath = Some((x, y));
                }
            }
            "Do" => {
                if let Some(bbox) = self.xobjects.and_then(|xobjects| {
                    operation
                        .operands
                        .first()
                        .and_then(|object| object.as_name().ok())
                        .and_then(|name| xobjects.get(&String::from_utf8_lossy(name).into_owned()))
                }) {
                    let corners = [
                        (bbox[0], bbox[1]),
                        (bbox[2], bbox[1]),
                        (bbox[0], bbox[3]),
                        (bbox[2], bbox[3]),
                    ];
                    for (x, y) in corners {
                        let (x, y) = self.ctm.apply_xy(x, y);
                        let (x, y) = self.point(x, y);
                        self.extra_bounds.push((f64::from(x), f64::from(y)));
                    }
                }
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                if matches!(operation.operator.as_ref(), "s" | "b" | "b*") {
                    self.close();
                }
            }
            "n" => self.segments.clear(),
            _ => {}
        }
    }

    fn close(&mut self) {
        if self.subpath.is_some() && !matches!(self.segments.last(), Some(Type3Segment::Close)) {
            self.segments.push(Type3Segment::Close);
        }
    }

    fn point(&self, x: f64, y: f64) -> (f32, f32) {
        let fm = self.font_matrix;
        let gx = fm[0] * x + fm[2] * y + fm[4] / 1000.0;
        let gy = fm[1] * x + fm[3] * y + fm[5] / 1000.0;
        ((gx * self.size) as f32, (gy * self.size) as f32)
    }

    fn bounds(&self) -> Option<[f64; 4]> {
        let mut points: Vec<(f64, f64)> = self.extra_bounds.clone();
        for segment in &self.segments {
            match *segment {
                Type3Segment::Move(x, y) | Type3Segment::Line(x, y) => {
                    let (x, y) = self.point(x, y);
                    points.push((f64::from(x), f64::from(y)));
                }
                Type3Segment::Curve(a, b, c, d, e, f) => {
                    for (x, y) in [(a, b), (c, d), (e, f)] {
                        let (x, y) = self.point(x, y);
                        points.push((f64::from(x), f64::from(y)));
                    }
                }
                Type3Segment::Close => {}
            }
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in points {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        (min_x.is_finite() && min_y.is_finite()).then_some([min_x, min_y, max_x, max_y])
    }

    fn emit(&self, pen: &mut impl OutlinePen) {
        for segment in &self.segments {
            match *segment {
                Type3Segment::Move(x, y) => {
                    let (x, y) = self.point(x, y);
                    pen.move_to(x, y);
                }
                Type3Segment::Line(x, y) => {
                    let (x, y) = self.point(x, y);
                    pen.line_to(x, y);
                }
                Type3Segment::Curve(a, b, c, d, e, f) => {
                    let (ax, ay) = self.point(a, b);
                    let (cx, cy) = self.point(c, d);
                    let (ex, ey) = self.point(e, f);
                    pen.curve_to(ax, ay, cx, cy, ex, ey);
                }
                Type3Segment::Close => pen.close(),
            }
        }
    }
}

fn emit_stet_path(
    path: &PsPath,
    matrix_a: f64,
    matrix_d: f64,
    size: f64,
    offset: (f64, f64),
    pen: &mut impl OutlinePen,
) {
    let sx = matrix_a * size;
    let sy = matrix_d * size;
    let (ox, oy) = offset;
    for segment in &path.segments {
        match segment {
            StetSegment::MoveTo(x, y) => {
                pen.move_to(((x + ox) * sx) as f32, ((y + oy) * sy) as f32)
            }
            StetSegment::LineTo(x, y) => {
                pen.line_to(((x + ox) * sx) as f32, ((y + oy) * sy) as f32)
            }
            StetSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => pen.curve_to(
                ((x1 + ox) * sx) as f32,
                ((y1 + oy) * sy) as f32,
                ((x2 + ox) * sx) as f32,
                ((y2 + oy) * sy) as f32,
                ((x3 + ox) * sx) as f32,
                ((y3 + oy) * sy) as f32,
            ),
            StetSegment::ClosePath => pen.close(),
        }
    }
}

/// A StandardEncoding glyph name for a Type1/Type2 `seac` component code.
fn type1_standard_name(code: u8) -> Option<&'static str> {
    let name = TYPE1_STANDARD_ENCODING[code as usize];
    (name != ".notdef").then_some(name)
}

// Helvetica advance widths for codes 32..=126, in 1/1000 em.  Arial is
// metric-compatible, which covers the common non-embedded `/Arial` case.
const HELVETICA_WIDTHS: [f64; 95] = [
    278.0, 278.0, 355.0, 556.0, 556.0, 889.0, 667.0, 191.0, 333.0, 333.0, 389.0, 584.0, 278.0,
    333.0, 278.0, 278.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0,
    278.0, 278.0, 584.0, 584.0, 584.0, 556.0, 1015.0, 667.0, 667.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 722.0, 278.0, 500.0, 667.0, 556.0, 833.0, 722.0, 778.0, 667.0, 778.0, 722.0, 667.0,
    611.0, 722.0, 667.0, 944.0, 667.0, 667.0, 611.0, 278.0, 278.0, 278.0, 469.0, 556.0, 333.0,
    556.0, 556.0, 500.0, 556.0, 556.0, 278.0, 556.0, 556.0, 222.0, 222.0, 500.0, 222.0, 833.0,
    556.0, 556.0, 556.0, 556.0, 333.0, 500.0, 278.0, 556.0, 500.0, 722.0, 500.0, 500.0, 500.0,
    334.0, 260.0, 334.0, 584.0,
];

const TIMES_WIDTHS: [f64; 95] = [
    250.0, 333.0, 408.0, 500.0, 500.0, 833.0, 778.0, 180.0, 333.0, 333.0, 500.0, 564.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    278.0, 278.0, 564.0, 564.0, 564.0, 444.0, 921.0, 722.0, 667.0, 667.0, 722.0, 611.0, 556.0,
    722.0, 722.0, 333.0, 389.0, 722.0, 611.0, 889.0, 722.0, 722.0, 556.0, 722.0, 667.0, 556.0,
    611.0, 722.0, 722.0, 944.0, 722.0, 722.0, 611.0, 333.0, 278.0, 333.0, 469.0, 500.0, 333.0,
    444.0, 500.0, 444.0, 500.0, 444.0, 333.0, 500.0, 500.0, 278.0, 278.0, 500.0, 278.0, 778.0,
    500.0, 500.0, 500.0, 500.0, 333.0, 389.0, 278.0, 500.0, 500.0, 722.0, 500.0, 500.0, 444.0,
    480.0, 200.0, 480.0, 541.0,
];

// StandardEncoding positions 161..255.  These are the built-in metrics the
// standard-14 substitute fonts expose to pdfium; positions outside the
// printable ASCII range are handled separately.
const HELVETICA_HIGH_WIDTHS: [f64; 95] = [
    333.0, 556.0, 556.0, 167.0, 556.0, 556.0, 556.0, 556.0, 191.0, 333.0, 612.0, 333.0, 366.0,
    500.0, 500.0, 278.0, 556.0, 556.0, 556.0, 278.0, 278.0, 537.0, 350.0, 222.0, 333.0, 333.0,
    612.0, 1000.0, 1000.0, 278.0, 611.0, 278.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 278.0, 333.0, 333.0, 278.0, 333.0, 333.0, 333.0, 1000.0, 278.0, 278.0, 278.0, 278.0,
    278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 1000.0,
    278.0, 370.0, 278.0, 278.0, 278.0, 278.0, 556.0, 778.0, 1000.0, 365.0, 278.0, 278.0, 278.0,
    278.0, 278.0, 889.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 222.0, 611.0, 944.0, 611.0,
    278.0, 278.0, 278.0, 278.0,
];

const TIMES_HIGH_WIDTHS: [f64; 95] = [
    333.0, 500.0, 500.0, 167.0, 500.0, 500.0, 500.0, 500.0, 180.0, 444.0, 500.0, 333.0, 333.0,
    556.0, 556.0, 250.0, 500.0, 500.0, 500.0, 250.0, 250.0, 453.0, 350.0, 333.0, 444.0, 444.0,
    500.0, 1000.0, 1000.0, 250.0, 444.0, 250.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 250.0, 333.0, 333.0, 250.0, 333.0, 333.0, 333.0, 1000.0, 250.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 889.0,
    250.0, 276.0, 250.0, 250.0, 250.0, 250.0, 611.0, 722.0, 889.0, 310.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 667.0, 250.0, 250.0, 250.0, 278.0, 250.0, 250.0, 278.0, 500.0, 722.0, 500.0,
    250.0, 250.0, 250.0, 250.0,
];

const HELVETICA_BOLD_WIDTHS: [f64; 95] = [
    278.0, 333.0, 474.0, 556.0, 556.0, 889.0, 722.0, 278.0, 333.0, 333.0, 389.0, 584.0, 278.0,
    333.0, 278.0, 278.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0,
    333.0, 333.0, 584.0, 584.0, 584.0, 611.0, 975.0, 722.0, 722.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 722.0, 278.0, 556.0, 722.0, 611.0, 833.0, 722.0, 778.0, 667.0, 778.0, 722.0, 667.0,
    611.0, 722.0, 667.0, 944.0, 667.0, 667.0, 611.0, 333.0, 278.0, 333.0, 584.0, 556.0, 278.0,
    556.0, 611.0, 556.0, 611.0, 556.0, 333.0, 611.0, 611.0, 278.0, 278.0, 556.0, 278.0, 889.0,
    611.0, 611.0, 611.0, 611.0, 389.0, 556.0, 333.0, 611.0, 556.0, 778.0, 556.0, 556.0, 500.0,
    389.0, 280.0, 389.0, 584.0,
];

const HELVETICA_BOLD_HIGH_WIDTHS: [f64; 95] = [
    333.0, 556.0, 556.0, 167.0, 556.0, 556.0, 556.0, 556.0, 238.0, 500.0, 556.0, 333.0, 333.0,
    611.0, 611.0, 278.0, 556.0, 556.0, 556.0, 278.0, 278.0, 556.0, 350.0, 278.0, 500.0, 500.0,
    556.0, 1000.0, 1000.0, 278.0, 611.0, 278.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 278.0, 333.0, 333.0, 278.0, 333.0, 333.0, 333.0, 1000.0, 278.0, 278.0, 278.0, 278.0,
    278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 1000.0,
    278.0, 370.0, 278.0, 278.0, 278.0, 278.0, 611.0, 778.0, 1000.0, 365.0, 278.0, 278.0, 278.0,
    278.0, 278.0, 889.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 278.0, 611.0, 944.0, 611.0,
    278.0, 278.0, 278.0, 278.0,
];

const TIMES_BOLD_WIDTHS: [f64; 95] = [
    250.0, 333.0, 555.0, 500.0, 500.0, 1000.0, 833.0, 333.0, 333.0, 333.0, 500.0, 570.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 570.0, 570.0, 570.0, 500.0, 930.0, 722.0, 667.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 778.0, 389.0, 500.0, 778.0, 667.0, 944.0, 722.0, 778.0, 611.0, 778.0, 722.0, 556.0,
    667.0, 722.0, 722.0, 1000.0, 722.0, 722.0, 667.0, 333.0, 278.0, 333.0, 581.0, 500.0, 333.0,
    500.0, 556.0, 444.0, 556.0, 444.0, 333.0, 500.0, 556.0, 278.0, 333.0, 556.0, 278.0, 833.0,
    556.0, 500.0, 556.0, 556.0, 444.0, 389.0, 333.0, 556.0, 500.0, 722.0, 500.0, 500.0, 444.0,
    394.0, 220.0, 394.0, 520.0,
];

const TIMES_BOLD_HIGH_WIDTHS: [f64; 95] = [
    333.0, 500.0, 500.0, 167.0, 500.0, 500.0, 500.0, 500.0, 278.0, 500.0, 500.0, 333.0, 333.0,
    556.0, 556.0, 250.0, 500.0, 500.0, 500.0, 250.0, 250.0, 540.0, 350.0, 333.0, 500.0, 500.0,
    500.0, 1000.0, 1000.0, 250.0, 500.0, 250.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 250.0, 333.0, 333.0, 250.0, 333.0, 333.0, 333.0, 1000.0, 250.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 1000.0,
    250.0, 300.0, 250.0, 250.0, 250.0, 250.0, 667.0, 778.0, 1000.0, 330.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 722.0, 250.0, 250.0, 250.0, 278.0, 250.0, 250.0, 278.0, 500.0, 722.0, 556.0,
    250.0, 250.0, 250.0, 250.0,
];

const TIMES_ITALIC_WIDTHS: [f64; 95] = [
    250.0, 333.0, 420.0, 500.0, 500.0, 833.0, 778.0, 333.0, 333.0, 333.0, 500.0, 675.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 675.0, 675.0, 675.0, 500.0, 920.0, 611.0, 611.0, 667.0, 722.0, 611.0, 611.0,
    722.0, 722.0, 333.0, 444.0, 667.0, 556.0, 833.0, 667.0, 722.0, 611.0, 722.0, 611.0, 500.0,
    556.0, 722.0, 611.0, 833.0, 611.0, 556.0, 556.0, 389.0, 278.0, 389.0, 422.0, 500.0, 333.0,
    500.0, 500.0, 444.0, 500.0, 444.0, 278.0, 500.0, 500.0, 278.0, 278.0, 444.0, 278.0, 722.0,
    500.0, 500.0, 500.0, 500.0, 389.0, 389.0, 278.0, 500.0, 444.0, 667.0, 444.0, 444.0, 389.0,
    400.0, 275.0, 400.0, 541.0,
];

const TIMES_ITALIC_HIGH_WIDTHS: [f64; 95] = [
    389.0, 500.0, 500.0, 167.0, 500.0, 500.0, 500.0, 500.0, 214.0, 556.0, 500.0, 333.0, 333.0,
    500.0, 500.0, 250.0, 500.0, 500.0, 500.0, 250.0, 250.0, 523.0, 350.0, 333.0, 556.0, 556.0,
    500.0, 889.0, 1000.0, 250.0, 500.0, 250.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 250.0, 333.0, 333.0, 250.0, 333.0, 333.0, 333.0, 889.0, 250.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 889.0,
    250.0, 276.0, 250.0, 250.0, 250.0, 250.0, 556.0, 722.0, 944.0, 310.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 667.0, 250.0, 250.0, 250.0, 278.0, 250.0, 250.0, 278.0, 500.0, 667.0, 500.0,
    250.0, 250.0, 250.0, 250.0,
];

const TIMES_BOLD_ITALIC_WIDTHS: [f64; 95] = [
    250.0, 389.0, 555.0, 500.0, 500.0, 833.0, 778.0, 333.0, 333.0, 333.0, 500.0, 570.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 570.0, 570.0, 570.0, 500.0, 832.0, 667.0, 667.0, 667.0, 722.0, 667.0, 667.0,
    722.0, 778.0, 389.0, 500.0, 667.0, 611.0, 889.0, 722.0, 722.0, 611.0, 722.0, 667.0, 556.0,
    611.0, 722.0, 667.0, 889.0, 667.0, 611.0, 611.0, 333.0, 278.0, 333.0, 570.0, 500.0, 333.0,
    500.0, 500.0, 444.0, 500.0, 444.0, 333.0, 500.0, 556.0, 278.0, 278.0, 500.0, 278.0, 778.0,
    556.0, 500.0, 500.0, 500.0, 389.0, 389.0, 278.0, 556.0, 444.0, 667.0, 500.0, 444.0, 389.0,
    348.0, 220.0, 348.0, 570.0,
];

const TIMES_BOLD_ITALIC_HIGH_WIDTHS: [f64; 95] = [
    389.0, 500.0, 500.0, 167.0, 500.0, 500.0, 500.0, 500.0, 278.0, 500.0, 500.0, 333.0, 333.0,
    556.0, 556.0, 250.0, 500.0, 500.0, 500.0, 250.0, 250.0, 500.0, 350.0, 333.0, 500.0, 500.0,
    500.0, 1000.0, 1000.0, 250.0, 500.0, 250.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0, 333.0,
    333.0, 250.0, 333.0, 333.0, 250.0, 333.0, 333.0, 333.0, 1000.0, 250.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 250.0, 944.0,
    250.0, 266.0, 250.0, 250.0, 250.0, 250.0, 611.0, 722.0, 944.0, 300.0, 250.0, 250.0, 250.0,
    250.0, 250.0, 722.0, 250.0, 250.0, 250.0, 278.0, 250.0, 250.0, 278.0, 500.0, 722.0, 500.0,
    250.0, 250.0, 250.0, 250.0,
];

const HELVETICA_WINANSI_WIDTHS: [f64; 224] = [
    278.0, 278.0, 355.0, 556.0, 556.0, 889.0, 667.0, 191.0, 333.0, 333.0, 389.0, 584.0, 278.0,
    333.0, 278.0, 278.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0,
    278.0, 278.0, 584.0, 584.0, 584.0, 556.0, 1015.0, 667.0, 667.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 722.0, 278.0, 500.0, 667.0, 556.0, 833.0, 722.0, 778.0, 667.0, 778.0, 722.0, 667.0,
    611.0, 722.0, 667.0, 944.0, 667.0, 667.0, 611.0, 278.0, 278.0, 278.0, 469.0, 556.0, 333.0,
    556.0, 556.0, 500.0, 556.0, 556.0, 278.0, 556.0, 556.0, 222.0, 222.0, 500.0, 222.0, 833.0,
    556.0, 556.0, 556.0, 556.0, 333.0, 500.0, 278.0, 556.0, 500.0, 722.0, 500.0, 500.0, 500.0,
    334.0, 260.0, 334.0, 584.0, 350.0, 556.0, 350.0, 222.0, 556.0, 333.0, 1000.0, 556.0, 556.0,
    333.0, 1000.0, 667.0, 333.0, 1000.0, 350.0, 611.0, 350.0, 350.0, 222.0, 222.0, 333.0, 333.0,
    350.0, 556.0, 1000.0, 333.0, 1000.0, 500.0, 333.0, 944.0, 350.0, 500.0, 667.0, 278.0, 333.0,
    556.0, 556.0, 556.0, 556.0, 260.0, 556.0, 333.0, 737.0, 370.0, 556.0, 584.0, 333.0, 737.0,
    333.0, 400.0, 584.0, 333.0, 333.0, 333.0, 556.0, 537.0, 278.0, 333.0, 333.0, 365.0, 556.0,
    834.0, 834.0, 834.0, 611.0, 667.0, 667.0, 667.0, 667.0, 667.0, 667.0, 1000.0, 722.0, 667.0,
    667.0, 667.0, 667.0, 278.0, 278.0, 278.0, 278.0, 722.0, 722.0, 778.0, 778.0, 778.0, 778.0,
    778.0, 584.0, 778.0, 722.0, 722.0, 722.0, 722.0, 667.0, 667.0, 611.0, 556.0, 556.0, 556.0,
    556.0, 556.0, 556.0, 889.0, 500.0, 556.0, 556.0, 556.0, 556.0, 278.0, 278.0, 278.0, 278.0,
    556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 584.0, 611.0, 556.0, 556.0, 556.0, 556.0,
    500.0, 556.0, 500.0,
];

const HELVETICA_BOLD_WINANSI_WIDTHS: [f64; 224] = [
    278.0, 333.0, 474.0, 556.0, 556.0, 889.0, 722.0, 238.0, 333.0, 333.0, 389.0, 584.0, 278.0,
    333.0, 278.0, 278.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0,
    333.0, 333.0, 584.0, 584.0, 584.0, 611.0, 975.0, 722.0, 722.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 722.0, 278.0, 556.0, 722.0, 611.0, 833.0, 722.0, 778.0, 667.0, 778.0, 722.0, 667.0,
    611.0, 722.0, 667.0, 944.0, 667.0, 667.0, 611.0, 333.0, 278.0, 333.0, 584.0, 556.0, 333.0,
    556.0, 611.0, 556.0, 611.0, 556.0, 333.0, 611.0, 611.0, 278.0, 278.0, 556.0, 278.0, 889.0,
    611.0, 611.0, 611.0, 611.0, 389.0, 556.0, 333.0, 611.0, 556.0, 778.0, 556.0, 556.0, 500.0,
    389.0, 280.0, 389.0, 584.0, 350.0, 556.0, 350.0, 278.0, 556.0, 500.0, 1000.0, 556.0, 556.0,
    333.0, 1000.0, 667.0, 333.0, 1000.0, 350.0, 611.0, 350.0, 350.0, 278.0, 278.0, 500.0, 500.0,
    350.0, 556.0, 1000.0, 333.0, 1000.0, 556.0, 333.0, 944.0, 350.0, 500.0, 667.0, 278.0, 333.0,
    556.0, 556.0, 556.0, 556.0, 280.0, 556.0, 333.0, 737.0, 370.0, 556.0, 584.0, 333.0, 737.0,
    333.0, 400.0, 584.0, 333.0, 333.0, 333.0, 611.0, 556.0, 278.0, 333.0, 333.0, 365.0, 556.0,
    834.0, 834.0, 834.0, 611.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0, 1000.0, 722.0, 667.0,
    667.0, 667.0, 667.0, 278.0, 278.0, 278.0, 278.0, 722.0, 722.0, 778.0, 778.0, 778.0, 778.0,
    778.0, 584.0, 778.0, 722.0, 722.0, 722.0, 722.0, 667.0, 667.0, 611.0, 556.0, 556.0, 556.0,
    556.0, 556.0, 556.0, 889.0, 556.0, 556.0, 556.0, 556.0, 556.0, 278.0, 278.0, 278.0, 278.0,
    611.0, 611.0, 611.0, 611.0, 611.0, 611.0, 611.0, 584.0, 611.0, 611.0, 611.0, 611.0, 611.0,
    556.0, 611.0, 556.0,
];

const TIMES_WINANSI_WIDTHS: [f64; 224] = [
    250.0, 333.0, 408.0, 500.0, 500.0, 833.0, 778.0, 180.0, 333.0, 333.0, 500.0, 564.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    278.0, 278.0, 564.0, 564.0, 564.0, 444.0, 921.0, 722.0, 667.0, 667.0, 722.0, 611.0, 556.0,
    722.0, 722.0, 333.0, 389.0, 722.0, 611.0, 889.0, 722.0, 722.0, 556.0, 722.0, 667.0, 556.0,
    611.0, 722.0, 722.0, 944.0, 722.0, 722.0, 611.0, 333.0, 278.0, 333.0, 469.0, 500.0, 333.0,
    444.0, 500.0, 444.0, 500.0, 444.0, 333.0, 500.0, 500.0, 278.0, 278.0, 500.0, 278.0, 778.0,
    500.0, 500.0, 500.0, 500.0, 333.0, 389.0, 278.0, 500.0, 500.0, 722.0, 500.0, 500.0, 444.0,
    480.0, 200.0, 480.0, 541.0, 350.0, 500.0, 350.0, 333.0, 500.0, 444.0, 1000.0, 500.0, 500.0,
    333.0, 1000.0, 556.0, 333.0, 889.0, 350.0, 611.0, 350.0, 350.0, 333.0, 333.0, 444.0, 444.0,
    350.0, 500.0, 1000.0, 333.0, 980.0, 389.0, 333.0, 722.0, 350.0, 444.0, 722.0, 250.0, 333.0,
    500.0, 500.0, 500.0, 500.0, 200.0, 500.0, 333.0, 760.0, 276.0, 500.0, 564.0, 333.0, 760.0,
    333.0, 400.0, 564.0, 300.0, 300.0, 333.0, 500.0, 453.0, 250.0, 333.0, 300.0, 310.0, 500.0,
    750.0, 750.0, 750.0, 444.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0, 889.0, 667.0, 611.0,
    611.0, 611.0, 611.0, 333.0, 333.0, 333.0, 333.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0,
    722.0, 564.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0, 556.0, 500.0, 444.0, 444.0, 444.0,
    444.0, 444.0, 444.0, 667.0, 444.0, 444.0, 444.0, 444.0, 444.0, 278.0, 278.0, 278.0, 278.0,
    500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 564.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    500.0, 500.0, 500.0,
];

const TIMES_BOLD_WINANSI_WIDTHS: [f64; 224] = [
    250.0, 333.0, 555.0, 500.0, 500.0, 1000.0, 833.0, 278.0, 333.0, 333.0, 500.0, 570.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 570.0, 570.0, 570.0, 500.0, 930.0, 722.0, 667.0, 722.0, 722.0, 667.0, 611.0,
    778.0, 778.0, 389.0, 500.0, 778.0, 667.0, 944.0, 722.0, 778.0, 611.0, 778.0, 722.0, 556.0,
    667.0, 722.0, 722.0, 1000.0, 722.0, 722.0, 667.0, 333.0, 278.0, 333.0, 581.0, 500.0, 333.0,
    500.0, 556.0, 444.0, 556.0, 444.0, 333.0, 500.0, 556.0, 278.0, 333.0, 556.0, 278.0, 833.0,
    556.0, 500.0, 556.0, 556.0, 444.0, 389.0, 333.0, 556.0, 500.0, 722.0, 500.0, 500.0, 444.0,
    394.0, 220.0, 394.0, 520.0, 350.0, 500.0, 350.0, 333.0, 500.0, 500.0, 1000.0, 500.0, 500.0,
    333.0, 1000.0, 556.0, 333.0, 1000.0, 350.0, 667.0, 350.0, 350.0, 333.0, 333.0, 500.0, 500.0,
    350.0, 500.0, 1000.0, 333.0, 1000.0, 389.0, 333.0, 722.0, 350.0, 444.0, 722.0, 250.0, 333.0,
    500.0, 500.0, 500.0, 500.0, 220.0, 500.0, 333.0, 747.0, 300.0, 500.0, 570.0, 333.0, 747.0,
    333.0, 400.0, 570.0, 300.0, 300.0, 333.0, 556.0, 540.0, 250.0, 333.0, 300.0, 330.0, 500.0,
    750.0, 750.0, 750.0, 500.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0, 1000.0, 722.0, 667.0,
    667.0, 667.0, 667.0, 389.0, 389.0, 389.0, 389.0, 722.0, 722.0, 778.0, 778.0, 778.0, 778.0,
    778.0, 570.0, 778.0, 722.0, 722.0, 722.0, 722.0, 722.0, 611.0, 556.0, 500.0, 500.0, 500.0,
    500.0, 500.0, 500.0, 722.0, 444.0, 444.0, 444.0, 444.0, 444.0, 278.0, 278.0, 278.0, 278.0,
    500.0, 556.0, 500.0, 500.0, 500.0, 500.0, 500.0, 570.0, 500.0, 556.0, 556.0, 556.0, 556.0,
    500.0, 556.0, 500.0,
];

const TIMES_ITALIC_WINANSI_WIDTHS: [f64; 224] = [
    250.0, 333.0, 420.0, 500.0, 500.0, 833.0, 778.0, 214.0, 333.0, 333.0, 500.0, 675.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 675.0, 675.0, 675.0, 500.0, 920.0, 611.0, 611.0, 667.0, 722.0, 611.0, 611.0,
    722.0, 722.0, 333.0, 444.0, 667.0, 556.0, 833.0, 667.0, 722.0, 611.0, 722.0, 611.0, 500.0,
    556.0, 722.0, 611.0, 833.0, 611.0, 556.0, 556.0, 389.0, 278.0, 389.0, 422.0, 500.0, 333.0,
    500.0, 500.0, 444.0, 500.0, 444.0, 278.0, 500.0, 500.0, 278.0, 278.0, 444.0, 278.0, 722.0,
    500.0, 500.0, 500.0, 500.0, 389.0, 389.0, 278.0, 500.0, 444.0, 667.0, 444.0, 444.0, 389.0,
    400.0, 275.0, 400.0, 541.0, 350.0, 500.0, 350.0, 333.0, 500.0, 556.0, 889.0, 500.0, 500.0,
    333.0, 1000.0, 500.0, 333.0, 944.0, 350.0, 556.0, 350.0, 350.0, 333.0, 333.0, 556.0, 556.0,
    350.0, 500.0, 889.0, 333.0, 980.0, 389.0, 333.0, 667.0, 350.0, 389.0, 556.0, 250.0, 389.0,
    500.0, 500.0, 500.0, 500.0, 275.0, 500.0, 333.0, 760.0, 276.0, 500.0, 675.0, 333.0, 760.0,
    333.0, 400.0, 675.0, 300.0, 300.0, 333.0, 500.0, 523.0, 250.0, 333.0, 300.0, 310.0, 500.0,
    750.0, 750.0, 750.0, 500.0, 611.0, 611.0, 611.0, 611.0, 611.0, 611.0, 889.0, 667.0, 611.0,
    611.0, 611.0, 611.0, 333.0, 333.0, 333.0, 333.0, 722.0, 667.0, 722.0, 722.0, 722.0, 722.0,
    722.0, 675.0, 722.0, 722.0, 722.0, 722.0, 722.0, 556.0, 611.0, 500.0, 500.0, 500.0, 500.0,
    500.0, 500.0, 500.0, 667.0, 444.0, 444.0, 444.0, 444.0, 444.0, 278.0, 278.0, 278.0, 278.0,
    500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 675.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    444.0, 500.0, 444.0,
];

const TIMES_BOLD_ITALIC_WINANSI_WIDTHS: [f64; 224] = [
    250.0, 389.0, 555.0, 500.0, 500.0, 833.0, 778.0, 278.0, 333.0, 333.0, 500.0, 570.0, 250.0,
    333.0, 250.0, 278.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0, 500.0,
    333.0, 333.0, 570.0, 570.0, 570.0, 500.0, 832.0, 667.0, 667.0, 667.0, 722.0, 667.0, 667.0,
    722.0, 778.0, 389.0, 500.0, 667.0, 611.0, 889.0, 722.0, 722.0, 611.0, 722.0, 667.0, 556.0,
    611.0, 722.0, 667.0, 889.0, 667.0, 611.0, 611.0, 333.0, 278.0, 333.0, 570.0, 500.0, 333.0,
    500.0, 500.0, 444.0, 500.0, 444.0, 333.0, 500.0, 556.0, 278.0, 278.0, 500.0, 278.0, 778.0,
    556.0, 500.0, 500.0, 500.0, 389.0, 389.0, 278.0, 556.0, 444.0, 667.0, 500.0, 444.0, 389.0,
    348.0, 220.0, 348.0, 570.0, 350.0, 500.0, 350.0, 333.0, 500.0, 500.0, 1000.0, 500.0, 500.0,
    333.0, 1000.0, 556.0, 333.0, 944.0, 350.0, 611.0, 350.0, 350.0, 333.0, 333.0, 500.0, 500.0,
    350.0, 500.0, 1000.0, 333.0, 1000.0, 389.0, 333.0, 722.0, 350.0, 389.0, 611.0, 250.0, 389.0,
    500.0, 500.0, 500.0, 500.0, 220.0, 500.0, 333.0, 747.0, 266.0, 500.0, 606.0, 333.0, 747.0,
    333.0, 400.0, 570.0, 300.0, 300.0, 333.0, 576.0, 500.0, 250.0, 333.0, 300.0, 300.0, 500.0,
    750.0, 750.0, 750.0, 500.0, 667.0, 667.0, 667.0, 667.0, 667.0, 667.0, 944.0, 667.0, 667.0,
    667.0, 667.0, 667.0, 389.0, 389.0, 389.0, 389.0, 722.0, 722.0, 722.0, 722.0, 722.0, 722.0,
    722.0, 570.0, 722.0, 722.0, 722.0, 722.0, 722.0, 611.0, 611.0, 500.0, 500.0, 500.0, 500.0,
    500.0, 500.0, 500.0, 722.0, 444.0, 444.0, 444.0, 444.0, 444.0, 278.0, 278.0, 278.0, 278.0,
    500.0, 556.0, 500.0, 500.0, 500.0, 500.0, 500.0, 570.0, 500.0, 556.0, 556.0, 556.0, 556.0,
    444.0, 500.0, 444.0,
];

fn uses_win_ansi(doc: &Document, dict: &Dictionary) -> bool {
    let Ok(mut encoding) = dict.get(b"Encoding") else {
        return false;
    };
    if let Object::Reference(id) = encoding {
        let Ok(object) = doc.get_object(*id) else {
            return false;
        };
        encoding = object;
    }
    match encoding {
        Object::Name(name) => name == b"WinAnsiEncoding",
        Object::Dictionary(dict) => dict
            .get(b"BaseEncoding")
            .and_then(Object::as_name)
            .is_ok_and(|name| name == b"WinAnsiEncoding"),
        _ => false,
    }
}

/// True for the standard-14 families and their common aliases.  These fonts
/// have specification-defined metrics, and pdf.js builds its default metrics
/// from those names; a substitute program must not replace the advances.
fn is_standard_base_name(base_name: &str) -> bool {
    is_base14_width_name(base_name)
        // pdf.js's nonStdFontMap aliases that resolve to a standard font
        // (standard_fonts.js getNonStdFontMap): the standard-glyph-map
        // fallback covers them too (fonts.js:1292-1298,
        // isMappedToStandardFont) — issue15443's non-embedded Calibri
        // Identity-H extracts accented Latin through the same map.
        || {
            let name = base_name
                .split_once('+')
                .map_or(base_name, |(_, rest)| rest)
                .to_ascii_lowercase();
            let name = name.replace([' ', ',', '-', '_'], "");
            [
                "calibri",
                "centurygothic",
                "gillsansmt",
                "impact",
                "itcsymbol",
                "lucidaconsole",
                "lucidasans",
                "nuptialscript",
                "segoeuisymbol",
                "trebuchetms",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        }
}

/// The base-14 width predicate: names whose widths pdf.js takes from the
/// standard-font metrics rather than a substituted face's per-character
/// advances.  Calibri and the other nonStdFontMap aliases keep the
/// substituted face's fractional advances (issue15443's Calibri-Italic has
/// no /Widths; its per-character advances feed spacing).
fn is_base14_width_name(base_name: &str) -> bool {
    let name = base_name
        .split_once('+')
        .map_or(base_name, |(_, rest)| rest)
        .to_ascii_lowercase();
    let name = name.replace([' ', ',', '-', '_'], "");
    name.starts_with("helvetica")
        || name.starts_with("arial")
        || name.starts_with("times")
        || name.starts_with("courier")
        || name.starts_with("symbol")
        || name.starts_with("zapfdingbats")
}

fn standard_width(base_name: &str, code: u32, win_ansi: bool) -> f64 {
    let name = base_name.to_ascii_lowercase();
    let courier = name.contains("courier") || name.contains("mono");
    let times = name.contains("times") || name.contains("serif") || name.contains("roman");
    let bold = name.contains("bold") || name.contains("black") || name.contains("heavy");
    let italic = name.contains("italic") || name.contains("oblique");
    let space = if courier {
        600.0
    } else if times {
        250.0
    } else {
        278.0
    };

    if win_ansi {
        if courier {
            return 600.0;
        }
        if !(32..=255).contains(&code) {
            return space;
        }
        let table: &[f64; 224] = if times {
            match (bold, italic) {
                (true, true) => &TIMES_BOLD_ITALIC_WINANSI_WIDTHS,
                (true, false) => &TIMES_BOLD_WINANSI_WIDTHS,
                (false, true) => &TIMES_ITALIC_WINANSI_WIDTHS,
                (false, false) => &TIMES_WINANSI_WIDTHS,
            }
        } else if bold {
            &HELVETICA_BOLD_WINANSI_WIDTHS
        } else {
            &HELVETICA_WINANSI_WIDTHS
        };
        return table[(code - 32) as usize];
    }

    let ascii: &[f64; 95] = if courier {
        // Every Courier variant has the same 600-unit advance.
        return 600.0;
    } else if times {
        match (bold, italic) {
            (true, true) => &TIMES_BOLD_ITALIC_WIDTHS,
            (true, false) => &TIMES_BOLD_WIDTHS,
            (false, true) => &TIMES_ITALIC_WIDTHS,
            (false, false) => &TIMES_WIDTHS,
        }
    } else if bold {
        &HELVETICA_BOLD_WIDTHS
    } else {
        &HELVETICA_WIDTHS
    };
    let high: &[f64; 95] = if times {
        match (bold, italic) {
            (true, true) => &TIMES_BOLD_ITALIC_HIGH_WIDTHS,
            (true, false) => &TIMES_BOLD_HIGH_WIDTHS,
            (false, true) => &TIMES_ITALIC_HIGH_WIDTHS,
            (false, false) => &TIMES_HIGH_WIDTHS,
        }
    } else if bold {
        &HELVETICA_BOLD_HIGH_WIDTHS
    } else {
        &HELVETICA_HIGH_WIDTHS
    };

    if (161..=255).contains(&code) {
        return high[(code - 161) as usize];
    }
    // Positions that StandardEncoding leaves undefined are rendered by
    // pdfium with the font's space advance, not a zero-width .notdef.
    // This matters for control bytes that occur in wild PDFs.
    if !(32..=126).contains(&code) {
        return space;
    }
    ascii[(code - 32) as usize]
}

fn parse_cid_widths(doc: &Document, widths: &[Object]) -> BTreeMap<u32, f64> {
    let mut map = BTreeMap::new();
    let mut index = 0;
    while index + 1 < widths.len() {
        let Some(first) = numeric(doc, &widths[index]) else {
            break;
        };
        let first = first as u32;
        let Ok(next) = doc
            .dereference(&widths[index + 1])
            .map(|(_, object)| object)
        else {
            break;
        };
        if let Ok(list) = next.as_array() {
            for (offset, width) in list.iter().enumerate() {
                if let Some(width) = numeric(doc, width) {
                    map.insert(first + offset as u32, width.trunc());
                }
            }
            index += 2;
        } else if index + 2 < widths.len() {
            let Some(last) = numeric(doc, &widths[index + 1]) else {
                break;
            };
            let Some(width) = numeric(doc, &widths[index + 2]) else {
                break;
            };
            for cid in first..=(last as u32) {
                map.insert(cid, width.trunc());
            }
            index += 3;
        } else {
            break;
        }
    }
    map
}

fn parse_vertical_widths(doc: &Document, widths: &[Object]) -> BTreeMap<u32, (f64, f64, f64)> {
    let mut map = BTreeMap::new();
    let mut index = 0;
    while index + 1 < widths.len() {
        let Some(first) = numeric(doc, &widths[index]) else {
            break;
        };
        let first = first as u32;
        let Ok(next) = doc
            .dereference(&widths[index + 1])
            .map(|(_, object)| object)
        else {
            break;
        };
        if let Ok(list) = next.as_array() {
            for (offset, chunk) in list.chunks(3).enumerate() {
                if chunk.len() != 3 {
                    break;
                }
                let values = [
                    numeric(doc, &chunk[0]),
                    numeric(doc, &chunk[1]),
                    numeric(doc, &chunk[2]),
                ];
                if let [Some(w1), Some(v1x), Some(v1y)] = values {
                    map.insert(first + offset as u32, (w1, v1x, v1y));
                }
            }
            index += 2;
        } else if index + 4 < widths.len() {
            let Some(last) = numeric(doc, &widths[index + 1]) else {
                break;
            };
            let Some(w1) = numeric(doc, &widths[index + 2]) else {
                break;
            };
            let Some(v1x) = numeric(doc, &widths[index + 3]) else {
                break;
            };
            let Some(v1y) = numeric(doc, &widths[index + 4]) else {
                break;
            };
            for cid in first..=(last as u32) {
                map.insert(cid, (w1, v1x, v1y));
            }
            index += 5;
        } else {
            break;
        }
    }
    map
}

fn numeric(doc: &Document, object: &Object) -> Option<f64> {
    doc.dereference(object)
        .ok()
        .and_then(|(_, object)| object.as_float().ok())
        .map(f64::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    /// Counts outline segments without needing a rendering surface.
    #[derive(Default)]
    struct CountingPen {
        segments: usize,
    }

    impl skrifa::outline::OutlinePen for CountingPen {
        fn move_to(&mut self, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn line_to(&mut self, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn quad_to(&mut self, _cx: f32, _cy: f32, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn curve_to(&mut self, _cx0: f32, _cy0: f32, _cx1: f32, _cy1: f32, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn close(&mut self) {}
    }

    #[test]
    fn vertical_origin_uses_half_width_and_dw2_origin() {
        let mut font = Font {
            vertical: true,
            composite: true,
            default_width: 1000.0,
            ..Font::default()
        };
        font.cid_widths.insert(7, 600.0);
        // No /W2 entry: half the horizontal width, DW2[0] default 880.
        assert_eq!(font.vertical_origin(5), (500.0, 880.0));
        assert_eq!(font.vertical_origin(7), (300.0, 880.0));
        font.default_vertical_origin_y = 900.0;
        assert_eq!(font.vertical_origin(7), (300.0, 900.0));
        // A /W2 entry supplies both origin components.
        font.vertical_widths.insert(7, (-1000.0, 250.0, 750.0));
        assert_eq!(font.vertical_origin(7), (250.0, 750.0));
    }

    #[derive(Default)]
    struct RecordingPen {
        points: Vec<(f32, f32)>,
        segments: usize,
    }

    impl skrifa::outline::OutlinePen for RecordingPen {
        fn move_to(&mut self, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn line_to(&mut self, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn quad_to(&mut self, _cx: f32, _cy: f32, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn curve_to(&mut self, _cx0: f32, _cy0: f32, _cx1: f32, _cy1: f32, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn close(&mut self) {}
    }

    #[cfg(feature = "freetype-hinting")]
    #[test]
    fn tricky_font_outline_uses_freetype_hinting() {
        // Same 4.9 KB Liberation Sans subset twice, only the family name
        // differs: "cpop Test" is in FreeType's hard-coded TRICKY list, the
        // other is not.  The TRICKY face must take the FreeType hinted
        // outline; the ordinary face keeps skrifa's unhinted one.
        let tricky = include_bytes!("../../torcular-freetype/tests/data/tricky.ttf");
        let plain = include_bytes!("../../torcular-freetype/tests/data/nontricky.ttf");
        let font = |data: &[u8]| Font {
            font_data: Some(Arc::new(data.to_vec())),
            code_len: 1,
            ..Font::default()
        };
        let mut tricky_pen = RecordingPen::default();
        assert!(font(tricky).outline_to(65, 1, 100.0, &mut tricky_pen));
        let mut plain_pen = RecordingPen::default();
        assert!(font(plain).outline_to(65, 1, 100.0, &mut plain_pen));
        assert!(!tricky_pen.points.is_empty());
        assert_ne!(
            tricky_pen.points, plain_pen.points,
            "the TRICKY face must not use the same unhinted outline"
        );

        let gid = torcular_freetype::glyph_index(tricky, 0, 'A').expect("glyph index");
        let events = torcular_freetype::glyph_outline_events(tricky, gid, 100.0, true)
            .expect("FreeType hinted outline");
        let first = events
            .iter()
            .find_map(|event| match event {
                torcular_freetype::OutlineEvent::MoveTo(x, y) => Some((*x as f32, *y as f32)),
                _ => None,
            })
            .expect("move_to");
        let point = tricky_pen.points[0];
        assert!(
            (point.0 - first.0).abs() < 0.01 && (point.1 - first.1).abs() < 0.01,
            "outline {point:?} != FreeType hinted {first:?}"
        );
    }

    #[test]
    fn cff_endchar_seac_draws_base_and_accent_at_its_offset() {
        // Type 2 charstrings: base "A" is a triangle, accent "acute" a small
        // triangle, and "Aacute" is the four-argument endchar seac.
        let base = vec![139, 139, 21, 239, 139, 5, 139, 239, 5, 39, 39, 5, 14];
        let accent = vec![139, 139, 21, 159, 139, 5, 139, 159, 5, 14];
        // adx=100, ady=200, bchar='A' (65), achar=194 (StandardEncoding acute).
        let composite = vec![239, 28, 0, 200, 204, 28, 0, 194, 14];
        let cff = CffFont {
            name: "SeacTest".to_string(),
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            font_bbox: [0.0, 0.0, 1.0, 1.0],
            char_strings: vec![Vec::new(), base, accent, composite],
            charset: vec![
                ".notdef".to_string(),
                "A".to_string(),
                "acute".to_string(),
                "Aacute".to_string(),
            ],
            encoding: vec![0; 256],
            default_width_x: 0.0,
            nominal_width_x: 0.0,
            local_subrs: Vec::new(),
            global_subrs: Vec::new(),
            is_cid: false,
            fd_array: Vec::new(),
            fd_select: Vec::new(),
            ros: None,
            cid_to_gid: Vec::new(),
        };
        let font = Font {
            parsed_cff: Some(Arc::new(cff)),
            ..Font::default()
        };
        let cff = font.parsed_cff.as_ref().unwrap();
        let mut pen = RecordingPen::default();
        assert!(font.cff_outline_to(cff, 3, 1000.0, &mut pen));
        assert_eq!(pen.segments, 7);
        assert!(pen.points.contains(&(100.0, 200.0)));
    }

    #[test]
    fn type1_seac_composes_base_and_accent() {
        // Plain (lenIV -1) Type 1 charstrings: "A" and "acute" triangles, and
        // "Aacute" with `0 100 200 65 194 seac`.
        let base = vec![
            139, 239, 13, 139, 139, 21, 239, 139, 5, 139, 239, 5, 39, 39, 5, 14,
        ];
        let accent = vec![139, 239, 13, 139, 139, 21, 159, 139, 5, 139, 159, 5, 14];
        let composite = vec![139, 239, 247, 92, 204, 247, 86, 12, 6];
        let mut encoding = vec![String::new(); 256];
        encoding[0] = "Aacute".to_string();
        let type1 = stet_fonts::type1_parser::Type1Font {
            font_name: "SeacTest".to_string(),
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            font_bbox: [0.0, 0.0, 1.0, 1.0],
            paint_type: 0,
            encoding,
            charstrings: [
                ("A".to_string(), base),
                ("acute".to_string(), accent),
                ("Aacute".to_string(), composite),
            ]
            .into_iter()
            .collect(),
            subrs: Vec::new(),
            len_iv: usize::MAX,
            weight_vector: None,
        };
        let font = Font {
            parsed_type1: Some(Arc::new(type1)),
            ..Font::default()
        };
        let mut pen = RecordingPen::default();
        assert!(font.stet_outline_to(0, 1000.0, &mut pen));
        assert_eq!(pen.segments, 7);
        assert!(pen.points.contains(&(100.0, 200.0)));
    }

    #[test]
    fn symbolic_truetype_uses_windows_symbol_cmap_and_first_char_fallback() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../data/fonts/SymbolCmapTest.ttf").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "SymbolCmapTest",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            "FontFile2" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "SymbolCmapTest",
            "FirstChar" => 33,
            "LastChar" => 33,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // The fixture's only (3,0) entry is 0xF021 -> "exclam".
        let mut pen = CountingPen::default();
        assert!(font.outline_to(0x21, 1, 100.0, &mut pen));
        assert!(pen.segments > 0);
        // No cmap: glyph id = code - FirstChar + 3.
        assert_eq!(first_char_glyph(33, 33), 3);
        assert_eq!(first_char_glyph(33, 34), 4);
        assert_eq!(first_char_glyph(33, 32), 0);
    }

    /// A Type 1 font whose outlines are a bare CFF (/FontFile3 /Type1C) has no
    /// sfnt tables, so skrifa cannot open it and the glyph used to fall back
    /// to an outline.  pdfium rasterises such a face with FreeType, unhinted,
    /// and applies its text gamma; drawing the outline instead left every stem
    /// about 1.5% lighter (3bigpreview 0.0132 -> 0.0054 once routed).  The
    /// bundled FoxitSans CFF is the fixture.
    #[test]
    fn a_type1c_face_is_rasterised_through_freetype() {
        let mut doc = Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../data/fonts/FoxitSans.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "FoxitSans",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile3" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "FoxitSans",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(
            font.cff_glyph_index(65, 1).is_some(),
            "the CFF charset must resolve the code for A"
        );
        let face = font
            .render_face(65, 1)
            .expect("a Type1C face must reach the bitmap path");
        assert!(!face.3, "a CFF face loads unhinted");
    }

    /// A bare Type 1 program (/FontFile) with no /Encoding has no name from
    /// the PDF side, so the bitmap path has to take the program's built-in
    /// encoding - which is what pdfium does (cpdf_type1font.cpp) and what our
    /// outline path already used.  example_065 is the page that exposed the
    /// gap: 313 glyphs of outline text, 0.0072 -> 0.0003 once routed.
    #[test]
    fn a_bare_type1_face_without_differences_uses_its_builtin_names() {
        let mut doc = Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../data/fonts/FoxitSansMM.t1").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "FoxitSansMM",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "FoxitSansMM",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.simple_glyph_names.iter().all(|name| name.is_empty()));
        let face = font
            .render_face(65, 1)
            .expect("a bare Type 1 face must reach the bitmap path");
        assert!(!face.3, "a Type 1 face loads unhinted");
    }

    #[test]
    fn missing_widths_use_face_advance_and_missing_width() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../data/fonts/LiberationSans-Regular.ttf").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "EmbeddedNoWidths",
            "Flags" => 32,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "MissingWidth" => 500,
            "FontFile2" => file_id,
        });
        let no_widths = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "EmbeddedNoWidths",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let empty_widths = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "EmbeddedNoWidths",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => Vec::<Object>::new(),
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let load = |id| {
            let dict = doc
                .get_object(id)
                .and_then(Object::as_dict)
                .unwrap()
                .clone();
            Font::from_dict(&doc, &dict)
        };
        let no_widths = load(no_widths);
        // Liberation Sans "A": 1366/2048 em, in 1/1000 units.
        assert!((no_widths.width(65) - 667.0).abs() < 0.01);
        // An empty /Widths array is not a licence for standard-14 metrics.
        let empty_widths = load(empty_widths);
        assert_eq!(empty_widths.width(65), 500.0);
    }

    #[test]
    fn embedded_cid_truetype_with_predefined_cmap_uses_face_charmap() {
        let data = include_bytes!("../data/fonts/LiberationSans-Regular.ttf");
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(dictionary! {}, data.to_vec()));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "EmbeddedCID",
            "Flags" => 32,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile2" => file_id,
        });
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "EmbeddedCID",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Japan1".to_vec()),
                "Supplement" => 6,
            },
            "FontDescriptor" => descriptor_id,
        });
        let mut make_font = |encoding: &[u8]| {
            let font_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => Object::Name(encoding.to_vec().into()),
                "DescendantFonts" => vec![Object::Reference(descendant_id)],
            });
            let dict = doc
                .get_object(font_id)
                .and_then(Object::as_dict)
                .unwrap()
                .clone();
            Font::from_dict(&doc, &dict)
        };
        let font_ref = FontRef::new(data).unwrap();
        let expected = font_ref
            .charmap()
            .map('A')
            .expect("Liberation Sans maps A")
            .to_u32();
        let predefined = make_font(b"UniJIS-UTF16-H");
        assert_eq!(predefined.glyph_id(&font_ref, 0x41, 2), Some(expected));
        let identity = make_font(b"Identity-H");
        assert_eq!(identity.glyph_id(&font_ref, 0x41, 2), Some(0x41));
    }

    #[test]
    fn chinese_truetype_without_program_becomes_gbk_cid_font() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        // GBK-encoded "宋体" (Song typeface).
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => Object::Name(vec![0xCB, 0xCE, 0xCC, 0xE5].into()),
            "FirstChar" => 0,
            "LastChar" => 255,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.composite);
        assert!(font.gb2312);
        assert_eq!(font.base_name.as_ref(), "SimSun");
        assert_eq!(font.width(0x20), 500.0);
        assert_eq!(font.width(0x41), 500.0);
        assert_eq!(font.width(0x1f), 0.0);
        // GBK 0xBABA is 汉; GB1 supplies the Unicode value.
        assert_eq!(font.decode(0xbaba, 2), "汉");
        assert_eq!(font.code_chunks(&[0xba, 0xba]).len(), 1);
    }

    #[test]
    fn standard_font_cid_base_table_survives_partial_to_unicode() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000><ffff>
endcodespacerange
1 beginbfchar
<0001><0041>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Arial",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Arial",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.standard_font_cid);
        // ToUnicode overrides code 1; code 2 keeps the standard-font table.
        assert_eq!(font.decode(1, 2), "A");
        let base = unicode_for_cid(2, false, false).expect("standard-font CID 2");
        assert_eq!(font.decode(2, 2), base.to_string());
    }

    /// A subset Identity-H font whose ToUnicode maps the math glyphs but has
    /// no destination for U+0020 — CambriaMath subsets omit the space glyph,
    /// so the source line's word spaces have no code at all.  Falling
    /// through to the codepoint-as-code identity branch emitted 0x0020,
    /// which this map extracts as '=', plus UTF-16 surrogates for the
    /// non-BMP math letters, which extract as U+FFFD: 16 verbatim lines on
    /// TUD_thesis came back as gibberish.
    fn math_subset_font() -> Font {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0000><ffff>
endcodespacerange
3 beginbfchar
<0D4E><D835DC3C>
<0D6B><D835DC5A>
<12C6><003D>
endbfchar
2 beginbfchar
<0020><003D>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "LKUKNY+CambriaMath",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "LKUKNY+CambriaMath",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        Font::from_dict(&doc, &dict)
    }

    #[test]
    fn incomplete_to_unicode_does_not_fall_back_to_codepoint_codes() {
        let font = math_subset_font();
        assert!(font.composite && font.identity_encoding);
        // The mapped characters still encode through the reverse map.
        assert_eq!(font.encode_text("𝐼"), Some(vec![0x0D, 0x4E]));
        assert_eq!(font.encode_text("𝑚"), Some(vec![0x0D, 0x6B]));
        // Code 0x0020 extracts as '=' through this very map; emitting the
        // space codepoint would paint '=' into the clone.
        assert_eq!(font.decode(0x0020, 2), "=");
        assert_eq!(font.encode_text(" = "), None);
        // A code without a ToUnicode entry extracts as its own value
        // (pdfium identity semantics), so ',' has the exact code 0x002C —
        // the same code the source page painted for it.
        assert_eq!(font.encode_text(","), Some(vec![0x00, 0x2C]));
        // A character beyond the two-byte code space has no identity code
        // and no mapping: the line stays unencodable.
        assert_eq!(font.encode_text("\u{1D465}"), None);
    }

    #[test]
    fn encode_text_pieces_turns_unmapped_whitespace_into_advances() {
        let font = math_subset_font();
        assert_eq!(
            font.encode_text_pieces(" = "),
            Some(vec![
                TextPiece::Gap(250.0),
                TextPiece::Codes(vec![0x12, 0xC6]),
                TextPiece::Gap(250.0),
            ])
        );
        assert_eq!(
            font.encode_text_pieces("𝐼 𝑚"),
            Some(vec![
                TextPiece::Codes(vec![0x0D, 0x4E]),
                TextPiece::Gap(250.0),
                TextPiece::Codes(vec![0x0D, 0x6B]),
            ])
        );
        // A line with a character the font cannot represent still fails
        // whole (the writer then falls back to the substitute font).
        assert_eq!(font.encode_text_pieces("𝐼\u{1D465}"), None);
    }

    #[test]
    fn identity_font_without_to_unicode_keeps_codepoint_codes() {
        // pdfium extracts an Identity-H font's CID as a UTF-16 code unit
        // when no ToUnicode exists; the identity encoding is the only
        // sensible mapping and must survive the incomplete-map guard.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Arial",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Arial",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.encode_text("A"), Some(vec![0x00, 0x41]));
    }

    #[test]
    fn substitute_glyph_spacing_matches_declared_width() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "LiberationSans",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![500.into()],
            "Encoding" => "WinAnsiEncoding",
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict_with_search(&doc, &dict, &FontSearch::bundled());
        assert!(font.substitute.is_some(), "bundled Liberation Sans");
        // Liberation Sans "A" is 667; the PDF declares 500, so x scales by
        // 500/667 (pdfium cpdf_font.cpp:460-475).
        let (dx, scale) = font.spacing_adjust(65, Some(667.0), 1000.0).unwrap();
        assert_eq!(dx, 0.0);
        assert!((scale - 500.0 / 667.0).abs() < 1e-9);

        let nominal = {
            let substitute = font.substitute.as_ref().unwrap();
            let font_ref = substitute.font_ref().unwrap();
            let gid = font.glyph_id(&font_ref, 65, 1).unwrap();
            let glyph = font_ref
                .outline_glyphs()
                .get(skrifa::GlyphId::new(gid))
                .unwrap();
            let mut pen = RecordingPen::default();
            glyph
                .draw(
                    DrawSettings::unhinted(Size::new(1000.0), LocationRef::default()),
                    &mut pen,
                )
                .unwrap();
            pen.points
        };
        let mut painted = RecordingPen::default();
        assert!(font.outline_to(65, 1, 1000.0, &mut painted));
        assert_eq!(painted.points.len(), nominal.len());
        for ((x, y), (nx, ny)) in painted.points.iter().zip(&nominal) {
            assert!((x - nx * scale as f32).abs() < 0.01, "{x} vs {nx}");
            assert!((y - ny).abs() < 0.01);
        }

        // A declared width wider than the face shifts the origin by half the
        // excess instead of scaling: (500 - 400) * 1000 / 2000.
        let (dx, scale) = font.spacing_adjust(65, Some(400.0), 1000.0).unwrap();
        assert_eq!(dx, 50.0);
        assert_eq!(scale, 1.0);
    }

    #[test]
    fn sfnt_cid_keyed_cff_maps_cid_through_charset() {
        let data = include_bytes!("../data/fonts/NotoSansSC-CID.subset.otf");
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "OpenType" },
            data.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "NotoSansSC",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile3" => file_id,
        });
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType0",
            "BaseFont" => "NotoSansSC",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "FontDescriptor" => descriptor_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "NotoSansSC",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let cff = font.parsed_cff.as_ref().expect("CID-keyed CFF table");
        assert!(cff.is_cid);
        assert_eq!(cff.cid_to_gid.get(1391), Some(&2));
        let font_ref = FontRef::new(data).unwrap();
        assert_eq!(font.glyph_id(&font_ref, 1391, 2), Some(2));
        let mut pen = CountingPen::default();
        assert!(font.outline_to(1391, 2, 100.0, &mut pen));
        assert!(pen.segments > 0);
    }

    #[test]
    fn truetype_cmap_mask_and_post_name_fallback() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let symbol_data = include_bytes!("../data/fonts/SymbolCmapTest.ttf");
        let symbol_file = doc.add_object(Stream::new(dictionary! {}, symbol_data.to_vec()));
        let symbol_desc = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "SymbolCmapTest",
            "Flags" => 32,
            "FontFile2" => symbol_file,
        });
        let symbol_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "SymbolCmapTest",
            "FirstChar" => 33,
            "LastChar" => 33,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => symbol_desc,
        });
        let symbol_dict = doc
            .get_object(symbol_font)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let symbol = Font::from_dict(&doc, &symbol_dict);
        let symbol_ref = FontRef::new(symbol_data).unwrap();
        // 33 -> 0xF021 in the (3,0) table.
        assert_eq!(symbol.glyph_id(&symbol_ref, 0x21, 1), Some(1));

        let post_data = include_bytes!("../data/fonts/PostNameTest.ttf");
        let post_file = doc.add_object(Stream::new(dictionary! {}, post_data.to_vec()));
        let post_desc = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "PostNameTest",
            "Flags" => 32,
            "FontFile2" => post_file,
        });
        let encoding = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![65.into(), "A".into()],
        });
        let post_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "PostNameTest",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "Encoding" => encoding,
            "FontDescriptor" => post_desc,
        });
        let post_dict = doc
            .get_object(post_font)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let post = Font::from_dict(&doc, &post_dict);
        let post_ref = FontRef::new(post_data).unwrap();
        // The cmap only maps 'B', so the /Differences name "A" resolves
        // through the post table.
        assert_eq!(post.glyph_id(&post_ref, 65, 1), Some(1));
    }

    #[test]
    fn type3_width_falls_back_to_charproc_d0_and_font_bbox() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let a = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 100 100 re f".to_vec(),
        ));
        let b = doc.add_object(Stream::new(
            dictionary! {},
            b"600 0 0 0 200 200 d1 0 0 200 200 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => a, "B" => b },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            // A's /Widths entry is zero, so its d0 width wins; B is outside
            // the array and resolves through StandardEncoding's "B".
            "Widths" => vec![0.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.width(65), 500.0);
        assert_eq!(font.width(66), 600.0);
        assert!((font.bbox[0] - 0.0).abs() < 1e-6);
        assert!((font.bbox[1] - 0.0).abs() < 1e-6);
        assert!((font.bbox[2] - 1.0).abs() < 1e-6);
        assert!((font.bbox[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn type3_band_uses_the_charproc_outline() {
        // pdfium CPDF_Type3Font::GetCharBBox returns the CharProc's bbox, not
        // the font dictionary /FontBBox.  A 100x40 rectangle under a 0.001
        // FontMatrix is 0.1 x 0.04 em.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 100 40 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.04).abs() < 1e-6, "top={top}");
        assert!(bottom.abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn type3_band_prefers_a_valid_d1_bbox() {
        // pdfium's CPDF_Type3Char keeps the d1 bbox and transforms it by the
        // font matrix; the painted rectangle is deliberately smaller.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 10 20 200 120 d1 0 0 100 40 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.12).abs() < 1e-6, "top={top}");
        assert!((bottom - 0.02).abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn fallback_face_has_a_latin_glyph() {
        assert!(fallback_glyph_bbox('A').is_some());
    }

    #[cfg(feature = "cjk-bundled-fonts")]
    #[test]
    fn bundled_fallback_face_covers_hangul() {
        // Batang is a host face; the chain must still reach the bundled CJK
        // font, so the band does not depend on a Korean system font.
        assert!(fallback_glyph_bbox('한').is_some());
    }

    #[test]
    fn type3_band_includes_nested_type3_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let inner_glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 1000 1000 re f".to_vec(),
        ));
        let inner = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => inner_glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let outer_glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 BT /Inner 100 Tf 0 0 Td (A) Tj ET".to_vec(),
        ));
        let outer = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => outer_glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "Font" => dictionary! { "Inner" => inner },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(outer)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!(top > 0.0 && top < 0.5, "top={top}");
        assert!(bottom < 0.0 && bottom > -0.5, "bottom={bottom}");
    }

    #[test]
    fn type3_band_includes_nested_text() {
        // A CharProc that only sets text: no path, no d1.  The band must come
        // from the nested Helvetica glyph, not the 1-em /FontBBox.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 BT /F1 100 Tf 0 0 Td (A) Tj ET".to_vec(),
        ));
        let nested = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => nested },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!(top > 0.0 && top < 0.2, "top={top}");
        assert!(bottom < 0.0 && bottom > -0.1, "bottom={bottom}");
    }

    #[test]
    fn type3_band_includes_image_xobject_boxes() {
        // No d1 bbox and no path: the glyph paints a unit-square image under a
        // 100x CTM, which is 0.1 em with the 0.001 FontMatrix.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
            },
            Vec::new(),
        ));
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => image },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.1).abs() < 1e-6, "top={top}");
        assert!(bottom.abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn type3_outline_applies_each_ctm_when_the_path_is_recorded() {
        // A balanced q/Q restores the identity CTM by the end of the
        // CharProc; the rectangle must keep the 10x scale it was drawn under.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 q 10 0 0 10 0 0 cm 0 0 10 10 re f Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let mut pen = RecordingPen::default();
        assert!(font.outline_to(65, 1, 1000.0, &mut pen));
        let max_x = pen.points.iter().map(|(x, _)| *x).fold(0.0, f32::max);
        assert!((max_x - 100.0).abs() < 1e-3, "max_x={max_x}");
    }

    #[test]
    fn differences_names_drive_cff_outline_lookup() {
        // A FontFile3/Type1C (bare CFF) simple font whose PDF `/Encoding
        // /Differences` re-maps the content codes: the outline lookup must
        // resolve the code through the Differences glyph name into the CFF
        // charset.  Producers often leave the CFF's own `/Encoding` as a
        // standard encoding that does not match the subset codes at all,
        // which rendered such runs as layout boxes.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(1),
                Object::Name(b"H".to_vec().into()),
                Object::Name(b"e".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "FirstChar" => 1,
            "LastChar" => 2,
            "Widths" => vec![700.into(), 500.into()],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(font.outline_to(1, 1, 12.0, &mut pen), "code 1 -> /H");
        assert!(pen.segments > 0, "the /H outline reached the pen");
        pen.segments = 0;
        assert!(font.outline_to(2, 1, 12.0, &mut pen), "code 2 -> /e");
        assert!(pen.segments > 0, "the /e outline reached the pen");
        // A code outside the Differences map still resolves through the
        // CFF's own encoding ('a' is a standard-code glyph in FoxitSans).
        assert!(
            font.outline_to(u32::from(b'a'), 1, 12.0, &mut pen),
            "code 'a' via the CFF encoding"
        );
    }

    #[test]
    fn differences_names_survive_a_to_unicode_map() {
        // Regression: when /ToUnicode is present, /Encoding /Differences must
        // still be parsed into the glyph-name map.  The early return that
        // skipped it for text reasons also dropped outline names, so fonts
        // with both (TeX/PDFium-produced papers) rendered ligatures like
        // `fi` as .notdef (the arXiv "Unified" title bug).
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(2),
                Object::Name(b"H".to_vec().into()),
            ],
        });
        // A valid ToUnicode present alongside the Differences; the old early
        // return skipped the Differences whenever this key existed.
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
1 beginbfchar
<41><0048>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(
            font.outline_to(2, 1, 12.0, &mut pen),
            "code 2 -> /H still resolves with a ToUnicode present"
        );
        assert!(pen.segments > 0);
    }

    #[test]
    fn unknown_differences_names_leave_only_their_code_unmapped() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(65),
                Object::Name(b"A".to_vec().into()),
                Object::Name(b"definitelyNotAGlyph".to_vec().into()),
                Object::Name(b"B".to_vec().into()),
                Object::Integer(300),
                Object::Name(b"C".to_vec().into()),
                Object::Integer(68),
                Object::Name(b"D".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        assert_eq!(font.decode(65, 1), "A");
        // Code 66 has no Differences entry; the base encoding still applies.
        assert_eq!(font.decode(66, 1), "B");
        // The name after the unknown one still maps.
        assert_eq!(font.decode(67, 1), "B");
        // Out-of-range code skips its name; the next valid code resumes.
        assert_eq!(font.decode(68, 1), "D");
    }

    #[test]
    fn predefined_type0_encoding_uses_its_cid_table() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Test",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Japan1".to_vec()),
                "Supplement" => 6,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Test",
            "Encoding" => Object::Name(b"UniJIS-UTF16-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let expected = crate::cmap::predefined(b"UniJIS-UTF16-H")
            .expect("table")
            .get(&0x3042)
            .copied()
            .expect("hiragana A");
        assert_eq!(font.cid(0x3042), u32::from(expected));
        let table = crate::cmap::predefined(b"UniJIS-UTF16-H").expect("table");
        let absent = (0xe000u32..=0xf8ff)
            .find(|code| !table.contains_key(code))
            .expect("private-use code outside the table");
        assert_eq!(font.cid(absent), 0);
        assert_eq!(font.code_chunks(&[0x30, 0x42]).len(), 1);
    }

    #[test]
    fn embedded_cmap_stream_drives_code_splitting_and_cids() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
2 begincodespacerange
<00><7f>
<8000><ffff>
endcodespacerange
1 begincidchar
<41> 5
endcidchar
1 begincidrange
<8000><8002> 10
endcidrange
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
        .to_vec();
        let encoding_id = doc.add_object(Stream::new(Dictionary::default(), cmap));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Test",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                5.into(),
                Object::Array(vec![500.into()]),
                10.into(),
                Object::Array(vec![600.into(), 610.into(), 620.into()]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Test",
            "Encoding" => Object::Reference(encoding_id),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let chunks = font.code_chunks(&[0x41, 0x80, 0x01, 0x00]);
        assert_eq!(
            chunks.iter().map(|chunk| chunk.len()).collect::<Vec<_>>(),
            vec![1, 2, 1]
        );
        assert_eq!(font.cid(0x41), 5);
        assert_eq!(font.cid(0x8001), 11);
        assert_eq!(font.cid(0x99), 0);
        assert_eq!(font.width(0x41), 500.0);
        assert_eq!(font.width(0x8001), 610.0);
        assert_eq!(font.width(0x99), 1000.0);
    }

    #[test]
    fn symbol_and_dingbats_use_their_own_encodings() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let symbol_encoding = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
        });
        let symbol_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Symbol",
            "Encoding" => symbol_encoding,
        });
        let Object::Dictionary(symbol) = doc.get_object(symbol_id).unwrap() else {
            panic!("font object is a dict");
        };
        let symbol = Font::from_dict(&doc, symbol);
        // 0x41 is Alpha in the Adobe Symbol encoding, not Latin 'A'.
        assert_eq!(symbol.decode(0x41, 1), "\u{0391}");
        assert_eq!(symbol.decode(0x61, 1), "\u{03B1}");
        // Alpha's Symbol advance (722), not the Helvetica 'A' table (667).
        assert_eq!(symbol.width(0x41), 722.0);

        let dingbat_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "ZapfDingbats",
        });
        let Object::Dictionary(dingbat) = doc.get_object(dingbat_id).unwrap() else {
            panic!("font object is a dict");
        };
        let dingbat = Font::from_dict(&doc, dingbat);
        // 0x21 is a1 (U+2701) in ZapfDingbats.
        assert_eq!(dingbat.decode(0x21, 1), "\u{2701}");
    }

    #[test]
    fn truetype_simple_glyph_prefers_the_encoding_name() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let program = include_bytes!("../data/fonts/LiberationSans-Regular.ttf").to_vec();
        let file_id = doc.add_object(Stream::new(Dictionary::default(), program.clone()));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+LiberationSans",
            "FontFile2" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(65),
                Object::Name(b"A".to_vec().into()),
            ],
        });
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
1 beginbfchar
<41><0042>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "AAAAAA+LiberationSans",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let font_ref = FontRef::new(&program).unwrap();
        let by_name = font_ref.charmap().map('A').unwrap().to_u32();
        let by_text = font_ref.charmap().map('B').unwrap().to_u32();
        assert_ne!(by_name, by_text);
        assert_eq!(font.decode(65, 1), "B");
        assert_eq!(font.glyph_id(&font_ref, 65, 1), Some(by_name));
    }

    #[test]
    fn partial_to_unicode_falls_back_to_differences_text() {
        // A /ToUnicode map is authoritative only for the codes it contains.
        // Missing codes must fall back to /Encoding /Differences, not to
        // U+FFFD or a raw byte (pdfium cpdf_simplefont.cpp:123-133).
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
1 beginbfchar
<41><0048>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(0x42),
                Object::Name(b"A".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        assert_eq!(font.decode(0x41, 1), "H");
        assert_eq!(font.decode(0x42, 1), "A");
    }

    /// A subset CFF whose charset spells glyphs with plain AGL names (`A`,
    /// `percent`) and whose /Differences defines only the fi/ff ligatures has
    /// no glyph name for the ASCII codes.  The decoded character must resolve
    /// through the charset's names; otherwise the whole page falls back to
    /// layout boxes (BabelDOC's Shaker2Lancet pages).
    #[test]
    fn plain_agl_charset_names_resolve_without_differences() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(29),
                Object::Name(b"fi".to_vec().into()),
                Object::Name(b"ff".to_vec().into()),
                Object::Name(b"ffi".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(font.outline_to(u32::from(b'A'), 1, 12.0, &mut pen));
        assert!(pen.segments > 0);
    }

    #[test]
    fn unicode_charset_names_bridge_through_to_unicode() {
        // PDFlib-style subsets name charset entries `uniXXXX` while the PDF
        // /Encoding /Differences uses AGL names.  The bridge: code ->
        // ToUnicode char -> charset entry named `uniXXXX`.
        let charset = vec![
            ".notdef".to_string(),
            "uni2264".to_string(), // <=
            "uni2265".to_string(), // >=
        ];
        assert_eq!(charset_pos_by_unicode(&charset, 0x2264), Some(1));
        assert_eq!(charset_pos_by_unicode(&charset, 0x2265), Some(2));
        assert_eq!(charset_pos_by_unicode(&charset, 0x0041), None);

        // Also matches the single-`u` convention used for wider scalars.
        let charset = vec![".notdef".to_string(), "u1F600".to_string()];
        assert_eq!(charset_pos_by_unicode(&charset, 0x1F600), Some(1));
    }

    #[test]
    fn missing_math_glyphs_follow_pdfium() {
        // The bundled standard-14 faces have no math glyphs: a /Differences
        // name absent from the charset falls back to the CFF encoding and
        // then to no glyph — exactly pdfium's behaviour for the same input.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(30),
                Object::Name(b"lessequal".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(
            !font.outline_to(30, 1, 12.0, &mut pen),
            "lessequal does not exist in FoxitSans: no glyph, like pdfium"
        );
    }
}

#[cfg(test)]
mod type3_differences_tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::lopdf::Dictionary;
    use torcular_syntax::Stream;

    // pdf.js ContentStream*Type3insideType3.pdf: /Differences [97/rect/triangle]
    // — neither name is in the standard AGL, so text must keep the char-code
    // identity ("a"/"b"), not map "triangle" to U+25B3.
    #[test]
    fn type3_unknown_differences_names_keep_char_code_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let rect_id = doc.add_object(Stream::new(dictionary! {}, b"1000 0 d0".to_vec()));
        let triangle_id = doc.add_object(Stream::new(dictionary! {}, b"1000 0 d0".to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "Name" => "FType3A",
            "Widths" => vec![1000.into(), 1000.into()],
            "FontBBox" => vec![0.into(), 0.into(), 750.into(), 750.into()],
            "FontMatrix" => vec![0.01.into(), 0.0.into(), 0.0.into(), 0.01.into(), 0.0.into(), 0.0.into()],
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![97.into(), Object::Name(b"rect".to_vec().into()), Object::Name(b"triangle".to_vec().into())],
            },
            "CharProcs" => dictionary! {
                "rect" => Object::Reference(rect_id),
                "triangle" => Object::Reference(triangle_id),
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(97, 1), "a");
        assert_eq!(font.decode(98, 1), "b");
    }
}

#[cfg(test)]
mod differences_base_suppression_tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::Stream;

    #[test]
    fn differences_named_code_suppresses_base_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    97.into(),
                    Object::Name(b"LW010000".to_vec().into()),
                    Object::Name(b"LX010000".to_vec().into()),
                ],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // 97/98 are named (unmappable): char-code identity, no florin.
        assert_eq!(font.decode(97, 1), "a");
        assert_eq!(font.decode(98, 1), "b");
        // 166 stays at its base StandardEncoding text.
        assert_eq!(font.decode(166, 1), "\u{192}"); // florin, not named
                                                    // An AGL name in Differences still maps through the AGL.
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![166.into(), Object::Name(b"Thorn".to_vec().into())],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(166, 1), "\u{de}"); // Thorn
    }

    #[test]
    fn differences_notdef_code_contributes_no_printable_text() {
        // issue11403_reduced.pdf: /Differences names codes 0xC2 and 0xA0
        // /.notdef.  pdfium resolves the codes to whitespace through the
        // /Differences table (' 2. Eat a healthy diet.'); the raw-char
        // fallback printed "Â" for 0xC2.  pdf.js alone shows "´2.".
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    160.into(),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    194.into(),
                    Object::Name(b".notdef".to_vec().into()),
                ],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // Both .notdef codes resolve to whitespace, not raw Latin-1 chars.
        assert_eq!(font.decode(194, 1), " ");
        assert_eq!(font.decode(160, 1), " ");
        assert_eq!(font.decode(163, 1), " ");
        // An unnamed neighbour keeps its base text.
        assert_eq!(font.decode(97, 1), "a");
    }

    #[test]
    fn empty_to_unicode_does_not_suppress_the_default_ladder() {
        // issue1350: the embedded symbolic Arial subsets carry a shell
        // /ToUnicode CMap (`0 beginbfchar` — no entries).  pdf.js gates on
        // the map's size, so the codes fall to the symbolic default
        // (MacRoman: 0xA5 -> U+2022 bullet, 0xD5 -> U+2019); the raw
        // Latin-1 code points '¥'/'Õ' would be the presence-gated result.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
0 beginbfchar

endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "AACADT+ArialMT",
            "FirstChar" => 32,
            "LastChar" => 255,
            "Widths" => vec![500.into()],
            "FontDescriptor" => dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "AACADT+ArialMT",
                "Flags" => 4, // symbolic
                "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            },
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(0xA5, 1), "\u{2022}"); // bullet, not '¥'
        assert_eq!(font.decode(0xD5, 1), "\u{2019}"); // quoteright, not 'Õ'
                                                      // A ToUnicode that maps something still suppresses the ladder
                                                      // (issue6721: codes it omits stay at the raw char).
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
1 beginbfchar
<41><0041>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "AACADT+ArialMT",
            "FontDescriptor" => dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "AACADT+ArialMT",
                "Flags" => 4,
                "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            },
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(0xE0, 1), "\u{e0}"); // raw, not MacRoman dagger-double
    }

    #[test]
    fn type1_builtin_encoding_overlays_differences_base() {
        // issue6132: TeX cmr fonts with an /Encoding dict that names
        // /Differences but no /BaseEncoding.  The ligature slots
        // (0x0E ffi, 0x0D fl, ...) are absent from both the Differences
        // array and StandardEncoding; pdf.js's adjustType1ToUnicode fills
        // them from the font program's built-in encoding.
        let type1_program = b"%!PS-AdobeFont-1.0: TeXLigTest 001.001
/FontName /TeXLigTest def
/Encoding 256 array
0 1 255 {1 index exch /.notdef put} for
dup 13 /fl put
dup 14 /ffi put
readonly def
currentfile eexec
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
cleartomark
";
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {
                "Length1" => type1_program.len() as i64,
            },
            type1_program.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "TeXLigTest",
            "Flags" => 4,
            "FontFile" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(0),
                Object::Name(b"Gamma".to_vec().into()),
                Object::Integer(13),
                Object::Name(b"fl".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "TeXLigTest",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // Differences name still wins on its own codes.
        assert_eq!(font.decode(13, 1), "\u{fb02}"); // fl via the Differences AGL name
                                                    // 0x0E comes from the font program's built-in encoding, not
                                                    // StandardEncoding (empty) or the raw char.
        assert_eq!(font.decode(0x0E, 1), "\u{fb03}"); // ffi
                                                      // Codes the built-in encoding leaves at .notdef keep the base text.
        assert_eq!(font.decode(0x41, 1), "A"); // base StandardEncoding
    }

    #[test]
    fn type1_differences_with_base_encoding_keep_the_explicit_base() {
        // adjustType1ToUnicode only fills from the built-in encoding when
        // the /Encoding dict names no /BaseEncoding; an explicit base keeps
        // its text for codes the Differences do not name.
        let type1_program = b"%!PS-AdobeFont-1.0: TeXLigTest 001.001
/FontName /TeXLigTest def
/Encoding 256 array
0 1 255 {1 index exch /.notdef put} for
dup 14 /ffi put
readonly def
currentfile eexec
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
cleartomark
";
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {
                "Length1" => type1_program.len() as i64,
            },
            type1_program.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "TeXLigTest",
            "FontFile" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(0),
                Object::Name(b"Gamma".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "TeXLigTest",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // WinAnsi 0x0E is unmapped: the code has no character (the built-in
        // 'ffi' must not leak through an explicit base encoding), but it stays
        // an advance-only glyph for the layout's width budget.
        assert_eq!(font.decode(0x0E, 1), "");
        assert!(matches!(
            font.decode_text(0x0E, 1),
            DecodedText::Unmapped
        ));
    }

    #[test]
    fn differences_named_codes_take_the_named_advance() {
        // bug1815476.pdf: a non-embedded Times-Roman declares /Encoding
        // /Differences [... 243 /oacute ...] with no /BaseEncoding and no
        // /Widths.  The text map decodes 0xF3 as 'oacute' through the
        // Differences name, but the advance took the StandardEncoding slot
        // for the same code (osuperior, 250) where both oracles measure the
        // glyph (pdf.js AFM t.oacute = 500; pdfium resolves the code through
        // the encoding before the base-14 lookup).  The one-space-width
        // shortfall pushed the next glyph past the run-gap space threshold:
        // extraction read 'abo nada' where both read 'abonada'.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(128),
                Object::Name(b"Euro".to_vec().into()),
                Object::Integer(186),
                Object::Name(b"ordmasculine".to_vec().into()),
                Object::Integer(225),
                Object::Name(b"aacute".to_vec().into()),
                Object::Integer(243),
                Object::Name(b"oacute".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Times-Roman",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(243, 1), "\u{f3}"); // ó via the Differences name
                                                   // Width follows the glyph (oacute 500), not the StandardEncoding
                                                   // slot (osuperior 250).
        assert_eq!(font.width(243), 500.0);
        // aacute rides the same name-driven path (Times a = 444).
        assert_eq!(font.width(225), 444.0);
        // Codes the Differences do not name keep the StandardEncoding
        // advances (0xF3's high-table neighbour osuperior stays 250 for its
        // own code 242).
        assert_eq!(font.width(242), 250.0);
        // An explicit /BaseEncoding /WinAnsiEncoding keeps the plain
        // WinAnsi-code behaviour.
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(243),
                Object::Name(b"oacute".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Times-Roman",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.width(243), 500.0);
    }

    #[test]
    fn hex_only_cxx_differences_switch_the_whole_font_to_hex() {
        // issue9655_reduced.pdf: a Type3 font names every /Differences code
        // Cxx with xx the code in hex (/C20 /C2c /C41 ... /C50).  pdf.js's
        // _simpleFontToUnicode parses C/c names as decimal first, but when
        // any one of them fails decimal while parsing as hex ('C2c'), it
        // rebuilds the entire map in hex mode (evaluator.js:3917-3925
        // forceGlyphs) — so /C50 at code 0x50 decodes 'P', not decimal 50
        // '2'.  A per-name decimal-then-hex fallback cannot reproduce this:
        // 'C50' decimal-parses and would stay '2' for every pure-hex name
        // that has no hex-only sibling.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(32),
                Object::Name(b"C20".to_vec().into()),
                Object::Integer(44),
                Object::Name(b"C2c".to_vec().into()),
                Object::Integer(80),
                Object::Name(b"C50".to_vec().into()),
                Object::Integer(114),
                Object::Name(b"C72".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "BaseFont" => "AH614E13",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(80, 1), "P"); // 0x50, not decimal 50 '2'
        assert_eq!(font.decode(32, 1), " "); // 0x20, not decimal 20 control
        assert_eq!(font.decode(44, 1), ","); // 0x2c
        assert_eq!(font.decode(114, 1), "r"); // 0x72

        // Without a hex-only name the C/c names stay decimal (pdf.js only
        // retries when a name actually fails decimal): 'C80' has no sibling
        // forcing hex, so decimal 80 'P'... decodes as 'P' only because
        // decimal and hex agree at this boundary-free value; use 'C33'
        // where decimal 33 '!' differs from hex 0x33 '3'.
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(33),
                Object::Name(b"C33".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "BaseFont" => "AH614E13",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(33, 1), "!"); // decimal mode keeps 33 -> '!'
    }
}

#[cfg(test)]
mod notdef_tests {
    use super::notdef_gate;

    #[test]
    fn a_missing_glyph_marks_simple_fonts_only() {
        // ISO 32000-1 9.6.6: simple fonts paint .notdef, composite fonts do
        // not (pdfium leaves them blank); TORCULAR_NOTDEF asks for the mark in
        // both cases.
        assert!(notdef_gate(false, false));
        assert!(notdef_gate(false, true));
        assert!(!notdef_gate(true, false));
        assert!(notdef_gate(true, true));
    }

}
