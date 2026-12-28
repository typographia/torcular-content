//! Generated annotation appearances: free text, rich text, markup, redact, widgets.

use super::*;

/// The widget's stored `/AP` normal appearance and its `/BBox`.
/// One colour component list from an annotation array (/C, /IC).  pdfium's
/// CFX_Color accepts 1 (gray), 3 (RGB) and 4 (CMYK) components.
pub(crate) fn annotation_colour(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    key: &[u8],
) -> Option<Vec<f64>> {
    let array = annotation.get_deref(key, doc).ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .map(f64::from)
        .collect::<Vec<_>>();
    matches!(values.len(), 1 | 3 | 4).then_some(values)
}

pub(crate) fn appearance_number(value: f64) -> String {
    let mut text = format!("{value:.4}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() || text == "-0" {
        text = "0".to_string();
    }
    text
}

/// The colour operator for a component list: 1 -> g/G, 3 -> rg/RG,
/// 4 -> k/K (ISO 32000-1 8.6.8).
pub(crate) fn appearance_colour_string(values: &[f64], fill: bool) -> String {
    let mut text = String::new();
    for value in values {
        text.push_str(&appearance_number(*value));
        text.push(' ');
    }
    text.push_str(match (values.len(), fill) {
        (1, true) => "g",
        (1, false) => "G",
        (4, true) => "k",
        (4, false) => "K",
        (_, true) => "rg",
        (_, false) => "RG",
    });
    text.push(' ');
    text
}

/// Border width: /BS /W, else /Border[2], else 1 (cpdf_appearancegenerator_
/// common.cpp GetBorderWidth).
pub(crate) fn annotation_border_width(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> f64 {
    if let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) {
        return bs
            .get_deref(b"W", doc)
            .ok()
            .and_then(|object| object.as_float().ok())
            .map(f64::from)
            .unwrap_or(1.0);
    }
    if let Ok(array) = annotation
        .get_deref(b"Border", doc)
        .and_then(Object::as_array)
    {
        if array.len() > 2 {
            if let Ok(value) = array[2].as_float() {
                return f64::from(value);
            }
        }
    }
    1.0
}

/// The dash operator for the border: a dashed /BS draws its /D (a default
/// dash of 3 when empty); /Border[3] carries its own array
/// (cpdf_appearancegenerator_common.cpp GetDashPatternString).
pub(crate) fn annotation_dash_string(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> String {
    fn dash_values(doc: &Document, array: &[Object]) -> Vec<f64> {
        array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .filter(|value| *value >= 0.0)
            .collect()
    }
    fn operator(values: &[f64]) -> String {
        if values.is_empty() {
            return String::new();
        }
        let mut text = String::from("[");
        for value in values {
            text.push_str(&appearance_number(*value));
            text.push(' ');
        }
        text.push_str("] 0 d ");
        text
    }
    if let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) {
        let style = bs
            .get_opt(b"S")
            .and_then(|object| object.as_name().ok())
            .unwrap_or(b"S");
        if style != b"D" {
            return String::new();
        }
        let mut values = bs
            .get_deref(b"D", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| dash_values(doc, array.as_slice()))
            .unwrap_or_default();
        if values.is_empty() {
            values.push(3.0);
        }
        return operator(&values);
    }
    if let Ok(array) = annotation
        .get_deref(b"Border", doc)
        .and_then(Object::as_array)
    {
        if array.len() == 4 {
            if let Ok(dash) = array[3].as_array() {
                return operator(&dash_values(doc, dash.as_slice()));
            }
        }
    }
    String::new()
}

/// pdfium's generated appearance for an annotation that carries no /AP
/// (cpdf_appearancegenerator_shapes.cpp GenerateSquareAP, GenerateCircleAP
/// and GenerateInkAP).  Line, PolyLine and Polygon are deliberately absent:
/// the reference build builds their appearance (cpdf_appearancegenerator.
/// cpp:93-97) but paints nothing, so these subtypes stay blank without a
/// stored /AP — see tools/pdfium-annot-shapes.py.

/// pdfium's GenerateTextAP (cpdf_generateap.cpp:1234-1251) moves a /Text
/// annotation to a 20x20 square at its /Rect lower-left and paints the
/// standard comment icon there: yellow fill, 1 pt black border, a speech
/// bubble with a 4 pt tail and three inner rules.
pub(crate) fn generated_text_note_appearance(
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let mut left = rect.left as f64 / 1_000_000.0 + 0.5;
    let mut bottom = rect.bottom as f64 / 1_000_000.0 + 0.5;
    let mut right = rect.right as f64 / 1_000_000.0 - 0.5;
    let mut top = rect.top as f64 / 1_000_000.0 - 0.5;
    bottom += 4.0;
    if right <= left || top <= bottom {
        return None;
    }
    let (mut content, resources) = generated_appearance_state(annotation, BlendMode::Normal);
    content.push_str("1 1 0 rg 0 0 0 RG 1 w ");
    let tip_left = left + 4.0;
    let tip_right = tip_left + 4.0;
    let tip_bottom = bottom - 4.0;
    let middle = (tip_left + tip_right) / 2.0;
    content.push_str(&format!(
        "{} {} m {} {} l {} {} l {} {} l {} {} l {} {} l {} {} l h ",
        appearance_number(left),
        appearance_number(bottom),
        appearance_number(left),
        appearance_number(top),
        appearance_number(right),
        appearance_number(top),
        appearance_number(right),
        appearance_number(bottom),
        appearance_number(tip_right),
        appearance_number(bottom),
        appearance_number(middle),
        appearance_number(tip_bottom),
        appearance_number(tip_left),
        appearance_number(bottom),
    ));
    let line_left = left + 2.0;
    let line_right = right - 2.0;
    if line_right > line_left {
        let step = (top - bottom) / 4.0;
        for index in 1..=3 {
            let y = top - step * index as f64;
            content.push_str(&format!(
                "{} {} m {} {} l ",
                appearance_number(line_left),
                appearance_number(y),
                appearance_number(line_right),
                appearance_number(y),
            ));
        }
    }
    content.push_str("B*");
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(rect),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        rect,
    ))
}

pub(crate) type PageFontMap = BTreeMap<Vec<u8>, Font>;

pub(crate) trait GeneratedFontSource {
    fn generated_font(&self, name: &[u8]) -> Option<Arc<Font>>;
}

impl GeneratedFontSource for BTreeMap<Vec<u8>, Arc<Font>> {
    fn generated_font(&self, name: &[u8]) -> Option<Arc<Font>> {
        self.get(name).cloned()
    }
}

impl GeneratedFontSource for BTreeMap<Vec<u8>, Font> {
    fn generated_font(&self, name: &[u8]) -> Option<Arc<Font>> {
        self.get(name).map(|font| Arc::new(font.clone()))
    }
}

pub(crate) fn generated_shape_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: Option<&BTreeMap<Vec<u8>, Arc<Font>>>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    match annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok())?
    {
        b"Text" => generated_text_note_appearance(annotation, rect),
        b"FreeText" => generated_free_text_appearance(doc, annotation, rect, fonts?, search),
        b"Ink" => generated_ink_appearance(doc, annotation),
        b"Redact" => generated_redact_appearance(doc, annotation, rect),
        b"Highlight" | b"Underline" | b"Squiggly" | b"StrikeOut" => {
            generated_markup_appearance(doc, annotation, rect)
        }
        _ => generated_box_appearance(doc, annotation, rect),
    }
}

pub(crate) fn generated_shape_appearance_from_page_fonts_default(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: &BTreeMap<Vec<u8>, Font>,
) -> Option<(FormData, Rect)> {
    let search = crate::substitute::FontSearch::default();
    generated_shape_appearance_from_page_fonts(doc, annotation, rect, fonts, &search)
}

pub(crate) fn generated_shape_appearance_from_page_fonts(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: &BTreeMap<Vec<u8>, Font>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    let subtype = annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok())?;
    if subtype == b"FreeText" {
        generated_free_text_appearance(doc, annotation, rect, fonts, search)
    } else {
        generated_shape_appearance(doc, annotation, rect, None, search)
    }
}

/// The box kinds: the /IC interior colour, the /C border colour (black by
/// default), the /BS or /Border width and dash, and the /Rect (less /RD)
/// deflated by half the border width.  The content is written in page
/// coordinates, so the form's matrix is the identity and its bbox is /Rect.
pub(crate) fn generated_box_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let circle = match annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok())?
    {
        b"Square" => false,
        b"Circle" => true,
        _ => return None,
    };
    let mut bounds = rect;
    if let Ok(array) = annotation.get_deref(b"RD", doc).and_then(Object::as_array) {
        let values = array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(|value| to_micro(f64::from(value)))
            .collect::<Vec<_>>();
        if values.len() == 4 {
            let shrunk = Rect::new(
                bounds.left + values[0],
                bounds.bottom + values[1],
                bounds.right - values[2],
                bounds.top - values[3],
            );
            if shrunk.width() > 0 && shrunk.height() > 0 {
                bounds = shrunk;
            }
        }
    }
    let width = annotation_border_width(doc, annotation);
    let stroke = width > 0.0;
    let fill = annotation_colour(doc, annotation, b"IC");
    let border = annotation_colour(doc, annotation, b"C").unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    let (mut content, resources) = generated_appearance_state(annotation, BlendMode::Normal);
    if let Some(fill) = &fill {
        content.push_str(&appearance_colour_string(fill, true));
    }
    content.push_str(&appearance_colour_string(&border, false));
    if stroke {
        content.push_str(&appearance_number(width));
        content.push_str(" w ");
        content.push_str(&annotation_dash_string(doc, annotation));
    }
    let mut left = bounds.left as f64 / 1_000_000.0;
    let mut bottom = bounds.bottom as f64 / 1_000_000.0;
    let mut right = bounds.right as f64 / 1_000_000.0;
    let mut top = bounds.top as f64 / 1_000_000.0;
    if stroke {
        let half = width / 2.0;
        left += half;
        bottom += half;
        right -= half;
        top -= half;
    }
    if right <= left || top <= bottom {
        return None;
    }
    if circle {
        const KAPPA: f64 = 0.5523;
        let middle_x = (left + right) / 2.0;
        let middle_y = (bottom + top) / 2.0;
        let delta_x = KAPPA * (right - left) / 2.0;
        let delta_y = KAPPA * (top - bottom) / 2.0;
        content.push_str(&format!(
            "{} {} m {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c {} {} {} {} {} {} c ",
            appearance_number(middle_x),
            appearance_number(top),
            appearance_number(middle_x + delta_x),
            appearance_number(top),
            appearance_number(right),
            appearance_number(middle_y + delta_y),
            appearance_number(right),
            appearance_number(middle_y),
            appearance_number(right),
            appearance_number(middle_y - delta_y),
            appearance_number(middle_x + delta_x),
            appearance_number(bottom),
            appearance_number(middle_x),
            appearance_number(bottom),
            appearance_number(middle_x - delta_x),
            appearance_number(bottom),
            appearance_number(left),
            appearance_number(middle_y - delta_y),
            appearance_number(left),
            appearance_number(middle_y),
            appearance_number(left),
            appearance_number(middle_y + delta_y),
            appearance_number(middle_x - delta_x),
            appearance_number(top),
            appearance_number(middle_x),
            appearance_number(top),
        ));
    } else {
        content.push_str(&format!(
            "{} {} {} {} re ",
            appearance_number(left),
            appearance_number(bottom),
            appearance_number(right - left),
            appearance_number(top - bottom),
        ));
    }
    content.push_str(match (stroke, fill.is_some()) {
        (true, true) => "B",
        (true, false) => "S",
        (false, true) => "f",
        (false, false) => "n",
    });
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(rect),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        rect,
    ))
}

/// GenerateInkAP: one stroked polyline per /InkList path, with round caps and
/// joins, the /C colour, the /BS or /Border width and dash.  The frame is the
/// stroke's own bounds — /Rect reaches half a border width past the points —
/// so the form's /BBox is the point bounds grown by half the width (pdfium
/// measures the painted box the same way, cpdf_appearancegenerator_common.cpp
/// MeasurePaintedBox at :149-164).
pub(crate) fn generated_ink_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<(FormData, Rect)> {
    let ink_list = annotation
        .get_deref(b"InkList", doc)
        .ok()?
        .as_array()
        .ok()?;
    let width = annotation_border_width(doc, annotation);
    if !(width > 0.0) {
        return None;
    }
    let border = annotation_colour(doc, annotation, b"C").unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    let (mut content, resources) = generated_appearance_state(annotation, BlendMode::Normal);
    content.push_str(&appearance_colour_string(&border, false));
    content.push_str(&appearance_number(width));
    // GenerateInkAP strokes with round caps and round joins.
    content.push_str(" w 1 J 1 j ");
    content.push_str(&annotation_dash_string(doc, annotation));
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    let mut stroked = false;
    for path in ink_list {
        let Ok(points) = path.as_array() else {
            continue;
        };
        let values = points
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .collect::<Vec<_>>();
        let mut chunks = values.chunks_exact(2);
        let Some(first) = chunks.next() else {
            continue;
        };
        stroked = true;
        content.push_str(&appearance_number(first[0]));
        content.push(' ');
        content.push_str(&appearance_number(first[1]));
        content.push_str(" m ");
        left = left.min(first[0]);
        right = right.max(first[0]);
        bottom = bottom.min(first[1]);
        top = top.max(first[1]);
        for point in chunks {
            content.push_str(&appearance_number(point[0]));
            content.push(' ');
            content.push_str(&appearance_number(point[1]));
            content.push_str(" l ");
            left = left.min(point[0]);
            right = right.max(point[0]);
            bottom = bottom.min(point[1]);
            top = top.max(point[1]);
        }
        content.push_str("S ");
    }
    if !stroked {
        return None;
    }
    let half = width / 2.0;
    let bbox = Rect::new(
        to_micro(left - half),
        to_micro(bottom - half),
        to_micro(right + half),
        to_micro(top + half),
    );
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(bbox),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        bbox,
    ))
}

/// A parsed /DA (GetDefaultAppearanceInfo,
/// cpdf_appearancegenerator_common.cpp): the font resource name, the size
/// (0 means auto) and the fill colour.
pub(crate) struct DefaultAppearance {
    pub(crate) font: Vec<u8>,
    pub(crate) size: f64,
    pub(crate) colour: Option<Vec<f64>>,
}

pub(crate) fn parse_default_appearance(text: &str) -> Option<DefaultAppearance> {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    let mut font = None;
    let mut size = 0.0;
    let mut colour = None;
    let mut index = 0;
    while index < tokens.len() {
        match tokens[index] {
            "Tf" if index >= 2 => {
                let name = tokens[index - 2].trim_start_matches('/');
                font = Some(name.as_bytes().to_vec());
                size = tokens[index - 1].parse().unwrap_or(0.0);
            }
            "g" if index >= 1 => {
                colour = Some(vec![tokens[index - 1].parse().ok()?]);
            }
            "rg" if index >= 3 => {
                colour = Some(vec![
                    tokens[index - 3].parse().ok()?,
                    tokens[index - 2].parse().ok()?,
                    tokens[index - 1].parse().ok()?,
                ]);
            }
            "k" if index >= 4 => {
                colour = Some(vec![
                    tokens[index - 4].parse().ok()?,
                    tokens[index - 3].parse().ok()?,
                    tokens[index - 2].parse().ok()?,
                    tokens[index - 1].parse().ok()?,
                ]);
            }
            _ => {}
        }
        index += 1;
    }
    Some(DefaultAppearance {
        font: font?,
        size,
        colour,
    })
}

/// The annotation's own /DA, else the AcroForm /DA, else the spec default
/// (CPDF_DefaultAppearance).
pub(crate) fn free_text_default_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    acroform: Option<&torcular_syntax::Dictionary>,
) -> String {
    let read = |dict: &torcular_syntax::Dictionary| {
        dict.get_deref(b"DA", doc)
            .ok()
            .and_then(|object| object.as_str().ok())
            .map(crate::metadata::decode_pdf_string)
    };
    read(annotation)
        .or_else(|| acroform.and_then(read))
        .unwrap_or_else(|| "/Helv 0 Tf 0 g".to_string())
}

/// Resolves a /DA font name: the page resources, the AcroForm /DR font
/// dictionary, then the Helvetica face pdfium synthesises for a name the
/// document does not define (GetFontFromDrFontDictOrGenerateFallback).
/// Builds an Identity-H Type0/CIDFontType2 (or CFF OpenType) font from a
/// raw face program, for emitting HarfBuzz glyph ids.  The scratch document
/// only owns the objects while Font parses them; the returned Font owns its
/// face data.
#[allow(clippy::too_many_arguments)]
pub(crate) fn identity_h_font(
    face: &[u8],
    _face_index: u32,
    base_name: &str,
    widths: &[(u32, u16)],
    metrics: &Font,
    search: &crate::substitute::FontSearch,
) -> Option<Arc<Font>> {
    if face.len() < 4 {
        return None;
    }
    let mut document = Document::new();
    let is_cff = &face[..4] == b"OTTO";
    let mut face_dict = dictionary! { "Length" => face.len() as i64 };
    if is_cff {
        face_dict.set("Subtype", Object::Name("OpenType".into()));
    }
    let face_id = document.add_object(Stream::new(face_dict, face.to_vec()));
    let mut descriptor = dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => base_name,
        "Flags" => 32,
        "FontBBox" => vec![
            Object::Integer((metrics.bbox[0] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[1] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[2] * 1000.0).round() as i64),
            Object::Integer((metrics.bbox[3] * 1000.0).round() as i64),
        ],
        "ItalicAngle" => 0,
        "Ascent" => (metrics.ascent * 1000.0).round() as i64,
        "Descent" => (metrics.descent * 1000.0).round() as i64,
        "CapHeight" => (metrics.ascent * 1000.0).round() as i64,
        "StemV" => 80,
    };
    if is_cff {
        descriptor.set("FontFile3", Object::Reference(face_id));
    } else {
        descriptor.set("FontFile2", Object::Reference(face_id));
    }
    let descriptor_id = document.add_object(descriptor);
    let mut w = Vec::new();
    for (glyph, width) in widths {
        w.push(Object::Integer(i64::from(*glyph)));
        w.push(Object::Array(vec![Object::Integer(i64::from(*width))]));
    }
    let cid_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => base_name,
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => Object::Reference(descriptor_id),
        "DW" => 1000,
        "W" => w,
        "CIDToGIDMap" => "Identity",
    });
    let type0_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => base_name,
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(cid_id)],
    });
    let dict = document.get_dictionary(type0_id).ok()?.clone();
    Some(Arc::new(Font::from_dict_with_search(
        &document, &dict, search,
    )))
}

pub(crate) fn free_text_font<F: GeneratedFontSource + ?Sized>(
    doc: &Document,
    name: &[u8],
    fonts: &F,
    acroform: Option<&torcular_syntax::Dictionary>,
    search: &crate::substitute::FontSearch,
) -> Arc<Font> {
    if let Some(font) = fonts.generated_font(name) {
        return font;
    }
    if let Some(dict) = acroform
        .and_then(|acroform| acroform.get_deref(b"DR", doc).ok())
        .and_then(|dr| {
            dr.as_dict()
                .ok()
                .and_then(|dr| dr.get_deref(b"Font", doc).ok())
        })
        .and_then(|list| list.as_dict().ok())
        .and_then(|list| list.get(name).ok())
        .and_then(|value| match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        })
    {
        return Arc::new(Font::from_dict_with_search(doc, dict, search));
    }
    let fallback = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    };
    Arc::new(Font::from_dict_with_search(doc, &fallback, search))
}

pub(crate) fn escape_pdf_string(text: &str, out: &mut String) {
    for byte in text.bytes() {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            _ => out.push(byte as char),
        }
    }
}

/// Writes one show-text operand and the Tj operator for a face.
///
/// A simple font with printable ASCII keeps the literal form the generated
/// appearance tests compare.  A composite face (Type0/Identity-H, the usual
/// embedded /DA font) is written as hex code pairs: a literal would be read
/// as one-byte character codes and paint the wrong glyphs.  When the face
/// maps none of the text, the caller's original string is kept (the old
/// behaviour for fonts with no usable encoding table).
pub(crate) fn push_encoded_string(content: &mut String, bytes: &[u8], font: &Font) {
    if font.composite || bytes.iter().any(|&byte| !(0x20..=0x7e).contains(&byte)) {
        content.push('<');
        for byte in bytes {
            content.push_str(&format!("{byte:02X}"));
        }
        content.push('>');
    } else {
        content.push('(');
        for &byte in bytes {
            match byte {
                b'(' | b')' | b'\\' => {
                    content.push('\\');
                    content.push(byte as char);
                }
                _ => content.push(byte as char),
            }
        }
        content.push(')');
    }
}

pub(crate) fn push_show_text(content: &mut String, text: &str, font: &Font) {
    match font.encode_text(text) {
        Some(bytes) => {
            push_encoded_string(content, &bytes, font);
            content.push_str(" Tj\n");
        }
        None => {
            content.push('(');
            escape_pdf_string(text, content);
            content.push_str(") Tj\n");
        }
    }
}

