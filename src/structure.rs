//! The Tagged PDF structure tree (`/StructTreeRoot`).
//!
//! Reading the tree is the first slice of the reference-parity contract
//! (`spec/reference-parity.allium`, rule `StructureTreeFeedsBlockSemantics`):
//! structure elements carry reading order, roles and alternative text that
//! later feed translation block decisions and accessibility reporting.

use std::collections::BTreeMap;

use torcular_syntax::{Dictionary, Document, Object, ObjectId};

use crate::metadata::decode_pdf_string;

/// One node of the structure tree.
#[derive(Clone, Debug, PartialEq)]
pub struct StructureElement {
    /// `/S` structure type, mapped through the root `/RoleMap` when present.
    pub structure_type: String,
    /// `/T` human-readable title.
    pub title: Option<String>,
    /// `/Lang` language override.
    pub language: Option<String>,
    /// `/A` (or element-level) `/Alt` alternative text.
    pub alt_text: Option<String>,
    /// `/A` (or element-level) `/ActualText` replacement text.
    pub actual_text: Option<String>,
    /// `/Pg` page the element's content lives on, when declared.
    pub page: Option<ObjectId>,
    /// `/MCID` marked-content id when the element is a content element.
    pub mcid: Option<u32>,
    /// `/K` children in document order.
    pub kids: Vec<StructureKid>,
}

/// A child of a structure element.
#[derive(Clone, Debug, PartialEq)]
pub enum StructureKid {
    /// A nested structure element.
    Element(StructureElement),
    /// A `/MCR` marked-content reference (or an integer kid): content on a
    /// page identified by its marked-content id.
    MarkedContent { page: Option<ObjectId>, mcid: u32 },
    /// An `/OBJR` object reference to an annotation or form field.
    ObjectReference {
        page: Option<ObjectId>,
        object: ObjectId,
    },
}

/// The parsed `/StructTreeRoot`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StructureTree {
    /// `/K` top-level elements.
    pub kids: Vec<StructureKid>,
    /// `/RoleMap`: custom structure type → standard type.
    pub role_map: BTreeMap<String, String>,
    /// `/ParentTree`: structured-element lookup by marked-content id (or by
    /// object number for `ParentTreeNextKey` entries).
    pub parent_tree: BTreeMap<u32, Vec<StructureRef>>,
}

/// A structure-tree reference stored in the parent tree: either a structure
/// element or a marked-content reference.
#[derive(Clone, Debug, PartialEq)]
pub enum StructureRef {
    Element(ObjectId),
    MarkedContent { page: Option<ObjectId>, mcid: u32 },
}

/// Parses the catalog's `/StructTreeRoot`, when the document is tagged.
pub fn document_structure(document: &Document) -> Option<StructureTree> {
    let root = structure_root(document)?;
    let mut tree = StructureTree::default();
    if let Ok(map) = root.get_deref(b"RoleMap", document) {
        if let Ok(dict) = map.as_dict() {
            for (name, value) in dict.iter() {
                if let Ok(standard) = value.as_name() {
                    tree.role_map.insert(
                        String::from_utf8_lossy(name).into_owned(),
                        String::from_utf8_lossy(standard).into_owned(),
                    );
                }
            }
        }
    }
    if let Ok(parent_tree) = root.get_deref(b"ParentTree", document) {
        if let Ok(dict) = parent_tree.as_dict() {
            parse_parent_tree(document, dict, 0, &mut tree.parent_tree);
        }
    }
    if let Ok(kids) = root.get(b"K") {
        let role_map = tree.role_map.clone();
        tree.kids = parse_kids(document, kids, None, &role_map, 0);
    }
    Some(tree)
}

/// Flattens the content elements that mark this page, in tree order.
pub fn page_marked_content(tree: &StructureTree, page: ObjectId) -> Vec<(u32, &StructureElement)> {
    let mut found = Vec::new();
    for kid in &tree.kids {
        collect_marked_content(kid, page, &mut found);
    }
    found
}

