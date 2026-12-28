//! The Tagged PDF structure tree (`/StructTreeRoot`).
//!
//! Reading the tree is the first slice of the reference-parity contract
//! (`spec/reference-parity.allium`, rule `StructureTreeFeedsBlockSemantics`):
//! structure elements carry reading order, roles and alternative text that
//! later feed translation block decisions and accessibility reporting.

use std::collections::{BTreeMap, BTreeSet};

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
    /// `/A` `/Summary` table summary text, when declared.
    pub summary: Option<String>,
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
    /// object number for `ParentTreeNextKey` entries).  The inner vector is
    /// indexed by MCID, so a null entry must keep its slot rather than shift
    /// every later id.
    pub parent_tree: BTreeMap<u32, Vec<Option<StructureRef>>>,
    /// The root carries a `/ParentTree` entry (even when it is empty or
    /// malformed).  A present parent tree is authoritative: page membership
    /// no longer comes from the `/K` down-walk (pdfium cpdf_structtree.cpp:
    /// 60-118; pdf.js struct_tree.js `parse` vs `#parseWithoutParentTree`).
    pub parent_tree_present: bool,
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
    tree.role_map = parse_role_map(document, root);
    if root.get(b"ParentTree").is_ok() {
        tree.parent_tree_present = true;
        if let Ok(parent_tree) = root.get_deref(b"ParentTree", document) {
            if let Ok(dict) = parent_tree.as_dict() {
                parse_parent_tree(document, dict, 0, &mut tree.parent_tree);
            }
        }
    }
    if let Ok(kids) = root.get(b"K") {
        let role_map = tree.role_map.clone();
        tree.kids = parse_kids(document, kids, None, &role_map, 0);
    }
    Some(tree)
}

/// Flattens the content elements that mark this page, in MCID order.
///
/// When the document has a `/ParentTree`, membership comes from the page's
/// `/StructParents` entry: the parent-tree array is indexed by MCID and each
/// slot names the owning structure element.  The element is then joined with
/// its `/P` ancestors (depth-capped and deduped) so a broken parent chain
/// cannot cycle.  Only documents without a parent tree fall back to the
/// `/K` down-walk that pdf.js calls `#parseWithoutParentTree`.
pub fn page_marked_content(
    document: &Document,
    tree: &StructureTree,
    page: ObjectId,
) -> Vec<(u32, StructureElement)> {
    if tree.parent_tree_present {
        return page_marked_content_from_parent_tree(document, tree, page);
    }
    let mut found = Vec::new();
    for kid in &tree.kids {
        collect_marked_content(kid, page, &mut found);
    }
    found
}

/// Parent-tree membership: `/StructParents` selects the array, the array
/// index is the MCID, and each reference is the owning `StructElem`.
fn page_marked_content_from_parent_tree(
    document: &Document,
    tree: &StructureTree,
    page: ObjectId,
) -> Vec<(u32, StructureElement)> {
    let Some(key) = struct_parents(document, page) else {
        return Vec::new();
    };
    let Some(entries) = tree.parent_tree.get(&key) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // pdfium keeps one StructElementMap across the parent array; sharing the
    // parse result (and the dedupe set inside resolve_element) keeps repeated
    // references to one element cheap and cycle-safe.
    let mut resolved: BTreeMap<ObjectId, Option<StructureElement>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(StructureRef::Element(id)) = entry else {
            continue;
        };
        let Ok(mcid) = u32::try_from(index) else {
            continue;
        };
        let element = resolved.entry(*id).or_insert_with(|| {
            let mut visited = BTreeSet::new();
            resolve_element(document, *id, &tree.role_map, 0, &mut visited)
        });
        if let Some(element) = element.clone() {
            found.push((mcid, element));
        }
    }
    found
}

fn struct_parents(document: &Document, page: ObjectId) -> Option<u32> {
    let page = document.get_dictionary(page).ok()?;
    u32::try_from(page.get_opt(b"StructParents")?.as_i64().ok()?).ok()
}

