//! Field support helpers: choice indices, widget predicates and style colours.

use std::collections::BTreeMap;

use torcular_syntax::{Dictionary, Document, Object, ObjectId};

/// Page lookup for widgets: page object ids and annotation object ids.
#[derive(Default)]
pub(crate) struct FormPages {
    by_id: BTreeMap<ObjectId, u32>,
    annots: BTreeMap<ObjectId, u32>,
}

impl FormPages {
    pub(crate) fn collect(document: &Document) -> Self {
        let mut pages = Self::default();
        for (number, id) in document.get_pages() {
            pages.by_id.insert(id, number);
            let Ok(page) = document.get_dictionary(id) else {
                continue;
            };
            let Ok(annots) = page
                .get_deref(b"Annots", document)
                .and_then(Object::as_array)
            else {
                continue;
            };
            for annot in annots {
                if let Object::Reference(id) = annot {
                    pages.annots.entry(*id).or_insert(number);
                }
            }
        }
        pages
    }

    pub(crate) fn widget_page(&self, dict: &Dictionary, id: Option<ObjectId>) -> Option<u32> {
        if let Ok(Object::Reference(page)) = dict.get(b"P") {
            if let Some(number) = self.by_id.get(page) {
                return Some(*number);
            }
        }
        id.and_then(|id| self.annots.get(&id).copied())
    }
}

