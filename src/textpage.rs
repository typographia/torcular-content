//! Structure-order text extraction for tagged PDFs.
//!
//! A tagged PDF declares its logical reading order in `/StructTreeRoot`: the
//! `/K` arrays of the structure elements, joined to page content through
//! MCIDs.  This module walks that order and builds one [`TextPage`] slice per
//! block-level element.  Untagged pages (or pages whose tags yield no content)
//! fall back to the pdfium visual order.

use std::collections::BTreeSet;

use torcular_syntax::{Document, ObjectId};

use crate::structure::{page_structure, PageStructureNode};
use torcular_layout::{LayoutPage, Rect, TextLine, TextPage};

/// Extract `page_id` in structure order.
///
/// A missing `/StructTreeRoot` is not an error: reading order is undefined for
/// untagged PDFs, so the visual order is the fallback.
pub fn structure_text_page(
    document: &Document,
    page_id: ObjectId,
    layout: &LayoutPage,
) -> Result<TextPage, String> {
    let Some(nodes) = page_structure(document, page_id) else {
        return Ok(layout.build_pdfium_text_page());
    };
    let mut items = Vec::new();
    collect_nodes(&nodes, &mut items);
    dedupe_mcids(&mut items);
    if items.is_empty() {
        return Ok(layout.build_pdfium_text_page());
    }

    let runs = layout.build_text_runs();
    let mut lines = Vec::new();
    for item in items {
        match item {
            ReadingItem::Block(mcids) => {
                let selected: Vec<_> = runs
                    .iter()
                    .filter(|run| run.mcid.is_some_and(|mcid| mcids.contains(&mcid)))
                    .cloned()
                    .collect();
                if selected.is_empty() {
                    continue;
                }
                // Preserve the element's content order.  The structure tree's
                // MCR order is the reading order; sorting lines by baseline
                // would reorder a producer that painted a group bottom-up.
                lines.extend(layout.text_lines_for_runs(&selected).lines);
            }
            ReadingItem::ActualText { text, mcids } => {
                let selected: Vec<_> = runs
                    .iter()
                    .filter(|run| run.mcid.is_some_and(|mcid| mcids.contains(&mcid)))
                    .cloned()
                    .collect();
                let element_lines = layout.text_lines_for_runs(&selected);
                let bbox = element_lines
                    .lines
                    .iter()
                    .fold(Rect::ZERO, |bbox, line| bbox.union(line.bbox));
                let baseline = element_lines.lines.first().map_or(0, |line| line.baseline);
                lines.push(TextLine {
                    text,
                    bbox,
                    baseline,
                    orientation: 0,
                    mcid: None,
                    transform: None,
                    font: None,
                    dir: None,
                    has_eol: false,
                    font_size: 0,
                    char_boxes: Vec::new(),
                    object_rects: Vec::new(),
                });
            }
            ReadingItem::AltText { text, mcids } => {
                let selected: Vec<_> = runs
                    .iter()
                    .filter(|run| run.mcid.is_some_and(|mcid| mcids.contains(&mcid)))
                    .cloned()
                    .collect();
                let element_lines = layout.text_lines_for_runs(&selected);
                if element_lines
                    .lines
                    .iter()
                    .any(|line| !line.text.trim().is_empty())
                {
                    lines.extend(element_lines.lines);
                } else {
                    lines.push(TextLine {
                        text,
                        bbox: Rect::ZERO,
                        baseline: 0,
                        orientation: 0,
                        mcid: None,
                        transform: None,
                        font: None,
                        dir: None,
                        has_eol: false,
                        font_size: 0,
                        char_boxes: Vec::new(),
                        object_rects: Vec::new(),
                    });
                }
            }
        }
    }
    if lines.is_empty() {
        return Ok(layout.build_pdfium_text_page());
    }
    Ok(TextPage { lines })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReadingItem {
    /// A block-level structure element's content, in `/K` order.
    Block(Vec<u32>),
    /// `/ActualText` replaces the element's content with one string.
    ActualText { text: String, mcids: Vec<u32> },
    /// Figure `/Alt`, used only when the figure has no visible text.
    AltText { text: String, mcids: Vec<u32> },
}

/// Inline structure types contribute their MCIDs to the enclosing block
/// instead of starting one.  Everything else is block-like: a paragraph, a
/// table cell, or a grouping element such as `NonStruct`.
fn is_inline_type(kind: &str) -> bool {
    matches!(
        kind,
        "Span"
            | "Link"
            | "Annot"
            | "Quote"
            | "Reference"
            | "Code"
            | "Em"
            | "Strong"
            | "BibEntry"
            | "Warichu"
            | "Ruby"
            | "RB"
            | "RT"
            | "RP"
            | "WT"
            | "WP"
    )
}

fn collect_nodes(nodes: &[PageStructureNode], out: &mut Vec<ReadingItem>) {
    let mut pending: Vec<u32> = Vec::new();
    for node in nodes {
        let all_mcids = collect_node_mcids(node);
        if is_inline_type(&node.structure_type) {
            // Inline /ActualText is usually a space or a ligature hint; the
            // glyph stream already carries the visible text.  Keep the inline
            // MCIDs attached to the enclosing block instead of breaking it.
            pending.extend(all_mcids);
            continue;
        }
        if let Some(text) = &node.actual_text {
            if !all_mcids.is_empty() || node.page.is_some() {
                flush_block(&mut pending, out);
                out.push(ReadingItem::ActualText {
                    text: text.clone(),
                    mcids: all_mcids,
                });
                continue;
            }
        }
        if node.structure_type == "Figure" && node.kids.is_empty() {
            if let Some(alt) = &node.alt_text {
                flush_block(&mut pending, out);
                out.push(ReadingItem::AltText {
                    text: alt.clone(),
                    mcids: all_mcids,
                });
                continue;
            }
        }
        // A block element with block children is a container (Sect, Table,
        // TR, Document); otherwise its own MCIDs are one block.
        let container = node
            .kids
            .iter()
            .any(|kid| !is_inline_type(&kid.structure_type));
        if container {
            flush_block(&mut pending, out);
            if !node.mcids.is_empty() {
                out.push(ReadingItem::Block(node.mcids.clone()));
            }
            collect_nodes(&node.kids, out);
        } else {
            flush_block(&mut pending, out);
            if !all_mcids.is_empty() {
                out.push(ReadingItem::Block(all_mcids));
            }
        }
    }
    flush_block(&mut pending, out);
}

fn collect_node_mcids(node: &PageStructureNode) -> Vec<u32> {
    let mut mcids = node.mcids.clone();
    for kid in &node.kids {
        mcids.extend(collect_node_mcids(kid));
    }
    mcids
}

fn flush_block(pending: &mut Vec<u32>, out: &mut Vec<ReadingItem>) {
    if !pending.is_empty() {
        out.push(ReadingItem::Block(std::mem::take(pending)));
    }
}

fn dedupe_mcids(items: &mut Vec<ReadingItem>) {
    let mut seen = BTreeSet::new();
    let mut result = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match item {
            ReadingItem::Block(mut mcids) => {
                mcids.retain(|mcid| seen.insert(*mcid));
                if !mcids.is_empty() {
                    result.push(ReadingItem::Block(mcids));
                }
            }
            item @ ReadingItem::ActualText { .. } | item @ ReadingItem::AltText { .. } => {
                result.push(item)
            }
        }
    }
    *items = result;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(kind: &str, mcids: Vec<u32>, kids: Vec<PageStructureNode>) -> PageStructureNode {
        PageStructureNode {
            structure_type: kind.to_string(),
            page: Some((3, 0)),
            mcids,
            kids,
            ..PageStructureNode::default()
        }
    }

    fn block_mcids(items: &[ReadingItem]) -> Vec<Vec<u32>> {
        items
            .iter()
            .filter_map(|item| match item {
                ReadingItem::Block(mcids) => Some(mcids.clone()),
                ReadingItem::ActualText { .. } | ReadingItem::AltText { .. } => None,
            })
            .collect()
    }

    #[test]
    fn paragraphs_stay_one_block_and_inline_spans_join_them() {
        let doc = node(
            "Document",
            Vec::new(),
            vec![
                node(
                    "P",
                    Vec::new(),
                    vec![
                        node("Span", vec![1], Vec::new()),
                        node("Span", vec![2], Vec::new()),
                    ],
                ),
                node("P", vec![3], Vec::new()),
            ],
        );
        let mut items = Vec::new();
        collect_nodes(&[doc], &mut items);
        assert_eq!(block_mcids(&items), vec![vec![1, 2], vec![3]]);
    }

    #[test]
    fn inline_actual_text_does_not_break_its_paragraph() {
        let mut span = node("Span", vec![1], Vec::new());
        span.actual_text = Some("\u{a0}".to_string());
        let doc = node(
            "Document",
            Vec::new(),
            vec![node(
                "P",
                Vec::new(),
                vec![span, node("Span", vec![2], Vec::new())],
            )],
        );
        let mut items = Vec::new();
        collect_nodes(&[doc], &mut items);
        assert_eq!(block_mcids(&items), vec![vec![1, 2]]);
        assert!(items
            .iter()
            .all(|item| !matches!(item, ReadingItem::ActualText { .. })));
    }

    #[test]
    fn a_textless_figure_uses_its_alt_text() {
        let mut figure = node("Figure", vec![4], Vec::new());
        figure.alt_text = Some("Black Image".to_string());
        let doc = node("Document", Vec::new(), vec![figure]);
        let mut items = Vec::new();
        collect_nodes(&[doc], &mut items);
        assert_eq!(
            items,
            vec![ReadingItem::AltText {
                text: "Black Image".to_string(),
                mcids: vec![4],
            }]
        );
    }

    #[test]
    fn block_actual_text_replaces_its_children() {
        let mut figure = node("Figure", vec![4], Vec::new());
        figure.actual_text = Some("Actual Text".to_string());
        let doc = node("Document", Vec::new(), vec![figure]);
        let mut items = Vec::new();
        collect_nodes(&[doc], &mut items);
        assert_eq!(
            items,
            vec![ReadingItem::ActualText {
                text: "Actual Text".to_string(),
                mcids: vec![4],
            }]
        );
    }
}
