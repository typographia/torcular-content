//! Pure-Rust OpenType shaping bridge (rustybuzz), including vertical variants.
//!
//! The bridge works on any sfnt face skrifa can open, so it is available on
//! wasm and in the default pure-Rust build.  Page-text shaping is opt-in per
//! run: a run is shaped only when it needs complex-script shaping (RTL or
//! Indic/Thai/Khmer/etc.) or a vertical `vert`/`vrt2` substitution, and the
//! result is used only when it changes the glyphs/positions from the legacy
//! per-code path.  Simple one-to-one runs stay on the legacy path.

use super::*;
use rustybuzz::ttf_parser::{GlyphId as TtfGlyphId, Tag};
use rustybuzz::{Direction, Face as ShapingFace, Feature, UnicodeBuffer};

const MAX_SHAPED_OFFSET_EM: f64 = 2.0;

/// Text direction for [`shape_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeDirection {
    /// Guess direction and script from the text (HarfBuzz default).
    Auto,
    /// Horizontal left-to-right.
    LeftToRight,
    /// Horizontal right-to-left.
    RightToLeft,
    /// Vertical top-to-bottom (`vert`, plus `vrt2` when present).
    Vertical,
}

/// One shaped glyph in visual order, with values in font units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapedGlyph {
    pub glyph_id: u32,
    /// UTF-8 byte offset into the shaped text of this glyph's cluster.
    pub cluster: u32,
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
}

/// A shaped run and the em its advances are expressed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShapedRun {
    pub glyphs: Vec<ShapedGlyph>,
    pub units_per_em: u32,
}

/// Shapes `text` with an sfnt/CFF face.  Returns `None` when the face cannot
/// be parsed, the text is empty or the shaper produces no glyphs.
pub fn shape_text(
    face: &[u8],
    face_index: u32,
    text: &str,
    direction: ShapeDirection,
) -> Option<ShapedRun> {
    if face.is_empty() || text.is_empty() {
        return None;
    }
    let shaped_face = ShapingFace::from_slice(face, face_index)?;
    shape_on_face(&shaped_face, text, direction)
}

/// Shapes horizontal `text` after splitting it into bidi runs under an
/// explicit paragraph base direction.
pub fn shape_text_bidi(
    face: &[u8],
    face_index: u32,
    text: &str,
    base_rtl: bool,
) -> Option<ShapedRun> {
    if face.is_empty() || text.is_empty() {
        return None;
    }
    let shaped_face = ShapingFace::from_slice(face, face_index)?;
    shape_mixed_run(&shaped_face, text, Some(base_rtl))
}

/// Units per em of an sfnt/CFF face, for converting shaped advances.
pub fn units_per_em(face: &[u8], face_index: u32) -> Option<u32> {
    if face.is_empty() {
        return None;
    }
    let shaped_face = ShapingFace::from_slice(face, face_index)?;
    u32::try_from(shaped_face.units_per_em())
        .ok()
        .filter(|value| *value > 0)
}

/// One source code chunk from a shown PDF string.
struct SourceChunk {
    code: u32,
    code_len: u8,
    text: DecodedText,
    start: usize,
}

enum RunKind {
    Single(ShapeDirection),
    Mixed,
}

struct VerticalShaped {
    run: ShapedRun,
    gpos_offsets: Vec<(i32, i32)>,
}

/// One shaped glyph slot emitted by the page-text path.
pub(crate) struct PageShapedGlyph {
    pub(crate) code: u32,
    pub(crate) code_len: u8,
    pub(crate) gid: u32,
    /// Extraction text assigned to this visual slot; `None` keeps the source
    /// code's decoded text.
    pub(crate) text: Option<DecodedText>,
    /// Advance in PDF glyph units (1/1000 em); `None` keeps the declared width.
    pub(crate) width: Option<f64>,
    /// Vertical `/W2` advance override in PDF glyph units; `None` keeps the
    /// source code's declared vertical width.
    pub(crate) vertical_width: Option<f64>,
    /// Placement offset in text-space em units.
    pub(crate) offset: (f64, f64),
    pub(crate) char_code: Option<u32>,
    pub(crate) word_space: Option<bool>,
}

