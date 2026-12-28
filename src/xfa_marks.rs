//! Shared XFA mark string builders.
//!
//! The painter (crate::xfa_page) and the multi-page writer (torcular-write)
//! must emit byte-identical operators for the marks an XfaItem paints, so the
//! strings live here and both callers use one copy: an item border, a special
//! UI mark (check marks, combo arrows, round frames, choice highlights), a
//! QR/PDF417/DataMatrix module grid and a Code 128 bar string.

use torcular_xfa::layout::{XfaBarcode, XfaBarcodeKind, XfaBox, XfaEdgeStyle, XfaItem};

/// True for the UI marks that have a dedicated path (check marks, combo
/// arrows, round frames, choice highlights) rather than a plain border.
pub fn is_special_ui(ui: Option<&str>) -> bool {
    match ui {
        Some(value) => {
            value.starts_with("checkMark:")
                || matches!(
                    value,
                    "checkMark" | "comboButton" | "checkButton:round" | "choiceRow"
                )
        }
        None => false,
    }
}

/// Operators for one special UI mark, or `None` for a normal border (the
/// caller uses [border_ops]).  Every `is_special_ui` value yields `Some`.
pub fn special_ui_ops(item: &XfaItem) -> Option<String> {
    let ui = item.ui.as_deref()?;
    if let Some(mark) = ui.strip_prefix("checkMark:") {
        return Some(check_mark_ops(item.rect, mark));
    }
    match ui {
        // Older layout IR: a bare checkMark meant a cross.
        "checkMark" => Some(check_mark_ops(item.rect, "cross")),
        "comboButton" => Some(combo_button_ops(item)),
        "checkButton:round" => Some(round_border_ops(item)),
        "choiceRow" => {
            let mut ops = String::new();
            if let Some(fill) = item.fill {
                push_fill(&mut ops, item.rect, fill);
            }
            Some(ops)
        }
        _ => None,
    }
}

/// Operators for a barcode widget.  The string is empty when nothing is
/// painted; the optional message explains a skip worth reporting (an encoder
/// rejection or a field too small for one module).  An empty value is already
/// reported by the layout, so it is silent here.
pub fn barcode_ops(item: &XfaItem) -> (String, Option<String>) {
    let Some(barcode) = item.barcode.as_ref() else {
        return (String::new(), None);
    };
    let (mut ops, warning) = match barcode.symbology() {
        XfaBarcodeKind::QrCode => qr_ops(item, barcode),
        XfaBarcodeKind::Pdf417 => pdf417_ops(item, barcode),
        XfaBarcodeKind::DataMatrix => datamatrix_ops(item, barcode),
        XfaBarcodeKind::Code128 | XfaBarcodeKind::Code128C | XfaBarcodeKind::Code128A => {
            code128_ops(item, barcode)
        }
        XfaBarcodeKind::Code39 | XfaBarcodeKind::Code39Extended => code39_ops(item, barcode),
        XfaBarcodeKind::Ean13 | XfaBarcodeKind::Ean8 | XfaBarcodeKind::UpcA => {
            ean_ops(item, barcode)
        }
        XfaBarcodeKind::Codabar => codabar_ops(item, barcode),
        XfaBarcodeKind::Interleaved2Of5 => itf_ops(item, barcode),
        XfaBarcodeKind::Standard2Of5 => code2of5_ops(
            item,
            barcode,
            crate::xfa_code2of5::Code2Of5Variant::Standard,
        ),
        XfaBarcodeKind::Industrial2Of5 => code2of5_ops(
            item,
            barcode,
            crate::xfa_code2of5::Code2Of5Variant::Industrial,
        ),
        XfaBarcodeKind::Matrix2Of5 => {
            code2of5_ops(item, barcode, crate::xfa_code2of5::Code2Of5Variant::Matrix)
        }
        XfaBarcodeKind::Code93 => code93_ops(item, barcode),
        XfaBarcodeKind::Code11 => code11_ops(item, barcode),
        XfaBarcodeKind::Code49 => code49_ops(item, barcode),
        // Unknown symbologies are already reported by the layout.
        XfaBarcodeKind::Other => (String::new(), None),
    };
    // A 1D label paints on an opaque white strip: pdfium ShowDeviceChars
    // fills kBackgroundColor before drawing the text (BC_OneDimWriter.cpp:
    // 153-171).  The strip follows the bars, like pdfium RenderDeviceResult.
    // Only paint it when the symbol itself was produced, so a failed encode
    // or an undersized field leaves no orphan label.
    if !ops.is_empty() {
        if let Some(run) = &item.text {
            push_fill(&mut ops, run.rect, [0xFF, 0xFF, 0xFF, 0xFF]);
        }
    }
    (ops, warning)
}

/// Border operators for a standard (non-special-UI) item: optional fill plus
/// the edge style.  Returns None for a special UI mark, which the caller
/// paints or skips itself.
pub fn border_ops(item: &XfaItem) -> Option<String> {
    if is_special_ui(item.ui.as_deref()) {
        return None;
    }
    let rect = item.rect;
    let mut ops = String::new();
    if let Some(fill) = item.fill {
        push_fill(&mut ops, rect, fill);
    }
    let thickness = item.edge_thickness.max(0.5);
    match item.edge {
        Some(XfaEdgeStyle::Solid) => {
            push_stroke(&mut ops, rect, [0x80, 0x80, 0x80, 0xFF], thickness);
        }
        Some(XfaEdgeStyle::Lowered) => {
            push_band(&mut ops, rect, thickness, false);
            push_band(&mut ops, deflate(rect, thickness), thickness, true);
        }
        Some(XfaEdgeStyle::Raised) => {
            push_band(&mut ops, rect, thickness, true);
            push_band(&mut ops, deflate(rect, thickness), thickness, false);
        }
        Some(XfaEdgeStyle::Etched) => {
            push_band(&mut ops, rect, thickness, true);
            push_band(&mut ops, deflate(rect, thickness), thickness, false);
        }
        Some(XfaEdgeStyle::Engraved) => {
            push_band(&mut ops, rect, thickness, false);
            push_band(&mut ops, deflate(rect, thickness), thickness, true);
        }
        None => {}
    }
    Some(ops)
}

/// Paints a QR Code barcode inside its field box.
///
/// The module grid follows pdfium's `CBC_TwoDimWriter` (BC_TwoDimWriter.cpp:
/// 25-125): the module is an integer number of points taken from
/// `moduleWidth`/`moduleHeight` (1..=8, default 1), a one-module quiet zone
/// surrounds the symbol, and the symbol is centred in the widget.  pdfium's
/// fixed-size writer refuses to draw when the box is smaller than that grid;
/// here the module shrinks to the largest integer that still fits (down to
/// one point, and nothing when even that does not fit, like pdfium).
fn qr_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (String::new(), None);
    }
    let Some(code) = qr_code(&barcode.value, qr_ecc(barcode.error_correction)) else {
        return (
            String::new(),
            Some(format!(
                "{}: QRCode value does not fit a QR symbol; no symbol painted",
                item.name
            )),
        );
    };

    // A dark module grid one module smaller than the symbol on every side is
    // pdfium's quiet zone (start_x_output = x + 1, BC_TwoDimWriter.cpp:107-110).
    let modules = code.size() + 2;
    let fit = (item.rect.width().min(item.rect.height()) / f64::from(modules)).floor();
    if fit < 1.0 {
        return (
            String::new(),
            Some(format!(
                "{}: QRCode field is too small for a one-point module; no symbol painted",
                item.name
            )),
        );
    }
    let module = f64::from(barcode_module(barcode).min(fit as i32));
    let size = module * f64::from(modules);
    // pdfium centres with integer padding (left_padding_ = (width_ -
    // output_width_) / 2, BC_TwoDimWriter.cpp:69-70), so truncate instead of
    // leaving a half-point offset.
    let pad_x = ((item.rect.width() - size) / 2.0).floor().max(0.0);
    let pad_y = ((item.rect.height() - size) / 2.0).floor().max(0.0);
    let left = item.rect.left + pad_x;
    let top = item.rect.top - pad_y;

    let mut ops = String::new();
    // The field's own background (when declared) stays visible; the page
    // background is the quiet zone otherwise, so do not paint an opaque white
    // box over a bordered widget.
    if let Some(fill) = item.fill {
        push_fill(&mut ops, item.rect, fill);
    }
    for y in 0..code.size() {
        for x in 0..code.size() {
            if !code.get_module(x, y) {
                continue;
            }
            let x0 = left + (f64::from(x) + 1.0) * module;
            let y0 = top - (f64::from(y) + 1.0) * module;
            push_fill(
                &mut ops,
                XfaBox {
                    left: x0,
                    bottom: y0,
                    right: x0 + module,
                    top: y0 + module,
                },
                [0, 0, 0, 0xFF],
            );
        }
    }
    (ops, None)
}

