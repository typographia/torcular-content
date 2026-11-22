//! UAX #14 line breaking for FreeText rich text.
//!
//! Ported from the pdfium rich-text layout that the reference build uses:
//! BreakClassOf xrefs pdfium::unicode::GetBreakProperty (a table generated
//! from fx_ucddata.inc), and BreakOpportunities walks the
//! GetLineBreakTypeFromPair pair table with the LB7/LB8/LB9/LB18 context
//! rules (core/fpdfdoc/cpdf_richtextlayout.cpp:231-291).  The tables
//! themselves are in rich_break_tables.rs, generated from the pinned
//! reference by tools/gen-rich-break-tables.py; this module holds the rules.

#[path = "rich_break_tables.rs"]
mod tables;

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use tables::{BREAK_RANGES, PAIR_TABLE};

/// UAX #14 line-break class.  The discriminants are the pair-table row and
/// column order (pdfium BreakProperty), so the generated table indexes are
/// meaningful.
// Every class is a pair-table row and column even when the pinned UCD data
// never assigns it (CB is unused there), so keep the full set.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum BreakClass {
    Op = 0,
    Cl,
    Qu,
    Gl,
    Ns,
    Ex,
    Sy,
    Is,
    Pr,
    Po,
    Nu,
    Al,
    Id,
    In,
    Hy,
    Ba,
    Bb,
    B2,
    Zw,
    Cm,
    Wj,
    H2,
    H3,
    Jl,
    Jv,
    Jt,
    Bk,
    Cr,
    Lf,
    Nl,
    Sa,
    Sg,
    Cb,
    Xx,
    Ai,
    Sp,
    /// Unassigned code point in the pinned table (kNONE).
    None,
    Tb,
}

/// pdfium LineBreakType: the result of one pair-table lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BreakType {
    Unknown,
    Direct,
    Indirect,
    CommonIndirect,
    CommonProhibited,
    Prohibited,
}

/// IsSpace in the reference: break opportunities are created after these.
/// NBSP is included on purpose (pdfium does; UAX #14 would call it GL), and
/// the plate width ignores them when they trail a line.
pub(super) fn is_space(character: char) -> bool {
    matches!(character, ' ' | '\u{00A0}' | '\u{3000}')
}

fn is_variation_selector(codepoint: u32) -> bool {
    (0xFE00..=0xFE0F).contains(&codepoint) || (0xE0100..=0xE01EF).contains(&codepoint)
}