impl PageShapedGlyph {
    /// A vertical glyph-variant substitution: only the face glyph id changes.
    pub(crate) fn vertical(code: u32, code_len: u8, gid: u32) -> Self {
        Self {
            code,
            code_len,
            gid,
            text: None,
            width: None,
            vertical_width: None,
            offset: (0.0, 0.0),
            char_code: None,
            word_space: None,
        }
    }
}

impl Font {
    /// The sfnt face bytes and face index shaping uses, when this font has a
    /// program both skrifa and rustybuzz can parse.
    pub(crate) fn shaping_face(&self) -> Option<(&[u8], u32)> {
        if self.type3 {
            return None;
        }
        if let Some(data) = &self.font_data {
            if FontRef::new(data).is_ok() {
                return Some((data.as_slice(), 0));
            }
        }
        if let Some(substitute) = &self.substitute {
            if substitute.font_ref().is_some() {
                return Some((substitute.raw_data(), substitute.face_index()));
            }
        }
        None
    }

    /// Shapes a Unicode string with this font's face using pure Rust.
    pub fn shape_run(&self, text: &str, direction: ShapeDirection) -> Option<ShapedRun> {
        let (face, index) = self.shaping_face()?;
        shape_text(face, index, text, direction)
    }

    /// Shapes a horizontal run of source codes when complex shaping changes
    /// its glyphs or placement.  Returns `None` for simple one-to-one runs and
    /// for fonts/directions the bridge cannot handle, so the caller keeps the
    /// legacy per-code output.
    pub(crate) fn shape_page_run(&self, bytes: &[u8]) -> Option<Vec<PageShapedGlyph>> {
        if self.type3 || bytes.is_empty() {
            return None;
        }
        if self.vertical {
            return self.shape_vertical_page_run(bytes);
        }
        let kind = self.quick_run_kind(bytes)?;
        let (chunks, text) = self.decoded_chunks(bytes)?;
        let (face, index) = self.shaping_face()?;
        let shaped_face = ShapingFace::from_slice(face, index)?;
        if !text_fits_face(&shaped_face, &text) {
            return None;
        }
        let glyphs = match kind {
            RunKind::Single(direction) => shape_on_face(&shaped_face, &text, direction)?.glyphs,
            RunKind::Mixed => shape_mixed_on_face(&shaped_face, &text, None)?,
        };
        if glyphs.is_empty() {
            return None;
        }
        let face_ref = FontRef::from_index(face, index).ok()?;
        let units_per_em = face_units_per_em(&shaped_face)?;
        let mut legacy_gids = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            legacy_gids.push(self.glyph_id(&face_ref, chunk.code, chunk.code_len)?);
        }
        // Only take over when shaping actually changes glyph selection, order,
        // count or placement relative to the legacy per-code path.  Advance
        // differences alone keep the declared /Widths advance so a plain 1:1
        // run is not silently re-spaced.
        let mut differs = glyphs.len() != chunks.len();
        if !differs {
            for (slot, glyph) in glyphs.iter().enumerate() {
                if glyph.cluster != chunks[slot].start as u32
                    || glyph.glyph_id != legacy_gids[slot]
                    || glyph.x_offset != 0
                    || glyph.y_offset != 0
                {
                    differs = true;
                    break;
                }
            }
        }
        if !differs {
            return None;
        }
        let texts = distribute_texts(&chunks, glyphs.len());
        let text_bytes = text.len();
        let mut out = Vec::with_capacity(glyphs.len());
        for (glyph, text) in glyphs.iter().zip(texts) {
            let chunk_index = chunk_at(&chunks, glyph.cluster, text_bytes)?;
            let chunk = &chunks[chunk_index];
            if glyph.glyph_id == 0 && legacy_gids[chunk_index] != 0 {
                return None;
            }
            out.push(PageShapedGlyph {
                code: chunk.code,
                code_len: chunk.code_len,
                gid: glyph.glyph_id,
                text: Some(text),
                width: Some(f64::from(glyph.x_advance) * 1000.0 / units_per_em),
                vertical_width: None,
                offset: (
                    clamp_offset(f64::from(glyph.x_offset), units_per_em),
                    clamp_offset(f64::from(glyph.y_offset), units_per_em),
                ),
                char_code: Some(chunk.code),
                word_space: Some(!self.composite && chunk.code == 32),
            });
        }
        Some(out)
    }

    fn shape_vertical_page_run(&self, bytes: &[u8]) -> Option<Vec<PageShapedGlyph>> {
        self.quick_run_kind(bytes)?;
        let (chunks, text) = self.decoded_chunks(bytes)?;
        let (face, index) = self.shaping_face()?;
        let shaped_face = ShapingFace::from_slice(face, index)?;
        if !text_fits_face(&shaped_face, &text) {
            return None;
        }
        let details = shape_vertical_details(&shaped_face, &text)?;
        if is_one_to_one_vertical(&details.run, &chunks) {
            return None;
        }
        let face_ref = FontRef::from_index(face, index).ok()?;
        let units_per_em = f64::from(details.run.units_per_em);
        let mut legacy_gids = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            legacy_gids.push(self.glyph_id(&face_ref, chunk.code, chunk.code_len)?);
        }
        let text_bytes = text.len();
        for glyph in &details.run.glyphs {
            let chunk_index = chunk_at_or_last(&chunks, glyph.cluster, text_bytes)?;
            if glyph.glyph_id == 0 && legacy_gids[chunk_index] != 0 {
                return None;
            }
        }
        let mut clusters: Vec<u32> = details
            .run
            .glyphs
            .iter()
            .map(|glyph| glyph.cluster)
            .collect();
        clusters.sort_unstable();
        clusters.dedup();
        if clusters.is_empty() {
            return None;
        }
        let mut group_widths = vec![0.0f64; clusters.len()];
        for chunk in &chunks {
            let count = clusters.partition_point(|cluster| (*cluster as usize) <= chunk.start);
            let index = count.saturating_sub(1);
            group_widths[index] += self.vertical_width(chunk.code);
        }
        let mut used = vec![false; clusters.len()];
        let texts = distribute_texts(&chunks, details.run.glyphs.len());
        let mut out = Vec::with_capacity(details.run.glyphs.len());
        for (slot, (glyph, text)) in details.run.glyphs.iter().zip(texts).enumerate() {
            let chunk_index = chunk_at_or_last(&chunks, glyph.cluster, text_bytes)?;
            let chunk = &chunks[chunk_index];
            let cluster_index = clusters.binary_search(&glyph.cluster).ok()?;
            let slot_width = if used[cluster_index] {
                0.0
            } else {
                used[cluster_index] = true;
                group_widths[cluster_index]
            };
            let offset = details.gpos_offsets.get(slot).copied().unwrap_or((0, 0));
            out.push(PageShapedGlyph {
                code: chunk.code,
                code_len: chunk.code_len,
                gid: glyph.glyph_id,
                text: Some(text),
                width: None,
                vertical_width: Some(slot_width),
                offset: (
                    clamp_offset(f64::from(offset.0), units_per_em),
                    clamp_offset(f64::from(offset.1), units_per_em),
                ),
                char_code: Some(chunk.code),
                word_space: Some(!self.composite && chunk.code == 32),
            });
        }
        Some(out)
    }

    /// Vertical `vert`/`vrt2` glyph substitutions for a vertical show string.
    /// Returns one glyph id per source code when shaping is a one-to-one
    /// substitution and at least one glyph differs from the legacy glyph id.
    /// Advances and origins stay the PDF `/W2` values.
    pub(crate) fn vertical_variant_gids(&self, bytes: &[u8]) -> Option<Vec<u32>> {
        if !self.vertical || self.type3 || bytes.is_empty() {
            return None;
        }
        let (chunks, text) = self.decoded_chunks(bytes)?;
        let (face, index) = self.shaping_face()?;
        let shaped_face = ShapingFace::from_slice(face, index)?;
        if !text_fits_face(&shaped_face, &text) {
            return None;
        }
        let shaped = shape_on_face(&shaped_face, &text, ShapeDirection::Vertical)?;
        if shaped.glyphs.len() != chunks.len() {
            return None;
        }
        let face_ref = FontRef::from_index(face, index).ok()?;
        let mut gids = Vec::with_capacity(chunks.len());
        let mut differs = false;
        for (slot, glyph) in shaped.glyphs.iter().enumerate() {
            let chunk = &chunks[slot];
            if glyph.cluster != chunk.start as u32 {
                return None;
            }
            let legacy = self.glyph_id(&face_ref, chunk.code, chunk.code_len)?;
            if glyph.glyph_id == 0 && legacy != 0 {
                return None;
            }
            differs |= glyph.glyph_id != legacy;
            gids.push(glyph.glyph_id);
        }
        differs.then_some(gids)
    }
}

