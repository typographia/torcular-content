//! EAN/UPC family encoders for XFA barcode widgets (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns a digit string into the module string, and the painter
//! (`crate::xfa_marks::ean_ops`) owns the module and quiet-zone geometry.
//!
//! Reference:
//! - ISO/IEC 15420 EAN-13 is 95 modules: a 3-module start guard, six
//!   left-hand digits (7 modules each, L or G parity chosen by the first
//!   digit), a 5-module middle guard, six right-hand R digits and a 3-module
//!   end guard.  The 13th digit is the check digit the caller supplies.
//!   EAN-8 is the same layout with four digits per side (67 modules), and
//!   UPC-A is EAN-13 with an implicit leading 0 (all six left digits use L).
//! - pdfium's `kFirstDigitEncodings`, `kOnedEAN13LPatternTable`,
//!   `kOnedEAN13LGPatternTable` and the three `Encode` methods
//!   (fxbarcode/oned/BC_OnedEAN13Writer.cpp:37-57,99-133,
//!   BC_OnedEAN8Writer.cpp:102-125, BC_OnedUPCAWriter.cpp) are the source of
//!   the parity masks and element widths; the matching unittests pin the
//!   exact module strings.  The XFA types `"ean13"`, `"ean8"` and `"upcA"`
//!   map to `BC_TYPE::kEAN13`, `kEAN8` and `kUPCA`
//!   (xfa/fxfa/cxfa_ffbarcode.cpp:33,56,75).
//! - CBC_EANCode::Preprocess (cbc_eancode.cpp:47-72) pads a value of at most
//!   the family data length with leading zeros and appends EANCalcChecksum
//!   (BC_OnedEANChecksum.cpp:9-22); a longer value is cut to the first
//!   full length and its supplied check digit is not verified.  [check_digit]
//!   exposes the same checksum for callers that need to build one.
//!
//! The ISO 15420 quiet zones (11 modules left, 7 right) are applied by the
//! painter; pdfium's 1D writer pads 7/7 and stretches the symbol across the
//! widget (BC_OneDimWriter.cpp:255-289), the same deliberate difference as
//! Code 128 and Code 39.  The layout paints the processed digits as the
//! human-readable label, so the label shows the padded value and its check
//! digit rather than the raw input.

/// Start/end guard: bar, space, bar.
const GUARD: [u8; 3] = [1, 1, 1];
/// Middle guard: space, bar, space, bar, space.
const MIDDLE: [u8; 5] = [1, 1, 1, 1, 1];

/// Parity mask for the six left-hand digits, indexed by the first digit.
const FIRST_DIGIT_ENCODINGS: [u8; 10] =
    [0x00, 0x0B, 0x0D, 0x0E, 0x13, 0x19, 0x1C, 0x15, 0x16, 0x1A];

/// L (odd parity) element widths for digits 0..=9.  The right-hand digits use
/// the same widths starting with a bar.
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

/// A rendered EAN/UPC symbol: one `bool` per module, dark = bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EanSymbol {
    modules: Vec<bool>,
}

impl EanSymbol {
    /// Symbol width in modules, quiet zones excluded.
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
pub enum EanError {
    Empty,
    NotDigits(char),
}

impl std::fmt::Display for EanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotDigits(ch) => write!(f, "character {ch:?} is not an ASCII digit"),
        }
    }
}

/// Encodes EAN-13, padding a short value and computing its check digit.
///
/// Mirrors CBC_EANCode::Preprocess (cbc_eancode.cpp:47-72): a value of at
/// most 12 digits is left-padded with zeros to 12 and gains the check digit
/// from EANCalcChecksum; a longer value is cut to its first 13 digits and the
/// supplied check digit is used as-is.  A non-digit character fails the whole
/// encode through CheckContentValidity, before FilterContents would drop it.
pub fn encode(value: &str) -> Result<EanSymbol, EanError> {
    let digits = preprocess(value, 12)?;
    let parity = FIRST_DIGIT_ENCODINGS[usize::from(digits[0])];
    Ok(build(Some(parity), &digits[1..7], &digits[7..13]))
}

/// Encodes EAN-8 with the same padding and check-digit completion (7 data
/// digits).
pub fn encode_ean8(value: &str) -> Result<EanSymbol, EanError> {
    let digits = preprocess(value, 7)?;
    Ok(build(None, &digits[..4], &digits[4..8]))
}

