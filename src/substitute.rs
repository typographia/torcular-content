//! Substitute fonts for documents that do not embed a font program.
//!
//! A PDF may reference a font by name without embedding it.  The bytes of that
//! font are then unavailable, so glyph outlines and often the advance widths
//! have to come from somewhere else.  This module keeps a small, deterministic
//! bundled family (Liberation Sans/Serif/Mono) and can additionally scan font
//! directories for the real family named by the document.
//!
//! Search order is deliberately conservative:
//!
//! 1. an explicitly configured directory,
//! 2. an installed system font,
//! 3. the bundled Liberation family.
//!
//! Within each group the document's own family is preferred over aliases, and
//! the requested bold/italic face is preferred over a synthetic fallback.
//! The bundled fonts are metric-compatible with Arial, Times New Roman and
//! Courier New, so they also make the common `Helvetica`/`Times`/`Courier`
//! substitutions stable on machines without those commercial fonts.

use std::collections::{HashMap, HashSet};

use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use skrifa::attribute::Style;
use skrifa::instance::{LocationRef, Size};
use skrifa::string::StringId;
use skrifa::{FontRef, MetadataProvider};
use stet_fonts::cff_parser::{self, CffFont};
use stet_fonts::type2_charstring::execute_type2_charstring;
use stet_fonts::PathSegment;
use torcular_syntax::lopdf::encodings::Glyph;

/// A substitute program stored as bare CFF (the Foxit standard-14 fonts that
/// pdfium embeds).  `skrifa` cannot open bare CFF, so the Type 2 charstrings
/// are rendered through `stet-fonts` instead.
#[derive(Clone)]
pub struct CffFace {
    font: Arc<CffFont>,
    chars: FxHashMap<char, u16>,
    widths: FxHashMap<char, f64>,
    gid_widths: Vec<f64>,
    /// Per-character bbox cache; charstring bounds are expensive to execute
    /// and a page repeats the same glyphs many times.
    bbox_cache: Arc<Mutex<FxHashMap<char, Option<[f64; 4]>>>>,
}

impl std::fmt::Debug for CffFace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CffFace")
            .field("name", &self.font.name)
            .field("glyphs", &self.font.char_strings.len())
            .finish()
    }
}

impl CffFace {
    fn parse(data: &[u8]) -> Option<Self> {
        let mut fonts = cff_parser::parse_cff(data).ok()?;
        let font = Arc::new(fonts.drain(..).next()?);
        let mut chars = FxHashMap::default();
        let mut widths = FxHashMap::default();
        let mut gid_widths = Vec::with_capacity(font.char_strings.len());
        for (gid, name) in font.charset.iter().enumerate() {
            let character = crate::font::dingbat_name_unicode(name.as_bytes()).or_else(|| {
                Glyph::from_name(name.as_bytes()).and_then(|glyph| {
                    char::decode_utf16([glyph.utf16_code_unit()])
                        .next()
                        .and_then(Result::ok)
                })
            });
            let Some(charstring) = font.char_strings.get(gid) else {
                gid_widths.push(0.0);
                continue;
            };
            let width = execute_type2_charstring(
                charstring,
                &font.local_subrs,
                &font.global_subrs,
                font.default_width_x,
                font.nominal_width_x,
                false,
            )
            .map(|result| result.width_x * font.font_matrix[0] * 1000.0)
            .unwrap_or(0.0);
            gid_widths.push(width);
            if let Some(character) = character {
                chars.entry(character).or_insert(gid as u16);
                widths.entry(character).or_insert(width);
            }
        }
        Some(Self {
            bbox_cache: Arc::new(Mutex::new(FxHashMap::default())),
            font,
            chars,
            widths,
            gid_widths,
        })
    }
}

/// One face of a substitute font.
#[derive(Clone)]
pub struct SubstituteFont {
    data: Arc<Vec<u8>>,
    face_index: u32,
    /// The family name for diagnostics and tests.
    pub family: String,
    /// Where this face came from.
    pub source: SubstituteSource,
    /// True when the document asked for bold and the selected face is not.
    pub synthetic_bold: bool,
    /// True when the document asked for italic and the selected face is not.
    pub synthetic_italic: bool,
    /// Ascent in em units.
    pub ascent: f64,
    /// Descent in em units, normally negative.
    pub descent: f64,
    /// Bounding box in em units: `[left, bottom, right, top]`.
    pub bbox: [f64; 4],
    /// Unicode scalar value → advance width in 1/1000 em.
    widths: FxHashMap<char, f64>,
    /// Bare-CFF substitute program, when this face is not OpenType.
    cff: Option<Arc<CffFace>>,
    /// Bare Type 1 substitute program (the generic Chrome Sans/Serif faces
    /// pdfium ships are Type 1).  Glyph lookup is by name, and the glyph
    /// bitmap route cannot open it, so text takes the outline path.
    type1: Option<Arc<Type1Substitute>>,
}

struct FaceSpec {
    data: Arc<Vec<u8>>,
    index: u32,
    family: String,
    source: SubstituteSource,
    bold: bool,
    italic: bool,
}

impl CffFace {
    /// Bounding box of one encoded character in em units, from the Type 2
    /// charstring path.  Used by the text-page line band when the substitute
    /// program is bare CFF (no sfnt table directory for `FontRef`).
    pub(crate) fn glyph_bbox(&self, ch: char) -> Option<[f64; 4]> {
        if let Ok(cache) = self.bbox_cache.lock() {
            if let Some(cached) = cache.get(&ch) {
                return *cached;
            }
        }
        let result = self.glyph_bbox_uncached(ch);
        if let Ok(mut cache) = self.bbox_cache.lock() {
            cache.insert(ch, result);
        }
        result
    }

    fn glyph_bbox_uncached(&self, ch: char) -> Option<[f64; 4]> {
        let gid = *self.chars.get(&ch)? as usize;
        let charstring = self.font.char_strings.get(gid)?;
        let result = execute_type2_charstring(
            charstring,
            &self.font.local_subrs,
            &self.font.global_subrs,
            self.font.default_width_x,
            self.font.nominal_width_x,
            false,
        )
        .ok()?;
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut take = |x: f64, y: f64| {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        };
        for segment in &result.path.segments {
            match *segment {
                PathSegment::MoveTo(x, y) | PathSegment::LineTo(x, y) => take(x, y),
                PathSegment::CurveTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x3,
                    y3,
                } => {
                    take(x1, y1);
                    take(x2, y2);
                    take(x3, y3);
                }
                PathSegment::ClosePath => {}
            }
        }
        if !min_x.is_finite() || !min_y.is_finite() {
            return None;
        }
        let sx = self.font.font_matrix[0];
        let sy = self.font.font_matrix[3];
        Some([min_x * sx, min_y * sy, max_x * sx, max_y * sy])
    }
}

impl SubstituteFont {
    /// Bounding box for a character when the substitute is bare CFF.
    pub(crate) fn glyph_bbox(&self, ch: char) -> Option<[f64; 4]> {
        if let Some(cff) = &self.cff {
            return cff.glyph_bbox(ch);
        }
        let font = self.font_ref()?;
        let gid = font.charmap().map(ch)?;
        if gid.to_u32() == 0 {
            return None;
        }
        let upem = f64::from(
            font.metrics(Size::unscaled(), LocationRef::default())
                .units_per_em
                .max(1),
        );
        let bbox = font
            .glyph_metrics(Size::unscaled(), LocationRef::default())
            .bounds(gid)?;
        Some([
            f64::from(bbox.x_min) / upem,
            f64::from(bbox.y_min) / upem,
            f64::from(bbox.x_max) / upem,
            f64::from(bbox.y_max) / upem,
        ])
    }

    fn read(spec: FaceSpec, request_bold: bool, request_italic: bool) -> Option<Self> {
        let sfnt = FontRef::from_index(&spec.data, spec.index)
            .ok()
            .map(|font| {
                let metrics = font.metrics(Size::unscaled(), LocationRef::default());
                let units_per_em = f32::from(metrics.units_per_em);
                if units_per_em <= 0.0 {
                    return None;
                }
                let scale = f64::from(units_per_em);
                let ascent = f64::from(metrics.ascent) / scale;
                let descent = f64::from(metrics.descent) / scale;
                let bbox = metrics
                    .bounds
                    .map_or([0.0, descent, 1.0, ascent], |bounds| {
                        [
                            f64::from(bounds.x_min) / scale,
                            f64::from(bounds.y_min) / scale,
                            f64::from(bounds.x_max) / scale,
                            f64::from(bounds.y_max) / scale,
                        ]
                    });
                let charmap = font.charmap();
                let glyph_metrics = font.glyph_metrics(Size::unscaled(), LocationRef::default());
                let mut widths = FxHashMap::default();
                for (code_point, glyph_id) in charmap.mappings() {
                    let Some(ch) = char::from_u32(code_point) else {
                        continue;
                    };
                    let Some(advance) = glyph_metrics.advance_width(glyph_id) else {
                        continue;
                    };
                    widths.insert(ch, f64::from(advance) / scale * 1000.0);
                }
                Some((ascent, descent, bbox, widths))
            });
        if let Some(Some((ascent, descent, bbox, widths))) = sfnt {
            return Some(Self {
                data: spec.data,
                face_index: spec.index,
                family: spec.family,
                source: spec.source,
                synthetic_bold: request_bold && !spec.bold,
                synthetic_italic: request_italic && !spec.italic,
                ascent,
                descent,
                bbox,
                widths,
                cff: None,
                type1: None,
            });
        }

        if let Ok(type1) = stet_fonts::type1_parser::parse_type1(&spec.data) {
            // A Type 1 substitute (the generic Chrome Sans/Serif faces): the
            // glyphs are addressed by name, so there is no charmap to build a
            // unicode width table from; the PDF /Widths stay authoritative.
            let ascent = (type1.font_bbox[3] * type1.font_matrix[3])
                .max(type1.font_bbox[1] * type1.font_matrix[3]);
            let descent = type1.font_bbox[1] * type1.font_matrix[3];
            let bbox = [
                type1.font_bbox[0] * type1.font_matrix[0],
                descent,
                type1.font_bbox[2] * type1.font_matrix[0],
                ascent,
            ];
            return Some(Self {
                data: spec.data,
                face_index: spec.index,
                family: spec.family,
                source: spec.source,
                synthetic_bold: request_bold && !spec.bold,
                synthetic_italic: request_italic && !spec.italic,
                ascent,
                descent,
                bbox,
                widths: FxHashMap::default(),
                cff: None,
                type1: Some(Arc::new(type1)),
            });
        }

        let cff = CffFace::parse(&spec.data)?;
        let ascent = cff.font.font_bbox[3] * cff.font.font_matrix[3];
        let descent = cff.font.font_bbox[1] * cff.font.font_matrix[3];
        let bbox = [
            cff.font.font_bbox[0] * cff.font.font_matrix[0],
            descent,
            cff.font.font_bbox[2] * cff.font.font_matrix[0],
            ascent,
        ];
        let widths = cff.widths.clone();
        Some(Self {
            data: spec.data,
            face_index: spec.index,
            family: spec.family,
            source: spec.source,
            synthetic_bold: request_bold && !spec.bold,
            synthetic_italic: request_italic && !spec.italic,
            ascent,
            descent,
            bbox,
            widths,
            cff: Some(Arc::new(cff)),
            type1: None,
        })
    }