fn shape_on_face(
    face: &ShapingFace<'_>,
    text: &str,
    direction: ShapeDirection,
) -> Option<ShapedRun> {
    match direction {
        ShapeDirection::Vertical => shape_vertical_details(face, text).map(|shaped| shaped.run),
        ShapeDirection::Auto => shape_auto_on_face(face, text),
        _ => shape_single_on_face(face, text, direction, &[]),
    }
}

fn shape_auto_on_face(face: &ShapingFace<'_>, text: &str) -> Option<ShapedRun> {
    let (has_rtl, has_ltr, has_complex_ltr) = text_direction_flags(text);
    if has_rtl && has_ltr {
        return shape_mixed_run(face, text, None);
    }
    let direction = if has_rtl {
        ShapeDirection::RightToLeft
    } else if has_complex_ltr || has_ltr {
        ShapeDirection::LeftToRight
    } else {
        ShapeDirection::Auto
    };
    shape_single_on_face(face, text, direction, &[])
}

fn shape_single_on_face(
    face: &ShapingFace<'_>,
    text: &str,
    direction: ShapeDirection,
    features: &[Feature],
) -> Option<ShapedRun> {
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    match direction {
        ShapeDirection::Auto => buffer.guess_segment_properties(),
        ShapeDirection::LeftToRight => {
            buffer.set_direction(Direction::LeftToRight);
            buffer.guess_segment_properties();
        }
        ShapeDirection::RightToLeft => {
            buffer.set_direction(Direction::RightToLeft);
            buffer.guess_segment_properties();
        }
        ShapeDirection::Vertical => {
            buffer.set_direction(Direction::TopToBottom);
            buffer.guess_segment_properties();
        }
    }
    let output = rustybuzz::shape(face, features, buffer);
    collect_shaped_run(face, &output)
}

