//! Layout regions: the translation-facing view of a page.
//!
//! One page's *text lines* (the units a translation may replace) and the
//! *graphic regions* a re-layout must preserve, with the overlap between the
//! two.  Geometry only: no raster, no fonts beyond the item layer, resolution
//! independent (PDF points, bottom-left origin).
//!
//! The command \`torcular layout regions\` serialises this; \`translate\` uses
//! the same computation to keep translated lines out of graphics and to flag
//! text painted on top of an image, pattern or shading.

use torcular_layout::{LayoutPage, Rect};
use torcular_display::{DisplayList, DrawOp};

use crate::PageInfo;

/// The five translation-facing classes.  \`text\` is not a region kind: text
/// lines are the translation units, graphic regions are the keep-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegionKind {
    Image,
    Tiling,
    Shading,
    Vector,
}

impl RegionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Tiling => "tiling",
            Self::Shading => "shading",
            Self::Vector => "vector",
        }
    }
}

/// One merged graphic region, in PDF points.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutRegion {
    pub kind: RegionKind,
    pub bbox: Rect,
    pub ops: u32,
    /// Region area / page area.
    pub page_ratio: f64,
}

impl LayoutRegion {
    pub fn area(&self) -> f64 {
        let (left, bottom, right, top) = rect_points(&self.bbox);
        ((right - left) * (top - bottom)).max(0.0)
    }
}

/// How much of one text line sits on one graphic region.
#[derive(Clone, Debug, PartialEq)]
pub struct RegionOverlap {
    pub kind: RegionKind,
    /// Fraction of the line covered by the region.
    pub ratio: f64,
    /// Region area / page area.
    pub page_ratio: f64,
    /// A page-wide fill (>= 50% of the page) is paper, not an obstruction.
    pub background: bool,
}

impl RegionOverlap {
    /// Text painted on a non-background graphic (a caption on a photo, a
    /// label inside a pattern).
    pub fn is_over_graphic(&self) -> bool {
        !self.background && self.ratio >= 0.5
    }
}

/// One translatable line with the graphics underneath it.
#[derive(Clone, Debug, PartialEq)]
pub struct RegionTextLine {
    pub text: String,
    pub bbox: Rect,
    pub angle_deg: f64,
    pub vertical: bool,
    pub rtl: bool,
    /// Highest-ratio overlaps first; at most four.
    pub overlaps: Vec<RegionOverlap>,
}

impl RegionTextLine {
    /// The strongest non-background overlap, if the line sits on a graphic.
    pub fn over_graphic(&self) -> Option<&RegionOverlap> {
        self.overlaps
            .iter()
            .find(|overlap| overlap.is_over_graphic())
    }

    /// The dominant class: the strongest non-background region, else \`text\`.
    pub fn kind(&self) -> &'static str {
        self.over_graphic()
            .map(|overlap| overlap.kind.as_str())
            .unwrap_or("text")
    }
}

/// Everything the translation layer needs to know about one page.
#[derive(Clone, Debug, PartialEq)]
pub struct PageRegions {
    pub page: u32,
    pub text_lines: Vec<RegionTextLine>,
    pub regions: Vec<LayoutRegion>,
}

fn points(micro: i64) -> f64 {
    micro as f64 / 1_000_000.0
}

fn rect_points(rect: &Rect) -> (f64, f64, f64, f64) {
    (
        points(rect.left),
        points(rect.bottom),
        points(rect.right),
        points(rect.top),
    )
}