    /// The advance width of `ch` in 1/1000 em, or `None` when the substitute
    /// font has no mapping for it.
    pub fn width(&self, ch: char) -> Option<f64> {
        self.widths.get(&ch).copied()
    }

    /// A fresh `FontRef` over the substitute program.  Used for outlines.

    /// Raw face bytes for the FreeType bitmap rasteriser.
    pub fn face_data(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.data)
    }
    pub fn font_ref(&self) -> Option<FontRef<'_>> {
        FontRef::from_index(&self.data, self.face_index).ok()
    }

    /// The raw substitute face bytes for the FreeType bridge (FreeType
    /// opens both sfnt and bare-CFF programs).
    pub fn raw_data(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// The face index inside the raw program.
    pub fn face_index(&self) -> u32 {
        self.face_index
    }

    /// The parsed Type 1 program, when this is a Type 1 substitute.
    pub fn type1_program(&self) -> Option<Arc<Type1Substitute>> {
        self.type1.clone()
    }

    /// The glyph name the Type 1 program's own encoding gives this code.
    pub fn type1_encoding_name(&self, code: u32) -> Option<String> {
        let font = self.type1.as_ref()?;
        font.encoding.get(code as usize).cloned()
    }

    /// The parsed bare-CFF program, when this is a Type 2 substitute.
    pub fn cff_font(&self) -> Option<&CffFont> {
        self.cff.as_ref().map(|face| face.font.as_ref())
    }

    /// The bare-CFF program for the outline path, when this face has one.
    pub fn cff_program(&self) -> Option<Arc<CffFont>> {
        self.cff.as_ref().map(|face| Arc::clone(&face.font))
    }

    /// Resolve a Unicode character (or the original code) to a CFF glyph id.
    pub fn cff_gid(&self, unicode: Option<char>, code: u32) -> Option<u16> {
        let face = self.cff.as_ref()?;
        unicode
            .and_then(|ch| face.chars.get(&ch).copied())
            .or_else(|| {
                face.font
                    .encoding
                    .get(code as usize)
                    .copied()
                    .filter(|gid| *gid != 0)
            })
    }

    /// Advance width for a CFF glyph id, in 1/1000 em.
    pub fn cff_gid_width(&self, gid: u16) -> Option<f64> {
        self.cff
            .as_ref()
            .and_then(|face| face.gid_widths.get(gid as usize).copied())
    }

    /// Advance width selected by the CFF program's built-in encoding.
    pub fn cff_code_width(&self, code: u32) -> Option<f64> {
        let face = self.cff.as_ref()?;
        let gid = face.font.encoding.get(code as usize).copied()?;
        face.gid_widths.get(gid as usize).copied()
    }
}

/// The CJK charset a font is encoded in, which decides pdfium's per-language
/// fallback table (FX_Charset, cfx_fontmapper.cpp GetCharset).  A font whose
/// encoding is not a CJK CMap is not CJK at all, whatever its family name is
/// called: a simple TrueType font named "MicrosoftYaHeiUI" with
/// /WinAnsiEncoding is ANSI and takes the western substitution path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CjkCharset {
    #[default]
    None,
    /// GB2312/GBK (Simplified Chinese).
    Gb,
    /// Big5 (Traditional Chinese).
    Big5,
    /// Shift-JIS (Japanese).
    Japan,
    /// EUC-KR / UHC (Korean).
    Hangul,
}

/// The family a document asked for, plus its style and broad classification.
#[derive(Clone, Debug, PartialEq, Eq)]

pub struct FontRequest {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    pub serif: bool,
    pub monospace: bool,
    pub cjk: CjkCharset,
}

impl FontRequest {
    /// Builds a request from a PDF `/BaseFont` name.  Subset prefixes such as
    /// `ABCDEE+` and style suffixes (`Bold`, `Italic`, `BoldItalic`, `MT`) are
    /// removed from the family name.
    pub fn from_base_font(base_name: &str) -> Self {
        Self::from_base_font_with_flags(base_name, None)
    }

    /// Like [`Self::from_base_font`], with the `/FontDescriptor` `/Flags`
    /// value (only when the font has a descriptor).
    ///
    /// pdf.js derives the serif and monospace classes from those bits (2 and
    /// 1), and its serif table holds only western families.  A CJK name
    /// therefore never becomes serif by name, so an unembedded `SimSun` falls
    /// back to the generic sans-serif (`Font` in `src/core/fonts.js`).  That
    /// decision is the difference between the two engines on the ch_1 GBK
    /// fixtures.
    pub fn from_base_font_with_flags(base_name: &str, flags: Option<i32>) -> Self {
        let name = base_name
            .split_once('+')
            .map_or(base_name, |(_, rest)| rest);
        let lower = name.to_ascii_lowercase();
        let italic = lower.contains("italic") || lower.contains("oblique");
        // "Bold" inside a family name is unusual, but treating it as a style
        // is the same heuristic pdf.js uses for non-standard names.
        let bold = lower.contains("bold")
            || lower.contains("black")
            || lower.contains("heavy")
            || lower.contains("demi");
        let mut family = name
            .split([',', '-', ';'])
            .next()
            .unwrap_or(name)
            .trim()
            .to_string();
        for suffix in ["PSMT", "MT", "Regular", "Roman"] {
            if family.len() > suffix.len()
                && family
                    .get(family.len() - suffix.len()..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
            {
                family.truncate(family.len() - suffix.len());
            }
        }
        let family = family.trim().to_string();
        // pdf.js's serif table (src/core/standard_fonts.js) holds only western
        // families, and a CJK descriptor normally carries no Serif flag, so an
        // unembedded SimSun/STKaiti lands on the generic sans-serif.  Western
        // names keep the historical word list, which reaches the same face as
        // pdf.js's std/nonstd substitution map (Times -> Times-Roman -> serif).
        // A standard-14 family takes its pitch from the base face
        // (GetPitchFamilyFromBaseFont): Times is Roman, Courier is Fixed, the
        // Helvetica faces are neither.  Every other name takes it from the
        // descriptor's /Flags alone (GetPitchFamilyFromFlags) — the name is
        // not consulted, so an "AGaramond" whose /Flags carry only FixedPitch
        // and Nonsymbolic draws with the generic *sans* face, and a name with
        // no descriptor at all is sans too.
        let standard = canonical_standard_family(&normalize_name(&family));
        let serif = match standard {
            Some("Times") => true,
            Some(_) => false,
            None => flags.is_some_and(|flags| flags & 0x2 != 0),
        };
        let monospace = match standard {
            Some("Courier") => true,
            Some(_) => false,
            None => flags.is_some_and(|flags| flags & 0x1 != 0),
        };
        Self {
            family: if family.is_empty() {
                name.to_string()
            } else {
                family
            },
            bold,
            italic,
            serif,
            monospace,
            cjk: CjkCharset::None,
        }
    }

    /// Family names to try, most specific first.
    fn candidates(&self) -> Vec<String> {
        let key = normalize_name(&self.family);
        let mut candidates = match key.as_str() {
            "calibri" => vec!["Calibri", "Carlito"],
            "cambria" => vec!["Cambria", "Caladea"],
            "arial" | "helvetica" | "helveticaneue" | "arialunicodems" | "arialmt" => {
                vec![
                    "Helvetica",
                    "Arial",
                    "Helvetica Neue",
                    "Liberation Sans",
                    "Arimo",
                ]
            }
            "arialnarrow" => vec![
                "Arial Narrow",
                "Liberation Sans Narrow",
                "Nimbus Sans Narrow",
                "Helvetica Condensed",
                "Liberation Sans",
            ],
            "times" | "timesnewroman" | "timesroman" => vec![
                "Times New Roman",
                "Times",
                "Liberation Serif",
                "Nimbus Roman",
                "Tinos",
            ],
            "courier" | "couriernew" => vec![
                "Courier New",
                "Courier",
                "Liberation Mono",
                "Nimbus Mono",
                "Cousine",
            ],
            "verdana" => vec!["Verdana", "DejaVu Sans", "Liberation Sans"],
            "tahoma" => vec!["Tahoma", "DejaVu Sans", "Liberation Sans"],
            "trebuchet" | "trebuchetms" => {
                vec![
                    "Trebuchet MS",
                    "Trebuchet",
                    "DejaVu Sans",
                    "Liberation Sans",
                ]
            }
            "georgia" => vec!["Georgia", "Gelasio", "Liberation Serif", "DejaVu Serif"],
            "garamond" | "adobegaramond" => {
                vec![
                    "Garamond",
                    "EB Garamond",
                    "Liberation Serif",
                    "DejaVu Serif",
                ]
            }
            "palatino" | "palatinolinotype" => vec![
                "Palatino Linotype",
                "Palatino",
                "URW Palladio L",
                "Liberation Serif",
                "DejaVu Serif",
            ],
            "bookman" | "bookmanoldstyle" => {
                vec![
                    "Bookman Old Style",
                    "URW Bookman",
                    "Liberation Serif",
                    "DejaVu Serif",
                ]
            }
            "consolas" => vec![
                "Consolas",
                "Inconsolata",
                "Liberation Mono",
                "DejaVu Sans Mono",
            ],
            "segoeui" => vec!["Segoe UI", "Liberation Sans", "DejaVu Sans"],
            "microsoftsansserif" => vec!["Microsoft Sans Serif", "Liberation Sans", "DejaVu Sans"],
            _ => Vec::new(),
        };
        // The order mirrors CFX_FontMapper::FindSubstFace: a standard-14 name
        // (including the Arial/TimesNewRoman/CourierNew spellings) draws with
        // its built-in face (cfx_standardfont.cpp:52-66,78-160); any other
        // name first asks the installed faces for that exact family, and when
        // none matches it takes pdfium's generic built-in face, chosen by the
        // descriptor's pitch family (cfx_fontmapper.cpp:611-660,711-716) —
        // Chrome Serif for a Roman family, Chrome Sans otherwise.
        if self.cjk != CjkCharset::None {
            candidates.push(self.family.as_str());
        } else if let Some(canonical) = canonical_standard_family(&key) {
            candidates.push(canonical);
        } else {
            candidates.push(self.family.as_str());
            candidates.push(if self.serif {
                "Chrome Serif"
            } else {
                "Chrome Sans"
            });
        }
        // pdfium's Linux CJK alias table (core/fxge/linux/fx_linux_impl.cpp:
        // 36-57,91-138): the Windows family name comes first, then the
        // packaged faces pdfium falls back to for that language, before any
        // generic CJK face.
        candidates.extend_from_slice(linux_cjk_aliases(self.cjk, &key));
        // A CJK family takes the CJK faces first — the language decides the
        // order, so a Japan1 font reaches a Japanese face before the Chinese
        // ones — and keeps the western generic behind them as the last
        // resort, which is what pdfium's folder lookup does when no CJK face
        // is installed (`FindFont(..., bCJK)`, cfx_folderfontinfo.cpp).
        const CJK_SERIF: &[&str] = &[
            "Noto Serif CJK SC",
            "Noto Serif CJK TC",
            "Noto Serif CJK",
            "Source Han Serif",
            "AR PL UMing",
            "SimSun",
            "NSimSun",
            "Songti SC",
            "Songti TC",
            "STSong",
            "Kaiti SC",
        ];
        const CJK_SANS: &[&str] = &[
            "Noto Sans CJK SC",
            "Noto Sans CJK",
            "Source Han Sans",
            "WenQuanYi Zen Hei",
            "SimHei",
            "Microsoft YaHei",
            "PingFang SC",
            "PingFang TC",
            "Heiti SC",
            "Hiragino Sans GB",
        ];
        if self.cjk != CjkCharset::None {
            let mut serif: Vec<&str> = Vec::new();
            let mut sans: Vec<&str> = Vec::new();
            if is_japanese_family(&key) {
                serif.extend_from_slice(&[
                    "Noto Serif CJK JP",
                    "Source Han Serif JP",
                    "Hiragino Mincho ProN",
                    "Yu Mincho",
                ]);
                sans.extend_from_slice(&[
                    "Noto Sans CJK JP",
                    "Source Han Sans JP",
                    "Hiragino Sans",
                    "Hiragino Kaku Gothic ProN",
                    "Yu Gothic",
                    "Meiryo",
                ]);
            }
            serif.extend_from_slice(CJK_SERIF);
            sans.extend_from_slice(CJK_SANS);
            if self.serif {
                candidates.extend(serif);
                candidates.extend(sans);
            } else {
                candidates.extend(sans);
                candidates.extend(serif);
            }
        }
        let generic: &[&str] = if self.monospace {
            &["Liberation Mono", "DejaVu Sans Mono", "Noto Sans Mono"]
        } else if self.serif {
            &["Liberation Serif", "DejaVu Serif", "Noto Serif"]
        } else {
            &["Liberation Sans", "DejaVu Sans", "Noto Sans"]
        };
        candidates.extend_from_slice(generic);
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for candidate in candidates {
            if candidate.is_empty() || !seen.insert(normalize_name(candidate)) {
                continue;
            }
            unique.push(candidate.to_string());
        }
        unique
    }
}

/// A bare Type 1 substitute program.
pub type Type1Substitute = stet_fonts::type1_parser::Type1Font;

/// How a substitute font was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubstituteSource {
    /// An explicit font directory (`TORCULAR_FONT_DIRS` / `--font-dir`).
    ConfigDirectory(PathBuf),
    System(PathBuf),
    Bundled,
    /// A font supplied by the embedder (`FontSearch::with_host_fonts`), for
    /// browsers where the wasm module has no filesystem or system fonts.
    Host,
}

