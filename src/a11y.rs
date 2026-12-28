//! Accessibility report over the tagged-PDF structure tree.
//!
//! The structure tree already carries roles, alternative text and MCID
//! references; this module turns it into a flat, host-facing report instead
//! of exposing the raw kid union, and adds a bounded static rule pass over
//! the same tree plus document metadata, form fields and link annotations.
//! It is a report, not a rendered DOM: the host maps roles to markup.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use torcular_syntax::lopdf::content::Content;
use torcular_syntax::lopdf::{Dictionary, Document, Object, ObjectId, Permissions};

use crate::actions::document_actions;
use crate::annotations::document_annotations;
use crate::forms::document_form_fields;
use crate::metadata::{decode_pdf_string, document_metadata};
use crate::structure::{document_structure, StructureKid};
use std::collections::BTreeSet;

/// One accessibility node: a structure element or one piece of its content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yNode {
    /// Standard role (after /RoleMap), `#content` or `#object`.
    pub role: String,
    pub alt: Option<String>,
    pub actual_text: Option<String>,
    pub summary: Option<String>,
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

/// Severity of one static accessibility finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum A11ySeverity {
    Error,
    Warning,
    Info,
}

impl A11ySeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// One static accessibility finding with a stable machine-readable code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct A11yIssue {
    pub code: String,
    pub severity: A11ySeverity,
    pub message: String,
    /// Zero-based page index when page-scoped.
    pub page: Option<u32>,
    /// Affected structure role or object family (`Figure`, `Link`, `Form`, ...).
    pub role: Option<String>,
}

/// Whole-document accessibility report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yReport {
    /// Catalog /Lang.
    pub language: Option<String>,
    /// Document title from `/Info`/XMP.
    pub title: Option<String>,
    pub nodes: Vec<A11yNode>,
    /// Figure elements that carry no /Alt and no /ActualText.
    pub figures_without_alt: usize,
    /// Static rule findings in deterministic document/code order.
    pub issues: Vec<A11yIssue>,
    /// Simple 0..=100 summary score (warnings cost 5, errors 20).
    pub score: u8,
}

impl A11yReport {
    pub fn issue_count(&self, severity: A11ySeverity) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.severity == severity)
            .count()
    }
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
        .map(decode_pdf_string)
        .filter(|value| !value.trim().is_empty());
    let title = document_metadata(document)
        .title
        .filter(|value| !value.trim().is_empty());
    let mut report = A11yReport {
        language,
        title,
        nodes: Vec::new(),
        figures_without_alt: 0,
        issues: Vec::new(),
        score: 100,
    };
    for kid in &tree.kids {
        if let Some(node) = walk(kid, &pages, &mut report.figures_without_alt) {
            report.nodes.push(node);
        }
    }
    collect_issues(document, &mut report);
    report.issues.sort_by(|left, right| {
        (left.page.unwrap_or(0), left.code.as_str())
            .cmp(&(right.page.unwrap_or(0), right.code.as_str()))
    });
    report.issues.dedup();
    let penalty: u32 = report
        .issues
        .iter()
        .map(|issue| match issue.severity {
            A11ySeverity::Error => 20,
            A11ySeverity::Warning => 5,
            A11ySeverity::Info => 1,
        })
        .sum();
    report.score = 100u32.saturating_sub(penalty) as u8;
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
                summary: element.summary.clone(),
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

fn push_issue(
    issues: &mut Vec<A11yIssue>,
    code: &str,
    severity: A11ySeverity,
    message: impl Into<String>,
    page: Option<u32>,
    role: Option<&str>,
) {
    issues.push(A11yIssue {
        code: code.to_string(),
        severity,
        message: message.into(),
        page,
        role: role.map(str::to_string),
    });
}