/// Encodes UPC-A with the same padding and check-digit completion (11 data
/// digits).  UPC-A is EAN-13 with an implicit leading zero, so every
/// left-hand digit uses L parity.
pub fn encode_upca(value: &str) -> Result<EanSymbol, EanError> {
    let digits = preprocess(value, 11)?;
    Ok(build(Some(0), &digits[..6], &digits[6..12]))
}

/// EAN check digit for the data digits (7 for EAN-8, 11 for UPC-A, 12 for
/// EAN-13), as pdfium's `EANCalcChecksum` computes it: positions counted
/// from the right, odd positions weigh 3 and even positions weigh 1.
pub fn check_digit(data: &str) -> Option<u8> {
    if data.is_empty() || !data.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: Vec<u8> = data.bytes().map(|byte| byte - b'0').collect();
    Some(check_digits(&digits))
}

/// EANCalcChecksum (BC_OnedEANChecksum.cpp:9-22) over data digits.
fn check_digits(data: &[u8]) -> u8 {
    let mut odd = 0u32;
    let mut even = 0u32;
    for (position, digit) in data.iter().rev().enumerate() {
        let value = u32::from(*digit);
        if position % 2 == 0 {
            odd += value;
        } else {
            even += value;
        }
    }
    ((10 - (odd * 3 + even) % 10) % 10) as u8
}

/// The digits CBC_EANCode::Preprocess produces for one family: exactly
/// `max_data + 1` digits, ready for the module tables.
fn preprocess(value: &str, max_data: usize) -> Result<Vec<u8>, EanError> {
    if value.is_empty() {
        return Err(EanError::Empty);
    }
    let mut digits = Vec::with_capacity(value.len());
    for ch in value.chars() {
        if !ch.is_ascii_digit() {
            return Err(EanError::NotDigits(ch));
        }
        digits.push(ch as u8 - b'0');
    }
    if digits.len() <= max_data {
        let mut padded = vec![0u8; max_data - digits.len()];
        padded.extend_from_slice(&digits);
        let check = check_digits(&padded);
        padded.push(check);
        Ok(padded)
    } else {
        digits.truncate(max_data + 1);
        Ok(digits)
    }
}

