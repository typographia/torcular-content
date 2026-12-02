//! Code 49 (XFA `code49`), ANSI/AIM BC6-2000 stacked symbology.
//!
//! The encoder follows libzint's `zint_code49` (BSD-3-Clause; see
//! `xfa_code49_tables.rs`): ASCII is mapped through Table 7, numeric runs of
//! five or more digits use the numeric compaction, codewords are packed into
//! rows of seven, and each row carries a row check plus the X/Y/Z symbol
//! checks in the last row.  Rows are rendered as 70 modules: `10` start,
//! four 16-module characters and `1111` stop.

use super::xfa_code49_tables::{
    EVEN_BITPATTERN, ODD_BITPATTERN, TABLE4, TABLE7, X_WEIGHT, Y_WEIGHT, Z_WEIGHT,
};

/// Horizontal quiet zone either side, in modules.
pub const QUIET_ZONE_MODULES: usize = 10;

/// Modules per row (2 start + 4*16 characters + 4 stop).
pub const ROW_MODULES: usize = 70;

/// Longest raw input accepted, matching libzint.
pub const MAX_VALUE_CHARS: usize = 81;

const INSET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. $/+%!&*";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code49Symbol {
    rows: Vec<Vec<bool>>,
    grid: [[i32; 8]; 8],
}

impl Code49Symbol {
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    pub fn width(&self) -> usize {
        ROW_MODULES
    }

    pub fn is_dark(&self, row: usize, column: usize) -> bool {
        self.rows
            .get(row)
            .and_then(|bits| bits.get(column))
            .copied()
            .unwrap_or(false)
    }

    #[cfg(test)]
    fn grid(&self) -> &[[i32; 8]; 8] {
        &self.grid
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Code49Error {
    Empty,
    NotAscii(char),
    TooLong { length: usize, limit: usize },
    TooManyCodewords { count: usize, limit: usize },
}

impl std::fmt::Display for Code49Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "has no value"),
            Self::NotAscii(ch) => write!(f, "character {ch:?} is outside ASCII"),
            Self::TooLong { length, limit } => {
                write!(f, "is {length} characters long, over the {limit} limit")
            }
            Self::TooManyCodewords { count, limit } => {
                write!(f, "needs {count} codewords, over the {limit} limit")
            }
        }
    }
}

