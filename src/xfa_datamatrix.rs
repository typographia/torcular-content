//! Safe adapter for the vendored Data Matrix (ECC 200) encoder (XFA-2d).
//!
//! The layout IR carries the barcode spec and the bound value; this module
//! turns them into a module matrix that fits the widget box, and the painter
//! (crate::xfa_marks::datamatrix_ops) owns the module/quiet-zone geometry.
//!
//! Reference:
//! - ISO/IEC 16022 Data Matrix ECC 200 defines 24 square symbols, 10x10
//!   through 144x144; the error-correction level is fixed by the symbol size,
//!   so XFA's `errorCorrectionLevel` attribute does not apply here.
//! - pdfium's XFA mapping is `{"dataMatrix" -> BC_TYPE::kDataMatrix}`
//!   (cxfa_ffbarcode.cpp:51) and `CBC_DataMatrixWriter` is a fixed-size
//!   two-dimensional writer (cbc_datamatrix.cpp:32), so the painter uses the
//!   QR geometry (integer module 1..=8, one-module quiet zone, integer
//!   centring).
//! - The payload charset is ISO 8859-1 (Latin-1).  pdfium's
//!   `CBC_EncoderContext` converts the WideString to UTF-8 and then masks
//!   each *byte* with 0xff (BC_EncoderContext.cpp:29-44), which splits every
//!   non-ASCII character into two bytes; that contradicts the standard's
//!   Latin-1 charset, so this adapter maps one Unicode scalar to one Latin-1
//!   byte instead and reports anything above U+00FF as `NonLatin1`.
//!
//! pdfium's optimizing high-level encoder rejects the value "hello world"
//! (the codeword planner fails to converge); the vendored encoder encodes it
//! correctly, which is the spec-conforming result and is covered by a test.

use datamatrix::{DataMatrix, SymbolList};

/// Largest Latin-1 payload the largest square symbol accepts.  ISO/IEC 16022
/// gives the 144x144 symbol a minimum input capacity of 1555 bytes; anything
/// longer can never fit, regardless of the encoding mode.
pub const MAX_VALUE_BYTES: usize = 1555;

/// Why a value could not be turned into a Data Matrix module matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataMatrixError {
    /// The field has no value; nothing should be painted.
    Empty,
    /// The UTF-8 string converts to more than [MAX_VALUE_BYTES] Latin-1 bytes.
    TooLong { length: usize, limit: usize },
    /// A character is above U+00FF and therefore not representable in Latin-1.
    NonLatin1,
    /// The smallest symbol that holds the data does not fit the field.
    TooSmall {
        width_modules: usize,
        height_modules: usize,
        box_width_modules: usize,
        box_height_modules: usize,
    },
    /// The encoder rejected the data even though the limits were respected.
    Encode,
}

impl core::fmt::Display for DataMatrixError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => write!(f, "value is empty"),
            Self::TooLong { length, limit } => {
                write!(f, "value is {length} bytes, limit is {limit}")
            }
            Self::NonLatin1 => write!(f, "value is not representable in Latin-1"),
            Self::TooSmall {
                width_modules,
                height_modules,
                box_width_modules,
                box_height_modules,
            } => write!(
                f,
                "smallest symbol is {width_modules}x{height_modules} modules, field fits {box_width_modules}x{box_height_modules}"
            ),
            Self::Encode => write!(f, "encoder rejected the value"),
        }
    }
}

/// A square Data Matrix module matrix (quiet zone excluded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataMatrixSymbol {
    /// Symbol width in modules (10..=144).
    pub cols: usize,
    /// Symbol height in modules (equal to [cols] for a square symbol).
    pub rows: usize,
    /// Row-major dark/light modules; `true` is a dark module.  The alignment
    /// pattern is part of the matrix, matching what the painter draws.
    modules: Vec<bool>,
}

impl DataMatrixSymbol {
    /// Whether the module at (x, y) is dark.  (0, 0) is the top-left module.
    pub fn module(&self, x: usize, y: usize) -> bool {
        debug_assert!(x < self.cols && y < self.rows);
        self.modules[y * self.cols + x]
    }

    /// Number of dark modules (diagnostics and tests).
    pub fn dark_modules(&self) -> usize {
        self.modules.iter().filter(|&&dark| dark).count()
    }
}