/// Computes the page's text lines and graphic regions from a finished page.
///
/// \`layout\` supplies the text (item layer); \`display_list\` supplies the
/// graphics (leaf draw ops).  Both must come from the same page run.
pub fn page_regions(
    layout: &LayoutPage,
    display_list: &DisplayList,
    page: &PageInfo,
) -> PageRegions {
    let items = layout.text_items();
    let mut lines: Vec<(Rect, String, f64, bool, bool)> = Vec::new();
    for line in layout.text_item_lines() {
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for index in &line.items {
            let Some(item) = items.get(*index as usize) else {
                continue;
            };
            let start = item.glyph_start as usize;
            let end = start.saturating_add(item.glyph_len as usize);
            for rect in layout
                .bboxes
                .iter()
                .skip(start)
                .take(end.saturating_sub(start))
            {
                let (left, bottom, right, top) = rect_points(rect);
                bbox = Some(match bbox {
                    Some((l, b, r, t)) => (l.min(left), b.min(bottom), r.max(right), t.max(top)),
                    None => (left, bottom, right, top),
                });
            }
        }
        let Some((left, bottom, right, top)) = bbox else {
            continue;
        };
        lines.push((
            Rect::new(
                (left * 1_000_000.0).round() as i64,
                (bottom * 1_000_000.0).round() as i64,
                (right * 1_000_000.0).round() as i64,
                (top * 1_000_000.0).round() as i64,
            ),
            line.text.clone(),
            line.angle_deg,
            line.vertical,
            line.rtl,
        ));
    }

    let (crop_left, crop_bottom, crop_right, crop_top) = rect_points(&page.page_box.crop);
    let page_area = (crop_right - crop_left) * (crop_top - crop_bottom);
    let mut boxes = Vec::new();
    collect_region_boxes(&display_list.ops, page_area, &mut boxes);
    let regions: Vec<LayoutRegion> = merge_regions(boxes)
        .into_iter()
        .map(|region| LayoutRegion {
            kind: region.kind,
            bbox: region.rect(),
            ops: region.ops,
            page_ratio: region.area() / page_area.max(1e-9),
        })
        .collect();

    let text_lines = lines
        .into_iter()
        .filter(|(_, text, _, _, _)| !text.trim().is_empty())
        .map(|(bbox, text, angle_deg, vertical, rtl)| {
            let (left, bottom, right, top) = rect_points(&bbox);
            let line_area = ((right - left) * (top - bottom)).max(1e-9);
            let mut overlaps: Vec<RegionOverlap> = regions
                .iter()
                .filter_map(|region| {
                    let (r_left, r_bottom, r_right, r_top) = rect_points(&region.bbox);
                    let width = right.min(r_right) - left.max(r_left);
                    let height = top.min(r_top) - bottom.max(r_bottom);
                    if width <= 0.0 || height <= 0.0 {
                        return None;
                    }
                    let ratio = (width * height) / line_area;
                    (ratio >= 0.1).then_some(RegionOverlap {
                        kind: region.kind,
                        ratio,
                        page_ratio: region.page_ratio,
                        background: region.page_ratio >= 0.5,
                    })
                })
                .collect();
            overlaps.sort_by(|a, b| b.ratio.total_cmp(&a.ratio));
            overlaps.truncate(4);
            RegionTextLine {
                text,
                bbox,
                angle_deg,
                vertical,
                rtl,
                overlaps,
            }
        })
        .collect();

    PageRegions {
        page: page.index,
        text_lines,
        regions,
    }
}

/// Finds the text line a source box belongs to: the line whose box overlaps
/// it the most.  Used to attach region information to translated blocks,
/// whose boxes may span several item lines.
pub fn line_for_box<'a>(regions: &'a PageRegions, bbox: &Rect) -> Option<&'a RegionTextLine> {
    let (left, bottom, right, top) = rect_points(bbox);
    let mut best: Option<(f64, &RegionTextLine)> = None;
    for line in &regions.text_lines {
        let (l_left, l_bottom, l_right, l_top) = rect_points(&line.bbox);
        let width = right.min(l_right) - left.max(l_left);
        let height = top.min(l_top) - bottom.max(l_bottom);
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        let area = width * height;
        if best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, line));
        }
    }
    best.map(|(_, line)| line)
}

#[derive(Debug)]
struct RegionBox {
    kind: RegionKind,
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
    ops: u32,
}

impl RegionBox {
    fn new(kind: RegionKind, rect: Rect) -> Self {
        let (left, bottom, right, top) = rect_points(&rect);
        Self {
            kind,
            left,
            bottom,
            right,
            top,
            ops: 1,
        }
    }

    fn area(&self) -> f64 {
        ((self.right - self.left) * (self.top - self.bottom)).max(0.0)
    }

    fn rect(&self) -> Rect {
        Rect::new(
            (self.left * 1_000_000.0).round() as i64,
            (self.bottom * 1_000_000.0).round() as i64,
            (self.right * 1_000_000.0).round() as i64,
            (self.top * 1_000_000.0).round() as i64,
        )
    }
}

fn collect_region_boxes(ops: &[DrawOp], page_area: f64, out: &mut Vec<RegionBox>) {
    for op in ops {
        match op {
            DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } | DrawOp::Clip { ops, .. } => {
                collect_region_boxes(ops, page_area, out);
            }
            DrawOp::CmykGroup { cmy, k, .. } => {
                collect_region_boxes(cmy, page_area, out);
                collect_region_boxes(k, page_area, out);
            }
            DrawOp::Image { bbox, .. } => out.push(RegionBox::new(RegionKind::Image, *bbox)),
            DrawOp::TilingPattern { bbox, .. } | DrawOp::StencilMask { bbox, .. } => {
                out.push(RegionBox::new(RegionKind::Tiling, *bbox));
            }
            DrawOp::Shading { bbox, .. } => out.push(RegionBox::new(RegionKind::Shading, *bbox)),
            DrawOp::Path {
                bbox,
                stroke,
                glyph,
                ..
            } => {
                // Text is emitted from the item layer; a full-page fill is
                // the paper, not a preserved graphic.
                if glyph.is_some() {
                    continue;
                }
                let region = RegionBox::new(RegionKind::Vector, *bbox);
                if stroke.is_none() && region.area() >= page_area * 0.9 {
                    continue;
                }
                out.push(region);
            }
            DrawOp::Glyph { .. } | DrawOp::GlyphRun { .. } | DrawOp::GlyphPath { .. } => {}
        }
    }
}

