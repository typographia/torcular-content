//! Code 39 symbol encoder for XFA barcode widgets (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns a value into the module string (start, data, stop), and the painter
//! (`crate::xfa_marks::code39_ops`) owns the module and quiet-zone geometry.
//!
//! Reference:
//! - ISO/IEC 16388 Code 39 defines 43 characters plus `*` as the start/stop
//!   delimiter.  Every character is nine elements (five bars, four spaces),
//!   three of them wide; a narrow inter-character space separates characters.
//! - pdfium's `kOnedCode39Alphabet`, `kOnedCode39CharacterEncoding` and
//!   `CBC_OnedCode39Writer::Encode`
//!   (fxbarcode/oned/BC_OnedCode39Writer.cpp:37-58,155-205) are the source
//!   of the table and of the module order, and
//!   `BC_OnedCode39Writer_unittest.cpp:39-51,61-90` pins the exact module
//!   strings for ratio 2 and 3.  The XFA type `"code3Of9"` maps to
//!   `BC_TYPE::kCode39` (xfa/fxfa/cxfa_ffbarcode.cpp:94).
//! - pdfium's `Encode` writes the characters in reverse order and then
//!   reverses the whole module array; the double reversal restores the
//!   character order but also mirrors each character's element widths.  The
//!   unittest expects that mirrored table order, so this port keeps the same
//!   two steps rather than "simplifying" them away.
//! - `wideNarrowRatio` accepts 2 or 3 and defaults to 3
//!   (BC_OnedCode39Writer.h:35, BC_OnedCode39Writer.cpp:147-155); other
//!   values are rejected by pdfium and leave the default in place.
//! - `CalcCheckSum` refuses values longer than 80 characters
//!   (BC_OnedCode39Writer.cpp:62-64).  XFA `checksum="auto"` enables
//!   `calc_checksum_` (CXFA_FFBarcode::UpdateWidget calls SetCalChecksum,
//!   cxfa_ffbarcode.cpp:196), and Code 39 always forces `print_checksum_`
//!   on (cxfa_ffbarcode.cpp:252), so the mod-43 character is appended to
//!   both the symbol and the label.
//!
//! The ISO 16388 ten-module quiet zone is applied by the painter; pdfium's
//! 1D writer stretches the symbol across the widget with no quiet zone
//! (BC_OneDimWriter.cpp:255-289), the same deliberate difference as Code 128.

/// Characters in encoding-table order; `*` is the start/stop delimiter.
const ALPHABET: [char; 44] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I',
    'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', '-', '.',
    ' ', '*', '$', '/', '+', '%',
];

/// Check-character table: the encoding alphabet without the `*` delimiter.
const CHECKSUM: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. $/+%";

/// Nine-element width masks: bit set means a wide element, clear means narrow.
const ENCODING: [u16; 44] = [
    0x0034, 0x0121, 0x0061, 0x0160, 0x0031, 0x0130, 0x0070, 0x0025, 0x0124, 0x0064, 0x0109, 0x0049,
    0x0148, 0x0019, 0x0118, 0x0058, 0x000D, 0x010C, 0x004C, 0x001C, 0x0103, 0x0043, 0x0142, 0x0013,
    0x0112, 0x0052, 0x0007, 0x0106, 0x0046, 0x0016, 0x0181, 0x00C1, 0x01C0, 0x0091, 0x0190, 0x00D0,
    0x0085, 0x0184, 0x00C4, 0x0094, 0x00A8, 0x00A2, 0x008A, 0x002A,
];

/// Index of `*` in [ALPHABET].
const START_STOP: usize = 39;

/// Default wide-to-narrow element ratio.
pub const DEFAULT_WIDE_NARROW_RATIO: u8 = 3;

/// Ratio pdfium's `SetWideNarrowRatio` accepts; anything else keeps the
/// default.
pub fn wide_narrow_ratio(requested: Option<i8>) -> u8 {
    match requested {
        Some(2) => 2,
        Some(3) => 3,
        _ => DEFAULT_WIDE_NARROW_RATIO,
    }
}

/// Longest value pdfium's Code 39 writer accepts.
pub const MAX_VALUE_CHARS: usize = 80;

