//! Faux-redaction audit.
//!
//! [`audit_redactions`] finds opaque covers painted over text that is still
//! extractable (a "faux redaction") and `/Redact` annotations that were placed
//! but never applied.  Detection works on the completed page display list and
//! layout: text and rectangle paint order come from the display list, while
//! glyph boxes, characters and colours come from the layout page.
//!
//! A rectangle counts as a cover only when it is a single axis-aligned filled
//! rectangle with no stroke, painted strictly after the text it overlaps, and
//! dark enough against the text colour (WCAG contrast below 3.0).  Translucent
//! rectangles and hidden `Square` annotations are ignored.  Errors while
//! interpreting a page fail closed instead of returning an empty finding list.

use std::collections::VecDeque;

use rustc_hash::FxHashMap;
use torcular_display::{DrawOp, PathSegment};
use torcular_layout::{Coord, GlyphView, LayoutPage};

use crate::annotations::document_annotations;
use crate::page::document_info;
use crate::Interpreter;

const COVER_FRACTION: f64 = 0.4;
const WORD_FRACTION: f64 = 0.5;
const COVER_CONTRAST: f64 = 3.0;

/// What the audit found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedactionFindingKind {
    /// An opaque filled rectangle covers text that is still extractable.
    CoveredText,
    /// A `/Redact` annotation was placed but never applied.
    UnappliedMark,
}

impl RedactionFindingKind {
    /// Stable machine-readable finding id.
    pub fn id(self) -> &'static str {
        match self {
            Self::CoveredText => "covered-text",
            Self::UnappliedMark => "unapplied-mark",
        }
    }
}

/// One audit finding.
#[derive(Clone, Debug, PartialEq)]
pub struct RedactionFinding {
    /// 1-based page number.
    pub page: u32,
    pub kind: RedactionFindingKind,
    /// Cover rectangle `[left, bottom, right, top]` in PDF user-space points.
    pub rect: [f64; 4],
    /// Extractable text hidden by the cover.
    pub covered_text: String,
}

/// A typed audit failure.  The audit fails closed on unreadable content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditError {
    pub message: String,
}

impl std::fmt::Display for AuditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuditError {}

fn error(message: impl Into<String>) -> AuditError {
    AuditError {
        message: message.into(),
    }
}

#[cold]
fn page_error(page: u32, message: &str) -> AuditError {
    error(format!("page {page}: {message}"))
}

#[cold]
fn stream_decode_error(err: &dyn std::fmt::Display) -> AuditError {
    error(format!("content stream could not be decoded: {err}"))
}

fn strict_inflate_ok(input: &[u8], zlib_header: bool) -> bool {
    use zlib_rs::{Inflate, InflateFlush, Status};

    let mut inflater = Inflate::new(zlib_header, 15);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut consumed = 0usize;
    loop {
        if consumed >= input.len() {
            return false;
        }
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();
        let status = match inflater.decompress(&input[consumed..], &mut chunk, InflateFlush::NoFlush)
        {
            Ok(status) => status,
            Err(_) => return false,
        };
        consumed += (inflater.total_in() - before_in) as usize;
        let produced = (inflater.total_out() - before_out) as usize;
        if status == Status::StreamEnd {
            return true;
        }
        if consumed == before_in as usize && produced == 0 {
            return false;
        }
    }
}

fn strict_flate_ok(input: &[u8]) -> bool {
    if input.is_empty() {
        return true;
    }
    strict_inflate_ok(input, true) || (input.len() > 2 && strict_inflate_ok(&input[2..], false))
}

fn validate_stream(stream: &torcular_syntax::lopdf::Stream) -> Result<(), AuditError> {
    let filters = stream.filters().unwrap_or_default();
    if !filters.is_empty()
        && filters
            .iter()
            .all(|filter| *filter == b"FlateDecode" || *filter == b"Fl")
        && !strict_flate_ok(&stream.content)
    {
        return Err(stream_decode_error(&"corrupt FlateDecode stream"));
    }
    stream
        .decompressed_content()
        .map_err(|err| stream_decode_error(&err))?;
    Ok(())
}