/// Justified variant of push_show_text: one TJ array whose negative numbers
/// after each space add the line's extra advance.  Keeping the spaces inside
/// the strings preserves text extraction; a face that cannot encode a piece
/// falls back to the plain form.
pub(crate) fn push_show_text_justified(
    content: &mut String,
    text: &str,
    font: &Font,
    size: f64,
    extra: f64,
    horz_scale: f64,
) {
    let is_space = |character: char| matches!(character, ' ' | '\u{00A0}' | '\u{3000}');
    let spaces = text
        .chars()
        .filter(|character| is_space(*character))
        .count();
    if extra <= 0.0 || spaces == 0 || size <= 0.0 || horz_scale <= 0.0 {
        push_show_text(content, text, font);
        return;
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut piece = String::new();
    for character in text.chars() {
        piece.push(character);
        if is_space(character) {
            pieces.push(std::mem::take(&mut piece));
        }
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(pieces.len());
    for piece in &pieces {
        match font.encode_text(piece) {
            Some(bytes) => encoded.push(bytes),
            None => {
                push_show_text(content, text, font);
                return;
            }
        }
    }
    // Tz multiplies text space, so divide the desired point advance by it.
    let adjustment = -extra * 1000.0 / (size * horz_scale);
    content.push('[');
    for (piece, bytes) in pieces.iter().zip(encoded.iter()) {
        push_encoded_string(content, bytes, font);
        // Every space gets the extra, including one at the end of the line
        // (the reference widens the break space too).
        if piece.chars().next_back().is_some_and(is_space) {
            content.push(' ');
            content.push_str(&appearance_number(adjustment));
        }
    }
    content.push_str("] TJ\n");
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FreeTextBorderStyle {
    Solid,
    Dash,
    Beveled,
    Inset,
    Underline,
}

pub(crate) struct FreeTextBorder {
    pub(crate) style: FreeTextBorderStyle,
    pub(crate) width: f64,
    pub(crate) dash: Vec<f64>,
}

/// GetBorderStyleInfo (cpdf_appearancegenerator_common.cpp:271-310): /BS /W and
/// /BS /S only, Beveled and Inset double the stroke width, and /BS /D is the
/// dash pattern.
pub(crate) fn free_text_border_style(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> FreeTextBorder {
    let mut style = FreeTextBorder {
        style: FreeTextBorderStyle::Solid,
        width: 1.0,
        dash: Vec::new(),
    };
    let Ok(bs) = annotation.get_deref(b"BS", doc).and_then(Object::as_dict) else {
        return style;
    };
    if let Ok(width) = bs.get_deref(b"W", doc).and_then(Object::as_float) {
        style.width = f64::from(width);
    }
    if let Some(name) = bs.get_opt(b"S").and_then(|object| object.as_name().ok()) {
        match name.first() {
            Some(b'D') => style.style = FreeTextBorderStyle::Dash,
            Some(b'B') => {
                style.style = FreeTextBorderStyle::Beveled;
                style.width *= 2.0;
            }
            Some(b'I') => {
                style.style = FreeTextBorderStyle::Inset;
                style.width *= 2.0;
            }
            Some(b'U') => style.style = FreeTextBorderStyle::Underline,
            _ => {}
        }
    }
    if let Ok(array) = bs.get_deref(b"D", doc).and_then(Object::as_array) {
        style.dash = array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .filter(|value| *value >= 0.0)
            .collect();
    }
    style
}

/// Pure-Rust shaped advance sum for one run.  Returns None when the face has
/// no program or the shaper cannot handle the text, so the character width
/// path stays the fallback.
pub(crate) fn shaped_run_advance(font: &Font, text: &str, size: f64) -> Option<f64> {
    let first = text.chars().next()? as u32;
    let (face, index, _, _) = font.render_face(first, font.code_len)?;
    let run = crate::font::shape_text(&face, index, text, crate::font::ShapeDirection::Auto)?;
    let advance: i64 = run
        .glyphs
        .iter()
        .map(|glyph| i64::from(glyph.x_advance))
        .sum();
    Some(advance as f64 / f64::from(run.units_per_em) * size)
}

pub(crate) fn free_text_line_width(text: &str, font: &Font, size: f64) -> f64 {
    text.chars()
        .map(|ch| font.width(ch as u32) * size / 1000.0)
        .sum()
}

/// CPVT's character classes (cpvt_section.cpp:26-41): the low bits of its
/// 128-entry table are Latin (0x01), digit (0x02), opening punctuation
/// (0x04), punctuation (0x08) and connective (0x20).
pub(crate) const CPVT_SPECIAL_CHARS: [u8; 128] = [
    0x00, 0x0C, 0x08, 0x0C, 0x08, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x08, 0x00, //
    0x10, 0x00, 0x00, 0x28, 0x0C, 0x08, 0x00, 0x00, 0x28, 0x28, 0x28, 0x28, //
    0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x08, 0x08, //
    0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x0C, 0x00, 0x08, 0x00, 0x00, //
    0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x01, 0x01, 0x0C, 0x00, 0x08, 0x00, 0x00, //
];

pub(crate) fn cpvt_is_latin(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x01 != 0;
    }
    matches!(
        word,
        0x00C0..=0x00FF
            | 0x0100..=0x024F
            | 0x1E00..=0x1EFF
            | 0x2C60..=0x2C7F
            | 0xA720..=0xA7FF
            | 0xFF21..=0xFF3A
            | 0xFF41..=0xFF5A
    )
}

pub(crate) fn cpvt_is_digit(ch: char) -> bool {
    ch.is_ascii_digit()
}

pub(crate) fn cpvt_is_space(ch: char) -> bool {
    ch == '\u{20}' || ch == '\u{3000}'
}

pub(crate) fn cpvt_is_connective(ch: char) -> bool {
    let word = ch as u32;
    word <= 0x7F && CPVT_SPECIAL_CHARS[word as usize] & 0x20 != 0
}

pub(crate) fn cpvt_is_open_style_punctuation(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x04 != 0;
    }
    matches!(
        word,
        0x300A
            | 0x300C
            | 0x300E
            | 0x3010
            | 0x3014
            | 0x3016
            | 0x3018
            | 0x301A
            | 0xFF08
            | 0xFF3B
            | 0xFF5B
            | 0xFF62
    )
}

pub(crate) fn cpvt_is_punctuation(ch: char) -> bool {
    let word = ch as u32;
    if word <= 0x7F {
        return CPVT_SPECIAL_CHARS[word as usize] & 0x08 != 0;
    }
    if (0x0080..=0x00FF).contains(&word) {
        return matches!(
            word,
            0x0082 | 0x0084 | 0x0085 | 0x0091 | 0x0092 | 0x0093 | 0x0094 | 0x0096 | 0x00B4 | 0x00B8
        );
    }
    if (0x2000..=0x206F).contains(&word) {
        return matches!(
            word,
            0x2010..=0x2013
                | 0x2018..=0x201F
                | 0x2032..=0x2037
                | 0x203C..=0x203E
                | 0x2044
        );
    }
    if (0x3000..=0x303F).contains(&word) {
        return matches!(
            word,
            0x3001 | 0x3002 | 0x3003 | 0x3005 | 0x3009..=0x3011 | 0x3014..=0x301F
        );
    }
    if (0xFE50..=0xFE6F).contains(&word) {
        return (0xFE50..=0xFE5E).contains(&word) || word == 0xFE63;
    }
    if (0xFF00..=0xFFEF).contains(&word) {
        return matches!(
            word,
            0xFF01
                | 0xFF02
                | 0xFF07
                | 0xFF08
                | 0xFF09
                | 0xFF0C
                | 0xFF0E
                | 0xFF0F
                | 0xFF1A
                | 0xFF1B
                | 0xFF1F
                | 0xFF3B
                | 0xFF3D
                | 0xFF40
                | 0xFF5B
                | 0xFF5C
                | 0xFF5D
                | 0xFF61
                | 0xFF62
                | 0xFF63
                | 0xFF64
                | 0xFF65
                | 0xFF9E
                | 0xFF9F
        );
    }
    false
}

pub(crate) fn cpvt_is_cjk(ch: char) -> bool {
    let word = ch as u32;
    if matches!(
        word,
        0x1100..=0x11FF
            | 0x2E80..=0x2FFF
            | 0x3040..=0x9FBF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0x20000..=0x2A6DF
            | 0x2F800..=0x2FA1F
    ) {
        return true;
    }
    if (0x3000..=0x303F).contains(&word) {
        return matches!(
            word,
            0x3005
                | 0x3006
                | 0x3021..=0x3029
                | 0x3031..=0x3035
        );
    }
    (0xFF66..=0xFF9D).contains(&word)
}

pub(crate) fn cpvt_is_prefix_symbol(ch: char) -> bool {
    let word = ch as u32;
    let currency = matches!(
        word,
        0x0024
            | 0x0080
            | 0x00A2
            | 0x00A3
            | 0x00A4
            | 0x00A5
            | 0xFE69
            | 0xFF04
            | 0xFFE0
            | 0xFFE1
            | 0xFFE5
            | 0xFFE6
    ) || (0x20A0..=0x20CF).contains(&word);
    currency || word == 0x2116
}

/// NeedDivision (cpvt_section.cpp:150-174): a break is allowed between the two
/// characters.  Latin and digit runs stay whole, punctuation sticks to the
/// word before it, opening punctuation to the word after it, and any other
/// script boundary (CJK, currency) may break.
pub(crate) fn cpvt_need_division(prev: char, cur: char) -> bool {
    if (cpvt_is_latin(prev) || cpvt_is_digit(prev)) && (cpvt_is_latin(cur) || cpvt_is_digit(cur)) {
        return false;
    }
    if cpvt_is_space(cur) || cpvt_is_punctuation(cur) {
        return false;
    }
    if cpvt_is_connective(prev) || cpvt_is_connective(cur) {
        return false;
    }
    if cpvt_is_space(prev) || cpvt_is_punctuation(prev) {
        return true;
    }
    if cpvt_is_prefix_symbol(prev) {
        return false;
    }
    if cpvt_is_prefix_symbol(cur) || cpvt_is_cjk(cur) {
        return true;
    }
    cpvt_is_cjk(prev)
}

/// CPVT_Section::SplitLines (cpvt_section.cpp:542-670): the text is a
/// per-character word array, NeedDivision marks the breaks, a line fills until
/// the next character would pass the plate width, and then backs up to the
/// last break instead of splitting a word.  A single character wider than the
/// plate still gets a line of its own.
pub(crate) fn cpvt_split_lines(
    chars: &[char],
    max_width: f64,
    width_of: impl Fn(char) -> f64,
) -> Vec<std::ops::Range<usize>> {
    let total = chars.len();
    if total == 0 {
        return vec![0..0];
    }
    let mut lines = Vec::new();
    let mut head = 0usize;
    let mut line_width = 0.0f64;
    let mut backup_width = 0.0f64;
    let mut word_start = 0usize;
    let mut full_word = false;
    let mut line_full_word_index = 0i32;
    let mut char_index = 0i32;
    let mut opened = false;
    let mut i = 0usize;
    while i < total {
        let cur = chars[i];
        let prev = i.checked_sub(1).map(|index| chars[index]);
        let advance = width_of(cur);
        if !opened {
            if cpvt_is_open_style_punctuation(cur) {
                opened = true;
                full_word = true;
            } else if prev.is_some_and(|prev| cpvt_need_division(prev, cur)) {
                full_word = true;
            }
        } else if !cpvt_is_space(cur) && !cpvt_is_open_style_punctuation(cur) {
            opened = false;
        }
        if full_word {
            full_word = false;
            if char_index > 0 {
                line_full_word_index += 1;
            }
            word_start = i;
            backup_width = line_width;
        }
        char_index += 1;
        if line_width + advance > max_width {
            if line_full_word_index > 0 {
                i = word_start;
                line_width = backup_width;
            }
            if char_index == 1 {
                line_width = advance;
                i += 1;
            }
            lines.push(head..i);
            head = i;
            line_width = 0.0;
            char_index = 0;
            line_full_word_index = 0;
            full_word = false;
        } else {
            line_width += advance;
            i += 1;
        }
    }
    if head < total {
        lines.push(head..total);
    }
    lines
}

/// GenerateBorderAP (cpdf_appearancegenerator_common.cpp:411-503).
pub(crate) fn emit_free_text_border(
    content: &mut String,
    style: &FreeTextBorder,
    colour: &[f64],
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
) {
    let width = style.width;
    if width <= 0.0 {
        return;
    }
    let half = width / 2.0;
    content.push_str("q\n");
    match style.style {
        FreeTextBorderStyle::Solid => {
            content.push_str(&appearance_colour_string(colour, true));
            write_point(content, (left, bottom));
            content.push_str(&format!(
                " {} {} re\n",
                appearance_number(right - left),
                appearance_number(top - bottom)
            ));
            write_point(content, (left + width, bottom + width));
            content.push_str(&format!(
                " {} {} re f*\n",
                appearance_number((right - left) - 2.0 * width),
                appearance_number((top - bottom) - 2.0 * width)
            ));
        }
        FreeTextBorderStyle::Dash => {
            content.push_str(&appearance_colour_string(colour, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w ");
            if style.dash.is_empty() {
                content.push_str("[] 0 d ");
            } else {
                content.push('[');
                for (index, value) in style.dash.iter().enumerate() {
                    if index > 0 {
                        content.push(' ');
                    }
                    content.push_str(&appearance_number(*value));
                }
                content.push_str("] 0 d ");
            }
            write_point(content, (left + half, bottom + half));
            content.push_str(" m ");
            write_point(content, (left + half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + half, bottom + half));
            content.push_str(" l S\n");
        }
        FreeTextBorderStyle::Beveled | FreeTextBorderStyle::Inset => {
            let beveled = style.style == FreeTextBorderStyle::Beveled;
            let top_left = if beveled { 1.0 } else { 0.5 };
            let bottom_right = if beveled { 0.5 } else { 0.75 };
            content.push_str(&appearance_colour_string(&[top_left], true));
            write_point(content, (left + half, bottom + half));
            content.push_str(" m ");
            write_point(content, (left + half, top - half));
            content.push_str(" l ");
            write_point(content, (right - half, top - half));
            content.push_str(" l ");
            write_point(content, (right - width, top - width));
            content.push_str(" l ");
            write_point(content, (left + width, top - width));
            content.push_str(" l ");
            write_point(content, (left + width, bottom + width));
            content.push_str(" l f\n");
            content.push_str(&appearance_colour_string(&[bottom_right], true));
            write_point(content, (right - half, top - half));
            content.push_str(" m ");
            write_point(content, (right - half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + half, bottom + half));
            content.push_str(" l ");
            write_point(content, (left + width, bottom + width));
            content.push_str(" l ");
            write_point(content, (right - width, bottom + width));
            content.push_str(" l ");
            write_point(content, (right - width, top - width));
            content.push_str(" l f\n");
            content.push_str(&appearance_colour_string(colour, true));
            write_point(content, (left, bottom));
            content.push_str(&format!(
                " {} {} re\n",
                appearance_number(right - left),
                appearance_number(top - bottom)
            ));
            write_point(content, (left + half, bottom + half));
            content.push_str(&format!(
                " {} {} re f*\n",
                appearance_number((right - left) - width),
                appearance_number((top - bottom) - width)
            ));
        }
        FreeTextBorderStyle::Underline => {
            content.push_str(&appearance_colour_string(colour, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w ");
            write_point(content, (left, bottom + half));
            content.push_str(" m ");
            write_point(content, (right, bottom + half));
            content.push_str(" l S\n");
        }
    }
    content.push_str("Q\n");
}

/// The viewer's form-theme frame for a widget with no /MK /BC: a 1 pt bevel
/// whose half-bands are light grey 242 on the top/left and dark grey 174 on
/// the bottom/right, around an outer rim in the same dark grey
/// (CFX_RenderDevice::DrawBorder, kBeveled branch,
/// core/fxge/cfx_renderdevice.cpp:1468-1533).  The theme colours are the
/// "242 top / 174 bottom" pair pdfium's reference build paints around an
/// unchecked box or an empty field (check_box_no_color.pdf).
///
/// pdfium draws the border as three filled shapes: the left/top trapezoid,
/// the right/bottom trapezoid, and the outer half-width ring.  `left` and
/// `top` here are the outer edge of the band, so the caller passes the widget
/// rect expanded by half the width.
pub(crate) fn emit_widget_theme_bevel(
    content: &mut String,
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
) {
    const THEME_LIGHT: [f64; 3] = [242.0 / 255.0, 242.0 / 255.0, 242.0 / 255.0];
    const THEME_DARK: [f64; 3] = [174.0 / 255.0, 174.0 / 255.0, 174.0 / 255.0];
    let width = 1.0;
    let half = width / 2.0;
    if right - left <= 2.0 * width || top - bottom <= 2.0 * width {
        return;
    }
    content.push_str("q\n");
    // Left and top half-band.
    content.push_str(&appearance_colour_string(&THEME_LIGHT, true));
    write_point(content, (left + half, bottom + half));
    content.push_str(" m ");
    write_point(content, (left + half, top - half));
    content.push_str(" l ");
    write_point(content, (right - half, top - half));
    content.push_str(" l ");
    write_point(content, (right - width, top - width));
    content.push_str(" l ");
    write_point(content, (left + width, top - width));
    content.push_str(" l ");
    write_point(content, (left + width, bottom + width));
    content.push_str(" l f\n");
    // Right and bottom half-band.
    content.push_str(&appearance_colour_string(&THEME_DARK, true));
    write_point(content, (right - half, top - half));
    content.push_str(" m ");
    write_point(content, (right - half, bottom + half));
    content.push_str(" l ");
    write_point(content, (left + half, bottom + half));
    content.push_str(" l ");
    write_point(content, (left + width, bottom + width));
    content.push_str(" l ");
    write_point(content, (right - width, bottom + width));
    content.push_str(" l ");
    write_point(content, (right - width, top - width));
    content.push_str(" l f\n");
    // Outer half-width ring, in the dark theme grey.
    content.push_str(&appearance_colour_string(&THEME_DARK, true));
    write_point(content, (left, bottom));
    content.push_str(&format!(
        " {} {} re\n",
        appearance_number(right - left),
        appearance_number(top - bottom)
    ));
    write_point(content, (left + half, bottom + half));
    content.push_str(&format!(
        " {} {} re f*\n",
        appearance_number((right - left) - width),
        appearance_number((top - bottom) - width)
    ));
    content.push_str("Q\n");
}

/// The reference lays a plain box out as ONE line: every run of whitespace
/// (spaces, CR, LF, tabs) collapses to a single space and the text is never
/// wrapped (measured with tools/pdfium-annot-freetext.py; the source's
/// word-wrap at cpdf_richtextlayout.cpp:837-870 is not what the reference
/// build paints).
pub(crate) fn collapse_free_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The plain text of an annotation's /RC rich-text body.
///
/// Stage 1 of the rich path: pdfium lays /RC out with CPDF_RichTextParser /
/// CPDF_RichTextLayout, including per-run fonts, colours and wrapping.  The
/// parser is ported here only far enough to select the body and keep its
/// paragraph and <br> breaks; style attributes are ignored and the box still
/// uses the /DA face and size.  A body that is empty falls back to /Contents.
pub(crate) fn free_text_rich_text(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<String> {
    let rc = annotation
        .get_deref(b"RC", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)?;
    let text = rich_text_plain(&rc);
    (!text.trim().is_empty()).then_some(text)
}

pub(crate) fn rich_text_plain(xml: &str) -> String {
    let mut out = String::new();
    let mut index = 0;
    while index < xml.len() {
        if xml.as_bytes()[index] == b'<' {
            if let Some(offset) = xml[index..].find('>') {
                let raw = &xml[index + 1..index + offset];
                let name = raw
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "p" | "div" | "li" | "br")
                    && !out.is_empty()
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
                index += offset + 1;
                continue;
            }
        }
        let end = xml[index..]
            .find('<')
            .map(|offset| index + offset)
            .unwrap_or(xml.len());
        push_rich_text(&mut out, &xml[index..end]);
        index = end;
    }
    let lines = out
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    lines.join("\n")
}

/// One styled run of an /RC paragraph (stage 2: size, colour and underline;
/// font family/weight/italic and script are still the /DA face).
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct RichStyle {
    pub(crate) size: Option<f64>,
    pub(crate) colour: Option<Vec<f64>>,
    pub(crate) underline: bool,
    pub(crate) word_underline: bool,
    pub(crate) line_through: bool,
    pub(crate) family: Option<String>,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) letter_spacing: Option<f64>,
    /// 1 = superscript, -1 = subscript (vertical-align).
    pub(crate) script: Option<i8>,
    /// xfa-font-horizontal-scale, 1.0 = 100%.
    pub(crate) horz_scale: f64,
}

impl Default for RichStyle {
    fn default() -> Self {
        Self {
            size: None,
            colour: None,
            underline: false,
            word_underline: false,
            line_through: false,
            family: None,
            bold: false,
            italic: false,
            letter_spacing: None,
            script: None,
            horz_scale: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RichRun {
    pub(crate) text: String,
    pub(crate) style: RichStyle,
}

/// Paragraph-level properties of an /RC paragraph (cpdf_richtext.h:62-74).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RichParagraphProps {
    /// 0 left, 1 center, 2 right, 3 justify; None takes the annotation /Q.
    pub(crate) align: Option<i64>,
    pub(crate) rtl: bool,
    pub(crate) margin_top: f64,
    pub(crate) margin_bottom: f64,
    pub(crate) margin_left: f64,
    pub(crate) margin_right: f64,
    pub(crate) text_indent: f64,
    /// Points; None is "normal".
    pub(crate) line_height: Option<f64>,
}

#[derive(Clone, Debug)]
pub(crate) struct RichSegment {
    pub(crate) runs: Vec<RichRun>,
    /// The style in force at the hard break, which sizes an empty line's box
    /// (the reference keeps the segment's break style for exactly that).
    pub(crate) break_style: RichStyle,
}

#[derive(Clone, Debug)]
pub(crate) struct RichParagraph {
    pub(crate) props: RichParagraphProps,
    /// Text split at hard breaks (<br>); each segment wraps on its own.
    pub(crate) segments: Vec<RichSegment>,
}

/// One wrapped line inside a hard-break segment.
#[derive(Clone, Debug)]
pub(crate) struct RichLine {
    pub(crate) runs: Vec<RichRun>,
    /// True when the line stopped because the next character did not fit,
    /// rather than at the end of its segment; only such a line is justified.
    pub(crate) broke: bool,
    pub(crate) break_style: RichStyle,
}

/// The /RC body as styled paragraphs.  Returns None only when the annotation
/// has no /RC at all, in which case the legacy one-line path lays out
/// /Contents.
pub(crate) fn free_text_styled_document(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    body_size: f64,
) -> Option<Vec<RichParagraph>> {
    let rc = annotation
        .get_deref(b"RC", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)?;
    // /DS is the annotation's default style: Acrobat writes the same
    // declarations as an inline style, plus the font shorthand
    // (cpdf_richtextparser.cpp:1163-1170 ParseDefaultStyle).  /RC body and
    // span styles cascade on top of it.
    let ds = annotation
        .get_deref(b"DS", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let (base, ds_props) = rich_default_style(&ds, body_size);
    // The reference parses every /RC body through the rich layout, even when
    // it carries no style deltas (FromAnnotation -> ParseRichContent).  The
    // legacy one-line path is only for annotations without /RC (their
    // /Contents, measured separately), so returning None here would put a
    // plain /RC document in the wrong layout.
    Some(rich_text_styled(&rc, &base, &ds_props, body_size))
}

/// The /DS declaration list: the character style and the paragraph
/// defaults.  The font shorthand is not an inline declaration:
/// "[bold] [italic] family[,family] size".
pub(crate) fn rich_default_style(ds: &str, em_base: f64) -> (RichStyle, RichParagraphProps) {
    let mut style = RichStyle::default();
    let mut props = RichParagraphProps::default();
    for declaration in ds.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("font") {
            apply_font_shorthand(value, &mut style);
        } else {
            apply_rich_style(declaration, &mut style);
            apply_paragraph_style(declaration, &mut props, em_base);
        }
    }
    (style, props)
}

/// Paragraph declarations use lengths whose em base is the current font
/// size (cpdf_richtextparser.cpp:483-535).
pub(crate) fn apply_paragraph_style(css: &str, props: &mut RichParagraphProps, em_base: f64) {
    for declaration in css.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "text-align" => match value.to_ascii_lowercase().as_str() {
                "left" | "start" => props.align = Some(0),
                "center" => props.align = Some(1),
                "right" | "end" => props.align = Some(2),
                "justify" => props.align = Some(3),
                _ => {}
            },
            "line-height" => {
                let lower = value.to_ascii_lowercase();
                if lower == "normal" {
                    props.line_height = None;
                } else if !lower.is_empty()
                    && lower
                        .chars()
                        .all(|character| character.is_ascii_digit() || character == '.')
                {
                    if let Ok(factor) = lower.parse::<f64>() {
                        props.line_height = Some(factor * em_base);
                    }
                } else if let Some(height) = parse_css_length_em(value, em_base) {
                    props.line_height = Some(height);
                }
            }
            "margin-top" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_top = length;
                }
            }
            "margin-bottom" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_bottom = length;
                }
            }
            "margin-left" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_left = length;
                }
            }
            "margin-right" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.margin_right = length;
                }
            }
            "text-indent" => {
                if let Some(length) = parse_css_length_em(value, em_base) {
                    props.text_indent = length;
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn apply_font_shorthand(value: &str, style: &mut RichStyle) {
    let mut tokens: Vec<&str> = value.split_whitespace().collect();
    // The size is the trailing token (cpdf_richtextparser.cpp:531-546).
    if let Some(last) = tokens.last() {
        if let Some(size) = parse_css_length(last) {
            if size > 0.0 {
                style.size = Some(size);
            }
            tokens.pop();
        }
    }
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].to_ascii_lowercase();
        let weight = token.parse::<u32>().unwrap_or(0);
        match token.as_str() {
            "bold" | "bolder" => style.bold = true,
            "lighter" => style.bold = false,
            "italic" | "oblique" => style.italic = true,
            "normal" | "small-caps" => {}
            _ if (100..=900).contains(&weight) && weight % 100 == 0 => {
                style.bold = weight >= 600;
            }
            _ => break,
        }
        index += 1;
    }
    // Everything left is the family list; the first family wins.
    let family = tokens[index..].join(" ");
    let family = family
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(|character| character == '"' || character == '\'');
    if !family.is_empty() {
        style.family = Some(family.to_string());
    }
}

