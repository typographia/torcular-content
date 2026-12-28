//! Non-interleaved 2 of 5 encoders for XFA barcode widgets (XFA-2d).
//!
//! The XFA type names are `code2Of5Standard`, `code2Of5Industrial` and
//! `code2Of5Matrix` (pdfium's `kBarCodeData`, xfa/fxfa/cxfa_ffbarcode.cpp:
//! 40,54,60).  pdfium maps all three to `BC_TYPE::kUnknown`, so there is no
//! reference writer to port; the chosen conventions follow the public
//! symbology references and are pinned by the module tests.
//!
//! All three variants encode digits 0-9 with the two-out-of-five width table
//! (two wide elements and three narrow elements per digit), no automatically
//! appended check digit, and a 10X quiet zone applied by the painter.
//!
//! - **Standard 2 of 5** (also called Code 2 of 5): five bars per digit, two
//!   of them wide, with narrow spaces and a narrow inter-character gap.  The
//!   start is the fixed 8-module pattern `11011010` (2-1-2-1-1-1) and the
//!   stop `11010110` (2-1-1-1-2-1), following NBarCodes `Standard25` and the
//!   barcode-coder Standard 2 of 5 specification (N = 1 module, W = 3
//!   modules, but guard bars stay two modules wide).  The optional mod-10/3
//!   check digit is not added, matching the XFA/ITF convention.
//! - **Industrial 2 of 5**: the same five-bar/narrow-space digits, but the
//!   start is `3-1-3-1-1-1` and the stop `3-1-1-1-3` at a 3:1 ratio, as in
//!   libzint `zint_c25ind` (`backend/2of5.c`, `C25IndustStartStop`) and
//!   BWIPP `industrial2of5` / `code2of5.ps` version `industrial`.
//! - **Matrix 2 of 5**: each digit is five alternating elements (three bars
//!   and two spaces) with two wide elements and a narrow inter-character
//!   space, giving six elements per digit.  The start is `3-1-1-1-1-1` and
//!   the stop `3-1-1-1-1` at 3:1, following BWIPP `matrix2of5` /
//!   `code2of5.ps` version `matrix`.  libzint calls this variant Standard
//!   (`zint_c25standard`, `C25MatrixTable`) and gives its start/stop a
//!   4-module wide bar (`411111` / `41111`); the 3-module guard matches the
//!   BWIPP table and the 3:1 data ratio chosen here.
//!
//! The wide/narrow ratio is 2:1 or 3:1 (default 3:1); invalid values keep the
//! default, matching `xfa_itf` and `xfa_code39`.

/// Quiet zone either side, in narrow modules (2 of 5 requires 10X).
pub const QUIET_ZONE_MODULES: usize = 10;

/// Longest value accepted, matching pdfium's 1D content-size guard.
pub const MAX_VALUE_CHARS: usize = 8192;

/// Default wide-to-narrow element ratio.
pub const DEFAULT_WIDE_NARROW_RATIO: u8 = 3;

/// Ratio accepted by the 2 of 5 encoders; anything other than 2 keeps 3.
pub fn wide_narrow_ratio(requested: Option<i8>) -> u8 {
    match requested {
        Some(2) => 2,
        _ => DEFAULT_WIDE_NARROW_RATIO,
    }
}

/// Wide element mask for digits 0..9; exactly two entries are true.
const WIDE: [[bool; 5]; 10] = [
    [false, false, true, true, false],
    [true, false, false, false, true],
    [false, true, false, false, true],
    [true, true, false, false, false],
    [false, false, true, false, true],
    [true, false, true, false, false],
    [false, true, true, false, false],
    [false, false, false, true, true],
    [true, false, false, true, false],
    [false, true, false, true, false],
];

/// The three non-interleaved 2 of 5 conventions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code2Of5Variant {
    Standard,
    Industrial,
    Matrix,
}

/// A rendered 2 of 5 symbol: one `bool` per module, dark = bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code2Of5Symbol {
    modules: Vec<bool>,
}

impl Code2Of5Symbol {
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
pub enum Code2Of5Error {
    Empty,
    NotDigits(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for Code2Of5Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotDigits(ch) => write!(f, "character {ch:?} is not a digit"),
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
        }
    }
}

/// Encodes a Standard 2 of 5 symbol with the default 3:1 ratio.
pub fn encode_standard(value: &str) -> Result<Code2Of5Symbol, Code2Of5Error> {
    encode_with_ratio(value, Code2Of5Variant::Standard, DEFAULT_WIDE_NARROW_RATIO)
}

/// Encodes an Industrial 2 of 5 symbol with the default 3:1 ratio.
pub fn encode_industrial(value: &str) -> Result<Code2Of5Symbol, Code2Of5Error> {
    encode_with_ratio(
        value,
        Code2Of5Variant::Industrial,
        DEFAULT_WIDE_NARROW_RATIO,
    )
}