/// ISO/IEC 16388 quiet zone on each side of the symbol, in modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// A rendered Code 39 symbol: one `bool` per module, dark = bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code39Symbol {
    modules: Vec<bool>,
}

impl Code39Symbol {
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
pub enum Code39Error {
    Empty,
    NotCode39(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for Code39Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotCode39(ch) => {
                write!(f, "character {ch:?} is outside the Code 39 alphabet")
            }
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
        }
    }
}

/// Encodes `value` with the default wide/narrow ratio.
pub fn encode(value: &str) -> Result<Code39Symbol, Code39Error> {
    encode_with_ratio(value, DEFAULT_WIDE_NARROW_RATIO)
}

/// Encodes `value` with a wide/narrow ratio of 2 or 3.  Lowercase ASCII is
/// upper-cased and one leading/trailing `*` is dropped, as pdfium
/// `FilterContents` does; every other character must be in the Code 39
/// alphabet.
pub fn encode_with_ratio(value: &str, ratio: u8) -> Result<Code39Symbol, Code39Error> {
    encode_with_options(value, ratio, false)
}

/// Converts ASCII to the extended Code 39 shift pairs, following ZXing's
/// Code39Writer.tryToConvertToExtendedMode.  Characters already in the base
/// alphabet pass through unchanged.
pub fn to_extended(value: &str) -> Result<String, Code39Error> {
    let mut extended = String::with_capacity(value.len() * 2);
    for ch in value.chars() {
        let code = ch as u32;
        match code {
            0 => extended.push_str("%U"),
            32 | 45 | 46 => extended.push(ch),
            64 => extended.push_str("%V"),
            96 => extended.push_str("%W"),
            1..=26 => {
                extended.push('$');
                extended.push((b'A' + (code as u8 - 1)) as char);
            }
            27..=31 => {
                extended.push('%');
                extended.push((b'A' + (code as u8 - 27)) as char);
            }
            33..=44 | 47 | 58 => {
                extended.push('/');
                extended.push((b'A' + (code as u8 - 33)) as char);
            }
            48..=57 => extended.push(ch),
            59..=63 => {
                extended.push('%');
                extended.push((b'F' + (code as u8 - 59)) as char);
            }
            65..=90 => extended.push(ch),
            91..=95 => {
                extended.push('%');
                extended.push((b'K' + (code as u8 - 91)) as char);
            }
            97..=122 => {
                extended.push('+');
                extended.push((b'A' + (code as u8 - 97)) as char);
            }
            123..=127 => {
                extended.push('%');
                extended.push((b'P' + (code as u8 - 123)) as char);
            }
            _ => return Err(Code39Error::NotCode39(ch)),
        }
    }
    Ok(extended)
}

/// Encodes ASCII through the extended shift pairs, then the usual Code 39
/// serializer (the 80-character limit applies to the converted string).
pub fn encode_extended(
    value: &str,
    ratio: u8,
    checksum: bool,
) -> Result<Code39Symbol, Code39Error> {
    let extended = to_extended(value)?;
    encode_with_options(&extended, ratio, checksum)
}

/// Code 39 check character (mod 43), computed over the filtered value.
///
/// Mirrors pdfium CalcCheckSum (BC_OnedCode39Writer.cpp:63-84): characters
/// are upper-cased, a leading and a trailing `*` are dropped by
/// FilterContents, an interior `*` contributes nothing to the sum, and the
/// table has the 43 characters without `*`.  None when the value is not
/// encodable.
pub fn check_character(value: &str) -> Option<char> {
    let chars = normalized(value).ok()?;
    Some(checksum_char(&chars))
}