/// Paints a PDF417 symbol inside its field box.
///
/// The matrix comes from the validated adapter in crate::xfa_pdf417; this
/// function owns the geometry.  It reuses the QR rules — an integer module, a
/// one-module quiet zone and integer centring — with one difference from
/// pdfium: `CBC_PDF417Writer` is constructed as a non-fixed-size writer
/// (BC_PDF417Writer.cpp:39), so it does not refuse a box that is one module too
/// small for the quiet zone.  The quiet zone is therefore dropped (padding
/// clamps at zero) before the field is rejected; a field that cannot hold the
/// bare symbol only produces a warning.
fn pdf417_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (String::new(), None);
    }
    let module = f64::from(barcode_module(barcode));
    let box_w = item.rect.width();
    let box_h = item.rect.height();
    if box_w <= 0.0 || box_h <= 0.0 {
        return (
            String::new(),
            Some(format!("{}: PDF417 field has no area", item.name)),
        );
    }
    let max_w = (box_w / module).floor().max(0.0) as u32;
    let max_h = (box_h / module).floor().max(0.0) as u32;
    let symbol =
        match crate::xfa_pdf417::encode(&barcode.value, barcode.error_correction, max_w, max_h) {
            Ok(symbol) => symbol,
            Err(error) => {
                return (
                    String::new(),
                    Some(format!(
                        "{}: PDF417 barcode {error}; no symbol painted",
                        item.name
                    )),
                );
            }
        };

    let width = f64::from(symbol.width) * module;
    // pdfium repeats the whole symbol (including its quiet zone) by the same
    // integer height factor, so the vertical module is row_scale modules.
    let row_module = module * f64::from(symbol.row_scale);
    let height = f64::from(symbol.rows) * row_module;
    let pad_x = ((box_w - (width + 2.0 * module)) / 2.0).floor().max(0.0);
    let pad_y = ((box_h - (height + 2.0 * row_module)) / 2.0)
        .floor()
        .max(0.0);
    let left = item.rect.left + pad_x;
    let top = item.rect.top - pad_y;

    let mut ops = String::new();
    if let Some(fill) = item.fill {
        push_fill(&mut ops, item.rect, fill);
    }
    for y in 0..u32::from(symbol.rows) {
        for x in 0..symbol.width {
            if !symbol.module(x, y) {
                continue;
            }
            let x0 = left + (f64::from(x) + 1.0) * module;
            // `top` is the outer edge of the quiet zone; the first data row
            // starts one row-scale below it so the quiet zone is symmetric.
            let y0 = top - (f64::from(y) + 2.0) * row_module;
            push_fill(
                &mut ops,
                XfaBox {
                    left: x0,
                    bottom: y0,
                    right: x0 + module,
                    top: y0 + row_module,
                },
                [0, 0, 0, 0xFF],
            );
        }
    }
    (ops, None)
}

/// Paints a Data Matrix (ECC 200) symbol inside its field box.
///
/// The matrix comes from the validated adapter in crate::xfa_datamatrix; this
/// function owns the geometry.  pdfium's `CBC_DataMatrixWriter` is a
/// fixed-size two-dimensional writer (BC_DataMatrixWriter.cpp:117), so it uses
/// the same rules as QR: an integer module from `moduleWidth`/`moduleHeight`
/// (1..=8, default 1), a one-module quiet zone and integer centring.  A box
/// that cannot hold even one module, or that cannot hold the smallest symbol
/// for the value, only warns.
fn datamatrix_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: dataMatrix barcode has no value", item.name)),
        );
    }
    let module = f64::from(barcode_module(barcode));
    let box_w = item.rect.width();
    let box_h = item.rect.height();
    if box_w < module || box_h < module {
        return (
            String::new(),
            Some(format!(
                "{}: dataMatrix field is smaller than a {module}-point module; no symbol painted",
                item.name
            )),
        );
    }
    // A one-module quiet zone on each side is part of the field budget.
    let max_w = ((box_w / module).floor() as usize).saturating_sub(2);
    let max_h = ((box_h / module).floor() as usize).saturating_sub(2);
    let symbol = match crate::xfa_datamatrix::encode(&barcode.value, max_w, max_h) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: dataMatrix barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };

    let symbol_w = symbol.cols as f64 * module;
    let symbol_h = symbol.rows as f64 * module;
    let total_w = symbol_w + 2.0 * module;
    let total_h = symbol_h + 2.0 * module;
    // Integer padding around the quiet zone, like pdfium's
    // `(width_ - output_width_) / 2` truncation (BC_TwoDimWriter.cpp:69-70).
    let pad_x = ((box_w - total_w) / 2.0).floor().max(0.0);
    let pad_y = ((box_h - total_h) / 2.0).floor().max(0.0);
    let left = item.rect.left + pad_x;
    let top = item.rect.top - pad_y;
    // One-module quiet zone on every side (ISO/IEC 16022).  `top` is the
    // outer edge of the quiet zone; the first data row starts one module
    // below it so the quiet zone is symmetric.
    let symbol_top = top - module;

    let mut ops = String::new();
    if let Some(fill) = item.fill {
        push_fill(&mut ops, item.rect, fill);
    }
    for y in 0..symbol.rows {
        for x in 0..symbol.cols {
            if !symbol.module(x, y) {
                continue;
            }
            let x0 = left + (x as f64 + 1.0) * module;
            let y0 = symbol_top - (y as f64 + 1.0) * module;
            push_fill(
                &mut ops,
                XfaBox {
                    left: x0,
                    bottom: y0,
                    right: x0 + module,
                    top: y0 + module,
                },
                [0, 0, 0, 0xFF],
            );
        }
    }
    (ops, None)
}

/// A one-dimensional module string: `true` is a bar module.
trait OnedSymbol {
    fn width(&self) -> usize;
    fn is_dark(&self, index: usize) -> bool;
}