fn build(parity: Option<u8>, left: &[u8], right: &[u8]) -> EanSymbol {
    let mut modules = Vec::with_capacity(3 + 7 * left.len() + 5 + 7 * right.len() + 3);
    push_pattern(&mut modules, &GUARD, true);
    for (position, digit) in left.iter().enumerate() {
        let even = parity.is_some_and(|mask| (mask >> (left.len() - 1 - position)) & 1 == 1);
        let pattern = if even {
            &G_PATTERNS[usize::from(*digit)]
        } else {
            &L_PATTERNS[usize::from(*digit)]
        };
        push_pattern(&mut modules, pattern, false);
    }
    push_pattern(&mut modules, &MIDDLE, false);
    for digit in right {
        push_pattern(&mut modules, &L_PATTERNS[usize::from(*digit)], true);
    }
    push_pattern(&mut modules, &GUARD, true);
    EanSymbol { modules }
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

    fn render(symbol: &EanSymbol) -> String {
        symbol
            .modules
            .iter()
            .map(|dark| if *dark { '#' } else { ' ' })
            .collect()
    }

    /// The module strings from pdfium's `BC_OnedEAN13Writer_unittest.cpp`.
    #[test]
    fn encodes_pdfium_ean13_vectors() {
        let first = concat!(
            "# #",     // start
            "  #  ##", // 2 L
            " #### #", // 3 L
            "  ### #", // 4 G
            " ##   #", // 5 L
            "    # #", // 6 G
            "  #   #", // 7 G
            " # # ",   // middle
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

    /// The module strings from `BC_OnedEAN8Writer_unittest.cpp`.
    #[test]
    fn encodes_pdfium_ean8_vectors() {
        let first = concat!(
            "# #",     // start
            "  ##  #", // 1 L
            "  #  ##", // 2 L
            " #### #", // 3 L
            " #   ##", // 4 L
            " # # ",   // middle
            "#  ### ", // 5 R
            "# #    ", // 6 R
            "#   #  ", // 7 R
            "###  # ", // 0 R
            "# #",     // end
        );
        assert_eq!(render(&encode_ean8("12345670").expect("encode")), first);
        assert_eq!(encode_ean8("12345670").expect("encode").width(), 67);

        let second = concat!(
            "# #",     // start
            "   # ##", // 9 L
            "   # ##", // 9 L
            " #   ##", // 4 L
            " #   ##", // 4 L
            " # # ",   // middle
            "##  ## ", // 1 R
            "##  ## ", // 1 R
            "###  # ", // 0 R
            "# ###  ", // 4 R
            "# #",     // end
        );
        assert_eq!(render(&encode_ean8("99441104").expect("encode")), second);
    }

    /// The module strings from `BC_OnedUPCAWriter_unittest.cpp`.
    #[test]
    fn encodes_pdfium_upca_vectors() {
        let first = concat!(
            "# #",     // start
            "  ##  #", // 1 L
            "  #  ##", // 2 L
            " #### #", // 3 L
            " #   ##", // 4 L
            " ##   #", // 5 L
            " # ####", // 6 L
            " # # ",   // middle
            "#   #  ", // 7 R
            "#  #   ", // 8 R
            "### #  ", // 9 R
            "###  # ", // 0 R
            "##  ## ", // 1 R
            "## ##  ", // 2 R
            "# #",     // end
        );
        assert_eq!(render(&encode_upca("123456789012").expect("encode")), first);
        assert_eq!(encode_upca("123456789012").expect("encode").width(), 95);

        let second = concat!(
            "# #",     // start
            " ### ##", // 7 L
            " ### ##", // 7 L
            " ### ##", // 7 L
            " # ####", // 6 L
            " # ####", // 6 L
            " # ####", // 6 L
            " # # ",   // middle
            "#  ### ", // 5 R
            "#  ### ", // 5 R
            "#  ### ", // 5 R
            "# ###  ", // 4 R
            "# ###  ", // 4 R
            "###  # ", // 0 R
            "# #",     // end
        );
        assert_eq!(
            render(&encode_upca("777666555440").expect("encode")),
            second
        );
    }

    #[test]
    fn checksum_matches_pdfium() {
        assert_eq!(check_digit("123456789012"), Some(8));
        assert_eq!(check_digit("777666555444"), Some(0));
        assert_eq!(check_digit("1234567"), Some(0));
        assert_eq!(check_digit("9944110"), Some(4));
        assert_eq!(check_digit("12345678901"), Some(2));
        assert_eq!(check_digit(""), None);
        assert_eq!(check_digit("12345678901a"), None);
    }

    #[test]
    fn short_values_gain_zeros_and_a_check_digit() {
        // Preprocess pads to 12 data digits, then appends EANCalcChecksum.
        assert_eq!(
            encode("123").expect("encode"),
            encode("0000000001236").expect("encode")
        );
        assert_eq!(
            encode("123456789012").expect("encode"),
            encode("1234567890128").expect("encode")
        );
        assert_eq!(
            encode_ean8("1234567").expect("encode"),
            encode_ean8("12345670").expect("encode")
        );
        assert_eq!(
            encode_upca("12345678901").expect("encode"),
            encode_upca("123456789012").expect("encode")
        );
    }

    #[test]
    fn long_values_keep_the_first_family_length() {
        assert_eq!(
            encode("1234567890123").expect("encode"),
            encode("12345678901234").expect("encode")
        );
        assert_eq!(
            encode_ean8("123456701").expect("encode"),
            encode_ean8("12345670").expect("encode")
        );
        assert_eq!(
            encode_upca("1234567890123").expect("encode"),
            encode_upca("123456789012").expect("encode")
        );
    }

    #[test]
    fn rejects_empty_and_non_digits() {
        assert_eq!(encode(""), Err(EanError::Empty));
        assert_eq!(encode("123456789012a"), Err(EanError::NotDigits('a')));
        assert_eq!(encode_ean8("12a"), Err(EanError::NotDigits('a')));
        assert_eq!(encode_upca(""), Err(EanError::Empty));
    }

    #[test]
    fn guards_and_digits_add_up_to_the_symbol_width() {
        assert_eq!(
            encode("1234567890128").expect("encode").width(),
            3 + 42 + 5 + 42 + 3
        );
        assert_eq!(
            encode_ean8("12345670").expect("encode").width(),
            3 + 28 + 5 + 28 + 3
        );
        assert_eq!(
            encode_upca("123456789012").expect("encode").width(),
            3 + 42 + 5 + 42 + 3
        );
    }
}
