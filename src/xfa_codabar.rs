//! Codabar symbol encoder for XFA barcode widgets (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns a value plus its start/end delimiters into the module string, and
//! the painter (`crate::xfa_marks::codabar_ops`) owns the module and
//! quiet-zone geometry.
//!
//! Reference:
//! - Codabar (USS Codabar / AIM USD-4) encodes digits and `-$:/.+` with seven
//!   elements per character (four bars, three spaces), a wide element where
//!   the character's bit is set, and a narrow inter-character space.  The
//!   symbol must start and end with one of A-D (aliases T=A, N=B, *=C, E=D).
//! - pdfium's `kOnedCodaAlphabet`, `kOnedCodaCharacterEncoding` and
//!   `CBC_OnedCodaBarWriter::Encode`
//!   (fxbarcode/oned/BC_OnedCodaBarWriter.cpp:36-44,153-200) are the source
//!   of the table, the delimiter aliases and the width expansion;
//!   `BC_OnedCodaBarWriter_unittest.cpp:15-66` pins the exact module strings.
//!   The XFA type `"codabar"` maps to `BC_TYPE::kCodabar`
//!   (xfa/fxfa/cxfa_ffbarcode.cpp:46).
//! - Defaults are start A, end B and wide/narrow ratio 2
//!   (BC_OnedCodaBarWriter.h:36-38).  XFA's `startChar`/`endChar` CData
//!   attributes override them and `wideNarrowRatio` accepts 2 or 3
//!   (cxfa_ffbarcode.cpp:184-190, BC_OnedCodaBarWriter.cpp:105-113).
//! - `CBC_Codabar::Encode` rejects an empty value before the writer runs
//!   (cbc_codabar.cpp:34-39), so an empty field paints nothing even though
//!   the raw writer would encode a bare start/stop pair.
//!
//! The ISO quiet zone is applied by the painter; pdfium's 1D writer stretches
//! the symbol across the widget with no quiet zone (BC_OneDimWriter.cpp:255-289),
//! the same deliberate difference as the other 1D symbologies.

/// Content characters in encoding-table order.
const ALPHABET: [char; 22] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '-', '$', ':', '/', '.', '+', 'A', 'B', 'C',
    'D', 'T', 'N',
];

/// Seven-element masks: bit set means a wide element (MSB first).
const ENCODING: [u8; 22] = [
    0x03, 0x06, 0x09, 0x60, 0x12, 0x42, 0x21, 0x24, 0x30, 0x48, 0x0C, 0x18, 0x45, 0x51, 0x54, 0x15,
    0x1A, 0x29, 0x0B, 0x0E, 0x1A, 0x29,
];

/// Start/end delimiters pdfium accepts (after case folding).
const DELIMITERS: [char; 8] = ['A', 'B', 'C', 'D', 'T', 'N', '*', 'E'];

/// Default start delimiter.
pub const DEFAULT_START: char = 'A';
/// Default end delimiter.
pub const DEFAULT_END: char = 'B';
/// Default wide-to-narrow element ratio.
pub const DEFAULT_WIDE_NARROW_RATIO: u8 = 2;
/// ISO quiet zone on each side of the symbol, in modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// A rendered Codabar symbol: one `bool` per module, dark = bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodabarSymbol {
    modules: Vec<bool>,
}

impl CodabarSymbol {
    /// Symbol width in modules, quiet zone excluded.
    pub fn width(&self) -> usize {
        self.modules.len()
    }

    /// Whether the module at `index` is a bar.
    pub fn is_dark(&self, index: usize) -> bool {
        self.modules.get(index).copied().unwrap_or(false)
    }
}

/// Why a value could not be encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodabarError {
    Empty,
    NotCodabar(char),
    InvalidDelimiter(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for CodabarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotCodabar(ch) => {
                write!(f, "character {ch:?} is outside the Codabar alphabet")
            }
            Self::InvalidDelimiter(ch) => {
                write!(f, "delimiter {ch:?} is not one of A-D/T/N/*/E")
            }
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
        }
    }
}

/// Longest value accepted.  Codabar has no lower per-writer limit (unlike
/// Code 128/Code 39, which cap at 80), so this is pdfium's
/// `CBC_OneDimWriter::HasValidContentSize` guard: 8192 UTF-16 units.
pub const MAX_VALUE_CHARS: usize = 8192;

/// Normalises a delimiter: case folds, then maps T/N/*/E to A/B/C/D.  Returns
/// `None` for anything outside pdfium's delimiter set.
pub fn delimiter(ch: char) -> Option<char> {
    let upper = ch.to_ascii_uppercase();
    if !DELIMITERS.contains(&upper) {
        return None;
    }
    Some(match upper {
        'T' => 'A',
        'N' => 'B',
        '*' => 'C',
        'E' => 'D',
        other => other,
    })
}

/// Encodes `value` with the default delimiters and ratio.
pub fn encode(value: &str) -> Result<CodabarSymbol, CodabarError> {
    encode_with(value, DEFAULT_START, DEFAULT_END, DEFAULT_WIDE_NARROW_RATIO)
}