fn check_content_streams(
    document: &torcular_syntax::Document,
    page_id: torcular_syntax::lopdf::ObjectId,
) -> Result<(), AuditError> {
    let page = document
        .get_dictionary(page_id)
        .map_err(|err| page_error(0, &err.to_string()))?;
    let Ok(contents) = page.get(b"Contents") else {
        return Ok(());
    };
    let resolved = match contents {
        torcular_syntax::lopdf::Object::Reference(id) => document
            .get_object(*id)
            .map_err(|err| page_error(0, &err.to_string()))?,
        other => other,
    };
    match resolved {
        torcular_syntax::lopdf::Object::Array(items) => {
            for item in items {
                let stream = match item {
                    torcular_syntax::lopdf::Object::Reference(id) => document
                        .get_object(*id)
                        .map_err(|err| page_error(0, &err.to_string()))?
                        .as_stream()
                        .map_err(|err| page_error(0, &err.to_string()))?,
                    torcular_syntax::lopdf::Object::Stream(stream) => stream,
                    _ => continue,
                };
                validate_stream(stream)?;
            }
        }
        torcular_syntax::lopdf::Object::Stream(stream) => {
            validate_stream(stream)?;
        }
        _ => {}
    }
    Ok(())
}

/// Audit every page for faux redactions and unapplied redaction marks.
pub fn audit_redactions(document: &torcular_syntax::Document) -> Result<Vec<RedactionFinding>, AuditError> {
    let info = document_info(document).map_err(|err| error(err.to_string()))?;
    let annotations = document_annotations(document);
    let mut out = Vec::new();
    for page in &info.pages {
        let mut interpreter = Interpreter::for_page(
            document,
            page.object_id,
            page.index,
            page.page_box.clone(),
        );
        check_content_streams(document, page.object_id)?;
        interpreter.set_paint_glyphs(true);
        interpreter
            .run_page(document, page.object_id)
            .map_err(|err| page_error(page.index, &err.message))?;
        let (layout, display) = interpreter.finish_page();
        let mut scan = PageScan::new(&layout);
        scan.walk(&display.ops, &mut 0);
        for cover in scan.covers() {
            if let Some(covered_text) = scan.hidden_text(cover, true) {
                out.push(RedactionFinding {
                    page: page.index,
                    kind: RedactionFindingKind::CoveredText,
                    rect: cover.rect,
                    covered_text,
                });
            }
        }
        for annotation in annotations
            .iter()
            .filter(|annotation| annotation.page == page.index)
        {
            let Some(rect) = annotation.rect.map(rect_points) else {
                continue;
            };
            let rect = normalize(rect);
            match annotation.subtype.as_str() {
                "Redact" => {
                    let cover = Cover {
                        order: u32::MAX,
                        rect,
                        fill: [0.0, 0.0, 0.0],
                    };
                    if let Some(covered_text) = scan.hidden_text(&cover, false) {
                        out.push(RedactionFinding {
                            page: page.index,
                            kind: RedactionFindingKind::UnappliedMark,
                            rect,
                            covered_text,
                        });
                    }
                }
                "Square" => {
                    if annotation.flags & 2 != 0 || annotation.flags & 32 != 0 {
                        continue;
                    }
                    if annotation.opacity.unwrap_or(1.0) < 1.0 {
                        continue;
                    }
                    let Some(fill) = annotation.fill_color else {
                        continue;
                    };
                    let cover = Cover {
                        order: u32::MAX,
                        rect,
                        fill: [
                            f64::from(fill[0]),
                            f64::from(fill[1]),
                            f64::from(fill[2]),
                        ],
                    };
                    if let Some(covered_text) = scan.hidden_text(&cover, true) {
                        out.push(RedactionFinding {
                            page: page.index,
                            kind: RedactionFindingKind::CoveredText,
                            rect,
                            covered_text,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

fn rect_points(rect: torcular_layout::Rect) -> [f64; 4] {
    [
        rect.left as f64 / 1_000_000.0,
        rect.bottom as f64 / 1_000_000.0,
        rect.right as f64 / 1_000_000.0,
        rect.top as f64 / 1_000_000.0,
    ]
}

fn normalize(rect: [f64; 4]) -> [f64; 4] {
    [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ]
}

struct Cover {
    order: u32,
    rect: [f64; 4],
    fill: [f64; 3],
}

struct Word {
    text: String,
    bbox: [f64; 4],
    fill: [f64; 3],
    /// Layout glyph indices making up this word.
    glyphs: Vec<usize>,
}

struct Line {
    bbox: [f64; 4],
    text: String,
    words: Vec<Word>,
}

struct PageScan<'a> {
    layout: &'a LayoutPage,
    glyph_order: Vec<Option<u32>>,
    origin_map: FxHashMap<(Coord, Coord), VecDeque<usize>>,
    covers: Vec<Cover>,
    lines: Vec<Line>,
}

impl<'a> PageScan<'a> {
    fn new(layout: &'a LayoutPage) -> Self {
        let mut origin_map: FxHashMap<(Coord, Coord), VecDeque<usize>> = FxHashMap::default();
        for index in 0..layout.glyphs.len() {
            let origin = layout.glyph_origin(index);
            origin_map
                .entry((origin.x, origin.y))
                .or_default()
                .push_back(index);
        }
        let lines = build_lines(layout);
        Self {
            layout,
            glyph_order: vec![None; layout.glyphs.len()],
            origin_map,
            covers: Vec::new(),
            lines,
        }
    }

    fn covers(&self) -> &[Cover] {
        &self.covers
    }

    fn walk(&mut self, ops: &[DrawOp], order: &mut u32) {
        for op in ops {
            let current = *order;
            *order = order.saturating_add(1);
            match op {
                DrawOp::Path {
                    segments,
                    fill,
                    stroke,
                    glyph,
                    ..
                } => {
                    if let Some(snap) = glyph {
                        self.mark_glyph(snap.origin.x, snap.origin.y, current);
                    } else if stroke.is_none() {
                        if let Some(fill) = fill {
                            if fill[3] >= 0.99 {
                                if let Some(rect) = rectangle_from_segments(segments) {
                                    self.covers.push(Cover {
                                        order: current,
                                        rect,
                                        fill: [
                                            f64::from(fill[0]),
                                            f64::from(fill[1]),
                                            f64::from(fill[2]),
                                        ],
                                    });
                                }
                            }
                        }
                    }
                }
                DrawOp::GlyphPath { glyph, .. } => {
                    self.mark_glyph(glyph.origin.x, glyph.origin.y, current);
                }
                DrawOp::Glyph { origin, .. } => {
                    self.mark_glyph(origin.x, origin.y, current);
                }
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::SoftMask { ops, .. }
                | DrawOp::StencilMask { ops, .. } => {
                    self.walk(ops, order);
                }
                DrawOp::CmykGroup { cmy, k, .. } => {
                    self.walk(cmy, order);
                    self.walk(k, order);
                }
                _ => {}
            }
        }
    }

    fn mark_glyph(&mut self, x: Coord, y: Coord, order: u32) {
        if let Some(queue) = self.origin_map.get_mut(&(x, y)) {
            if let Some(index) = queue.pop_front() {
                if let Some(slot) = self.glyph_order.get_mut(index) {
                    *slot = Some(order);
                }
            }
        }
    }

    fn hidden_text(&self, cover: &Cover, check_contrast: bool) -> Option<String> {
        let mut covered = String::new();
        for line in &self.lines {
            if !line_hidden(line, cover, &self.glyph_order, check_contrast) {
                continue;
            }
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            if !covered.is_empty() {
                covered.push(' ');
            }
            covered.push_str(text);
        }
        (!covered.trim().is_empty()).then_some(covered)
    }
}

fn build_lines(layout: &LayoutPage) -> Vec<Line> {
    let mut lines = Vec::new();
    for block in layout.blocks() {
        for line in &block.lines {
            let mut words: Vec<Word> = Vec::new();
            let mut current: Option<Word> = None;
            let mut flush = |word: &mut Option<Word>, words: &mut Vec<Word>| {
                if let Some(word) = word.take() {
                    if !word.text.trim().is_empty() {
                        words.push(word);
                    }
                }
            };
            for run in layout.line_runs(line) {
                for index in run.glyphs() {
                    let Some(view) = layout.glyph(index) else {
                        continue;
                    };
                    let text = glyph_text(layout, &view);
                    if text.chars().all(char::is_whitespace) {
                        flush(&mut current, &mut words);
                        continue;
                    }
                    let bbox = rect_points(view.bbox_tight);
                    let fill = [
                        f64::from(view.style.fill_rgb[0]) / 255.0,
                        f64::from(view.style.fill_rgb[1]) / 255.0,
                        f64::from(view.style.fill_rgb[2]) / 255.0,
                    ];
                    let gap = current.as_ref().is_some_and(|word| {
                        bbox[0] - word.bbox[2] > font_gap(view)
                    });
                    if gap {
                        flush(&mut current, &mut words);
                    }
                    match current.as_mut() {
                        Some(word) => {
                            word.text.push_str(&text);
                            word.bbox = [
                                word.bbox[0].min(bbox[0]),
                                word.bbox[1].min(bbox[1]),
                                word.bbox[2].max(bbox[2]),
                                word.bbox[3].max(bbox[3]),
                            ];
                            word.glyphs.push(index);
                        }
                        None => {
                            current = Some(Word {
                                text,
                                bbox,
                                fill,
                                glyphs: vec![index],
                            });
                        }
                    }
                }
            }
            flush(&mut current, &mut words);
            lines.push(Line {
                bbox: rect_points(line.bbox),
                text: line.text.clone(),
                words,
            });
        }
    }
    lines
}

fn font_gap(view: GlyphView<'_>) -> f64 {
    (view.style.font_size as f64 / 1_000_000.0) * 0.5
}

fn glyph_text(layout: &LayoutPage, view: &GlyphView<'_>) -> String {
    if let Some(ch) = view.glyph.text.as_char() {
        return ch.to_string();
    }
    view.glyph
        .text
        .as_id()
        .and_then(|id| layout.texts.get(id as usize))
        .map(|text| text.to_string())
        .unwrap_or_default()
}

fn line_hidden(
    line: &Line,
    cover: &Cover,
    glyph_order: &[Option<u32>],
    check_contrast: bool,
) -> bool {
    let mut total_ink = 0.0;
    let mut covered_ink = 0.0;
    for word in &line.words {
        let area = rect_area(word.bbox);
        if area <= 0.0 {
            continue;
        }
        let order_ok = word.glyphs.iter().all(|index| {
            glyph_order
                .get(*index)
                .copied()
                .flatten()
                .is_some_and(|order| order < cover.order)
        });
        let hidden = intersection_area(word.bbox, cover.rect);
        if check_contrast && contrast(word.fill, cover.fill) >= COVER_CONTRAST {
            continue;
        }
        if order_ok {
            total_ink += area;
            covered_ink += hidden;
        }
        if order_ok && hidden / area >= WORD_FRACTION {
            return true;
        }
    }
    if total_ink > 0.0 && covered_ink / total_ink >= COVER_FRACTION {
        return true;
    }
    let line_area = rect_area(line.bbox);
    if line_area > 0.0 && intersection_area(line.bbox, cover.rect) / line_area >= COVER_FRACTION {
        let any_word = line.words.iter().any(|word| {
            if check_contrast && contrast(word.fill, cover.fill) >= COVER_CONTRAST {
                return false;
            }
            let order_ok = word.glyphs.iter().all(|index| {
                glyph_order
                    .get(*index)
                    .copied()
                    .flatten()
                    .is_some_and(|order| order < cover.order)
            });
            order_ok && intersection_area(word.bbox, cover.rect) > 0.0
        });
        if any_word {
            return true;
        }
    }
    false
}

fn rectangle_from_segments(segments: &[PathSegment]) -> Option<[f64; 4]> {
    if segments.len() != 5 {
        return None;
    }
    let mut points = Vec::with_capacity(4);
    for (index, segment) in segments.iter().enumerate() {
        match segment {
            PathSegment::MoveTo(point) if index == 0 => points.push(point),
            PathSegment::LineTo(point) if (1..=3).contains(&index) => points.push(point),
            PathSegment::Close if index == 4 => {}
            _ => return None,
        }
    }
    if points.len() != 4 {
        return None;
    }
    let mut xs: Vec<i64> = points.iter().map(|point| point.x).collect();
    let mut ys: Vec<i64> = points.iter().map(|point| point.y).collect();
    xs.sort_unstable();
    ys.sort_unstable();
    let (left, right) = (xs[0], xs[3]);
    let (bottom, top) = (ys[0], ys[3]);
    if !(xs[0] == xs[1] && xs[1] < xs[2] && xs[2] == xs[3])
        || !(ys[0] == ys[1] && ys[1] < ys[2] && ys[2] == ys[3])
    {
        return None;
    }
    if right <= left || top <= bottom {
        return None;
    }
    let corners = [(left, bottom), (right, bottom), (right, top), (left, top)];
    for (x, y) in points.iter().map(|point| (point.x, point.y)) {
        if !corners.contains(&(x, y)) {
            return None;
        }
    }
    let mut unique = Vec::with_capacity(4);
    for point in points.iter().map(|point| (point.x, point.y)) {
        if !unique.contains(&point) {
            unique.push(point);
        }
    }
    if unique.len() != 4 {
        return None;
    }
    Some([
        left as f64 / 1_000_000.0,
        bottom as f64 / 1_000_000.0,
        right as f64 / 1_000_000.0,
        top as f64 / 1_000_000.0,
    ])
}

fn rect_area(rect: [f64; 4]) -> f64 {
    (rect[2] - rect[0]).max(0.0) * (rect[3] - rect[1]).max(0.0)
}

fn intersection_area(a: [f64; 4], b: [f64; 4]) -> f64 {
    let rect = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    rect_area(rect)
}

fn luminance(rgb: [f64; 3]) -> f64 {
    let linear = rgb.map(|channel| {
        let channel = channel.clamp(0.0, 1.0);
        if channel <= 0.03928 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
}

fn contrast(a: [f64; 3], b: [f64; 3]) -> f64 {
    let (l1, l2) = (luminance(a), luminance(b));
    let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn pdf(content: &str, annots: Vec<Object>, translucent: bool) -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            content.as_bytes().to_vec(),
        ));
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let mut resources = dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        };
        if translucent {
            let gs_id = document.add_object(dictionary! {
                "Type" => "ExtGState",
                "ca" => 0.5,
            });
            resources.set("ExtGState", dictionary! { "GS1" => gs_id });
        }
        let resources_id = document.add_object(resources);
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        };
        if !annots.is_empty() {
            page.set("Annots", Object::Array(annots));
        }
        let page_id = document.add_object(page);
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn audit(content: &str) -> Vec<RedactionFinding> {
        let bytes = pdf(content, Vec::new(), false);
        let document = Document::load_mem(&bytes).unwrap();
        audit_redactions(&document).expect("audit")
    }

    #[test]
    fn faux_redaction_is_found() {
        let findings = audit(
            "BT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n0 g\n100 688 220 32 re f\n",
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].page, 1);
        assert_eq!(findings[0].kind, RedactionFindingKind::CoveredText);
        assert_eq!(findings[0].rect, [100.0, 688.0, 320.0, 720.0]);
        assert!(findings[0].covered_text.contains("SECRET"), "{findings:?}");
    }

    #[test]
    fn clean_and_light_and_background_documents_are_not_flagged() {
        assert!(audit("BT /F1 24 Tf 100 700 Td (nothing hidden here) Tj ET\n").is_empty());
        assert!(audit(
            "0 g\n100 688 220 32 re f\nBT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n"
        )
        .is_empty());
        assert!(audit(
            "BT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n0.9 g\n100 688 220 32 re f\n"
        )
        .is_empty());
        assert!(audit(
            "BT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n0 g\n400 600 100 40 re f\n"
        )
        .is_empty());
    }

    #[test]
    fn translucent_cover_is_not_flagged() {
        let bytes = pdf(
            "/GS1 gs\nBT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n0 g\n100 688 220 32 re f\n",
            Vec::new(),
            true,
        );
        let document = Document::load_mem(&bytes).unwrap();
        assert!(audit_redactions(&document).unwrap().is_empty());
    }

    #[test]
    fn unapplied_redact_mark_and_opaque_square_are_found() {
        let redact = Object::Dictionary(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Redact",
            "Rect" => vec![95.into(), 685.into(), 305.into(), 725.into()],
            "C" => vec![1.into(), 0.into(), 0.into()],
        });
        let bytes = pdf(
            "BT /F1 24 Tf 100 700 Td (DO NOT SHARE) Tj ET\n",
            vec![redact],
            false,
        );
        let document = Document::load_mem(&bytes).unwrap();
        let findings = audit_redactions(&document).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, RedactionFindingKind::UnappliedMark);
        assert!(findings[0].covered_text.contains("DO NOT SHARE"));

        let square = Object::Dictionary(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![95.into(), 685.into(), 325.into(), 725.into()],
            "C" => vec![0.into(), 0.into(), 0.into()],
            "IC" => vec![0.into(), 0.into(), 0.into()],
        });
        let bytes = pdf(
            "BT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n",
            vec![square.clone()],
            false,
        );
        let document = Document::load_mem(&bytes).unwrap();
        let findings = audit_redactions(&document).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, RedactionFindingKind::CoveredText);
        assert_eq!(findings[0].covered_text, "SECRET DATA 123");

        for flags in [2, 32] {
            let hidden = Object::Dictionary(dictionary! {
                "Type" => "Annot",
                "Subtype" => "Square",
                "Rect" => vec![95.into(), 685.into(), 325.into(), 725.into()],
                "C" => vec![0.into(), 0.into(), 0.into()],
                "IC" => vec![0.into(), 0.into(), 0.into()],
                "F" => flags,
            });
            let bytes = pdf(
                "BT /F1 24 Tf 100 700 Td (SECRET DATA 123) Tj ET\n",
                vec![hidden],
                false,
            );
            let document = Document::load_mem(&bytes).unwrap();
            assert!(audit_redactions(&document).unwrap().is_empty());
        }
    }

    #[test]
    fn undecodable_content_fails_closed() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! { "Filter" => "FlateDecode" },
            b"this is not deflated data".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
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
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let document = Document::load_mem(&bytes).unwrap();
        assert!(audit_redactions(&document).is_err());
    }

    #[test]
    fn grazing_box_and_applied_redaction_gap_are_not_flagged() {
        let content = "BT /F1 11 Tf 30 100 Td (The contract value is 98765 and the rest of this long line continues here.) Tj ET\n0 g\n131 96 6 14 re f\n";
        assert!(audit(content).is_empty());
        let gap = "BT /F1 11 Tf 72 742 Td [(Mail the team:) -11354] TJ ET\n0 g\n144.138 739.8 121.814 11 re f\n";
        assert!(audit(gap).is_empty());
        let secret = "BT /F1 11 Tf 72 742 Td (Mail the team: someone@example.com) Tj ET\n0 g\n144.138 739.8 121.814 11 re f\n";
        let findings = audit(secret);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].covered_text, "Mail the team: someone@example.com");
    }
}
