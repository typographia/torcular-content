//! Link annotations: page rectangles and their destinations/actions.

use torcular_layout::Rect;
use torcular_syntax::{Document, Object};

use crate::metadata::decode_pdf_string;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// An internal page destination, 1-based.
    Page(u32),
    /// A URI action.
    Uri(String),
    /// A named destination that was not resolved.
    Named(String),
    /// A remote file destination or launch action.
    Remote {
        file: Option<String>,
        page: Option<u32>,
    },
    /// A link with no usable action/destination.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// 1-based page containing the annotation.
    pub page: u32,
    /// Annotation rectangle in PDF user space, micro-points.
    pub rect: Rect,
    pub target: LinkTarget,
}

pub fn document_links(document: &Document) -> Vec<Link> {
    let pages = document.get_pages();
    let page_by_id = pages
        .iter()
        .map(|(number, id)| (*id, *number))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut links = Vec::new();
    for (page, page_id) in &pages {
        let Ok(page_dict) = document.get_dictionary(*page_id) else {
            continue;
        };
        let Ok(annots) = page_dict
            .get_deref(b"Annots", document)
            .and_then(Object::as_array)
        else {
            continue;
        };
        for annot in annots {
            let dict = match annot {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(dict) = dict else {
                continue;
            };
            if dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Link") {
                continue;
            }
            let rect = dict
                .get(b"Rect")
                .ok()
                .and_then(|object| object.as_array().ok())
                .and_then(|array| rect_from_array(array))
                .unwrap_or_default();
            let target = link_target(document, dict, &page_by_id);
            links.push(Link {
                page: *page,
                rect,
                target,
            });
        }
    }
    links
}

fn rect_from_array(array: &[Object]) -> Option<Rect> {
    if array.len() < 4 {
        return None;
    }
    let mut values = [0i64; 4];
    for (slot, object) in values.iter_mut().zip(array.iter()) {
        *slot = (f64::from(object.as_float().ok()?) * 1_000_000.0).round() as i64;
    }
    Some(Rect::new(
        values[0].min(values[2]),
        values[1].min(values[3]),
        values[0].max(values[2]),
        values[1].max(values[3]),
    ))
}

fn link_target(
    document: &Document,
    dict: &torcular_syntax::Dictionary,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> LinkTarget {
    if let Ok(action) = dict.get_deref(b"A", document).and_then(Object::as_dict) {
        let kind = action.get(b"S").and_then(Object::as_name).ok();
        match kind {
            Some(b"URI") => {
                if let Ok(uri) = action.get(b"URI").and_then(Object::as_str) {
                    return LinkTarget::Uri(decode_pdf_string(uri));
                }
            }
            Some(b"GoTo") => {
                if let Ok(dest) = action.get_deref(b"D", document) {
                    return destination_target(document, dest, page_by_id);
                }
            }
            Some(b"GoToR") | Some(b"Launch") => {
                let file = action.get(b"F").ok().and_then(|object| {
                    object.as_str().ok().map(decode_pdf_string).or_else(|| {
                        object.as_dict().ok().and_then(|dict| {
                            dict.get(b"UF")
                                .or_else(|_| dict.get(b"F"))
                                .ok()
                                .and_then(|object| object.as_str().ok())
                                .map(decode_pdf_string)
                        })
                    })
                });
                let page = action
                    .get_deref(b"D", document)
                    .ok()
                    .and_then(|dest| page_from_destination(document, dest, page_by_id));
                return LinkTarget::Remote { file, page };
            }
            _ => {}
        }
    }
    if let Ok(dest) = dict.get_deref(b"Dest", document) {
        return destination_target(document, dest, page_by_id);
    }
    LinkTarget::None
}

fn destination_target(
    document: &Document,
    destination: &Object,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> LinkTarget {
    if let Some(page) = page_from_destination(document, destination, page_by_id) {
        return LinkTarget::Page(page);
    }
    match destination {
        Object::String(name, _) | Object::Name(name) => LinkTarget::Named(decode_pdf_string(name)),
        _ => LinkTarget::None,
    }
}

fn page_from_destination(
    document: &Document,
    destination: &Object,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> Option<u32> {
    let destination = match destination {
        Object::Reference(id) => document.get_object(*id).ok()?,
        other => other,
    };
    let array = destination.as_array().ok()?;
    match array.first()? {
        Object::Reference(id) => page_by_id.get(id).copied(),
        Object::Integer(number) => {
            // Integer destinations are zero-based (pdfium cpdf_dest.cpp:42-77;
            // pdf.js pdf_link_service.js:175-176).
            let page = u32::try_from(*number).ok()?.checked_add(1)?;
            (page as usize <= page_by_id.len()).then_some(page)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

    #[test]
    fn reads_uri_and_internal_links() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let uri_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 20.into(), 110.into(), 40.into()],
            "A" => dictionary! {
                "S" => "URI",
                "URI" => Object::string_literal(b"https://example.com".to_vec()),
            },
        });
        let goto_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 50.into(), 110.into(), 70.into()],
            "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec())],
        });
        let indexed_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 80.into(), 110.into(), 100.into()],
            // Integer destinations are 0-based.
            "Dest" => vec![0.into(), Object::Name(b"Fit".to_vec())],
        });
        let page_dict = document.get_dictionary_mut(page_id).unwrap();
        page_dict.set(
            "Annots",
            vec![
                Object::Reference(uri_link),
                Object::Reference(goto_link),
                Object::Reference(indexed_link),
            ],
        );
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);

        let links = document_links(&document);
        assert_eq!(links.len(), 3);
        assert_eq!(
            links[0].target,
            LinkTarget::Uri("https://example.com".to_string())
        );
        assert_eq!(links[1].target, LinkTarget::Page(1));
        assert_eq!(links[2].target, LinkTarget::Page(1));
    }
}