/// Encodes `value` between `start` and `end`.  Both delimiters must already
/// be normalised with [delimiter]; an empty value is rejected because
/// pdfium's XFA wrapper rejects it too.
pub fn encode_with(
    value: &str,
    start: char,
    end: char,
    ratio: u8,
) -> Result<CodabarSymbol, CodabarError> {
    if value.is_empty() {
        return Err(CodabarError::Empty);
    }
    if value.chars().count() > MAX_VALUE_CHARS {
        return Err(CodabarError::TooLong {
            length: value.chars().count(),
            limit: MAX_VALUE_CHARS,
        });
    }
    for ch in [start, end] {
        if !matches!(ch, 'A'..='D') {
            return Err(CodabarError::InvalidDelimiter(ch));
        }
    }
    let mut data = Vec::with_capacity(value.chars().count() + 2);
    data.push(start);
    for ch in value.chars() {
        let upper = ch.to_ascii_uppercase();
        if !ALPHABET[..16].contains(&upper) {
            return Err(CodabarError::NotCodabar(ch));
        }
        data.push(upper);
    }
    data.push(end);

    let ratio = if ratio == 3 { 3 } else { 2 };
    let mut modules = Vec::new();
    for (index, ch) in data.iter().enumerate() {
        let code = ENCODING[ALPHABET
            .iter()
            .position(|candidate| candidate == ch)
            .expect("delimiter or content character")];
        let mut dark = true;
        let mut counter = 0u8;
        let mut bit = 0;
        while bit < 7 {
            modules.push(dark);
            if (code >> (6 - bit)) & 1 == 0 || counter == ratio - 1 {
                dark = !dark;
                bit += 1;
                counter = 0;
            } else {
                counter += 1;
            }
        }
        if index + 1 < data.len() {
            modules.push(false);
        }
    }
    Ok(CodabarSymbol { modules })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(symbol: &CodabarSymbol) -> String {
        symbol
            .modules
            .iter()
            .map(|dark| if *dark { '#' } else { ' ' })
            .collect()
    }

    /// The module strings from pdfium's `BC_OnedCodaBarWriter_unittest.cpp`.
    #[test]
    fn encodes_pdfium_unittest_vectors() {
        let digits = concat!(
            "# ##  #  # ", // A start
            "# # ##  # ",  // 1
            "# #  # ## ",  // 2
            "##  # # # ",  // 3
            "#  #  # ##",  // B end
        );
        assert_eq!(render(&encode("123").expect("encode")), digits);

        let symbols = concat!(
            "# ##  #  # ", // A start
            "# #  ## # ",  // -
            "# ##  # # ",  // $
            "## ## ## # ", // .
            "## ## # ## ", // /
            "## # ## ## ", // :
            "# ## ## ## ", // +
            "#  #  # ##",  // B end
        );
        assert_eq!(render(&encode("-$./:+").expect("encode")), symbols);

        // The N/* delimiters are aliases for B and C.
        let aliased = concat!(
            "#  #  # ## ", // N (= B) start
            "## #  # # ",  // 9
            "#  ## # # ",  // 8
            "#  # ## # ",  // 7
            "# #  #  ##",  // * (= C) end
        );
        assert_eq!(
            render(&encode_with("987", 'B', 'C', 2).expect("encode")),
            aliased
        );
    }

    #[test]
    fn empty_value_is_rejected_like_the_xfa_wrapper() {
        assert_eq!(encode(""), Err(CodabarError::Empty));
    }

    #[test]
    fn rejects_characters_outside_the_content_alphabet() {
        assert_eq!(encode("12A"), Err(CodabarError::NotCodabar('A')));
        assert_eq!(encode("12é"), Err(CodabarError::NotCodabar('é')));
    }

    #[test]
    fn delimiters_normalise_and_reject_unknown_letters() {
        assert_eq!(delimiter('t'), Some('A'));
        assert_eq!(delimiter('N'), Some('B'));
        assert_eq!(delimiter('*'), Some('C'));
        assert_eq!(delimiter('e'), Some('D'));
        assert_eq!(delimiter('V'), None);
        assert_eq!(
            encode_with("1", 'V', 'B', 2),
            Err(CodabarError::InvalidDelimiter('V'))
        );
    }

    #[test]
    fn ratio_three_widens_every_wide_element() {
        let narrow = encode_with("123", 'A', 'B', 2).expect("encode");
        let wide = encode_with("123", 'A', 'B', 3).expect("encode");
        // Every character has the same number of wide elements, so the extra
        // module count is exactly the number of wide elements in the symbol.
        assert!(wide.width() > narrow.width());
        assert_eq!(wide.width() - narrow.width(), wide_ones("A123B"));
    }

    fn wide_ones(data: &str) -> usize {
        data.chars()
            .map(|ch| {
                let index = ALPHABET.iter().position(|c| *c == ch).expect("char");
                usize::try_from(ENCODING[index].count_ones()).expect("count")
            })
            .sum()
    }

    #[test]
    fn enforces_the_content_size_limit() {
        let value = "1".repeat(MAX_VALUE_CHARS);
        assert!(encode(&value).is_ok());
        assert_eq!(
            encode(&"1".repeat(MAX_VALUE_CHARS + 1)),
            Err(CodabarError::TooLong {
                length: MAX_VALUE_CHARS + 1,
                limit: MAX_VALUE_CHARS,
            })
        );
    }
}