/// Parses one parent-tree element and walks its `/P` chain.
///
/// The chain walk is the membership check pdfium performs in `AddPageNode`
/// (depth cap 32) and pdf.js in `StructTreePage.addNode` (MAX_DEPTH 40); the
/// visited set makes a cyclic `/P` chain terminate instead of recursing
/// forever.
fn resolve_element(
    document: &Document,
    id: ObjectId,
    role_map: &BTreeMap<String, String>,
    depth: usize,
    visited: &mut BTreeSet<ObjectId>,
) -> Option<StructureElement> {
    if depth > 32 || !visited.insert(id) {
        return None;
    }
    let dict = document.get_dictionary(id).ok()?;
    let element = parse_element(document, dict, None, role_map, depth)?;
    if let Ok(Object::Reference(parent)) = dict.get(b"P") {
        if !is_structure_tree_root(document, *parent) {
            let _ = resolve_element(document, *parent, role_map, depth + 1, visited);
        }
    }
    Some(element)
}

fn is_structure_tree_root(document: &Document, id: ObjectId) -> bool {
    document
        .get_dictionary(id)
        .ok()
        .and_then(|dict| {
            dict.get(b"Type")
                .ok()
                .and_then(|value| value.as_name().ok())
        })
        .is_some_and(|name| name == b"StructTreeRoot")
}

fn collect_marked_content(
    kid: &StructureKid,
    page: ObjectId,
    found: &mut Vec<(u32, StructureElement)>,
) {
    match kid {
        StructureKid::Element(element) => {
            // /MCID is a marked-content property carried by the element's /K
            // children (integer kids or /Type /MCR dicts), not by the
            // StructElem itself.  pdfium cpdf_structelement.cpp:120-186;
            // pdf.js struct_tree.js:850-860.
            for kid in &element.kids {
                if let StructureKid::MarkedContent {
                    page: Some(kid_page),
                    mcid,
                } = kid
                {
                    if *kid_page == page && !found.iter().any(|(existing, _)| *existing == *mcid) {
                        found.push((*mcid, element.clone()));
                    }
                }
            }
            for kid in &element.kids {
                collect_marked_content(kid, page, found);
            }
        }
        StructureKid::MarkedContent { .. } | StructureKid::ObjectReference { .. } => {}
    }
}

fn parse_role_map(document: &Document, root: &Dictionary) -> BTreeMap<String, String> {
    let mut map_out = BTreeMap::new();
    if let Ok(map) = root.get_deref(b"RoleMap", document) {
        if let Ok(dict) = map.as_dict() {
            for (name, value) in dict.iter() {
                if let Ok(standard) = value.as_name() {
                    map_out.insert(
                        String::from_utf8_lossy(name).into_owned(),
                        String::from_utf8_lossy(standard).into_owned(),
                    );
                }
            }
        }
    }
    map_out
}

fn structure_root(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get_opt(b"StructTreeRoot")? {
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
                // /Pg inherits from the element when the MCR omits it
                // (pdfium cpdf_structelement.cpp LoadKid).
                page: dict
                    .get(b"Pg")
                    .ok()
                    .and_then(|value| value.as_reference().ok())
                    .or(parent_page),
                mcid: marked_content_id(dict),
            }]
        }
        Some(b"OBJR") => {
            vec![StructureKid::ObjectReference {
                page: dict
                    .get(b"Pg")
                    .ok()
                    .and_then(|value| value.as_reference().ok())
                    .or(parent_page),
                object: dict
                    .get(b"Obj")
                    .ok()
                    .and_then(|value| value.as_reference().ok())
                    .unwrap_or((0, 0)),
            }]
        }
        _ => parse_element(document, dict, parent_page, role_map, depth)
            .map(|element| vec![StructureKid::Element(element)])
            .unwrap_or_default(),
    }
}

/// Parses one `/StructElem` dictionary.
fn parse_element(
    document: &Document,
    dict: &Dictionary,
    parent_page: Option<ObjectId>,
    role_map: &BTreeMap<String, String>,
    depth: usize,
) -> Option<StructureElement> {
    let mut element = parse_element_fields(document, dict, parent_page, role_map)?;
    element.kids = dict
        .get(b"K")
        .map(|kids| parse_kids(document, kids, element.page, role_map, depth))
        .unwrap_or_default();
    Some(element)
}

