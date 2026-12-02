//! EAN-13 symbol encoder for XFA barcode widgets (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns a 13-digit value into the module string, and the painter
//! (`crate::xfa_marks::ean13_ops`) owns the module and quiet-zone geometry.
//!
//! Reference:
//! - ISO/IEC 15420 EAN-13 is 95 modules: a 3-module start guard, six
//!   left-hand digits (7 modules each, L or G parity chosen by the first
//!   digit), a 5-module middle guard, six right-hand R digits and a 3-module
//!   end guard.  The 13th digit is the check digit the caller supplies.
//! - pdfium's `kFirstDigitEncodings`, `kOnedEAN13LPatternTable`,
//!   `kOnedEAN13LGPatternTable` and `CBC_OnedEAN13Writer::Encode`
//!   (fxbarcode/oned/BC_OnedEAN13Writer.cpp:37-57,99-133) are the source of
//!   the parity masks and element widths, and
//!   `BC_OnedEAN13Writer_unittest.cpp:15-72` pins the exact module strings.
//!   The XFA type `"ean13"` maps to `BC_TYPE::kEAN13`
//!   (xfa/fxfa/cxfa_ffbarcode.cpp:33).
//! - `Encode` accepts exactly 13 digits and does not verify the check digit;
//!   [check_digit] exposes the same `EANCalcChecksum`
//!   (BC_OnedEANChecksum.cpp:9-22) for callers that need to build one.
//!
//! The ISO 15420 quiet zones (11 modules left, 7 right) are applied by the
//! painter; pdfium's 1D writer pads 7/7 and stretches the symbol across the
//! widget (BC_OneDimWriter.cpp:255-289), the same deliberate difference as
//! Code 128 and Code 39.  Human-readable digits are not painted yet, so only
//! the bar pattern is modelled.

/// Start/end guard: bar, space, bar.
const GUARD: [u8; 3] = [1, 1, 1];
/// Middle guard: space, bar, space, bar, space.
const MIDDLE: [u8; 5] = [1, 1, 1, 1, 1];

/// Parity mask for the six left-hand digits, indexed by the first digit.
const FIRST_DIGIT_ENCODINGS: [u8; 10] = [0x00, 0x0B, 0x0D, 0x0E, 0x13, 0x19, 0x1C, 0x15, 0x16, 0x1A];

/// L (odd parity) element widths for digits 0..=9.
const L_PATTERNS: [[u8; 4]; 10] = [
    [3, 2, 1, 1],
    [2, 2, 2, 1],
    [2, 1, 2, 2],
    [1, 4, 1, 1],
    [1, 1, 3, 2],
    [1, 2, 3, 1],
    [1, 1, 1, 4],
    [1, 3, 1, 2],
    [1, 2, 1, 3],
    [3, 1, 1, 2],
];

/// G (even parity) element widths for digits 0..=9, stored after the L table
/// exactly as pdfium's combined LG table does.
const G_PATTERNS: [[u8; 4]; 10] = [
    [1, 1, 2, 3],
    [1, 2, 2, 2],
    [2, 2, 1, 2],
    [1, 1, 4, 1],
    [2, 3, 1, 1],
    [1, 3, 2, 1],
    [4, 1, 1, 1],
    [2, 1, 3, 1],
    [3, 1, 2, 1],
    [2, 1, 1, 3],
];

/// ISO/IEC 15420 quiet zone left of the symbol, in modules.
pub const QUIET_ZONE_LEFT_MODULES: usize = 11;
/// ISO/IEC 15420 quiet zone right of the symbol, in modules.
pub const QUIET_ZONE_RIGHT_MODULES: usize = 7;

/// A rendered EAN-13 symbol: one `bool` per module, dark = bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ean13Symbol {
    modules: Vec<bool>,
}

impl Ean13Symbol {
    /// Symbol width in modules, quiet zones excluded (always 95).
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
pub enum Ean13Error {
    Empty,
    NotDigits(char),
    Length(usize),
}

impl std::fmt::Display for Ean13Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotDigits(ch) => write!(f, "character {ch:?} is not an ASCII digit"),
            Self::Length(length) => {
                write!(f, "is {length} digits, EAN-13 needs exactly 13")
            }
        }
    }
}