fn collect_marked_content<'a>(
    kid: &'a StructureKid,
    page: ObjectId,
    found: &mut Vec<(u32, &'a StructureElement)>,
) {
    match kid {
        StructureKid::Element(element) => {
            // /MCID is a marked-content property carried by the element's /K
            // children (integer kids or /Type /MCR dicts), not by the
            // StructElem itself.  pdfium cpdf_structelement.cpp:120-186;
            // pdf.js struct_tree.js:850-860.
            let mut mcids = Vec::new();
            if element.page == Some(page) {
                if let Some(mcid) = element.mcid {
                    mcids.push(mcid);
                }
            }
            for kid in &element.kids {
                if let StructureKid::MarkedContent {
                    page: Some(kid_page),
                    mcid,
                } = kid
                {
                    if *kid_page == page {
                        mcids.push(*mcid);
                    }
                }
            }
            for mcid in mcids {
                if !found.iter().any(|(existing, _)| *existing == mcid) {
                    found.push((mcid, element));
                }
            }
            for kid in &element.kids {
                collect_marked_content(kid, page, found);
            }
        }
        StructureKid::MarkedContent { .. } | StructureKid::ObjectReference { .. } => {}
    }
}

fn structure_root(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get(b"StructTreeRoot").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn parse_kids(
    document: &Document,
    kids: &Object,
    page: Option<ObjectId>,
    role_map: &BTreeMap<String, String>,
    depth: usize,
) -> Vec<StructureKid> {
    if depth > 64 {
        return Vec::new();
    }
    let mut parsed = Vec::new();
    let items: Vec<Object> = match kids {
        Object::Array(array) => array.to_vec(),
        single => vec![single.clone()],
    };
    for item in &items {
        match item {
            Object::Integer(mcid) => {
                // An integer kid is a marked-content id in the parent
                // element's page.
                if *mcid >= 0 {
                    parsed.push(StructureKid::MarkedContent {
                        page,
                        mcid: *mcid as u32,
                    });
                }
            }
            Object::Reference(id) => {
                if let Ok(dict) = document.get_dictionary(*id) {
                    parsed.extend(parse_structure_node(
                        document,
                        dict,
                        page,
                        role_map,
                        depth + 1,
                    ));
                }
            }
            Object::Dictionary(dict) => {
                parsed.extend(parse_structure_node(
                    document,
                    dict,
                    page,
                    role_map,
                    depth + 1,
                ));
            }
            _ => {}
        }
    }
    parsed
}

/// Parses one structure element or content reference.  Returns an empty vec
/// when the dict is not a structure node.
fn parse_structure_node(
    document: &Document,
    dict: &Dictionary,
    parent_page: Option<ObjectId>,
    role_map: &BTreeMap<String, String>,
    depth: usize,
) -> Vec<StructureKid> {
    let node_type = dict
        .get(b"Type")
        .ok()
        .and_then(|value| value.as_name().ok());
    match node_type {
        Some(b"MCR") => {
            vec![StructureKid::MarkedContent {
                page: dict
                    .get(b"Pg")
                    .ok()
                    .and_then(|value| value.as_reference().ok()),
                mcid: marked_content_id(dict),
            }]
        }
        Some(b"OBJR") => {
            vec![StructureKid::ObjectReference {
                page: dict
                    .get(b"Pg")
                    .ok()
                    .and_then(|value| value.as_reference().ok()),
                object: dict
                    .get(b"Obj")
                    .ok()
                    .and_then(|value| value.as_reference().ok())
                    .unwrap_or((0, 0)),
            }]
        }
        _ => {
            // A structure element; `/S` is required for a well-formed one.
            let Some(raw_type) = dict
                .get(b"S")
                .ok()
                .and_then(|value| value.as_name().ok())
                .map(|name| String::from_utf8_lossy(name).into_owned())
            else {
                return Vec::new();
            };
            let structure_type = role_map.get(&raw_type).cloned().unwrap_or(raw_type);
            let page = dict
                .get(b"Pg")
                .ok()
                .and_then(|value| value.as_reference().ok())
                .or(parent_page);
            let attributes = match dict.get(b"A").ok() {
                Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
                Some(Object::Dictionary(dict)) => Some(dict),
                Some(Object::Array(array)) => array.iter().find_map(|item| match item {
                    Object::Reference(id) => document.get_dictionary(*id).ok(),
                    Object::Dictionary(dict) => Some(dict),
                    _ => None,
                }),
                _ => None,
            };
            let alt_text = display_string(dict, attributes, b"Alt");
            let actual_text = display_string(dict, attributes, b"ActualText");
            let language = match dict.get(b"Lang").ok() {
                Some(Object::String(bytes, _)) => Some(decode_pdf_string(bytes)),
                Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
                _ => attributes.and_then(|attrs| match attrs.get(b"Lang").ok() {
                    Some(Object::String(bytes, _)) => Some(decode_pdf_string(bytes)),
                    Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
                    _ => None,
                }),
            };
            vec![StructureKid::Element(StructureElement {
                structure_type,
                title: dict.get(b"T").ok().and_then(|value| match value {
                    Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
                    Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
                    _ => None,
                }),
                language,
                alt_text,
                actual_text,
                page,
                mcid: dict
                    .get(b"MCID")
                    .ok()
                    .and_then(|value| value.as_i64().ok())
                    .map(|value| value.max(0) as u32),
                kids: dict
                    .get(b"K")
                    .map(|kids| parse_kids(document, kids, page, role_map, depth))
                    .unwrap_or_default(),
            })]
        }
    }
}

fn marked_content_id(dict: &Dictionary) -> u32 {
    dict.get(b"MCID")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0)
        .max(0) as u32
}