fn parse_element_fields(
    document: &Document,
    dict: &Dictionary,
    parent_page: Option<ObjectId>,
    role_map: &BTreeMap<String, String>,
) -> Option<StructureElement> {
    // A structure element; `/S` is required for a well-formed one.
    let raw_type = dict
        .get(b"S")
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())?;
    // RoleMap is resolved exactly one level, as pdfium's GetRoleMapNameFor:
    // a mapped value is a standard type, never another custom alias.
    let structure_type = role_map.get(&raw_type).cloned().unwrap_or(raw_type);
    let page = dict
        .get(b"Pg")
        .ok()
        .and_then(|value| value.as_reference().ok())
        .or(parent_page);
    let attributes = match dict.get_opt(b"A") {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        Some(Object::Array(array)) => array.iter().find_map(|item| match item {
            Object::Reference(id) => document.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        }),
        _ => None,
    };
    let actual_text = display_string(dict, attributes, b"ActualText");
    let summary = display_string(dict, attributes, b"Summary");
    // pdf.js struct_tree.js `serializable`: Alt, then ActualText.
    let alt_text = display_string(dict, attributes, b"Alt").or_else(|| actual_text.clone());
    let language = match dict.get_opt(b"Lang") {
        Some(Object::String(bytes, _)) => Some(decode_pdf_string(bytes)),
        Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => attributes.and_then(|attrs| match attrs.get_opt(b"Lang") {
            Some(Object::String(bytes, _)) => Some(decode_pdf_string(bytes)),
            Some(Object::Name(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }),
    };
    Some(StructureElement {
        structure_type,
        title: dict.get_opt(b"T").and_then(|value| match value {
            Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
            Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }),
        language,
        alt_text,
        actual_text,
        summary,
        page,
        mcid: dict
            .get(b"MCID")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .map(|value| value.max(0) as u32),
        kids: Vec::new(),
    })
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
    tree: &mut BTreeMap<u32, Vec<Option<StructureRef>>>,
) {
    if depth > 32 {
        return;
    }
    if let Ok(nums) = node.get_deref(b"Nums", document).and_then(Object::as_array) {
        let mut iter = nums.iter();
        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
            let key = match key {
                Object::Integer(value) if *value >= 0 => *value as u32,
                _ => continue,
            };
            tree.insert(key, parent_tree_refs(document, value));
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
                parse_parent_tree(document, dict, depth + 1, tree);
            }
        }
    }
}

/// Reads one parent-tree array, preserving null slots because the array index
/// is the MCID: `[null, <P>]` maps MCID 1 to `<P>`, never MCID 0.
fn parent_tree_refs(document: &Document, value: &Object) -> Vec<Option<StructureRef>> {
    let array = match value {
        Object::Array(array) => Some(array.as_slice()),
        // The array itself may be an indirect object.
        Object::Reference(id) => match document.get_object(*id).ok() {
            Some(Object::Array(array)) => Some(array.as_slice()),
            _ => None,
        },
        _ => None,
    };
    match array {
        Some(array) => array
            .iter()
            .map(|item| parent_tree_entry(document, item))
            .collect(),
        None => vec![parent_tree_entry(document, value)],
    }
}