/// Encode `value` into the smallest square Data Matrix that fits both the
/// data and the field.
///
/// `max_modules_w` / `max_modules_h` are the field size in modules, quiet
/// zone excluded; the painter passes `floor(field_points / module_points) - 2`.
/// Among the 24 ISO/IEC 16022 square symbols the first one whose matrix fits
/// the data and the field wins, so a small field never gets a symbol that is
/// clipped and a large field never gets a symbol larger than necessary.
pub fn encode(
    value: &str,
    max_modules_w: usize,
    max_modules_h: usize,
) -> Result<DataMatrixSymbol, DataMatrixError> {
    if value.is_empty() {
        return Err(DataMatrixError::Empty);
    }
    let bytes = latin1_bytes(value)?;
    if bytes.len() > MAX_VALUE_BYTES {
        return Err(DataMatrixError::TooLong {
            length: bytes.len(),
            limit: MAX_VALUE_BYTES,
        });
    }

    // Square-only, smallest-first (SymbolList keeps its symbol order).  Trying
    // each size individually surfaces the real symbol dimensions, which
    // SymbolList does not expose publicly.
    for size in SymbolList::default().enforce_square().iter() {
        let Ok(code) = DataMatrix::encode(&bytes, size) else {
            // The data does not fit this size; try the next larger square.
            continue;
        };
        let bitmap = code.bitmap();
        let (cols, rows) = (bitmap.width(), bitmap.height());
        if cols > max_modules_w || rows > max_modules_h {
            // The first symbol that holds the data is already too large; no
            // bigger symbol can fit either.
            return Err(DataMatrixError::TooSmall {
                width_modules: cols,
                height_modules: rows,
                box_width_modules: max_modules_w,
                box_height_modules: max_modules_h,
            });
        }
        return Ok(DataMatrixSymbol {
            cols,
            rows,
            modules: bitmap.bits().to_vec(),
        });
    }

    // MAX_VALUE_BYTES keeps the 144x144 symbol reachable, so this is only a
    // guard against an adapter/vendor mismatch.
    Err(DataMatrixError::Encode)
}