pub(crate) fn rich_text_styled(
    xml: &str,
    base: &RichStyle,
    props_base: &RichParagraphProps,
    body_size: f64,
) -> Vec<RichParagraph> {
    let mut paragraphs: Vec<RichParagraph> = Vec::new();
    let mut segments: Vec<RichSegment> = Vec::new();
    let mut line: Vec<RichRun> = Vec::new();
    let mut stack: Vec<RichStyle> = Vec::new();
    let mut style = base.clone();
    let mut props = props_base.clone();
    let mut body_props = props_base.clone();
    let mut index = 0;
    while index < xml.len() {
        if xml.as_bytes()[index] == b'<' {
            if let Some(offset) = xml[index..].find('>') {
                let raw = &xml[index + 1..index + offset];
                let closing = raw.starts_with('/');
                let name = raw
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                match name.as_str() {
                    // A paragraph boundary.  Closing flushes the paragraph;
                    // opening flushes the previous one and starts a new one
                    // from the body defaults plus this tag's declarations.
                    "p" | "div" | "li" => {
                        if !line.is_empty() {
                            segments.push(RichSegment {
                                runs: std::mem::take(&mut line),
                                break_style: style.clone(),
                            });
                        }
                        if closing {
                            if !segments.is_empty() {
                                paragraphs.push(RichParagraph {
                                    props: props.clone(),
                                    segments: std::mem::take(&mut segments),
                                });
                            }
                        } else {
                            if !segments.is_empty() {
                                paragraphs.push(RichParagraph {
                                    props: props.clone(),
                                    segments: std::mem::take(&mut segments),
                                });
                            }
                            props = body_props.clone();
                            if let Some(value) = attribute(raw, "style") {
                                apply_paragraph_style(
                                    &value,
                                    &mut props,
                                    style.size.unwrap_or(body_size),
                                );
                            }
                            if let Some(dir) = attribute(raw, "dir") {
                                props.rtl = dir.eq_ignore_ascii_case("rtl");
                            }
                        }
                    }
                    // <br> is a hard break: the current line becomes a
                    // segment of the same paragraph, even when empty.
                    "br" => segments.push(RichSegment {
                        runs: std::mem::take(&mut line),
                        break_style: style.clone(),
                    }),
                    "span" | "font" | "body" => {
                        if closing {
                            style = stack.pop().unwrap_or_else(|| base.clone());
                        } else {
                            stack.push(style.clone());
                            if let Some(value) = attribute(raw, "style") {
                                apply_rich_style(&value, &mut style);
                                let em_base = style.size.unwrap_or(body_size);
                                // A paragraph property on any element reaches
                                // the paragraph that contains it (Acrobat
                                // writes text-align on a span).
                                apply_paragraph_style(&value, &mut props, em_base);
                                if name == "body" {
                                    apply_paragraph_style(&value, &mut body_props, em_base);
                                }
                            }
                            if name == "body" {
                                if let Some(dir) = attribute(raw, "dir") {
                                    props.rtl = dir.eq_ignore_ascii_case("rtl");
                                    body_props.rtl = props.rtl;
                                }
                            }
                            for (key, target) in [("size", "font-size"), ("color", "color")] {
                                if let Some(value) = attribute(raw, key) {
                                    let mut delta = RichStyle::default();
                                    apply_rich_style(&format!("{target}:{value}"), &mut delta);
                                    if delta.size.is_some() {
                                        style.size = delta.size;
                                    }
                                    if delta.colour.is_some() {
                                        style.colour = delta.colour;
                                    }
                                }
                            }
                        }
                    }
                    "b" | "i" | "u" => {
                        if closing {
                            style = stack.pop().unwrap_or_else(|| base.clone());
                        } else {
                            stack.push(style.clone());
                            match name.as_str() {
                                "b" => style.bold = true,
                                "i" => style.italic = true,
                                _ => style.underline = true,
                            }
                        }
                    }
                    _ => {}
                }
                index += offset + 1;
                continue;
            }
        }
        let end = xml[index..]
            .find('<')
            .map(|offset| index + offset)
            .unwrap_or(xml.len());
        let mut text = String::new();
        push_rich_text(&mut text, &xml[index..end]);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            if let Some(last) = line.last_mut() {
                if last.style == style {
                    if !last.text.ends_with(' ') && !text.starts_with(' ') {
                        last.text.push(' ');
                    }
                    last.text.push_str(&text);
                    index = end;
                    continue;
                }
            }
            line.push(RichRun {
                text,
                style: style.clone(),
            });
        }
        index = end;
    }
    if !line.is_empty() {
        segments.push(RichSegment {
            runs: std::mem::take(&mut line),
            break_style: style.clone(),
        });
    }
    if !segments.is_empty() {
        paragraphs.push(RichParagraph { props, segments });
    }
    paragraphs
}

/// Reads one XML attribute value from a raw tag body, ignoring case.
pub(crate) fn attribute(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut offset = 0;
    while let Some(position) = lower[offset..].find(&needle) {
        let start = offset + position;
        let before = lower[..start].chars().next_back();
        if before.is_none_or(|character| !character.is_ascii_alphanumeric()) {
            let rest = &tag[start + needle.len()..];
            let quote = rest.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value = &rest[1..];
                let end = value.find(quote)?;
                return Some(value[..end].to_string());
            }
        }
        offset = start + needle.len();
    }
    None
}

