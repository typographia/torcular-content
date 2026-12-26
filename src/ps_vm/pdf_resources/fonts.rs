use std::collections::BTreeMap;

use torcular_syntax::lopdf::Dictionary;
use torcular_syntax::Document;

use super::{FontMetrics, FontProgram};

pub(super) fn find_font_dict<'a>(
    document: &'a Document,
    dicts: &[&'a Dictionary],
    name: &[u8],
) -> Option<&'a Dictionary> {
    super::super::annotations::find_font_dict(document, dicts, name)
}

pub(super) fn extend_pdf_fonts(
    document: &Document,
    dict: &Dictionary,
    out: &mut BTreeMap<Vec<u8>, crate::Font>,
) {
    crate::interp::extend_fonts_default(document, dict, out);
}

/// Collects sparse source-code → decoded text overrides where the PDF font's
/// ToUnicode/encoding differs from the renderer's default shape decoding.
fn font_text_map(font: &crate::Font) -> Vec<(u32, String)> {
    let mut codes = Vec::new();
    if font.composite {
        if let Some(cmap) = &font.embedded_cmap {
            codes.extend(cmap.mapped_codes());
        }
        if let Some(map) = &font.cid_from_code {
            codes.extend(map.keys().copied());
        }
        if font.identity_encoding {
            codes.extend(font.cid_widths.keys().copied());
            codes.extend(font.vertical_widths.keys().copied());
        }
    } else {
        codes.extend(0u32..=255);
    }
    codes.sort_unstable();
    codes.dedup();
    let code_len = if font.composite {
        font.code_len.max(1)
    } else {
        1
    };
    let mut entries = Vec::new();
    for code in codes {
        let decoded = font.decode(code, code_len);
        let identity = char::from_u32(code)
            .map(|ch| ch.to_string())
            .unwrap_or_default();
        if decoded != identity {
            entries.push((code, decoded));
        }
    }
    if let Some(map) = &font.to_unicode {
        for (code, _code_len, units) in map.entries(1024) {
            let text = String::from_utf16_lossy(&units);
            let identity = char::from_u32(code)
                .map(|ch| ch.to_string())
                .unwrap_or_default();
            if text != identity {
                entries.push((code, text));
            }
        }
    }
    entries.sort_by_key(|(code, _)| *code);
    entries.dedup_by_key(|(code, _)| *code);
    entries
}

fn font_program(font: &crate::Font) -> Option<FontProgram> {
    if let Some(data) = &font.font_data {
        let format = if data.starts_with(b"OTTO") {
            2
        } else if data.starts_with(b"\x00\x01\x00\x00")
            || data.starts_with(b"true")
            || data.starts_with(b"ttcf")
        {
            1
        } else {
            4
        };
        return Some(FontProgram {
            format,
            data: data.as_ref().clone(),
        });
    }
    font.type1_data.as_ref().map(|data| FontProgram {
        format: 3,
        data: data.as_ref().clone(),
    })
}

pub(super) fn attach_font_metadata(font: &crate::Font, mut metrics: FontMetrics) -> FontMetrics {
    metrics.text_map = font_text_map(font);
    metrics.font_program = font_program(font);
    metrics.base_name = font.base_name.to_string();
    metrics.has_descriptor = font.has_descriptor;
    metrics.flags = font.flags;
    metrics.font_weight = font.font_weight;
    metrics.italic_angle = font.italic_angle;
    metrics.has_widths = font.has_widths;
    metrics.glyph_names = font
        .simple_glyph_names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty())
        .map(|(code, name)| (code as u32, name.clone()))
        .collect();
    metrics.cid_from_code = font
        .cid_from_code
        .as_ref()
        .map(|mapping| mapping.iter().map(|(code, cid)| (*code, *cid)).collect());
    metrics.embedded_cmap = font
        .embedded_cmap
        .as_ref()
        .map(|cmap| cmap.cid_pairs().collect());
    metrics.cid_to_gid = font.cid_to_gid.clone();
    metrics.identity_encoding = font.identity_encoding;
    metrics.unicode_utf16 = font.unicode_utf16;
    metrics.cid_ordering = font
        .cid_ordering
        .as_ref()
        .map(|ordering| ordering.to_string());
    metrics.standard_font_cid = font.standard_font_cid;
    metrics
}
