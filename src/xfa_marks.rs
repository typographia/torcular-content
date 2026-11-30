//! Shared XFA mark string builders.
//!
//! The painter (this crate) and the multi-page writer (torcular-write) must
//! emit byte-identical fill/stroke/band operators for an XfaItem border, so
//! the strings live here and both callers use one copy.

use torcular_xfa::layout::{XfaBox, XfaEdgeStyle, XfaItem};

/// True for the UI marks the painter handles with a dedicated path and the
/// slice-1 writer must skip (check marks, combo arrows, round frames, choice
/// highlights).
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
