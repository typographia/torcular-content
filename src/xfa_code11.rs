//! Code 11 (XFA `code11`), Intermec 1977.
//!
//! Each character is five elements (bar, space, bar, space, bar), wide = 2
//! narrow = 1, with one narrow space between characters.  `*` starts and
//! stops.  A mod-11 C check character always follows the data; a K character
//! (also mod 11) is added when the data has more than ten characters.

/// Quiet zone either side, in narrow modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// Longest value accepted.
pub const MAX_VALUE_CHARS: usize = 80;

/// Wide-element masks for 0-9, `-` (index 10) and `*` (index 11).
const WIDE: [[bool; 5]; 12] = [
    [false, false, false, false, true],
    [true, false, false, false, true],
    [false, true, false, false, true],
    [true, true, false, false, false],
    [false, false, true, false, true],
    [true, false, true, false, false],
    [false, true, true, false, false],
    [false, false, false, true, true],
    [true, false, false, true, false],
    [true, false, false, false, false],
    [false, false, true, false, false],
    [false, false, true, true, false],
];

const ALPHABET: &str = "0123456789-";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code11Symbol {
    modules: Vec<bool>,
    /// Data plus the check character(s), without start/stop.
    payload: String,
}

impl Code11Symbol {
    pub fn width(&self) -> usize {
        self.modules.len()
    }

    pub fn is_dark(&self, index: usize) -> bool {
        self.modules.get(index).copied().unwrap_or(false)
    }

    /// Encoded data followed by C (and K when the data exceeds ten).
    pub fn payload(&self) -> &str {
        &self.payload
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code11Error {
    Empty,
    NotCode11(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for Code11Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotCode11(ch) => write!(f, "character {ch:?} is not 0-9 or '-'"),
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
        }
    }
}

pub fn encode(value: &str) -> Result<Code11Symbol, Code11Error> {
    if value.is_empty() {
        return Err(Code11Error::Empty);
    }
    if !value.chars().all(|ch| ch.is_ascii_digit() || ch == '-') {
        return Err(Code11Error::NotCode11(
            value
                .chars()
                .find(|ch| !ch.is_ascii_digit() && *ch != '-')
                .unwrap(),
        ));
    }
    if value.chars().count() > MAX_VALUE_CHARS {
        return Err(Code11Error::TooLong {
            length: value.chars().count(),
            limit: MAX_VALUE_CHARS,
        });
    }
    let mut payload = value.to_string();
    let check_c = checksum(&payload, 10);
    payload.push(char_for(check_c));
    if value.chars().count() > 10 {
        let check_k = checksum(&payload, 9);
        payload.push(char_for(check_k));
    }

    let mut modules = Vec::new();
    let mut dark = true;
    let mut push = |elements: usize, dark: &mut bool, modules: &mut Vec<bool>| {
        modules.extend(std::iter::repeat_n(*dark, elements));
        *dark = !*dark;
    };
    let append = |pattern: &[bool; 5], dark: &mut bool, modules: &mut Vec<bool>| {
        for &wide in pattern {
            // The closure above is reused through an explicit loop.
            let elements = if wide { 2 } else { 1 };
            modules.extend(std::iter::repeat_n(*dark, elements));
            *dark = !*dark;
        }
    };
    append(&WIDE[11], &mut dark, &mut modules); // start *
    push(1, &mut dark, &mut modules); // separator
    for ch in payload.chars() {
        let index = ALPHABET.find(ch).expect("payload is a Code 11 character");
        append(&WIDE[index], &mut dark, &mut modules);
        push(1, &mut dark, &mut modules);
    }
    append(&WIDE[11], &mut dark, &mut modules); // stop *
    Ok(Code11Symbol { modules, payload })
}

fn char_for(value: usize) -> char {
    ALPHABET.chars().nth(value).expect("check value is 0..11")
}

fn checksum(payload: &str, weight_max: usize) -> usize {
    let mut weight = 1;
    let mut total = 0;
    for ch in payload.chars().rev() {
        let value = if ch == '-' {
            10
        } else {
            ch.to_digit(10).unwrap() as usize
        };
        total += value * weight;
        weight += 1;
        if weight > weight_max {
            weight = 1;
        }
    }
    total % 11
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_data_gets_only_the_c_check() {
        // 3*1 + 2*2 + 1*3 = 10 -> '-'.
        let symbol = encode("123").expect("encode");
        assert_eq!(symbol.payload(), "123-");
        // start 7 + separator 1 + 1 (10001 = 7) +1 + 2 (01001 = 7) +1
        // + 3 (11000 = 7) +1 + '-' (00100 = 6) +1 + stop 7.
        assert_eq!(symbol.width(), 7 + 1 + 7 + 1 + 7 + 1 + 7 + 1 + 6 + 1 + 7);
        assert!(symbol.is_dark(0));
        assert!(symbol.is_dark(symbol.width() - 1));
    }

    #[test]
    fn long_data_adds_the_k_check() {
        let symbol = encode("123456789012").expect("encode");
        assert_eq!(symbol.payload(), "123456789012-8");
    }

    #[test]
    fn rejects_empty_letters_and_overlong_values() {
        assert_eq!(encode(""), Err(Code11Error::Empty));
        assert_eq!(encode("12A"), Err(Code11Error::NotCode11('A')));
        assert!(matches!(
            encode(&"1".repeat(MAX_VALUE_CHARS + 1)),
            Err(Code11Error::TooLong { .. })
        ));
    }
}
