//! Safe adapter for the vendored PDF417 encoder (XFA-2d).
//!
//! The upstream encoder exposes a no-alloc, panic-heavy API: `PDF417::new`
//! asserts dimensions, the encoder writes codewords without bounds checks and
//! the numeric path unwraps 160-bit big-integer operations.  XFA barcode data
//! comes from the document, so every entry point here validates the value,
//! the error-correction level and the target box before calling into the
//! encoder, and returns a warning instead of panicking.
//!
//! Reference:
//! - ISO/IEC 15438 PDF417: 1..=30 data columns, 3..=90 rows, ECC 0..=8.
//! - pdfium `CBC_PDF417Writer::Encode` (BC_PDF417Writer.cpp:47-66) honours
//!   `errorCorrectionLevel` 0..8 and computes the dimensions from the writer
//!   box; this adapter keeps the same limits but picks the smallest legal
//!   configuration that still fits the XFA field.
//! - The module/quiet-zone/centring geometry lives in the painter and follows
//!   the QR path (`CBC_TwoDimWriter`).

use pdf417::{PDF417Encoder, PDF417};

/// Largest bound value the adapter accepts.  The scratch buffer below is sized
/// so the byte-mode worst case (two codewords per byte for control characters)
/// cannot overflow it, and this keeps the encoder's numeric path well inside
/// its 160-bit accumulator (a run is capped at 44 digits upstream).
pub const MAX_VALUE_BYTES: usize = 512;

/// Scratch codewords: 512 bytes * 2 codewords + latch/length headroom.
const SCRATCH_CODEWORDS: usize = 1200;

/// PDF417 row height is 3X the module width (ISO/IEC 15438, row height).
pub const ROW_HEIGHT_MODULES: u32 = 3;

/// Minimum and maximum data columns of a PDF417 symbol.
const MIN_COLS: u8 = 1;
const MAX_COLS: u8 = 30;
/// Minimum and maximum rows of a PDF417 symbol.
const MIN_ROWS: u8 = 3;
const MAX_ROWS: u8 = 90;
/// Columns tried first: small enough for a field, wide enough to keep the
/// symbol readable.  Only values with a lot of data fall back to 9..=30.
const PREFERRED_COLS: core::ops::RangeInclusive<u8> = 4..=8;

/// Why a value could not be turned into a PDF417 matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pdf417Error {
    /// The field has no value; nothing should be painted.
    Empty,
    /// The UTF-8 byte length exceeds [MAX_VALUE_BYTES].
    TooLong { length: usize, limit: usize },
    /// The smallest legal symbol does not fit the widget box.
    TooSmall {
        width_modules: u32,
        height_modules: u32,
        box_width_modules: u32,
        box_height_modules: u32,
    },
    /// The encoder rejected the data even though the limits were respected.
    Encode,
}

impl core::fmt::Display for Pdf417Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => write!(f, "value is empty"),
            Self::TooLong { length, limit } => {
                write!(f, "value is {length} bytes, limit is {limit}")
            }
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

/// A PDF417 module matrix plus the configuration that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pdf417Symbol {
    /// Data rows (3..=90).
    pub rows: u8,
    /// Data columns (1..=30).
    pub cols: u8,
    /// Error-correction level (0..=8).
    pub error_correction: u8,
    /// Full symbol width in modules, including start/stop patterns.
    pub width: u32,
    /// Vertical module scale: PDF417's minimum 3X row height.  Kept explicit
    /// so the painter cannot confuse a row module with a column module.
    pub row_scale: u16,
    /// Full symbol height in modules (rows * row_scale).
    pub height: u32,
    modules: Vec<bool>,
}

impl Pdf417Symbol {
    /// Whether the module at (x, y) is dark.  (0, 0) is the top-left module.
    pub fn module(&self, x: u32, y: u32) -> bool {
        debug_assert!(x < self.width && y < u32::from(self.rows));
        self.modules[(y * self.width + x) as usize]
    }

    /// Number of dark modules (diagnostics and tests).
    pub fn dark_modules(&self) -> usize {
        self.modules.iter().filter(|&&dark| dark).count()
    }
}

