//! Code 128 (Code Set B) symbol encoder for XFA barcode widgets (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns a value into the module string (start, data, check symbol and stop),
//! and the painter (`crate::xfa_marks::code128_ops`) owns the module and
//! quiet-zone geometry.
//!
//! Reference:
//! - ISO/IEC 15417 Code 128 defines 106 data symbols plus the stop symbol,
//!   each 11 modules wide except the 13-module stop.  Code Set B covers
//!   ASCII 32..=126; the value of a character is `ch - 32`.  The check
//!   symbol is `(start + sum(value * position)) mod 103` with position
//!   counted from 1 for the first data character.
//! - pdfium's `kCodePatternTable` and `Encode128B`
//!   (fxbarcode/oned/BC_OnedCode128Writer.cpp:38-107,158-172) carry the same
//!   table and weights.  The XFA type `"code128"` maps to
//!   `BC_TYPE::kCode128` (xfa/fxfa/cxfa_ffbarcode.cpp:50) and
//!   `CFX_Barcode` builds that as a Code Set B writer
//!   (fxbarcode/cfx_barcode.cpp:35-39), so the plain type and `"code128B"`
//!   are the same encoding.
//! - Two pdfium behaviours are deliberately not copied because they are
//!   input-filter quirks rather than rendering rules: its alphabet check
//!   rejects `'"'` (0x22, BC_OnedCode128Writer.cpp:158-161) even though Code
//!   Set B includes it, and its 1D writer stretches the module string
//!   across the widget width with a fractional module
//!   (BC_OneDimWriter.cpp:255-289) without a quiet zone.  This adapter keeps
//!   the full Code Set B alphabet and the painter uses the whole-module
//!   geometry plus the ISO 15417 ten-module quiet zone.
//!
//! pdfium's `Encode` refuses values longer than 80 characters
//! (BC_OnedCode128Writer.cpp:99-101); the same limit applies here so an
//! oversized field value only warns on the painter side.

