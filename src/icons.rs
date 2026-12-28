//! Document-level named icons.
//!
//! Acrobat's named-icon tree has no public PDF layout.  Torcular stores it
//! under the private catalog name-tree category `/Names /TorcularIcons`; each
//! entry is a Form XObject stream (the same appearance shape used by button
//! `/MK` icons) carrying a `/TorcularIcon` dictionary with `/Format`,
//! `/Width` and `/Height`.  Other readers ignore the private `Names` key.
//!
//! This module is the read side: names and metadata for the JavaScript
//! context (`doc.icons` / `doc.getIcon`) and for writer roundtrip tests.

use torcular_syntax::{Dictionary, Document, Object};

use crate::metadata::decode_pdf_string;

/// One named icon stored in the document catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentIcon {
    pub name: String,
    /// Source format hint stored in `/TorcularIcon /Format` when present.
    pub format: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Lists the document-level named icons in name-tree order.
pub fn document_icons(document: &Document) -> Vec<DocumentIcon> {
    let mut icons = Vec::new();
    let Some(root) = icons_root(document) else {
        return icons;
    };
    collect(document, root, &mut icons, 0);
    icons
}

fn icons_root(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    let names = match catalog.get_opt(b"Names")? {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    match names.get_opt(b"TorcularIcons")? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn collect(
    document: &Document,
    node: &Dictionary,
    icons: &mut Vec<DocumentIcon>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(names) = node.get(b"Names").and_then(Object::as_array) {
        let mut iter = names.iter();
        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
            let name = match key {
                Object::String(bytes, _) => decode_pdf_string(bytes),
                Object::Name(bytes) => decode_name(bytes),
                _ => continue,
            };
            let (format, width, height) = icon_metadata(document, value).unwrap_or_default();
            icons.push(DocumentIcon {
                name,
                format,
                width,
                height,
            });
        }
    }
    if let Ok(kids) = node.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            let dict = match kid {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                collect(document, dict, icons, depth + 1);
            }
        }
    }
}

fn icon_metadata(
    document: &Document,
    value: &Object,
) -> Option<(String, Option<u32>, Option<u32>)> {
    let (_, resolved) = document.dereference(value).ok()?;
    let dict = match resolved {
        Object::Stream(stream) => &stream.dict,
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    let meta = dict
        .get_deref(b"TorcularIcon", document)
        .ok()
        .and_then(|object| object.as_dict().ok());
    let format = meta
        .and_then(|meta| {
            meta.get_deref(b"Format", document)
                .ok()
                .and_then(|object| match object {
                    Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
                    Object::Name(bytes) => Some(decode_name(bytes)),
                    _ => None,
                })
        })
        .unwrap_or_default();
    let number = |key: &[u8]| -> Option<u32> {
        meta?
            .get_deref(key, document)
            .ok()
            .and_then(|object| {
                let value = object
                    .as_i64()
                    .ok()
                    .map(|value| value as f64)
                    .or_else(|| object.as_float().ok().map(f64::from))?;
                (value.is_finite() && value > 0.0).then_some(value.round() as u32)
            })
    };
    let mut width = number(b"Width");
    let mut height = number(b"Height");
    if width.is_none() || height.is_none() {
        if let Ok(Object::Array(bbox)) = dict.get_deref(b"BBox", document) {
            if bbox.len() >= 4 {
                let values = bbox
                    .iter()
                    .take(4)
                    .map(|value| {
                        document
                            .dereference(value)
                            .ok()
                            .and_then(|(_, object)| {
                                object
                                    .as_float()
                                    .ok()
                                    .map(f64::from)
                                    .or_else(|| object.as_i64().ok().map(|v| v as f64))
                            })
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(values) = values {
                    let w = (values[2] - values[0]).abs();
                    let h = (values[3] - values[1]).abs();
                    if width.is_none() && w > 0.0 {
                        width = Some(w.round() as u32);
                    }
                    if height.is_none() && h > 0.0 {
                        height = Some(h.round() as u32);
                    }
                }
            }
        }
    }
    Some((format, width, height))
}

fn decode_name(name: &[u8]) -> String {
    let mut decoded = Vec::with_capacity(name.len());
    let mut index = 0;
    while index < name.len() {
        if name[index] == b'#' && index + 2 < name.len() {
            let hex = &name[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(name[index]);
        index += 1;
    }
    decode_pdf_string(&decoded)
}