/// Encode `value` into a PDF417 matrix that fits `box_width_modules` by
/// `box_height_modules` (both measured in module widths; the painter passes
/// `floor(field_points / module_points)`).
///
/// The requested XFA `errorCorrectionLevel` is honoured when it is 0..=8
/// (pdfium's `CBC_PDF417Writer::SetErrorCorrectionLevel` rejects anything
/// else); missing or out-of-range values fall back to level 2, the PDF417
/// "M" default used elsewhere in the XFA painter.
///
/// Among legal configurations 4..=8 data columns are tried first; within that
/// group the widest column count that fits wins (pdfium derives the columns
/// from the writer width), and the row count is the minimum the data needs.
/// If no 4..=8 configuration fits, the same rule applies to 1..=30.
pub fn encode(
    value: &str,
    requested_error_correction: Option<i32>,
    box_width_modules: u32,
    box_height_modules: u32,
) -> Result<Pdf417Symbol, Pdf417Error> {
    if value.is_empty() {
        return Err(Pdf417Error::Empty);
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(Pdf417Error::TooLong {
            length: value.len(),
            limit: MAX_VALUE_BYTES,
        });
    }

    let error_correction = match requested_error_correction {
        Some(level) if (0..=8).contains(&level) => level as u8,
        _ => 2,
    };
    let ecc = 1usize << (error_correction + 1);

    // Measure the codewords first: the encoder is not fallible, so it must
    // run in a buffer that is certainly large enough (see MAX_VALUE_BYTES).
    let mut scratch = [0u16; SCRATCH_CODEWORDS];
    let used = encode_into(&mut scratch, value).count();
    let needed = used + ecc;

    let Some((cols, rows)) = choose_dimensions(needed, box_width_modules, box_height_modules)
    else {
        // Report the smallest symbol that a legal configuration can produce,
        // so the warning says why it did not fit.
        let (width, height) = smallest_symbol(needed);
        return Err(Pdf417Error::TooSmall {
            width_modules: width,
            height_modules: height,
            box_width_modules,
            box_height_modules,
        });
    };

    // ISO/IEC 15438 requires a row height of at least 3X the module width.
    // pdfium's two-dimensional writer may scale the whole symbol by an integer
    // height factor to fill a taller box, but that repeats the same 11 row
    // patterns instead of the reference's 18 distinct rows; the painter keeps
    // the spec minimum and centres the symbol vertically.
    let row_scale = ROW_HEIGHT_MODULES as u16;
    let total = rows as usize * cols as usize;
    let mut codewords = vec![0u16; total];
    let sealed = encode_into(&mut codewords, value).seal(error_correction);
    debug_assert!(sealed.len() == total);

    // The builder asserts rows/cols/ECC and storage length; those are exactly
    // the invariants choose_dimensions just established (3..=90, 1..=30,
    // 0..=8, total = rows * cols), so a panic here is an adapter bug.
    let modules: Vec<bool> = PDF417::new(sealed, rows, cols, error_correction)
        .render()
        .bits()
        .collect();
    let width = symbol_width(cols);
    let height = u32::from(rows) * u32::from(row_scale);
    if modules.len() != (width * u32::from(rows)) as usize {
        return Err(Pdf417Error::Encode);
    }
    Ok(Pdf417Symbol {
        rows,
        cols,
        error_correction,
        row_scale,
        width,
        height,
        modules,
    })
}

/// Encode without sealing; `count()` then reports the data codewords used
/// (including the length codeword reserved by `PDF417Encoder::new`).
fn encode_into<'a>(storage: &'a mut [u16], value: &str) -> PDF417Encoder<'a> {
    let encoder = PDF417Encoder::new(storage, false);
    if value.is_ascii() {
        encoder.append_ascii(value)
    } else {
        // PDF417 has no text table for non-ASCII; the UTF-8 ECI path is the
        // only lossless option (and the upstream ASCII path would mangle it).
        encoder.append_utf8(value)
    }
}

/// Full width of a PDF417 row in modules: start (17) + left row indicator
/// (17) + data columns (17 each) + right row indicator (17) + stop (18).
fn symbol_width(cols: u8) -> u32 {
    17 + 17 + u32::from(cols) * 17 + 17 + 18
}