impl OnedSymbol for crate::xfa_code128::Code128Symbol {
    fn width(&self) -> usize {
        crate::xfa_code128::Code128Symbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_code128::Code128Symbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_codabar::CodabarSymbol {
    fn width(&self) -> usize {
        crate::xfa_codabar::CodabarSymbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_codabar::CodabarSymbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_ean::EanSymbol {
    fn width(&self) -> usize {
        crate::xfa_ean::EanSymbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_ean::EanSymbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_code39::Code39Symbol {
    fn width(&self) -> usize {
        crate::xfa_code39::Code39Symbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_code39::Code39Symbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_itf::ItfSymbol {
    fn width(&self) -> usize {
        crate::xfa_itf::ItfSymbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_itf::ItfSymbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_code2of5::Code2Of5Symbol {
    fn width(&self) -> usize {
        crate::xfa_code2of5::Code2Of5Symbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_code2of5::Code2Of5Symbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_code93::Code93Symbol {
    fn width(&self) -> usize {
        crate::xfa_code93::Code93Symbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_code93::Code93Symbol::is_dark(self, index)
    }
}

impl OnedSymbol for crate::xfa_code11::Code11Symbol {
    fn width(&self) -> usize {
        crate::xfa_code11::Code11Symbol::width(self)
    }

    fn is_dark(&self, index: usize) -> bool {
        crate::xfa_code11::Code11Symbol::is_dark(self, index)
    }
}

/// Paints a Code 128 symbol inside its field box, selecting Code Set A, B or
/// C from the XFA type.
fn code128_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    let (label, encoded) = match barcode.symbology() {
        XfaBarcodeKind::Code128C => ("Code128C", crate::xfa_code128::encode_c(&barcode.value)),
        XfaBarcodeKind::Code128A => ("Code128A", crate::xfa_code128::encode_a(&barcode.value)),
        _ => ("Code128", crate::xfa_code128::encode(&barcode.value)),
    };
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: {label} barcode has no value", item.name)),
        );
    }
    let symbol = match encoded {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: {label} barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        label,
        &symbol,
        crate::xfa_code128::QUIET_ZONE_MODULES,
        crate::xfa_code128::QUIET_ZONE_MODULES,
    )
}

/// Paints a Code 39 symbol inside its field box.  The wide/narrow ratio is
/// 2 or 3 (default 3), and the symbol uses the same ISO quiet zone and
/// whole-module geometry as Code 128.
fn code39_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    let extended = barcode.symbology() == XfaBarcodeKind::Code39Extended;
    let label = if extended { "Code39Extended" } else { "Code39" };
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: {label} barcode has no value", item.name)),
        );
    }
    let ratio = crate::xfa_code39::wide_narrow_ratio(barcode.wide_narrow_ratio);
    let encoded = if extended {
        crate::xfa_code39::encode_extended(&barcode.value, ratio, barcode.checksum)
    } else {
        crate::xfa_code39::encode_with_options(&barcode.value, ratio, barcode.checksum)
    };
    let symbol = match encoded {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: {label} barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        label,
        &symbol,
        crate::xfa_code39::QUIET_ZONE_MODULES,
        crate::xfa_code39::QUIET_ZONE_MODULES,
    )
}

/// Paints an Interleaved 2 of 5 symbol.  Odd digit counts gain a leading
/// zero; the 2:1 and 3:1 wide/narrow ratios are the ones ITF defines.
fn itf_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!(
                "{}: Interleaved 2 of 5 barcode has no value",
                item.name
            )),
        );
    }
    let ratio = match barcode.wide_narrow_ratio {
        Some(2) => 2,
        _ => 3,
    };
    let symbol = match crate::xfa_itf::encode_with_ratio(&barcode.value, ratio) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: Interleaved 2 of 5 barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        "Interleaved 2 of 5",
        &symbol,
        crate::xfa_itf::QUIET_ZONE_MODULES,
        crate::xfa_itf::QUIET_ZONE_MODULES,
    )
}

/// Paints a non-interleaved 2 of 5 symbol (Standard, Industrial or Matrix).
/// The 2:1 and 3:1 wide/narrow ratios are the ones these codes define.
fn code2of5_ops(
    item: &XfaItem,
    barcode: &XfaBarcode,
    variant: crate::xfa_code2of5::Code2Of5Variant,
) -> (String, Option<String>) {
    let label = match variant {
        crate::xfa_code2of5::Code2Of5Variant::Standard => "Standard 2 of 5",
        crate::xfa_code2of5::Code2Of5Variant::Industrial => "Industrial 2 of 5",
        crate::xfa_code2of5::Code2Of5Variant::Matrix => "Matrix 2 of 5",
    };
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: {label} barcode has no value", item.name)),
        );
    }
    let ratio = crate::xfa_code2of5::wide_narrow_ratio(barcode.wide_narrow_ratio);
    let symbol = match crate::xfa_code2of5::encode_with_ratio(&barcode.value, variant, ratio) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: {label} barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        label,
        &symbol,
        crate::xfa_code2of5::QUIET_ZONE_MODULES,
        crate::xfa_code2of5::QUIET_ZONE_MODULES,
    )
}

/// Paints a Code 49 stacked symbol: 70 modules per row, each row filling an
/// equal share of the field height, with a 10X quiet zone either side.
fn code49_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: Code49 barcode has no value", item.name)),
        );
    }
    let symbol = match crate::xfa_code49::encode(&barcode.value) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: Code49 barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    let box_w = item.rect.width();
    let box_h = item.rect.height();
    if box_w <= 0.0 || box_h <= 0.0 {
        return (
            String::new(),
            Some(format!("{}: Code49 field has no area", item.name)),
        );
    }
    let total_modules = crate::xfa_code49::ROW_MODULES + 2 * crate::xfa_code49::QUIET_ZONE_MODULES;
    let fit = (box_w / total_modules as f64).floor();
    let module = f64::from(barcode_module(barcode)).min(fit);
    if module < 1.0 {
        return (
            String::new(),
            Some(format!(
                "{}: Code49 field is too small for a {total_modules}-module symbol; no symbol painted",
                item.name
            )),
        );
    }
    let row_height = box_h / symbol.rows() as f64;
    if row_height < 1.0 {
        return (
            String::new(),
            Some(format!(
                "{}: Code49 field is shorter than one point; no symbol painted",
                item.name
            )),
        );
    }
    let width = module * total_modules as f64;
    let pad_x = ((box_w - width) / 2.0).floor().max(0.0);
    let left = item.rect.left + pad_x + crate::xfa_code49::QUIET_ZONE_MODULES as f64 * module;
    let mut ops = String::new();
    if let Some(fill) = item.fill {
        push_fill(&mut ops, item.rect, fill);
    }
    for row in 0..symbol.rows() {
        let top = item.rect.top - row as f64 * row_height;
        for column in 0..crate::xfa_code49::ROW_MODULES {
            if !symbol.is_dark(row, column) {
                continue;
            }
            let x0 = left + column as f64 * module;
            push_fill(
                &mut ops,
                XfaBox {
                    left: x0,
                    bottom: top - row_height,
                    right: x0 + module,
                    top,
                },
                [0, 0, 0, 0xFF],
            );
        }
    }
    (ops, None)
}
/// Paints a Code 11 symbol; the encoder appends the C (and long-data K) check.
fn code11_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: Code11 barcode has no value", item.name)),
        );
    }
    let symbol = match crate::xfa_code11::encode(&barcode.value) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: Code11 barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        "Code11",
        &symbol,
        crate::xfa_code11::QUIET_ZONE_MODULES,
        crate::xfa_code11::QUIET_ZONE_MODULES,
    )
}

/// Paints a Code 93 symbol; extended ASCII is converted by the encoder.
fn code93_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: Code93 barcode has no value", item.name)),
        );
    }
    let symbol = match crate::xfa_code93::encode(&barcode.value) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: Code93 barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        "Code93",
        &symbol,
        crate::xfa_code93::QUIET_ZONE_MODULES,
        crate::xfa_code93::QUIET_ZONE_MODULES,
    )
}
/// Paints a Codabar symbol inside its field box.  Start/end default to A/B
/// and `startChar`/`endChar` override them (T/N/*/E alias A/B/C/D); an
/// invalid delimiter keeps the default, as pdfium's `SetStartChar` does.
fn codabar_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: Codabar barcode has no value", item.name)),
        );
    }
    let start = barcode
        .start_char
        .and_then(crate::xfa_codabar::delimiter)
        .unwrap_or(crate::xfa_codabar::DEFAULT_START);
    let end = barcode
        .end_char
        .and_then(crate::xfa_codabar::delimiter)
        .unwrap_or(crate::xfa_codabar::DEFAULT_END);
    let ratio = match barcode.wide_narrow_ratio {
        Some(3) => 3,
        _ => crate::xfa_codabar::DEFAULT_WIDE_NARROW_RATIO,
    };
    let symbol = match crate::xfa_codabar::encode_with(&barcode.value, start, end, ratio) {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: Codabar barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        "Codabar",
        &symbol,
        crate::xfa_codabar::QUIET_ZONE_MODULES,
        crate::xfa_codabar::QUIET_ZONE_MODULES,
    )
}