/// A font supplied by the embedding application.
#[derive(Clone, Debug)]
pub struct HostFont {
    /// Family name used to resolve `/BaseFont` / `/FontName` requests.
    pub family: String,
    pub data: Vec<u8>,
    pub bold: bool,
    pub italic: bool,
}

struct BundledFont {
    family: &'static str,
    data: &'static [u8],
    bold: bool,
    italic: bool,
    serif: bool,
    monospace: bool,
}

const BUNDLED_FONTS: &[BundledFont] = &[
    // pdfium's generic substitute faces: a non-standard name with an ANSI
    // charset draws with Chrome Sans or Chrome Serif, chosen by the font
    // descriptor's pitch family (cfx_fontmapper.cpp UseInternalSubst).  Both
    // are Type 1 programs, so their glyphs are addressed by name.
    BundledFont {
        family: "Chrome Sans",
        data: include_bytes!("../data/fonts/FoxitSansMM.t1"),
        bold: false,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Chrome Serif",
        data: include_bytes!("../data/fonts/FoxitSerifMM.t1"),
        bold: false,
        italic: false,
        serif: true,
        monospace: false,
    },
    // The same Foxit CFF fonts pdfium embeds for the standard-14 PDF fonts.
    // Using the identical outlines makes rasterised text and Dingbats match
    // the pdfium oracle.  See data/fonts/LICENSE_FOXIT.
    BundledFont {
        family: "Helvetica",
        data: include_bytes!("../data/fonts/FoxitSans.cff"),
        bold: false,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Helvetica",
        data: include_bytes!("../data/fonts/FoxitSansBold.cff"),
        bold: true,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Helvetica",
        data: include_bytes!("../data/fonts/FoxitSansItalic.cff"),
        bold: false,
        italic: true,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Helvetica",
        data: include_bytes!("../data/fonts/FoxitSansBoldItalic.cff"),
        bold: true,
        italic: true,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Times",
        data: include_bytes!("../data/fonts/FoxitSerif.cff"),
        bold: false,
        italic: false,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Times",
        data: include_bytes!("../data/fonts/FoxitSerifBold.cff"),
        bold: true,
        italic: false,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Times",
        data: include_bytes!("../data/fonts/FoxitSerifItalic.cff"),
        bold: false,
        italic: true,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Times",
        data: include_bytes!("../data/fonts/FoxitSerifBoldItalic.cff"),
        bold: true,
        italic: true,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Courier",
        data: include_bytes!("../data/fonts/FoxitFixed.cff"),
        bold: false,
        italic: false,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Courier",
        data: include_bytes!("../data/fonts/FoxitFixedBold.cff"),
        bold: true,
        italic: false,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Courier",
        data: include_bytes!("../data/fonts/FoxitFixedItalic.cff"),
        bold: false,
        italic: true,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Courier",
        data: include_bytes!("../data/fonts/FoxitFixedBoldItalic.cff"),
        bold: true,
        italic: true,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Symbol",
        data: include_bytes!("../data/fonts/FoxitSymbol.cff"),
        bold: false,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "ZapfDingbats",
        data: include_bytes!("../data/fonts/FoxitDingbats.cff"),
        bold: false,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Sans",
        data: include_bytes!("../data/fonts/LiberationSans-Regular.ttf"),
        bold: false,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Sans",
        data: include_bytes!("../data/fonts/LiberationSans-Bold.ttf"),
        bold: true,
        italic: false,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Sans",
        data: include_bytes!("../data/fonts/LiberationSans-Italic.ttf"),
        bold: false,
        italic: true,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Sans",
        data: include_bytes!("../data/fonts/LiberationSans-BoldItalic.ttf"),
        bold: true,
        italic: true,
        serif: false,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Serif",
        data: include_bytes!("../data/fonts/LiberationSerif-Regular.ttf"),
        bold: false,
        italic: false,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Serif",
        data: include_bytes!("../data/fonts/LiberationSerif-Bold.ttf"),
        bold: true,
        italic: false,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Serif",
        data: include_bytes!("../data/fonts/LiberationSerif-Italic.ttf"),
        bold: false,
        italic: true,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Serif",
        data: include_bytes!("../data/fonts/LiberationSerif-BoldItalic.ttf"),
        bold: true,
        italic: true,
        serif: true,
        monospace: false,
    },
    BundledFont {
        family: "Liberation Mono",
        data: include_bytes!("../data/fonts/LiberationMono-Regular.ttf"),
        bold: false,
        italic: false,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Liberation Mono",
        data: include_bytes!("../data/fonts/LiberationMono-Bold.ttf"),
        bold: true,
        italic: false,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Liberation Mono",
        data: include_bytes!("../data/fonts/LiberationMono-Italic.ttf"),
        bold: false,
        italic: true,
        serif: false,
        monospace: true,
    },
    BundledFont {
        family: "Liberation Mono",
        data: include_bytes!("../data/fonts/LiberationMono-BoldItalic.ttf"),
        bold: true,
        italic: true,
        serif: false,
        monospace: true,
    },
    // The CJK substitution class (SimSun/STKaiti/NSimSun/…): a serif CJK
    // face resolves every known CJK family through the cjk_fallback_score
    // path.  Bundled only behind `cjk-bundled-fonts` (native builds; the
    // wasm target stays lean and relies on host fonts) — Noto Serif CJK SC,
    // SIL OFL 1.1 (see data/fonts/LICENSE_NotoSerifCJKsc.txt).
    // pdfium's Linux GB table (fx_linux_impl.cpp:36-40) is tried before any
    // style scoring, so a GB2312 font draws with the first entry that is
    // installed: AR PL UMing CN Light, then WenQuanYi Micro Hei.  Both are
    // bundled (Arphic Public License / Apache-2.0, see data/fonts).
    #[cfg(feature = "cjk-bundled-fonts")]
    BundledFont {
        family: "AR PL UMing CN Light",
        data: include_bytes!("../data/fonts/ARPLUMingCN.ttf"),
        bold: false,
        italic: false,
        serif: true,
        monospace: false,
    },
    #[cfg(feature = "cjk-bundled-fonts")]
    BundledFont {
        family: "Noto Serif CJK SC",
        data: include_bytes!("../data/fonts/NotoSerifCJKsc-Regular.otf"),
        bold: false,
        italic: false,
        serif: true,
        monospace: false,
    },
    #[cfg(feature = "cjk-bundled-fonts")]
    BundledFont {
        family: "Noto Serif CJK SC",
        data: include_bytes!("../data/fonts/NotoSerifCJKsc-Bold.otf"),
        bold: true,
        italic: false,
        serif: true,
        monospace: false,
    },
];