pub(crate) fn apply_rich_style(css: &str, style: &mut RichStyle) {
    for declaration in css.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        // An em length is relative to the size in force before this
        // declaration (cpdf_richtextparser.cpp:1146 em_base).
        let em_base = style.size.unwrap_or(12.0);
        match name.trim().to_ascii_lowercase().as_str() {
            "font-size" => {
                if let Some(size) = parse_css_length_em(value.trim(), em_base) {
                    if size > 0.0 {
                        style.size = Some(size);
                    }
                }
            }
            "color" => {
                if let Some(colour) = parse_css_colour(value.trim()) {
                    style.colour = Some(colour);
                }
            }
            "text-decoration" => {
                for token in value.split_whitespace() {
                    match token.to_ascii_lowercase().as_str() {
                        "none" => {
                            style.underline = false;
                            style.word_underline = false;
                            style.line_through = false;
                        }
                        "underline" => style.underline = true,
                        "line-through" => style.line_through = true,
                        "word" => style.word_underline = true,
                        _ => {}
                    }
                }
            }
            "font-family" => {
                let family = value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches(|character| character == '"' || character == '\'')
                    .to_string();
                if !family.is_empty() {
                    style.family = Some(family);
                }
            }
            "font-weight" => {
                let lower = value.to_ascii_lowercase();
                let numeric = lower.parse::<u32>().unwrap_or(0);
                if lower.contains("bold") || numeric >= 600 {
                    style.bold = true;
                }
            }
            "font-style" => {
                let lower = value.to_ascii_lowercase();
                if lower.contains("italic") || lower.contains("oblique") {
                    style.italic = true;
                }
            }
            "letter-spacing" => {
                let lower = value.trim().to_ascii_lowercase();
                if lower == "normal" {
                    style.letter_spacing = Some(0.0);
                } else if let Some(spacing) = parse_css_length_em(&lower, em_base) {
                    style.letter_spacing = Some(spacing);
                }
            }
            "vertical-align" => {
                let lower = value.trim().to_ascii_lowercase();
                style.script = match lower.as_str() {
                    "super" => Some(1),
                    "sub" => Some(-1),
                    _ => None,
                };
            }
            "xfa-font-horizontal-scale" => {
                let lower = value.trim().to_ascii_lowercase();
                let percent = lower.strip_suffix('%').unwrap_or(&lower);
                if let Ok(percent) = percent.parse::<f64>() {
                    if percent > 0.0 {
                        style.horz_scale = percent / 100.0;
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn parse_css_length(value: &str) -> Option<f64> {
    parse_css_length_em(value, 12.0)
}

/// ParseLength's units (cpdf_richtextparser.cpp:55-96): pt, px, em, in,
/// mm, cm and %.  A negative length is legal (text-indent and margins);
/// callers that need a non-negative value check it.
pub(crate) fn parse_css_length_em(value: &str, em_base: f64) -> Option<f64> {
    let lower = value.to_ascii_lowercase();
    let (number, scale) = if let Some(number) = lower.strip_suffix("pt") {
        (number, 1.0)
    } else if let Some(number) = lower.strip_suffix("px") {
        (number, 0.75)
    } else if let Some(number) = lower.strip_suffix("em") {
        (number, em_base)
    } else if let Some(number) = lower.strip_suffix("in") {
        (number, 72.0)
    } else if let Some(number) = lower.strip_suffix("mm") {
        (number, 72.0 / 25.4)
    } else if let Some(number) = lower.strip_suffix("cm") {
        (number, 72.0 / 2.54)
    } else if let Some(number) = lower.strip_suffix('%') {
        (number, em_base / 100.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let value = number.trim().parse::<f64>().ok()?;
    value.is_finite().then_some(value * scale)
}

pub(crate) fn parse_css_colour(value: &str) -> Option<Vec<f64>> {
    let lower = value.trim().to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        let nibble = |index: usize| -> Option<u8> {
            hex.chars()
                .nth(index)
                .and_then(|character| character.to_digit(16))
                .map(|value| value as u8)
        };
        let (red, green, blue) = match hex.len() {
            3 => (nibble(0)? * 17, nibble(1)? * 17, nibble(2)? * 17),
            6 => (
                nibble(0)? * 16 + nibble(1)?,
                nibble(2)? * 16 + nibble(3)?,
                nibble(4)? * 16 + nibble(5)?,
            ),
            _ => return None,
        };
        return Some(vec![
            f64::from(red) / 255.0,
            f64::from(green) / 255.0,
            f64::from(blue) / 255.0,
        ]);
    }
    let inner = lower.strip_prefix("rgb(")?.strip_suffix(')')?;
    let mut channels = inner.split([',', ' ']).filter(|part| !part.is_empty());
    let mut channel = || -> Option<f64> {
        let part = channels.next()?.trim_end_matches('%');
        let value = part.parse::<f64>().ok()?;
        Some((value / 255.0).clamp(0.0, 1.0))
    };
    Some(vec![channel()?, channel()?, channel()?])
}

pub(crate) fn push_rich_text(out: &mut String, chunk: &str) {
    let mut rest = chunk;
    while let Some(offset) = rest.find('&') {
        push_rich_plain(out, &rest[..offset]);
        let after = &rest[offset..];
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            push_rich_plain(out, "&");
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(character) => out.push(character),
            None => push_rich_plain(out, &after[..=end]),
        }
        rest = &after[end + 1..];
    }
    push_rich_plain(out, rest);
}

pub(crate) fn push_rich_plain(out: &mut String, chunk: &str) {
    for character in chunk.chars() {
        if character.is_whitespace() {
            if !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
        } else {
            out.push(character);
        }
    }
}

/// The three leader points of a FreeText callout (/IT /FreeTextCallout with a
/// 4- or 6-number /CL, cpdf_appearancegenerator_freetext.cpp:108-135).
#[derive(Clone, Copy)]
pub(crate) struct CalloutPoints {
    pub(crate) tip: (f64, f64),
    pub(crate) knee: (f64, f64),
    pub(crate) conn: (f64, f64),
}

pub(crate) fn free_text_callout(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<CalloutPoints> {
    if annotation.get_deref(b"IT", doc).ok()?.as_name().ok()? != b"FreeTextCallout" {
        return None;
    }
    let values = annotation.get_deref(b"CL", doc).ok()?.as_array().ok()?;
    if values.len() != 4 && values.len() != 6 {
        return None;
    }
    let number = |index: usize| -> Option<f64> {
        let object = values.get(index)?;
        doc.dereference(object)
            .ok()
            .and_then(|(_, object)| object.as_float().ok())
            .map(f64::from)
    };
    let tip = (number(0)?, number(1)?);
    let knee = (number(2)?, number(3)?);
    let conn = if values.len() == 6 {
        (number(4)?, number(5)?)
    } else {
        knee
    };
    Some(CalloutPoints { tip, knee, conn })
}

pub(crate) fn callout_unit(from: (f64, f64), to: (f64, f64)) -> (f64, f64) {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let length = dx.hypot(dy);
    if length <= 0.0 {
        (1.0, 0.0)
    } else {
        (dx / length, dy / length)
    }
}

/// The leader polyline and its line ending, drawn before the text box
/// (AppendCalloutEnvelope, cpdf_appearancegenerator_freetext.cpp:114-218).
pub(crate) fn emit_free_text_callout(
    content: &mut String,
    points: CalloutPoints,
    width: f64,
    colour: &[f64],
    ending: Option<&[u8]>,
) {
    let border = width.max(0.0);
    let half = border / 2.0;
    let has_knee = (points.knee.0, points.knee.1) != (points.tip.0, points.tip.1);
    let last_start = if has_knee { points.knee } else { points.tip };
    let direction = callout_unit(last_start, points.conn);
    let adjusted = (
        points.conn.0 + direction.0 * half,
        points.conn.1 + direction.1 * half,
    );
    content.push_str("q\n");
    content.push_str(&appearance_colour_string(colour, false));
    if border > 0.0 {
        content.push_str(&appearance_number(border));
        content.push_str(" w\n");
    }
    write_point(content, points.tip);
    content.push_str(" m\n");
    if has_knee {
        write_point(content, points.knee);
        content.push_str(" l\n");
    }
    write_point(content, adjusted);
    content.push_str(" l S\n");
    if let Some(ending) = ending {
        emit_callout_ending(content, points.tip, points.knee, border, ending);
    }
    content.push_str("Q\n");
}

/// EmitEndingWithAngle + the six ending paths (cpdf_appearancegenerator_shapes.cpp:435-500).
pub(crate) fn emit_callout_ending(
    content: &mut String,
    tip: (f64, f64),
    knee: (f64, f64),
    stroke: f64,
    ending: &[u8],
) {
    let (reverse_closed, reverse_open) = (ending == b"RClosedArrow", ending == b"ROpenArrow");
    let known = matches!(
        ending,
        b"OpenArrow"
            | b"ClosedArrow"
            | b"ROpenArrow"
            | b"RClosedArrow"
            | b"Circle"
            | b"Square"
            | b"Diamond"
            | b"Butt"
            | b"Slash"
    );
    if !known {
        return;
    }
    let mut angle = (tip.1 - knee.1).atan2(tip.0 - knee.0);
    if reverse_closed || reverse_open {
        angle += std::f64::consts::PI;
    } else if ending == b"Butt" {
        angle += std::f64::consts::FRAC_PI_2;
    } else if ending == b"Slash" {
        angle -= std::f64::consts::PI / 1.5;
    }
    let (cos, sin) = (angle.cos(), angle.sin());
    content.push_str("q ");
    content.push_str(&appearance_number(cos));
    content.push(' ');
    content.push_str(&appearance_number(sin));
    content.push(' ');
    content.push_str(&appearance_number(-sin));
    content.push(' ');
    content.push_str(&appearance_number(cos));
    content.push(' ');
    write_point(content, tip);
    content.push_str(" cm\n");
    let num = |value: f64| appearance_number(value);
    match ending {
        b"OpenArrow" | b"ROpenArrow" => {
            let length = 9.0 * stroke;
            let (x, y) = (
                -length * (std::f64::consts::PI / 6.0).cos(),
                length * (std::f64::consts::PI / 6.0).sin(),
            );
            content.push_str(&format!(
                "{} {} m 0 0 l {} {} l S\n",
                num(x),
                num(y),
                num(x),
                num(-y)
            ));
        }
        b"ClosedArrow" | b"RClosedArrow" => {
            let length = 9.0 * stroke;
            let (x, y) = (
                -length * (std::f64::consts::PI / 6.0).cos(),
                length * (std::f64::consts::PI / 6.0).sin(),
            );
            content.push_str(&format!(
                "0 0 m {} {} l {} {} l h S\n",
                num(x),
                num(y),
                num(x),
                num(-y)
            ));
        }
        b"Circle" => {
            let radius = 2.5 * stroke;
            let d = 0.5523 * radius;
            content.push_str(&format!(
                "{} 0 m {} {} {} {} 0 {} c {} {} {} {} {} 0 c {} {} {} {} 0 {} c {} {} {} {} {} 0 c S\n",
                num(radius), num(radius), num(d), num(d), num(radius), num(radius),
                num(-d), num(radius), num(-radius), num(d), num(-radius),
                num(-radius), num(-d), num(-d), num(-radius), num(-radius),
                num(d), num(-radius), num(radius), num(-d), num(radius)
            ));
        }
        b"Square" => {
            let half = 3.0 * stroke;
            content.push_str(&format!(
                "{} {} m {} {} l {} {} l {} {} l h S\n",
                num(-half),
                num(-half),
                num(half),
                num(-half),
                num(half),
                num(half),
                num(-half),
                num(half)
            ));
        }
        b"Diamond" => {
            let half = 3.0 * stroke;
            content.push_str(&format!(
                "0 {} m {} 0 l 0 {} l {} 0 l h S\n",
                num(-half),
                num(half),
                num(half),
                num(-half)
            ));
        }
        b"Butt" | b"Slash" => {
            let factor = if ending == b"Butt" { 6.0 } else { 18.0 };
            let half = factor * stroke / 2.0;
            content.push_str(&format!("{} 0 m {} 0 l S\n", num(-half), num(half)));
        }
        _ => {}
    }
    content.push_str("Q\n");
}

/// UAX#9 character reordering for one visual line, keeping each character's
/// style.  The levels come from unicode_bidi; L2 reverses contiguous runs at
/// each level from the highest down.  Shaping is still the font pipeline's
/// job (this only fixes the visual order of the characters).
pub(crate) fn reorder_rich_line(line: &mut Vec<RichRun>, rtl: bool) {
    let mut chars: Vec<(char, RichStyle)> = Vec::new();
    for run in line.iter() {
        for character in run.text.chars() {
            chars.push((character, run.style.clone()));
        }
    }
    let text: String = chars.iter().map(|(character, _)| *character).collect();
    if !rtl && text.is_ascii() {
        return;
    }
    let base = rtl.then_some(unicode_bidi::Level::rtl());
    let info = unicode_bidi::BidiInfo::new(&text, base);
    if info.levels.iter().all(unicode_bidi::Level::is_ltr) {
        return;
    }
    // One entry per grapheme-ish cluster: a base character plus its combining
    // marks (BidiClass NSM), so reversing an RTL run never separates them.
    let mut entries: Vec<(String, RichStyle, u8)> = Vec::new();
    let mut byte = 0usize;
    for (character, style) in chars {
        let level = info.levels[byte].number();
        byte += character.len_utf8();
        if unicode_bidi::bidi_class(character) == unicode_bidi::BidiClass::NSM {
            if let Some(last) = entries.last_mut() {
                last.0.push(character);
                continue;
            }
        }
        // L4: mirror paired punctuation inside an RTL run.
        let character = if level % 2 == 1 {
            mirror_pair(character)
        } else {
            character
        };
        entries.push((character.to_string(), style, level));
    }
    let highest = entries.iter().map(|entry| entry.2).max().unwrap_or(0);
    for level in (1..=highest).rev() {
        let mut index = 0usize;
        while index < entries.len() {
            if entries[index].2 >= level {
                let start = index;
                while index < entries.len() && entries[index].2 >= level {
                    index += 1;
                }
                entries[start..index].reverse();
            } else {
                index += 1;
            }
        }
    }
    let mut out: Vec<RichRun> = Vec::new();
    for (text, style, _) in entries {
        if let Some(last) = out.last_mut() {
            if last.style == style {
                last.text.push_str(&text);
                continue;
            }
        }
        out.push(RichRun { text, style });
    }
    *line = out;
}

pub(crate) fn mirror_pair(character: char) -> char {
    match character {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '\u{00AB}' => '\u{00BB}',
        '\u{00BB}' => '\u{00AB}',
        '\u{2039}' => '\u{203A}',
        '\u{203A}' => '\u{2039}',
        '\u{201C}' => '\u{201D}',
        '\u{201D}' => '\u{201C}',
        '\u{2018}' => '\u{2019}',
        '\u{2019}' => '\u{2018}',
        _ => character,
    }
}

/// Greedy UAX #14 wrap for one styled paragraph: break at the furthest break
/// opportunity whose ink fits, or hard-break a word wider than the plate at a
/// grapheme boundary.  The class and pair tables and the LB7/LB8/LB9/LB18
/// rules live in `rich_break`; every run keeps its own style across the split.
pub(crate) fn wrap_rich_paragraph(
    runs: &[RichRun],
    width: f64,
    indent: f64,
    body_size: f64,
    font: &Font,
    faces: &HashMap<(Option<String>, bool, bool), Arc<Font>>,
) -> Vec<RichLine> {
    let mut chars: Vec<(char, RichStyle)> = Vec::new();
    for run in runs {
        for character in run.text.chars() {
            chars.push((character, run.style.clone()));
        }
    }
    let char_width = |character: char, style: &RichStyle| {
        let face = faces
            .get(&(style.family.clone(), style.bold, style.italic))
            .map(|face| face.as_ref())
            .unwrap_or(font);
        free_text_line_width(
            &character.to_string(),
            face,
            style.size.unwrap_or(body_size),
        )
    };
    let mut lines: Vec<RichLine> = Vec::new();
    let emit = |slice: &[(char, RichStyle)], lines: &mut Vec<RichLine>, broke: bool| {
        let mut line: Vec<RichRun> = Vec::new();
        for (character, style) in slice {
            if let Some(last) = line.last_mut() {
                if last.style == *style {
                    last.text.push(*character);
                    continue;
                }
            }
            line.push(RichRun {
                text: character.to_string(),
                style: style.clone(),
            });
        }
        if !line.is_empty() {
            lines.push(RichLine {
                runs: line,
                broke,
                break_style: RichStyle::default(),
            });
        }
    };
    let characters: Vec<char> = chars.iter().map(|&(character, _)| character).collect();
    // UAX #14 break opportunities, from the same class and pair tables the
    // reference rich-text layout uses.
    let opportunities = crate::rich_break::break_opportunities(&characters);
    let graphemes = crate::rich_break::grapheme_starts(&characters);
    let mut start = 0usize;
    while start < chars.len() {
        // text-indent narrows the first line only.
        let avail = if lines.is_empty() {
            (width - indent).max(0.0)
        } else {
            width
        };
        // A line never starts with a space: the reference breaks after the
        // spaces (LB18), and this skip only matters for the hard fallback.
        while start < chars.len() && crate::rich_break::is_space(chars[start].0) {
            start += 1;
        }
        if start >= chars.len() {
            break;
        }
        // Ink width from *start*: trailing spaces do not count, which is how
        // Acrobat measures a line before centring or wrapping it.
        let mut ink = 0.0f64;
        let mut trailing = 0.0f64;
        let mut end = start;
        while end < chars.len() {
            let step = char_width(chars[end].0, &chars[end].1);
            ink += step;
            if crate::rich_break::is_space(chars[end].0) {
                trailing += step;
            } else {
                trailing = 0.0;
            }
            if ink - trailing > avail + 1e-6 {
                break;
            }
            end += 1;
        }
        if end == chars.len() {
            emit(&chars[start..], &mut lines, false);
            break;
        }
        // The furthest opportunity at or before the offending character:
        // the reference scans forward from the line start and keeps the
        // last one whose ink fits.
        let mut break_at = None;
        for index in (start + 1..=end).rev() {
            if opportunities[index] {
                break_at = Some(index);
                break;
            }
        }
        let break_at = break_at.unwrap_or_else(|| {
            // A word wider than the plate: break inside it at the last
            // grapheme boundary that fits, else at the first one.
            (start + 1..=end)
                .rev()
                .find(|&index| graphemes[index])
                .or_else(|| (start + 1..chars.len()).find(|&index| graphemes[index]))
                .unwrap_or(chars.len())
        });
        emit(&chars[start..break_at], &mut lines, break_at < chars.len());
        start = break_at;
    }
    if lines.is_empty() {
        lines.push(RichLine {
            runs: Vec::new(),
            broke: false,
            break_style: RichStyle::default(),
        });
    }
    lines
}

pub(crate) fn rich_family_name(family: &str) -> String {
    let lower = family.to_ascii_lowercase();
    if lower.contains("helvetica") || lower.contains("arial") || lower.contains("sans") {
        "Helvetica".to_string()
    } else if lower.contains("times") || lower.contains("serif") {
        "Times".to_string()
    } else if lower.contains("courier") || lower.contains("mono") {
        "Courier".to_string()
    } else {
        family.to_string()
    }
}

pub(crate) fn rich_base_font(family: &str, bold: bool, italic: bool) -> String {
    let family = rich_family_name(family);
    match (family.as_str(), bold, italic) {
        ("Helvetica", false, false) => "Helvetica".to_string(),
        ("Helvetica", true, false) => "Helvetica-Bold".to_string(),
        ("Helvetica", false, true) => "Helvetica-Oblique".to_string(),
        ("Helvetica", true, true) => "Helvetica-BoldOblique".to_string(),
        ("Times", false, false) => "Times-Roman".to_string(),
        ("Times", true, false) => "Times-Bold".to_string(),
        ("Times", false, true) => "Times-Italic".to_string(),
        ("Times", true, true) => "Times-BoldItalic".to_string(),
        ("Courier", false, false) => "Courier".to_string(),
        ("Courier", true, false) => "Courier-Bold".to_string(),
        ("Courier", false, true) => "Courier-Oblique".to_string(),
        ("Courier", true, true) => "Courier-BoldOblique".to_string(),
        _ => match (bold, italic) {
            (true, true) => format!("{family}-BoldItalic"),
            (true, false) => format!("{family}-Bold"),
            (false, true) => format!("{family}-Italic"),
            (false, false) => family,
        },
    }
}

/// Scripts that need complex shaping even in LTR order (Indic, Thai, Khmer,
/// Myanmar, Tai).  Latin/CJK do not need shaping here.
pub(crate) fn complex_ltr_script(character: char) -> bool {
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

pub(crate) fn line_is_complex_ltr(line: &[RichRun]) -> bool {
    let mut complex = false;
    for run in line {
        for character in run.text.chars() {
            if matches!(
                unicode_bidi::bidi_class(character),
                unicode_bidi::BidiClass::R
                    | unicode_bidi::BidiClass::AL
                    | unicode_bidi::BidiClass::AN
            ) {
                return false;
            }
            complex |= complex_ltr_script(character);
        }
    }
    complex
}

pub(crate) fn line_has_mixed_direction(line: &[RichRun]) -> bool {
    let mut has_rtl = false;
    let mut has_ltr = false;
    for run in line {
        for character in run.text.chars() {
            match unicode_bidi::bidi_class(character) {
                unicode_bidi::BidiClass::R
                | unicode_bidi::BidiClass::AL
                | unicode_bidi::BidiClass::AN => has_rtl = true,
                unicode_bidi::BidiClass::L => has_ltr = true,
                _ => {}
            }
        }
    }
    has_rtl && has_ltr
}

pub(crate) fn run_is_rtl(run: &RichRun) -> bool {
    run.text
        .chars()
        .find_map(|character| match unicode_bidi::bidi_class(character) {
            unicode_bidi::BidiClass::R
            | unicode_bidi::BidiClass::AL
            | unicode_bidi::BidiClass::AN => Some(true),
            unicode_bidi::BidiClass::L => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

pub(crate) fn run_has_complex_ltr(run: &RichRun) -> bool {
    !run_is_rtl(run) && run.text.chars().any(complex_ltr_script)
}

/// Reorders whole style runs for a mixed-direction line and reports whether
/// any RTL content was found.  Run order follows the paragraph level: LTR
/// paragraph -> RTL runs at level 1; RTL paragraph -> LTR runs at level 2.
/// The characters inside a run stay logical so HarfBuzz can shape them.
pub(crate) fn reorder_rich_runs(line: &mut Vec<RichRun>, rtl: bool) -> bool {
    let text: String = line.iter().map(|run| run.text.as_str()).collect();
    let base = rtl.then_some(unicode_bidi::Level::rtl());
    let info = unicode_bidi::BidiInfo::new(&text, base);
    let base = info
        .paragraphs
        .first()
        .map(|paragraph| paragraph.level.number())
        .unwrap_or(0);
    let has_rtl = base % 2 == 1 || line.iter().any(run_is_rtl);
    if !has_rtl {
        return false;
    }
    let mut levels: Vec<u8> = line
        .iter()
        .map(|run| match (base % 2, run_is_rtl(run)) {
            (0, false) => 0,
            (0, true) => 1,
            (_, true) => 1,
            (_, false) => 2,
        })
        .collect();
    for level in (1..=2).rev() {
        let mut index = 0usize;
        while index < line.len() {
            if levels[index] >= level {
                let start = index;
                while index < line.len() && levels[index] >= level {
                    index += 1;
                }
                line[start..index].reverse();
                levels[start..index].reverse();
            } else {
                index += 1;
            }
        }
    }
    true
}

/// Whether every strong character on the line is right-to-left, so the shaper
/// can shape the logical text directly instead of the bidi-reordered copy.
pub(crate) fn line_is_uniform_rtl(line: &[RichRun]) -> bool {
    let mut strong = false;
    for run in line {
        for character in run.text.chars() {
            match unicode_bidi::bidi_class(character) {
                unicode_bidi::BidiClass::R
                | unicode_bidi::BidiClass::AL
                | unicode_bidi::BidiClass::AN => strong = true,
                unicode_bidi::BidiClass::L => return false,
                _ => {}
            }
        }
    }
    strong
}

/// Shaped glyph emission.  Positions every glyph with its own
/// Tm and a 2-byte Identity-H code, so the Identity font's W array can stay
/// empty (DW only).  Returns the x after the run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_hb_run(
    content: &mut String,
    run: &RichRun,
    face_font: &Arc<Font>,
    size: f64,
    start_x: f64,
    baseline: f64,
    spacing: f64,
    space_extra: f64,
    horz_scale: f64,
    rtl: bool,
    colour: &[f64],
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
    cache: &mut HashMap<(usize, usize, u32), (Vec<u8>, f64)>,
    next_alias: &mut usize,
) -> Option<f64> {
    let first = run.text.chars().next()? as u32;
    let (face, index, _, _) = face_font.render_face(first, face_font.code_len)?;
    let shaped = crate::font::shape_text_bidi(&face, index, &run.text, rtl)?;
    let upem = f64::from(shaped.units_per_em);
    let glyphs = &shaped.glyphs;
    if glyphs.iter().any(|glyph| glyph.glyph_id > 0xFFFF) {
        return None;
    }
    let key = (Arc::as_ptr(&face) as *const u8 as usize, face.len(), index);
    let alias = if let Some((alias, _)) = cache.get(&key) {
        alias.clone()
    } else {
        let name = format!("TorcularHB{next_alias}");
        let font = identity_h_font(&face, index, &name, &[], face_font, search)?;
        let alias = format!("HB{next_alias}").into_bytes();
        *next_alias += 1;
        fonts.insert(alias.clone(), font);
        cache.insert(key, (alias.clone(), upem));
        alias
    };
    let alias = String::from_utf8_lossy(&alias).into_owned();
    let mut x = start_x;
    for glyph in glyphs {
        let advance = f64::from(glyph.x_advance) / upem * size;
        content.push_str("/");
        content.push_str(&alias);
        content.push(' ');
        content.push_str(&appearance_number(size));
        content.push_str(" Tf\n");
        content.push_str(&appearance_number(horz_scale * 100.0));
        content.push_str(" Tz\n");
        content.push_str(&appearance_colour_string(colour, true));
        content.push_str("1 0 0 1 ");
        write_point(
            content,
            (
                x + f64::from(glyph.x_offset) / upem * size,
                baseline + f64::from(glyph.y_offset) / upem * size,
            ),
        );
        content.push_str(&format!(" Tm <{:04X}> Tj\n", glyph.glyph_id));
        x += (advance + spacing) * horz_scale;
        if run
            .text
            .get(glyph.cluster as usize..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
        {
            x += space_extra;
        }
    }
    Some(x)
}

/// Draws styled /RC lines: one Tf/Tm/Tj group per run, with underline
/// Auto-size for a rich document whose /DA (and /DS) size is 0: try the
/// CPVT ladder from largest to smallest and keep the first size whose block
/// fits the plate (cpdf_richtextlayout.cpp:683-718).  The reference only
/// searches when every run is single-style; colour-only differences do not
/// disturb that, so compare the metrics-relevant part of the style.
pub(crate) fn auto_rich_size(
    paragraphs: &[RichParagraph],
    plate_width: f64,
    plate_height: f64,
    align: i64,
    font: &Arc<Font>,
    doc: &Document,
    search: &crate::substitute::FontSearch,
) -> f64 {
    const STEPS: [f64; 25] = [
        144.0, 130.0, 120.0, 110.0, 100.0, 90.0, 80.0, 70.0, 60.0, 55.0, 50.0, 45.0, 40.0, 35.0,
        30.0, 25.0, 20.0, 18.0, 14.0, 12.0, 10.0, 9.0, 8.0, 6.0, 4.0,
    ];
    // The reference refuses the ladder only when a run overrides its size or
    // script; different families are laid out and measured with their own
    // faces.
    let mut faces: HashMap<(Option<String>, bool, bool), Arc<Font>> = HashMap::new();
    faces.insert((None, false, false), Arc::clone(font));
    for paragraph in paragraphs {
        for segment in &paragraph.segments {
            for run in &segment.runs {
                if run.style.size.is_some() || run.style.script.is_some() {
                    return 12.0;
                }
                let key = (run.style.family.clone(), run.style.bold, run.style.italic);
                if faces.contains_key(&key) {
                    continue;
                }
                let base = key.0.clone().unwrap_or_else(|| font.base_name.to_string());
                let name = rich_base_font(&base, key.1, key.2);
                faces.insert(
                    key,
                    Arc::new(Font::from_dict_with_search(
                        doc,
                        &dictionary! {
                            "Type" => "Font",
                            "Subtype" => "Type1",
                            "BaseFont" => Object::Name(name.into()),
                        },
                        search,
                    )),
                );
            }
        }
    }
    let face_of = |style: &RichStyle| {
        faces
            .get(&(style.family.clone(), style.bold, style.italic))
            .unwrap_or(font)
    };
    let run_width = |run: &RichRun, size: f64| {
        let face = face_of(&run.style);
        let spacing = run.style.letter_spacing.unwrap_or(0.0);
        (free_text_line_width(&run.text, face, size) + spacing * run.text.chars().count() as f64)
            * run.style.horz_scale
    };
    for size in STEPS {
        let mut height = 0.0f64;
        let mut widest = 0.0f64;
        for (index, paragraph) in paragraphs.iter().enumerate() {
            let margin_left = paragraph.props.margin_left.max(0.0);
            let margin_right = paragraph.props.margin_right.max(0.0);
            let inner = (plate_width - margin_left - margin_right).max(0.0);
            height += if index == 0 {
                paragraph.props.margin_top
            } else {
                paragraphs[index - 1]
                    .props
                    .margin_bottom
                    .max(paragraph.props.margin_top)
            };
            let mut first_line = true;
            for segment in &paragraph.segments {
                let indent = if first_line {
                    paragraph.props.text_indent
                } else {
                    0.0
                };
                for line in wrap_rich_paragraph(&segment.runs, inner, indent, size, font, &faces) {
                    let line_indent = if first_line { indent } else { 0.0 };
                    first_line = false;
                    let avail = (inner - line_indent).max(0.0);
                    let mut ink: f64 = line.runs.iter().map(|run| run_width(run, size)).sum();
                    'trim: for run in line.runs.iter().rev() {
                        for character in run.text.chars().rev() {
                            if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                                let face = face_of(&run.style);
                                ink -= (free_text_line_width(&character.to_string(), face, size)
                                    + run.style.letter_spacing.unwrap_or(0.0))
                                    * run.style.horz_scale;
                            } else {
                                break 'trim;
                            }
                        }
                    }
                    let ink = ink.max(0.0);
                    let slack = (avail - ink).max(0.0);
                    let mut line_align = paragraph.props.align.unwrap_or(align);
                    if paragraph.props.rtl {
                        line_align = match line_align {
                            0 => 2,
                            2 => 0,
                            other => other,
                        };
                    }
                    let start = margin_left
                        + line_indent
                        + match line_align {
                            1 => slack / 2.0,
                            2 => slack,
                            _ => 0.0,
                        };
                    widest = widest.max(start + ink);
                    let mut ascent = 0.0f64;
                    let mut descent = 0.0f64;
                    for run in &line.runs {
                        let face = face_of(&run.style);
                        ascent = ascent.max(face.ascent * size);
                        descent = descent.max(-face.descent * size);
                    }
                    if line.runs.is_empty() {
                        ascent = font.ascent * size;
                        descent = -font.descent * size;
                    }
                    height += paragraph
                        .props
                        .line_height
                        .filter(|height| *height > 0.0)
                        .unwrap_or(ascent + descent + 0.2 * size);
                }
            }
        }
        if let Some(last) = paragraphs.last() {
            height += last.props.margin_bottom;
        }
        if height <= plate_height + 0.01 && widest <= plate_width + 0.01 {
            return size;
        }
    }
    4.0
}

pub(crate) fn emit_styled_free_text(
    content: &mut String,
    paragraphs: &[RichParagraph],
    da: &DefaultAppearance,
    font: &Arc<Font>,
    body_size: f64,
    vertical_alignment: i64,
    plate_left: f64,
    plate_bottom: f64,
    plate_right: f64,
    plate_top: f64,
    align: i64,
    doc: &Document,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
) {
    let plate_width = (plate_right - plate_left).max(0.0);
    let plate_height = (plate_top - plate_bottom).max(0.0);

    // Wrap each paragraph's hard-break segments.  text-indent belongs to the
    // paragraph's first line only (cpdf_richtextlayout.cpp:829-838).
    let mut wrapped: Vec<(RichParagraphProps, Vec<RichLine>)> = Vec::new();
    for paragraph in paragraphs {
        let margin_left = paragraph.props.margin_left.max(0.0);
        let margin_right = paragraph.props.margin_right.max(0.0);
        let inner = (plate_width - margin_left - margin_right).max(0.0);
        let mut lines: Vec<RichLine> = Vec::new();
        let mut first_line = true;
        for segment in &paragraph.segments {
            let indent = if first_line {
                paragraph.props.text_indent
            } else {
                0.0
            };
            for mut line in wrap_rich_paragraph(
                &segment.runs,
                inner,
                indent,
                body_size,
                font,
                &HashMap::new(),
            ) {
                first_line = false;
                line.break_style = segment.break_style.clone();
                lines.push(line);
            }
        }
        if lines.is_empty() {
            lines.push(RichLine {
                runs: Vec::new(),
                broke: false,
                break_style: RichStyle::default(),
            });
        }
        for line in &mut lines {
            if reorder_rich_runs(&mut line.runs, paragraph.props.rtl) {
                // Each logical run is shaped in its own direction; the run
                // order is already visual, so the character reorder would
                // reverse RTL runs twice.
                continue;
            }
            reorder_rich_line(&mut line.runs, paragraph.props.rtl);
        }
        wrapped.push((paragraph.props.clone(), lines));
    }
    // Resolve one face per (family, bold, italic), adding a resource alias for
    // each non-body face.  Family names go through the same substitution
    // search as /DA, and bold/italic become the standard base-font suffixes.
    let mut faces: HashMap<(Option<String>, bool, bool), (Vec<u8>, Arc<Font>)> = HashMap::new();
    faces.insert((None, false, false), (da.font.clone(), Arc::clone(font)));
    let mut next_alias = 0usize;
    for (_, lines) in &wrapped {
        for line in lines {
            for run in &line.runs {
                let key = (run.style.family.clone(), run.style.bold, run.style.italic);
                if faces.contains_key(&key) {
                    continue;
                }
                let base = key.0.clone().unwrap_or_else(|| {
                    font.base_name
                        .split('+')
                        .next_back()
                        .unwrap_or("Helvetica")
                        .to_string()
                });
                let name = rich_base_font(&base, key.1, key.2);
                let dict = dictionary! {
                    "Type" => "Font",
                    "Subtype" => "Type1",
                    "BaseFont" => Object::Name(name.into()),
                };
                let face = Arc::new(Font::from_dict_with_search(doc, &dict, search));
                let alias = format!("FR{next_alias}").into_bytes();
                next_alias += 1;
                fonts.insert(alias.clone(), Arc::clone(&face));
                faces.insert(key, (alias, face));
            }
        }
    }
    let scaled_size = |style: &RichStyle| {
        let base = style.size.unwrap_or(body_size);
        if style.script.is_some() {
            (base * 0.66 * 100.0).round() / 100.0
        } else {
            base
        }
    };
    let run_rise = |style: &RichStyle| {
        let base = style.size.unwrap_or(body_size);
        match style.script {
            Some(1) => base * 0.31,
            Some(-1) => base * -0.15,
            _ => 0.0,
        }
    };
    let mut hb_cache: HashMap<(usize, usize, u32), (Vec<u8>, f64)> = HashMap::new();
    let mut hb_next_alias = 0usize;
    let line_metrics = |line: &RichLine| {
        if line.runs.is_empty() {
            // An empty line keeps the box of the style in force at the hard
            // break (the reference's segment.break_style), not the body face.
            let style = &line.break_style;
            let size = style.size.unwrap_or(body_size);
            let key = (style.family.clone(), style.bold, style.italic);
            let face = faces.get(&key).map(|(_, face)| face).unwrap_or(font);
            return (
                face.ascent * size,
                -face.descent * size,
                (face.ascent - face.descent + 0.2) * size,
            );
        }
        let mut max_size = body_size;
        let mut ascent: f64 = 0.0;
        let mut descent: f64 = 0.0;
        for run in &line.runs {
            let size = scaled_size(&run.style);
            let rise = run_rise(&run.style);
            max_size = max_size.max(run.style.size.unwrap_or(body_size));
            let key = (run.style.family.clone(), run.style.bold, run.style.italic);
            let face = faces.get(&key).map(|(_, face)| face).unwrap_or(font);
            ascent = ascent.max(face.ascent * size + rise.max(0.0));
            descent = descent.max(-face.descent * size - rise.min(0.0));
        }
        (ascent, descent, ascent + descent + 0.2 * max_size)
    };
    // line-height replaces the line box only (not the ascent), and paragraph
    // margins collapse to the larger one (cpdf_richtextlayout.cpp:674-682,
    // 994-1003).
    let line_box = |props: &RichParagraphProps, metric: f64| {
        props
            .line_height
            .filter(|height| *height > 0.0)
            .unwrap_or(metric)
    };
    let mut content_height = 0.0f64;
    for (index, (props, lines)) in wrapped.iter().enumerate() {
        content_height += if index == 0 {
            props.margin_top
        } else {
            wrapped[index - 1].0.margin_bottom.max(props.margin_top)
        };
        for line in lines {
            content_height += line_box(props, line_metrics(line).2);
        }
    }
    if let Some((props, _)) = wrapped.last() {
        content_height += props.margin_bottom;
    }
    // GetVerticalAlign: 0 top, 1 middle, 2 bottom; the reference metadata
    // default is top.
    let top_offset = match vertical_alignment {
        1 => ((plate_height - content_height) / 2.0).max(0.0),
        2 => (plate_height - content_height).max(0.0),
        _ => 0.0,
    };
    content.push_str("/Tx BMC\nq\n");
    write_point(content, (plate_left, plate_bottom));
    content.push_str(&format!(
        " {} {} re W n\nBT\n",
        appearance_number(plate_width),
        appearance_number(plate_height)
    ));
    let mut decorations: Vec<(f64, f64, f64, f64, Vec<f64>)> = Vec::new();
    let mut cursor = 0.0;
    let fallback_colour = da.colour.clone().unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    for (paragraph_index, (props, lines)) in wrapped.iter().enumerate() {
        cursor += if paragraph_index == 0 {
            props.margin_top
        } else {
            wrapped[paragraph_index - 1]
                .0
                .margin_bottom
                .max(props.margin_top)
        };
        let margin_left = props.margin_left.max(0.0);
        let margin_right = props.margin_right.max(0.0);
        let inner = (plate_width - margin_left - margin_right).max(0.0);
        for (line_index, line) in lines.iter().enumerate() {
            let line_rtl = line_is_uniform_rtl(&line.runs);
            let line_hb =
                line_rtl || line_is_complex_ltr(&line.runs) || line_has_mixed_direction(&line.runs);
            let indent = if line_index == 0 {
                props.text_indent
            } else {
                0.0
            };
            let avail = (inner - indent).max(0.0);
            let (ascent, _descent, line_height) = line_metrics(line);
            let widths = line
                .runs
                .iter()
                .map(|run| {
                    let size = scaled_size(&run.style);
                    let key = (run.style.family.clone(), run.style.bold, run.style.italic);
                    let face = faces.get(&key).map(|(_, face)| face).unwrap_or(font);
                    let spacing = run.style.letter_spacing.unwrap_or(0.0);
                    let base = if line_hb || run_is_rtl(run) || run_has_complex_ltr(run) {
                        shaped_run_advance(face, &run.text, size)
                            .unwrap_or_else(|| free_text_line_width(&run.text, face, size))
                    } else {
                        free_text_line_width(&run.text, face, size)
                    };
                    (base + spacing * run.text.chars().count() as f64) * run.style.horz_scale
                })
                .collect::<Vec<_>>();
            let width: f64 = widths.iter().sum();
            // Ink width: trailing spaces do not count for wrapping, centring
            // or right alignment, but they stay in the run so a justified
            // line can widen them (InkWidth and RunsFor keep them).
            let mut ink = width;
            'trim: for run in line.runs.iter().rev() {
                let size = scaled_size(&run.style);
                let key = (run.style.family.clone(), run.style.bold, run.style.italic);
                let face = faces.get(&key).map(|(_, face)| face).unwrap_or(font);
                let spacing = run.style.letter_spacing.unwrap_or(0.0);
                for character in run.text.chars().rev() {
                    if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                        ink -= (free_text_line_width(&character.to_string(), face, size) + spacing)
                            * run.style.horz_scale;
                    } else {
                        break 'trim;
                    }
                }
            }
            let ink = ink.max(0.0);
            let slack = (avail - ink).max(0.0);
            // 3 is justify; an RTL paragraph swaps the left and right ends.
            let mut line_align = props.align.unwrap_or(align);
            if props.rtl {
                line_align = match line_align {
                    0 => 2,
                    2 => 0,
                    other => other,
                };
            }
            // Only a line that broke by width is justified (a segment's last
            // line keeps its natural spaces), and the slack goes into every
            // space (cpdf_richtextlayout.cpp:928-972).
            let spaces: usize = line
                .runs
                .iter()
                .map(|run| {
                    run.text
                        .chars()
                        .filter(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
                        .count()
                })
                .sum();
            let justify = line_align == 3 && line.broke && spaces > 0;
            let extra = if justify { slack / spaces as f64 } else { 0.0 };
            let mut x = plate_left
                + margin_left
                + indent
                + match line_align {
                    1 => slack / 2.0,
                    2 => slack,
                    _ => 0.0,
                };
            let baseline = plate_top - top_offset - cursor - ascent;
            for (run, run_width) in line.runs.iter().zip(widths.iter()) {
                let size = scaled_size(&run.style);
                let rise = run_rise(&run.style);
                let key = (run.style.family.clone(), run.style.bold, run.style.italic);
                let (alias, face) = faces.get(&key).expect("resolved above");
                let colour = run
                    .style
                    .colour
                    .clone()
                    .unwrap_or_else(|| fallback_colour.clone());
                let run_spaces = run
                    .text
                    .chars()
                    .filter(|character| matches!(character, ' ' | '\u{00A0}' | '\u{3000}'))
                    .count();
                let run_rtl = run_is_rtl(run);
                let run_hb = line_hb || run_rtl || run_has_complex_ltr(run);
                if run_hb {
                    let spacing = run.style.letter_spacing.unwrap_or(0.0);
                    if let Some(end) = emit_hb_run(
                        content,
                        run,
                        face,
                        size,
                        x,
                        baseline + rise,
                        spacing,
                        extra,
                        run.style.horz_scale,
                        run_rtl,
                        &colour,
                        search,
                        fonts,
                        &mut hb_cache,
                        &mut hb_next_alias,
                    ) {
                        if run.style.underline {
                            let descent = -face.descent * size;
                            decorations.push((
                                x,
                                end,
                                baseline + rise - 0.44 * descent,
                                0.16 * descent,
                                colour,
                            ));
                        }
                        x = end;
                        continue;
                    }
                }
                content.push_str("/");
                content.push_str(&String::from_utf8_lossy(alias));
                content.push(' ');
                content.push_str(&appearance_number(size));
                content.push_str(" Tf\n");
                content.push_str(&appearance_number(run.style.letter_spacing.unwrap_or(0.0)));
                content.push_str(" Tc\n");
                content.push_str(&appearance_number(run.style.horz_scale * 100.0));
                content.push_str(" Tz\n");
                content.push_str(&appearance_colour_string(&colour, true));
                content.push_str("1 0 0 1 ");
                write_point(content, (x, baseline + rise));
                content.push_str(" Tm ");
                push_show_text_justified(
                    content,
                    &run.text,
                    face,
                    size,
                    extra,
                    run.style.horz_scale,
                );
                if run.style.underline {
                    let descent = -face.descent * size;
                    decorations.push((
                        x,
                        x + run_width + extra * run_spaces as f64,
                        baseline + rise - 0.44 * descent,
                        0.16 * descent,
                        colour.clone(),
                    ));
                }
                if run.style.word_underline || run.style.line_through {
                    let ascent = face.ascent * size;
                    let descent = -face.descent * size;
                    if run.style.word_underline {
                        let mut cursor = x;
                        let mut word_start: Option<f64> = None;
                        for character in run.text.chars() {
                            let width = free_text_line_width(&character.to_string(), face, size)
                                * run.style.horz_scale;
                            if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                                if let Some(start) = word_start.take() {
                                    decorations.push((
                                        start,
                                        cursor,
                                        baseline + rise - 0.44 * descent,
                                        0.16 * descent,
                                        colour.clone(),
                                    ));
                                }
                            } else {
                                word_start.get_or_insert(cursor);
                            }
                            cursor += width;
                            if matches!(character, ' ' | '\u{00A0}' | '\u{3000}') {
                                cursor += extra;
                            }
                        }
                        if let Some(start) = word_start {
                            decorations.push((
                                start,
                                cursor,
                                baseline + rise - 0.44 * descent,
                                0.16 * descent,
                                colour.clone(),
                            ));
                        }
                    }
                    if run.style.line_through {
                        decorations.push((
                            x,
                            x + run_width + extra * run_spaces as f64,
                            baseline + rise + 0.39 * ascent,
                            0.04 * ascent,
                            colour,
                        ));
                    }
                }
                x += run_width + extra * run_spaces as f64;
            }
            cursor += line_box(props, line_height);
        }
    }
    content.push_str("ET\n");
    for (x0, x1, y, thickness, colour) in decorations {
        if x1 <= x0 || thickness <= 0.0 {
            continue;
        }
        content.push_str("q\n");
        content.push_str(&appearance_colour_string(&colour, false));
        content.push_str(&appearance_number(thickness));
        content.push_str(" w\n");
        write_point(content, (x0, y));
        content.push_str(" m\n");
        write_point(content, (x1, y));
        content.push_str(" l S\nQ\n");
    }
    content.push_str("Q\nEMC\n");
}

/// GenerateFreeTextAP's plain-box path (cpdf_appearancegenerator_freetext.cpp):
/// the /C background, the solid border ring, and /Contents wrapped into the
/// text plate (the /Rect deflated by twice the border width, FreeTextPlate
/// :251-272) at the /DA size, /Q alignment and top vertical alignment.
/// EmbedPDF's own annotation metadata (/EMBD_Metadata); other readers ignore
/// it, but the reference build stores its recorded rotation and vertical
/// alignment there.
pub(crate) fn embed_metadata<'a>(
    doc: &'a Document,
    annotation: &'a torcular_syntax::Dictionary,
) -> Option<&'a torcular_syntax::Dictionary> {
    annotation
        .get_deref(b"EMBD_Metadata", doc)
        .ok()?
        .as_dict()
        .ok()
}

/// GetRectDifferences: /RD insets the shape from /Rect, and an inverted
/// result falls back to /Rect (cpdf_appearancegenerator_common.cpp:85-100).
pub(crate) fn free_text_rd_rect(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Rect {
    let Some(array) = annotation
        .get_deref(b"RD", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    else {
        return rect;
    };
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .map(|value| to_micro(f64::from(value)))
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return rect;
    }
    let shaped = Rect::new(
        rect.left + values[0],
        rect.bottom + values[1],
        rect.right - values[2],
        rect.top - values[3],
    );
    if shaped.left <= shaped.right && shaped.bottom <= shaped.top {
        shaped
    } else {
        rect
    }
}

/// GetRecordedAnnotRotation: /Rotation in (0.01, 359.99) degrees about the
/// centre of /UnrotatedRect (cpdf_annot_rotation.cpp:53-70).
pub(crate) fn recorded_rotation(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> Option<(f64, [f64; 4])> {
    let metadata = embed_metadata(doc, annotation)?;
    let degrees = metadata.get_opt(b"Rotation")?.as_float().ok()? as f64;
    let degrees = degrees.rem_euclid(360.0);
    if !(0.01..=359.99).contains(&degrees) {
        return None;
    }
    let array = metadata.get_opt(b"UnrotatedRect")?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            doc.dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    if values.len() != 4 {
        return None;
    }
    let (left, right) = (
        f64::from(values[0].min(values[2])),
        f64::from(values[0].max(values[2])),
    );
    let (bottom, top) = (
        f64::from(values[1].min(values[3])),
        f64::from(values[1].max(values[3])),
    );
    if right - left <= 0.0 || top - bottom <= 0.0 {
        return None;
    }
    Some((degrees, [left, bottom, right, top]))
}

pub(crate) fn recorded_vertical_alignment(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> i64 {
    embed_metadata(doc, annotation)
        .and_then(|metadata| metadata.get_opt(b"VerticalAlignment"))
        .and_then(|object| object.as_i64().ok())
        .filter(|value| (0..=2).contains(value))
        .unwrap_or(0)
}

/// Turn a page-space box about its centre into the footprint a form /Matrix
/// would place (points in, micro out).
pub(crate) fn transform_rect(rect: Rect, matrix: Matrix) -> Rect {
    // Matrix::apply works in the same units as its translation: scale e/f to
    // micro points and keep the corners in micro points too.
    let micro = Matrix::new(
        matrix.a,
        matrix.b,
        matrix.c,
        matrix.d,
        matrix.e * 1_000_000.0,
        matrix.f * 1_000_000.0,
    );
    let corners = [
        Point::new(rect.left, rect.bottom),
        Point::new(rect.left, rect.top),
        Point::new(rect.right, rect.bottom),
        Point::new(rect.right, rect.top),
    ];
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for point in corners {
        let (x, y) = micro.apply(point);
        left = left.min(x);
        bottom = bottom.min(y);
        right = right.max(x);
        top = top.max(y);
    }
    Rect::new(
        left.round() as i64,
        bottom.round() as i64,
        right.round() as i64,
        top.round() as i64,
    )
}

/// TurnAbout: T(centre) * R(degrees) * T(-centre), with near-quarter turns
/// snapped so the written numbers carry no noise (cpdf_annot_rotation.cpp:29-46).
pub(crate) fn turn_about(center: (f64, f64), degrees: f64) -> Matrix {
    let theta = degrees.to_radians();
    let snap = |value: f64| {
        if value.abs() < 1e-6 {
            0.0
        } else if (value - 1.0).abs() < 1e-6 {
            1.0
        } else if (value + 1.0).abs() < 1e-6 {
            -1.0
        } else {
            value
        }
    };
    let cos = snap(theta.cos());
    let sin = snap(theta.sin());
    Matrix::new(
        cos,
        sin,
        -sin,
        cos,
        center.0 * (1.0 - cos) + center.1 * sin,
        center.1 * (1.0 - cos) - center.0 * sin,
    )
}

pub(crate) fn generated_free_text_appearance<F: GeneratedFontSource + ?Sized>(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    fonts: &F,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    let acroform = doc
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", doc).ok())
        .and_then(|object| object.as_dict().ok());
    let contents = annotation
        .get_deref(b"Contents", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let da_text = free_text_default_appearance(doc, annotation, acroform);
    let da = parse_default_appearance(&da_text)?;
    let font = free_text_font(doc, &da.font, fonts, acroform, search);
    let colour = da.colour.clone().unwrap_or_else(|| vec![0.0, 0.0, 0.0]);

    // FreeText takes its border from /BS alone (GetBorderStyleInfo); /Border
    // is not consulted, and Beveled/Inset double the width.
    let style = free_text_border_style(doc, annotation);
    let width = style.width;
    let callout = free_text_callout(doc, annotation);
    // A recorded turn replaces /Rect with the unrotated box and turns the
    // appearance about its centre (GetShapeRotationInfo).  Callouts keep
    // their envelope in page space.
    let rotation = recorded_rotation(doc, annotation);
    // A rich /RC body uses /Rect minus /RD for its shape (the reference's
    // GetShapeRotationInfo even when the annotation is upright).  The legacy
    // /Contents path was measured against /Rect and keeps it.
    let base_rect = if callout.is_some() || annotation.get(b"RC").is_ok() {
        free_text_rd_rect(doc, annotation, rect)
    } else {
        rect
    };
    let shape_rect = rotation
        .map(|(_, [left, bottom, right, top])| {
            Rect::new(
                to_micro(left),
                to_micro(bottom),
                to_micro(right),
                to_micro(top),
            )
        })
        .unwrap_or(base_rect);
    let (box_left, box_bottom, box_right, box_top) = rotation
        .map(|(_, [left, bottom, right, top])| (left, bottom, right, top))
        .unwrap_or((
            base_rect.left as f64 / 1_000_000.0,
            base_rect.bottom as f64 / 1_000_000.0,
            base_rect.right as f64 / 1_000_000.0,
            base_rect.top as f64 / 1_000_000.0,
        ));
    // A callout bakes the turn inline (a q cm around the box and text) and
    // keeps the form upright; every other shape uses it as the form matrix.
    let rotation_matrix = rotation.map(|(degrees, [left, bottom, right, top])| {
        turn_about(((left + right) / 2.0, (bottom + top) / 2.0), degrees)
    });
    let callout_matrix = if callout.is_some() {
        rotation_matrix
    } else {
        None
    };
    let form_matrix = if callout.is_some() {
        Matrix::IDENTITY
    } else {
        rotation_matrix.unwrap_or(Matrix::IDENTITY)
    };
    let footprint = match callout_matrix {
        Some(matrix) => transform_rect(shape_rect, matrix),
        None => shape_rect,
    };
    let inset = 2.0 * width.max(0.0);
    let (plate_left, plate_bottom, plate_right, plate_top) =
        if box_right - box_left > 2.0 * inset && box_top - box_bottom > 2.0 * inset {
            (
                box_left + inset,
                box_bottom + inset,
                box_right - inset,
                box_top - inset,
            )
        } else {
            let half_width = ((box_right - box_left) - 2.0 * inset).max(0.0) / 2.0;
            let half_height = ((box_top - box_bottom) - 2.0 * inset).max(0.0) / 2.0;
            let cx = (box_left + box_right) / 2.0;
            let cy = (box_bottom + box_top) / 2.0;
            (
                cx - half_width,
                cy - half_height,
                cx + half_width,
                cy + half_height,
            )
        };

    let align = annotation.get(b"Q").and_then(Object::as_i64).unwrap_or(0);
    let mut maps = generated_appearance_maps(annotation, BlendMode::Normal);
    maps.fonts.insert(da.font.clone(), Arc::clone(&font));

    // /DS refines the /DA defaults: size and colour first, then the face
    // request (family, weight, italic).  This is the same cascade the rich
    // path uses; the plain /Contents path takes the character properties and
    // text-align, but not margins/indent/line-height (those need a paragraph
    // and the rich path has one).
    let ds_text = annotation
        .get_deref(b"DS", doc)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string)
        .unwrap_or_default();
    let (ds_style, ds_props) =
        rich_default_style(&ds_text, if da.size > 0.0 { da.size } else { 12.0 });
    let plain_face = ds_style.family.is_some() || ds_style.bold || ds_style.italic;
    let (plain_font, plain_alias) = if plain_face {
        let base = ds_style
            .family
            .clone()
            .unwrap_or_else(|| font.base_name.to_string());
        let name = rich_base_font(&base, ds_style.bold, ds_style.italic);
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => Object::Name(name.into()),
        };
        let face = Arc::new(Font::from_dict_with_search(doc, &dict, search));
        let alias = b"DS0".to_vec();
        maps.fonts.insert(alias.clone(), Arc::clone(&face));
        (face, alias)
    } else {
        (Arc::clone(&font), da.font.clone())
    };
    let plain_size = ds_style.size.unwrap_or(da.size);
    let plain_colour = ds_style.colour.clone().unwrap_or_else(|| colour.clone());
    let plain_align = ds_props.align.unwrap_or(align);
    let mut content = String::from("/GS gs\n");

    let annotation_colour_value = annotation_colour(doc, annotation, b"C");
    if let Some(points) = callout {
        // A callout draws its leader first, then the text box as one
        // fill/stroke rectangle (AppendCalloutEnvelope); the border styles
        // in /BS do not apply to that box.
        let stroke = da.colour.clone().unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
        let ending = annotation
            .get_deref(b"LE", doc)
            .ok()
            .and_then(|object| object.as_name().ok())
            .map(<[u8]>::to_vec);
        emit_free_text_callout(&mut content, points, width, &stroke, ending.as_deref());
        if let Some(matrix) = callout_matrix {
            content.push_str(
                "q
",
            );
            content.push_str(&format!(
                "{} {} {} {} {} {} cm
",
                appearance_number(matrix.a),
                appearance_number(matrix.b),
                appearance_number(matrix.c),
                appearance_number(matrix.d),
                appearance_number(matrix.e),
                appearance_number(matrix.f)
            ));
        }
        let half = width / 2.0;
        let stroked = da.colour.is_some() && width > 0.0;
        if let Some(background) = &annotation_colour_value {
            content.push_str(&appearance_colour_string(background, true));
        }
        if stroked {
            content.push_str(&appearance_colour_string(&stroke, false));
            content.push_str(&appearance_number(width));
            content.push_str(" w\n");
        }
        let operator = match (annotation_colour_value.is_some(), stroked) {
            (true, true) => Some("B"),
            (true, false) => Some("f"),
            (false, true) => Some("S"),
            (false, false) => None,
        };
        if let Some(operator) = operator {
            write_point(&mut content, (box_left + half, box_bottom + half));
            content.push_str(&format!(
                " {} {} re {operator}\n",
                appearance_number((box_right - box_left) - width),
                appearance_number((box_top - box_bottom) - width)
            ));
        }
    } else {
        if let Some(background) = &annotation_colour_value {
            content.push_str("q\n");
            content.push_str(&appearance_colour_string(background, true));
            let half = width / 2.0;
            write_point(&mut content, (box_left + half, box_bottom + half));
            content.push_str(&format!(
                " {} {} re f\nQ\n",
                appearance_number((box_right - box_left) - width),
                appearance_number((box_top - box_bottom) - width)
            ));
        }
        // The border takes the /DA text colour, and only when /DA names one: a
        // /DA without colour operators is transparent, so its box has no ring
        // (measured: /DA "/Helv 9 Tf" boxes are borderless while "0 0 0 rg" ones
        // carry a black ring).
        if let Some(border) = &da.colour {
            emit_free_text_border(
                &mut content,
                &style,
                border,
                box_left,
                box_bottom,
                box_right,
                box_top,
            );
        }
    }

    let vertical_alignment = recorded_vertical_alignment(doc, annotation);
    let mut body_size = ds_style.size.unwrap_or(da.size);
    let parse_size = if body_size > 0.0 { body_size } else { 12.0 };
    if let Some(styled) = free_text_styled_document(doc, annotation, parse_size) {
        if body_size <= 0.0 {
            body_size = auto_rich_size(
                &styled,
                (plate_right - plate_left).max(0.0),
                (plate_top - plate_bottom).max(0.0),
                align,
                &font,
                doc,
                search,
            );
        }
        emit_styled_free_text(
            &mut content,
            &styled,
            &da,
            &font,
            body_size,
            vertical_alignment,
            plate_left,
            plate_bottom,
            plate_right,
            plate_top,
            align,
            doc,
            search,
            &mut maps.fonts,
        );
    } else {
        let plate_width = (plate_right - plate_left).max(0.0);
        let plate_height = (plate_top - plate_bottom).max(0.0);
        let text =
            free_text_rich_text(doc, annotation).unwrap_or_else(|| collapse_free_text(&contents));
        let lines = if text.is_empty() {
            vec![""]
        } else {
            text.lines().collect::<Vec<_>>()
        };
        // /DS paragraph properties apply to the plain text too.  FromPlainText
        // makes one paragraph per line, so text-indent applies to every line and
        // adjacent margins collapse to the larger one.
        let margin_left = ds_props.margin_left.max(0.0);
        let margin_right = ds_props.margin_right.max(0.0);
        let indent = ds_props.text_indent;
        let inner_width = (plate_width - margin_left - margin_right).max(0.0);
        let paragraph_gap = ds_props.margin_bottom.max(ds_props.margin_top);
        // /DA size 0 searches CPVT's ladder, largest first, for the size whose
        // block fits the plate (cpdf_richtextlayout.cpp:42-44,695-705).
        let mut size = plain_size;
        if size <= 0.0 {
            const AUTO_SIZE_STEPS: [f64; 25] = [
                144.0, 130.0, 120.0, 110.0, 100.0, 90.0, 80.0, 70.0, 60.0, 55.0, 50.0, 45.0, 40.0,
                35.0, 30.0, 25.0, 20.0, 18.0, 14.0, 12.0, 10.0, 9.0, 8.0, 6.0, 4.0,
            ];
            for candidate in AUTO_SIZE_STEPS {
                size = candidate;
                let natural = (plain_font.ascent - plain_font.descent + 0.2) * candidate;
                let line_height = ds_props
                    .line_height
                    .filter(|height| *height > 0.0)
                    .unwrap_or(natural);
                let widest = lines
                    .iter()
                    .map(|line| free_text_line_width(line, &plain_font, candidate))
                    .fold(0.0, f64::max);
                let count = lines.len() as f64;
                let height = ds_props.margin_top
                    + count * line_height
                    + (count - 1.0).max(0.0) * paragraph_gap
                    + ds_props.margin_bottom;
                if height <= plate_height + 0.01 && widest <= (inner_width - indent).max(0.0) + 0.01
                {
                    break;
                }
            }
        }
        let ascent = plain_font.ascent * size;
        let descent = -plain_font.descent * size;
        let natural_box = ascent + descent + 0.2 * size;
        let line_box = ds_props
            .line_height
            .filter(|height| *height > 0.0)
            .unwrap_or(natural_box);
        // A plain box centres its block on the plate (measured on 100- and
        // 300-point boxes; the source's GetVerticalAlign default of kTop is not
        // what the reference build paints).
        let count = lines.len() as f64;
        let block_height = ds_props.margin_top
            + count * line_box
            + (count - 1.0).max(0.0) * paragraph_gap
            + ds_props.margin_bottom;
        let top_offset = ((plate_height - block_height) / 2.0).max(0.0);
        content.push_str("/Tx BMC\nq\n");
        write_point(&mut content, (plate_left, plate_bottom));
        content.push_str(&format!(
            " {} {} re W n\nBT\n/",
            appearance_number(plate_width),
            appearance_number(plate_top - plate_bottom)
        ));
        content.push_str(&String::from_utf8_lossy(&plain_alias));
        content.push(' ');
        content.push_str(&appearance_number(size));
        content.push_str(" Tf\n");
        content.push_str(&appearance_colour_string(&plain_colour, true));
        for (index, line) in lines.iter().enumerate() {
            let line_width = free_text_line_width(line, &plain_font, size);
            let avail = (inner_width - indent).max(0.0);
            let slack = (avail - line_width).max(0.0);
            let x = plate_left
                + margin_left
                + indent
                + match plain_align {
                    1 => slack / 2.0,
                    2 => slack,
                    _ => 0.0,
                };
            let baseline = plate_top
                - top_offset
                - ds_props.margin_top
                - index as f64 * (line_box + paragraph_gap)
                - ascent;
            // Absolute placement: Td accumulates, so a second line would drift.
            content.push_str("1 0 0 1 ");
            write_point(&mut content, (x, baseline));
            content.push_str(" Tm ");
            push_show_text(&mut content, line, &plain_font);
        }
        content.push_str("ET\nQ\nEMC\n");
    }
    if callout_matrix.is_some() {
        content.push_str("Q\n");
    }
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: form_matrix,
            bbox: Some(shape_rect),
            group: None,
            resources: Arc::new(maps),
            own_resources: true,
            page_fallback: false,
        },
        footprint,
    ))
}

/// One text-markup quad, in PDF's QuadPoints order: upper-start, upper-end,
/// lower-start, lower-end (ISO 32000-1 Table 179).
#[derive(Clone, Copy)]
pub(crate) struct MarkupQuad {
    pub(crate) upper_start: (f64, f64),
    pub(crate) upper_end: (f64, f64),
    pub(crate) lower_start: (f64, f64),
    pub(crate) lower_end: (f64, f64),
}

pub(crate) const MARKUP_QUAD_TOLERANCE: f64 = 1e-4;

pub(crate) fn markup_unit(value: (f64, f64)) -> (f64, f64) {
    let length = value.0.hypot(value.1);
    if length <= 0.0 {
        (1.0, 0.0)
    } else {
        (value.0 / length, value.1 / length)
    }
}

pub(crate) fn markup_length(value: (f64, f64)) -> f64 {
    value.0.hypot(value.1)
}

pub(crate) fn markup_sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 - b.0, a.1 - b.1)
}

pub(crate) fn markup_dot(a: (f64, f64), b: (f64, f64)) -> f64 {
    a.0 * b.0 + a.1 * b.1
}

pub(crate) fn markup_cross(a: (f64, f64), b: (f64, f64)) -> f64 {
    a.0 * b.1 - a.1 * b.0
}

/// `ReadMarkupQuad` (cpdf_appearancegenerator_markup.cpp:85-134): a quad is
/// usable as an oriented frame only when both edges have length, the two
/// horizontal edges point the same way, the two vertical edges do too, and the
/// two corner areas agree in sign and are not degenerate.
pub(crate) fn read_markup_quad(values: &[f64], index: usize) -> Option<MarkupQuad> {
    let offset = index * 8;
    let value = |slot: usize| values.get(offset + slot).copied();
    let quad = MarkupQuad {
        upper_start: (value(0)?, value(1)?),
        upper_end: (value(2)?, value(3)?),
        lower_start: (value(4)?, value(5)?),
        lower_end: (value(6)?, value(7)?),
    };
    let points = [
        quad.upper_start,
        quad.upper_end,
        quad.lower_start,
        quad.lower_end,
    ];
    if points
        .iter()
        .any(|point| !point.0.is_finite() || !point.1.is_finite())
    {
        return None;
    }
    let upper_edge = markup_sub(quad.upper_end, quad.upper_start);
    let lower_edge = markup_sub(quad.lower_end, quad.lower_start);
    let start_edge = markup_sub(quad.lower_start, quad.upper_start);
    let end_edge = markup_sub(quad.lower_end, quad.upper_end);
    let upper_length = markup_length(upper_edge);
    let lower_length = markup_length(lower_edge);
    let start_length = markup_length(start_edge);
    let end_length = markup_length(end_edge);
    if upper_length <= MARKUP_QUAD_TOLERANCE
        || lower_length <= MARKUP_QUAD_TOLERANCE
        || start_length <= MARKUP_QUAD_TOLERANCE
        || end_length <= MARKUP_QUAD_TOLERANCE
    {
        return None;
    }
    if markup_dot(upper_edge, lower_edge) <= 0.0 || markup_dot(start_edge, end_edge) <= 0.0 {
        return None;
    }
    let start_area = markup_cross(upper_edge, start_edge);
    let end_area = markup_cross(lower_edge, end_edge);
    if start_area.is_sign_negative() != end_area.is_sign_negative()
        || start_area.abs() <= MARKUP_QUAD_TOLERANCE * upper_length * start_length
        || end_area.abs() <= MARKUP_QUAD_TOLERANCE * lower_length * end_length
    {
        return None;
    }
    Some(quad)
}

/// `IsAxisAlignedZigZag` (:136-150): the edges are horizontal and the ends
/// vertical within the quad's own scale, so the axis-aligned rectangle path
/// draws the same shape with cheaper numbers.
pub(crate) fn is_axis_aligned_zig_zag(quad: &MarkupQuad) -> bool {
    let scale = 1.0_f64
        .max(markup_length(markup_sub(quad.upper_end, quad.upper_start)))
        .max(markup_length(markup_sub(quad.lower_end, quad.lower_start)))
        .max(markup_length(markup_sub(
            quad.lower_start,
            quad.upper_start,
        )))
        .max(markup_length(markup_sub(quad.lower_end, quad.upper_end)));
    let tolerance = MARKUP_QUAD_TOLERANCE * scale;
    (quad.upper_start.1 - quad.upper_end.1).abs() <= tolerance
        && (quad.lower_start.1 - quad.lower_end.1).abs() <= tolerance
        && (quad.upper_start.0 - quad.lower_start.0).abs() <= tolerance
        && (quad.upper_end.0 - quad.lower_end.0).abs() <= tolerance
}

/// The box around a quad's four points (`RectFromQuadPoints`,
/// cpdf_annot.cpp:470-499): producer order agnostic, in rectangle order.
pub(crate) fn markup_quad_rect(quad: &MarkupQuad) -> (f64, f64, f64, f64) {
    let xs = [
        quad.upper_start.0,
        quad.upper_end.0,
        quad.lower_start.0,
        quad.lower_end.0,
    ];
    let ys = [
        quad.upper_start.1,
        quad.upper_end.1,
        quad.lower_start.1,
        quad.lower_end.1,
    ];
    (
        xs.into_iter().fold(f64::INFINITY, f64::min),
        ys.into_iter().fold(f64::INFINITY, f64::min),
        xs.into_iter().fold(f64::NEG_INFINITY, f64::max),
        ys.into_iter().fold(f64::NEG_INFINITY, f64::max),
    )
}

/// `LowerToUpperUnit` (:46-50): the direction from the lower edge to the
/// upper one, averaged over both ends.
pub(crate) fn lower_to_upper_unit(quad: &MarkupQuad) -> (f64, f64) {
    markup_unit((
        (quad.upper_start.0 - quad.lower_start.0) + (quad.upper_end.0 - quad.lower_end.0),
        (quad.upper_start.1 - quad.lower_start.1) + (quad.upper_end.1 - quad.lower_end.1),
    ))
}

pub(crate) fn write_point(content: &mut String, point: (f64, f64)) {
    content.push_str(&appearance_number(point.0));
    content.push(' ');
    content.push_str(&appearance_number(point.1));
}

/// `EmitOrientedSquiggle` (:52-77): a zigzag of `delta` amplitude along the
/// quad's lower edge, starting on the upper side.
pub(crate) fn emit_oriented_squiggle(content: &mut String, quad: &MarkupQuad, delta: f64) {
    let lower_edge = markup_sub(quad.lower_end, quad.lower_start);
    let length = markup_length(lower_edge);
    let along = markup_unit(lower_edge);
    let toward_upper = lower_to_upper_unit(quad);
    write_point(
        content,
        (
            quad.lower_start.0 + delta * toward_upper.0,
            quad.lower_start.1 + delta * toward_upper.1,
        ),
    );
    content.push_str(" m ");
    let mut distance = delta;
    let mut is_upwards = false;
    while distance < length {
        let mut point = (
            quad.lower_start.0 + distance * along.0,
            quad.lower_start.1 + distance * along.1,
        );
        if is_upwards {
            point.0 += delta * toward_upper.0;
            point.1 += delta * toward_upper.1;
        }
        write_point(content, point);
        content.push_str(" l ");
        distance += delta;
        is_upwards = !is_upwards;
    }
    let remainder = length - (distance - delta);
    let height = if is_upwards {
        remainder
    } else {
        delta - remainder
    };
    write_point(
        content,
        (
            quad.lower_end.0 + height * toward_upper.0,
            quad.lower_end.1 + height * toward_upper.1,
        ),
    );
    content.push_str(" l S\n");
}

/// pdfium's generated appearances for the text markup annotations
/// (cpdf_appearancegenerator_markup.cpp GenerateHighlightAP, GenerateUnderlineAP,
/// GenerateSquigglyAP and GenerateStrikeOutAP).  Each quad is drawn as an
/// oriented frame when its data is consistent, and as its bounding rectangle
/// otherwise.  The form's /BBox is the union of every quad's rectangle
/// (BuildAPStreamDict, cpdf_appearancegenerator_common.cpp:94-113).
pub(crate) fn generated_markup_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let subtype = annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok())?;
    let highlight = subtype == b"Highlight";
    let default_colour = if highlight {
        vec![1.0, 1.0, 0.0]
    } else {
        vec![0.0, 0.0, 0.0]
    };
    let colour = annotation_colour(doc, annotation, b"C").unwrap_or(default_colour);
    let default_blend = if highlight {
        BlendMode::Multiply
    } else {
        BlendMode::Normal
    };
    let (mut content, resources) = generated_appearance_state(annotation, default_blend);
    let values = annotation
        .get_deref(b"QuadPoints", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|value| {
                    doc.dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .map(f64::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let count = values.len() / 8;
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let quad_at = |index: usize| {
        let offset = index * 8;
        let value = |slot: usize| values.get(offset + slot).copied().unwrap_or(0.0);
        MarkupQuad {
            upper_start: (value(0), value(1)),
            upper_end: (value(2), value(3)),
            lower_start: (value(4), value(5)),
            lower_end: (value(6), value(7)),
        }
    };
    if highlight {
        content.push_str(&appearance_colour_string(&colour, true));
        for index in 0..count {
            let raw = quad_at(index);
            let quad = read_markup_quad(&values, index);
            let (left, bottom, right, top) = markup_quad_rect(&raw);
            bounds = Some(match bounds {
                None => (left, bottom, right, top),
                Some((l, b, r, t)) => (l.min(left), b.min(bottom), r.max(right), t.max(top)),
            });
            match quad {
                Some(quad) if !is_axis_aligned_zig_zag(&quad) => {
                    write_point(&mut content, quad.upper_start);
                    content.push_str(" m ");
                    write_point(&mut content, quad.upper_end);
                    content.push_str(" l ");
                    write_point(&mut content, quad.lower_end);
                    content.push_str(" l ");
                    write_point(&mut content, quad.lower_start);
                    content.push_str(" l h f\n");
                }
                _ => {
                    write_point(&mut content, (left, top));
                    content.push_str(" m ");
                    write_point(&mut content, (right, top));
                    content.push_str(" l ");
                    write_point(&mut content, (right, bottom));
                    content.push_str(" l ");
                    write_point(&mut content, (left, bottom));
                    content.push_str(" l h f\n");
                }
            }
        }
    } else {
        content.push_str(&appearance_colour_string(&colour, false));
        const LINE_WIDTH: f64 = 1.0;
        for index in 0..count {
            let raw = quad_at(index);
            let quad = read_markup_quad(&values, index);
            let (left, bottom, right, top) = markup_quad_rect(&raw);
            bounds = Some(match bounds {
                None => (left, bottom, right, top),
                Some((l, b, r, t)) => (l.min(left), b.min(bottom), r.max(right), t.max(top)),
            });
            let oriented = quad.filter(|quad| !is_axis_aligned_zig_zag(quad));
            match subtype {
                b"Underline" => {
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => {
                            let inset = lower_to_upper_unit(&quad);
                            write_point(
                                &mut content,
                                (
                                    quad.lower_start.0 + LINE_WIDTH * inset.0,
                                    quad.lower_start.1 + LINE_WIDTH * inset.1,
                                ),
                            );
                            content.push_str(" m ");
                            write_point(
                                &mut content,
                                (
                                    quad.lower_end.0 + LINE_WIDTH * inset.0,
                                    quad.lower_end.1 + LINE_WIDTH * inset.1,
                                ),
                            );
                            content.push_str(" l S\n");
                        }
                        None => {
                            write_point(&mut content, (left, bottom + LINE_WIDTH));
                            content.push_str(" m ");
                            write_point(&mut content, (right, bottom + LINE_WIDTH));
                            content.push_str(" l S\n");
                        }
                    }
                }
                b"Squiggly" => {
                    const DELTA: f64 = 2.0;
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => emit_oriented_squiggle(&mut content, &quad, DELTA),
                        None => {
                            let zigzag_top = bottom + DELTA;
                            write_point(&mut content, (left, bottom));
                            content.push_str(" m ");
                            let mut x = left + DELTA;
                            let mut upwards = false;
                            while x < right {
                                write_point(
                                    &mut content,
                                    (x, if upwards { zigzag_top } else { bottom }),
                                );
                                content.push_str(" l ");
                                x += DELTA;
                                upwards = !upwards;
                            }
                            let remainder = right - (x - DELTA);
                            if upwards {
                                write_point(&mut content, (right, bottom + remainder));
                            } else {
                                write_point(&mut content, (right, zigzag_top - remainder));
                            }
                            content.push_str(" l S\n");
                        }
                    }
                }
                _ => {
                    // StrikeOut: the line between the two edges' midpoints.
                    content.push_str(&appearance_number(LINE_WIDTH));
                    content.push_str(" w ");
                    match oriented {
                        Some(quad) => {
                            write_point(
                                &mut content,
                                (
                                    (quad.upper_start.0 + quad.lower_start.0) / 2.0,
                                    (quad.upper_start.1 + quad.lower_start.1) / 2.0,
                                ),
                            );
                            content.push_str(" m ");
                            write_point(
                                &mut content,
                                (
                                    (quad.upper_end.0 + quad.lower_end.0) / 2.0,
                                    (quad.upper_end.1 + quad.lower_end.1) / 2.0,
                                ),
                            );
                            content.push_str(" l S\n");
                        }
                        None => {
                            let middle = (top + bottom) / 2.0;
                            write_point(&mut content, (left, middle));
                            content.push_str(" m ");
                            write_point(&mut content, (right, middle));
                            content.push_str(" l S\n");
                        }
                    }
                }
            }
        }
    }
    let bbox = match bounds {
        Some((left, bottom, right, top)) if right > left && top > bottom => Rect::new(
            to_micro(left),
            to_micro(bottom),
            to_micro(right),
            to_micro(top),
        ),
        _ => rect,
    };
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(bbox),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        bbox,
    ))
}