/// Paints an EAN-13, EAN-8 or UPC-A symbol inside its field box.  The value
/// must already carry the check digit; the symbol uses the ISO 15420
/// 11-module left and 7-module right quiet zones.
fn ean_ops(item: &XfaItem, barcode: &XfaBarcode) -> (String, Option<String>) {
    let (label, encoded) = match barcode.symbology() {
        XfaBarcodeKind::Ean13 => ("EAN-13", crate::xfa_ean::encode(&barcode.value)),
        XfaBarcodeKind::Ean8 => ("EAN-8", crate::xfa_ean::encode_ean8(&barcode.value)),
        XfaBarcodeKind::UpcA => ("UPC-A", crate::xfa_ean::encode_upca(&barcode.value)),
        _ => return (String::new(), None),
    };
    if barcode.value.is_empty() {
        return (
            String::new(),
            Some(format!("{}: {label} barcode has no value", item.name)),
        );
    }
    let symbol = match encoded {
        Ok(symbol) => symbol,
        Err(error) => {
            return (
                String::new(),
                Some(format!(
                    "{}: {label} barcode {error}; no symbol painted",
                    item.name
                )),
            );
        }
    };
    oned_ops(
        item,
        barcode,
        label,
        &symbol,
        crate::xfa_ean::QUIET_ZONE_LEFT_MODULES,
        crate::xfa_ean::QUIET_ZONE_RIGHT_MODULES,
    )
}

/// Shared geometry for one-dimensional symbols.
///
/// pdfium's `CBC_OneDimWriter` stretches its module string over the whole
/// widget width (BC_OneDimWriter.cpp:255-289) with a fractional module and no
/// quiet zone.  Here the symbol keeps whole modules and integer centring (the
/// QR rule) and adds the ISO ten-module quiet zone on both sides; the bars
/// run the full field height, as in the stretched image pdfium draws.  A
/// field narrower than the symbol at a one-point module, or shorter than one
/// point, only warns.
fn oned_ops(
    item: &XfaItem,
    barcode: &XfaBarcode,
    label: &str,
    symbol: &impl OnedSymbol,
    quiet_left: usize,
    quiet_right: usize,
) -> (String, Option<String>) {
    let modules = symbol.width() + quiet_left + quiet_right;
    let box_w = item.rect.width();
    let box_h = item.rect.height();
    let fit = (box_w / modules as f64).floor();
    if fit < 1.0 {
        return (
            String::new(),
            Some(format!(
                "{}: {label} field is too small for a {modules}-module symbol; no symbol painted",
                item.name
            )),
        );
    }
    if box_h < 1.0 {
        return (
            String::new(),
            Some(format!(
                "{}: {label} field is shorter than one point; no symbol painted",
                item.name
            )),
        );
    }
    let module = f64::from(barcode_module(barcode).min(fit as i32));
    let width = module * modules as f64;
    // Integer centring, like pdfium's `(width_ - output_width_) / 2`
    // truncation (BC_TwoDimWriter.cpp:69-70).
    let pad_x = ((box_w - width) / 2.0).floor().max(0.0);
    let left = item.rect.left + pad_x;

    let mut ops = String::new();
    // The field's own background (when declared) stays visible; the page
    // background is the quiet zone otherwise, so do not paint an opaque white
    // box over a bordered widget.
    if let Some(fill) = item.fill {
        push_fill(&mut ops, item.rect, fill);
    }
    for index in 0..symbol.width() {
        if !symbol.is_dark(index) {
            continue;
        }
        let x0 = left + (index + quiet_left) as f64 * module;
        push_fill(
            &mut ops,
            XfaBox {
                left: x0,
                bottom: item.rect.bottom,
                right: x0 + module,
                top: item.rect.top,
            },
            [0, 0, 0, 0xFF],
        );
    }
    (ops, None)
}

/// Smallest QR symbol that fits `value` at the requested error-correction
/// level.  `None` when the encoder rejects the data (too long for version 40).
pub(crate) fn qr_code(value: &str, ecc: qrcodegen::QrCodeEcc) -> Option<qrcodegen::QrCode> {
    qrcodegen::QrCode::encode_text(value, ecc).ok()
}

/// XFA `errorCorrectionLevel` is 0..3 (L/M/Q/H) for QR; pdfium maps it
/// through CBC_QRCodeWriter::Encode (BC_QRCodeWriter.cpp:46-64) and defaults
/// to M (BC_TwoDimWriter.h:44).  Out-of-range levels already warned in the
/// layout, so they fall back to M here.
pub(crate) fn qr_ecc(level: Option<i32>) -> qrcodegen::QrCodeEcc {
    match level {
        Some(0) => qrcodegen::QrCodeEcc::Low,
        Some(2) => qrcodegen::QrCodeEcc::Quartile,
        Some(3) => qrcodegen::QrCodeEcc::High,
        _ => qrcodegen::QrCodeEcc::Medium,
    }
}

/// Module size in points: pdfium truncates each measurement to an integer,
/// rejects values outside 1..=10 (leaving the 1-point default) and clamps the
/// smaller of the two to 1..=8 (BC_Writer.cpp:13-29, BC_TwoDimWriter.cpp:34).
fn barcode_module(barcode: &XfaBarcode) -> i32 {
    let measure = |value: Option<f64>| {
        let points = value.map(|point| point as i32).unwrap_or(1);
        if (1..=10).contains(&points) {
            points
        } else {
            1
        }
    };
    let module = measure(barcode.module_width).min(measure(barcode.module_height));
    module.clamp(1, 8)
}

/// One check/cross/circle/diamond/square/star sign.
///
/// CFWL_CheckBoxTP::DrawCheckSign deflates the widget box by a quarter of
/// its width and height before drawing (cfwl_checkboxtp.cpp:225-249), and
/// the cross is a 1 pt stroke through the sign rect (ib.:80-97).  The mark
/// attribute picks the shape (cxfa_ffcheckbutton.cpp:64-100).
pub fn check_mark_ops(rect: XfaBox, mark: &str) -> String {
    let inset_x = rect.width() / 4.0;
    let inset_y = rect.height() / 4.0;
    let sign = XfaBox {
        left: rect.left + inset_x,
        bottom: rect.bottom + inset_y,
        right: rect.right - inset_x,
        top: rect.top - inset_y,
    };
    match mark {
        "circle" => ellipse_ops(sign, Some([0, 0, 0, 0xFF]), 0.0),
        "square" => {
            format!(
                "q 0 g {:.4} {:.4} {:.4} {:.4} re f Q",
                sign.left,
                sign.bottom,
                sign.width(),
                sign.height()
            )
        }
        "diamond" => diamond_ops(sign),
        "star" => star_ops(sign),
        "check" => {
            let width = (sign.height() * 0.18).max(1.0);
            let left = sign.left + sign.width() * 0.08;
            let elbow_x = sign.left + sign.width() * 0.36;
            let elbow_y = sign.bottom + sign.height() * 0.12;
            let right = sign.right - sign.width() * 0.06;
            let top = sign.bottom + sign.height() * 0.98;
            format!(
                "q 0 g 1 J 1 j {width:.4} w {left:.4} {:.4} m {elbow_x:.4} {elbow_y:.4} l {right:.4} {top:.4} l S Q",
                sign.bottom + sign.height() * 0.55
            )
        }
        // "cross" and any unknown mark.
        _ => format!(
            "q 0 g 1 w {:.4} {:.4} m {:.4} {:.4} l S {:.4} {:.4} m {:.4} {:.4} l S Q",
            sign.left,
            sign.bottom,
            sign.right,
            sign.top,
            sign.left,
            sign.top,
            sign.right,
            sign.bottom
        ),
    }
}

