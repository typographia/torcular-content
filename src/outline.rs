//! Document outlines (bookmarks), resolved to 1-based page numbers.

use indexmap::IndexMap;
use torcular_syntax::lopdf::{Destination, Outline};
use torcular_syntax::{Document, Object};

use crate::metadata::decode_pdf_string;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutlineItem {
    pub title: String,
    /// 1-based page number, when the destination resolves to a page in this
    /// document.  Remote/URI destinations leave this empty.
    pub page: Option<u32>,
    /// `/Count`: positive = open, negative = closed.
    pub count: Option<i32>,
    /// `/F`: bit 0 italic, bit 1 bold, bit 2 fixed-width.
    pub style: Option<u8>,
    /// `/C`: RGB colour in 0..=1.
    pub color: Option<[f32; 3]>,
    /// Action `/S` for a non-GoTo bookmark (URI, Launch, JavaScript, Named).
    pub action: Option<String>,
    pub children: Vec<OutlineItem>,
}

pub fn document_outlines(
    document: &Document,
) -> Result<Vec<OutlineItem>, torcular_syntax::lopdf::Error> {
    let mut destinations = IndexMap::new();
    let Some(outlines) = document.get_outlines(None, None, &mut destinations)? else {
        return Ok(Vec::new());
    };
    let pages = document.get_pages();
    let mut items = Vec::new();
    convert(&outlines, &pages, &mut items);
    Ok(items)
}

fn convert(
    outlines: &[Outline],
    pages: &std::collections::BTreeMap<u32, torcular_syntax::ObjectId>,
    items: &mut Vec<OutlineItem>,
) {
    for outline in outlines {
        match outline {
            Outline::Destination(destination) => {
                items.push(item_from_destination(destination, pages));
            }
            Outline::SubOutlines(children) => {
                let mut converted = Vec::new();
                convert(children, pages, &mut converted);
                if let Some(parent) = items.last_mut() {
                    parent.children.extend(converted);
                } else {
                    items.extend(converted);
                }
            }
        }
    }
}

fn item_from_destination(
    destination: &Destination,
    pages: &std::collections::BTreeMap<u32, torcular_syntax::ObjectId>,
) -> OutlineItem {
    let title = destination
        .title()
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let page = match destination.page().ok() {
        Some(Object::Reference(id)) => pages
            .iter()
            .find(|(_, value)| *value == id)
            .map(|(number, _)| *number),
        Some(Object::Integer(number)) => u32::try_from(*number)
            .ok()
            .and_then(|number| number.checked_add(1))
            .filter(|page| *page as usize <= pages.len()),
        _ => None,
    };
    let count = destination
        .get(b"Count")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .and_then(|count| i32::try_from(count).ok());
    let style = destination
        .get(b"F")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .map(|flags| (flags & 0xff) as u8);
    let color = destination.get(b"C").ok().and_then(|object| {
        let array = object.as_array().ok()?;
        let mut rgb = [0.0f32; 3];
        for (slot, item) in rgb.iter_mut().zip(array.iter()) {
            *slot = item.as_float().ok()?;
        }
        (array.len() >= 3).then_some(rgb)
    });
    let action = destination
        .get(b"Action")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned());
    OutlineItem {
        title,
        page,
        count,
        style,
        color,
        action,
        children: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

    #[test]
    fn keeps_non_goto_actions_and_presentation_attributes() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let outlines_id = document.new_object_id();
        let first_id = document.new_object_id();
        document.objects.insert(
            first_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Web".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "A" => dictionary! {
                    "S" => "URI",
                    "URI" => Object::string_literal(b"https://example.com".to_vec()),
                },
                "F" => 2,
                "C" => vec![1.into(), 0.into(), 0.into()],
                "Count" => -1,
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => Object::Reference(first_id),
                "Last" => Object::Reference(first_id),
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "Outlines" => Object::Reference(outlines_id),
        });
        document.trailer.set("Root", catalog_id);

        let items = document_outlines(&document).expect("outlines");
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.title, "Web");
        assert_eq!(item.action.as_deref(), Some("URI"));
        assert_eq!(item.page, None);
        assert_eq!(item.style, Some(2));
        assert_eq!(item.color, Some([1.0, 0.0, 0.0]));
        assert_eq!(item.count, Some(-1));
    }

    #[test]
    fn reads_a_simple_outline_tree() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let outlines_id = document.new_object_id();
        let second_id = document.new_object_id();
        let first_id = document.new_object_id();
        document.objects.insert(
            first_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Chapter".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Next" => Object::Reference(second_id),
                "Dest" => vec![
                    Object::Reference(page_id),
                    Object::Name(b"Fit".to_vec().into()),
                ],
            }),
        );
        document.objects.insert(
            second_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Second".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Dest" => vec![
                    Object::Reference(page_id),
                    Object::Name(b"Fit".to_vec().into()),
                ],
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => Object::Reference(first_id),
                "Last" => Object::Reference(second_id),
                "Count" => 2,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "Outlines" => Object::Reference(outlines_id),
        });
        document.trailer.set("Root", catalog_id);

        let items = document_outlines(&document).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Chapter");
        assert_eq!(items[0].page, Some(1));
        assert_eq!(items[1].title, "Second");
    }

    #[test]
    fn resolves_a_named_outline_destination() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let outlines_id = document.new_object_id();
        let first_id = document.new_object_id();
        document.objects.insert(
            first_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Chapter".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Dest" => Object::string_literal(b"chapter".to_vec()),
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => Object::Reference(first_id),
                "Last" => Object::Reference(first_id),
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "Outlines" => Object::Reference(outlines_id),
            "Names" => dictionary! {
                "Dests" => dictionary! {
                    "Names" => vec![
                        Object::string_literal(b"chapter".to_vec()),
                        Object::Array(vec![
                            Object::Reference(page_id),
                            Object::Name(b"Fit".to_vec().into()),
                        ]),
                    ],
                },
            },
        });
        document.trailer.set("Root", catalog_id);

        let items = document_outlines(&document).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Chapter");
        assert_eq!(items[0].page, Some(1));
    }

    #[test]
    fn cyclic_next_chain_terminates() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let outlines_id = document.new_object_id();
        let second_id = document.new_object_id();
        let first_id = document.new_object_id();
        document.objects.insert(
            first_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Chapter".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Next" => Object::Reference(second_id),
                "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec().into())],
            }),
        );
        document.objects.insert(
            second_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Second".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Next" => Object::Reference(first_id),
                "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec().into())],
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => Object::Reference(first_id),
                "Last" => Object::Reference(second_id),
                "Count" => 2,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "Outlines" => Object::Reference(outlines_id),
        });
        document.trailer.set("Root", catalog_id);

        let items = document_outlines(&document).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].title, "Second");
    }
}
