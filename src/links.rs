//! Link annotations: page rectangles and their destinations/actions.

use torcular_layout::Rect;
use torcular_syntax::{Document, Object};

use crate::metadata::decode_pdf_string;
use crate::to_micro;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// An internal page destination, 1-based.
    Page(u32),
    /// A URI action.
    Uri(String),
    /// A named destination that was not resolved.
    Named(String),
    /// A `/Named` action such as `NextPage`, `PrevPage` or `Print`.
    NamedAction(String),
    /// A JavaScript action; the script text, or a URL recovered from it.
    JavaScript(String),
    /// A remote file destination (`/GoToR`) or launch action.
    Remote {
        file: Option<String>,
        page: Option<u32>,
    },
    /// A `/GoToE` action targeting an embedded file.
    Embedded {
        /// Target name from `/T /N`.
        name: Option<String>,
        /// Target file specification from `/F`, when present.
        file: Option<String>,
        page: Option<u32>,
    },
    /// A `/SetOCGState` action.  Entries are `ON`/`OFF`/`Toggle` names and
    /// object references formatted as `"object generation"`.
    SetOcgState {
        states: Vec<String>,
        preserve_rb: bool,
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
        *slot = to_micro(f64::from(object.as_float().ok()?));
    }
    Some(Rect::new(
        values[0].min(values[2]),
        values[1].min(values[3]),
        values[0].max(values[2]),
        values[1].max(values[3]),
    ))
}