fn display_string(
    dict: &Dictionary,
    attributes: Option<&Dictionary>,
    key: &[u8],
) -> Option<String> {
    let from_dict = |dict: &Dictionary| match dict.get(key).ok()? {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    };
    from_dict(dict).or_else(|| attributes.and_then(from_dict))
}

/// Parses a `/ParentTree` number tree into `key -> references`.
fn parse_parent_tree(
    document: &Document,
    node: &Dictionary,
    depth: usize,
    tree: &mut BTreeMap<u32, Vec<StructureRef>>,
) {
    if depth > 32 {
        return;
    }
    if let Ok(nums) = node.get(b"Nums").and_then(Object::as_array) {
        let mut iter = nums.iter();
        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
            let key = match key {
                Object::Integer(value) if *value >= 0 => *value as u32,
                _ => continue,
            };
            tree.insert(key, parent_tree_refs(document, value));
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
                parse_parent_tree(document, dict, depth + 1, tree);
            }
        }
    }
}

fn parent_tree_refs(document: &Document, value: &Object) -> Vec<StructureRef> {
    let items: Vec<Object> = match value {
        Object::Array(array) => array.to_vec(),
        single => vec![single.clone()],
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            Object::Reference(id) => {
                // A reference may point to a structure element or to an /MCR
                // dict; sniff the target.
                if let Ok(dict) = document.get_dictionary(id) {
                    if is_mcr(dict) {
                        return Some(StructureRef::MarkedContent {
                            page: dict
                                .get_deref(b"Pg", document)
                                .ok()
                                .and_then(|value| value.as_reference().ok()),
                            mcid: marked_content_id(dict),
                        });
                    }
                }
                Some(StructureRef::Element(id))
            }
            Object::Dictionary(dict) => {
                if is_mcr(&dict) {
                    Some(StructureRef::MarkedContent {
                        page: dict
                            .get_deref(b"Pg", document)
                            .ok()
                            .and_then(|value| value.as_reference().ok()),
                        mcid: marked_content_id(&dict),
                    })
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect()
}

fn is_mcr(dict: &Dictionary) -> bool {
    dict.get(b"Type")
        .ok()
        .and_then(|value| value.as_name().ok())
        == Some(b"MCR")
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    /// A minimal tagged document: Document -> Part -> P(mcid 0, /Alt) with
    /// one page whose content marks the run.  Returns the document, the page
    /// id and the paragraph element id.
    fn tagged_document() -> (Document, ObjectId, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let struct_root_id = doc.new_object_id();
        let part_id = doc.new_object_id();
        let p_elem_id = doc.new_object_id();
        let parent_tree_id = doc.new_object_id();

        let content_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"BT /F1 12 Tf 10 100 Td /P <</MCID 0>> BDC (hello) Tj EMC ET".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec()),
            "Subtype" => Object::Name(b"Type1".to_vec()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec()),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "StructParents" => Object::Integer(0),
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                },
            }),
        );
        doc.objects.insert(
            p_elem_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec()),
                "S" => Object::Name(b"P".to_vec()),
                "P" => Object::Reference(part_id),
                "Pg" => Object::Reference(page_id),
                "K" => vec![Object::Integer(0)],
                "A" => dictionary! {
                    "O" => Object::Name(b"Layout".to_vec()),
                    "Alt" => Object::String(b"a paragraph".to_vec(), torcular_syntax::lopdf::StringFormat::Literal),
                },
            }),
        );
        doc.objects.insert(
            part_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec()),
                "S" => Object::Name(b"Custom".to_vec()),
                "P" => Object::Reference(struct_root_id),
                "K" => vec![Object::Reference(p_elem_id)],
            }),
        );
        doc.objects.insert(
            struct_root_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructTreeRoot".to_vec()),
                "K" => vec![Object::Reference(part_id)],
                "RoleMap" => dictionary! {
                    "Custom" => Object::Name(b"Section".to_vec())
                },
                "ParentTree" => Object::Reference(parent_tree_id),
            }),
        );
        doc.objects.insert(
            parent_tree_id,
            Object::Dictionary(dictionary! {
                "Nums" => vec![
                    Object::Integer(0),
                    Object::Array(vec![Object::Reference(p_elem_id)]),
                ],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "StructTreeRoot" => Object::Reference(struct_root_id),
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id, p_elem_id)
    }

    #[test]
    fn parses_the_structure_tree_with_roles_and_alt_text() {
        let (doc, page_id, p_elem_id) = tagged_document();
        let tree = document_structure(&doc).expect("tagged document");

        // The custom role maps through /RoleMap.
        assert_eq!(
            tree.role_map.get("Custom").map(String::as_str),
            Some("Section")
        );

        let Some(StructureKid::Element(part)) = tree.kids.first() else {
            panic!("top-level element missing");
        };
        assert_eq!(part.structure_type, "Section");

        let Some(StructureKid::Element(paragraph)) = part.kids.first() else {
            panic!("nested element missing");
        };
        assert_eq!(paragraph.structure_type, "P");
        // The MCID lives in the /K kid, not on the StructElem.
        assert_eq!(paragraph.mcid, None);
        assert_eq!(paragraph.page, Some(page_id));
        assert_eq!(paragraph.alt_text.as_deref(), Some("a paragraph"));

        // Parent tree: key 0 points at the paragraph element.
        let refs = tree.parent_tree.get(&0).expect("parent tree entry");
        assert_eq!(refs.first(), Some(&StructureRef::Element(p_elem_id)));
    }

    #[test]
    fn page_marked_content_finds_the_page_elements() {
        let (doc, page_id, _p_elem_id) = tagged_document();
        let tree = document_structure(&doc).expect("tagged document");
        let found = page_marked_content(&tree, page_id);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 0);
        assert_eq!(found[0].1.structure_type, "P");

        // A different page has no marked content.
        assert!(page_marked_content(&tree, (999, 0)).is_empty());
    }

    #[test]
    fn interpretation_carries_the_marked_content_id() {
        // The block-semantics join: a text run inside `/P <</MCID ..>> BDC ..
        // EMC` carries the MCID on its glyphs, which joins against the
        // structure tree (same document as the read tests).
        use crate::FontSearch;

        let (doc, page_id, _p_elem_id) = tagged_document();
        let tree = document_structure(&doc).expect("tagged document");
        let info = crate::document_info(&doc).unwrap();
        let page = info
            .pages
            .iter()
            .find(|candidate| candidate.index == 1)
            .unwrap();
        let mut interpreter = crate::Interpreter::for_page_with_search(
            &doc,
            page.object_id,
            page.index,
            page.page_box.clone(),
            &FontSearch::default(),
        );
        interpreter.run_page(&doc, page.object_id).unwrap();
        let (layout, _display_list) = interpreter.finish_page();

        // Every glyph of the marked run carries the enclosing MCID.
        assert!(!layout.glyphs.is_empty());
        assert!(
            layout.glyphs.iter().all(|glyph| glyph.mcid == Some(0)),
            "glyphs lost the marked-content id: {:?}",
            layout
                .glyphs
                .iter()
                .map(|glyph| glyph.mcid)
                .collect::<Vec<_>>()
        );

        // The MCID joins against the structure element (role + alt text).
        let marked = crate::structure::page_marked_content(&tree, page_id);
        assert_eq!(marked.len(), 1);
        let (mcid, element) = marked[0];
        assert_eq!(mcid, 0);
        assert_eq!(element.structure_type, "P");
        assert_eq!(element.alt_text.as_deref(), Some("a paragraph"));
    }

    #[test]
    fn untagged_documents_have_no_structure() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        assert!(document_structure(&doc).is_none());
    }
}
