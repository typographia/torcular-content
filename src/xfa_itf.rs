//! Interleaved 2 of 5 (XFA `code2Of5Interleaved`), ANSI/AIM BC2-1995.
//!
//! Digits are encoded in pairs: the first digit's five bars and the second
//! digit's five spaces interleave.  Exactly two of each digit's five elements
//! are wide.  Start is four narrow elements, stop is wide-narrow-narrow.

/// Quiet zone either side, in narrow modules (ITF requires 10X).
pub const QUIET_ZONE_MODULES: usize = 10;

/// Longest value accepted, matching pdfium's 1D content-size guard.
pub const MAX_VALUE_CHARS: usize = 8192;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItfSymbol {
    modules: Vec<bool>,
}

impl ItfSymbol {
    pub fn width(&self) -> usize {
        self.modules.len()
    }

    pub fn is_dark(&self, index: usize) -> bool {
        self.modules.get(index).copied().unwrap_or(false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItfError {
    Empty,
    NotDigits(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for ItfError {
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

/// Encodes with the default 3:1 wide/narrow ratio.
pub fn encode(value: &str) -> Result<ItfSymbol, ItfError> {
    encode_with_ratio(value, 3)
}

/// Encodes with a 2:1 or 3:1 ratio.  An odd digit count is left-padded with
/// zero, the usual ITF pairing rule.
pub fn encode_with_ratio(value: &str, ratio: u8) -> Result<ItfSymbol, ItfError> {
    if value.is_empty() {
        return Err(ItfError::Empty);
    }
    let mut digits = Vec::with_capacity(value.len() + 1);
    for ch in value.chars() {
        let Some(digit) = ch.to_digit(10) else {
            return Err(ItfError::NotDigits(ch));
        };
        digits.push(digit as u8);
    }
    if digits.len() > MAX_VALUE_CHARS {
        return Err(ItfError::TooLong {
            length: digits.len(),
            limit: MAX_VALUE_CHARS,
        });
    }
    if digits.len() % 2 == 1 {
        digits.insert(0, 0);
    }
    let ratio = if ratio == 2 { 2 } else { 3 };
    let width = |wide: bool| if wide { ratio as usize } else { 1 };
    let mut modules = Vec::new();
    let mut dark = true;
    let mut push = |elements: usize, dark: &mut bool, modules: &mut Vec<bool>| {
        modules.extend(std::iter::repeat_n(*dark, elements));
        *dark = !*dark;
    };
    // Start: narrow bar/space/bar/space.
    for _ in 0..4 {
        push(1, &mut dark, &mut modules);
    }
    for pair in digits.chunks_exact(2) {
        let bars = WIDE[pair[0] as usize];
        let spaces = WIDE[pair[1] as usize];
        for index in 0..5 {
            push(width(bars[index]), &mut dark, &mut modules);
            push(width(spaces[index]), &mut dark, &mut modules);
        }
    }
    // Stop: wide bar, narrow space, narrow bar.
    push(ratio as usize, &mut dark, &mut modules);
    push(1, &mut dark, &mut modules);
    push(1, &mut dark, &mut modules);
    Ok(ItfSymbol { modules })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_pairs_with_the_standard_width() {
        let symbol = encode_with_ratio("1234", 3).expect("encode");
        // start 4 + two pairs of 18 + stop 5 = 45 modules.
        assert_eq!(symbol.width(), 45);
        assert!(symbol.is_dark(0));
        assert!(!symbol.is_dark(1));
        assert!(symbol.is_dark(2));
        assert!(!symbol.is_dark(3));
        assert!(symbol.is_dark(symbol.width() - 1));
        assert_eq!(encode_with_ratio("1234", 2).unwrap().width(), 36);
    }

    #[test]
    fn odd_digit_count_gets_a_leading_zero() {
        assert_eq!(encode("123").unwrap(), encode("0123").unwrap());
    }

    #[test]
    fn rejects_empty_non_digits_and_overlong_values() {
        assert_eq!(encode(""), Err(ItfError::Empty));
        assert_eq!(encode("12a"), Err(ItfError::NotDigits('a')));
        assert!(matches!(
            encode(&"1".repeat(MAX_VALUE_CHARS + 1)),
            Err(ItfError::TooLong { .. })
        ));
    }
}