/// The `/GS` ExtGState and operator prefix pdfium writes at the head of every
/// generated appearance (cpdf_appearancegenerator_common.cpp:569-586): constant
/// alpha /CA for both fill and stroke, and the annotation's /BM.
/// Marking-stage appearance for a /Redact annotation: a border-only outline
/// in /C (default red), deflated by half the border width, per quad bbox or
/// the annotation /Rect (cpdf_appearancegenerator_redaction.cpp
/// GenerateRedactAP).  The opaque /IC fill belongs to the applied overlay,
/// which is editing, not the mark.
pub(crate) fn generated_redact_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Option<(FormData, Rect)> {
    let colour = annotation_colour(doc, annotation, b"C").unwrap_or_else(|| vec![1.0, 0.0, 0.0]);
    let (mut content, resources) = generated_appearance_state(annotation, BlendMode::Normal);
    content.push_str(&appearance_colour_string(&colour, false));
    let width = annotation_border_width(doc, annotation);
    let mut regions = Vec::new();
    if let Ok(array) = annotation
        .get_deref(b"QuadPoints", doc)
        .and_then(|object| object.as_array())
    {
        let values = array
            .iter()
            .filter_map(|value| {
                doc.dereference(value)
                    .ok()
                    .and_then(|(_, value)| value.as_float().ok())
            })
            .map(f64::from)
            .collect::<Vec<_>>();
        let count = values.len() / 8;
        for index in 0..count {
            let offset = index * 8;
            let value = |slot: usize| values.get(offset + slot).copied().unwrap_or(0.0);
            let raw = MarkupQuad {
                upper_start: (value(0), value(1)),
                upper_end: (value(2), value(3)),
                lower_start: (value(4), value(5)),
                lower_end: (value(6), value(7)),
            };
            regions.push(markup_quad_rect(&raw));
        }
    }
    if regions.is_empty() {
        regions.push((
            rect.left as f64 / 1_000_000.0,
            rect.bottom as f64 / 1_000_000.0,
            rect.right as f64 / 1_000_000.0,
            rect.top as f64 / 1_000_000.0,
        ));
    }
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    for region in &regions {
        bounds = Some(match bounds {
            None => *region,
            Some((l, b, r, t)) => (
                l.min(region.0),
                b.min(region.1),
                r.max(region.2),
                t.max(region.3),
            ),
        });
    }
    if width > 0.0 {
        content.push_str(&appearance_number(width));
        content.push_str(" w ");
        content.push_str(&annotation_dash_string(doc, annotation));
        for (left, bottom, right, top) in &regions {
            let (l, b) = (left + width / 2.0, bottom + width / 2.0);
            let (w, h) = (right - left - width, top - bottom - width);
            if w <= 0.0 || h <= 0.0 {
                continue;
            }
            content.push_str(&appearance_number(l));
            content.push(' ');
            content.push_str(&appearance_number(b));
            content.push(' ');
            content.push_str(&appearance_number(w));
            content.push(' ');
            content.push_str(&appearance_number(h));
            content.push_str(" re S\n");
        }
    }
    let bbox = match bounds {
        Some((left, bottom, right, top)) if right > left && top > bottom => Rect::new(
            to_micro(left),
            to_micro(bottom),
            to_micro(right),
            to_micro(top),
        ),
        _ => rect,
    };
    Some((
        FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(bbox),
            group: None,
            resources,
            own_resources: true,
            page_fallback: false,
        },
        bbox,
    ))
}