/// Encodes a 13-digit EAN-13 value.  The check digit is not verified, as in
/// pdfium's `Encode`.
pub fn encode(value: &str) -> Result<Ean13Symbol, Ean13Error> {
    if value.is_empty() {
        return Err(Ean13Error::Empty);
    }
    let mut digits = Vec::with_capacity(value.len());
    for ch in value.chars() {
        if !ch.is_ascii_digit() {
            return Err(Ean13Error::NotDigits(ch));
        }
        digits.push(ch as u8 - b'0');
    }
    if digits.len() != 13 {
        return Err(Ean13Error::Length(digits.len()));
    }

    let parity = FIRST_DIGIT_ENCODINGS[usize::from(digits[0])];
    let mut modules = Vec::with_capacity(95);
    push_pattern(&mut modules, &GUARD, true);
    for (position, digit) in digits[1..7].iter().enumerate() {
        let even = (parity >> (5 - position)) & 1 == 1;
        let pattern = if even {
            &G_PATTERNS[usize::from(*digit)]
        } else {
            &L_PATTERNS[usize::from(*digit)]
        };
        push_pattern(&mut modules, pattern, false);
    }
    push_pattern(&mut modules, &MIDDLE, false);
    for digit in &digits[7..13] {
        push_pattern(&mut modules, &L_PATTERNS[usize::from(*digit)], true);
    }
    push_pattern(&mut modules, &GUARD, true);
    Ok(Ean13Symbol { modules })
}

/// EAN check digit for the first twelve digits, as pdfium's `EANCalcChecksum`
/// computes it (odd positions from the right weigh 3, even weigh 1).
pub fn check_digit(first_twelve: &str) -> Option<u8> {
    if first_twelve.len() != 12 || !first_twelve.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut odd = 0u32;
    let mut even = 0u32;
    for (position, byte) in first_twelve.bytes().rev().enumerate() {
        let value = u32::from(byte - b'0');
        if position % 2 == 0 {
            odd += value;
        } else {
            even += value;
        }
    }
    Some(((10 - (odd * 3 + even) % 10) % 10) as u8)
}

fn push_pattern(modules: &mut Vec<bool>, widths: &[u8], start_dark: bool) {
    let mut dark = start_dark;
    for &width in widths {
        modules.extend(std::iter::repeat(dark).take(usize::from(width)));
        dark = !dark;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(symbol: &Ean13Symbol) -> String {
        symbol
            .modules
            .iter()
            .map(|dark| if *dark { '#' } else { ' ' })
            .collect()
    }

    /// The module strings from pdfium's `BC_OnedEAN13Writer_unittest.cpp`.
    #[test]
    fn encodes_pdfium_unittest_vectors() {
        let first = concat!(
            "# #",    // start
            "  #  ##", // 2 L
            " #### #", // 3 L
            "  ### #", // 4 G
            " ##   #", // 5 L
            "    # #", // 6 G
            "  #   #", // 7 G
            " # # ",  // middle
            "#  #   ", // 8 R
            "### #  ", // 9 R
            "###  # ", // 0 R
            "##  ## ", // 1 R
            "## ##  ", // 2 R
            "#  #   ", // 8 R
            "# #",     // end
        );
        assert_eq!(render(&encode("1234567890128").expect("encode")), first);
        assert_eq!(encode("1234567890128").expect("encode").width(), 95);

        let second = concat!(
            "# #",     // start
            " ### ##", // 7 L
            "  #   #", // 7 G
            " # ####", // 6 L
            "    # #", // 6 G
            " # ####", // 6 L
            " ###  #", // 5 G
            " # # ",   // middle
            "#  ### ", // 5 R
            "#  ### ", // 5 R
            "# ###  ", // 4 R
            "# ###  ", // 4 R
            "# ###  ", // 4 R
            "###  # ", // 0 R
            "# #",     // end
        );
        assert_eq!(render(&encode("7776665554440").expect("encode")), second);
    }

    #[test]
    fn checksum_matches_pdfium() {
        assert_eq!(check_digit("123456789012"), Some(8));
        assert_eq!(check_digit("777666555444"), Some(0));
        assert_eq!(check_digit("1234567890123"), None);
        assert_eq!(check_digit("12345678901a"), None);
    }

    #[test]
    fn rejects_wrong_lengths_and_non_digits() {
        assert_eq!(encode(""), Err(Ean13Error::Empty));
        assert_eq!(encode("123"), Err(Ean13Error::Length(3)));
        assert_eq!(encode("123456789012"), Err(Ean13Error::Length(12)));
        assert_eq!(encode("12345678901234"), Err(Ean13Error::Length(14)));
        assert_eq!(encode("123456789012a"), Err(Ean13Error::NotDigits('a')));
    }

    #[test]
    fn every_guard_and_digit_is_seven_modules() {
        let symbol = encode("1234567890128").expect("encode");
        // start 3 + six left digits + middle 5 + six right digits + end 3.
        assert_eq!(symbol.width(), 3 + 42 + 5 + 42 + 3);
    }
}