/// Start symbol for Code Set B.
pub const START_B: u8 = 104;
/// Stop symbol; the only 13-module pattern.
pub const STOP: u8 = 106;
/// The check symbol is computed modulo this value.
pub const CHECK_MODULUS: u32 = 103;
/// Longest value pdfium's Code 128 writer accepts.
pub const MAX_VALUE_CHARS: usize = 80;
/// ISO/IEC 15417 quiet zone on each side of the symbol, in modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// Bar/space widths, alternating bar first.  The seventh slot is padding for
/// the 11-module symbols and carries the stop's final bar (13 modules).
const PATTERNS: [[u8; 7]; 107] = [
    [2, 1, 2, 2, 2, 2, 0],
    [2, 2, 2, 1, 2, 2, 0],
    [2, 2, 2, 2, 2, 1, 0],
    [1, 2, 1, 2, 2, 3, 0],
    [1, 2, 1, 3, 2, 2, 0],
    [1, 3, 1, 2, 2, 2, 0],
    [1, 2, 2, 2, 1, 3, 0],
    [1, 2, 2, 3, 1, 2, 0],
    [1, 3, 2, 2, 1, 2, 0],
    [2, 2, 1, 2, 1, 3, 0],
    [2, 2, 1, 3, 1, 2, 0],
    [2, 3, 1, 2, 1, 2, 0],
    [1, 1, 2, 2, 3, 2, 0],
    [1, 2, 2, 1, 3, 2, 0],
    [1, 2, 2, 2, 3, 1, 0],
    [1, 1, 3, 2, 2, 2, 0],
    [1, 2, 3, 1, 2, 2, 0],
    [1, 2, 3, 2, 2, 1, 0],
    [2, 2, 3, 2, 1, 1, 0],
    [2, 2, 1, 1, 3, 2, 0],
    [2, 2, 1, 2, 3, 1, 0],
    [2, 1, 3, 2, 1, 2, 0],
    [2, 2, 3, 1, 1, 2, 0],
    [3, 1, 2, 1, 3, 1, 0],
    [3, 1, 1, 2, 2, 2, 0],
    [3, 2, 1, 1, 2, 2, 0],
    [3, 2, 1, 2, 2, 1, 0],
    [3, 1, 2, 2, 1, 2, 0],
    [3, 2, 2, 1, 1, 2, 0],
    [3, 2, 2, 2, 1, 1, 0],
    [2, 1, 2, 1, 2, 3, 0],
    [2, 1, 2, 3, 2, 1, 0],
    [2, 3, 2, 1, 2, 1, 0],
    [1, 1, 1, 3, 2, 3, 0],
    [1, 3, 1, 1, 2, 3, 0],
    [1, 3, 1, 3, 2, 1, 0],
    [1, 1, 2, 3, 1, 3, 0],
    [1, 3, 2, 1, 1, 3, 0],
    [1, 3, 2, 3, 1, 1, 0],
    [2, 1, 1, 3, 1, 3, 0],
    [2, 3, 1, 1, 1, 3, 0],
    [2, 3, 1, 3, 1, 1, 0],
    [1, 1, 2, 1, 3, 3, 0],
    [1, 1, 2, 3, 3, 1, 0],
    [1, 3, 2, 1, 3, 1, 0],
    [1, 1, 3, 1, 2, 3, 0],
    [1, 1, 3, 3, 2, 1, 0],
    [1, 3, 3, 1, 2, 1, 0],
    [3, 1, 3, 1, 2, 1, 0],
    [2, 1, 1, 3, 3, 1, 0],
    [2, 3, 1, 1, 3, 1, 0],
    [2, 1, 3, 1, 1, 3, 0],
    [2, 1, 3, 3, 1, 1, 0],
    [2, 1, 3, 1, 3, 1, 0],
    [3, 1, 1, 1, 2, 3, 0],
    [3, 1, 1, 3, 2, 1, 0],
    [3, 3, 1, 1, 2, 1, 0],
    [3, 1, 2, 1, 1, 3, 0],
    [3, 1, 2, 3, 1, 1, 0],
    [3, 3, 2, 1, 1, 1, 0],
    [3, 1, 4, 1, 1, 1, 0],
    [2, 2, 1, 4, 1, 1, 0],
    [4, 3, 1, 1, 1, 1, 0],
    [1, 1, 1, 2, 2, 4, 0],
    [1, 1, 1, 4, 2, 2, 0],
    [1, 2, 1, 1, 2, 4, 0],
    [1, 2, 1, 4, 2, 1, 0],
    [1, 4, 1, 1, 2, 2, 0],
    [1, 4, 1, 2, 2, 1, 0],
    [1, 1, 2, 2, 1, 4, 0],
    [1, 1, 2, 4, 1, 2, 0],
    [1, 2, 2, 1, 1, 4, 0],
    [1, 2, 2, 4, 1, 1, 0],
    [1, 4, 2, 1, 1, 2, 0],
    [1, 4, 2, 2, 1, 1, 0],
    [2, 4, 1, 2, 1, 1, 0],
    [2, 2, 1, 1, 1, 4, 0],
    [4, 1, 3, 1, 1, 1, 0],
    [2, 4, 1, 1, 1, 2, 0],
    [1, 3, 4, 1, 1, 1, 0],
    [1, 1, 1, 2, 4, 2, 0],
    [1, 2, 1, 1, 4, 2, 0],
    [1, 2, 1, 2, 4, 1, 0],
    [1, 1, 4, 2, 1, 2, 0],
    [1, 2, 4, 1, 1, 2, 0],
    [1, 2, 4, 2, 1, 1, 0],
    [4, 1, 1, 2, 1, 2, 0],
    [4, 2, 1, 1, 1, 2, 0],
    [4, 2, 1, 2, 1, 1, 0],
    [2, 1, 2, 1, 4, 1, 0],
    [2, 1, 4, 1, 2, 1, 0],
    [4, 1, 2, 1, 2, 1, 0],
    [1, 1, 1, 1, 4, 3, 0],
    [1, 1, 1, 3, 4, 1, 0],
    [1, 3, 1, 1, 4, 1, 0],
    [1, 1, 4, 1, 1, 3, 0],
    [1, 1, 4, 3, 1, 1, 0],
    [4, 1, 1, 1, 1, 3, 0],
    [4, 1, 1, 3, 1, 1, 0],
    [1, 1, 3, 1, 4, 1, 0],
    [1, 1, 4, 1, 3, 1, 0],
    [3, 1, 1, 1, 4, 1, 0],
    [4, 1, 1, 1, 3, 1, 0],
    [2, 1, 1, 4, 1, 2, 0],
    [2, 1, 1, 2, 1, 4, 0],
    [2, 1, 1, 2, 3, 2, 0],
    [2, 3, 3, 1, 1, 1, 2],
];

/// Why a value could not be turned into a Code 128 symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code128Error {
    /// The field has no value; nothing should be painted.
    Empty,
    /// A character is outside Code Set B (ASCII 32..=126).
    NotCodeB(char),
    /// The value has more characters than [MAX_VALUE_CHARS].
    TooLong { length: usize, limit: usize },
}

impl core::fmt::Display for Code128Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => write!(f, "value is empty"),
            Self::NotCodeB(ch) => {
                write!(f, "character {ch:?} is not in Code Set B (ASCII 32..126)")
            }
            Self::TooLong { length, limit } => {
                write!(f, "value is {length} characters, limit is {limit}")
            }
        }
    }
}

/// A Code 128 module string: start, data, check and stop symbols.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code128Symbol {
    /// Symbol values in order, including [START_B], the check value and
    /// [STOP].
    values: Vec<u8>,
    /// One entry per module; `true` is a dark (bar) module.
    modules: Vec<bool>,
}

impl Code128Symbol {
    /// Symbol values in order (start, data..., check, stop).
    pub fn values(&self) -> &[u8] {
        &self.values
    }