pub(crate) fn generated_appearance_state(
    annotation: &torcular_syntax::Dictionary,
    default_blend: BlendMode,
) -> (String, Arc<ResourceMaps>) {
    (
        "/GS gs ".to_string(),
        Arc::new(generated_appearance_maps(annotation, default_blend)),
    )
}

/// The resource maps behind the "\/GS gs" prefix, owned so a caller can add
/// the fonts a generated appearance names.
pub(crate) fn generated_appearance_maps(
    annotation: &torcular_syntax::Dictionary,
    default_blend: BlendMode,
) -> ResourceMaps {
    let opacity = annotation
        .get_opt(b"CA")
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0) as f32;
    let blend = annotation
        .get_opt(b"BM")
        .and_then(|object| object.as_name().ok())
        .map(BlendMode::from_pdf_name)
        .unwrap_or(default_blend);
    let mut extgstates = ExtGStateMap::default();
    extgstates.insert(
        b"GS".to_vec(),
        ExtGState {
            fill_alpha: Some(opacity),
            stroke_alpha: Some(opacity),
            blend: Some(blend),
            soft_mask_specified: false,
            soft_mask: None,
            soft_mask_luminosity: true,
            soft_mask_transfer: None,
            soft_mask_backdrop: None,
            line_width: None,
            line_cap: None,
            line_join: None,
            miter_limit: None,
            dash: None,
            font: None,
            render_intent: None,
            black_point: None,
        },
    );
    ResourceMaps {
        extgstates: Arc::new(extgstates),
        ..ResourceMaps::default()
    }
}

pub(crate) fn has_normal_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
) -> bool {
    annotation
        .get_deref(b"AP", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
        .and_then(|appearance| appearance.get_deref(b"N", doc).ok())
        .is_some()
}

pub(crate) fn stored_annotation_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    let appearance = annotation
        .get_deref(b"AP", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())?;
    let normal = appearance.get_deref(b"N", doc).ok()?;
    let stream = match normal {
        Object::Dictionary(states) => match appearance_state(doc, annotation) {
            // A named state that is absent from /N has no appearance.  Do not
            // borrow another state's stream: a widget with /AS /Off and only
            // a /Yes stream would otherwise paint the checked mark while it
            // is off (check_box_no_color.pdf).
            Some(state) => states
                .get(&state)
                .ok()
                .and_then(|value| dereference_stream(doc, value)),
            // No state at all: keep the historical Off/first fallback.
            None => states
                .get_opt(b"Off")
                .and_then(|value| dereference_stream(doc, value))
                .or_else(|| {
                    states
                        .iter()
                        .find_map(|(_, value)| dereference_stream(doc, value))
                }),
        },
        _ => dereference_stream(doc, normal),
    }?;
    let mut cache = ResourceCache::default();
    let form = form_data(doc, stream, 0, search, false, &mut cache)?;
    let bbox = stream
        .dict
        .get_deref(b"BBox", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|value| {
                    doc.dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                Rect::new(
                    to_micro(f64::from(values[0])),
                    to_micro(f64::from(values[1])),
                    to_micro(f64::from(values[2])),
                    to_micro(f64::from(values[3])),
                )
            })
        })?;
    Some((form, bbox))
}

