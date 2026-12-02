//! Code 93 (XFA `code93`), AIM BC5-1995.
//!
//! Each character is nine modules (three bars, three spaces).  Start and stop
//! are the `*` pattern plus a final termination bar; two mod-47 check
//! characters (C: weight 20, K: weight 15) follow the data.  The encoding
//! table and extended-ASCII mapping follow ZXing's Code93Reader/Writer
//! (Apache-2.0).

/// Quiet zone either side, in modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// Longest converted value accepted, matching ZXing's writer.
pub const MAX_VALUE_CHARS: usize = 80;

const ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. $/+%abcd*";

/// Nine-bit wide/narrow patterns (bit 8 is the first module).  The last
/// entry is the `*` start/stop pattern.
const ENCODINGS: [u16; 48] = [
    0x114, 0x148, 0x144, 0x142, 0x128, 0x124, 0x122, 0x150, 0x112, 0x10A, // 0-9
    0x1A8, 0x1A4, 0x1A2, 0x194, 0x192, 0x18A, 0x168, 0x164, 0x162, 0x134, // A-J
    0x11A, 0x158, 0x14C, 0x146, 0x12C, 0x116, 0x1B4, 0x1B2, 0x1AC, 0x1A6, // K-T
    0x196, 0x19A, 0x16C, 0x166, 0x136, 0x13A, // U-Z
    0x12E, 0x1D4, 0x1D2, 0x1CA, 0x16E, 0x176, 0x1AE, // - . space $ / + %
    0x126, 0x1DA, 0x1D6, 0x132, 0x15E, // a b c d *
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code93Symbol {
    modules: Vec<bool>,
}

impl Code93Symbol {
    pub fn width(&self) -> usize {
        self.modules.len()
    }

    pub fn is_dark(&self, index: usize) -> bool {
        self.modules.get(index).copied().unwrap_or(false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code93Error {
    Empty,
    NotAscii(char),
    TooLong { length: usize, limit: usize },
}

impl std::fmt::Display for Code93Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotAscii(ch) => write!(f, "character {ch:?} is outside ASCII"),
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
        }
    }
}

/// Encodes the basic Code 93 alphabet plus the extended-ASCII shifts.
pub fn encode(value: &str) -> Result<Code93Symbol, Code93Error> {
    if value.is_empty() {
        return Err(Code93Error::Empty);
    }
    let mut contents = convert_to_extended(value)?;
    if contents.chars().count() > MAX_VALUE_CHARS {
        return Err(Code93Error::TooLong {
            length: contents.chars().count(),
            limit: MAX_VALUE_CHARS,
        });
    }
    let check1 = checksum(&contents, 20);
    contents.push(ALPHABET.chars().nth(check1).unwrap());
    let check2 = checksum(&contents, 15);
    contents.push(ALPHABET.chars().nth(check2).unwrap());

    let mut modules = Vec::with_capacity((contents.chars().count() + 3) * 9 + 1);
    append(&mut modules, ENCODINGS[47]);
    for ch in contents.chars() {
        let index = ALPHABET
            .find(ch)
            .expect("converted character is in the alphabet");
        append(&mut modules, ENCODINGS[index]);
    }
    append(&mut modules, ENCODINGS[47]);
    modules.push(true); // termination bar
    Ok(Code93Symbol { modules })
}

fn append(modules: &mut Vec<bool>, pattern: u16) {
    for bit in (0..9).rev() {
        modules.push(pattern & (1 << bit) != 0);
    }
}

fn checksum(contents: &str, max_weight: usize) -> usize {
    let mut weight = 1;
    let mut total = 0;
    for ch in contents.chars().rev() {
        let index = ALPHABET
            .find(ch)
            .expect("checksum input is in the alphabet");
        total += index * weight;
        weight += 1;
        if weight > max_weight {
            weight = 1;
        }
    }
    total % 47
}

/// ZXing Code93Writer.convertToExtended: map ASCII to the base alphabet using
/// the $, %, / and + shift characters.
fn convert_to_extended(value: &str) -> Result<String, Code93Error> {
    let mut extended = String::with_capacity(value.len() * 2);
    for ch in value.chars() {
        let code = ch as u32;
        match code {
            0 => extended.push_str("bU"),
            1..=26 => {
                extended.push('a');
                extended.push((b'A' + (code as u8 - 1)) as char);
            }
            27..=31 => {
                extended.push('b');
                extended.push((b'A' + (code as u8 - 27)) as char);
            }
            32 | 36 | 37 | 43 => extended.push(ch),
            33..=44 => {
                extended.push('c');
                extended.push((b'A' + (code as u8 - b'!')) as char);
            }
            45..=57 => extended.push(ch),
            58 => extended.push_str("cZ"),
            59..=63 => {
                extended.push('b');
                extended.push((b'F' + (code as u8 - b';')) as char);
            }
            64 => extended.push_str("bV"),
            65..=90 => extended.push(ch),
            91..=95 => {
                extended.push('b');
                extended.push((b'K' + (code as u8 - b'[')) as char);
            }
            96 => extended.push_str("bW"),
            97..=122 => {
                extended.push('d');
                extended.push((b'A' + (code as u8 - b'a')) as char);
            }
            123..=127 => {
                extended.push('b');
                extended.push((b'P' + (code as u8 - b'{')) as char);
            }
            _ => return Err(Code93Error::NotAscii(ch)),
        }
    }
    Ok(extended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_follow_the_mod47_weights() {
        // "A": C = 10 (A); K over "AA" right-to-left = 10*1 + 10*2 = 30 (U).
        let symbol = encode("A").expect("encode");
        // start + A + A + U + stop = 5 characters, plus termination bar.
        assert_eq!(symbol.width(), 5 * 9 + 1);
        let pattern = |index: usize| {
            let start = index * 9;
            (0..9).fold(0u16, |value, bit| {
                (value << 1) | u16::from(symbol.is_dark(start + bit))
            })
        };
        assert_eq!(pattern(0), ENCODINGS[47]);
        assert_eq!(pattern(1), ENCODINGS[10]); // A
        assert_eq!(pattern(2), ENCODINGS[10]); // C = A
        assert_eq!(pattern(3), ENCODINGS[30]); // K = U
        assert_eq!(pattern(4), ENCODINGS[47]);
        assert!(symbol.is_dark(symbol.width() - 1));
    }

    #[test]
    fn extended_ascii_uses_the_shift_characters() {
        // Lowercase a -> dA; width = (2 data + 4 framing) * 9 + 1.
        assert_eq!(encode("a").unwrap().width(), 6 * 9 + 1);
        assert!(matches!(encode("é"), Err(Code93Error::NotAscii('é'))));
    }

    #[test]
    fn rejects_empty_and_overlong_values() {
        assert_eq!(encode(""), Err(Code93Error::Empty));
        assert!(matches!(
            encode(&"A".repeat(MAX_VALUE_CHARS + 1)),
            Err(Code93Error::TooLong { .. })
        ));
    }
}
