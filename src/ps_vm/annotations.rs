//! Annotation appearance and visibility helpers shared by the PDF lowering.

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

pub(crate) fn find_font_dict<'a>(
    document: &'a Document,
    dicts: &[&'a Dictionary],
    name: &[u8],
) -> Option<&'a Dictionary> {
    for dict in dicts {
        let Ok(fonts_object) = dict.get_deref(b"Font", document) else {
            continue;
        };
        let Ok(fonts) = fonts_object.as_dict() else {
            continue;
        };
        let Some(entry) = fonts.get_opt(name) else {
            continue;
        };
        if let Ok(dict) = document
            .dereference(entry)
            .map(|(_, object)| object)
            .unwrap_or(entry)
            .as_dict()
        {
            return Some(dict);
        }
    }
    None
}

pub(crate) fn annotation_acroform(document: &Document) -> Option<Dictionary> {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", document).ok())
        .and_then(|object| object.as_dict().ok().cloned())
}

pub(crate) fn annotation_need_appearances(document: &Document) -> bool {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", document).ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|acroform| acroform.get_opt(b"NeedAppearances"))
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false)
}

pub(crate) fn annotation_rect(
    document: &Document,
    annotation: &Dictionary,
) -> Option<torcular_layout::Rect> {
    let array = annotation
        .get_deref(b"Rect", document)
        .ok()?
        .as_array()
        .ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return None;
    }
    let left = f64::from(values[0].min(values[2]));
    let bottom = f64::from(values[1].min(values[3]));
    let right = f64::from(values[0].max(values[2]));
    let top = f64::from(values[1].max(values[3]));
    Some(torcular_layout::Rect::new(
        crate::to_micro(left),
        crate::to_micro(bottom),
        crate::to_micro(right),
        crate::to_micro(top),
    ))
}

pub(crate) fn annotation_bbox(document: &Document, stream: &Stream) -> Option<[f32; 4]> {
    let values = stream
        .dict
        .get_deref(b"BBox", document)
        .ok()?
        .as_array()
        .ok()?;
    if values.len() != 4 {
        return None;
    }
    let mut bbox = [0.0f32; 4];
    for (slot, value) in bbox.iter_mut().zip(values.iter()) {
        *slot = document
            .dereference(value)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?;
    }
    Some(bbox)
}

pub(crate) fn annotation_stream_matrix(document: &Document, stream: &Stream) -> Option<[f32; 6]> {
    let values = stream
        .dict
        .get_deref(b"Matrix", document)
        .ok()?
        .as_array()
        .ok()?;
    if values.len() != 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (slot, value) in matrix.iter_mut().zip(values.iter()) {
        *slot = document
            .dereference(value)
            .ok()
            .and_then(|(_, value)| value.as_float().ok())?;
    }
    Some(matrix)
}

pub(crate) fn page_rotation(document: &Document, page_id: ObjectId) -> i32 {
    let mut current = Some(page_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 64 {
            break;
        }
        depth += 1;
        let Ok(page) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(rotate) = page.get_deref(b"Rotate", document) {
            if let Ok(value) = rotate.as_i64() {
                let normalized = value.rem_euclid(360);
                return if normalized % 90 == 0 {
                    normalized as i32
                } else {
                    0
                };
            }
        }
        current = page
            .get_opt(b"Parent")
            .and_then(|object| object.as_reference().ok());
    }
    0
}

pub(crate) fn transform_annotation_bbox(
    bbox: torcular_layout::Rect,
    matrix: crate::Matrix,
) -> torcular_layout::Rect {
    let corners = [
        matrix.apply(torcular_layout::Point::new(bbox.left, bbox.bottom)),
        matrix.apply(torcular_layout::Point::new(bbox.left, bbox.top)),
        matrix.apply(torcular_layout::Point::new(bbox.right, bbox.bottom)),
        matrix.apply(torcular_layout::Point::new(bbox.right, bbox.top)),
    ];
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for (x, y) in corners {
        left = left.min(x);
        bottom = bottom.min(y);
        right = right.max(x);
        top = top.max(y);
    }
    torcular_layout::Rect::new(
        crate::round_to_i64(left),
        crate::round_to_i64(bottom),
        crate::round_to_i64(right),
        crate::round_to_i64(top),
    )
}

fn annotation_field_type<'a>(
    document: &'a Document,
    annotation: &'a Dictionary,
) -> Option<&'a [u8]> {
    let mut current = Some(annotation);
    for _ in 0..32 {
        let dict = current?;
        if let Some(name) = dict.get_opt(b"FT").and_then(|object| object.as_name().ok()) {
            return Some(name);
        }
        current = dict
            .get_deref(b"Parent", document)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
}

pub(crate) fn annotation_has_generated_widget(
    document: &Document,
    annotation: &Dictionary,
) -> bool {
    annotation_field_type(document, annotation).is_some_and(|field_type| {
        field_type == b"Tx" || field_type == b"Btn" || field_type == b"Ch"
    })
}

pub(crate) fn annotation_needs_generated_appearance(
    document: &Document,
    annotation: &Dictionary,
) -> bool {
    if annotation_has_generated_widget(document, annotation) {
        return true;
    }
    let subtype = annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok());
    subtype.is_some_and(|subtype| {
        subtype == b"Text"
            || subtype == b"FreeText"
            || subtype == b"Ink"
            || subtype == b"Redact"
            || subtype == b"Highlight"
            || subtype == b"Underline"
            || subtype == b"Squiggly"
            || subtype == b"StrikeOut"
            || subtype == b"Square"
            || subtype == b"Circle"
    })
}