/// Encodes `value` with a wide/narrow ratio of 2 or 3, optionally appending
/// the mod-43 check character to the symbol.  Lowercase ASCII is upper-cased
/// and a leading/trailing `*` is dropped, as pdfium FilterContents does;
/// every other character must be in the Code 39 alphabet.
pub fn encode_with_options(
    value: &str,
    ratio: u8,
    checksum: bool,
) -> Result<Code39Symbol, Code39Error> {
    let chars = normalized(value)?;
    let ratio = if ratio == 2 { 2 } else { 3 };
    let mut indices = Vec::with_capacity(chars.len() + 1);
    for ch in &chars {
        let index = ALPHABET
            .iter()
            .position(|candidate| candidate == ch)
            .expect("normalized character is in the alphabet");
        indices.push(index);
    }
    if checksum {
        let check = checksum_char(&chars);
        indices.push(
            ALPHABET
                .iter()
                .position(|candidate| *candidate == check)
                .expect("check character is in the alphabet"),
        );
    }

    // pdfium builds start, a narrow space, the characters in reverse order,
    // then the stop; the final reverse restores the character order while
    // mirroring each character's element widths (see the module docs).
    let mut modules = Vec::new();
    push_character(&mut modules, START_STOP, ratio);
    push_narrow_space(&mut modules);
    for &index in indices.iter().rev() {
        push_character(&mut modules, index, ratio);
        push_narrow_space(&mut modules);
    }
    push_character(&mut modules, START_STOP, ratio);
    modules.reverse();
    Ok(Code39Symbol { modules })
}

/// FilterContents normalization: length limit on the input, one leading and
/// one trailing `*` removed, ASCII upper-case, every character in the
/// alphabet.
fn normalized(value: &str) -> Result<Vec<char>, Code39Error> {
    if value.is_empty() {
        return Err(Code39Error::Empty);
    }
    if value.chars().count() > MAX_VALUE_CHARS {
        return Err(Code39Error::TooLong {
            length: value.chars().count(),
            limit: MAX_VALUE_CHARS,
        });
    }
    let mut chars: Vec<char> = value.chars().collect();
    if chars.first() == Some(&'*') {
        chars.remove(0);
    }
    if chars.last() == Some(&'*') {
        chars.pop();
    }
    let mut out = Vec::with_capacity(chars.len());
    for ch in chars {
        let upper = ch.to_ascii_uppercase();
        if !ALPHABET.contains(&upper) {
            return Err(Code39Error::NotCode39(ch));
        }
        out.push(upper);
    }
    Ok(out)
}

fn checksum_char(chars: &[char]) -> char {
    let mut sum = 0usize;
    for ch in chars {
        if *ch == '*' {
            continue;
        }
        sum += ALPHABET
            .iter()
            .position(|candidate| candidate == ch)
            .expect("normalized character is in the alphabet");
    }
    CHECKSUM
        .chars()
        .nth(sum % CHECKSUM.chars().count())
        .expect("43 characters")
}

fn push_character(modules: &mut Vec<bool>, index: usize, ratio: u8) {
    for element in 0..9 {
        let wide = ENCODING[index] & (1 << element) != 0;
        let width = if wide { ratio } else { 1 };
        let dark = element % 2 == 0;
        modules.extend(std::iter::repeat(dark).take(usize::from(width)));
    }
}