fn collect_shaped_run(
    face: &ShapingFace<'_>,
    output: &rustybuzz::GlyphBuffer,
) -> Option<ShapedRun> {
    let mut glyphs = Vec::with_capacity(output.len());
    for (info, position) in output.glyph_infos().iter().zip(output.glyph_positions()) {
        glyphs.push(ShapedGlyph {
            glyph_id: info.glyph_id,
            cluster: info.cluster,
            x_advance: position.x_advance,
            y_advance: position.y_advance,
            x_offset: position.x_offset,
            y_offset: position.y_offset,
        });
    }
    if glyphs.is_empty() {
        return None;
    }
    let units_per_em = u32::try_from(face.units_per_em())
        .ok()
        .filter(|value| *value > 0)?;
    Some(ShapedRun {
        glyphs,
        units_per_em,
    })
}

fn shape_mixed_on_face(
    face: &ShapingFace<'_>,
    text: &str,
    base_rtl: Option<bool>,
) -> Option<Vec<ShapedGlyph>> {
    let base = base_rtl.map(|rtl| {
        if rtl {
            unicode_bidi::Level::rtl()
        } else {
            unicode_bidi::Level::ltr()
        }
    });
    let info = unicode_bidi::BidiInfo::new(text, base);
    let base_level = base.unwrap_or_else(|| {
        info.paragraphs
            .first()
            .map(|paragraph| paragraph.level)
            .unwrap_or_else(unicode_bidi::Level::ltr)
    });
    let mut glyphs = Vec::new();
    for paragraph in &info.paragraphs {
        let (levels, runs) = info.visual_runs(paragraph, paragraph.range.clone());
        for range in runs {
            if range.is_empty() {
                continue;
            }
            let level = levels.get(range.start).copied().unwrap_or(base_level);
            let direction = if level.is_rtl() {
                ShapeDirection::RightToLeft
            } else {
                ShapeDirection::LeftToRight
            };
            let slice = &text[range.clone()];
            let run = shape_single_on_face(face, slice, direction, &[])?;
            for mut glyph in run.glyphs {
                glyph.cluster += range.start as u32;
                glyphs.push(glyph);
            }
        }
    }
    Some(glyphs)
}