#[derive(Clone)]
enum EntryData {
    Bundled(&'static [u8]),
    File(PathBuf),
    Host(Arc<Vec<u8>>),
}

#[derive(Clone)]
struct FontEntry {
    data: EntryData,
    index: u32,
    family: String,
    normalized: String,
    bold: bool,
    italic: bool,
    serif: bool,
    monospace: bool,
    source: SubstituteSource,
}

impl FontEntry {
    fn cache_key(&self) -> String {
        match &self.data {
            EntryData::Bundled(data) => {
                format!("bundled:{}:{}:{}", self.family, self.bold, self.italic)
                    + &format!(":{:p}", data)
            }
            EntryData::File(path) => format!("file:{}:{}", path.display(), self.index),
            EntryData::Host(data) => format!(
                "host:{}:{}:{}:{:p}",
                self.family, self.bold, self.italic, data
            ),
        }
    }
}

#[derive(Default)]
struct SearchState {
    scanned: bool,
    entries: Vec<FontEntry>,
    cache: HashMap<String, Arc<SubstituteFont>>,
}

struct SearchInner {
    directories: Vec<PathBuf>,
    system: bool,
    bundled: bool,
    host_fonts: Vec<HostFont>,
    state: Mutex<SearchState>,
}

/// A reusable font search configuration and cache.
///
/// Cloning shares the scan and font caches.  The default is the deterministic
/// bundled-only configuration; call [`FontSearch::from_environment`] for the
/// CLI behaviour that also scans installed fonts.
#[derive(Clone)]
pub struct FontSearch {
    inner: Arc<SearchInner>,
}

impl Default for FontSearch {
    fn default() -> Self {
        Self::bundled()
    }
}

impl FontSearch {
    /// Bundled Liberation fonts only, shared by all callers in the process.
    pub fn bundled() -> Self {
        static GLOBAL: OnceLock<FontSearch> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Self::new(Vec::new(), false, true))
            .clone()
    }

    /// Builds a search over explicit directories, the platform font
    /// directories, and/or the bundled fonts.
    pub fn new(directories: Vec<PathBuf>, system: bool, bundled: bool) -> Self {
        Self::new_with_host(directories, system, bundled, Vec::new())
    }

    /// Bundled faces plus embedder-supplied fonts.  The host fonts take
    /// precedence over scanned/bundled faces with the same family name, and
    /// are the only fonts a wasm build has available.
    pub fn with_host_fonts(host_fonts: Vec<HostFont>) -> Self {
        Self::new_with_host(Vec::new(), false, true, host_fonts)
    }

    fn new_with_host(
        directories: Vec<PathBuf>,
        system: bool,
        bundled: bool,
        host_fonts: Vec<HostFont>,
    ) -> Self {
        Self {
            inner: Arc::new(SearchInner {
                directories,
                system,
                bundled,
                host_fonts,
                state: Mutex::new(SearchState::default()),
            }),
        }
    }

    /// Reads `TORCULAR_FONT_DIRS`, `TORCULAR_SYSTEM_FONTS` and
    /// `TORCULAR_BUNDLED_FONTS`.  `TORCULAR_FONT_DIRS` uses the platform path
    /// separator, like `PATH`.
    ///
    /// The result is cached for the process, so the font directories are
    /// scanned at most once.
    pub fn from_environment() -> Self {
        static GLOBAL: OnceLock<FontSearch> = OnceLock::new();
        GLOBAL
            .get_or_init(|| {
                let (directories, system, bundled) = environment_config();
                Self::new(directories, system, bundled)
            })
            .clone()
    }

    /// Like [`FontSearch::from_environment`], but appends explicit CLI font
    /// directories.  The returned search is not the process-wide singleton,
    /// because its directory list can differ between commands.
    pub fn from_environment_with(directories: Vec<PathBuf>) -> Self {
        if directories.is_empty() {
            return Self::from_environment();
        }
        let (mut configured, system, bundled) = environment_config();
        configured.extend(directories);
        Self::new(configured, system, bundled)
    }

    /// Resolves a document font to a substitute program.
    pub fn resolve(&self, request: &FontRequest) -> Option<Arc<SubstituteFont>> {
        let candidates: Vec<String> = request
            .candidates()
            .iter()
            .map(|candidate| normalize_name(candidate))
            .collect();
        let mut state = self.inner.state.lock().ok()?;
        if !state.scanned {
            state.entries = self.scan_entries();
            state.scanned = true;
        }

        let mut best: Option<(usize, u8, u32, usize)> = None;
        for (entry_index, entry) in state.entries.iter().enumerate() {
            let Some(rank) = candidates
                .iter()
                .position(|candidate| *candidate == entry.normalized)
            else {
                continue;
            };
            let source_rank = match &entry.source {
                SubstituteSource::Host => 0,
                SubstituteSource::ConfigDirectory(_) => 1,
                SubstituteSource::System(_) => 2,
                SubstituteSource::Bundled => 3,
            };
            let style = style_penalty(entry, request);
            let key = (rank, source_rank, style, entry_index);
            if best.is_none_or(|current| key < current) {
                best = Some(key);
            }
        }
        let index = match best {
            Some((_, _, _, index)) => index,
            // CJK alias fallback: known CJK family names map to the installed
            // CJK-capable faces (Noto CJK, Source Han, WenQuanYi…) even when
            // the requested family is absent from the system.
            None => {
                // Only CJK requests borrow a CJK-capable face wholesale; a
                // missing western family keeps pdf.js's generic fallback.
                if !request
                    .candidates()
                    .iter()
                    .any(|c| is_cjk_family(&normalize_name(c)))
                {
                    return None;
                }
                let prefer_serif = request.serif;
                let mut best_score: Option<(u8, usize)> = None;
                for (entry_index, entry) in state.entries.iter().enumerate() {
                    let Some(score) = cjk_fallback_score(&entry.normalized, prefer_serif) else {
                        continue;
                    };
                    let key = (score, entry_index);
                    if best_score.is_none_or(|current| key < current) {
                        best_score = Some(key);
                    }
                }
                best_score?.1
            }
        };
        let entry = state.entries[index].clone();
        let key = entry.cache_key();
        if let Some(font) = state.cache.get(&key) {
            return Some(font.clone());
        }

        let data = match &entry.data {
            EntryData::Bundled(bytes) => Arc::new(bytes.to_vec()),
            EntryData::File(path) => Arc::new(std::fs::read(path).ok()?),
            EntryData::Host(data) => data.clone(),
        };
        let font = SubstituteFont::read(
            FaceSpec {
                data,
                index: entry.index,
                family: entry.family.clone(),
                source: entry.source.clone(),
                bold: entry.bold,
                italic: entry.italic,
            },
            request.bold,
            request.italic,
        )?;
        let font = Arc::new(font);
        state.cache.insert(key, font.clone());
        Some(font)
    }

    fn scan_entries(&self) -> Vec<FontEntry> {
        let mut entries = Vec::new();
        for font in &self.inner.host_fonts {
            let classified = FontRequest::from_base_font(&font.family);
            entries.push(FontEntry {
                data: EntryData::Host(Arc::new(font.data.clone())),
                index: 0,
                family: font.family.clone(),
                normalized: normalize_name(&classified.family),
                bold: font.bold,
                italic: font.italic,
                serif: classified.serif,
                monospace: classified.monospace,
                source: SubstituteSource::Host,
            });
        }
        if self.inner.bundled {
            for font in BUNDLED_FONTS {
                entries.push(FontEntry {
                    data: EntryData::Bundled(font.data),
                    index: 0,
                    family: font.family.to_string(),
                    normalized: normalize_name(font.family),
                    bold: font.bold,
                    italic: font.italic,
                    serif: font.serif,
                    monospace: font.monospace,
                    source: SubstituteSource::Bundled,
                });
            }
        }

        let mut directories: Vec<(PathBuf, bool)> = self
            .inner
            .directories
            .iter()
            .map(|path| (path.clone(), true))
            .collect();
        if self.inner.system {
            directories.extend(
                system_font_directories()
                    .into_iter()
                    .map(|path| (path, false)),
            );
        }
        let mut seen = HashSet::new();
        for (directory, configured) in directories {
            let canonical = std::fs::canonicalize(&directory).unwrap_or(directory);
            if !seen.insert(canonical.clone()) {
                continue;
            }
            scan_directory(&canonical, configured, &mut entries);
        }
        entries
    }
}

fn style_penalty(entry: &FontEntry, request: &FontRequest) -> u32 {
    let mut penalty = 0;
    if entry.bold != request.bold {
        penalty += if request.bold { 1 } else { 2 };
    }
    if entry.italic != request.italic {
        penalty += if request.italic { 1 } else { 2 };
    }
    if entry.monospace != request.monospace && (entry.monospace || request.monospace) {
        penalty += 6;
    }
    if entry.serif != request.serif && (entry.serif || request.serif) {
        penalty += 4;
    }
    penalty
}