fn parent_tree_entry(document: &Document, item: &Object) -> Option<StructureRef> {
    match item {
        Object::Reference(id) => {
            // A reference may point to a structure element or to an /MCR
            // dict; sniff the target.
            if let Ok(dict) = document.get_dictionary(*id) {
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
            Some(StructureRef::Element(*id))
        }
        Object::Dictionary(dict) => {
            if is_mcr(dict) {
                Some(StructureRef::MarkedContent {
                    page: dict
                        .get_deref(b"Pg", document)
                        .ok()
                        .and_then(|value| value.as_reference().ok()),
                    mcid: marked_content_id(dict),
                })
            } else {
                None
            }
        }
        _ => None,
    }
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
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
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
                "Type" => Object::Name(b"StructElem".to_vec().into()),
                "S" => Object::Name(b"P".to_vec().into()),
                "P" => Object::Reference(part_id),
                "Pg" => Object::Reference(page_id),
                "K" => vec![Object::Integer(0)],
                "A" => dictionary! {
                    "O" => Object::Name(b"Layout".to_vec().into()),
                    "Alt" => Object::String(b"a paragraph".to_vec().into(), torcular_syntax::lopdf::StringFormat::Literal),
                },
            }),
        );
        doc.objects.insert(
            part_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec().into()),
                "S" => Object::Name(b"Custom".to_vec().into()),
                "P" => Object::Reference(struct_root_id),
                "K" => vec![Object::Reference(p_elem_id)],
            }),
        );
        doc.objects.insert(
            struct_root_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructTreeRoot".to_vec().into()),
                "K" => vec![Object::Reference(part_id)],
                "RoleMap" => dictionary! {
                    "Custom" => Object::Name(b"Section".to_vec().into())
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
        assert!(tree.parent_tree_present);
        let refs = tree.parent_tree.get(&0).expect("parent tree entry");
        assert_eq!(refs.first(), Some(&Some(StructureRef::Element(p_elem_id))));
    }

    #[test]
    fn page_marked_content_finds_the_page_elements() {
        let (doc, page_id, _p_elem_id) = tagged_document();
        let tree = document_structure(&doc).expect("tagged document");
        let found = page_marked_content(&doc, &tree, page_id);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 0);
        assert_eq!(found[0].1.structure_type, "P");

        // A different page has no marked content.
        assert!(page_marked_content(&doc, &tree, (999, 0)).is_empty());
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
            layout
                .glyphs
                .iter()
                .all(|glyph| layout.styles[glyph.style as usize].mcid() == Some(0)),
            "glyphs lost the marked-content id: {:?}",
            layout
                .glyphs
                .iter()
                .map(|glyph| layout.styles[glyph.style as usize].mcid())
                .collect::<Vec<_>>()
        );

        // The MCID joins against the structure element (role + alt text).
        let marked = crate::structure::page_marked_content(&doc, &tree, page_id);
        assert_eq!(marked.len(), 1);
        let (mcid, element) = &marked[0];
        assert_eq!(*mcid, 0);
        assert_eq!(element.structure_type, "P");
        assert_eq!(element.alt_text.as_deref(), Some("a paragraph"));
    }

    fn structure_root_id(doc: &Document) -> ObjectId {
        match doc.catalog().unwrap().get(b"StructTreeRoot").unwrap() {
            Object::Reference(id) => *id,
            Object::Dictionary(_) => panic!("fixture uses an indirect structure root"),
            _ => panic!("fixture has no structure root"),
        }
    }

    fn parent_tree_id(doc: &Document) -> ObjectId {
        match doc
            .get_dictionary(structure_root_id(doc))
            .unwrap()
            .get(b"ParentTree")
            .unwrap()
        {
            Object::Reference(id) => *id,
            _ => panic!("fixture uses an indirect parent tree"),
        }
    }

    #[test]
    fn parent_tree_drives_membership_when_k_has_no_mcid() {
        // The /K down-walk alone cannot see MCID 0 once the element's kids are
        // empty; only the /StructParents -> ParentTree array names the owner.
        let (mut doc, page_id, p_elem_id) = tagged_document();
        doc.get_dictionary_mut(p_elem_id)
            .unwrap()
            .set("K", Object::Array(Vec::new()));
        let tree = document_structure(&doc).expect("tagged document");

        let found = page_marked_content(&doc, &tree, page_id);
        assert_eq!(found.len(), 1, "parent tree must supply the association");
        assert_eq!(found[0].0, 0);
        assert_eq!(found[0].1.structure_type, "P");
    }

    #[test]
    fn parent_tree_keeps_null_slots_as_mcid_gaps() {
        // A null parent-array slot is an unused MCID: the next element stays at
        // index 1, not index 0.
        let (mut doc, page_id, p_elem_id) = tagged_document();
        doc.get_dictionary_mut(parent_tree_id(&doc)).unwrap().set(
            "Nums",
            vec![
                Object::Integer(0),
                Object::Array(vec![Object::Null, Object::Reference(p_elem_id)]),
            ],
        );
        let tree = document_structure(&doc).expect("tagged document");
        let found = page_marked_content(&doc, &tree, page_id);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 1, "the null slot must not shift the MCID");
    }

    #[test]
    fn page_marked_content_falls_back_to_k_without_a_parent_tree() {
        let (mut doc, page_id, _p_elem_id) = tagged_document();
        doc.get_dictionary_mut(structure_root_id(&doc))
            .unwrap()
            .remove(b"ParentTree");
        let tree = document_structure(&doc).expect("tagged document");
        assert!(!tree.parent_tree_present);

        let found = page_marked_content(&doc, &tree, page_id);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 0);
        assert_eq!(found[0].1.structure_type, "P");
    }

    #[test]
    fn alt_text_falls_back_to_actual_text() {
        let (mut doc, _page_id, p_elem_id) = tagged_document();
        let paragraph = doc.get_dictionary_mut(p_elem_id).unwrap();
        let mut attributes = paragraph.get(b"A").unwrap().as_dict().unwrap().clone();
        attributes.remove(b"Alt");
        attributes.set(
            "ActualText",
            Object::String(
                b"actual paragraph".to_vec().into(),
                torcular_syntax::lopdf::StringFormat::Literal,
            ),
        );
        paragraph.set("A", Object::Dictionary(attributes));

        let tree = document_structure(&doc).expect("tagged document");
        let Some(StructureKid::Element(part)) = tree.kids.first() else {
            panic!("top-level element missing");
        };
        let Some(StructureKid::Element(paragraph)) = part.kids.first() else {
            panic!("nested element missing");
        };
        assert_eq!(paragraph.alt_text.as_deref(), Some("actual paragraph"));
        assert_eq!(paragraph.actual_text.as_deref(), Some("actual paragraph"));
    }

    #[test]
    fn role_map_resolves_exactly_one_level() {
        let (mut doc, _page_id, _p_elem_id) = tagged_document();
        doc.get_dictionary_mut(structure_root_id(&doc))
            .unwrap()
            .set(
                "RoleMap",
                dictionary! {
                    "Custom" => Object::Name(b"Alias".to_vec().into()),
                    "Alias" => Object::Name(b"Section".to_vec().into()),
                },
            );
        let tree = document_structure(&doc).expect("tagged document");
        let Some(StructureKid::Element(part)) = tree.kids.first() else {
            panic!("top-level element missing");
        };
        // One lookup: Custom -> Alias, not Custom -> Alias -> Section.
        assert_eq!(part.structure_type, "Alias");
    }

    #[test]
    fn cyclic_parent_chains_terminate() {
        let (mut doc, page_id, p_elem_id) = tagged_document();
        // Part is P's parent; make the chain cyclic.
        let part_id = doc
            .get_dictionary(p_elem_id)
            .unwrap()
            .get(b"P")
            .unwrap()
            .as_reference()
            .unwrap();
        doc.get_dictionary_mut(part_id)
            .unwrap()
            .set("P", Object::Reference(p_elem_id));
        let tree = document_structure(&doc).expect("tagged document");
        let found = page_marked_content(&doc, &tree, page_id);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.structure_type, "P");
    }

    #[test]
    fn mcr_page_inherits_from_its_element() {
        let (mut doc, page_id, p_elem_id) = tagged_document();
        let span_id = doc.new_object_id();
        doc.objects.insert(
            span_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec().into()),
                "S" => Object::Name(b"Span".to_vec().into()),
                "P" => Object::Reference(p_elem_id),
                // No /Pg: it inherits the paragraph's page.
                "K" => dictionary! {
                    "Type" => Object::Name(b"MCR".to_vec().into()),
                    "MCID" => Object::Integer(1),
                },
            }),
        );
        doc.get_dictionary_mut(p_elem_id)
            .unwrap()
            .set("K", vec![Object::Integer(0), Object::Reference(span_id)]);
        let tree = document_structure(&doc).expect("tagged document");
        let Some(StructureKid::Element(part)) = tree.kids.first() else {
            panic!("top-level element missing");
        };
        let Some(StructureKid::Element(paragraph)) = part.kids.first() else {
            panic!("nested element missing");
        };
        let Some(StructureKid::Element(span)) = paragraph.kids.iter().find(
            |kid| matches!(kid, StructureKid::Element(element) if element.structure_type == "Span"),
        ) else {
            panic!("span element missing");
        };
        assert_eq!(span.page, Some(page_id));
        match span.kids.first() {
            Some(StructureKid::MarkedContent {
                page: Some(mcr_page),
                mcid,
            }) => {
                assert_eq!(*mcr_page, page_id);
                assert_eq!(*mcid, 1);
            }
            other => panic!("unexpected span kid: {other:?}"),
        }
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

    #[test]
    fn page_structure_reads_only_the_requested_page() {
        let (doc, page_id, _p_elem_id) = tagged_document();
        let nodes = page_structure(&doc, page_id).expect("tagged document");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].structure_type, "Section");
        let paragraph = nodes[0]
            .kids
            .first()
            .expect("paragraph below the mapped Section");
        assert_eq!(paragraph.structure_type, "P");
        assert_eq!(paragraph.mcids, vec![0]);
        assert!(page_structure(&doc, (999, 0)).unwrap().is_empty());
    }
}