/// Round widget frame: the border edge as an ellipse.  pdfium strokes two
/// half-arcs with the 3-D colours (cxfa_box.cpp:281-340); the golden ring is
/// a single light grey line, so this paints the solid edge colour that the
/// square path already uses.
fn round_border_ops(item: &XfaItem) -> String {
    let rect = item.rect;
    let mut ops = String::new();
    if let Some(fill) = item.fill {
        ops.push_str(&ellipse_ops(rect, Some(fill), 0.0));
    }
    ops.push_str(&ellipse_ops(rect, None, item.edge_thickness.max(0.5)));
    ops
}

/// Combo-box drop-down button: normal-state fill #AFCCFB, border #CAD8F9,
/// and the down arrow polygon from CFWL_WidgetTP::DrawArrow
/// (cfwl_widgettp.cpp:141-213).
fn combo_button_ops(item: &XfaItem) -> String {
    let rect = item.rect;
    let fill = item.fill.unwrap_or([0xAF, 0xCC, 0xFB, 0xFF]);
    let mut ops = String::new();
    push_fill(&mut ops, rect, fill);
    push_stroke(&mut ops, rect, [0xCA, 0xD8, 0xF9, 0xFF], 1.0);
    let left = rect.left + (rect.width() - 9.0) / 2.0 + 0.5;
    let top = rect.top - ((rect.height() - 6.0) / 2.0 + 0.5);
    let points = [
        (0.0, 1.0),
        (4.0, 5.0),
        (8.0, 1.0),
        (7.0, 0.0),
        (4.0, 3.0),
        (1.0, 0.0),
    ];
    ops.push_str("q 0.3020 0.3804 0.5216 rg ");
    for (index, (dx, dy)) in points.iter().enumerate() {
        let operator = if index == 0 { 'm' } else { 'l' };
        ops.push_str(&format!("{:.4} {:.4} {operator} ", left + dx, top - dy));
    }
    ops.push_str("h f Q\n");
    ops
}

/// PDF path for an ellipse: four cubic Beziers with the standard 0.5523
/// control-point factor.
fn ellipse_ops(rect: XfaBox, fill: Option<[u8; 4]>, stroke_width: f64) -> String {
    const KAPPA: f64 = 0.552_284_749_8;
    let cx = rect.left + rect.width() / 2.0;
    let cy = rect.bottom + rect.height() / 2.0;
    let rx = rect.width() / 2.0;
    let ry = rect.height() / 2.0;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    let (paint, operator) = match fill {
        Some(color) => (
            format!(
                "{:.4} {:.4} {:.4} rg",
                f64::from(color[0]) / 255.0,
                f64::from(color[1]) / 255.0,
                f64::from(color[2]) / 255.0
            ),
            'f',
        ),
        None => (format!("0.5020 g {stroke_width:.4} w"), 'S'),
    };
    format!(
        "q {paint} {:.4} {:.4} m \
         {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} c \
         {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} c \
         {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} c \
         {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} c h {operator} Q",
        cx + rx,
        cy,
        cx + rx,
        cy + ky,
        cx + kx,
        cy + ry,
        cx,
        cy + ry,
        cx - kx,
        cy + ry,
        cx - rx,
        cy + ky,
        cx - rx,
        cy,
        cx - rx,
        cy - ky,
        cx - kx,
        cy - ry,
        cx,
        cy - ry,
        cx + kx,
        cy - ry,
        cx + rx,
        cy - ky,
        cx + rx,
        cy
    )
}

fn diamond_ops(sign: XfaBox) -> String {
    let cx = sign.left + sign.width() / 2.0;
    let cy = sign.bottom + sign.height() / 2.0;
    format!(
        "q 0 g {cx:.4} {:.4} m {:.4} {cy:.4} l {cx:.4} {:.4} l {:.4} {cy:.4} l h f Q",
        sign.top, sign.right, sign.bottom, sign.left
    )
}

fn star_ops(sign: XfaBox) -> String {
    const STAR: [(f64, f64); 10] = [
        (0.50, 1.00),
        (0.62, 0.62),
        (1.00, 0.62),
        (0.69, 0.38),
        (0.81, 0.00),
        (0.50, 0.24),
        (0.19, 0.00),
        (0.31, 0.38),
        (0.00, 0.62),
        (0.38, 0.62),
    ];
    let mut ops = String::from("q 0 g ");
    for (index, (fx, fy)) in STAR.iter().enumerate() {
        let x = sign.left + sign.width() * fx;
        let y = sign.bottom + sign.height() * fy;
        let operator = if index == 0 { 'm' } else { 'l' };
        ops.push_str(&format!("{x:.4} {y:.4} {operator} "));
    }
    ops.push_str("h f Q");
    ops
}

/// Clip operators for one XFA text run's box, without the surrounding `q`/`Q`.
/// The painter feeds these to the interpreter before `draw_xfa_text`; the
/// multi-page writer puts the same bytes into the page content stream, so a
/// written page clips its text at exactly the same rectangle.
pub fn text_clip_ops(rect: XfaBox) -> String {
    format!(
        "{:.4} {:.4} {:.4} {:.4} re W n ",
        rect.left,
        rect.bottom,
        rect.width(),
        rect.height(),
    )
}

pub(crate) fn push_fill(ops: &mut String, rect: XfaBox, color: [u8; 4]) {
    ops.push_str(&format!(
        "q {:.4} {:.4} {:.4} rg {:.4} {:.4} {:.4} {:.4} re f Q\n",
        f64::from(color[0]) / 255.0,
        f64::from(color[1]) / 255.0,
        f64::from(color[2]) / 255.0,
        rect.left,
        rect.bottom,
        rect.width(),
        rect.height(),
    ));
}

pub(crate) fn push_stroke(ops: &mut String, rect: XfaBox, color: [u8; 4], width: f64) {
    ops.push_str(&format!(
        "q {:.4} {:.4} {:.4} RG {width:.4} w {:.4} {:.4} {:.4} {:.4} re S Q\n",
        f64::from(color[0]) / 255.0,
        f64::from(color[1]) / 255.0,
        f64::from(color[2]) / 255.0,
        rect.left,
        rect.bottom,
        rect.width(),
        rect.height(),
    ));
}

/// One 3-D edge band: four thin rectangles just inside rect.
/// top_left_light puts the light colour on the top/left (lowered in the
/// goldens) and the dark colour on the bottom/right.
pub(crate) fn push_band(ops: &mut String, rect: XfaBox, thickness: f64, top_left_light: bool) {
    let light = [0xC0, 0xC0, 0xC0, 0xFF];
    let dark = [0x80, 0x80, 0x80, 0xFF];
    let (top_left, bottom_right) = if top_left_light {
        (light, dark)
    } else {
        (dark, light)
    };
    let w = rect.width();
    let h = rect.height();
    let t = thickness.min(w / 2.0).min(h / 2.0);
    if t <= 0.0 {
        return;
    }
    let bars = [
        // top, left, width, height, colour
        (rect.left, rect.top - t, w, t, top_left),
        (rect.left, rect.bottom, t, h - 2.0 * t, top_left),
        (rect.left + t, rect.bottom, w - 2.0 * t, t, bottom_right),
        (
            rect.right - t,
            rect.bottom + t,
            t,
            h - 2.0 * t,
            bottom_right,
        ),
    ];
    for (left, bottom, width, height, color) in bars {
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        push_fill(
            ops,
            XfaBox {
                left,
                bottom,
                right: left + width,
                top: bottom + height,
            },
            color,
        );
    }
}

