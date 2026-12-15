//! Fallback families and glyph boxes.

use super::*;

pub(crate) const MAX_TYPE3_PARSE_DEPTH: usize = 4;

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
pub(crate) fn fallback_glyph_bbox(ch: char) -> Option<[f64; 4]> {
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
