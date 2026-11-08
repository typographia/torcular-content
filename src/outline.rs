//! Document outlines (bookmarks), resolved to 1-based page numbers.

use indexmap::IndexMap;
use torcular_syntax::lopdf::{Destination, Outline};
use torcular_syntax::{Document, Object};

use crate::metadata::decode_pdf_string;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutlineItem {
    pub title: String,
    /// 1-based page number, when the destination resolves to a page in this
    /// document.  Remote/URI destinations leave this empty.
    pub page: Option<u32>,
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
    OutlineItem {
        title,
        page,
        children: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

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
                    Object::Name(b"Fit".to_vec()),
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
                    Object::Name(b"Fit".to_vec()),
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
                            Object::Name(b"Fit".to_vec()),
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
                "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec())],
            }),
        );
        document.objects.insert(
            second_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Second".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Next" => Object::Reference(first_id),
                "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec())],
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