/// The reader's regenerated appearance for `/NeedAppearances true`: a simple
/// single-line text field drawn from `/V` and the field/default `/DA`.
pub(crate) fn generated_annotation_appearance_default(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    acroform: Option<&torcular_syntax::Dictionary>,
) -> Option<(FormData, Rect)> {
    let search = crate::substitute::FontSearch::default();
    generated_annotation_appearance(doc, annotation, rect, acroform, &search)
}

pub(crate) fn generated_annotation_appearance(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    acroform: Option<&torcular_syntax::Dictionary>,
    search: &crate::substitute::FontSearch,
) -> Option<(FormData, Rect)> {
    generated_annotation_appearance_with(doc, annotation, rect, acroform, search, None, None)
        .map(|generated| (generated.form, generated.bbox))
}

/// A generated widget appearance plus the `/DA` font resource name its
/// content draws with, so a writer can reference the same object.
pub(crate) struct GeneratedAppearance {
    pub(crate) form: FormData,
    pub(crate) bbox: Rect,
    pub(crate) font_name: Vec<u8>,
}

/// The body of [`generated_annotation_appearance`], with optional overrides
/// used when a writer regenerates a field appearance from a new value: the
/// value replaces the inherited `/V` and the font replaces the one resolved
/// from `/DR`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generated_annotation_appearance_with(
    doc: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    acroform: Option<&torcular_syntax::Dictionary>,
    search: &crate::substitute::FontSearch,
    value_override: Option<&str>,
    font_override: Option<&Font>,
) -> Option<GeneratedAppearance> {
    // A widget inherits /FT, /Ff, /V, /DA, /MK and /BS from its field
    // through the /Parent chain (ISO 32000-1 12.7.3.1).
    let mut current = Some(annotation);
    let (mut field_type, mut flags, mut value, mut da, mut mk, mut rv) = (
        None,
        0i64,
        value_override.map(str::to_string),
        None,
        None,
        None,
    );
    let mut depth = 0;
    while let Some(dict) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        if field_type.is_none() {
            field_type = dict.get_opt(b"FT").and_then(|object| object.as_name().ok());
        }
        if flags == 0 {
            flags = dict
                .get_opt(b"Ff")
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(0);
        }
        if value.is_none() {
            value = dict
                .get_deref(b"V", doc)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string);
        }
        if rv.is_none() {
            rv = dict
                .get_deref(b"RV", doc)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string);
        }
        if da.is_none() {
            da = dict
                .get_deref(b"DA", doc)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string);
        }
        if mk.is_none() {
            mk = dict
                .get_deref(b"MK", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .cloned();
        }
        current = dict
            .get_opt(b"Parent")
            .and_then(|object| object.as_reference().ok())
            .and_then(|id| doc.get_dictionary(id).ok());
    }
    let field_type = field_type?;
    let is_push = field_type == b"Btn" && flags & 65536 != 0;
    let is_radio = field_type == b"Btn" && flags & 32768 != 0;
    let is_checkbox = field_type == b"Btn" && !is_push && !is_radio;
    let is_combo = field_type == b"Ch" && flags & 131072 != 0;
    if field_type != b"Tx" && field_type != b"Btn" && field_type != b"Ch" {
        return None;
    }

    // /MK carries the colours and the caption; /BS the border.
    let mk_colour = |key: &[u8]| -> Option<Vec<f64>> {
        let array = mk
            .as_ref()?
            .get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_array().ok())?;
        let values: Vec<f64> = array
            .iter()
            .filter_map(|object| {
                doc.dereference(object)
                    .ok()
                    .and_then(|(_, object)| object.as_float().ok())
            })
            .map(f64::from)
            .collect();
        (!values.is_empty()).then_some(values)
    };
    let background = mk_colour(b"BG");
    // A widget with no /MK /BC still gets the viewer's form-theme frame:
    // pdfium draws a 1 pt bevel around an unchecked box or an empty field,
    // which is what makes the component visible at all (check_box_no_color.pdf).
    // Without this we paint nothing for /AS /Off widgets whose /N has no Off
    // stream.  An explicit /MK /BC keeps the plain solid border.
    let theme_frame = mk_colour(b"BC").is_none();
    let border_colour = mk_colour(b"BC").or(Some(vec![0.749, 0.749, 0.749]));
    let caption = mk
        .as_ref()
        .and_then(|dict| dict.get_deref(b"CA", doc).ok())
        .and_then(|object| object.as_str().ok())
        .map(crate::metadata::decode_pdf_string);
    let max_len = annotation
        .get_opt(b"MaxLen")
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(0)
        .max(0) as usize;
    let state = appearance_state(doc, annotation).unwrap_or_else(|| b"Off".to_vec());
    let on = state != b"Off";

    let style = free_text_border_style(doc, annotation);
    let width = style.width;
    let left = rect.left as f64 / 1_000_000.0;
    let bottom = rect.bottom as f64 / 1_000_000.0;
    let right = rect.right as f64 / 1_000_000.0;
    let top = rect.top as f64 / 1_000_000.0;
    if right <= left || top <= bottom {
        return None;
    }

    let mut maps = generated_appearance_maps(annotation, BlendMode::Normal);
    let mut content = String::from("/GS gs\n");

    let da_text = da
        .or_else(|| {
            acroform
                .and_then(|acroform| acroform.get_deref(b"DA", doc).ok())
                .and_then(|object| object.as_str().ok())
                .map(crate::metadata::decode_pdf_string)
        })
        .unwrap_or_else(|| "/Helv 0 Tf 0 0 0 rg".to_string());
    let parsed = parse_default_appearance(&da_text).unwrap_or(DefaultAppearance {
        font: b"Helv".to_vec(),
        size: 0.0,
        colour: Some(vec![0.0, 0.0, 0.0]),
    });
    let size = if parsed.size > 0.0 { parsed.size } else { 12.0 };
    let text_colour = parsed.colour.clone().unwrap_or_else(|| vec![0.0, 0.0, 0.0]);
    // A styled text field without /AP paints its /RV markup: Acrobat
    // regenerates the appearance from the rich value, and the plain /V would
    // drop every run style.
    if field_type == b"Tx" {
        if let Some(markup) = rv.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            let body_left = left + 2.0 * width;
            let body_bottom = bottom + width;
            let body_width = (right - left) - 4.0 * width;
            let body_height = (top - bottom) - 2.0 * width;
            if body_width > 2.0 && body_height > 2.0 {
                let base_colour = [
                    text_colour.first().copied().unwrap_or(0.0) as f32,
                    text_colour.get(1).copied().unwrap_or(0.0) as f32,
                    text_colour.get(2).copied().unwrap_or(0.0) as f32,
                ];
                let runs = crate::rich_text::parse_rich_text(markup, size as f32, base_colour);
                if !runs.is_empty() {
                    let align = annotation
                        .get(b"Q")
                        .and_then(Object::as_i64)
                        .unwrap_or(0)
                        .clamp(0, 2) as u8;
                    let body_content = crate::rich_text::generate_content(
                        &runs,
                        body_width as f32,
                        body_height as f32,
                        align,
                    );
                    for (name, base) in [
                        ("F1", "Helvetica"),
                        ("F2", "Helvetica-Bold"),
                        ("F3", "Helvetica-Oblique"),
                        ("F4", "Helvetica-BoldOblique"),
                    ] {
                        let dict = dictionary! {
                            "Type" => "Font",
                            "Subtype" => "Type1",
                            "BaseFont" => base,
                            "Encoding" => "WinAnsiEncoding",
                        };
                        maps.fonts.insert(
                            name.as_bytes().to_vec(),
                            Arc::new(Font::from_dict_with_search(doc, &dict, search)),
                        );
                    }
                    content.push_str(&format!(
                        "q 1 0 0 1 {body_left:.3} {body_bottom:.3} cm
"
                    ));
                    content.push_str(&String::from_utf8_lossy(&body_content));
                    content.push_str(
                        "Q
",
                    );
                    return Some(GeneratedAppearance {
                        form: FormData {
                            object_id: None,
                            content: Arc::new(content.into_bytes()),
                            matrix: Matrix::IDENTITY,
                            bbox: Some(rect),
                            group: None,
                            resources: Arc::new(maps),
                            own_resources: true,
                            page_fallback: false,
                        },
                        bbox: rect,
                        font_name: b"F1".to_vec(),
                    });
                }
            }
        }
    }

    // The symbol a widget shows when on, named by /MK /CA
    // (CheckStyleFromCaption, forms.cpp:525-542).
    let symbol = caption
        .as_deref()
        .and_then(|caption| caption.chars().next());
    let check_style = match symbol {
        Some('4') => Some(CheckStyle::Check),
        Some('8') => Some(CheckStyle::Cross),
        Some('H') => Some(CheckStyle::Star),
        Some('l') => Some(CheckStyle::Circle),
        Some('n') => Some(CheckStyle::Square),
        Some('u') => Some(CheckStyle::Diamond),
        _ => None,
    };
    // A circle radio draws its own round border instead of the box
    // (GenerateRadioButtonFormAP -> BuildRadioCircleStream).
    let radio_circle =
        is_radio && (check_style.is_none() || check_style == Some(CheckStyle::Circle));

    // Background and border (GenerateTextFieldFormAP, forms.cpp:288-303): the
    // background fills the box, a solid border strokes the box inset by half
    // its width, and the other styles reuse the FreeText border drawing.
    if let Some(background) = &background {
        if radio_circle {
            // The circle below paints it.
        } else {
            content.push_str("q\n");
            content.push_str(&appearance_colour_string(background, true));
            write_point(&mut content, (left, bottom));
            content.push_str(&format!(
                " {} {} re f\nQ\n",
                appearance_number(right - left),
                appearance_number(top - bottom)
            ));
        }
    }
    if width > 0.0 && !radio_circle {
        let solid = matches!(style.style, FreeTextBorderStyle::Solid);
        if theme_frame && solid {
            // The theme frame straddles the widget edge (pdfium strokes the
            // widget rect), so shift the drawn band out by half its width.
            let half = width / 2.0;
            emit_widget_theme_bevel(
                &mut content,
                left - half,
                bottom - half,
                right + half,
                top + half,
            );
        } else if let Some(border) = &border_colour {
            if solid {
                let half = width / 2.0;
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(border, false));
                content.push_str(&appearance_number(width));
                content.push_str(" w\n");
                write_point(&mut content, (left + half, bottom + half));
                content.push_str(&format!(
                    " {} {} re s\nQ\n",
                    appearance_number((right - left) - width),
                    appearance_number((top - bottom) - width)
                ));
            } else {
                emit_free_text_border(&mut content, &style, border, left, bottom, right, top);
            }
        }
    }
    // A comb field's cell separators are not part of the appearance stream:
    // pdfium's form-filler overlay draws them on top, as vertical lines at
    // the client rect's cell boundaries in the border colour and width,
    // solid or 3-on/3-off (CPWL_Edit::DrawThisAppearance,
    // fpdfsdk/pwl/cpwl_edit.cpp:149-197; the client rect is the widget rect
    // deflated by the border width, cpwl_wnd.cpp:466-477).  Only the
    // generated path has them, because a stored /AP is drawn as it stands.
    if field_type == b"Tx" && (flags >> 24) & 1 == 1 && max_len > 1 {
        if let Some(border) = &border_colour {
            let dashed = style.style == FreeTextBorderStyle::Dash;
            if dashed || style.style == FreeTextBorderStyle::Solid {
                let client_width = (right - left) - 2.0 * width;
                if client_width > 0.0 {
                    let cell = client_width / max_len as f64;
                    content.push_str("q\n");
                    content.push_str(&appearance_colour_string(border, false));
                    content.push_str(&appearance_number(width));
                    content.push_str(" w\n");
                    if dashed {
                        content.push_str("[3 3] 0 d\n");
                    }
                    for index in 1..max_len {
                        let x = left + width + cell * index as f64;
                        write_point(&mut content, (x, bottom + width));
                        content.push_str(" m\n");
                        write_point(&mut content, (x, top - width));
                        content.push_str(" l\n");
                    }
                    content.push_str("S\nQ\n");
                }
            }
        }
    }

    // The body: the box inside the border (GenerateTextFieldFormAP:286).
    let body_left = left + 2.0 * width;
    let body_right = right - 2.0 * width;
    let body_bottom = bottom + width;
    let body_top = top - width;
    let font = match font_override {
        Some(font) => Arc::new(font.clone()),
        None => free_text_font(
            doc,
            &parsed.font,
            &std::collections::BTreeMap::<Vec<u8>, Font>::new(),
            acroform,
            search,
        ),
    };
    maps.fonts.insert(parsed.font.clone(), Arc::clone(&font));
    let align = annotation.get(b"Q").and_then(Object::as_i64).unwrap_or(0);

    if is_checkbox || is_radio {
        if radio_circle {
            // A radio is a circle: the off state strokes it, the on state adds
            // a filled dot at half the radius (GenerateRadioButtonFormAP).
            let cx = (left + right) / 2.0;
            let cy = (bottom + top) / 2.0;
            let rx = (right - left) / 2.0;
            let ry = (top - bottom) / 2.0;
            if let Some(border) = &border_colour {
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(border, false));
                if width > 0.0 {
                    content.push_str(&appearance_number(width));
                    content.push_str(" w\n");
                }
                write_ellipse(&mut content, cx, cy, rx - width / 2.0, ry - width / 2.0);
                content.push_str("S\nQ\n");
            }
            if on {
                content.push_str("q\n");
                content.push_str(&appearance_colour_string(&text_colour, true));
                write_ellipse(&mut content, cx, cy, (rx - width) * 0.5, (ry - width) * 0.5);
                content.push_str("f*\nQ\n");
            }
        } else if on {
            if let Some(check_style) = check_style {
                let checkbox_body = (left + width, bottom + width, right - width, top - width);
                write_check_symbol(
                    &mut content,
                    check_style,
                    checkbox_body,
                    &text_colour,
                    is_radio,
                );
            }
        }
    } else if field_type == b"Ch" && !is_combo {
        // A list box draws every visible option from the top, the selected
        // ones on the dark blue bar (GenerateListBoxAP, forms.cpp:196-262).
        let options = annotation
            .get_deref(b"Opt", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| {
                        let (_, item) = doc.dereference(item).ok()?;
                        match item {
                            Object::String(bytes, _) => {
                                Some(crate::metadata::decode_pdf_string(bytes))
                            }
                            Object::Array(values) => values
                                .get(1)
                                .and_then(|value| doc.dereference(value).ok())
                                .and_then(|(_, value)| value.as_str().ok())
                                .map(crate::metadata::decode_pdf_string),
                            _ => None,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let selected = annotation
            .get_deref(b"I", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| item.as_i64().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let top_index = annotation
            .get(b"TI")
            .and_then(Object::as_i64)
            .unwrap_or(0)
            .max(0) as usize;
        // /I lists the selected indexes; a field that only carries /V selects
        // the option whose text matches (CPDF_FormField::GetSelectedItems).
        let selected = if selected.is_empty() {
            value
                .as_deref()
                .and_then(|value| {
                    options
                        .iter()
                        .position(|option| option == value)
                        .map(|index| vec![index as i64])
                })
                .unwrap_or_default()
        } else {
            selected
        };
        // Every row is one CPVT line in the same font, so the rows advance by
        // that line's ascent + leading - descent (cpvt_section.cpp:649-651).
        let metrics = CpvtLineMetrics::for_font(&font, size);
        let ascent = metrics.ascent;
        let descent = metrics.descent;
        let line_height = metrics.advance();
        let mut baseline = body_top - ascent;
        for (index, option) in options.iter().enumerate().skip(top_index) {
            if baseline + descent < body_bottom {
                break;
            }
            let is_selected = selected.iter().any(|value| *value == index as i64);
            if is_selected {
                content.push_str(
                    "q
0 0.2 0.443 rg
",
                );
                write_point(&mut content, (body_left, baseline + descent));
                content.push_str(&format!(
                    " {} {} re f
Q
",
                    appearance_number(body_right - body_left),
                    appearance_number(line_height)
                ));
            }
            content.push_str(
                "BT
/",
            );
            content.push_str(&String::from_utf8_lossy(&parsed.font));
            content.push(' ');
            content.push_str(&appearance_number(size));
            content.push_str(
                " Tf
",
            );
            let colour = if is_selected {
                vec![1.0, 1.0, 1.0]
            } else {
                text_colour.clone()
            };
            content.push_str(&appearance_colour_string(&colour, true));
            content.push_str("1 0 0 1 ");
            write_point(&mut content, (body_left + 2.0, baseline));
            content.push_str(" Tm ");
            write_widget_text_show(&mut content, &font, option);
            content.push_str("ET\n");
            baseline -= line_height;
        }
    } else {
        let text = if is_push {
            caption.clone().unwrap_or_default()
        } else {
            value.clone().unwrap_or_default()
        };
        // /Ff bit 12 is MultiLine, bit 13 Password and bit 24 Comb
        // (GenerateTextFieldAP, forms.cpp:98-113).
        let multiline = field_type == b"Tx" && (flags >> 12) & 1 == 1;
        let password = field_type == b"Tx" && (flags >> 13) & 1 == 1;
        let comb = if field_type == b"Tx" && (flags >> 24) & 1 == 1 {
            max_len
        } else {
            0
        };
        let text = collapse_widget_whitespace(&text);
        if !text.is_empty() {
            // A combo's edit window is the client rect up to one unit left
            // of the 13-unit button (CPWL_ComboBox::RepositionChildWnd,
            // fpdfsdk/pwl/cpwl_combo_box.cpp:285-296).
            let plate = if is_combo {
                let edit_right = (right - width - 14.0).max(left + width);
                (left + width, bottom + width, edit_right, top - width)
            } else {
                // A text field without /AP is laid out by the form-filler's
                // edit window, whose plate is the client rect: the widget
                // rect deflated by the border width (CPWL_Wnd::GetClientRect,
                // fpdfsdk/pwl/cpwl_wnd.cpp:466-477), not the appearance
                // body, which is inset by twice the width.
                (left + width, bottom + width, right - width, top - width)
            };
            let align = if is_push { 1 } else { align };
            emit_widget_text(
                &mut content,
                &font,
                &parsed.font,
                size,
                &text_colour,
                &text,
                plate,
                align,
                multiline,
                comb,
                password,
            );
        }
        if is_combo {
            // CPWL_ComboBox gives its button the last 13 units of the client
            // rect (fpdfsdk/pwl/cpwl_combo_box.cpp:185-204); CPWL_CBButton
            // fills it with 220 grey inside a 2-unit beveled black border and
            // centres a 6-unit triangle in it
            // (fpdfsdk/pwl/cpwl_cbbutton.cpp:22-58).  The border is the
            // DrawBorder bevel: an outer black ring, a white band along the
            // left and top and a 50% grey band along the right and bottom
            // (core/fxge/cfx_renderdevice.cpp:1493-1555).
            let button_right = right - width;
            let button_left = button_right - 13.0;
            let button_bottom = bottom + width;
            let button_top = top - width;
            if button_right - left > 16.0 && button_top - button_bottom > 3.0 {
                let (l, b) = (button_left, button_bottom);
                let (r, t) = (button_right, button_top);
                let mut rect = |content: &mut String, l: f64, b: f64, r: f64, t: f64| {
                    write_point(content, (l, b));
                    content.push_str(&format!(
                        " {} {} re\n",
                        appearance_number(r - l),
                        appearance_number(t - b)
                    ));
                };
                content.push_str("q\n");
                content.push_str("0.862745 g\n");
                rect(&mut content, l + 2.0, b + 2.0, r - 2.0, t - 2.0);
                content.push_str(" f\n");
                content.push_str("1 g\n");
                rect(&mut content, l + 1.0, b + 1.0, l + 2.0, t - 1.0);
                content.push_str(" f\n");
                rect(&mut content, l + 2.0, t - 2.0, r - 1.0, t - 1.0);
                content.push_str(" f\n");
                content.push_str("0.5 g\n");
                rect(&mut content, r - 2.0, b + 1.0, r - 1.0, t - 1.0);
                content.push_str(" f\n");
                rect(&mut content, l + 1.0, b + 1.0, r - 2.0, b + 2.0);
                content.push_str(" f\n");
                content.push_str("0 g\n");
                rect(&mut content, l, b, r, t);
                rect(&mut content, l + 1.0, b + 1.0, r - 1.0, t - 1.0);
                content.push_str(" f*\n");
                let centre_x = (l + r) / 2.0;
                let centre_y = (b + t) / 2.0;
                write_point(&mut content, (centre_x - 3.0, centre_y + 1.5));
                content.push_str(" m\n");
                write_point(&mut content, (centre_x + 3.0, centre_y + 1.5));
                content.push_str(" l\n");
                write_point(&mut content, (centre_x, centre_y - 1.5));
                content.push_str(" l f\nQ\n");
            }
        }
    }

    Some(GeneratedAppearance {
        form: FormData {
            object_id: None,
            content: Arc::new(content.into_bytes()),
            matrix: Matrix::IDENTITY,
            bbox: Some(rect),
            group: None,
            resources: Arc::new(maps),
            own_resources: true,
            page_fallback: false,
        },
        bbox: rect,
        font_name: parsed.font.clone(),
    })
}

/// A text field appearance regenerated from a new value, ready to be written
/// as a widget's `/AP /N` form XObject.
#[derive(Clone, Debug, PartialEq)]
pub struct TextFieldAppearance {
    /// The form stream content, in the same page coordinate space as `/BBox`.
    pub content: Vec<u8>,
    /// The form `/BBox` in PDF points (the field `/Rect`).
    pub bbox: [f64; 4],
    /// The `/DA` font resource name the content draws with; the written
    /// stream's `/Resources /Font` must map this name to the same face.
    pub font_name: String,
    /// Characters of the value the supplied face cannot encode.  A non-empty
    /// list means the caller must not write the appearance (the value would
    /// not match the ink).
    pub missing_glyphs: Vec<char>,
}

/// Builds the `/AP /N` content for a text field the way the renderer
/// generates a missing widget appearance: the same CPVT line layout, `/Q`
/// alignment, `/MK` background and `/BS` border (`/NeedAppearances`).
///
/// `font` is the caller's resolved `/DA` face (from `/DR`), so the written
/// stream can reference the same font object.  Returns `None` when the
/// dictionary is not a text field or its `/Rect` is unusable.
pub fn generate_text_field_appearance(
    doc: &Document,
    widget: &torcular_syntax::Dictionary,
    rect: [f64; 4],
    value: &str,
    font: &Font,
    acroform: Option<&torcular_syntax::Dictionary>,
) -> Option<TextFieldAppearance> {
    let micro = Rect::new(
        to_micro(rect[0]),
        to_micro(rect[1]),
        to_micro(rect[2]),
        to_micro(rect[3]),
    );
    let generated = generated_annotation_appearance_with(
        doc,
        widget,
        micro,
        acroform,
        &crate::substitute::FontSearch::default(),
        Some(value),
        Some(font),
    )?;
    // The painted string is the value after whitespace collapsing; a password
    // field paints asterisks, which are covered whenever the face is Latin.
    let mut flags = 0i64;
    let mut current = Some(widget);
    for _ in 0..33 {
        let Some(dict) = current else {
            break;
        };
        if flags == 0 {
            flags = dict
                .get_opt(b"Ff")
                .and_then(|object| object.as_i64().ok())
                .unwrap_or(0);
        }
        current = dict
            .get_opt(b"Parent")
            .and_then(|object| object.as_reference().ok())
            .and_then(|id| doc.get_dictionary(id).ok());
    }
    let password = (flags >> 13) & 1 == 1;
    let painted = if password {
        "*".repeat(value.chars().count())
    } else {
        collapse_widget_whitespace(value)
    };
    // The writer's show-text path writes a literal string for a simple font
    // and the face's codes for a composite one, so a simple font must encode
    // the character as that same ASCII byte (WinAnsi/Standard pass through).
    let missing_glyphs = painted
        .chars()
        .filter(|character| *character != '\n')
        .filter(|character| {
            let encoded = font.encode_text(&character.to_string());
            if font.composite {
                encoded.is_none()
            } else {
                !character.is_ascii() || encoded.as_deref() != Some(&[*character as u8])
            }
        })
        .collect::<Vec<_>>();
    Some(TextFieldAppearance {
        content: generated.form.content.as_ref().clone(),
        bbox: rect,
        font_name: String::from_utf8_lossy(&generated.font_name).into_owned(),
        missing_glyphs,
    })
}

/// The symbol styles a check box or radio button can show
/// (CheckStyleFromCaption, cpdf_appearancegenerator_forms.cpp:523-542).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckStyle {
    Check,
    Cross,
    Star,
    Circle,
    Square,
    Diamond,
}

/// One ellipse through four Bezier quarters (GenerateRadioButtonFormAP).
pub(crate) fn write_ellipse(content: &mut String, cx: f64, cy: f64, rx: f64, ry: f64) {
    const KAPPA: f64 = 0.5523;
    let dx = KAPPA * rx;
    let dy = KAPPA * ry;
    write_point(content, (cx, cy + ry));
    content.push_str(" m\n");
    write_point(content, (cx + dx, cy + ry));
    content.push(' ');
    write_point(content, (cx + rx, cy + dy));
    content.push(' ');
    write_point(content, (cx + rx, cy));
    content.push_str(" c\n");
    write_point(content, (cx + rx, cy - dy));
    content.push(' ');
    write_point(content, (cx + dx, cy - ry));
    content.push(' ');
    write_point(content, (cx, cy - ry));
    content.push_str(" c\n");
    write_point(content, (cx - dx, cy - ry));
    content.push(' ');
    write_point(content, (cx - rx, cy - dy));
    content.push(' ');
    write_point(content, (cx - rx, cy));
    content.push_str(" c\n");
    write_point(content, (cx - rx, cy + dy));
    content.push(' ');
    write_point(content, (cx - dx, cy + ry));
    content.push(' ');
    write_point(content, (cx, cy + ry));
    content.push_str(" c\nh\n");
}

/// CPVT's line metrics for widget text (cpvt_section.cpp:560-660): a line's
/// ascent and descent are the maximum and minimum over the words it holds,
/// and the next line starts (ascent + leading - descent) below the previous
/// baseline.  The leading is zero unless the caller sets one, which the
/// appearance generators never do (CPVT_VariableText::GetLineLeading).
#[derive(Clone, Copy)]
pub(crate) struct CpvtLineMetrics {
    pub(crate) ascent: f64,
    /// Negative, as CPVT keeps it.
    pub(crate) descent: f64,
    pub(crate) leading: f64,
}

impl CpvtLineMetrics {
    /// The metrics of one line set entirely in this font: a word's ascent and
    /// descent are the font's, scaled by the size
    /// (CPVT_VariableText::GetWordAscent, :672-688).  An embedded program is
    /// measured by its own face rather than by the descriptor, which is what
    /// pdfium's ProgramMetrics does (cpdf_annotfontmap.cpp:228-242).
    pub(crate) fn for_font(font: &Font, size: f64) -> Self {
        let (ascent, descent) = font
            .program_metrics()
            .unwrap_or((font.ascent, font.descent));
        Self {
            ascent: ascent * size,
            descent: descent * size,
            leading: 0.0,
        }
    }

    /// The distance from this line's baseline to the next one (:649-651).
    pub(crate) fn advance(&self) -> f64 {
        self.ascent + self.leading - self.descent
    }

    /// The height the block occupies, which is what a single line's vertical
    /// centring compares against the plate (GenerateTextFieldAP:116-121).
    pub(crate) fn block_height(&self, lines: usize) -> f64 {
        self.advance() * lines.max(1) as f64
    }
}

/// Lays a field's text out in a plate the way CPVT_VariableText does for a
/// widget (cpdf_appearancegenerator_forms.cpp:80-129):
///
/// * a single line is centred vertically in the plate;
/// * a multi-line field starts at the top and advances by the line height;
/// * a comb field splits the plate into MaxLen cells and centres one
///   character in each;
/// * a password field shows an asterisk per character;
/// * /Q aligns every line inside the plate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_widget_text(
    content: &mut String,
    font: &Font,
    font_name: &[u8],
    size: f64,
    colour: &[f64],
    text: &str,
    plate: (f64, f64, f64, f64),
    align: i64,
    multi_line: bool,
    comb: usize,
    password: bool,
) {
    let (left, bottom, right, top) = plate;
    let width = (right - left).max(0.0);
    let metrics = CpvtLineMetrics::for_font(font, size);
    let ascent = metrics.ascent;
    let descent = metrics.descent;
    let line_height = metrics.advance();
    // A field's value is Unicode; the font's reverse ToUnicode map turns it
    // into the character codes the code space needs (CPDF_Font's
    // UnicodeToCharCode).  A character the font cannot encode falls back to
    // its scalar value, which is what a simple font's code already is.
    let code_of = |ch: char| font.encode_char(ch).unwrap_or((ch as u32, 1));
    let width_of = |ch: char| font.width(code_of(ch).0) * size / 1000.0;
    let measure = |text: &str| text.chars().map(width_of).sum::<f64>();

    let mut lines: Vec<(String, f64)> = Vec::new();
    if comb > 0 {
        // One character per cell, all on the field's single line
        // (GenerateTextFieldAP's SetCharArray path).
        let cell = width / comb as f64;
        let baseline = top - ((top - bottom) - line_height).max(0.0) / 2.0 - ascent;
        for (index, ch) in text.chars().take(comb).enumerate() {
            let shown = if password { '*' } else { ch };
            let text = shown.to_string();
            let x = left + index as f64 * cell + ((cell - measure(&text)) / 2.0).max(0.0);
            content.push_str("BT\n/");
            content.push_str(&String::from_utf8_lossy(font_name));
            content.push(' ');
            content.push_str(&appearance_number(size));
            content.push_str(" Tf\n");
            content.push_str(&appearance_colour_string(colour, true));
            content.push_str("1 0 0 1 ");
            write_point(content, (x, baseline));
            content.push_str(" Tm\n");
            write_widget_text_show(content, font, &text);
            content.push_str("ET\n");
        }
        return;
    } else {
        let shown: String = if password {
            text.chars().map(|_| '*').collect()
        } else {
            text.to_string()
        };
        let raw: Vec<&str> = if multi_line {
            shown.split('\n').collect()
        } else {
            vec![shown.as_str()]
        };
        for paragraph in raw {
            if !multi_line {
                let x = alignment_x(paragraph, width, align, width_of) + left;
                lines.push((paragraph.to_string(), x));
                continue;
            }
            // MultiLine sets AutoReturn, so CPVT wraps the paragraph at the
            // plate width by its division rules, not by spaces.
            let chars: Vec<char> = paragraph.chars().collect();
            for range in cpvt_split_lines(&chars, width, width_of) {
                let line: String = chars[range].iter().collect();
                let x = alignment_x(&line, width, align, width_of) + left;
                lines.push((line, x));
            }
        }
    }

    let block_height = metrics.block_height(lines.len());
    let top_offset = if multi_line || comb > 0 {
        0.0
    } else {
        ((top - bottom) - block_height).max(0.0) / 2.0
    };
    for (index, (line, x)) in lines.iter().enumerate() {
        let baseline = top - top_offset - ascent - index as f64 * metrics.advance();
        if baseline + descent < bottom - line_height {
            break;
        }
        content.push_str("BT\n/");
        content.push_str(&String::from_utf8_lossy(font_name));
        content.push(' ');
        content.push_str(&appearance_number(size));
        content.push_str(" Tf\n");
        content.push_str(&appearance_colour_string(colour, true));
        content.push_str("1 0 0 1 ");
        write_point(content, (*x, baseline));
        content.push_str(" Tm\n");
        write_widget_text_show(content, font, line);
        content.push_str("ET\n");
    }
}

/// Shows one line in the current text object: a literal string for a simple
/// font, a hex string of the character codes for a composite one, whose codes
/// are two bytes or more.
pub(crate) fn write_widget_text_show(content: &mut String, font: &Font, line: &str) {
    if font.composite {
        let bytes = font.encode_text(line).unwrap_or_default();
        content.push('<');
        for byte in bytes {
            content.push_str(&format!("{byte:02X}"));
        }
        content.push_str("> Tj\n");
    } else {
        content.push('(');
        let mut escaped = String::new();
        escape_pdf_string(line, &mut escaped);
        content.push_str(&escaped);
        content.push_str(") Tj\n");
    }
}

/// Collapses spaces and tabs but keeps the line breaks a multi-line field
/// uses.
pub(crate) fn collapse_widget_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        match ch {
            '\r' | '\n' => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                pending_space = false;
            }
            ' ' | '\t' => pending_space = !out.is_empty() && !out.ends_with('\n'),
            other => {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(other);
            }
        }
    }
    out
}