fn is_mark(character: char) -> bool {
    matches!(
        character.general_category(),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// UAX #14 class of one character (BreakClassOf).
fn break_class(character: char) -> BreakClass {
    let codepoint = character as u32;
    if codepoint > 0xFFFF {
        // The reference has no table beyond the BMP; emoji blocks are ID.
        return if (0x1F000..=0x1FAFF).contains(&codepoint) {
            BreakClass::Id
        } else {
            BreakClass::Al
        };
    }
    let index = BREAK_RANGES.partition_point(|&(start, _)| start <= codepoint);
    BREAK_RANGES[index - 1].1
}

fn pair(before: BreakClass, next: BreakClass) -> BreakType {
    PAIR_TABLE[before as usize][next as usize]
}

/// Grapheme starts as the reference computes them (GraphemeStarts): a
/// combining mark, variation selector, ZWJ, or the character after a ZWJ
/// extends the previous cluster.  Used both for LB9 attachment and for the
/// fallback break inside an over-wide word.
pub(super) fn grapheme_starts(text: &[char]) -> Vec<bool> {
    let mut starts = vec![true; text.len()];
    let mut after_zwj = false;
    for (index, &character) in text.iter().enumerate() {
        let extends = index > 0
            && (is_mark(character)
                || is_variation_selector(character as u32)
                || character == '\u{200D}'
                || after_zwj);
        starts[index] = !extends;
        after_zwj = character == '\u{200D}';
    }
    starts
}

/// One bool per character: may a line start here?  This is the reference
/// BreakOpportunities loop: LB7 (never before a mark or a space), LB18
/// (break after a run of spaces), LB8 (after ZW) and the pair table.
pub(super) fn break_opportunities(text: &[char]) -> Vec<bool> {
    let length = text.len();
    let mut opportunities = vec![false; length];
    if length == 0 {
        return opportunities;
    }
    let graphemes = grapheme_starts(text);

    // LB9: marks and ZW attach to the preceding class.  At the start of the
    // text there is no base, so they resolve to AL.
    let mut classes = vec![BreakClass::Al; length];
    for index in 0..length {
        let mut class = break_class(text[index]);
        if index > 0 && !graphemes[index] {
            class = classes[index - 1];
        } else if class == BreakClass::Cm || class == BreakClass::Zw {
            class = if index > 0 {
                classes[index - 1]
            } else {
                BreakClass::Al
            };
        }
        classes[index] = class;
    }

    for index in 1..length {
        if !graphemes[index] || is_space(text[index]) {
            continue; // LB7
        }
        // The class before the spaces, if any (LB18).
        let mut before_index = index;
        let mut spaces = false;
        while before_index > 0 && is_space(text[before_index - 1]) {
            before_index -= 1;
            spaces = true;
        }
        if before_index == 0 {
            opportunities[index] = spaces; // leading spaces: break after them
            continue;
        }
        let before = classes[before_index - 1];
        if before == BreakClass::Zw {
            opportunities[index] = true; // LB8
            continue;
        }
        match pair(before, classes[index]) {
            BreakType::Direct => opportunities[index] = true,
            BreakType::Indirect | BreakType::CommonIndirect | BreakType::Unknown => {
                opportunities[index] = spaces
            }
            BreakType::Prohibited | BreakType::CommonProhibited => {}
        }
    }
    opportunities
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opportunities(text: &str) -> Vec<bool> {
        let characters: Vec<char> = text.chars().collect();
        break_opportunities(&characters)
    }

    #[test]
    fn classes_match_the_reference_table() {
        assert_eq!(break_class('A'), BreakClass::Al);
        assert_eq!(break_class('0'), BreakClass::Nu);
        assert_eq!(break_class('('), BreakClass::Op);
        assert_eq!(break_class(')'), BreakClass::Cl);
        assert_eq!(break_class(','), BreakClass::Is);
        assert_eq!(break_class('-'), BreakClass::Hy);
        assert_eq!(break_class(' '), BreakClass::Sp);
        assert_eq!(break_class('\u{00A0}'), BreakClass::Gl);
        assert_eq!(break_class('\u{3002}'), BreakClass::Cl);
        assert_eq!(break_class('\u{4E2D}'), BreakClass::Id);
        assert_eq!(break_class('\u{AC00}'), BreakClass::H2);
        assert_eq!(break_class('\u{1F600}'), BreakClass::Id);
        assert_eq!(break_class('\u{10348}'), BreakClass::Al);
    }

    #[test]
    fn latin_breaks_only_after_spaces() {
        assert_eq!(
            opportunities("abc def"),
            [false, false, false, false, true, false, false]
        );
        // NBSP behaves like a space in the reference.
        assert_eq!(opportunities("a\u{00A0}b"), [false, false, true]);
    }

    #[test]
    fn ideographs_break_between_each_other() {
        assert_eq!(
            opportunities("\u{4E2D}\u{6587}\u{4E2D}"),
            [false, true, true]
        );
    }

    #[test]
    fn kinsoku_punctuation_stays_on_its_side() {
        // The hand-written subset this replaced: closing punctuation never
        // starts a line, opening punctuation never ends one.
        const CLOSING: &[char] = &[
            '\u{3001}', '\u{3002}', '\u{FF0C}', '\u{FF0E}', '\u{FF1A}', '\u{FF1B}', '\u{FF1F}',
            '\u{FF01}', '\u{FF09}', '\u{3011}', '\u{300D}', '\u{300F}', '\u{3009}', '\u{300B}',
            '\u{3015}', '\u{FF3D}', '\u{201D}', '\u{2019}',
        ];
        for &closing in CLOSING {
            let text: Vec<char> = ['\u{4E2D}', closing].to_vec();
            assert_eq!(
                break_opportunities(&text),
                [false, false],
                "before {closing:?}"
            );
        }
        const OPENING: &[char] = &[
            '\u{FF08}', '\u{3010}', '\u{300C}', '\u{300E}', '\u{3008}', '\u{300A}', '\u{3014}',
            '\u{FF5B}', '\u{FF3B}', '\u{201C}', '\u{2018}',
        ];
        for &opening in OPENING {
            let text: Vec<char> = [opening, '\u{4E2D}'].to_vec();
            assert_eq!(
                break_opportunities(&text),
                [false, false],
                "after {opening:?}"
            );
        }
    }

    #[test]
    fn hyphens_and_slashes_break_after() {
        // BA and SY are direct breaks only when something follows.
        assert_eq!(opportunities("co-op"), [false, false, false, true, false]);
        assert_eq!(opportunities("a/b"), [false, false, true]);
    }

    #[test]
    fn marks_and_joiners_never_start_a_line() {
        let text = ['a', '\u{0301}', 'b'];
        assert_eq!(grapheme_starts(&text), [true, false, true]);
        assert_eq!(break_opportunities(&text), [false, false, false]);

        let text = ['a', '\u{200D}', '\u{4E2D}'];
        assert_eq!(grapheme_starts(&text), [true, false, false]);
        assert_eq!(break_opportunities(&text), [false, false, false]);

        let text = ['a', '\u{FE0F}', 'b'];
        assert_eq!(grapheme_starts(&text), [true, false, true]);
        assert_eq!(break_opportunities(&text), [false, false, false]);
    }

    #[test]
    fn no_break_after_an_opening_bracket_or_before_a_closing_one() {
        assert_eq!(opportunities("(a)"), [false, false, false]);
        assert_eq!(opportunities("\u{FF08}A\u{FF09}"), [false, false, false]);
    }
}