fn shape_mixed_run(
    face: &ShapingFace<'_>,
    text: &str,
    base_rtl: Option<bool>,
) -> Option<ShapedRun> {
    let glyphs = shape_mixed_on_face(face, text, base_rtl)?;
    if glyphs.is_empty() {
        return None;
    }
    let units_per_em = face_units_per_em(face)? as u32;
    Some(ShapedRun {
        glyphs,
        units_per_em,
    })
}

fn shape_vertical_details(face: &ShapingFace<'_>, text: &str) -> Option<VerticalShaped> {
    if text.is_empty() {
        return None;
    }
    let units_per_em = u32::try_from(face.units_per_em())
        .ok()
        .filter(|value| *value > 0)?;
    let info = unicode_bidi::BidiInfo::new(text, Some(unicode_bidi::Level::ltr()));
    let mut segments: Vec<(usize, usize, bool)> = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, character)) = chars.next() {
        let rtl = info
            .levels
            .get(start)
            .is_some_and(unicode_bidi::Level::is_rtl);
        let mut end = start + character.len_utf8();
        while let Some(&(next_start, next_character)) = chars.peek() {
            let next_rtl = info
                .levels
                .get(next_start)
                .is_some_and(unicode_bidi::Level::is_rtl);
            if next_rtl != rtl {
                break;
            }
            chars.next();
            end = next_start + next_character.len_utf8();
        }
        segments.push((start, end, rtl));
    }
    if segments.is_empty() {
        return None;
    }
    let mut glyphs = Vec::new();
    let mut gpos_offsets = Vec::new();
    for (start, end, rtl) in segments {
        let slice = &text[start..end];
        let (mut part_glyphs, part_offsets) = if rtl && has_arabic_or_syriac(slice) {
            shape_arabic_vertical_segment(face, slice)?
        } else {
            shape_upright_vertical_segment(face, slice)?
        };
        for glyph in &mut part_glyphs {
            glyph.cluster += start as u32;
        }
        glyphs.extend(part_glyphs);
        gpos_offsets.extend(part_offsets);
    }
    if glyphs.is_empty() {
        return None;
    }
    Some(VerticalShaped {
        run: ShapedRun {
            glyphs,
            units_per_em,
        },
        gpos_offsets,
    })
}

fn shape_upright_vertical_segment(
    face: &ShapingFace<'_>,
    text: &str,
) -> Option<(Vec<ShapedGlyph>, Vec<(i32, i32)>)> {
    let vrt2 = Feature::new(Tag::from_bytes(b"vrt2"), 1, 0..);
    let vpal = Feature::new(Tag::from_bytes(b"vpal"), 1, 0..);
    let vkrn = Feature::new(Tag::from_bytes(b"vkrn"), 1, 0..);
    let valt = Feature::new(Tag::from_bytes(b"valt"), 1, 0..);
    let features = [vrt2, vpal, vkrn, valt];
    let run = shape_single_on_face(face, text, ShapeDirection::Vertical, &features)?;
    let mut offsets = Vec::with_capacity(run.glyphs.len());
    for glyph in &run.glyphs {
        let (default_x, default_y) = default_vertical_origin(face, glyph.glyph_id);
        offsets.push((glyph.x_offset - default_x, glyph.y_offset - default_y));
    }
    Some((run.glyphs, offsets))
}