/// The left edge of a line inside a plate for /Q alignment.
pub(crate) fn alignment_x(
    line: &str,
    width: f64,
    align: i64,
    width_of: impl Fn(char) -> f64,
) -> f64 {
    let line_width: f64 = line.chars().map(width_of).sum();
    let slack = (width - line_width).max(0.0);
    match align {
        1 => slack / 2.0,
        2 => slack,
        _ => 0.0,
    }
}

/// The symbol of the given style centred in the body box (CheckSymbolRect and
/// WriteCheckSymbol, cpdf_appearancegenerator_forms.cpp:559-681).  A cross is
/// stroked, every other symbol filled.
pub(crate) fn write_check_symbol(
    content: &mut String,
    style: CheckStyle,
    body: (f64, f64, f64, f64),
    colour: &[f64],
    radio: bool,
) {
    let (left, bottom, right, top) = body;
    let size = (right - left).min(top - bottom);
    let cx = (left + right) / 2.0;
    let cy = (bottom + top) / 2.0;
    let scale = match style {
        CheckStyle::Check | CheckStyle::Cross => 1.0,
        CheckStyle::Circle if radio => 0.5,
        _ => 2.0 / 3.0,
    };
    let half = size * scale / 2.0;
    let (left, bottom, right, top) = (cx - half, cy - half, cx + half, cy + half);
    let width = right - left;
    let height = top - bottom;
    content.push_str("q\n");
    content.push_str(&appearance_colour_string(
        colour,
        style == CheckStyle::Cross,
    ));
    match style {
        CheckStyle::Check => {
            const POINTS: [[(f64, f64); 3]; 8] = [
                [(0.28, 0.52), (0.27, 0.48), (0.29, 0.40)],
                [(0.30, 0.33), (0.31, 0.29), (0.31, 0.28)],
                [(0.39, 0.28), (0.49, 0.29), (0.77, 0.67)],
                [(0.76, 0.68), (0.78, 0.69), (0.76, 0.75)],
                [(0.76, 0.75), (0.73, 0.80), (0.68, 0.75)],
                [(0.68, 0.74), (0.68, 0.74), (0.44, 0.47)],
                [(0.43, 0.47), (0.40, 0.47), (0.41, 0.58)],
                [(0.40, 0.60), (0.28, 0.66), (0.30, 0.56)],
            ];
            const BEZIER: f64 = 0.5523;
            let point = |p: (f64, f64)| (left + p.0 * width, bottom + p.1 * height);
            write_point(content, point(POINTS[0][0]));
            content.push_str(" m\n");
            for index in 0..POINTS.len() {
                let row = POINTS[index];
                let next = POINTS[(index + 1) % POINTS.len()][0];
                let start = point(row[0]);
                let control1 = point(row[1]);
                let control2 = point(row[2]);
                let end = point(next);
                write_point(
                    content,
                    (
                        start.0 + (control1.0 - start.0) * BEZIER,
                        start.1 + (control1.1 - start.1) * BEZIER,
                    ),
                );
                content.push(' ');
                write_point(
                    content,
                    (
                        end.0 + (control2.0 - end.0) * BEZIER,
                        end.1 + (control2.1 - end.1) * BEZIER,
                    ),
                );
                content.push(' ');
                write_point(content, end);
                content.push_str(" c\n");
            }
            content.push_str("f\n");
        }
        CheckStyle::Cross => {
            write_point(content, (left, top));
            content.push_str(" m\n");
            write_point(content, (right, bottom));
            content.push_str(" l\n");
            write_point(content, (left, bottom));
            content.push_str(" m\n");
            write_point(content, (right, top));
            content.push_str(" l S\n");
        }
        CheckStyle::Diamond => {
            write_point(content, (left, cy));
            content.push_str(" m\n");
            write_point(content, (cx, top));
            content.push_str(" l\n");
            write_point(content, (right, cy));
            content.push_str(" l\n");
            write_point(content, (cx, bottom));
            content.push_str(" l h f\n");
        }
        CheckStyle::Square => {
            write_point(content, (left, top));
            content.push_str(" m\n");
            write_point(content, (right, top));
            content.push_str(" l\n");
            write_point(content, (right, bottom));
            content.push_str(" l\n");
            write_point(content, (left, bottom));
            content.push_str(" l h f\n");
        }
        CheckStyle::Circle => {
            write_ellipse(content, cx, cy, (right - left) / 2.0, (top - bottom) / 2.0);
            content.push_str("f\n");
        }
        CheckStyle::Star => {
            let radius = height / (1.0 + (std::f64::consts::PI / 5.0).cos());
            let mut tips = Vec::new();
            let mut angle = std::f64::consts::PI / 10.0;
            for _ in 0..5 {
                tips.push((cx + radius * angle.cos(), cy + radius * angle.sin()));
                angle += std::f64::consts::PI * 2.0 / 5.0;
            }
            write_point(content, tips[0]);
            content.push_str(" m\n");
            for index in [2usize, 4, 1, 3] {
                write_point(content, tips[index]);
                content.push_str(" l\n");
            }
            content.push_str("h f\n");
        }
    }
    content.push_str("Q\n");
}

/// The appearance state a widget selects: `/AS`, then `/V` on the widget or
/// its `/Parent` chain, then nothing (the caller falls back to `Off`).  pdfium
/// `cpdf_annot.cpp:133-142`; pdf.js requires `/AS` and paints nothing without
/// it (registered disagreement).
pub(crate) fn appearance_state(doc: &Document, annotation: &Dictionary) -> Option<Vec<u8>> {
    if let Some(name) = annotation
        .get_opt(b"AS")
        .and_then(|object| object.as_name().ok())
    {
        if !name.is_empty() {
            return Some(name.to_vec());
        }
    }
    let mut current = Some(annotation);
    for _ in 0..8 {
        let Some(dict) = current else {
            break;
        };
        match dict.get(b"V") {
            Ok(Object::Name(name)) if !name.is_empty() => return Some(name.to_vec()),
            Ok(Object::String(bytes, _)) if !bytes.is_empty() => {
                return Some(bytes.to_vec());
            }
            _ => {}
        }
        current = dict
            .get_deref(b"Parent", doc)
            .ok()
            .and_then(|object| object.as_dict().ok());
    }
    None
}

pub(crate) fn dereference_stream<'a>(
    doc: &'a Document,
    object: &'a Object,
) -> Option<&'a torcular_syntax::lopdf::Stream> {
    match object {
        Object::Stream(stream) => Some(stream),
        Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
        _ => None,
    }
}

pub(crate) fn transformed_bbox(bbox: Rect, matrix: Matrix) -> Rect {
    let corners = [
        matrix.apply(Point::new(bbox.left, bbox.bottom)),
        matrix.apply(Point::new(bbox.left, bbox.top)),
        matrix.apply(Point::new(bbox.right, bbox.bottom)),
        matrix.apply(Point::new(bbox.right, bbox.top)),
    ];
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for (x, y) in corners {
        left = left.min(x);
        bottom = bottom.min(y);
        right = right.max(x);
        top = top.max(y);
    }
    Rect::new(
        round_to_i64(left),
        round_to_i64(bottom),
        round_to_i64(right),
        round_to_i64(top),
    )
}

fn annotation_number(document: &Document, object: &Object) -> Option<f64> {
    let (_, resolved) = document.dereference(object).ok()?;
    resolved
        .as_float()
        .ok()
        .map(f64::from)
        .or_else(|| resolved.as_i64().ok().map(|value| value as f64))
        .filter(|value| value.is_finite())
}

/// The page's inherited `/MediaBox` in micro-points, when well formed.
pub(crate) fn page_media_box(document: &Document, page_id: ObjectId) -> Option<Rect> {
    let mut current = Some(page_id);
    for _ in 0..64 {
        let id = current?;
        let page = document.get_dictionary(id).ok()?;
        if let Ok(object) = page.get(b"MediaBox") {
            let (_, resolved) = document.dereference(object).ok()?;
            let array = resolved.as_array().ok()?;
            if array.len() < 4 {
                return None;
            }
            let values = array
                .iter()
                .take(4)
                .map(|value| annotation_number(document, value))
                .collect::<Option<Vec<_>>>()?;
            let left = values[0].min(values[2]);
            let bottom = values[1].min(values[3]);
            let right = values[0].max(values[2]);
            let top = values[1].max(values[3]);
            return Some(Rect::new(
                to_micro(left),
                to_micro(bottom),
                to_micro(right),
                to_micro(top),
            ));
        }
        current = page
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

/// Applies a watermark annotation's `/FixedPrint` dictionary
/// (ISO 32000-1 12.5.6.22, Table 191) to its `/Rect`.
///
/// The specification translates the annotation rectangle to the origin,
/// transforms it by `/Matrix`, takes the upright bounding box of the
/// resulting quadrilateral, and then offsets that box by `/H` and `/V`
/// percentages of the media box width and height.  That effective rectangle
/// replaces `/Rect` in the appearance-stream placement algorithm.
///
/// When drawing on screen the target print media is unknown, so the page's
/// `/MediaBox` is the reference media (ISO 32000-1 12.5.6.22: if the target
/// media dimensions are not known, drawing uses the MediaBox dimensions).
/// The print-only canonicalising matrix `B` mentioned by the spec is a print
/// pipeline transformation and is not applied by this screen renderer.
pub(crate) fn fixed_print_rect(
    document: &Document,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
    media: Option<Rect>,
) -> Rect {
    let subtype = annotation
        .get_opt(b"Subtype")
        .and_then(|object| object.as_name().ok());
    if subtype != Some(b"Watermark") {
        return rect;
    }
    let fixed = annotation
        .get_deref(b"FixedPrint", document)
        .ok()
        .and_then(|object| object.as_dict().ok());
    let Some(fixed) = fixed else {
        return rect;
    };
    let mut matrix = [1.0_f64, 0.0, 0.0, 1.0, 0.0, 0.0];
    if let Ok(object) = fixed.get_deref(b"Matrix", document) {
        if let Ok(array) = object.as_array() {
            if array.len() == 6 {
                if let Some(values) = array
                    .iter()
                    .map(|value| annotation_number(document, value))
                    .collect::<Option<Vec<_>>>()
                {
                    matrix.copy_from_slice(&values);
                }
            }
        }
    }
    let h = fixed
        .get_deref(b"H", document)
        .ok()
        .and_then(|object| annotation_number(document, object))
        .unwrap_or(0.0);
    let v = fixed
        .get_deref(b"V", document)
        .ok()
        .and_then(|object| annotation_number(document, object))
        .unwrap_or(0.0);
    let media = media.unwrap_or_else(|| {
        Rect::new(
            0,
            0,
            612 * 1_000_000,
            792 * 1_000_000,
        )
    });
    // Work in PDF points for the matrix, then convert the bounding box back
    // to micro-points.  The annotation rectangle is first moved to the
    // origin, so its corners are (0,0)..(w,h).
    let width = rect.width() as f64 / 1_000_000.0;
    let height = rect.height() as f64 / 1_000_000.0;
    let corners = [
        (0.0, 0.0),
        (width, 0.0),
        (0.0, height),
        (width, height),
    ];
    let [a, b, c, d, e, f] = matrix;
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let tx = a * x + c * y + e;
        let ty = b * x + d * y + f;
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    let media_width = media.width() as f64 / 1_000_000.0;
    let media_height = media.height() as f64 / 1_000_000.0;
    let shift_x = h * media_width;
    let shift_y = v * media_height;
    let left = (min_x + shift_x) * 1_000_000.0;
    let bottom = (min_y + shift_y) * 1_000_000.0;
    let right = (max_x + shift_x) * 1_000_000.0;
    let top = (max_y + shift_y) * 1_000_000.0;
    Rect::new(
        crate::round_to_i64(left),
        crate::round_to_i64(bottom),
        crate::round_to_i64(right),
        crate::round_to_i64(top),
    )
}

/// Effective annotation rectangle for placement and clipping: applies a
/// watermark annotation's `/FixedPrint` dictionary, or returns `rect`
/// unchanged.
pub(crate) fn effective_annotation_rect(
    document: &Document,
    page_id: ObjectId,
    annotation: &torcular_syntax::Dictionary,
    rect: Rect,
) -> Rect {
    let media = page_media_box(document, page_id);
    if media.is_none() && annotation
        .get_deref(b"FixedPrint", document)
        .is_err()
    {
        return rect;
    }
    fixed_print_rect(document, annotation, rect, media)
}