/// A page-local slice of the structure tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageStructureNode {
    pub structure_type: String,
    pub actual_text: Option<String>,
    pub alt_text: Option<String>,
    pub page: Option<ObjectId>,
    /// MCIDs directly attached to this element.
    pub mcids: Vec<u32>,
    pub kids: Vec<PageStructureNode>,
}

/// Parse only the structure elements that name content on `page_id`.
///
/// [`document_structure`] materialises the whole tree, which is expensive for
/// a 127k-object tagged document when the caller asks for one page.  This
/// walker reads `/K` one node at a time and prunes subtrees whose `/Pg` names
/// another page.
pub fn page_structure(document: &Document, page_id: ObjectId) -> Option<Vec<PageStructureNode>> {
    let root = structure_root(document)?;
    let role_map = parse_role_map(document, root);
    let membership = page_parent_mcids(document, page_id);
    let mut visited = BTreeSet::new();
    let mut out = Vec::new();
    let mut direct = Vec::new();
    if let Ok(kids) = root.get(b"K") {
        parse_page_kids(
            document,
            kids,
            None,
            page_id,
            &membership,
            &role_map,
            &mut visited,
            0,
            &mut direct,
            &mut out,
        );
    }
    if !direct.is_empty() {
        out.push(PageStructureNode {
            structure_type: "NonStruct".to_string(),
            page: Some(page_id),
            mcids: direct,
            ..PageStructureNode::default()
        });
    }
    Some(out)
}