fn scan_directory(directory: &Path, configured: bool, entries: &mut Vec<FontEntry>) {
    let mut stack = vec![directory.to_path_buf()];
    let mut visited = HashSet::new();
    while let Some(directory) = stack.pop() {
        let Ok(canonical) = std::fs::canonicalize(&directory) else {
            continue;
        };
        if !visited.insert(canonical) {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&directory) else {
            continue;
        };
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(file_type) = item.file_type() else {
                continue;
            };
            if file_type.is_dir()
                || (file_type.is_symlink()
                    && std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()))
            {
                stack.push(path);
                continue;
            }
            if !file_type.is_file()
                && !(file_type.is_symlink()
                    && std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()))
            {
                continue;
            }
            let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
                continue;
            };
            let extension = extension.to_ascii_lowercase();
            if !matches!(extension.as_str(), "ttf" | "otf" | "ttc") {
                continue;
            }
            read_font_entries(&path, configured, entries);
        }
    }
}

fn read_font_entries(path: &Path, configured: bool, entries: &mut Vec<FontEntry>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    // A broken or enormous collection must not hold up the whole scan.
    if metadata.len() > 64 * 1024 * 1024 {
        return;
    }
    let collection = path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("ttc"));
    let limit = if collection { 64 } else { 1 };

    // Discovery needs only the sfnt directory and the name/OS/2/head tables.
    // Reading whole files pulled ~160 MB of outlines through the allocator on
    // a typical system, so build a minimal sfnt per face from those tables.
    if let Some(faces) = read_font_metadata(path, limit) {
        let mut parsed = Vec::new();
        let mut complete = true;
        for (entry_index, blob) in faces {
            match font_entry(&blob, 0, entry_index, path, configured) {
                Ok(Some(entry)) => parsed.push(entry),
                Ok(None) => {}
                Err(()) => {
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            entries.extend(parsed);
            return;
        }
    }

    // Unexpected layout: fall back to the whole file.
    let Ok(data) = std::fs::read(path) else {
        return;
    };
    for index in 0..limit {
        match font_entry(&data, index, index as u32, path, configured) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(()) => break,
        }
    }
}

fn font_entry(
    data: &[u8],
    font_index: usize,
    entry_index: u32,
    path: &Path,
    configured: bool,
) -> Result<Option<FontEntry>, ()> {
    let font = FontRef::from_index(data, font_index as u32).map_err(|_| ())?;
    let mut families = Vec::new();
    for id in [
        StringId::FAMILY_NAME,
        StringId::TYPOGRAPHIC_FAMILY_NAME,
        StringId::WWS_FAMILY_NAME,
    ] {
        for name in font.localized_strings(id) {
            let name = name.to_string();
            if !name.trim().is_empty() {
                families.push(name);
            }
        }
    }
    let Some(family) = families.first().cloned() else {
        return Ok(None);
    };
    let attributes = font.attributes();
    let subfamily = font
        .localized_strings(StringId::SUBFAMILY_NAME)
        .next()
        .map(|name| name.to_string().to_ascii_lowercase())
        .unwrap_or_default();
    let bold = attributes.weight.value() >= 600.0 || subfamily.contains("bold");
    let italic = !matches!(attributes.style, Style::Normal)
        || subfamily.contains("italic")
        || subfamily.contains("oblique");
    let normalized_family = normalize_name(&family);
    let (serif, monospace) = if normalized_family.contains("mono")
        || normalized_family.contains("courier")
        || normalized_family.contains("consol")
        || normalized_family.contains("menlo")
        || normalized_family.contains("monaco")
    {
        (false, true)
    } else if normalized_family.contains("serif")
        || normalized_family.contains("times")
        || normalized_family.contains("roman")
        || normalized_family.contains("georgia")
        || normalized_family.contains("cambria")
        || normalized_family.contains("garamond")
        || normalized_family.contains("palatino")
        || normalized_family.contains("bookman")
    {
        (true, false)
    } else {
        (false, false)
    };
    let source = if configured {
        SubstituteSource::ConfigDirectory(path.to_path_buf())
    } else {
        SubstituteSource::System(path.to_path_buf())
    };
    let normalized = normalize_name(&family);
    Ok(Some(FontEntry {
        data: EntryData::File(path.to_path_buf()),
        index: entry_index,
        family,
        normalized,
        bold,
        italic,
        serif,
        monospace,
        source,
    }))
}

/// Read the sfnt directory and the metadata tables of every face in `path`,
/// returning a self-contained font blob per face.  `None` means the layout is
/// unusable and the caller should read the whole file.
fn read_font_metadata(path: &Path, limit: usize) -> Option<Vec<(u32, Vec<u8>)>> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len() as usize;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;

    let mut offsets = Vec::new();
    if &header[..4] == b"ttcf" {
        let count = (be_u32(&header[8..12])? as usize).min(limit);
        let mut raw = vec![0u8; count.checked_mul(4)?];
        file.read_exact(&mut raw).ok()?;
        for chunk in raw.chunks_exact(4) {
            offsets.push(be_u32(chunk)? as usize);
        }
    } else {
        offsets.push(0);
    }

    let mut faces = Vec::with_capacity(offsets.len());
    for (index, base) in offsets.into_iter().enumerate() {
        faces.push((index as u32, read_face_blob(&mut file, base, file_len)?));
    }
    Some(faces)
}

/// Build a tiny sfnt containing only `name`, `OS/2` and `head`.
fn read_face_blob(file: &mut std::fs::File, base: usize, file_len: usize) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    file.seek(SeekFrom::Start(base as u64)).ok()?;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    let tables = usize::from(be_u16(&header[4..6])?);
    if tables == 0 || tables > 4096 {
        return None;
    }
    let mut directory = vec![0u8; tables.checked_mul(16)?];
    file.read_exact(&mut directory).ok()?;

    let mut selected: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for record in directory.chunks_exact(16) {
        let tag: [u8; 4] = record[..4].try_into().ok()?;
        if !matches!(&tag, b"name" | b"OS/2" | b"head") {
            continue;
        }
        let offset = be_u32(&record[8..12])? as usize;
        let length = be_u32(&record[12..16])? as usize;
        // Name tables are small; a larger length means a damaged directory.
        if length > 16 * 1024 * 1024 || offset.checked_add(length)? > file_len {
            return None;
        }
        let mut data = vec![0u8; length];
        file.seek(SeekFrom::Start(offset as u64)).ok()?;
        file.read_exact(&mut data).ok()?;
        selected.push((tag, data));
    }
    selected.sort_by_key(|(tag, _)| *tag);
    Some(build_sfnt(&header[..4], &selected))
}

fn build_sfnt(scalar_type: &[u8], tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let count = tables.len();
    let mut max_power = 1usize;
    let mut entry_selector = 0u32;
    while max_power * 2 <= count {
        max_power *= 2;
        entry_selector += 1;
    }
    let search_range = max_power * 16;
    let range_shift = (count * 16).saturating_sub(search_range);

    let data_start = 12 + count * 16;
    let mut out = Vec::with_capacity(
        data_start
            + tables
                .iter()
                .map(|(_, data)| (data.len() + 3) & !3)
                .sum::<usize>(),
    );
    out.extend_from_slice(scalar_type);
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(&(search_range as u16).to_be_bytes());
    out.extend_from_slice(&(entry_selector as u16).to_be_bytes());
    out.extend_from_slice(&(range_shift as u16).to_be_bytes());

    let mut records_at = out.len();
    out.resize(data_start, 0);
    let mut offset = data_start;
    for (tag, data) in tables {
        let padded = (data.len() + 3) & !3;
        out[records_at..records_at + 4].copy_from_slice(tag);
        out[records_at + 4..records_at + 8].copy_from_slice(&checksum(data).to_be_bytes());
        out[records_at + 8..records_at + 12].copy_from_slice(&(offset as u32).to_be_bytes());
        out[records_at + 12..records_at + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        records_at += 16;

        out.extend_from_slice(data);
        out.resize(out.len() + (padded - data.len()), 0);
        offset += padded;
    }
    out
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut tail = [0u8; 4];
        tail[..rest.len()].copy_from_slice(rest);
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn be_u16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?))
}

fn be_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?))
}

/// CJK families commonly requested by CJK PDFs, with the glyph style to
/// prefer when falling back to an installed CJK face.  pdfium resolves these
/// through fontconfig aliases; without the same fallback the runs render no
/// glyphs at all (`ch_1.pdf`).
/// pdf.js getSerifFonts() (src/core/standard_fonts.js): families that
/// mark a font as serif when its descriptor has no Serif flag.  The table is
/// the reference implementation's data, reproduced verbatim.
const PDFJS_SERIF_FAMILIES: &[&str] = &[
    "Adobe Jenson",
    "Adobe Text",
    "Albertus",
    "Aldus",
    "Alexandria",
    "Algerian",
    "American Typewriter",
    "Antiqua",
    "Apex",
    "Arno",
    "Aster",
    "Aurora",
    "Baskerville",
    "Bell",
    "Bembo",
    "Bembo Schoolbook",
    "Benguiat",
    "Berkeley Old Style",
    "Bernhard Modern",
    "Berthold City",
    "Bodoni",
    "Bauer Bodoni",
    "Book Antiqua",
    "Bookman",
    "Bordeaux Roman",
    "Californian FB",
    "Calisto",
    "Calvert",
    "Capitals",
    "Cambria",
    "Cartier",
    "Caslon",
    "Catull",
    "Centaur",
    "Century Old Style",
    "Century Schoolbook",
    "Chaparral",
    "Charis SIL",
    "Cheltenham",
    "Cholla Slab",
    "Clarendon",
    "Clearface",
    "Cochin",
    "Colonna",
    "Computer Modern",
    "Concrete Roman",
    "Constantia",
    "Cooper Black",
    "Corona",
    "Ecotype",
    "Egyptienne",
    "Elephant",
    "Excelsior",
    "Fairfield",
    "FF Scala",
    "Folkard",
    "Footlight",
    "FreeSerif",
    "Friz Quadrata",
    "Garamond",
    "Gentium",
    "Georgia",
    "Gloucester",
    "Goudy Old Style",
    "Goudy Schoolbook",
    "Goudy Pro Font",
    "Granjon",
    "Guardian Egyptian",
    "Heather",
    "Hercules",
    "High Tower Text",
    "Hiroshige",
    "Hoefler Text",
    "Humana Serif",
    "Imprint",
    "Ionic No. 5",
    "Janson",
    "Joanna",
    "Korinna",
    "Lexicon",
    "LiberationSerif",
    "Liberation Serif",
    "Linux Libertine",
    "Literaturnaya",
    "Lucida",
    "Lucida Bright",
    "Melior",
    "Memphis",
    "Miller",
    "Minion",
    "Modern",
    "Mona Lisa",
    "Mrs Eaves",
    "MS Serif",
    "Museo Slab",
    "New York",
    "Nimbus Roman",
    "NPS Rawlinson Roadway",
    "NuptialScript",
    "Palatino",
    "Perpetua",
    "Plantin",
    "Plantin Schoolbook",
    "Playbill",
    "Poor Richard",
    "Rawlinson Roadway",
    "Renault",
    "Requiem",
    "Rockwell",
    "Roman",
    "Rotis Serif",
    "Sabon",
    "Scala",
    "Seagull",
    "Sistina",
    "Souvenir",
    "STIX",
    "Stone Informal",
    "Stone Serif",
    "Sylfaen",
    "Times",
    "Trajan",
    "Trinité",
    "Trump Mediaeval",
    "Utopia",
    "Vale Type",
    "Bitstream Vera",
    "Vera Serif",
    "Versailles",
    "Wanted",
    "Weiss",
    "Wide Latin",
    "Windsor",
    "XITS",
];