fn shape_arabic_vertical_segment(
    face: &ShapingFace<'_>,
    text: &str,
) -> Option<(Vec<ShapedGlyph>, Vec<(i32, i32)>)> {
    let vert = Feature::new(Tag::from_bytes(b"vert"), 1, 0..);
    let vrt2 = Feature::new(Tag::from_bytes(b"vrt2"), 1, 0..);
    let vpal = Feature::new(Tag::from_bytes(b"vpal"), 1, 0..);
    let vkrn = Feature::new(Tag::from_bytes(b"vkrn"), 1, 0..);
    let valt = Feature::new(Tag::from_bytes(b"valt"), 1, 0..);
    let features = [vert, vrt2, vpal, vkrn, valt];
    let full = shape_single_on_face(face, text, ShapeDirection::RightToLeft, &features)?;
    let baseline = if face.tables().gpos.is_some() {
        let base_features = [vert, vrt2];
        shape_single_on_face(face, text, ShapeDirection::RightToLeft, &base_features)
            .map(|run| run.glyphs)
    } else {
        None
    };
    let mut glyphs = full.glyphs;
    let full_len = glyphs.len();
    let mut gpos_offsets: Vec<(i32, i32)> = glyphs
        .iter()
        .map(|glyph| (glyph.x_offset, glyph.y_offset))
        .collect();
    glyphs.reverse();
    gpos_offsets.reverse();
    let baseline_glyphs = baseline.and_then(|mut glyphs| {
        glyphs.reverse();
        (glyphs.len() == full_len).then_some(glyphs)
    });
    for index in 0..glyphs.len() {
        let glyph = &mut glyphs[index];
        let gid = glyph.glyph_id;
        let ttf_glyph = TtfGlyphId(gid as u16);
        let v_advance = face
            .glyph_ver_advance(ttf_glyph)
            .map(i32::from)
            .unwrap_or_else(|| i32::from(face.ascender()) - i32::from(face.descender()));
        let (default_x, default_y) = default_vertical_origin(face, gid);
        let full_x_advance = glyph.x_advance;
        let full_y_advance = glyph.y_advance;
        let full_x_offset = glyph.x_offset;
        let full_y_offset = glyph.y_offset;
        let (delta_x_advance, delta_y_advance) = baseline_glyphs
            .as_ref()
            .and_then(|base| base.get(index))
            .filter(|base| base.glyph_id == gid)
            .map(|base| {
                (
                    full_x_advance - base.x_advance,
                    full_y_advance - base.y_advance,
                )
            })
            .unwrap_or((0, 0));
        glyph.x_advance = delta_x_advance;
        glyph.y_advance = -v_advance + delta_y_advance;
        glyph.x_offset = full_x_offset + default_x;
        glyph.y_offset = full_y_offset + default_y;
        gpos_offsets[index] = (full_x_offset, full_y_offset);
    }
    Some((glyphs, gpos_offsets))
}

fn default_vertical_origin(face: &ShapingFace<'_>, gid: u32) -> (i32, i32) {
    let glyph = TtfGlyphId(gid as u16);
    let h_advance = face
        .glyph_hor_advance(glyph)
        .map(i32::from)
        .unwrap_or_else(|| face.units_per_em());
    let h_origin = h_advance / 2;
    let v_origin = match face.glyph_y_origin(glyph) {
        Some(y) => i32::from(y),
        None => match face.glyph_bounding_box(glyph) {
            Some(bbox) => {
                let y_bearing = i32::from(bbox.y_max);
                if face.tables().vmtx.is_some() {
                    y_bearing
                        + face
                            .glyph_ver_side_bearing(glyph)
                            .map(i32::from)
                            .unwrap_or(0)
                } else {
                    let advance = i32::from(face.ascender()) - i32::from(face.descender());
                    let height = i32::from(bbox.y_max) - i32::from(bbox.y_min);
                    y_bearing + ((advance - height) >> 1)
                }
            }
            None => {
                if face.tables().glyf.is_some() {
                    0
                } else {
                    i32::from(face.ascender())
                }
            }
        },
    };
    (-h_origin, -v_origin)
}

fn face_units_per_em(face: &ShapingFace<'_>) -> Option<f64> {
    let value = u32::try_from(face.units_per_em()).ok()?;
    (value > 0).then_some(f64::from(value))
}

pub(crate) fn clamp_offset(value: f64, units_per_em: f64) -> f64 {
    if units_per_em <= 0.0 || !value.is_finite() {
        return 0.0;
    }
    (value / units_per_em).clamp(-MAX_SHAPED_OFFSET_EM, MAX_SHAPED_OFFSET_EM)
}