fn page_parent_mcids(document: &Document, page_id: ObjectId) -> BTreeSet<u32> {
    let Some(key) = struct_parents(document, page_id) else {
        return BTreeSet::new();
    };
    let Some(root) = structure_root(document) else {
        return BTreeSet::new();
    };
    let Some(parent_tree) = root
        .get_deref(b"ParentTree", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
    else {
        return BTreeSet::new();
    };
    let Some(entries) = parent_tree_array(document, parent_tree, key, 0) else {
        return BTreeSet::new();
    };
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.as_ref().and_then(|_| u32::try_from(index).ok()))
        .collect()
}

fn parent_tree_array(
    document: &Document,
    node: &Dictionary,
    key: u32,
    depth: usize,
) -> Option<Vec<Option<StructureRef>>> {
    if depth > 32 {
        return None;
    }
    if let Ok(nums) = node.get_deref(b"Nums", document).and_then(Object::as_array) {
        let mut iter = nums.iter();
        while let (Some(key_obj), Some(value)) = (iter.next(), iter.next()) {
            if key_obj.as_i64().ok() == Some(i64::from(key)) {
                return Some(parent_tree_refs(document, value));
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
                if let Some(found) = parent_tree_array(document, dict, key, depth + 1) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_page_kids(
    document: &Document,
    kids: &Object,
    inherited_page: Option<ObjectId>,
    page_id: ObjectId,
    membership: &BTreeSet<u32>,
    role_map: &BTreeMap<String, String>,
    visited: &mut BTreeSet<ObjectId>,
    depth: usize,
    direct: &mut Vec<u32>,
    out: &mut Vec<PageStructureNode>,
) {
    if depth > 64 {
        return;
    }
    let items: Vec<Object> = match kids {
        Object::Array(array) => array.to_vec(),
        single => vec![single.clone()],
    };
    for item in &items {
        match item {
            Object::Integer(mcid) if *mcid >= 0 => {
                let mcid = *mcid as u32;
                if inherited_page == Some(page_id)
                    || (inherited_page.is_none() && membership.contains(&mcid))
                {
                    direct.push(mcid);
                }
            }
            Object::Reference(id) => {
                if !visited.insert(*id) {
                    continue;
                }
                if let Ok(dict) = document.get_dictionary(*id) {
                    parse_page_node(
                        document,
                        dict,
                        inherited_page,
                        page_id,
                        membership,
                        role_map,
                        visited,
                        depth + 1,
                        direct,
                        out,
                    );
                }
            }
            Object::Dictionary(dict) => parse_page_node(
                document,
                dict,
                inherited_page,
                page_id,
                membership,
                role_map,
                visited,
                depth + 1,
                direct,
                out,
            ),
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_page_node(
    document: &Document,
    dict: &Dictionary,
    inherited_page: Option<ObjectId>,
    page_id: ObjectId,
    membership: &BTreeSet<u32>,
    role_map: &BTreeMap<String, String>,
    visited: &mut BTreeSet<ObjectId>,
    depth: usize,
    direct: &mut Vec<u32>,
    out: &mut Vec<PageStructureNode>,
) {
    let node_type = dict
        .get(b"Type")
        .ok()
        .and_then(|value| value.as_name().ok());
    match node_type {
        Some(b"MCR") => {
            let page = dict
                .get(b"Pg")
                .ok()
                .and_then(|value| value.as_reference().ok())
                .or(inherited_page);
            let mcid = marked_content_id(dict);
            if page == Some(page_id) || (page.is_none() && membership.contains(&mcid)) {
                direct.push(mcid);
            }
        }
        Some(b"OBJR") => {}
        _ => {
            let Some(fields) = parse_element_fields(document, dict, inherited_page, role_map)
            else {
                return;
            };
            let page = fields.page.or(inherited_page);
            let Some(kids) = dict.get(b"K").ok() else {
                // A leaf on another page has nothing for this page.
                if page.is_some_and(|page| page != page_id) {
                    return;
                }
                if fields.mcid.is_some() || page == Some(page_id) {
                    out.push(PageStructureNode {
                        structure_type: fields.structure_type,
                        actual_text: fields.actual_text,
                        alt_text: fields.alt_text,
                        page: page.or(Some(page_id)),
                        mcids: fields.mcid.into_iter().collect(),
                        kids: Vec::new(),
                    });
                }
                return;
            };
            // A Part/Sect can carry the first page's /Pg while its children
            // live on later pages; keep descending and let each child filter
            // itself.  Only the element's own MCIDs are page-local.
            let mut node = PageStructureNode {
                structure_type: fields.structure_type,
                actual_text: fields.actual_text,
                alt_text: fields.alt_text,
                page: page.or(Some(page_id)),
                mcids: if page == Some(page_id) {
                    fields.mcid.into_iter().collect()
                } else {
                    Vec::new()
                },
                kids: Vec::new(),
            };
            parse_page_kids(
                document,
                kids,
                page,
                page_id,
                membership,
                role_map,
                visited,
                depth + 1,
                &mut node.mcids,
                &mut node.kids,
            );
            if !node.mcids.is_empty() || !node.kids.is_empty() {
                out.push(node);
            }
        }
    }
}