fn push_narrow_space(modules: &mut Vec<bool>) {
    modules.push(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(symbol: &Code39Symbol) -> String {
        symbol
            .modules
            .iter()
            .map(|dark| if *dark { '#' } else { ' ' })
            .collect()
    }

    /// The module strings from pdfium's `BC_OnedCode39Writer_unittest.cpp`.
    #[test]
    fn encodes_pdfium_unittest_vectors() {
        let ratio3 = concat!(
            "#   # ### ### # ", // * start
            "# ### ### #   # ", // P
            "# # ###   # ### ", // D
            "# ### ###   # # ", // F
            "# ### #   ### # ", // I
            "###   # # # ### ", // U
            "### ### # #   # ", // M
            "#   # ### ### #",  // * stop
        );
        assert_eq!(render(&encode("PDFIUM").expect("encode")), ratio3);

        let ratio2 = concat!(
            "#  # ## ## # ",
            "# ## ## #  # ",
            "# # ##  # ## ",
            "# ## ##  # # ",
            "# ## #  ## # ",
            "##  # # # ## ",
            "## ## # #  # ",
            "#  # ## ## #",
        );
        assert_eq!(
            render(&encode_with_ratio("PDFIUM", 2).expect("encode")),
            ratio2
        );

        let digits = concat!(
            "#   # ### ### # ",
            "### #   # # ### ", // 1
            "# ###   # # ### ", // 2
            "### ###   # # # ", // 3
            "#   # ### ### #",
        );
        assert_eq!(render(&encode("123").expect("encode")), digits);
    }

    #[test]
    fn empty_value_wins_over_every_other_check() {
        assert_eq!(encode(""), Err(Code39Error::Empty));
    }

    #[test]
    fn rejects_characters_outside_the_alphabet() {
        assert_eq!(encode("Aé"), Err(Code39Error::NotCode39('é')));
        assert_eq!(encode("A!"), Err(Code39Error::NotCode39('!')));
    }

    #[test]
    fn lowercases_to_uppercase() {
        assert_eq!(encode("abc"), encode("ABC"));
    }

    #[test]
    fn enforces_the_eighty_character_limit() {
        let value = "A".repeat(MAX_VALUE_CHARS);
        assert!(encode(&value).is_ok());
        assert_eq!(
            encode(&"A".repeat(MAX_VALUE_CHARS + 1)),
            Err(Code39Error::TooLong {
                length: MAX_VALUE_CHARS + 1,
                limit: MAX_VALUE_CHARS,
            })
        );
    }

    #[test]
    fn wide_narrow_ratio_accepts_only_two_and_three() {
        assert_eq!(wide_narrow_ratio(None), 3);
        assert_eq!(wide_narrow_ratio(Some(2)), 2);
        assert_eq!(wide_narrow_ratio(Some(3)), 3);
        assert_eq!(wide_narrow_ratio(Some(1)), 3);
        assert_eq!(wide_narrow_ratio(Some(4)), 3);
    }

    #[test]
    fn extended_ascii_uses_the_shift_pairs() {
        assert_eq!(to_extended("abc").unwrap(), "+A+B+C");
        assert_eq!(to_extended("\0").unwrap(), "%U");
        assert_eq!(to_extended("@").unwrap(), "%V");
        assert_eq!(to_extended("~").unwrap(), "%S");
        assert_eq!(
            encode_extended("abc", 3, false).unwrap(),
            encode_with_options("+A+B+C", 3, false).unwrap()
        );
        assert_eq!(
            encode_extended("abc", 3, true).unwrap(),
            encode_with_options("+A+B+C", 3, true).unwrap()
        );
        assert!(matches!(to_extended("é"), Err(Code39Error::NotCode39('é'))));
    }

    #[test]
    fn check_character_matches_pdfium_mod_43() {
        assert_eq!(check_character("123"), Some('6'));
        assert_eq!(check_character("ABC123"), Some('$'));
        assert_eq!(check_character("PDFIUM"), Some('.'));
        // FilterContents drops the outer stars; an interior star is encoded
        // but contributes nothing to the sum.
        assert_eq!(check_character("*ABC*"), Some('X'));
        assert_eq!(check_character("A*B"), Some('L'));
        assert_eq!(check_character("ab!"), None);
        assert_eq!(check_character(""), None);
    }

    #[test]
    fn checksum_appends_one_character_to_the_symbol() {
        let plain = encode_with_ratio("123", 3).expect("encode");
        let checked = encode_with_options("123", 3, true).expect("encode");
        // The check character occupies the same 16 modules as any other
        // Code 39 character at ratio 3.
        assert_eq!(checked.width(), plain.width() + 16);
        // Appending the check character is the same as encoding it as data.
        assert_eq!(
            checked,
            encode_with_options("1236", 3, false).expect("encode")
        );
    }

    #[test]
    fn outer_stars_are_filtered_like_pdfium() {
        assert_eq!(
            encode("*ABC*").expect("encode"),
            encode("ABC").expect("encode")
        );
        assert_ne!(
            encode("A*B").expect("encode"),
            encode("AB").expect("encode")
        );
        assert_eq!(
            encode("abc").expect("encode"),
            encode("ABC").expect("encode")
        );
    }

    #[test]
    fn symbol_geometry_is_sixteen_modules_per_character_plus_thirty_one() {
        // start(15) + space(1) + n*(char 15 + space 1) + stop(15).
        for (value, chars) in [("A", 1), ("123", 3), ("PDFIUM", 6)] {
            assert_eq!(
                encode(value).expect("encode").width(),
                31 + 16 * chars,
                "{value}"
            );
            assert_eq!(
                encode_with_ratio(value, 2).expect("encode").width(),
                25 + 13 * chars,
                "{value}"
            );
        }
    }
}