/// pdf.js getStdFontMap() / getNonStdFontMap(): the name aliases applied
/// before the serif-family lookup (Font in src/core/fonts.js).
fn pdfjs_font_name_alias(name: &str) -> Option<&'static str> {
    match name {
        "Times-Roman" => Some("Times-Roman"),
        "Helvetica" => Some("Helvetica"),
        "Courier" => Some("Courier"),
        "Symbol" => Some("Symbol"),
        "Times-Bold" => Some("Times-Bold"),
        "Helvetica-Bold" => Some("Helvetica-Bold"),
        "Courier-Bold" => Some("Courier-Bold"),
        "ZapfDingbats" => Some("ZapfDingbats"),
        "Times-Italic" => Some("Times-Italic"),
        "Helvetica-Oblique" => Some("Helvetica-Oblique"),
        "Courier-Oblique" => Some("Courier-Oblique"),
        "Times-BoldItalic" => Some("Times-BoldItalic"),
        "Helvetica-BoldOblique" => Some("Helvetica-BoldOblique"),
        "Courier-BoldOblique" => Some("Courier-BoldOblique"),
        "ArialNarrow" => Some("Helvetica"),
        "ArialNarrow-Bold" => Some("Helvetica-Bold"),
        "ArialNarrow-BoldItalic" => Some("Helvetica-BoldOblique"),
        "ArialNarrow-Italic" => Some("Helvetica-Oblique"),
        "ArialBlack" => Some("Helvetica"),
        "ArialBlack-Bold" => Some("Helvetica-Bold"),
        "ArialBlack-BoldItalic" => Some("Helvetica-BoldOblique"),
        "ArialBlack-Italic" => Some("Helvetica-Oblique"),
        "Arial-Black" => Some("Helvetica"),
        "Arial-Black-Bold" => Some("Helvetica-Bold"),
        "Arial-Black-BoldItalic" => Some("Helvetica-BoldOblique"),
        "Arial-Black-Italic" => Some("Helvetica-Oblique"),
        "Arial" => Some("Helvetica"),
        "Arial-Bold" => Some("Helvetica-Bold"),
        "Arial-BoldItalic" => Some("Helvetica-BoldOblique"),
        "Arial-Italic" => Some("Helvetica-Oblique"),
        "ArialMT" => Some("Helvetica"),
        "Arial-BoldItalicMT" => Some("Helvetica-BoldOblique"),
        "Arial-BoldMT" => Some("Helvetica-Bold"),
        "Arial-ItalicMT" => Some("Helvetica-Oblique"),
        "Arial-BoldItalicMT-BoldItalic" => Some("Helvetica-BoldOblique"),
        "Arial-BoldMT-Bold" => Some("Helvetica-Bold"),
        "Arial-ItalicMT-Italic" => Some("Helvetica-Oblique"),
        "ArialUnicodeMS" => Some("Helvetica"),
        "ArialUnicodeMS-Bold" => Some("Helvetica-Bold"),
        "ArialUnicodeMS-BoldItalic" => Some("Helvetica-BoldOblique"),
        "ArialUnicodeMS-Italic" => Some("Helvetica-Oblique"),
        "Courier-BoldItalic" => Some("Courier-BoldOblique"),
        "Courier-Italic" => Some("Courier-Oblique"),
        "CourierNew" => Some("Courier"),
        "CourierNew-Bold" => Some("Courier-Bold"),
        "CourierNew-BoldItalic" => Some("Courier-BoldOblique"),
        "CourierNew-Italic" => Some("Courier-Oblique"),
        "CourierNewPS-BoldItalicMT" => Some("Courier-BoldOblique"),
        "CourierNewPS-BoldMT" => Some("Courier-Bold"),
        "CourierNewPS-ItalicMT" => Some("Courier-Oblique"),
        "CourierNewPSMT" => Some("Courier"),
        "Helvetica-BoldItalic" => Some("Helvetica-BoldOblique"),
        "Helvetica-Italic" => Some("Helvetica-Oblique"),
        "HelveticaLTStd-Bold" => Some("Helvetica-Bold"),
        "Symbol-Bold" => Some("Symbol"),
        "Symbol-BoldItalic" => Some("Symbol"),
        "Symbol-Italic" => Some("Symbol"),
        "TimesNewRoman" => Some("Times-Roman"),
        "TimesNewRoman-Bold" => Some("Times-Bold"),
        "TimesNewRoman-BoldItalic" => Some("Times-BoldItalic"),
        "TimesNewRoman-Italic" => Some("Times-Italic"),
        "TimesNewRomanPS" => Some("Times-Roman"),
        "TimesNewRomanPS-Bold" => Some("Times-Bold"),
        "TimesNewRomanPS-BoldItalic" => Some("Times-BoldItalic"),
        "TimesNewRomanPS-BoldItalicMT" => Some("Times-BoldItalic"),
        "TimesNewRomanPS-BoldMT" => Some("Times-Bold"),
        "TimesNewRomanPS-Italic" => Some("Times-Italic"),
        "TimesNewRomanPS-ItalicMT" => Some("Times-Italic"),
        "TimesNewRomanPSMT" => Some("Times-Roman"),
        "TimesNewRomanPSMT-Bold" => Some("Times-Bold"),
        "TimesNewRomanPSMT-BoldItalic" => Some("Times-BoldItalic"),
        "TimesNewRomanPSMT-Italic" => Some("Times-Italic"),
        "Calibri" => Some("Helvetica"),
        "Calibri-Bold" => Some("Helvetica-Bold"),
        "Calibri-BoldItalic" => Some("Helvetica-BoldOblique"),
        "Calibri-Italic" => Some("Helvetica-Oblique"),
        "CenturyGothic" => Some("Helvetica"),
        "CenturyGothic-Bold" => Some("Helvetica-Bold"),
        "CenturyGothic-BoldItalic" => Some("Helvetica-BoldOblique"),
        "CenturyGothic-Italic" => Some("Helvetica-Oblique"),
        "ComicSansMS" => Some("Comic Sans MS"),
        "ComicSansMS-Bold" => Some("Comic Sans MS-Bold"),
        "ComicSansMS-BoldItalic" => Some("Comic Sans MS-BoldItalic"),
        "ComicSansMS-Italic" => Some("Comic Sans MS-Italic"),
        "GillSansMT" => Some("Helvetica"),
        "GillSansMT-Bold" => Some("Helvetica-Bold"),
        "GillSansMT-BoldItalic" => Some("Helvetica-BoldOblique"),
        "GillSansMT-Italic" => Some("Helvetica-Oblique"),
        "Impact" => Some("Helvetica"),
        "ItcSymbol-Bold" => Some("Helvetica-Bold"),
        "ItcSymbol-BoldItalic" => Some("Helvetica-BoldOblique"),
        "ItcSymbol-Book" => Some("Helvetica"),
        "ItcSymbol-BookItalic" => Some("Helvetica-Oblique"),
        "ItcSymbol-Medium" => Some("Helvetica"),
        "ItcSymbol-MediumItalic" => Some("Helvetica-Oblique"),
        "LucidaConsole" => Some("Courier"),
        "LucidaConsole-Bold" => Some("Courier-Bold"),
        "LucidaConsole-BoldItalic" => Some("Courier-BoldOblique"),
        "LucidaConsole-Italic" => Some("Courier-Oblique"),
        "LucidaSans-Demi" => Some("Helvetica-Bold"),
        "MS-Gothic" => Some("MS Gothic"),
        "MS-Gothic-Bold" => Some("MS Gothic-Bold"),
        "MS-Gothic-BoldItalic" => Some("MS Gothic-BoldItalic"),
        "MS-Gothic-Italic" => Some("MS Gothic-Italic"),
        "MS-Mincho" => Some("MS Mincho"),
        "MS-Mincho-Bold" => Some("MS Mincho-Bold"),
        "MS-Mincho-BoldItalic" => Some("MS Mincho-BoldItalic"),
        "MS-Mincho-Italic" => Some("MS Mincho-Italic"),
        "MS-PGothic" => Some("MS PGothic"),
        "MS-PGothic-Bold" => Some("MS PGothic-Bold"),
        "MS-PGothic-BoldItalic" => Some("MS PGothic-BoldItalic"),
        "MS-PGothic-Italic" => Some("MS PGothic-Italic"),
        "MS-PMincho" => Some("MS PMincho"),
        "MS-PMincho-Bold" => Some("MS PMincho-Bold"),
        "MS-PMincho-BoldItalic" => Some("MS PMincho-BoldItalic"),
        "MS-PMincho-Italic" => Some("MS PMincho-Italic"),
        "NuptialScript" => Some("Times-Italic"),
        "SegoeUISymbol" => Some("Helvetica"),
        "TrebuchetMS" => Some("Helvetica"),
        "TrebuchetMS-Bold" => Some("Helvetica-Bold"),
        "TrebuchetMS-BoldItalic" => Some("Helvetica-BoldOblique"),
        "TrebuchetMS-Italic" => Some("Helvetica-Oblique"),
        _ => None,
    }
}
/// pdf.js name-based serif test (the Font constructor): run each
/// plus-separated part of the base name through the standard/non-standard
/// font aliases, take the family before the first dash, and look it up in the
/// serif table.  Only consulted when the font has a descriptor.
fn pdfjs_serif_name(base_name: &str) -> bool {
    base_name.split('+').any(|part| {
        let normalized: String = part
            .replace([',', '_'], "-")
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        let mapped = pdfjs_font_name_alias(&normalized).unwrap_or(normalized.as_str());
        let family = mapped.split('-').next().unwrap_or(mapped);
        PDFJS_SERIF_FAMILIES.contains(&family)
    })
}