fn annotation_appearance_state(document: &Document, annotation: &Dictionary) -> Option<Vec<u8>> {
    if let Some(name) = annotation
        .get_opt(b"AS")
        .and_then(|object| object.as_name().ok())
    {
        if !name.is_empty() {
            return Some(name.to_vec());
        }
    }
    let mut current = Some(annotation);
    for _ in 0..8 {
        let Some(dict) = current else {
            break;
        };
        match dict.get(b"V") {
            Ok(Object::Name(name)) if !name.is_empty() => return Some(name.to_vec()),
            Ok(Object::String(bytes, _)) if !bytes.is_empty() => return Some(bytes.to_vec()),
            _ => {}
        }
        current = dict
            .get_deref(b"Parent", document)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
}

fn annotation_deref_stream<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Stream> {
    match object {
        Object::Stream(stream) => Some(stream),
        Object::Reference(id) => document.get_object(*id).and_then(Object::as_stream).ok(),
        _ => None,
    }
}

pub(crate) fn annotation_normal_appearance_stream<'a>(
    document: &'a Document,
    annotation: &'a Dictionary,
) -> Option<&'a Stream> {
    let appearance = annotation.get_deref(b"AP", document).ok()?.as_dict().ok()?;
    let normal = appearance.get_deref(b"N", document).ok()?;
    match normal {
        Object::Dictionary(states) => match annotation_appearance_state(document, annotation) {
            Some(state) => states
                .get(state.as_slice())
                .ok()
                .and_then(|value| annotation_deref_stream(document, value)),
            None => states
                .get_opt(b"Off")
                .and_then(|value| annotation_deref_stream(document, value))
                .or_else(|| {
                    states
                        .iter()
                        .find_map(|(_, value)| annotation_deref_stream(document, value))
                }),
        },
        _ => annotation_deref_stream(document, normal),
    }
}

pub(crate) fn annotation_hidden_by_oc(
    document: &Document,
    annotation: &Dictionary,
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
) -> bool {
    let Some(object) = annotation.get_opt(b"OC") else {
        return false;
    };
    !annotation_oc_visible(document, object, states, hidden_names, 0)
}

fn annotation_oc_visible(
    document: &Document,
    object: &Object,
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
    level: usize,
) -> bool {
    if level > 32 {
        return true;
    }
    if let Object::Array(array) = object {
        return annotation_ve_visible(document, array, states, hidden_names, level + 1);
    }
    let id = object.as_reference().ok();
    let resolved = match object {
        Object::Reference(_) => document.dereference(object).ok().map(|(_, value)| value),
        other => Some(other),
    };
    let Some(resolved) = resolved else {
        return true;
    };
    let Ok(dict) = resolved.as_dict() else {
        return true;
    };
    let node_type = dict
        .get_opt(b"Type")
        .and_then(|object| object.as_name().ok());
    if node_type == Some(b"OCMD") {
        if let Some(expression) = dict
            .get_opt(b"VE")
            .and_then(|object| object.as_array().ok())
        {
            return annotation_ve_visible(document, expression, states, hidden_names, level + 1);
        }
        let policy = dict
            .get_opt(b"P")
            .and_then(|object| object.as_name().ok())
            .unwrap_or(b"AnyOn");
        let member_states = dict
            .get_opt(b"OCGs")
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|object| object.as_reference().ok())
                    .map(|member| states.get(&member).copied().unwrap_or(true))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if member_states.is_empty() {
            return true;
        }
        let any_on = member_states.iter().any(|on| *on);
        let all_on = member_states.iter().all(|on| *on);
        return match policy {
            b"AllOn" => all_on,
            b"AnyOff" => member_states.iter().any(|on| !*on),
            b"AllOff" => member_states.iter().all(|on| !*on),
            _ => any_on,
        };
    }
    if let Some(id) = id {
        if let Some(visible) = states.get(&id) {
            return *visible;
        }
    }
    if let Some(name) = dict
        .get_opt(b"Name")
        .and_then(|object| object.as_str().ok())
    {
        if hidden_names.contains(name) {
            return false;
        }
    }
    true
}

fn annotation_ve_visible(
    document: &Document,
    expression: &[Object],
    states: &BTreeMap<ObjectId, bool>,
    hidden_names: &std::collections::BTreeSet<Vec<u8>>,
    level: usize,
) -> bool {
    if level > 32 {
        return false;
    }
    let Some(operator) = expression.first().and_then(|object| object.as_name().ok()) else {
        return false;
    };
    if operator == b"Not" {
        return expression
            .get(1)
            .map(|item| !annotation_oc_visible(document, item, states, hidden_names, level + 1))
            .unwrap_or(false);
    }
    if operator != b"Or" && operator != b"And" {
        return false;
    }
    let mut value = None;
    for item in &expression[1..] {
        let visible = annotation_oc_visible(document, item, states, hidden_names, level + 1);
        value = Some(match value {
            None => visible,
            Some(current) if operator == b"Or" => current || visible,
            Some(current) => current && visible,
        });
    }
    value.unwrap_or(false)
}