    /// The mod-103 check symbol value.
    pub fn checksum(&self) -> u8 {
        self.values[self.values.len() - 2]
    }

    /// Symbol width in modules, quiet zone excluded.
    pub fn width(&self) -> usize {
        self.modules.len()
    }

    /// Whether module `index` (from the left) is a dark module.
    pub fn is_dark(&self, index: usize) -> bool {
        self.modules[index]
    }

    /// Number of dark modules in the symbol.
    pub fn dark_modules(&self) -> usize {
        self.modules.iter().filter(|dark| **dark).count()
    }
}

/// Encodes `value` as a Code Set B symbol.
pub fn encode(value: &str) -> Result<Code128Symbol, Code128Error> {
    if value.is_empty() {
        return Err(Code128Error::Empty);
    }
    let mut chars = Vec::new();
    for ch in value.chars() {
        let code = ch as u32;
        if !(32..=126).contains(&code) {
            return Err(Code128Error::NotCodeB(ch));
        }
        chars.push(code - 32);
    }
    if chars.len() > MAX_VALUE_CHARS {
        return Err(Code128Error::TooLong {
            length: chars.len(),
            limit: MAX_VALUE_CHARS,
        });
    }

    let mut values = Vec::with_capacity(chars.len() + 3);
    values.push(START_B);
    let mut sum = u32::from(START_B);
    for (position, value) in chars.into_iter().enumerate() {
        values.push(value as u8);
        sum += value * (position as u32 + 1);
    }
    values.push((sum % CHECK_MODULUS) as u8);
    values.push(STOP);

    let mut modules = Vec::new();
    for &value in &values {
        for (element, &width) in PATTERNS[usize::from(value)].iter().enumerate() {
            let dark = element % 2 == 0;
            modules.extend(std::iter::repeat(dark).take(usize::from(width)));
        }
    }
    Ok(Code128Symbol { values, modules })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_b_data_check_and_stop_for_123456() {
        let symbol = encode("123456").expect("encode");
        // '1'..'6' are values 17..=22; the start is 104.
        assert_eq!(symbol.values(), &[104, 17, 18, 19, 20, 21, 22, 16, 106]);
        // (104 + 17*1 + 18*2 + 19*3 + 20*4 + 21*5 + 22*6) % 103 = 16.
        assert_eq!(symbol.checksum(), 16);
        // Eight 11-module symbols plus the 13-module stop.
        assert_eq!(symbol.width(), 8 * 11 + 13);
        assert_eq!(symbol.width(), 101);
        // 4 (start) + 6*6 (data and check) + 8 (stop).
        assert_eq!(symbol.dark_modules(), 54);
    }

    #[test]
    fn the_module_string_starts_and_ends_with_a_bar() {
        let symbol = encode("123456").expect("encode");
        assert!(symbol.is_dark(0));
        assert!(symbol.is_dark(symbol.width() - 1));
        // Start B is bar 2, space 1, bar 1, space 2, bar 1, space 4.
        assert_eq!(
            (0..11).map(|i| symbol.is_dark(i)).collect::<Vec<_>>(),
            vec![true, true, false, true, false, false, true, false, false, false, false]
        );
        // The stop pattern ends with a two-module bar.
        assert!(symbol.is_dark(symbol.width() - 1) && symbol.is_dark(symbol.width() - 2));
        assert!(!symbol.is_dark(symbol.width() - 3));
    }

    #[test]
    fn space_is_value_zero_and_tilde_is_the_top_of_set_b() {
        let symbol = encode(" ~").expect("encode");
        assert_eq!(symbol.values()[1], 0);
        assert_eq!(symbol.values()[2], 94);
        // 1 start + 2 data + check + stop.
        assert_eq!(symbol.width(), 4 * 11 + 13);
    }

    #[test]
    fn empty_non_ascii_and_oversized_values_are_errors() {
        assert_eq!(encode(""), Err(Code128Error::Empty));
        assert_eq!(encode("aé"), Err(Code128Error::NotCodeB('é')));
        assert_eq!(encode("a\u{1}"), Err(Code128Error::NotCodeB('\u{1}')));
        let long = "A".repeat(MAX_VALUE_CHARS + 1);
        assert_eq!(
            encode(&long),
            Err(Code128Error::TooLong {
                length: MAX_VALUE_CHARS + 1,
                limit: MAX_VALUE_CHARS,
            })
        );
        // Exactly at the limit is still encoded.
        assert!(encode(&"A".repeat(MAX_VALUE_CHARS)).is_ok());
    }

    #[test]
    fn every_pattern_is_eleven_modules_except_the_stop() {
        for (value, pattern) in PATTERNS.iter().enumerate() {
            let width: u8 = pattern.iter().sum();
            if value == usize::from(STOP) {
                assert_eq!(width, 13);
            } else {
                assert_eq!(width, 11, "pattern {value}");
                assert_eq!(pattern[6], 0, "pattern {value} has padding");
            }
        }
    }
}
