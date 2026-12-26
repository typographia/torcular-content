//! ExtGState parsing for the VM resource maps.

use super::*;

/// Parses an ExtGState object.
pub fn parse_ext_gstate(document: &Document, object: &Object) -> ExtGState {
    let mut state = ExtGState::default();
    let Ok(dict) = deref(document, object).as_dict() else {
        return state;
    };
    let float = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|value| value.as_float().ok())
    };
    let boolean = |key: &[u8]| {
        dict.get_deref(key, document)
            .ok()
            .and_then(|value| value.as_bool().ok())
    };
    state.line_width = float(b"LW");
    state.line_cap = float(b"LC");
    state.line_join = float(b"LJ");
    state.miter_limit = float(b"ML");
    state.fill_alpha = float(b"ca");
    state.stroke_alpha = float(b"CA");
    state.render_intent = dict
        .get_deref(b"RI", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .and_then(crate::interp::render_intent_index);
    let black_point_name = dict
        .get_deref(b"UseBlackPtComp", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .and_then(|name| match name {
            b"ON" => Some(Some(true)),
            b"OFF" => Some(Some(false)),
            b"Default" => Some(None),
            _ => None,
        });
    state.black_point = black_point_name.or_else(|| {
        dict.get_deref(b"UseBlackPointCompensation", document)
            .ok()
            .and_then(|value| value.as_bool().ok())
            .map(Some)
    });
    // OP covers stroking and op covers non-stroking; the VM has one overprint
    // flag, so either being true wins.  A false OP must not mask a true op.
    state.overprint = match (boolean(b"OP"), boolean(b"op")) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    };
    state.soft_mask_specified = dict.get_opt(b"SMask").is_some();
    state.unsupported_soft_mask = match dict.get_deref(b"SMask", document) {
        Ok(Object::Name(name)) => name.as_slice() != b"None",
        Ok(_) => true,
        Err(_) => false,
    };
    if let Ok(value) = dict.get_deref(b"BM", document) {
        match value {
            Object::Name(name) => state.blend_mode = Some(name.as_slice().to_vec()),
            Object::Array(items) => {
                state.blend_mode = items.first().and_then(name_bytes);
            }
            _ => {}
        }
    }
    if let Ok(value) = dict.get_deref(b"D", document) {
        if let Ok(items) = value.as_array() {
            if let Some(Object::Array(dashes)) = items.first() {
                let values = dashes
                    .iter()
                    .filter_map(|item| number("D", item).ok())
                    .map(|value| value.max(0.0))
                    .collect();
                let phase = items
                    .get(1)
                    .and_then(|item| number("D", item).ok())
                    .unwrap_or(0.0);
                state.dash = Some((values, phase));
            }
        }
    }
    state
}