/// Whether a family name resolves to one of pdfium's built-in standard fonts
/// (cfx_standardfont.cpp:78-160): the fourteen base faces plus the alternate
/// spellings Arial*, CourierNew*, TimesNewRoman* and SymbolMT map onto them.
fn is_standard_family(normalized_family: &str) -> bool {
    const STEMS: &[&str] = &[
        "courier",
        "couriernew",
        "helvetica",
        "times",
        "timesnewroman",
        "symbol",
        "symbolmt",
        "zapfdingbats",
        "arial",
    ];
    STEMS.iter().any(|stem| normalized_family.starts_with(stem))
}

/// The built-in family a standard-14 spelling maps onto
/// (cfx_standardfont.cpp:73-160): Arial*, CourierNew* and TimesNewRoman* are
/// the same faces as Helvetica, Courier and Times.
fn canonical_standard_family(normalized_family: &str) -> Option<&'static str> {
    if normalized_family.starts_with("courier") {
        return Some("Courier");
    }
    if normalized_family.starts_with("helvetica") || normalized_family.starts_with("arial") {
        return Some("Helvetica");
    }
    if normalized_family.starts_with("times") {
        return Some("Times");
    }
    if normalized_family.starts_with("symbol") {
        return Some("Symbol");
    }
    if normalized_family.starts_with("zapfdingbats") {
        return Some("ZapfDingbats");
    }
    None
}

fn is_cjk_family(normalized_family: &str) -> bool {
    // Known CJK family names: Song/Kai/Fang are brush or song style,
    // Hei/YaHei/Gothic are sans, Mincho/Batang are the Japanese and Korean
    // song faces.  The style itself now comes from the font descriptor's
    // /Flags (see FontRequest), matching pdf.js; this table only decides
    // whether the western generic faces can be skipped.
    const SERIF: &[&str] = &[
        "simsun",
        "nsimsun",
        "stsong",
        "stzhongsong",
        "song",
        "sung",
        "stkaiti",
        "kaiti",
        "stfangsong",
        "fangsong",
        "ming",
        "uming",
        "mincho",
        "batang",
        "myeongjo",
    ];
    const SANS: &[&str] = &[
        "simhei",
        "stxihei",
        "heiti",
        "microsoftyahei",
        "yahei",
        "msung",
        "hei",
        "gulim",
        "dotum",
        "malgun",
        "meiryo",
        "nanum",
    ];
    SERIF
        .iter()
        .chain(SANS)
        .any(|alias| normalized_family.contains(alias))
        || is_japanese_family(normalized_family)
}

/// Whether a normalized family name is one of the Japanese faces pdfium's
/// Linux table knows (`GetJapanesePreference`, fx_linux_impl.cpp:59-79).
fn is_japanese_family(normalized_family: &str) -> bool {
    const NAMES: &[&str] = &[
        "msgothic",
        "mspgothic",
        "msmincho",
        "mspmincho",
        "takaogothic",
        "takaopgothic",
        "takaomincho",
        "takaopmincho",
        "ipagothic",
        "ipapgothic",
        "ipamincho",
        "ipapmincho",
        "vlgothic",
        "vlpgothic",
        "kochigothic",
        "kochimincho",
        "yugothic",
        "yumincho",
        "gothicbbb",
        "meiryo",
        "hiragino",
        "osaka",
    ];
    NAMES.iter().any(|alias| normalized_family.contains(alias))
}

/// The Linux faces pdfium falls back to for a CJK family name
/// (core/fxge/linux/fx_linux_impl.cpp:36-57): the Japanese table is picked by
/// the requested face (Mincho vs Gothic, proportional forms first), the
/// Chinese and Korean lists are flat.
fn linux_cjk_aliases(charset: CjkCharset, normalized_family: &str) -> &'static [&'static str] {
    const JP_PGOTHIC: &[&str] = &["TakaoPGothic", "VL PGothic", "IPAPGothic", "VL Gothic"];
    const JP_GOTHIC: &[&str] = &["TakaoGothic", "VL Gothic", "IPAGothic", "Kochi Gothic"];
    const JP_PMINCHO: &[&str] = &["TakaoPMincho", "IPAPMincho", "VL Gothic", "Kochi Mincho"];
    const JP_MINCHO: &[&str] = &["TakaoMincho", "IPAMincho", "VL Gothic", "Kochi Mincho"];
    const GB: &[&str] = &[
        "AR PL UMing CN Light",
        "WenQuanYi Micro Hei",
        "AR PL UKai CN",
    ];
    const B5: &[&str] = &[
        "AR PL UMing TW Light",
        "WenQuanYi Micro Hei",
        "AR PL UKai TW",
    ];
    const HG: &[&str] = &["UnDotum"];
    // The table is chosen by the font's charset, not by its name
    // (fx_linux_impl.cpp:92-143 switches on FX_Charset).
    match charset {
        CjkCharset::Gb => return GB,
        CjkCharset::Big5 => return B5,
        CjkCharset::Hangul => return HG,
        CjkCharset::Japan | CjkCharset::None => {}
    }
    if is_japanese_family(normalized_family) {
        if normalized_family.contains("pgothic") {
            return JP_PGOTHIC;
        }
        if normalized_family.contains("gothic") {
            return JP_GOTHIC;
        }
        if normalized_family.contains("pmincho") {
            return JP_PMINCHO;
        }
        return JP_MINCHO;
    }
    if [
        "simsun", "nsimsun", "stsong", "song", "sung", "simhei", "heiti", "yahei", "fangsong",
    ]
    .iter()
    .any(|alias| normalized_family.contains(alias))
    {
        return GB;
    }
    if ["ming", "uming", "kai", "ukai"]
        .iter()
        .any(|alias| normalized_family.contains(alias))
    {
        return B5;
    }
    if ["batang", "gulim", "dotum", "malgun", "nanum", "undotum"]
        .iter()
        .any(|alias| normalized_family.contains(alias))
    {
        return HG;
    }
    &[]
}

/// Ranks an installed face as a CJK fallback for the requested style.
/// Lower is better; `None` marks the face as not CJK-capable.
fn cjk_fallback_score(normalized_face: &str, prefer_serif: bool) -> Option<u8> {
    if normalized_face.contains("cjk") {
        let style_matches = (prefer_serif && normalized_face.contains("serif"))
            || (!prefer_serif && normalized_face.contains("sans"));
        return Some(if style_matches { 0 } else { 1 });
    }
    for marker in [
        "sourcehan",
        "sourcehanserif",
        "sourcehansans",
        "wenquanyi",
        "ukai",
        "uming",
        "arpl",
        "pingfang",
        "songti",
        "heiti",
        "hiragino",
        "kaiti",
        "stsong",
        "stkaiti",
        "yumincho",
        "yugothic",
        "meiryo",
    ] {
        if normalized_face.contains(marker) {
            return Some(2);
        }
    }
    None
}