/// Encodes a Matrix 2 of 5 symbol with the default 3:1 ratio.
pub fn encode_matrix(value: &str) -> Result<Code2Of5Symbol, Code2Of5Error> {
    encode_with_ratio(value, Code2Of5Variant::Matrix, DEFAULT_WIDE_NARROW_RATIO)
}

/// Encodes `value` in the requested non-interleaved 2 of 5 variant with the
/// default 3:1 ratio.
pub fn encode(value: &str, variant: Code2Of5Variant) -> Result<Code2Of5Symbol, Code2Of5Error> {
    encode_with_ratio(value, variant, DEFAULT_WIDE_NARROW_RATIO)
}

/// Encodes `value` with a 2:1 or 3:1 wide/narrow ratio.  Any other ratio
/// keeps the 3:1 default.
pub fn encode_with_ratio(
    value: &str,
    variant: Code2Of5Variant,
    ratio: u8,
) -> Result<Code2Of5Symbol, Code2Of5Error> {
    if value.is_empty() {
        return Err(Code2Of5Error::Empty);
    }
    let mut digits = Vec::with_capacity(value.len());
    for ch in value.chars() {
        let Some(digit) = ch.to_digit(10) else {
            return Err(Code2Of5Error::NotDigits(ch));
        };
        digits.push(digit as u8);
    }
    if digits.len() > MAX_VALUE_CHARS {
        return Err(Code2Of5Error::TooLong {
            length: digits.len(),
            limit: MAX_VALUE_CHARS,
        });
    }
    let ratio = if ratio == 2 { 2 } else { 3 };
    let mut modules = Vec::new();
    let mut dark = true;
    match variant {
        Code2Of5Variant::Standard => {
            // Fixed 8-module guards: 11011010 and 11010110.
            push_widths(&mut modules, &[2, 1, 2, 1, 1, 1], &mut dark);
            for digit in digits {
                push_five_bars(&mut modules, digit as usize, ratio, &mut dark);
            }
            push_widths(&mut modules, &[2, 1, 1, 1, 2, 1], &mut dark);
        }
        Code2Of5Variant::Industrial => {
            let wide = usize::from(ratio);
            push_widths(&mut modules, &[wide, 1, wide, 1, 1, 1], &mut dark);
            for digit in digits {
                push_five_bars(&mut modules, digit as usize, ratio, &mut dark);
            }
            push_widths(&mut modules, &[wide, 1, 1, 1, wide], &mut dark);
        }
        Code2Of5Variant::Matrix => {
            let wide = usize::from(ratio);
            push_widths(&mut modules, &[wide, 1, 1, 1, 1, 1], &mut dark);
            for digit in digits {
                let mask = WIDE[digit as usize];
                let mut widths = [0usize; 6];
                for (index, slot) in widths.iter_mut().take(5).enumerate() {
                    *slot = if mask[index] { wide } else { 1 };
                }
                widths[5] = 1;
                push_widths(&mut modules, &widths, &mut dark);
            }
            push_widths(&mut modules, &[wide, 1, 1, 1, 1], &mut dark);
        }
    }
    Ok(Code2Of5Symbol { modules })
}

fn push_five_bars(modules: &mut Vec<bool>, digit: usize, ratio: u8, dark: &mut bool) {
    let mask = WIDE[digit];
    let wide = usize::from(ratio);
    let widths = [
        if mask[0] { wide } else { 1 },
        1,
        if mask[1] { wide } else { 1 },
        1,
        if mask[2] { wide } else { 1 },
        1,
        if mask[3] { wide } else { 1 },
        1,
        if mask[4] { wide } else { 1 },
        1,
    ];
    push_widths(modules, &widths, dark);
}