fn text_direction_flags(text: &str) -> (bool, bool, bool) {
    let mut has_rtl = false;
    let mut has_ltr = false;
    let mut has_complex_ltr = false;
    for character in text.chars() {
        match unicode_bidi::bidi_class(character) {
            unicode_bidi::BidiClass::R
            | unicode_bidi::BidiClass::AL
            | unicode_bidi::BidiClass::AN => has_rtl = true,
            unicode_bidi::BidiClass::L => has_ltr = true,
            _ => {}
        }
        has_complex_ltr |= is_complex_ltr_script(character);
    }
    (has_rtl, has_ltr, has_complex_ltr)
}

fn has_arabic_or_syriac(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(
            character as u32,
            0x0600..=0x06FF
                | 0x0700..=0x074F
                | 0x0750..=0x077F
                | 0x08A0..=0x08FF
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
        )
    })
}

fn is_one_to_one_vertical(run: &ShapedRun, chunks: &[SourceChunk]) -> bool {
    run.glyphs.len() == chunks.len()
        && run
            .glyphs
            .iter()
            .zip(chunks)
            .all(|(glyph, chunk)| glyph.cluster == chunk.start as u32)
}

/// Decodes source codes without allocating a chunk vector when the font uses
/// fixed-width codes, returning early for the common non-complex Latin run.
impl Font {
    fn quick_run_kind(&self, bytes: &[u8]) -> Option<RunKind> {
        if self.embedded_cmap.is_none() && !self.shift_jis && !self.gbk {
            let step = usize::from(self.code_len.max(1));
            return self.run_kind_of_chunks(bytes.chunks(step).map(|chunk| {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                (code, chunk.len() as u8)
            }));
        }
        let slices = self.code_chunks(bytes);
        self.run_kind_of_chunks(slices.iter().map(|chunk| {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            (code, chunk.len() as u8)
        }))
    }

    fn run_kind_of_chunks(&self, chunks: impl Iterator<Item = (u32, u8)>) -> Option<RunKind> {
        let mut has_rtl = false;
        let mut has_ltr = false;
        let mut has_complex_ltr = false;
        for (code, code_len) in chunks {
            let decoded = self.decode_text(code, code_len);
            feed_direction(&decoded, &mut has_rtl, &mut has_ltr, &mut has_complex_ltr)?;
        }
        run_kind_from_flags(has_rtl, has_ltr, has_complex_ltr)
    }

    fn chunk_slices<'a>(&self, bytes: &'a [u8]) -> Vec<&'a [u8]> {
        if self.embedded_cmap.is_none() && !self.shift_jis && !self.gbk {
            let step = usize::from(self.code_len.max(1));
            bytes.chunks(step).collect()
        } else {
            self.code_chunks(bytes)
        }
    }

    fn decoded_chunks(&self, bytes: &[u8]) -> Option<(Vec<SourceChunk>, String)> {
        let slices = self.chunk_slices(bytes);
        let mut chunks = Vec::with_capacity(slices.len());
        let mut text = String::new();
        for chunk in slices {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let code_len = chunk.len() as u8;
            let decoded = self.decode_text(code, code_len);
            let start = text.len();
            match &decoded {
                DecodedText::Unmapped => return None,
                DecodedText::Char(ch) => {
                    if *ch == '\u{FFFD}' {
                        return None;
                    }
                    text.push(*ch);
                }
                DecodedText::Shared(value) => {
                    if value.is_empty() || value.contains('\u{FFFD}') {
                        return None;
                    }
                    text.push_str(value);
                }
                DecodedText::Owned(value) => {
                    if value.is_empty() || value.contains('\u{FFFD}') {
                        return None;
                    }
                    text.push_str(value);
                }
            }
            chunks.push(SourceChunk {
                code,
                code_len,
                text: decoded,
                start,
            });
        }
        (!chunks.is_empty()).then_some((chunks, text))
    }
}