fn smallest_symbol(needed: usize) -> (u32, u32) {
    let cols = MIN_COLS;
    let rows = needed.div_ceil(cols as usize).max(MIN_ROWS as usize) as u32;
    (symbol_width(cols), rows * ROW_HEIGHT_MODULES)
}

/// Pick the smallest area that fits, preferring [PREFERRED_COLS].  Returns
/// `None` when no legal rows/cols combination fits the box.
fn choose_dimensions(
    needed: usize,
    box_width_modules: u32,
    box_height_modules: u32,
) -> Option<(u8, u8)> {
    // (preference group, column count descending, area) -> (cols, rows)
    type CandidateKey = (u8, u8, u32);
    let mut best: Option<(CandidateKey, (u8, u8))> = None;
    for cols in MIN_COLS..=MAX_COLS {
        let rows = needed.div_ceil(cols as usize).max(MIN_ROWS as usize);
        if rows > MAX_ROWS as usize {
            continue;
        }
        let width = symbol_width(cols);
        let height = rows as u32 * ROW_HEIGHT_MODULES;
        if width > box_width_modules || height > box_height_modules {
            continue;
        }
        let prefer = u8::from(!PREFERRED_COLS.contains(&cols));
        // Prefer the widest legal column count first: pdfium derives the
        // column count from the writer width (BC_PDF417Writer.cpp:49-50), so
        // a wider symbol keeps the row indicators at the same screen columns
        // as the reference.  Rows are then the minimum the data needs.
        let key = (prefer, u8::MAX - cols, rows as u32 * u32::from(cols));
        if best.is_none_or(|(best_key, _)| key < best_key) {
            let rows = u8::try_from(rows).ok()?;
            best = Some((key, (cols, rows)));
        }
    }
    best.map(|(_, dimensions)| dimensions)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A 60mm x 20mm field at one point per module is roughly 170 x 56
    // modules; the barcode_test field is 189 x 72.
    const FIELD_W: u32 = 189;
    const FIELD_H: u32 = 72;

    #[test]
    fn encodes_ten_digits_with_level_five() {
        let symbol = encode("1234567890", Some(5), FIELD_W, FIELD_H).expect("encode");
        assert_eq!(symbol.error_correction, 5);
        assert!(
            (4..=8).contains(&symbol.cols),
            "preferred column count: {}",
            symbol.cols
        );
        assert!(symbol.rows >= 3 && symbol.rows <= 90);
        assert_eq!(symbol.width, 69 + 17 * u32::from(symbol.cols));
        assert!(symbol.row_scale >= ROW_HEIGHT_MODULES as u16);
        assert_eq!(
            symbol.height,
            u32::from(symbol.rows) * u32::from(symbol.row_scale)
        );
        assert!(symbol.dark_modules() > 0);
        assert_eq!(
            symbol.modules.len(),
            (symbol.width * u32::from(symbol.rows)) as usize
        );
    }

    #[test]
    fn defaults_to_level_two_when_missing_or_invalid() {
        for requested in [None, Some(-1), Some(9)] {
            let symbol = encode("1234567890", requested, 400, 200).expect("encode");
            assert_eq!(symbol.error_correction, 2);
        }
    }

    #[test]
    fn empty_value_is_rejected() {
        assert_eq!(
            encode("", Some(2), FIELD_W, FIELD_H),
            Err(Pdf417Error::Empty)
        );
    }

    #[test]
    fn long_value_is_rejected_without_allocating() {
        let value = "1".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(
            encode(&value, Some(2), 10_000, 10_000),
            Err(Pdf417Error::TooLong {
                length: MAX_VALUE_BYTES + 1,
                limit: MAX_VALUE_BYTES
            })
        );
    }

    #[test]
    fn tiny_field_is_rejected() {
        assert!(matches!(
            encode("1234567890", Some(2), 20, 5),
            Err(Pdf417Error::TooSmall { .. })
        ));
    }

    #[test]
    fn forty_four_digit_run_does_not_panic() {
        let value = "12345678901234567890123456789012345678901234";
        let symbol = encode(value, Some(2), 2_000, 2_000).expect("encode");
        assert!(symbol.dark_modules() > 0);
    }
}