fn regions_overlap(a: &RegionBox, b: &RegionBox, gap: f64) -> bool {
    a.left <= b.right + gap
        && b.left <= a.right + gap
        && a.bottom <= b.top + gap
        && b.bottom <= a.top + gap
}

/// Unions same-kind boxes that touch or overlap; a table's rules collapse
/// into one region while separate logos stay apart.
fn merge_regions(mut boxes: Vec<RegionBox>) -> Vec<RegionBox> {
    boxes.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.left.total_cmp(&b.left)));
    let mut out: Vec<RegionBox> = Vec::new();
    for region in boxes {
        let mut merged = region;
        let gap = if merged.kind == RegionKind::Vector {
            1.0
        } else {
            0.0
        };
        let mut index = 0;
        while index < out.len() {
            if out[index].kind == merged.kind && regions_overlap(&out[index], &merged, gap) {
                let mut grown = out.remove(index);
                grown.left = grown.left.min(merged.left);
                grown.bottom = grown.bottom.min(merged.bottom);
                grown.right = grown.right.max(merged.right);
                grown.top = grown.top.max(merged.top);
                grown.ops += merged.ops;
                merged = grown;
                index = 0;
            } else {
                index += 1;
            }
        }
        out.push(merged);
    }
    out.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| b.area().total_cmp(&a.area()))
            // Equal areas must not depend on display-list order: the
            // translation-facing view is geometry, so break ties by position.
            .then_with(|| a.left.total_cmp(&b.left))
            .then_with(|| a.bottom.total_cmp(&b.bottom))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(kind: RegionKind, left: f64, bottom: f64, right: f64, top: f64) -> RegionBox {
        RegionBox {
            kind,
            left,
            bottom,
            right,
            top,
            ops: 1,
        }
    }

    #[test]
    fn merge_regions_unions_touching_vector_boxes_and_keeps_kinds_apart() {
        let boxes = vec![
            region(RegionKind::Vector, 0.0, 0.0, 10.0, 10.0),
            // Within the 1 pt vector gap: merges with the first box.
            region(RegionKind::Vector, 10.5, 0.0, 20.0, 10.0),
            // Far away: stays a second vector region.
            region(RegionKind::Vector, 40.0, 0.0, 50.0, 10.0),
            // Overlaps the merged vector box but has another kind.
            region(RegionKind::Image, 5.0, 5.0, 15.0, 15.0),
        ];
        let merged = merge_regions(boxes);
        assert_eq!(merged.len(), 3, "{merged:?}");
        let vector: Vec<_> = merged
            .iter()
            .filter(|region| region.kind == RegionKind::Vector)
            .collect();
        assert_eq!(vector.len(), 2);
        assert_eq!(vector[0].left, 0.0);
        assert_eq!(vector[0].right, 20.0);
        assert_eq!(vector[0].ops, 2);
        let image: Vec<_> = merged
            .iter()
            .filter(|region| region.kind == RegionKind::Image)
            .collect();
        assert_eq!(image.len(), 1);
        assert_eq!(image[0].left, 5.0);
        assert_eq!(image[0].right, 15.0);
    }

    #[test]
    fn merge_regions_does_not_bridge_a_large_gap() {
        let merged = merge_regions(vec![
            region(RegionKind::Vector, 0.0, 0.0, 10.0, 10.0),
            region(RegionKind::Vector, 30.0, 0.0, 40.0, 10.0),
        ]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn over_graphic_needs_a_non_background_majority() {
        let mut line = RegionTextLine {
            text: "Caption".into(),
            bbox: Rect::new(0, 0, 1_000_000, 1_000_000),
            angle_deg: 0.0,
            vertical: false,
            rtl: false,
            overlaps: vec![
                RegionOverlap {
                    kind: RegionKind::Shading,
                    ratio: 1.0,
                    page_ratio: 0.8,
                    background: true,
                },
                RegionOverlap {
                    kind: RegionKind::Image,
                    ratio: 0.87,
                    page_ratio: 0.03,
                    background: false,
                },
            ],
        };
        assert_eq!(line.kind(), "image");
        line.overlaps[1].ratio = 0.2;
        assert_eq!(line.kind(), "text");
        assert!(line.over_graphic().is_none());
    }
}
