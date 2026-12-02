//! Code 128 (Code Set B and C) symbol encoder for XFA barcode widgets
//! (XFA-2d).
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
//!   are the same encoding; `"code128C"` selects Code Set C
//!   (cfx_barcode.cpp:36-37).  Code Set C carries pairs of decimal digits,
//!   and pdfium pads a trailing odd digit with `'0'` before encoding
//!   (cbc_code128.cpp:40-43).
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

/// Start symbol for Code Set A.
pub const START_A: u8 = 103;
/// Start symbol for Code Set B.
pub const START_B: u8 = 104;
/// Start symbol for Code Set C.
pub const START_C: u8 = 105;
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
    /// A character is outside Code Set A (ASCII 0..=95).
    NotCodeA(char),
    /// A character is outside Code Set B (ASCII 32..=126).
    NotCodeB(char),
    /// A character is not a decimal digit, so it cannot be encoded in Code
    /// Set C.
    NotCodeC(char),
    /// The value has more characters than [MAX_VALUE_CHARS].
    TooLong { length: usize, limit: usize },
}

impl core::fmt::Display for Code128Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => write!(f, "value is empty"),
            Self::NotCodeA(ch) => {
                write!(f, "character {ch:?} is not in Code Set A (ASCII 0..95)")
            }
            Self::NotCodeB(ch) => {
                write!(f, "character {ch:?} is not in Code Set B (ASCII 32..126)")
            }
            Self::NotCodeC(ch) => {
                write!(f, "character {ch:?} is not a decimal digit for Code Set C")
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
    /// Symbol values in order, including the start symbol, the check value
    /// and [STOP].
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

/// Encodes `value` as a Code Set A symbol.  Code Set A covers ASCII 0..=95:
/// control characters map to 64..=95 and printable characters to 0..=63
/// (ISO/IEC 15417 7.3.4).
pub fn encode_a(value: &str) -> Result<Code128Symbol, Code128Error> {
    if value.is_empty() {
        return Err(Code128Error::Empty);
    }
    let mut chars = Vec::new();
    for ch in value.chars() {
        let code = ch as u32;
        if code > 95 {
            return Err(Code128Error::NotCodeA(ch));
        }
        chars.push(if code < 32 {
            (code + 64) as u8
        } else {
            (code - 32) as u8
        });
    }
    if chars.len() > MAX_VALUE_CHARS {
        return Err(Code128Error::TooLong {
            length: chars.len(),
            limit: MAX_VALUE_CHARS,
        });
    }
    Ok(finish(START_A, chars))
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
        chars.push((code - 32) as u8);
    }
    if chars.len() > MAX_VALUE_CHARS {
        return Err(Code128Error::TooLong {
            length: chars.len(),
            limit: MAX_VALUE_CHARS,
        });
    }

    Ok(finish(START_B, chars))
}

/// Encodes `value` as a Code Set C symbol.  Code Set C carries pairs of
/// decimal digits (ISO/IEC 15417 7.3.5); a trailing odd digit is padded with
/// `'0'`, as pdfium does in `CBC_Code128::Encode` (cbc_code128.cpp:40-43).
/// Non-digit characters are rejected rather than copied as raw character
/// codes the way pdfium's `Encode128C` does
/// (BC_OnedCode128Writer.cpp:170-195): those values are not valid Set C
/// symbols.
pub fn encode_c(value: &str) -> Result<Code128Symbol, Code128Error> {
    if value.is_empty() {
        return Err(Code128Error::Empty);
    }
    let mut chars: Vec<char> = value.chars().collect();
    if chars.len() > MAX_VALUE_CHARS {
        return Err(Code128Error::TooLong {
            length: chars.len(),
            limit: MAX_VALUE_CHARS,
        });
    }
    for ch in &chars {
        if !ch.is_ascii_digit() {
            return Err(Code128Error::NotCodeC(*ch));
        }
    }
    if chars.len() % 2 == 1 {
        chars.push('0');
    }
    let values = chars
        .chunks(2)
        .map(|pair| (pair[0] as u8 - b'0') * 10 + (pair[1] as u8 - b'0'))
        .collect::<Vec<u8>>();
    Ok(finish(START_C, values))
}

/// Appends the check symbol and stop, then expands every value to modules.
fn finish(start: u8, values: Vec<u8>) -> Code128Symbol {
    let mut symbol = Vec::with_capacity(values.len() + 3);
    symbol.push(start);
    let mut sum = u32::from(start);
    for (position, value) in values.into_iter().enumerate() {
        symbol.push(value);
        sum += u32::from(value) * (position as u32 + 1);
    }
    symbol.push((sum % CHECK_MODULUS) as u8);
    symbol.push(STOP);

    let mut modules = Vec::new();
    for &value in &symbol {
        for (element, &width) in PATTERNS[usize::from(value)].iter().enumerate() {
            let dark = element % 2 == 0;
            modules.extend(std::iter::repeat(dark).take(usize::from(width)));
        }
    }
    Code128Symbol {
        values: symbol,
        modules,
    }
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
    fn code_set_a_maps_control_and_printable_characters() {
        let symbol = encode_a("AB").expect("encode");
        // 103 + 33*1 + 34*2 = 204; 204 % 103 = 101.
        assert_eq!(symbol.values(), &[103, 33, 34, 101, 106]);
        assert_eq!(symbol.width(), 4 * 11 + 13);
        let tab = encode_a("\tA").expect("encode");
        // TAB is value 73 (9 + 64); (103 + 73 + 33*2) % 103 = 36.
        assert_eq!(tab.values(), &[103, 73, 33, 36, 106]);
        assert!(matches!(encode_a("a"), Err(Code128Error::NotCodeA('a'))));
    }

    #[test]
    fn code_set_c_pairs_digits_and_pads_a_trailing_odd_digit() {
        let symbol = encode_c("123456").expect("encode");
        // (105 + 12*1 + 34*2 + 56*3) % 103 = 44.
        assert_eq!(symbol.values(), &[105, 12, 34, 56, 44, 106]);
        assert_eq!(symbol.checksum(), 44);
        // Five 11-module symbols plus the 13-module stop.
        assert_eq!(symbol.width(), 5 * 11 + 13);

        // CBC_Code128 pads an odd digit count with `'0'`
        // (cbc_code128.cpp:40-43), so "123" encodes as 12, 30.
        let padded = encode_c("123").expect("encode");
        assert_eq!(padded.values(), &[105, 12, 30, (105 + 12 + 60) % 103, 106]);
        // The raw Encode128C vector for the same input is 12, 3
        // (BC_OnedCode128Writer_unittest.cpp:61-72); the XFA path pads first.
        assert_eq!(padded.values()[1..3], [12, 30]);
    }

    #[test]
    fn code_set_c_rejects_non_digits() {
        assert_eq!(encode_c("").unwrap_err(), Code128Error::Empty);
        assert_eq!(encode_c("12a").unwrap_err(), Code128Error::NotCodeC('a'));
        assert_eq!(encode_c("a").unwrap_err(), Code128Error::NotCodeC('a'));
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