fn normalize_name(name: &str) -> String {
    name.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn environment_config() -> (Vec<PathBuf>, bool, bool) {
    let directories = std::env::var_os("TORCULAR_FONT_DIRS")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let system = std::env::var("TORCULAR_SYSTEM_FONTS")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let bundled = std::env::var("TORCULAR_BUNDLED_FONTS")
        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    (directories, system, bundled)
}

fn system_font_directories() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut paths = Vec::new();
    #[cfg(target_os = "linux")]
    {
        paths.push(PathBuf::from("/usr/share/fonts"));
        paths.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(PathBuf::from(&home).join(".fonts"));
            paths.push(PathBuf::from(&home).join(".local/share/fonts"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        paths.push(PathBuf::from("/System/Library/Fonts"));
        paths.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(PathBuf::from(home).join("Library/Fonts"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(root) = std::env::var_os("WINDIR") {
            paths.push(PathBuf::from(root).join("Fonts"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
    }
    paths
}

#[cfg(test)]
mod mm_font_probe {
    /// The generic substitute faces are Type 1 programs: the parser must reach
    /// their charstrings, or every glyph of a non-standard ANSI name would
    /// paint nothing (they are addressed by name, not by a charmap).
    #[test]
    fn generic_type1_faces_expose_their_glyphs() {
        for data in [
            &include_bytes!("../data/fonts/FoxitSansMM.t1")[..],
            &include_bytes!("../data/fonts/FoxitSerifMM.t1")[..],
        ] {
            let font = stet_fonts::type1_parser::parse_type1(data).expect("Type 1 program");
            assert!(font.charstrings.len() > 200, "{}", font.charstrings.len());
            assert!(font.charstrings.contains_key("T"));
            assert_eq!(font.encoding.get(84).map(String::as_str), Some("T"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_font_parses_subset_style_and_family() {
        let request = FontRequest::from_base_font("ABCDEE+Calibri,Italic");
        assert_eq!(request.family, "Calibri");
        assert!(request.italic);
        assert!(!request.bold);
        assert!(!request.serif);

        let request = FontRequest::from_base_font("TimesNewRomanPS-BoldMT");
        assert_eq!(request.family, "TimesNewRomanPS");
        assert!(request.bold);
        assert!(request.serif);

        // pdfium takes the monospace class from the descriptor's /Flags only;
        // a name is not consulted (cfx_fontmapper.cpp GetPitchFamilyFromFlags).
        let request = FontRequest::from_base_font("LiberationMono-BoldItalic");
        assert!(request.bold);
        assert!(request.italic);
        assert!(!request.monospace);
        assert!(
            FontRequest::from_base_font_with_flags("LiberationMono", Some(1)).monospace,
            "the FixedPitch bit"
        );
        assert!(
            FontRequest::from_base_font("CourierNew").monospace,
            "Courier is a base face"
        );
    }

    #[test]
    fn cjk_fonts_take_the_generic_from_the_descriptor_flags() {
        // pdf.js's serif table has no CJK names, so SimSun/STKaiti with the
        // usual /Flags 32 (Nonsymbolic) fall back to sans-serif; only the
        // Serif bit makes them serif.
        for name in ["ABCDEE+SimSun", "STKaiti"] {
            assert!(!FontRequest::from_base_font(name).serif, "{name}");
            assert!(
                FontRequest::from_base_font_with_flags(name, Some(32)).serif == false,
                "{name}"
            );
            assert!(
                FontRequest::from_base_font_with_flags(name, Some(0x22)).serif,
                "{name}"
            );
        }
        // Western families keep the name path: pdf.js maps TimesNewRomanPS to
        // Times-Roman through getNonStdFontMap.
        assert!(FontRequest::from_base_font("TimesNewRomanPS-BoldMT").serif);
        // 32 is Nonsymbolic only; the Serif bit is what makes it Roman.
        assert!(!FontRequest::from_base_font_with_flags("Baskerville", Some(32)).serif);
        assert!(FontRequest::from_base_font_with_flags("Baskerville", Some(0x22)).serif);
    }

    #[test]
    fn host_fonts_resolve_before_bundled_faces() {
        let data = include_bytes!("../data/fonts/LiberationSans-Regular.ttf").to_vec();
        let search = FontSearch::with_host_fonts(vec![
            HostFont {
                family: "SimSun".to_string(),
                data: data.clone(),
                bold: false,
                italic: false,
            },
            HostFont {
                family: "Liberation Sans".to_string(),
                data,
                bold: false,
                italic: false,
            },
        ]);
        let host = search
            .resolve(&FontRequest::from_base_font("ABCDEE+SimSun"))
            .expect("host CJK family");
        assert!(matches!(host.source, SubstituteSource::Host));
        assert_eq!(host.family, "SimSun");

        // An embedder-supplied family also wins over the bundled face with
        // the same name, so a browser can replace a fallback wholesale.
        let sans = search
            .resolve(&FontRequest::from_base_font("LiberationSans"))
            .expect("host Liberation Sans");
        assert_eq!(sans.family, "Liberation Sans");
        assert!(matches!(sans.source, SubstituteSource::Host));
    }

    #[test]
    fn bundled_sans_matches_arial_metrics() {
        let search = FontSearch::bundled();
        let request = FontRequest::from_base_font("LiberationSans");
        let font = search.resolve(&request).expect("bundled substitute");
        assert_eq!(font.family, "Liberation Sans");
        assert!(!font.synthetic_italic);
        // Liberation Sans Italic is metric-compatible with Helvetica Italic.
        let f = font.width('f').expect("f width");
        let i = font.width('i').expect("i width");
        assert!((f - 277.832).abs() < 0.01, "f={f}");
        assert!((i - 222.168).abs() < 0.01, "i={i}");
    }

    #[test]
    fn substitute_supplies_advances_when_widths_are_absent() {
        let search = FontSearch::bundled();
        let substitute = search
            .resolve(&FontRequest::from_base_font("LiberationSans"))
            .expect("substitute");
        println!("resolved family: {:?}", substitute.family);
        let font = crate::Font {
            base_name: "LiberationSans".into(),
            simple_text: [(b'f', "f".into()), (b'i', "i".into())]
                .into_iter()
                .collect(),
            substitute: Some(substitute),
            ..crate::Font::default()
        };
        println!("width f = {}", font.width(u32::from(b'f')));
        assert!((font.width(u32::from(b'f')) - 277.832).abs() < 0.01);
        assert!((font.width(u32::from(b'i')) - 222.168).abs() < 0.01);
    }

    #[test]
    fn configured_directory_is_searched_before_bundled_fonts() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let directory = std::env::temp_dir().join(format!(
            "torcular-font-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("temp font directory");
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("data/fonts/LiberationSerif-Italic.ttf");
        let target = directory.join("LiberationSerif-Italic.ttf");
        std::fs::copy(source, &target).expect("copy font");

        let search = FontSearch::new(vec![directory.clone()], false, true);
        let font = search
            .resolve(&FontRequest::from_base_font("Liberation Serif-Italic"))
            .expect("configured font");
        assert!(matches!(font.source, SubstituteSource::ConfigDirectory(_)));
        assert_eq!(font.family, "Liberation Serif");
        assert!(!font.synthetic_italic);

        std::fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn bundled_selection_respects_style_and_family() {
        let search = FontSearch::bundled();
        let sans = search
            .resolve(&FontRequest::from_base_font("Arial-Bold"))
            .expect("sans");
        assert_eq!(sans.family, "Helvetica");
        assert!(!sans.synthetic_bold);
        assert!(sans.cff_font().is_some());

        let serif = search
            .resolve(&FontRequest::from_base_font("Times-Italic"))
            .expect("serif");
        assert_eq!(serif.family, "Times");
        assert!(!serif.synthetic_italic);

        let mono = search
            .resolve(&FontRequest::from_base_font("Courier"))
            .expect("mono");
        assert_eq!(mono.family, "Courier");
    }

    #[test]
    fn japanese_families_follow_pdfiums_linux_alias_table() {
        // core/fxge/linux/fx_linux_impl.cpp:36-41: MS Mincho -> TakaoMincho,
        // IPAMincho, ...; MS Gothic -> TakaoGothic, ...  A Japanese /BaseFont
        // (or a Japan1 CID font, which font.rs requests as `MS Mincho`) must
        // not fall through to a Latin face.
        assert_eq!(
            linux_cjk_aliases(CjkCharset::Japan, "msmincho")[0],
            "TakaoMincho"
        );
        assert_eq!(
            linux_cjk_aliases(CjkCharset::Japan, "mspmincho")[0],
            "TakaoPMincho"
        );
        assert_eq!(
            linux_cjk_aliases(CjkCharset::Japan, "msgothic")[0],
            "TakaoGothic"
        );
        assert_eq!(
            linux_cjk_aliases(CjkCharset::Japan, "mspgothic")[0],
            "TakaoPGothic"
        );
        assert!(is_cjk_family("msmincho"));
        assert!(is_cjk_family("msgothic"));
        assert!(is_cjk_family("yumincho"));
        // A western face whose name merely ends in "Gothic" keeps the
        // generic list: it must not borrow the Japanese alias table.
        assert!(!is_cjk_family("centurygothic"));
        assert!(linux_cjk_aliases(CjkCharset::None, "centurygothic").is_empty());

        // A CJK name only takes the CJK path when the font's encoding is a
        // CJK CMap (Font::resolve_substitute sets this from /Encoding and the
        // CID ordering); a bare name is ANSI.
        let mut request = FontRequest::from_base_font("MS Mincho");
        request.cjk = CjkCharset::Japan;
        let candidates = request.candidates();
        let takao = candidates
            .iter()
            .position(|name| name == "TakaoMincho")
            .unwrap_or_else(|| panic!("MS Mincho candidates: {candidates:?}"));
        let noto = candidates
            .iter()
            .position(|name| name == "Noto Serif CJK SC")
            .unwrap_or_else(|| panic!("MS Mincho candidates: {candidates:?}"));
        assert!(
            takao < noto,
            "pdfium's Linux faces come first: {candidates:?}"
        );
    }

    #[test]
    fn macos_cjk_family_names_score_as_cjk_fallbacks() {
        for face in [
            "PingFang SC",
            "Songti SC",
            "Heiti SC",
            "Hiragino Sans GB",
            "Hiragino Mincho ProN",
            "Kaiti SC",
        ] {
            assert!(
                cjk_fallback_score(&normalize_name(face), true).is_some(),
                "{face} should rank as a CJK fallback"
            );
        }
    }

    #[test]
    fn cjk_family_aliases_resolve_to_installed_cjk_faces() {
        // The CLI search includes installed system fonts; the bundled package
        // has no CJK faces, so this test needs the environment scan.  A system
        // with no CJK-capable face at all legitimately falls back to the
        // western generic face (pdfium's folder lookup does the same).
        let search = FontSearch::from_environment();
        let mut probe = FontRequest::from_base_font("STKaiti");
        probe.cjk = CjkCharset::Gb;
        let Some(probe_face) = search.resolve(&probe) else {
            return;
        };
        let probe_name = normalize_name(&probe_face.family);
        if cjk_fallback_score(&probe_name, true).is_none()
            && cjk_fallback_score(&probe_name, false).is_none()
        {
            return;
        }
        for family in [
            "STKaiti",
            "SimSun",
            "KaiTi",
            "SimHei",
            "MS Mincho",
            "MS Gothic",
            "Yu Mincho",
        ] {
            let mut request = FontRequest::from_base_font(family);
            request.cjk = if family.contains("Mincho") || family.contains("Gothic") {
                CjkCharset::Japan
            } else {
                CjkCharset::Gb
            };
            let resolved = search.resolve(&request);
            let font = resolved.unwrap_or_else(|| panic!("{family} did not resolve"));
            let normalized = normalize_name(&font.family);
            assert!(
                cjk_fallback_score(&normalized, true).is_some()
                    || cjk_fallback_score(&normalized, false).is_some(),
                "{family} resolved to non-CJK face {}",
                font.family
            );
        }
    }
}