fn push_widths(modules: &mut Vec<bool>, widths: &[usize], dark: &mut bool) {
    for &width in widths {
        modules.extend(std::iter::repeat_n(*dark, width));
        *dark = !*dark;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(symbol: &Code2Of5Symbol) -> String {
        symbol
            .modules
            .iter()
            .map(|dark| if *dark { '#' } else { ' ' })
            .collect()
    }

    fn run_widths(symbol: &Code2Of5Symbol) -> Vec<usize> {
        let mut widths = Vec::new();
        let mut current = symbol.is_dark(0);
        let mut count = 0usize;
        for index in 0..symbol.width() {
            let dark = symbol.is_dark(index);
            if dark == current {
                count += 1;
            } else {
                widths.push(count);
                current = dark;
                count = 1;
            }
        }
        widths.push(count);
        widths
    }

    #[test]
    fn standard_pins_start_stop_and_digit_widths() {
        let zero = encode_standard("0").expect("encode");
        assert_eq!(
            render(&zero),
            concat!(
                "## ## # ",       // start 11011010
                "# # ### ### # ", // digit 0: 1 0 1 0 111 0 111 0 1 0
                "## # ## ",       // stop 11010110
            )
        );
        assert_eq!(zero.width(), 30);
        assert_eq!(encode_standard("1234").unwrap().width(), 72);
        assert_eq!(encode_standard("12345").unwrap().width(), 86);
    }

    #[test]
    fn industrial_matches_bwipp_and_zint_vectors() {
        assert_eq!(encode_industrial("0").unwrap().width(), 33);
        assert_eq!(encode_industrial("1234").unwrap().width(), 75);
        assert_eq!(encode_industrial("12345").unwrap().width(), 89);
        // BWIPP industrial2of5.ps.test: (26) module widths.
        assert_eq!(
            run_widths(&encode_industrial("26").unwrap()),
            [
                3, 1, 3, 1, 1, 1, 1, 1, 3, 1, 1, 1, 1, 1, 3, 1, 1, 1, 3, 1, 3, 1, 1, 1, 1, 1, 3, 1,
                1, 1, 3,
            ]
        );
    }

    #[test]
    fn matrix_matches_bwipp_vector() {
        assert_eq!(encode_matrix("0").unwrap().width(), 25);
        assert_eq!(encode_matrix("1234").unwrap().width(), 55);
        assert_eq!(encode_matrix("12345").unwrap().width(), 65);
        // BWIPP matrix2of5.ps.test: (87654321) module widths.
        assert_eq!(
            run_widths(&encode_matrix("87654321").unwrap()),
            [
                3, 1, 1, 1, 1, 1, 3, 1, 1, 3, 1, 1, 1, 1, 1, 3, 3, 1, 1, 3, 3, 1, 1, 1, 3, 1, 3, 1,
                1, 1, 1, 1, 3, 1, 3, 1, 3, 3, 1, 1, 1, 1, 1, 3, 1, 1, 3, 1, 3, 1, 1, 1, 3, 1, 3, 1,
                1, 1, 1,
            ]
        );
    }

    #[test]
    fn ratio_two_narrows_data_but_keeps_standard_guards() {
        let standard3 = encode_with_ratio("1234", Code2Of5Variant::Standard, 3).unwrap();
        let standard2 = encode_with_ratio("1234", Code2Of5Variant::Standard, 2).unwrap();
        assert_eq!(standard3.width(), 72);
        assert_eq!(standard2.width(), 64);
        // Standard's start/stop are fixed 8-module patterns, not ratio widths.
        assert_eq!(render(&standard2)[..8], render(&standard3)[..8]);
        assert_eq!(
            render(&standard2)[standard2.width() - 8..],
            render(&standard3)[standard3.width() - 8..]
        );
        assert_eq!(
            encode_with_ratio("1234", Code2Of5Variant::Industrial, 2)
                .unwrap()
                .width(),
            63
        );
        assert_eq!(
            encode_with_ratio("1234", Code2Of5Variant::Matrix, 2)
                .unwrap()
                .width(),
            45
        );
        // Anything other than 2 keeps the 3:1 default.
        assert_eq!(
            encode_with_ratio("1234", Code2Of5Variant::Matrix, 4).unwrap(),
            encode_matrix("1234").unwrap()
        );
        assert_eq!(wide_narrow_ratio(None), 3);
        assert_eq!(wide_narrow_ratio(Some(2)), 2);
        assert_eq!(wide_narrow_ratio(Some(3)), 3);
        assert_eq!(wide_narrow_ratio(Some(1)), 3);
        assert_eq!(wide_narrow_ratio(Some(4)), 3);
    }

    #[test]
    fn encode_matches_the_variant_helpers() {
        for value in ["0", "1234", "12345"] {
            assert_eq!(
                encode(value, Code2Of5Variant::Standard).unwrap(),
                encode_standard(value).unwrap()
            );
            assert_eq!(
                encode(value, Code2Of5Variant::Industrial).unwrap(),
                encode_industrial(value).unwrap()
            );
            assert_eq!(
                encode(value, Code2Of5Variant::Matrix).unwrap(),
                encode_matrix(value).unwrap()
            );
        }
        assert_ne!(
            encode_standard("1234").unwrap(),
            encode_industrial("1234").unwrap()
        );
        assert_ne!(
            encode_industrial("1234").unwrap(),
            encode_matrix("1234").unwrap()
        );
        assert_ne!(
            encode_standard("1234").unwrap(),
            encode_matrix("1234").unwrap()
        );
    }

    #[test]
    fn rejects_empty_non_digits_and_overlong_values() {
        for variant in [
            Code2Of5Variant::Standard,
            Code2Of5Variant::Industrial,
            Code2Of5Variant::Matrix,
        ] {
            assert_eq!(encode("", variant), Err(Code2Of5Error::Empty));
            assert_eq!(encode("12a", variant), Err(Code2Of5Error::NotDigits('a')));
            assert_eq!(encode("12é", variant), Err(Code2Of5Error::NotDigits('é')));
            let value = "1".repeat(MAX_VALUE_CHARS);
            assert!(encode(&value, variant).is_ok());
            assert_eq!(
                encode(&"1".repeat(MAX_VALUE_CHARS + 1), variant),
                Err(Code2Of5Error::TooLong {
                    length: MAX_VALUE_CHARS + 1,
                    limit: MAX_VALUE_CHARS,
                })
            );
        }
    }
}