fn feed_direction(
    decoded: &DecodedText,
    has_rtl: &mut bool,
    has_ltr: &mut bool,
    has_complex_ltr: &mut bool,
) -> Option<()> {
    let mut visit = |character: char| {
        match unicode_bidi::bidi_class(character) {
            unicode_bidi::BidiClass::R
            | unicode_bidi::BidiClass::AL
            | unicode_bidi::BidiClass::AN => *has_rtl = true,
            unicode_bidi::BidiClass::L => *has_ltr = true,
            _ => {}
        }
        *has_complex_ltr |= is_complex_ltr_script(character);
    };
    match decoded {
        DecodedText::Unmapped => return None,
        DecodedText::Char(ch) => {
            if *ch == '\u{FFFD}' {
                return None;
            }
            visit(*ch);
        }
        DecodedText::Shared(text) => {
            if text.is_empty() || text.contains('\u{FFFD}') {
                return None;
            }
            for character in text.chars() {
                visit(character);
            }
        }
        DecodedText::Owned(text) => {
            if text.is_empty() || text.contains('\u{FFFD}') {
                return None;
            }
            for character in text.chars() {
                visit(character);
            }
        }
    }
    Some(())
}

fn run_kind_from_flags(has_rtl: bool, has_ltr: bool, has_complex_ltr: bool) -> Option<RunKind> {
    if has_rtl && has_ltr {
        Some(RunKind::Mixed)
    } else if has_rtl {
        Some(RunKind::Single(ShapeDirection::RightToLeft))
    } else if has_complex_ltr {
        Some(RunKind::Single(ShapeDirection::LeftToRight))
    } else {
        None
    }
}

fn chunk_at(chunks: &[SourceChunk], cluster: u32, text_len: usize) -> Option<usize> {
    let cluster = cluster as usize;
    if cluster >= text_len {
        return None;
    }
    let index = chunks.partition_point(|chunk| chunk.start <= cluster);
    index.checked_sub(1)
}

fn chunk_at_or_last(chunks: &[SourceChunk], cluster: u32, text_len: usize) -> Option<usize> {
    if chunks.is_empty() {
        return None;
    }
    if let Some(index) = chunk_at(chunks, cluster, text_len) {
        return Some(index);
    }
    ((cluster as usize) >= text_len).then(|| chunks.len() - 1)
}

fn distribute_texts(chunks: &[SourceChunk], glyph_count: usize) -> Vec<DecodedText> {
    if glyph_count == 0 {
        return Vec::new();
    }
    let mut texts = Vec::with_capacity(glyph_count);
    if glyph_count >= chunks.len() {
        for (slot, chunk) in chunks.iter().enumerate() {
            texts.push(chunk.text.clone());
            if slot + 1 == glyph_count {
                return texts;
            }
        }
        texts.resize(glyph_count, DecodedText::Unmapped);
    } else {
        for chunk in chunks.iter().take(glyph_count.saturating_sub(1)) {
            texts.push(chunk.text.clone());
        }
        let tail = &chunks[glyph_count.saturating_sub(1)..];
        texts.push(combine_texts(tail));
    }
    texts
}

fn combine_texts(chunks: &[SourceChunk]) -> DecodedText {
    if chunks.len() == 1 {
        return chunks[0].text.clone();
    }
    let mut text = String::new();
    for chunk in chunks {
        match &chunk.text {
            DecodedText::Char(ch) => text.push(*ch),
            DecodedText::Shared(value) => text.push_str(value),
            DecodedText::Owned(value) => text.push_str(value),
            DecodedText::Unmapped => {}
        }
    }
    let mut characters = text.chars();
    match (characters.next(), characters.next()) {
        (Some(ch), None) => DecodedText::Char(ch),
        (Some(_), Some(_)) => DecodedText::Owned(text),
        _ => DecodedText::Unmapped,
    }
}

fn text_fits_face(face: &ShapingFace<'_>, text: &str) -> bool {
    text.chars()
        .all(|ch| ch.is_whitespace() || ch.is_control() || face.glyph_index(ch).is_some())
}

fn is_complex_ltr_script(character: char) -> bool {
    matches!(
        character as u32,
        0x0900..=0x0DFF
            | 0x0E00..=0x0E7F
            | 0x1000..=0x109F
            | 0x1780..=0x17FF
            | 0x1A00..=0x1AAF
            | 0x1B00..=0x1B7F
            | 0xA800..=0xA8FF
            | 0x11000..=0x11FFF
    )
}