fn resolve_dict<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Dictionary> {
    match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn collect_issues(document: &Document, report: &mut A11yReport) {
    let mut issues = Vec::new();
    let marked = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"MarkInfo").ok())
        .and_then(|value| resolve_dict(document, value))
        .and_then(|mark_info| mark_info.get(b"Marked").ok())
        .map(|value| match value {
            Object::Reference(id) => document.get_object(*id).ok(),
            other => Some(other),
        })
        .flatten()
        .and_then(|value| value.as_bool().ok())
        .unwrap_or(false);
    if !marked {
        push_issue(
            &mut issues,
            "a11y.marked-missing",
            A11ySeverity::Warning,
            "catalog /MarkInfo does not declare /Marked true",
            None,
            None,
        );
    }
    let has_outlines = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Outlines").ok())
        .and_then(|value| resolve_dict(document, value))
        .is_some_and(|outlines| outlines.get(b"First").is_ok());
    fn has_content_reference(report: &A11yReport) -> bool {
        fn node_has(node: &A11yNode) -> bool {
            node.role == "#content" || node.mcid.is_some() || node.kids.iter().any(node_has)
        }
        report.nodes.iter().any(node_has)
    }
    if !has_content_reference(report) {
        push_issue(
            &mut issues,
            "a11y.tagged-content",
            A11ySeverity::Warning,
            "structure tree references no marked content (MCID) on any page",
            None,
            None,
        );
    }
    let referenced_objects: BTreeSet<(u32, u16)> = {
        let mut ids = BTreeSet::new();
        if let Some(tree) = document_structure(document) {
            fn collect(kids: &[StructureKid], ids: &mut BTreeSet<(u32, u16)>) {
                for kid in kids {
                    match kid {
                        StructureKid::Element(element) => {
                            collect(&element.kids, ids);
                        }
                        StructureKid::ObjectReference { object, .. } => {
                            ids.insert((object.0, object.1));
                        }
                        StructureKid::MarkedContent { .. } => {}
                    }
                }
            }
            collect(&tree.kids, &mut ids);
        }
        ids
    };
    for annotation in document_annotations(document) {
        if let Some(id) = annotation.id {
            if !referenced_objects.contains(&(id.0, id.1)) {
                let page = annotation.page.saturating_sub(1);
                let mut message = String::new();
                let _ = write!(
                    message,
                    "{} annotation on page {} is not referenced by the structure tree (OBJR)",
                    annotation.subtype,
                    annotation.page
                );
                let (code, role) = if annotation.subtype == "Widget" {
                    ("a11y.tagged-form-fields", "Form")
                } else if matches!(
                    annotation.subtype.as_str(),
                    "Movie" | "Sound" | "Screen" | "RichMedia"
                ) {
                    ("a11y.tagged-multimedia", annotation.subtype.as_str())
                } else {
                    ("a11y.annotation-untagged", annotation.subtype.as_str())
                };
                push_issue(
                    &mut issues,
                    code,
                    A11ySeverity::Warning,
                    message.as_str(),
                    Some(page),
                    Some(role),
                );
            }
        }
    }
    if let Some(state) = &document.encryption_state {
        if !state
            .permissions()
            .contains(Permissions::COPYABLE_FOR_ACCESSIBILITY)
        {
            push_issue(
                &mut issues,
                "a11y.permission-flag",
                A11ySeverity::Warning,
                "encrypted document does not grant accessibility extraction permission",
                None,
                None,
            );
        }
    }
    for (number, page_id) in document.get_pages() {
        let Ok(page) = document.get_dictionary(page_id) else {
            continue;
        };
        let Ok(annots) = page
            .get_deref(b"Annots", document)
            .and_then(Object::as_array)
        else {
            continue;
        };
        for annotation in annots {
            let dict = match annotation {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(dict) = dict else {
                continue;
            };
            let Some(subtype) = dict
                .get(b"Subtype")
                .ok()
                .and_then(|value| value.as_name().ok())
            else {
                continue;
            };
            if subtype != b"Link" {
                continue;
            }
            let has_target = dict.get(b"A").is_ok() || dict.get(b"Dest").is_ok();
            if !has_target {
                push_issue(
                    &mut issues,
                    "a11y.navigation-links",
                    A11ySeverity::Warning,
                    "Link annotation has no action or destination",
                    Some(number.saturating_sub(1)),
                    Some("Link"),
                );
            }
        }
    }
    let mut any_text = false;
    let mut any_image = false;
    for (_, page_id) in document.get_pages() {
        let data = document.get_page_content(page_id);
        let Ok(content) = Content::decode(&data) else {
            continue;
        };
        let resources = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Resources").ok())
            .and_then(|value| match value {
                Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
                Object::Dictionary(dict) => Some(dict.clone()),
                _ => None,
            });
        let xobjects = resources
            .and_then(|resources| resources.get(b"XObject").ok().cloned())
            .and_then(|value| match value {
                Object::Reference(id) => document.get_dictionary(id).ok().cloned(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            });
        for operation in &content.operations {
            match operation.operator.as_ref() {
                "Tj" | "TJ" | "'" | "\"" => any_text = true,
                "BI" => any_image = true,
                "Do" => {
                    let Some(name) = operation
                        .operands
                        .first()
                        .and_then(|value| value.as_name().ok())
                    else {
                        continue;
                    };
                    let Some(value) = xobjects.as_ref().and_then(|dict| dict.get(name).ok()) else {
                        continue;
                    };
                    let is_image = match value {
                        Object::Reference(id) => document
                            .get_dictionary(*id)
                            .ok()
                            .and_then(|dict| dict.get(b"Subtype").ok())
                            .and_then(|value| value.as_name().ok())
                            == Some(b"Image".as_slice()),
                        Object::Dictionary(dict) => dict
                            .get(b"Subtype")
                            .ok()
                            .and_then(|value| value.as_name().ok())
                            == Some(b"Image".as_slice()),
                        _ => false,
                    };
                    if is_image {
                        any_image = true;
                    }
                }
                _ => {}
            }
        }
    }
    if !any_text && any_image {
        push_issue(
            &mut issues,
            "a11y.image-only",
            A11ySeverity::Warning,
            "no page has text operators; document appears to be images of pages",
            None,
            Some("Image"),
        );
    }
    let actions = document_actions(document);
    if !actions.is_empty() {
        push_issue(
            &mut issues,
            "a11y.script",
            A11ySeverity::Warning,
            "document or page carries JavaScript actions",
            None,
            Some("Script"),
        );
    }
    for (number, page_id) in document.get_pages() {
        let timed = document
            .get_dictionary(page_id)
            .ok()
            .is_some_and(|page| page.get(b"Dur").is_ok() || page.get(b"Trans").is_ok());
        if timed {
            push_issue(
                &mut issues,
                "a11y.timed-response",
                A11ySeverity::Info,
                "page sets a timed page transition (/Dur or /Trans)",
                Some(number.saturating_sub(1)),
                None,
            );
        }
    }
    if !has_outlines {
        push_issue(
            &mut issues,
            "a11y.bookmarks-missing",
            A11ySeverity::Info,
            "document has no bookmark outline (/Outlines)",
            None,
            None,
        );
    }
    for (number, page_id) in document.get_pages() {
        let tabs_ok = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Tabs").ok())
            .and_then(|value| match value {
                Object::Reference(id) => document.get_object(*id).ok(),
                other => Some(other),
            })
            .and_then(|value| value.as_name().ok())
            == Some(b"S".as_slice());
        if !tabs_ok {
            push_issue(
                &mut issues,
                "a11y.tabs-missing",
                A11ySeverity::Info,
                "page has no /Tabs /S (structure) tab order",
                Some(number.saturating_sub(1)),
                None,
            );
        }
    }
    if report.language.is_none() {
        push_issue(
            &mut issues,
            "a11y.language-missing",
            A11ySeverity::Warning,
            "document has no /Lang entry; assistive technology cannot choose a voice",
            None,
            None,
        );
    }
    if report.title.is_none() {
        push_issue(
            &mut issues,
            "a11y.title-missing",
            A11ySeverity::Warning,
            "document has no title in /Info or XMP metadata",
            None,
            None,
        );
    }
    let mut heading_level: Option<u8> = None;
    for node in &report.nodes {
        check_node(node, &mut heading_level, &mut issues, false);
    }
    let mut tooltip_message = String::new();
    for field in document_form_fields(document) {
        let missing = field
            .user_name
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty();
        if missing {
            let page = field
                .page
                .or_else(|| field.widgets.iter().find_map(|widget| widget.page));
            tooltip_message.clear();
            let _ = write!(
                tooltip_message,
                "form field {:?} has no /TU tooltip",
                field.name
            );
            push_issue(
                &mut issues,
                "a11y.form-field-tooltip",
                A11ySeverity::Warning,
                tooltip_message.as_str(),
                page.map(|page| page.saturating_sub(1)),
                Some("Form"),
            );
        }
    }
    for annotation in document_annotations(document) {
        if annotation.subtype != "Link" {
            continue;
        }
        let described = annotation
            .contents
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if !described {
            push_issue(
                &mut issues,
                "a11y.link-no-description",
                A11ySeverity::Info,
                "link annotation has no /Contents description",
                Some(annotation.page.saturating_sub(1)),
                Some("Link"),
            );
        }
    }
    report.issues.extend(issues);
}

fn subtree_has_content(node: &A11yNode) -> bool {
    node.role == "#content"
        || node.mcid.is_some()
        || node.kids.iter().any(subtree_has_content)
}

fn subtree_has_object(node: &A11yNode) -> bool {
    node.role == "#object" || node.kids.iter().any(subtree_has_object)
}

fn check_node(
    node: &A11yNode,
    heading_level: &mut Option<u8>,
    issues: &mut Vec<A11yIssue>,
    inside_figure: bool,
) {
    if node.role == "Figure" && node.text_alternative().is_none() {
        push_issue(
            issues,
            "a11y.figure-no-alt",
            A11ySeverity::Warning,
            "Figure has no /Alt or /ActualText alternative",
            node.page,
            Some("Figure"),
        );
    }
    let has_content = node.mcid.is_some()
        || node.role == "#content"
        || node.kids.iter().any(subtree_has_content);
    let has_object = node.role == "#object" || node.kids.iter().any(subtree_has_object);
    if node.text_alternative().is_some() && !has_content {
        push_issue(
            issues,
            "a11y.alt-text-associated",
            A11ySeverity::Warning,
            "alternate text is attached to an element with no page content",
            node.page,
            Some(&node.role),
        );
    }
    if node.text_alternative().is_some() && has_object {
        push_issue(
            issues,
            "a11y.alt-text-hides-annotation",
            A11ySeverity::Warning,
            "alternate text on an element hides an annotation inside it",
            node.page,
            Some(&node.role),
        );
    }
    if node.role == "Formula" && node.text_alternative().is_none() {
        push_issue(
            issues,
            "a11y.formula-no-alt",
            A11ySeverity::Warning,
            "Formula has no /Alt or /ActualText alternative",
            node.page,
            Some("Formula"),
        );
    }
    if node.role == "Figure" && inside_figure {
        push_issue(
            issues,
            "a11y.nested-alt",
            A11ySeverity::Warning,
            "Figure is nested inside another Figure; nested figures need their own role/alt handling",
            node.page,
            Some("Figure"),
        );
    }
    if let Some(level) = heading_level_of(&node.role) {
        if let Some(previous) = *heading_level {
            if level > previous + 1 {
                push_issue(
                    issues,
                    "a11y.heading-skip",
                    A11ySeverity::Warning,
                    format!("heading jumps from H{previous} to H{level}"),
                    node.page,
                    Some(&node.role),
                );
            }
        } else if level > 1 {
            push_issue(
                issues,
                "a11y.heading-first",
                A11ySeverity::Info,
                format!("first heading is H{level} rather than H1"),
                node.page,
                Some(&node.role),
            );
        }
        *heading_level = Some(level);
    }
    if node.role == "LI" && !contains_role(&node.kids, "LBody") {
        push_issue(
            issues,
            "a11y.list-item-body",
            A11ySeverity::Warning,
            "LI list item has no LBody element",
            node.page,
            Some("LI"),
        );
    }
    if node.role == "Table" && !contains_role(&node.kids, "TH") {
        push_issue(
            issues,
            "a11y.table-no-headers",
            A11ySeverity::Warning,
            "Table has no TH header cells",
            node.page,
            Some("Table"),
        );
    }
    if node.role == "Table" && node.summary.as_deref().map(str::trim).unwrap_or_default().is_empty() {
        push_issue(
            issues,
            "a11y.table-summary",
            A11ySeverity::Warning,
            "Table has no /Summary attribute",
            node.page,
            Some("Table"),
        );
    }
    if node.role == "Table" && !contains_role(&node.kids, "TR") {
        push_issue(
            issues,
            "a11y.table-no-rows",
            A11ySeverity::Warning,
            "Table has no TR rows",
            node.page,
            Some("Table"),
        );
    }
    if node.role == "Table" {
        let mut rows = Vec::new();
        collect_nodes_with_role(&node.kids, "TR", &mut rows);
        let counts: Vec<usize> = rows
            .iter()
            .map(|row| {
                row.kids
                    .iter()
                    .filter(|kid| kid.role == "TD" || kid.role == "TH")
                    .count()
            })
            .collect();
        if counts.len() >= 2 && counts.iter().any(|count| *count != counts[0]) {
            push_issue(
                issues,
                "a11y.table-irregular",
                A11ySeverity::Warning,
                "Table rows have different cell counts",
                node.page,
                Some("Table"),
            );
        }
    }
    if node.role == "TR" && !(contains_role(&node.kids, "TD") || contains_role(&node.kids, "TH")) {
        push_issue(
            issues,
            "a11y.table-row-no-cells",
            A11ySeverity::Warning,
            "TR row has no TD or TH cells",
            node.page,
            Some("TR"),
        );
    }
    if node.role == "L" && !contains_role(&node.kids, "LI") {
        push_issue(
            issues,
            "a11y.list-no-items",
            A11ySeverity::Warning,
            "List element has no LI items",
            node.page,
            Some("L"),
        );
    }
    for kid in &node.kids {
        if kid.role == "TR"
            && !matches!(
                node.role.as_str(),
                "Table" | "THead" | "TBody" | "TFoot"
            )
        {
            push_issue(
                issues,
                "a11y.table-row-placement",
                A11ySeverity::Warning,
                "TR row is not inside a Table/THead/TBody/TFoot",
                kid.page,
                Some("TR"),
            );
        }
        if (kid.role == "TD" || kid.role == "TH") && node.role != "TR" {
            push_issue(
                issues,
                "a11y.table-cell-placement",
                A11ySeverity::Warning,
                "TD/TH cell is not inside a TR row",
                kid.page,
                Some(kid.role.as_str()),
            );
        }
        check_node(kid, heading_level, issues, inside_figure || node.role == "Figure");
    }
}

fn heading_level_of(role: &str) -> Option<u8> {
    if role == "H" {
        return Some(1);
    }
    let digits = role.strip_prefix('H')?;
    if digits.len() == 1 && (b'1'..=b'6').contains(&digits.as_bytes()[0]) {
        digits.parse().ok()
    } else {
        None
    }
}

fn collect_nodes_with_role<'a>(nodes: &'a [A11yNode], role: &str, out: &mut Vec<&'a A11yNode>) {
    for node in nodes {
        if node.role == role {
            out.push(node);
        }
        collect_nodes_with_role(&node.kids, role, out);
    }
}

