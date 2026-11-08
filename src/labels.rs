//! Page labels (`/PageLabels` number tree).

use std::collections::BTreeMap;

use torcular_syntax::{Dictionary, Document, Object};

use crate::metadata::decode_pdf_string;

/// One page's display label.  `page` is 1-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageLabel {
    pub page: u32,
    pub label: String,
}

pub fn document_page_labels(document: &Document) -> Vec<PageLabel> {
    let page_count = document.get_pages().len() as u32;
    let mut entries = BTreeMap::new();
    if let Some(root) = page_labels_root(document) {
        collect_entries(document, root, &mut entries, 0);
    }
    let mut labels = Vec::with_capacity(page_count as usize);
    for page in 0..page_count {
        let entry = entries.range(..=page).next_back();
        let label = match entry {
            Some((start, dict)) => format_label(*start, page, dict),
            None => (page + 1).to_string(),
        };
        labels.push(PageLabel {
            page: page + 1,
            label,
        });
    }
    labels
}

fn page_labels_root(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get(b"PageLabels").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn collect_entries(
    document: &Document,
    node: &Dictionary,
    entries: &mut BTreeMap<u32, Dictionary>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(items) = node.get(b"Nums").and_then(Object::as_array) {
        let mut iter = items.iter();
        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
            let Ok(page) = key.as_i64() else {
                continue;
            };
            let Ok(page) = u32::try_from(page) else {
                continue;
            };
            let dict = match value {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                entries.insert(page, dict.clone());
            }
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
                collect_entries(document, dict, entries, depth + 1);
            }
        }
    }
}

fn format_label(entry_page: u32, page: u32, dict: &Dictionary) -> String {
    let prefix = dict
        .get(b"P")
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let style = dict.get(b"S").ok().and_then(|object| object.as_name().ok());
    let start = dict
        .get(b"St")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(1)
        .max(0) as u32;
    let number = start.saturating_add(page.saturating_sub(entry_page));
    let suffix = match style {
        Some(b"D") | None => number.to_string(),
        Some(b"R") => roman(number, true),
        Some(b"r") => roman(number, false),
        Some(b"A") => alpha(number, true),
        Some(b"a") => alpha(number, false),
        // pdfium leaves the number empty for an unknown /S (pdf.js rejects
        // the whole label list).
        Some(_) => String::new(),
    };
    // A label dictionary without /S contains only its prefix.
    if style.is_none() && !dict.has(b"S") {
        prefix
    } else {
        format!("{prefix}{suffix}")
    }
}

fn roman(mut number: u32, upper: bool) -> String {
    const VALUES: &[(u32, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut result = String::new();
    for (value, text) in VALUES {
        while number >= *value {
            result.push_str(text);
            number -= *value;
        }
    }
    if upper {
        result
    } else {
        result.to_ascii_lowercase()
    }
}

fn alpha(number: u32, upper: bool) -> String {
    // pdf.js repeats the same letter per 26-block: 1..26 = A..Z,
    // 27 = AA, 28 = BB (catalog.js:904-916).
    let index = number.max(1) - 1;
    let letter = char::from(b'A' + (index % 26) as u8);
    let repeated = letter.to_string().repeat((index / 26 + 1) as usize);
    if upper {
        repeated
    } else {
        repeated.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

    #[test]
    fn alpha_labels_repeat_per_26_block_and_unknown_styles_are_empty() {
        assert_eq!(alpha(1, true), "A");
        assert_eq!(alpha(26, true), "Z");
        assert_eq!(alpha(27, false), "aa");
        assert_eq!(alpha(28, true), "BB");
        assert_eq!(alpha(53, true), "AAA");
        let unknown = dictionary! { "S" => "X" };
        assert_eq!(format_label(0, 0, &unknown), "");
    }

    #[test]
    fn formats_decimal_roman_and_prefixed_labels() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let mut kids = Vec::new();
        for _ in 0..5 {
            let page = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
            });
            kids.push(Object::Reference(page));
        }
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => 5,
            }),
        );
        let labels_id = document.add_object(dictionary! {
            "Nums" => vec![
                Object::Integer(0),
                Object::Dictionary(dictionary! {
                    "S" => "r",
                    "St" => 1,
                }),
                Object::Integer(3),
                Object::Dictionary(dictionary! {
                    "S" => "D",
                    "St" => 1,
                    "P" => Object::string_literal(b"A-".to_vec()),
                }),
            ],
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "PageLabels" => Object::Reference(labels_id),
        });
        document.trailer.set("Root", catalog_id);

        let labels = document_page_labels(&document);
        let values = labels
            .iter()
            .map(|label| label.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(values, ["i", "ii", "iii", "A-1", "A-2"]);
    }

    #[test]
    fn defaults_to_decimal_page_numbers() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        assert_eq!(document_page_labels(&document)[0].label, "1");
    }
}