/// Resolves a link's target, mirroring pdf.js `Catalog.parseDestDictionary`.
///
/// Precedence: `/A`; otherwise `/Dest` (which some generators write as an
/// action dictionary); otherwise `/AA /D` (MouseDown) then `/AA /U`
/// (MouseUp).  Every action form named by the rule is represented rather than
/// silently becoming `None`.
fn link_target(
    document: &Document,
    dict: &torcular_syntax::Dictionary,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> LinkTarget {
    if let Ok(action) = dict.get_deref(b"A", document).and_then(Object::as_dict) {
        // An action dictionary is authoritative: pdf.js does not fall back to
        // /Dest after an unsupported or malformed /A.
        return action_target(document, action, page_by_id);
    }
    if let Ok(dest) = dict.get_deref(b"Dest", document) {
        // A /Dest that is a dictionary may be a malformed action dictionary
        // (pdf.js treats it as one when it carries /S), or a destination
        // dictionary whose /D is dereferenced below.
        if let Ok(action) = dest.as_dict() {
            if action.get(b"S").is_ok() {
                return action_target(document, action, page_by_id);
            }
        }
        return destination_target(document, dest, page_by_id);
    }
    if let Ok(actions) = dict.get_deref(b"AA", document).and_then(Object::as_dict) {
        for key in [b"D".as_slice(), b"U".as_slice()] {
            if let Ok(action) = actions.get_deref(key, document).and_then(Object::as_dict) {
                let target = action_target(document, action, page_by_id);
                if target != LinkTarget::None {
                    return target;
                }
            }
        }
    }
    LinkTarget::None
}

fn action_target(
    document: &Document,
    action: &torcular_syntax::Dictionary,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> LinkTarget {
    let kind = action.get(b"S").and_then(Object::as_name).ok();
    match kind {
        Some(b"URI") => action
            .get_deref(b"URI", document)
            .ok()
            .and_then(|object| uri_text(document, object))
            .map(LinkTarget::Uri)
            .unwrap_or(LinkTarget::None),
        Some(b"GoTo") => action
            .get_deref(b"D", document)
            .map(|dest| destination_target(document, dest, page_by_id))
            .unwrap_or(LinkTarget::None),
        Some(b"GoToR") | Some(b"Launch") => {
            let file = action
                .get_deref(b"F", document)
                .ok()
                .and_then(|object| file_spec_name(document, object));
            let page = action
                .get_deref(b"D", document)
                .ok()
                .and_then(|dest| remote_page_from_destination(document, dest));
            LinkTarget::Remote { file, page }
        }
        Some(b"GoToE") => {
            let target = action
                .get_deref(b"T", document)
                .ok()
                .and_then(|object| object.as_dict().ok());
            let name = target
                .and_then(|target| target.get_deref(b"N", document).ok())
                .and_then(|object| name_or_string_text(document, object));
            let file = action
                .get_deref(b"F", document)
                .ok()
                .and_then(|object| file_spec_name(document, object));
            let page = action
                .get_deref(b"D", document)
                .ok()
                .and_then(|dest| remote_page_from_destination(document, dest));
            LinkTarget::Embedded { name, file, page }
        }
        Some(b"Named") => action
            .get_deref(b"N", document)
            .ok()
            .and_then(|object| name_or_string_text(document, object))
            .map(LinkTarget::NamedAction)
            .unwrap_or(LinkTarget::None),
        Some(b"JavaScript") => action
            .get_deref(b"JS", document)
            .ok()
            .and_then(javascript_text)
            .filter(|script| !script.is_empty())
            .map(LinkTarget::JavaScript)
            .unwrap_or(LinkTarget::None),
        Some(b"SetOCGState") => ocg_state_target(document, action),
        _ => LinkTarget::None,
    }
}

fn uri_text(document: &Document, object: &Object) -> Option<String> {
    match object {
        // Some bad PDFs write the URL as a name: pdf.js prefixes a slash.
        Object::Name(bytes) => Some(format!("/{}", String::from_utf8_lossy(bytes))),
        other => name_or_string_text(document, other),
    }
}

fn name_or_string_text(document: &Document, object: &Object) -> Option<String> {
    let object = resolve(document, object)?;
    match object {
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        _ => None,
    }
}

/// A file specification, either a plain string or a dictionary whose `/UF`
/// (Unicode) name is preferred over `/F` (cpdf_filespec.cpp:95-155).
fn file_spec_name(document: &Document, object: &Object) -> Option<String> {
    match resolve(document, object)? {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Dictionary(dict) => {
            for key in [b"UF".as_slice(), b"F".as_slice()] {
                if let Some(name) = dict
                    .get_deref(key, document)
                    .ok()
                    .and_then(|value| name_or_string_text(document, value))
                {
                    return Some(name);
                }
            }
            None
        }
        _ => None,
    }
}

fn javascript_text(object: &Object) -> Option<String> {
    match object {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Stream(stream) => {
            // Scripts are small; a bounded decode keeps a hostile stream from
            // turning link enumeration into a decompression bomb.
            const MAX_SCRIPT_BYTES: usize = 1 << 20;
            let data = stream
                .decompressed_content_with_limit(MAX_SCRIPT_BYTES)
                .ok()?;
            match std::str::from_utf8(&data) {
                Ok(text) => Some(text.to_string()),
                Err(_) => Some(decode_pdf_string(&data)),
            }
        }
        _ => None,
    }
}

fn ocg_state_target(document: &Document, action: &torcular_syntax::Dictionary) -> LinkTarget {
    let Some(state) = action
        .get_deref(b"State", document)
        .ok()
        .and_then(|object| object.as_array().ok())
    else {
        return LinkTarget::None;
    };
    if state.is_empty() {
        return LinkTarget::None;
    }
    let mut states = Vec::with_capacity(state.len());
    for entry in state {
        match entry {
            Object::Name(name) => {
                let name = String::from_utf8_lossy(name).into_owned();
                if matches!(name.as_str(), "ON" | "OFF" | "Toggle") {
                    states.push(name);
                } else {
                    // One invalid entry invalidates the action, as pdf.js.
                    return LinkTarget::None;
                }
            }
            Object::Reference(id) => states.push(format!("{}/{}", id.0, id.1)),
            _ => return LinkTarget::None,
        }
    }
    let preserve_rb = action
        .get(b"PreserveRB")
        .ok()
        .and_then(|object| object.as_bool().ok())
        != Some(false);
    LinkTarget::SetOcgState {
        states,
        preserve_rb,
    }
}

/// Follows indirect references (bounded) for an action entry.
fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

fn destination_target(
    document: &Document,
    destination: &Object,
    page_by_id: &std::collections::BTreeMap<torcular_syntax::ObjectId, u32>,
) -> LinkTarget {
    // A name/string destination resolves through /Names /Dests first, then
    // the catalog /Dests dictionary (pdfium cpdf_nametree.cpp:592-606;
    // pdf.js catalog.js:92-102,751-778).
    let resolved = match destination {
        Object::String(name, _) => {
            let Some(target) = lookup_named_destination(document, name) else {
                return LinkTarget::Named(decode_pdf_string(name));
            };
            target
        }
        Object::Name(name) => {
            let name = name.as_slice();
            let Some(target) = lookup_named_destination(document, name) else {
                return LinkTarget::Named(decode_pdf_string(name));
            };
            target
        }
        Object::Reference(id) => match document.get_object(*id) {
            Ok(object) => object.clone(),
            Err(_) => return LinkTarget::None,
        },
        other => other.clone(),
    };
    if let Ok(dict) = resolved.as_dict() {
        if let Ok(inner) = dict.get_deref(b"D", document) {
            return destination_target(document, inner, page_by_id);
        }
    }
    if let Some(page) = page_from_destination(document, &resolved, page_by_id) {
        return LinkTarget::Page(page);
    }
    LinkTarget::None
}

fn lookup_named_destination(document: &Document, name: &[u8]) -> Option<Object> {
    let wanted = decode_pdf_string(name);
    let catalog = document.catalog().ok()?;
    if let Ok(names) = catalog
        .get_deref(b"Names", document)
        .and_then(Object::as_dict)
    {
        if let Ok(dests) = names
            .get_deref(b"Dests", document)
            .and_then(Object::as_dict)
        {
            if let Some(target) = lookup_name_tree(document, dests, &wanted, 0) {
                return Some(target);
            }
        }
    }
    if let Ok(dests) = catalog
        .get_deref(b"Dests", document)
        .and_then(Object::as_dict)
    {
        for (key, value) in dests.iter() {
            if decode_pdf_string(key) == wanted {
                return Some(value.clone());
            }
        }
    }
    None
}

fn lookup_name_tree(
    document: &Document,
    node: &torcular_syntax::Dictionary,
    wanted: &str,
    depth: usize,
) -> Option<Object> {
    if depth > 32 {
        return None;
    }
    if let Ok(names) = node
        .get_deref(b"Names", document)
        .and_then(Object::as_array)
    {
        for pair in names.chunks(2) {
            let key = pair.first()?.as_str().ok()?;
            if decode_pdf_string(key) == wanted {
                return pair.get(1).cloned();
            }
        }
    }
    if let Ok(kids) = node.get_deref(b"Kids", document).and_then(Object::as_array) {
        for kid in kids {
            let dict = match kid {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                if let Some(target) = lookup_name_tree(document, dict, wanted, depth + 1) {
                    return Some(target);
                }
            }
        }
    }
    None
}

/// An integer destination page in the *remote* document.  There is no local
/// page count to bound it against (pdf.js `fetchRemoteDest`).
fn remote_page_from_destination(document: &Document, destination: &Object) -> Option<u32> {
    let destination = match destination {
        Object::Reference(id) => document.get_object(*id).ok()?,
        other => other,
    };
    let array = destination.as_array().ok()?;
    match array.first()? {
        Object::Integer(number) => u32::try_from(*number).ok()?.checked_add(1),
        _ => None,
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
    use torcular_syntax::ObjectId;

    #[test]
    fn resolves_named_destinations_name_tree_first() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let dest = || {
            Object::Array(vec![
                Object::Reference(page_id),
                Object::Name(b"Fit".to_vec().into()),
            ])
        };
        let name_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 20.into(), 110.into(), 40.into()],
            "Dest" => Object::string_literal(b"intro".to_vec()),
        });
        let old_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 50.into(), 110.into(), 70.into()],
            "Dest" => Object::Name(b"old".to_vec().into()),
        });
        let missing_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 80.into(), 110.into(), 100.into()],
            "Dest" => Object::string_literal(b"missing".to_vec()),
        });
        document.get_dictionary_mut(page_id).unwrap().set(
            "Annots",
            vec![
                Object::Reference(name_link),
                Object::Reference(old_link),
                Object::Reference(missing_link),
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
            "Names" => dictionary! {
                "Dests" => dictionary! {
                    "Names" => vec![
                        Object::string_literal(b"intro".to_vec()),
                        dest(),
                    ],
                },
            },
            "Dests" => dictionary! {
                "old" => dest(),
            },
        });
        document.trailer.set("Root", catalog_id);

        let links = document_links(&document);
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].target, LinkTarget::Page(1));
        assert_eq!(links[1].target, LinkTarget::Page(1));
        assert_eq!(links[2].target, LinkTarget::Named("missing".to_string()));
    }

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
            "Dest" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec().into())],
        });
        let indexed_link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 80.into(), 110.into(), 100.into()],
            // Integer destinations are 0-based.
            "Dest" => vec![0.into(), Object::Name(b"Fit".to_vec().into())],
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

    fn link_object(document: &mut Document, extra: torcular_syntax::Dictionary) -> ObjectId {
        let mut dict = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        };
        for (key, value) in extra.iter() {
            dict.set(key.clone(), value.clone());
        }
        document.add_object(dict)
    }

    #[test]
    fn covers_named_javascript_gotoe_and_ocg_state_actions() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let script_id = document.add_object(torcular_syntax::lopdf::Stream::new(
            dictionary! {},
            b"this.print();".to_vec(),
        ));
        let named = link_object(
            &mut document,
            dictionary! { "A" => dictionary! { "S" => "Named", "N" => "NextPage" } },
        );
        let javascript = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "JavaScript",
                    "JS" => Object::string_literal(b"app.alert(1);".to_vec()),
                },
            },
        );
        let javascript_stream = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "JavaScript",
                    "JS" => Object::Reference(script_id),
                },
            },
        );
        let gotoe = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "GoToE",
                    "T" => dictionary! {
                        "R" => "C",
                        "N" => Object::string_literal(b"chapter.pdf".to_vec()),
                    },
                    "F" => Object::string_literal(b"container.pdf".to_vec()),
                    "D" => vec![0.into(), Object::Name(b"Fit".to_vec().into())],
                },
            },
        );
        let ocg = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "SetOCGState",
                    "State" => vec![
                        Object::Name(b"ON".to_vec().into()),
                        Object::Reference((42, 0)),
                        Object::Name(b"OFF".to_vec().into()),
                    ],
                    "PreserveRB" => Object::Boolean(false),
                },
            },
        );
        let aa_uri = link_object(
            &mut document,
            dictionary! {
                "AA" => dictionary! {
                    "D" => dictionary! {
                        "S" => "URI",
                        "URI" => Object::string_literal(b"https://example.com".to_vec()),
                    },
                },
            },
        );
        let aa_named = link_object(
            &mut document,
            dictionary! {
                "AA" => dictionary! {
                    "U" => dictionary! { "S" => "Named", "N" => "PrevPage" },
                },
            },
        );
        let dest_dict = link_object(
            &mut document,
            dictionary! {
                "Dest" => dictionary! {
                    "D" => vec![Object::Reference(page_id), Object::Name(b"Fit".to_vec().into())],
                },
            },
        );
        let remote = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "GoToR",
                    "F" => dictionary! { "UF" => Object::string_literal(b"other.pdf".to_vec()) },
                    "D" => vec![2.into(), Object::Name(b"Fit".to_vec().into())],
                },
            },
        );
        let launch = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "Launch",
                    "F" => Object::string_literal(b"launch.pdf".to_vec()),
                },
            },
        );
        document.get_dictionary_mut(page_id).unwrap().set(
            "Annots",
            vec![
                named,
                javascript,
                javascript_stream,
                gotoe,
                ocg,
                aa_uri,
                aa_named,
                dest_dict,
                remote,
                launch,
            ]
            .into_iter()
            .map(Object::Reference)
            .collect::<Vec<_>>(),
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
        let targets = links
            .iter()
            .map(|link| link.target.clone())
            .collect::<Vec<_>>();
        assert_eq!(targets.len(), 10);
        assert_eq!(targets[0], LinkTarget::NamedAction("NextPage".to_string()));
        assert_eq!(
            targets[1],
            LinkTarget::JavaScript("app.alert(1);".to_string())
        );
        assert_eq!(
            targets[2],
            LinkTarget::JavaScript("this.print();".to_string())
        );
        assert_eq!(
            targets[3],
            LinkTarget::Embedded {
                name: Some("chapter.pdf".to_string()),
                file: Some("container.pdf".to_string()),
                page: Some(1),
            }
        );
        assert_eq!(
            targets[4],
            LinkTarget::SetOcgState {
                states: vec!["ON".to_string(), "42/0".to_string(), "OFF".to_string()],
                preserve_rb: false,
            }
        );
        assert_eq!(
            targets[5],
            LinkTarget::Uri("https://example.com".to_string())
        );
        assert_eq!(targets[6], LinkTarget::NamedAction("PrevPage".to_string()));
        assert_eq!(targets[7], LinkTarget::Page(1));
        assert_eq!(
            targets[8],
            LinkTarget::Remote {
                file: Some("other.pdf".to_string()),
                page: Some(3),
            }
        );
        assert_eq!(
            targets[9],
            LinkTarget::Remote {
                file: Some("launch.pdf".to_string()),
                page: None,
            }
        );
        assert!(
            targets.iter().all(|target| *target != LinkTarget::None),
            "an action form became None: {targets:?}"
        );
    }

    #[test]
    fn action_precedence_prefers_a_then_dest_then_aa() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let dest = || {
            vec![
                Object::Reference(page_id),
                Object::Name(b"Fit".to_vec().into()),
            ]
        };
        // /A wins over /Dest and /AA.
        let with_a = link_object(
            &mut document,
            dictionary! {
                "A" => dictionary! {
                    "S" => "URI",
                    "URI" => Object::string_literal(b"https://a.example".to_vec()),
                },
                "Dest" => dest(),
                "AA" => dictionary! {
                    "D" => dictionary! {
                        "S" => "URI",
                        "URI" => Object::string_literal(b"https://aa.example".to_vec()),
                    },
                },
            },
        );
        // /Dest wins over /AA.
        let with_dest = link_object(
            &mut document,
            dictionary! {
                "Dest" => dest(),
                "AA" => dictionary! {
                    "D" => dictionary! {
                        "S" => "URI",
                        "URI" => Object::string_literal(b"https://aa.example".to_vec()),
                    },
                },
            },
        );
        // /AA /D wins over /AA /U.
        let with_aa = link_object(
            &mut document,
            dictionary! {
                "AA" => dictionary! {
                    "D" => dictionary! {
                        "S" => "URI",
                        "URI" => Object::string_literal(b"https://down.example".to_vec()),
                    },
                    "U" => dictionary! { "S" => "Named", "N" => "Print" },
                },
            },
        );
        document.get_dictionary_mut(page_id).unwrap().set(
            "Annots",
            vec![
                Object::Reference(with_a),
                Object::Reference(with_dest),
                Object::Reference(with_aa),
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
        assert_eq!(
            links[0].target,
            LinkTarget::Uri("https://a.example".to_string())
        );
        assert_eq!(links[1].target, LinkTarget::Page(1));
        assert_eq!(
            links[2].target,
            LinkTarget::Uri("https://down.example".to_string())
        );
    }
}