/// Convert a UTF-8 string to ISO 8859-1 bytes.  One Unicode scalar maps to one
/// Latin-1 byte; a scalar above U+00FF has no Latin-1 representation.
fn latin1_bytes(value: &str) -> Result<Vec<u8>, DataMatrixError> {
    let mut out = Vec::with_capacity(value.len());
    for ch in value.chars() {
        if ch as u32 > u32::from(u8::MAX) {
            return Err(DataMatrixError::NonLatin1);
        }
        out.push(ch as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datamatrix::data::latin1_to_utf8;

    /// Decode a produced matrix with the vendored decoder and return its
    /// Latin-1 payload as UTF-8.
    fn round_trip(symbol: &DataMatrixSymbol) -> String {
        let data = DataMatrix::decode(&symbol.modules, symbol.cols).expect("decode");
        latin1_to_utf8(&data).expect("latin-1")
    }

    fn encode_fits(value: &str) -> DataMatrixSymbol {
        // 144x144 is the largest square symbol, so it always fits.
        encode(value, 144, 144).expect("encode")
    }

    #[test]
    fn numeric_value_uses_the_smallest_symbol() {
        let symbol = encode_fits("12345");
        assert_eq!((symbol.cols, symbol.rows), (10, 10));
        assert!(symbol.dark_modules() > 0);
        assert_eq!(round_trip(&symbol), "12345");
    }

    #[test]
    fn ten_lowercase_letters_use_a_14x14_symbol() {
        let symbol = encode_fits("helloworld");
        assert_eq!((symbol.cols, symbol.rows), (14, 14));
        assert_eq!(round_trip(&symbol), "helloworld");
    }

    #[test]
    fn twenty_lowercase_letters_use_an_18x18_symbol() {
        let symbol = encode_fits("abcdefghijklmnopqrst");
        assert_eq!((symbol.cols, symbol.rows), (18, 18));
        assert_eq!(round_trip(&symbol), "abcdefghijklmnopqrst");
    }

    #[test]
    fn hello_world_is_encodable_even_though_pdfium_rejects_it() {
        let symbol = encode_fits("hello world");
        assert_eq!(round_trip(&symbol), "hello world");
    }

    #[test]
    fn latin1_high_bytes_round_trip() {
        let value = "caf\u{00e9} \u{00ff}";
        let symbol = encode_fits(value);
        assert_eq!(round_trip(&symbol), value);
        // One scalar, one byte: `é` is 0xE9, not the two UTF-8 bytes.
        assert_eq!(latin1_bytes(value).unwrap(), b"caf\xe9 \xff");
    }

    #[test]
    fn empty_value_is_rejected() {
        assert_eq!(encode("", 144, 144), Err(DataMatrixError::Empty));
    }

    #[test]
    fn too_long_value_is_rejected() {
        let value = "a".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(
            encode(&value, 144, 144),
            Err(DataMatrixError::TooLong {
                length: MAX_VALUE_BYTES + 1,
                limit: MAX_VALUE_BYTES,
            })
        );
        // Exactly at the limit must still encode in some square symbol.  It
        // need not be the 144x144 one: 1555 lowercase letters compress to
        // about 780 codewords in C40, which fits 120x120.
        let value = "a".repeat(MAX_VALUE_BYTES);
        let symbol = encode_fits(&value);
        assert!((120..=144).contains(&symbol.cols), "{}", symbol.cols);
        assert_eq!(round_trip(&symbol), value);
    }

    #[test]
    fn non_latin1_value_is_rejected() {
        assert_eq!(
            encode("\u{4e2d}\u{6587}", 144, 144),
            Err(DataMatrixError::NonLatin1)
        );
        assert_eq!(
            encode("\u{0100}", 144, 144),
            Err(DataMatrixError::NonLatin1)
        );
    }

    #[test]
    fn value_that_needs_a_larger_symbol_reports_too_small() {
        // 10 lowercase letters need 14x14; a 12x12 field is one module short.
        let error = encode("helloworld", 12, 12).expect_err("too small");
        assert_eq!(
            error,
            DataMatrixError::TooSmall {
                width_modules: 14,
                height_modules: 14,
                box_width_modules: 12,
                box_height_modules: 12,
            }
        );
    }

    #[test]
    fn field_can_cap_the_symbol_size() {
        // "12345" alone would pick 10x10, but an 18x18 field is not a reason
        // to grow; the smallest data-fitting symbol still wins.
        let symbol = encode("12345", 18, 18).expect("encode");
        assert_eq!(symbol.cols, 10);
    }

    /// The only Data Matrix in the checked-in pdfium corpus
    /// (`third_party/tcpdf/example_050.pdf`) is an 18x18 symbol drawn as
    /// vector rectangles: module pitch 5.451235 pt, origin (248.577, 302.217).
    /// The grid below is those dark modules, top row first.
    const CORPUS_EXAMPLE_050_18X18: [&str; 18] = [
        "101010101010101010",
        "110010110111011111",
        "100101101011010100",
        "100011111110010111",
        "110000001011101100",
        "110010000000001111",
        "110001100100001000",
        "110111101010110011",
        "110100100001100000",
        "101001010000110011",
        "100010110100000010",
        "110101001010010011",
        "110101011111111010",
        "111010001011100101",
        "111001011111000010",
        "110101111100100011",
        "111001101011010000",
        "111111111111111111",
    ];

    fn corpus_example_050_bits() -> Vec<bool> {
        CORPUS_EXAMPLE_050_18X18
            .iter()
            .flat_map(|row| row.chars().map(|ch| ch == '1'))
            .collect()
    }

    #[test]
    fn corpus_example_050_18x18_round_trips() {
        let bits = corpus_example_050_bits();
        let data = DataMatrix::decode(&bits, 18).expect("decode corpus symbol");
        let payload = latin1_to_utf8(&data).expect("latin-1");
        assert_eq!(payload, "http://www.tcpdf.org");

        let symbol = encode_fits(&payload);
        assert_eq!((symbol.cols, symbol.rows), (18, 18));
        assert_eq!(round_trip(&symbol), payload);

        // The vendored optimizer need not pick the same high-level encodation
        // as TCPDF, so bit-for-bit equality is recorded, not required.
        assert_eq!(
            symbol.modules, bits,
            "the re-encoded symbol is bit-identical to the corpus symbol"
        );
    }
}
