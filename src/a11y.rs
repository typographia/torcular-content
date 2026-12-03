//! Accessibility report over the tagged-PDF structure tree.
//!
//! The structure tree already carries roles, alternative text and MCID
//! references; this module turns it into a flat, host-facing report instead
//! of exposing the raw kid union.  It is a report, not a rendered DOM: the
//! host maps roles to markup.

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{Document, ObjectId};

use crate::structure::{document_structure, StructureKid};

/// One accessibility node: a structure element or one piece of its content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yNode {
    /// Standard role (after /RoleMap), `#content` or `#object`.
    pub role: String,
    pub alt: Option<String>,
    pub actual_text: Option<String>,
    pub title: Option<String>,
    pub lang: Option<String>,
    /// Zero-based page index, resolved from the element's /Pg.
    pub page: Option<u32>,
    pub mcid: Option<u32>,
    pub kids: Vec<A11yNode>,
}

impl A11yNode {
    /// Alternative text preferred by AT: /Alt, then /ActualText.
    pub fn text_alternative(&self) -> Option<&str> {
        self.alt.as_deref().or(self.actual_text.as_deref())
    }
}

/// Whole-document accessibility report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yReport {
    /// Catalog /Lang.
    pub language: Option<String>,
    pub nodes: Vec<A11yNode>,
    /// Figure elements that carry no /Alt and no /ActualText.
    pub figures_without_alt: usize,
}

/// Build the report, or None when the document is not tagged.
pub fn accessibility_report(document: &Document) -> Option<A11yReport> {
    let tree = document_structure(document)?;
    let pages: BTreeMap<ObjectId, u32> = document
        .get_pages()
        .into_iter()
        .map(|(number, id)| (id, number.saturating_sub(1)))
        .collect();
    let language = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Lang").ok())
        .and_then(|value| value.as_str().ok())
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    let mut report = A11yReport {
        language,
        nodes: Vec::new(),
        figures_without_alt: 0,
    };
    for kid in &tree.kids {
        if let Some(node) = walk(kid, &pages, &mut report.figures_without_alt) {
            report.nodes.push(node);
        }
    }
    Some(report)
}

fn walk(
    kid: &StructureKid,
    pages: &BTreeMap<ObjectId, u32>,
    figures_without_alt: &mut usize,
) -> Option<A11yNode> {
    match kid {
        StructureKid::Element(element) => {
            if element.structure_type == "Figure"
                && element.alt_text.is_none()
                && element.actual_text.is_none()
            {
                *figures_without_alt += 1;
            }
            Some(A11yNode {
                role: element.structure_type.clone(),
                alt: element.alt_text.clone(),
                actual_text: element.actual_text.clone(),
                title: element.title.clone(),
                lang: element.language.clone(),
                page: element.page.and_then(|page| pages.get(&page).copied()),
                mcid: element.mcid,
                kids: element
                    .kids
                    .iter()
                    .filter_map(|kid| walk(kid, pages, figures_without_alt))
                    .collect(),
            })
        }
        StructureKid::MarkedContent { page, mcid } => Some(A11yNode {
            role: "#content".to_string(),
            page: page.and_then(|page| pages.get(&page).copied()),
            mcid: Some(*mcid),
            ..A11yNode::default()
        }),
        StructureKid::ObjectReference { page, object } => Some(A11yNode {
            role: "#object".to_string(),
            title: Some(format!("{} {}", object.0, object.1)),
            page: page.and_then(|page| pages.get(&page).copied()),
            ..A11yNode::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_roles_and_content_for_a_tagged_document() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/a11y_160f.pdf"
        ))
        .expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document().expect("document");
        let report = accessibility_report(&document).expect("structure");
        assert!(!report.nodes.is_empty());
        assert_eq!(report.nodes[0].role, "Document");
        fn count(nodes: &[A11yNode], role: &str) -> usize {
            nodes
                .iter()
                .map(|node| (node.role == role) as usize + count(&node.kids, role))
                .sum()
        }
        assert!(count(&report.nodes, "Table") >= 1);
        assert!(count(&report.nodes, "#content") >= 1);
    }
}