pub(crate) fn deflate(rect: XfaBox, amount: f64) -> XfaBox {
    XfaBox {
        left: rect.left + amount,
        bottom: rect.bottom + amount,
        right: (rect.right - amount).max(rect.left + amount),
        top: (rect.top - amount).max(rect.bottom + amount),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use torcular_xfa::layout::{XfaBarcode, XfaItemKind};

    fn rect() -> XfaBox {
        XfaBox {
            left: 10.0,
            bottom: 20.0,
            right: 30.0,
            top: 40.0,
        }
    }

    fn item(ui: &str, kind: XfaItemKind) -> XfaItem {
        XfaItem {
            kind,
            name: "Widget".to_string(),
            rect: rect(),
            fill: None,
            edge: Some(XfaEdgeStyle::Solid),
            edge_thickness: 1.0,
            ui: Some(ui.to_string()),
            bind: None,
            text: None,
            barcode: None,
            image: None,
        }
    }

    #[test]
    fn every_check_mark_style_emits_its_shape() {
        let cases = [
            ("check", " l S"),
            ("cross", " l S"),
            ("circle", " c "),
            ("diamond", "h f"),
            ("square", " re f"),
            ("star", "h f"),
        ];
        for (mark, needle) in cases {
            let ops = check_mark_ops(rect(), mark);
            assert!(ops.contains(needle), "{mark}: {ops}");
            assert!(ops.starts_with("q "), "{mark} must be a balanced q/Q block");
            assert!(ops.ends_with('Q'), "{mark}: {ops}");
        }
        // The cross is two independent 1 pt strokes.
        assert_eq!(check_mark_ops(rect(), "cross").matches(" l S").count(), 2);
        // An unknown mark falls back to the cross.
        assert_eq!(
            check_mark_ops(rect(), "bogus"),
            check_mark_ops(rect(), "cross")
        );
    }

    #[test]
    fn special_ui_dispatch_covers_every_special_ui() {
        for ui in [
            "checkMark",
            "checkMark:star",
            "comboButton",
            "checkButton:round",
            "choiceRow",
        ] {
            assert!(is_special_ui(Some(ui)), "{ui}");
            let ops = special_ui_ops(&item(ui, XfaItemKind::Border));
            assert!(ops.is_some(), "{ui} must produce ops: {ops:?}");
        }
        // Normal borders are not special UI.
        assert!(!is_special_ui(Some("textEdit")));
        assert!(special_ui_ops(&item("textEdit", XfaItemKind::Border)).is_none());
        // choiceRow paints only its declared fill.
        let mut choice = item("choiceRow", XfaItemKind::Border);
        choice.fill = Some([1, 2, 3, 0xFF]);
        let ops = special_ui_ops(&choice).expect("choiceRow");
        assert_eq!(ops.matches(" re ").count(), 1);
    }

    fn barcode_item(kind: &str, value: &str, width: f64) -> XfaItem {
        let mut widget = item("barcode", XfaItemKind::Barcode);
        widget.rect = XfaBox {
            left: 10.0,
            bottom: 20.0,
            right: 10.0 + width,
            top: 20.0 + 72.0,
        };
        widget.barcode = Some(XfaBarcode {
            kind: kind.to_string(),
            value: value.to_string(),
            error_correction: Some(1),
            module_width: Some(1.2),
            module_height: Some(1.2),
            wide_narrow_ratio: None,
            start_char: None,
            end_char: None,
            checksum: false,
        });
        widget
    }

    #[test]
    fn qr_modules_are_one_point_rectangles() {
        let (ops, warning) = barcode_ops(&barcode_item("QRCode", "1234567890", 72.0));
        assert!(warning.is_none(), "{warning:?}");
        let code = qr_code("1234567890", qr_ecc(Some(1))).expect("encode");
        let dark = (0..code.size())
            .flat_map(|y| (0..code.size()).map(move |x| (x, y)))
            .filter(|&(x, y)| code.get_module(x, y))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark, "one rect per module");
        assert_eq!(
            ops.matches(" 1.0000 1.0000 re f Q").count(),
            dark,
            "every module is one point square"
        );
    }

    #[test]
    fn pdf417_emits_a_module_grid() {
        let (ops, warning) = barcode_ops(&barcode_item("pdf417", "1234567890", 189.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(ops.matches(" re f Q").count() > 10);
    }

    #[test]
    fn datamatrix_emits_a_module_grid() {
        let (ops, warning) = barcode_ops(&barcode_item("dataMatrix", "12345", 72.0));
        assert!(warning.is_none(), "{warning:?}");
        let symbol = crate::xfa_datamatrix::encode("12345", 70, 70).expect("encode");
        assert_eq!((symbol.cols, symbol.rows), (10, 10));
        assert_eq!(
            ops.matches(" re f Q").count(),
            symbol.dark_modules(),
            "one rect per dark module"
        );
        assert_eq!(
            ops.matches(" 1.0000 1.0000 re f Q").count(),
            symbol.dark_modules(),
            "every module is one point square"
        );
    }

    #[test]
    fn empty_and_undersized_datamatrix_warn_without_panicking() {
        let (ops, warning) = barcode_ops(&barcode_item("dataMatrix", "", 72.0));
        assert!(ops.is_empty());
        assert!(
            warning
                .expect("empty")
                .contains("dataMatrix barcode has no value"),
            "the painter reports the empty value"
        );

        // A 20x72 field leaves 18 modules wide after the quiet zone, so the
        // 10x10 numeric symbol still fits; an 8pt width leaves only 6.
        let (ops, warning) = barcode_ops(&barcode_item("dataMatrix", "12345", 8.0));
        assert!(ops.is_empty());
        assert!(
            warning.expect("too small").contains("no symbol painted"),
            "undersized field is reported"
        );

        // Smaller than a single 1-point module.
        let mut tiny = barcode_item("dataMatrix", "12345", 72.0);
        tiny.rect.right = tiny.rect.left + 0.5;
        let (ops, warning) = barcode_ops(&tiny);
        assert!(ops.is_empty());
        assert!(
            warning
                .expect("sub-module")
                .contains("smaller than a 1-point module"),
            "sub-module field is reported"
        );
    }

    #[test]
    fn empty_and_tiny_barcodes_warn_without_panicking() {
        let (ops, warning) = barcode_ops(&barcode_item("QRCode", "", 72.0));
        assert!(ops.is_empty());
        assert!(warning.is_none(), "the layout reports the empty value");
        let (ops, warning) = barcode_ops(&barcode_item("pdf417", "", 72.0));
        assert!(ops.is_empty());
        assert!(warning.is_none());

        let (ops, warning) = barcode_ops(&barcode_item("QRCode", "1234567890", 8.0));
        assert!(ops.is_empty());
        assert!(warning.expect("too small").contains("too small"));

        let (ops, warning) = barcode_ops(&barcode_item("pdf417", "1234567890", 0.0));
        assert!(ops.is_empty());
        assert!(warning.expect("no area").contains("no area"));

        // A QR value past version 40 is reported, not a panic.
        let long = "a".repeat(5000);
        let (ops, warning) = barcode_ops(&barcode_item("QRCode", &long, 72.0));
        assert!(ops.is_empty());
        assert!(warning.expect("too long").contains("does not fit"));
    }

    #[test]
    fn unknown_symbology_is_silent() {
        let (ops, warning) = barcode_ops(&barcode_item("code39", "123", 72.0));
        assert!(ops.is_empty());
        assert!(warning.is_none(), "the layout warns about the type");
    }

    /// A Code 128 field wide enough for "123456": 101 symbol modules plus
    /// two ten-module quiet zones = 121 modules, so 200pt leaves 79pt of
    /// padding.
    fn code128_item(width: f64) -> XfaItem {
        barcode_item("Code128", "123456", width)
    }

    #[test]
    fn code128_paints_one_bar_per_dark_module_inside_its_quiet_zone() {
        let symbol = crate::xfa_code128::encode("123456").expect("encode");
        let (ops, warning) = barcode_ops(&code128_item(200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(
            ops.matches(" re f Q").count(),
            symbol.dark_modules(),
            "one rect per dark module"
        );
        assert_eq!(
            ops.matches(" 1.0000 72.0000 re f Q").count(),
            symbol.dark_modules(),
            "every module is one point wide and fills the field height"
        );
        // (200 - 121) / 2 = 39pt of integer padding, then the ten-module
        // quiet zone: the first bar starts at 10 + 39 + 10 = 59pt.
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 59.0000 20.0000 1.0000 72.0000 re f Q"),
            "first bar at the quiet zone: {ops}"
        );
        // The symbol starts at 39 + 10 = 49pt inside the field and is 101
        // modules wide, so the last bar (the stop) begins at 159pt.
        let last = symbol.width() - 1;
        assert!(symbol.is_dark(last));
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 159.0000 20.0000 1.0000 72.0000 re f Q"),
            "last bar at 159pt: {ops}"
        );
    }

    #[test]
    fn code128_type_name_is_case_insensitive() {
        for name in ["code128", "CODE128", "code128B"] {
            let mut widget = code128_item(200.0);
            widget.barcode.as_mut().expect("spec").kind = name.to_string();
            let (ops, warning) = barcode_ops(&widget);
            assert!(warning.is_none(), "{name}: {warning:?}");
            assert!(!ops.is_empty(), "{name} must paint");
        }
    }

    #[test]
    fn code128c_encodes_digit_pairs() {
        // "123456" is three pairs (12, 34, 56): 5 * 11 + 13 = 68 modules,
        // plus two ten-module quiet zones.  200 - 88 = 112, so 56pt of
        // padding and the first bar at 10 + 56 + 10 = 76pt.
        let symbol = crate::xfa_code128::encode_c("123456").expect("encode");
        let (ops, warning) = barcode_ops(&barcode_item("code128C", "123456", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(ops.matches(" re f Q").count(), symbol.dark_modules());
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 76.0000 20.0000 1.0000 72.0000 re f Q"),
            "first bar at 76pt: {ops}"
        );
        // The last module is 67 modules after the first: 76 + 67 = 143pt.
        let last = symbol.width() - 1;
        assert!(symbol.is_dark(last));
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 143.0000 20.0000 1.0000 72.0000 re f Q"),
            "last bar at 143pt: {ops}"
        );
    }

    #[test]
    fn code128c_warns_on_non_digits() {
        let (ops, warning) = barcode_ops(&barcode_item("code128C", "12a", 200.0));
        assert!(ops.is_empty());
        let warning = warning.expect("non-digit");
        assert!(warning.contains("Code128C barcode"), "{warning}");
        assert!(warning.contains("not a decimal digit"), "{warning}");
        assert!(warning.contains("no symbol painted"), "{warning}");
    }

    #[test]
    fn code128_rejects_bad_values_with_a_warning_instead_of_panicking() {
        let (ops, warning) = barcode_ops(&barcode_item("Code128", "", 200.0));
        assert!(ops.is_empty());
        assert!(warning
            .expect("empty")
            .contains("Code128 barcode has no value"));

        let (ops, warning) = barcode_ops(&barcode_item("Code128", "12é", 200.0));
        assert!(ops.is_empty());
        let warning = warning.expect("non-ASCII");
        assert!(warning.contains("not in Code Set B"), "{warning}");
        assert!(warning.contains("no symbol painted"), "{warning}");

        let long = "A".repeat(81);
        let (ops, warning) = barcode_ops(&barcode_item("Code128", &long, 1000.0));
        assert!(ops.is_empty());
        assert!(warning.expect("too long").contains("limit is 80"));
    }

    fn code39_item(value: &str, width: f64) -> XfaItem {
        barcode_item("code3Of9", value, width)
    }

    #[test]
    fn code49_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code49", "12345", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }
    #[test]
    fn code39_extended_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code3Of9extended", "abc", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }
    #[test]
    fn code11_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code11", "123-45", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }
    #[test]
    fn code128a_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code128A", "ABC-123", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }
    #[test]
    fn code93_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code93", "ABC-123", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }
    #[test]
    fn interleaved_2of5_symbol_is_emitted() {
        let (ops, warning) = barcode_ops(&barcode_item("code2Of5Interleaved", "1234", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty());
    }

    #[test]
    fn non_interleaved_2of5_paints_known_geometry() {
        // 200pt field, 54/45/62pt of integer padding, a ten-module quiet zone:
        // first bar x = 10 + padding + 10, last dark x at the symbol end.
        let cases = [
            (
                "code2Of5Standard",
                "1234",
                crate::xfa_code2of5::encode_standard("1234").expect("encode"),
                74.0,
                144.0,
            ),
            (
                "code2Of5Industrial",
                "12345",
                crate::xfa_code2of5::encode_industrial("12345").expect("encode"),
                65.0,
                153.0,
            ),
            (
                "code2Of5Matrix",
                "1234",
                crate::xfa_code2of5::encode_matrix("1234").expect("encode"),
                82.0,
                136.0,
            ),
        ];
        for (kind, value, symbol, first_x, last_x) in cases {
            let (ops, warning) = barcode_ops(&barcode_item(kind, value, 200.0));
            assert!(warning.is_none(), "{kind}: {warning:?}");
            let dark = (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count();
            assert_eq!(ops.matches(" re f Q").count(), dark, "{kind}");
            assert_eq!(
                ops.matches(" 1.0000 72.0000 re f Q").count(),
                dark,
                "{kind} must fill the field height"
            );
            assert!(
                ops.contains(&format!(
                    "q 0.0000 0.0000 0.0000 rg {first_x:.4} 20.0000 1.0000 72.0000 re f Q"
                )),
                "{kind} first bar at {first_x}pt: {ops}"
            );
            let last = (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .next_back()
                .expect("dark module");
            assert!(symbol.is_dark(last), "{kind}");
            assert!(
                ops.contains(&format!(
                    "q 0.0000 0.0000 0.0000 rg {last_x:.4} 20.0000 1.0000 72.0000 re f Q"
                )),
                "{kind} last bar at {last_x}pt: {ops}"
            );
        }
    }

    #[test]
    fn non_interleaved_2of5_rejects_bad_values_with_a_warning() {
        for (kind, label) in [
            ("code2Of5Standard", "Standard 2 of 5"),
            ("code2Of5Industrial", "Industrial 2 of 5"),
            ("code2Of5Matrix", "Matrix 2 of 5"),
        ] {
            let (ops, warning) = barcode_ops(&barcode_item(kind, "", 200.0));
            assert!(ops.is_empty(), "{kind}");
            assert!(
                warning
                    .expect("empty")
                    .contains(&format!("{label} barcode has no value")),
                "{kind}"
            );

            let (ops, warning) = barcode_ops(&barcode_item(kind, "12a", 200.0));
            assert!(ops.is_empty(), "{kind}");
            let warning = warning.expect("non-digit");
            assert!(
                warning.contains(&format!("{label} barcode")),
                "{kind}: {warning}"
            );
            assert!(warning.contains("is not a digit"), "{kind}: {warning}");
            assert!(warning.contains("no symbol painted"), "{kind}: {warning}");

            let long = "1".repeat(crate::xfa_code2of5::MAX_VALUE_CHARS + 1);
            let (ops, warning) = barcode_ops(&barcode_item(kind, &long, 200000.0));
            assert!(ops.is_empty(), "{kind}");
            assert!(warning.expect("too long").contains("8192 limit"), "{kind}");
        }
    }
    #[test]
    fn code39_paints_one_bar_per_dark_module_inside_its_quiet_zone() {
        // "123" at ratio 3 is 79 modules; with two ten-module quiet zones the
        // field needs 99 modules, so 200pt centres it with 50pt of padding.
        let symbol = crate::xfa_code39::encode("123").expect("encode");
        assert_eq!(symbol.width(), 79);
        let (ops, warning) = barcode_ops(&code39_item("123", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(
            ops.matches(" re f Q").count(),
            dark,
            "one rect per dark module"
        );
        assert_eq!(
            ops.matches(" 1.0000 72.0000 re f Q").count(),
            dark,
            "every module is one point wide and fills the field height"
        );
        // left = 10 + 50, quiet zone = 10: the start bar begins at 70pt.
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 70.0000 20.0000 1.0000 72.0000 re f Q"),
            "start bar at the quiet zone: {ops}"
        );
        // The stop bar is the last module at 60 + 88 = 148pt.
        assert!(symbol.is_dark(78));
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 148.0000 20.0000 1.0000 72.0000 re f Q"),
            "stop bar at 148pt: {ops}"
        );
    }

    #[test]
    fn code39_wide_narrow_ratio_two_paints_a_narrower_symbol() {
        let mut widget = code39_item("123", 200.0);
        widget.barcode.as_mut().expect("spec").wide_narrow_ratio = Some(2);
        let (ops, warning) = barcode_ops(&widget);
        assert!(warning.is_none(), "{warning:?}");
        let symbol = crate::xfa_code39::encode_with_ratio("123", 2).expect("encode");
        // 25 + 13 * 3 = 64 symbol modules, 84 with quiet zones.
        assert_eq!(symbol.width(), 64);
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);
    }

    #[test]
    fn code39_checksum_paints_the_check_character() {
        let mut widget = code39_item("123", 200.0);
        widget.barcode.as_mut().expect("spec").checksum = true;
        let (ops, warning) = barcode_ops(&widget);
        assert!(warning.is_none(), "{warning:?}");
        let checked = crate::xfa_code39::encode_with_options("123", 3, true).expect("encode");
        let dark = (0..checked.width())
            .filter(|index| checked.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);
        let plain = crate::xfa_code39::encode("123").expect("encode");
        let plain_dark = (0..plain.width())
            .filter(|index| plain.is_dark(*index))
            .count();
        assert_ne!(dark, plain_dark);
    }

    #[test]
    fn code39_rejects_bad_values_with_a_warning_instead_of_panicking() {
        let (ops, warning) = barcode_ops(&code39_item("", 200.0));
        assert!(ops.is_empty());
        assert!(warning
            .expect("empty")
            .contains("Code39 barcode has no value"));

        let (ops, warning) = barcode_ops(&code39_item("ab!", 200.0));
        assert!(ops.is_empty());
        let warning = warning.expect("bad character");
        assert!(
            warning.contains("outside the Code 39 alphabet"),
            "{warning}"
        );
        assert!(warning.contains("no symbol painted"), "{warning}");
    }

    #[test]
    fn ean13_paints_bars_with_asymmetric_quiet_zones() {
        // 95 symbol modules + 11 left + 7 right = 113; 200pt centres it with
        // 43pt of padding, so the start guard begins at 10 + 43 + 11 = 64.
        let symbol = crate::xfa_ean::encode("1234567890128").expect("encode");
        assert_eq!(symbol.width(), 95);
        let (ops, warning) = barcode_ops(&barcode_item("ean13", "1234567890128", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 64.0000 20.0000 1.0000 72.0000 re f Q"),
            "start guard at 64pt: {ops}"
        );
        // The end guard's last bar is module 94: 53 + 11 + 94 = 158pt.
        assert!(symbol.is_dark(94));
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 158.0000 20.0000 1.0000 72.0000 re f Q"),
            "end bar at 158pt: {ops}"
        );
    }

    #[test]
    fn ean8_and_upca_share_the_ean_geometry() {
        let cases = [
            ("ean8", "12345670", crate::xfa_ean::encode_ean8("12345670")),
            (
                "upcA",
                "123456789012",
                crate::xfa_ean::encode_upca("123456789012"),
            ),
        ];
        for (kind, value, symbol) in cases {
            let symbol = symbol.expect("encode");
            let (ops, warning) = barcode_ops(&barcode_item(kind, value, 200.0));
            assert!(warning.is_none(), "{kind}: {warning:?}");
            let dark = (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count();
            assert_eq!(ops.matches(" re f Q").count(), dark, "{kind}");
        }
    }

    #[test]
    fn ean13_pads_short_values_and_rejects_non_digits() {
        let (ops, warning) = barcode_ops(&barcode_item("ean13", "123", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        let symbol = crate::xfa_ean::encode("123").expect("encode");
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);

        let (ops, warning) = barcode_ops(&barcode_item("ean13", "12a", 200.0));
        assert!(ops.is_empty());
        let warning = warning.expect("non-digit");
        assert!(warning.contains("not an ASCII digit"), "{warning}");
        assert!(warning.contains("no symbol painted"), "{warning}");

        let (ops, warning) = barcode_ops(&barcode_item("ean13", "", 200.0));
        assert!(ops.is_empty());
        assert!(warning
            .expect("empty")
            .contains("EAN-13 barcode has no value"));
    }

    #[test]
    fn codabar_paints_bars_between_its_default_delimiters() {
        // A + "123" + B at ratio 2 is 51 modules; with two ten-module quiet
        // zones the 200pt field centres it with 64pt of padding.
        let symbol = crate::xfa_codabar::encode("123").expect("encode");
        assert_eq!(symbol.width(), 51);
        let (ops, warning) = barcode_ops(&barcode_item("codabar", "123", 200.0));
        assert!(warning.is_none(), "{warning:?}");
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 84.0000 20.0000 1.0000 72.0000 re f Q"),
            "start bar at 84pt: {ops}"
        );
        // The end delimiter's last bar is module 50: 74 + 10 + 50 = 134pt.
        assert!(symbol.is_dark(50));
        assert!(
            ops.contains("q 0.0000 0.0000 0.0000 rg 134.0000 20.0000 1.0000 72.0000 re f Q"),
            "end bar at 134pt: {ops}"
        );
    }

    #[test]
    fn codabar_uses_start_and_end_char_attributes() {
        let mut widget = barcode_item("codabar", "987", 200.0);
        {
            let barcode = widget.barcode.as_mut().expect("spec");
            barcode.start_char = Some('N');
            barcode.end_char = Some('*');
        }
        let (ops, warning) = barcode_ops(&widget);
        assert!(warning.is_none(), "{warning:?}");
        let symbol = crate::xfa_codabar::encode_with("987", 'B', 'C', 2).expect("encode");
        let dark = (0..symbol.width())
            .filter(|index| symbol.is_dark(*index))
            .count();
        assert_eq!(ops.matches(" re f Q").count(), dark);

        // An unknown delimiter falls back to the default instead of failing.
        widget.barcode.as_mut().expect("spec").start_char = Some('V');
        let (ops, warning) = barcode_ops(&widget);
        assert!(warning.is_none(), "{warning:?}");
        assert!(!ops.is_empty(), "the default delimiter still paints");
    }

    #[test]
    fn codabar_rejects_bad_values_with_a_warning() {
        let (ops, warning) = barcode_ops(&barcode_item("codabar", "", 200.0));
        assert!(ops.is_empty());
        assert!(warning
            .expect("empty")
            .contains("Codabar barcode has no value"));

        let (ops, warning) = barcode_ops(&barcode_item("codabar", "12A", 200.0));
        assert!(ops.is_empty());
        let warning = warning.expect("bad character");
        assert!(
            warning.contains("outside the Codabar alphabet"),
            "{warning}"
        );
    }

    #[test]
    fn undersized_code128_fields_warn_without_panicking() {
        // 100pt cannot hold 121 modules at a one-point module.
        let (ops, warning) = barcode_ops(&code128_item(100.0));
        assert!(ops.is_empty());
        assert!(
            warning.expect("too small").contains("no symbol painted"),
            "the field is reported"
        );

        // A field shorter than one point cannot hold a bar.
        let mut flat = code128_item(200.0);
        flat.rect.top = flat.rect.bottom + 0.5;
        let (ops, warning) = barcode_ops(&flat);
        assert!(ops.is_empty());
        assert!(
            warning
                .expect("too short")
                .contains("shorter than one point"),
            "the height is reported"
        );
    }
}