pub(crate) fn string_value(object: Option<&Object>) -> Option<String> {
    match object? {
        Object::String(bytes, _) => Some(torcular_content_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        _ => None,
    }
}

fn torcular_content_string(bytes: &[u8]) -> String {
    crate::metadata::decode_pdf_string(bytes)
}

pub(crate) fn is_widget_object(document: &Document, object: &Object) -> bool {
    let dict = match object {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    };
    dict.and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
        .map(|name| name == b"Widget")
        .unwrap_or(false)
}

/// Valid `/I` entries: a number or an array of numbers inside `/Opt`.
pub(crate) fn selected_indices(
    document: &Document,
    dict: &Dictionary,
    option_count: usize,
) -> Vec<usize> {
    let Some(object) = dict.get_deref(b"I", document).ok() else {
        return Vec::new();
    };
    let raw: Vec<i64> = match object {
        Object::Array(values) => values
            .iter()
            .filter_map(|value| value.as_i64().ok())
            .collect(),
        other => other.as_i64().ok().into_iter().collect(),
    };
    raw.into_iter()
        .filter(|index| *index >= 0 && (*index as usize) < option_count)
        .map(|index| index as usize)
        .collect()
}

fn normalize_colour(values: &[f32]) -> Option<[f32; 3]> {
    if values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    match values.len() {
        1 => {
            let grey = values[0].clamp(0.0, 1.0);
            Some([grey, grey, grey])
        }
        3 => Some([
            values[0].clamp(0.0, 1.0),
            values[1].clamp(0.0, 1.0),
            values[2].clamp(0.0, 1.0),
        ]),
        4 => {
            let c = values[0].clamp(0.0, 1.0);
            let m = values[1].clamp(0.0, 1.0);
            let y = values[2].clamp(0.0, 1.0);
            let k = values[3].clamp(0.0, 1.0);
            Some([(1.0 - c) * (1.0 - k), (1.0 - m) * (1.0 - k), (1.0 - y) * (1.0 - k)])
        }
        _ => None,
    }
}

/// Text colour operands from a `/DA` string (`g`, `rg`, `k`).
pub(crate) fn default_appearance_colour(da: &str) -> Option<[f32; 3]> {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    let number = |index: usize| tokens.get(index).and_then(|token| token.parse::<f32>().ok());
    let mut colour = None;
    for index in 0..tokens.len() {
        match tokens[index] {
            "g" if index >= 1 => {
                colour = number(index - 1).and_then(|grey| normalize_colour(&[grey]));
            }
            "rg" if index >= 3 => {
                colour = Some([number(index - 3)?, number(index - 2)?, number(index - 1)?])
                    .and_then(|values| normalize_colour(&values));
            }
            "k" if index >= 4 => {
                colour = Some([
                    number(index - 4)?,
                    number(index - 3)?,
                    number(index - 2)?,
                    number(index - 1)?,
                ])
                .and_then(|values| normalize_colour(&values));
            }
            _ => {}
        }
    }
    colour
}

fn mk_colour(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<[f32; 3]> {
    let mk = dict.get_deref(b"MK", document).ok()?.as_dict().ok()?;
    let array = mk.get_deref(key, document).ok()?.as_array().ok()?;
    let values: Vec<f32> = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect();
    normalize_colour(&values)
}

/// `(text, fill, border)` colours for one field/widget pair.
pub(crate) fn field_colours(
    document: &Document,
    dict: &Dictionary,
    widget: Option<&Dictionary>,
    default_appearance: Option<&str>,
) -> (Option<[f32; 3]>, Option<[f32; 3]>, Option<[f32; 3]>) {
    let text = default_appearance.and_then(default_appearance_colour);
    let fill = mk_colour(document, dict, b"BG")
        .or_else(|| widget.and_then(|widget| mk_colour(document, widget, b"BG")));
    let border = mk_colour(document, dict, b"BC")
        .or_else(|| widget.and_then(|widget| mk_colour(document, widget, b"BC")));
    (text, fill, border)
}

/// Normalized `/MK /R` widget rotation (0, 90, 180, 270).
pub(crate) fn widget_rotation(document: &Document, widget: &Dictionary) -> Option<i64> {
    let mk = widget.get_deref(b"MK", document).ok()?.as_dict().ok()?;
    let rotation = mk.get_deref(b"R", document).ok()?.as_i64().ok()?;
    if rotation % 90 != 0 {
        return None;
    }
    Some(((rotation % 360) + 360) % 360)
}

/// Normal, rollover and down button captions from `/MK /CA`, `/RC`, `/AC`.
pub(crate) fn widget_captions(
    document: &Document,
    widget: &Dictionary,
) -> (Option<String>, Option<String>, Option<String>) {
    let mk = widget
        .get_deref(b"MK", document)
        .ok()
        .and_then(|object| object.as_dict().ok());
    let text = |key: &[u8]| -> Option<String> {
        let mk = mk?;
        let object = mk.get_deref(key, document).ok()?;
        let value = match object {
            Object::String(bytes, _) => crate::metadata::decode_pdf_string(bytes),
            Object::Name(name) => String::from_utf8_lossy(name).into_owned(),
            _ => return None,
        };
        (!value.is_empty()).then_some(value)
    };
    (text(b"CA"), text(b"RC"), text(b"AC"))
}

/// Normal, rollover and down button icon names from `/MK /I`, `/RI`, `/IX`.
pub(crate) fn widget_icons(
    document: &Document,
    widget: &Dictionary,
) -> (Option<String>, Option<String>, Option<String>) {
    let mk = widget
        .get_deref(b"MK", document)
        .ok()
        .and_then(|object| object.as_dict().ok());
    let text = |key: &[u8]| -> Option<String> {
        let mk = mk?;
        let object = mk.get_deref(key, document).ok()?;
        let value = match object {
            Object::String(bytes, _) => crate::metadata::decode_pdf_string(bytes),
            Object::Name(name) => String::from_utf8_lossy(name).into_owned(),
            _ => return None,
        };
        (!value.is_empty()).then_some(value)
    };
    (text(b"I"), text(b"RI"), text(b"IX"))
}

/// `(text, fill, border)` colours on one widget dictionary.
pub(crate) fn widget_colours(
    document: &Document,
    widget: &Dictionary,
) -> (Option<[f32; 3]>, Option<[f32; 3]>, Option<[f32; 3]>) {
    (
        mk_colour(document, widget, b"C"),
        mk_colour(document, widget, b"BG"),
        mk_colour(document, widget, b"BC"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_appearance_colours_cover_gray_rgb_and_cmyk() {
        assert_eq!(default_appearance_colour("/F1 9 Tf 0.5 g"), Some([0.5, 0.5, 0.5]));
        assert_eq!(
            default_appearance_colour("/F1 9 Tf 1 0 0 rg"),
            Some([1.0, 0.0, 0.0])
        );
        assert_eq!(
            default_appearance_colour("0 1 1 0 k"),
            Some([1.0, 0.0, 0.0])
        );
        assert_eq!(default_appearance_colour("/F1 9 Tf"), None);
    }
}