fn contains_role(nodes: &[A11yNode], role: &str) -> bool {
    nodes
        .iter()
        .any(|node| node.role == role || contains_role(&node.kids, role))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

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

    fn tagged_pdf_with_issues() -> Document {
        let mut document = Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let h1 = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "H1",
            "P" => Object::Reference(pages_id),
            "Pg" => Object::Reference(page_id),
        });
        let h3 = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "H3",
            "P" => Object::Reference(pages_id),
            "Pg" => Object::Reference(page_id),
        });
        let figure = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "Figure",
            "P" => Object::Reference(pages_id),
            "Pg" => Object::Reference(page_id),
        });
        let table = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "Table",
            "P" => Object::Reference(pages_id),
            "Pg" => Object::Reference(page_id),
        });
        let root = document.add_object(dictionary! {
            "Type" => "StructTreeRoot",
            "K" => vec![
                Object::Reference(h1),
                Object::Reference(h3),
                Object::Reference(figure),
                Object::Reference(table),
            ],
        });
        let field = document.add_object(dictionary! {
            "FT" => "Tx",
            "T" => Object::string_literal("name"),
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "StructTreeRoot" => Object::Reference(root),
            "AcroForm" => dictionary! {
                "Fields" => vec![Object::Reference(field)],
            },
            "Annots" => Vec::<Object>::new(),
        });
        let link = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        });
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Annots", Object::Array(vec![Object::Reference(link)]));
        document.trailer.set("Root", Object::Reference(catalog));
        document
    }

    #[test]
    fn reports_static_issues_with_codes_and_deterministic_order() {
        let document = tagged_pdf_with_issues();
        let report = accessibility_report(&document).expect("tagged");
        let codes: Vec<&str> = report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect();
        for expected in [
            "a11y.language-missing",
            "a11y.title-missing",
            "a11y.heading-skip",
            "a11y.figure-no-alt",
            "a11y.table-no-headers",
            "a11y.form-field-tooltip",
            "a11y.link-no-description",
            "a11y.marked-missing",
            "a11y.bookmarks-missing",
            "a11y.tabs-missing",
            "a11y.table-no-rows",
            "a11y.annotation-untagged",
            "a11y.navigation-links",
            "a11y.tagged-content",
            "a11y.table-summary",
        ] {
            assert!(codes.contains(&expected), "missing {expected}: {codes:?}");
        }
        assert_eq!(report.figures_without_alt, 1);
        assert_eq!(report.score, 100 - 12 * 5 - 3);
        let figure = report
            .issues
            .iter()
            .find(|issue| issue.code == "a11y.figure-no-alt")
            .unwrap();
        assert_eq!(figure.severity, A11ySeverity::Warning);
        assert_eq!(figure.page, Some(0));
        assert_eq!(figure.role.as_deref(), Some("Figure"));
    }

    #[test]
    fn clean_metadata_and_alt_text_clear_title_language_and_figure_issues() {
        let mut document = tagged_pdf_with_issues();
        document
            .catalog_mut()
            .unwrap()
            .set("Lang", Object::string_literal("en-US"));
        document.trailer.set(
            "Info",
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal("Accessible document"),
            }),
        );
        let report = accessibility_report(&document).expect("tagged");
        let codes: Vec<&str> = report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect();
        assert!(!codes.contains(&"a11y.language-missing"), "{codes:?}");
        assert!(!codes.contains(&"a11y.title-missing"), "{codes:?}");
        assert_eq!(report.language.as_deref(), Some("en-US"));
        assert_eq!(report.title.as_deref(), Some("Accessible document"));
    }
    #[test]
    fn reports_script_actions_and_timed_page_transitions() {
        let mut document = tagged_pdf_with_issues();
        let action = document.add_object(dictionary! {
            "S" => "JavaScript",
            "JS" => Object::string_literal("app.alert(1)"),
        });
        document
            .catalog_mut()
            .unwrap()
            .set("OpenAction", Object::Reference(action));
        let page_id = *document.get_pages().get(&1).unwrap();
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Dur", Object::Real(5.0));
        let report = accessibility_report(&document).expect("tagged");
        let codes: Vec<&str> = report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect();
        assert!(codes.contains(&"a11y.script"), "{codes:?}");
        assert!(codes.contains(&"a11y.timed-response"), "{codes:?}");
        let script = report
            .issues
            .iter()
            .find(|issue| issue.code == "a11y.script")
            .unwrap();
        assert_eq!(script.role.as_deref(), Some("Script"));
        let timed = report
            .issues
            .iter()
            .find(|issue| issue.code == "a11y.timed-response")
            .unwrap();
        assert_eq!(timed.page, Some(0));
    }

}