pub fn encode(value: &str) -> Result<Code49Symbol, Code49Error> {
    if value.is_empty() {
        return Err(Code49Error::Empty);
    }
    if value.chars().count() > MAX_VALUE_CHARS {
        return Err(Code49Error::TooLong {
            length: value.chars().count(),
            limit: MAX_VALUE_CHARS,
        });
    }
    let mut intermediate = String::new();
    for ch in value.chars() {
        let code = ch as u32;
        if code > 127 {
            return Err(Code49Error::NotAscii(ch));
        }
        let entry = TABLE7[code as usize];
        intermediate.push(entry[0] as char);
        if entry[1] != 0 {
            intermediate.push(entry[1] as char);
        }
    }
    let bytes = intermediate.as_bytes();
    let mut codewords: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut run = 0;
            while i + run < bytes.len() && bytes[i + run].is_ascii_digit() {
                run += 1;
            }
            if run >= 5 {
                codewords.push(48); // Numeric Shift
                let blocks = run / 5;
                let remain = run % 5;
                for block in 0..blocks {
                    if block == blocks - 1 && remain == 2 {
                        let mut value = 100000 + to_int(&bytes[i..i + 4]);
                        codewords.push((value / (48 * 48)) as u8);
                        value -= 48 * 48 * i32::from(*codewords.last().unwrap());
                        codewords.push((value / 48) as u8);
                        codewords.push((value % 48) as u8);
                        i += 4;
                        value = to_int(&bytes[i..i + 3]);
                        codewords.push((value / 48) as u8);
                        codewords.push((value % 48) as u8);
                        i += 3;
                    } else {
                        let mut value = to_int(&bytes[i..i + 5]);
                        codewords.push((value / (48 * 48)) as u8);
                        value -= 48 * 48 * i32::from(*codewords.last().unwrap());
                        codewords.push((value / 48) as u8);
                        codewords.push((value % 48) as u8);
                        i += 5;
                    }
                }
                match remain {
                    1 => {
                        codewords.push(inset_value(bytes[i]));
                        i += 1;
                    }
                    3 => {
                        let mut value = to_int(&bytes[i..i + 3]);
                        codewords.push((value / 48) as u8);
                        value -= 48 * i32::from(*codewords.last().unwrap());
                        codewords.push(value as u8);
                        i += 3;
                    }
                    4 => {
                        let mut value = 100000 + to_int(&bytes[i..i + 4]);
                        codewords.push((value / (48 * 48)) as u8);
                        value -= 48 * 48 * i32::from(*codewords.last().unwrap());
                        codewords.push((value / 48) as u8);
                        value -= 48 * i32::from(*codewords.last().unwrap());
                        codewords.push(value as u8);
                        i += 4;
                    }
                    _ => {}
                }
                if i < bytes.len() {
                    codewords.push(48);
                }
            } else {
                codewords.push(inset_value(bytes[i]));
                i += 1;
            }
        } else {
            codewords.push(inset_value(bytes[i]));
            i += 1;
        }
    }

    let mut mode = 0i32;
    if let Some(first) = codewords.first().copied() {
        mode = match first {
            48 => 2,
            43 => 4,
            44 => 5,
            _ => 0,
        };
    }
    if mode != 0 {
        codewords.remove(0);
    }
    if codewords.len() > 49 {
        return Err(Code49Error::TooManyCodewords {
            count: codewords.len(),
            limit: 49,
        });
    }

    let mut grid = [[48i32; 8]; 8];
    let mut rows = 0usize;
    let mut pad = 0usize;
    loop {
        for column in 0..7 {
            if rows * 7 + column < codewords.len() {
                grid[rows][column] = i32::from(codewords[rows * 7 + column]);
            } else {
                grid[rows][column] = 48;
                pad += 1;
            }
        }
        rows += 1;
        if rows * 7 >= codewords.len() {
            break;
        }
    }
    if (rows <= 6 && pad < 5) || rows > 6 || rows == 1 {
        for column in 0..7 {
            grid[rows][column] = 48;
        }
        rows += 1;
    }
    grid[rows - 1][6] = 7 * (rows as i32 - 2) + mode;
    for row in 0..rows - 1 {
        let sum: i32 = (0..7).map(|column| grid[row][column]).sum();
        grid[row][7] = sum % 49;
    }

    let mut position = 0usize;
    let mut x_count = grid[rows - 1][6] * 20;
    let mut y_count = grid[rows - 1][6] * 16;
    let mut z_count = grid[rows - 1][6] * 38;
    for row in 0..rows - 1 {
        for pair in 0..4 {
            let local = grid[row][2 * pair] * 49 + grid[row][2 * pair + 1];
            x_count += i32::from(X_WEIGHT[position]) * local;
            y_count += i32::from(Y_WEIGHT[position]) * local;
            z_count += i32::from(Z_WEIGHT[position]) * local;
            position += 1;
        }
    }
    if rows > 6 {
        z_count %= 2401;
        grid[rows - 1][0] = z_count / 49;
        grid[rows - 1][1] = z_count % 49;
    }
    let local = grid[rows - 1][0] * 49 + grid[rows - 1][1];
    x_count += i32::from(X_WEIGHT[position]) * local;
    y_count += i32::from(Y_WEIGHT[position]) * local;
    position += 1;
    y_count %= 2401;
    grid[rows - 1][2] = y_count / 49;
    grid[rows - 1][3] = y_count % 49;
    let local = grid[rows - 1][2] * 49 + grid[rows - 1][3];
    x_count += i32::from(X_WEIGHT[position]) * local;
    x_count %= 2401;
    grid[rows - 1][4] = x_count / 49;
    grid[rows - 1][5] = x_count % 49;
    let sum: i32 = (0..7).map(|column| grid[rows - 1][column]).sum();
    grid[rows - 1][7] = sum % 49;

    let mut rendered = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut bits = Vec::with_capacity(ROW_MODULES);
        bits.push(true);
        bits.push(false);
        for pair in 0..4 {
            let value = (grid[row][2 * pair] * 49 + grid[row][2 * pair + 1]) as usize;
            let odd = if row == rows - 1 {
                false
            } else {
                TABLE4[row][pair]
            };
            let pattern = if odd {
                ODD_BITPATTERN[value]
            } else {
                EVEN_BITPATTERN[value]
            };
            for bit in (0..16).rev() {
                bits.push(pattern & (1 << bit) != 0);
            }
        }
        bits.extend([true, true, true, true]);
        rendered.push(bits);
    }
    Ok(Code49Symbol {
        rows: rendered,
        grid,
    })
}

fn inset_value(byte: u8) -> u8 {
    INSET
        .bytes()
        .position(|candidate| candidate == byte)
        .expect("intermediate is a Code 49 character") as u8
}

fn to_int(bytes: &[u8]) -> i32 {
    bytes
        .iter()
        .fold(0, |value, byte| value * 10 + i32::from(byte - b'0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_character_produces_two_rows() {
        let symbol = encode("A").expect("encode");
        assert_eq!(symbol.rows(), 2);
        assert_eq!(symbol.width(), ROW_MODULES);
        assert!(symbol.is_dark(0, 0));
        assert!(!symbol.is_dark(0, 1));
        assert!(symbol.is_dark(1, 66));
        assert!(symbol.is_dark(1, 69));
        assert_eq!(symbol.grid()[0][0], 10);
        assert_eq!(symbol.grid()[0][7], 4);
        assert_eq!(symbol.grid()[1][6], 0);
    }

    #[test]
    fn numeric_runs_use_the_numeric_shift() {
        let symbol = encode("12345").expect("encode");
        assert_eq!(symbol.rows(), 2);
        assert_eq!(&symbol.grid()[0][..3], &[5, 17, 9]);
        assert_eq!(symbol.grid()[1][6], 2);
        assert_eq!(symbol.grid()[0][7], 27);
    }

    #[test]
    fn rejects_empty_non_ascii_and_overlong_values() {
        assert_eq!(encode(""), Err(Code49Error::Empty));
        assert_eq!(encode("é"), Err(Code49Error::NotAscii('é')));
        assert!(matches!(
            encode(&"A".repeat(MAX_VALUE_CHARS + 1)),
            Err(Code49Error::TooLong { .. })
        ));
    }
}
