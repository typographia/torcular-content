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
pub(crate) fn freetype_hinting_enabled() -> bool {
    std::env::var_os("TORCULAR_NO_FREETYPE").is_none()
}

/// Hint **all** TrueType outlines, not just FreeType's TRICKY faces.  This is
/// the old A/B switch (TORCULAR_HINTING=1); the default is to hint only faces
/// pdfium's `LoadGlyphPath` hints (cfx_face.cpp:1326-1329).
#[cfg(feature = "freetype-hinting")]
pub(crate) fn all_outline_hinting_enabled() -> bool {
    freetype_hinting_enabled()
        && std::env::var("TORCULAR_HINTING")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// TORCULAR_NOTDEF=1 extends the .notdef mark to composite (CID) fonts, which
/// the standard leaves unpainted.
pub(crate) fn notdef_for_composite_enabled() -> bool {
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

pub(crate) fn hinting_enabled() -> bool {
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
    pub(crate) lazy_cff: OnceLock<Option<Arc<CffFont>>>,
    pub(crate) lazy_type1: OnceLock<Option<Arc<Type1Font>>>,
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
            lazy_cff: OnceLock::new(),
            lazy_type1: OnceLock::new(),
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

mod cff;
mod encoding;
mod fallback;
mod glyph;
mod load;
mod metrics;
mod names;
mod outline;
mod shaping;
mod standard_widths;
mod text;
mod type3;
mod type3_path;

pub use cff::*;
pub use encoding::*;
pub use fallback::*;
pub use glyph::*;
pub use load::*;
pub use metrics::*;
pub use names::*;
pub use outline::*;
pub use shaping::*;
pub use standard_widths::*;
pub use text::*;
pub use type3::*;
pub use type3_path::*;

#[cfg(test)]
mod differences_base_suppression_tests;
#[cfg(test)]
mod notdef_tests;
#[cfg(test)]
mod shaping_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod type3_differences_tests;
