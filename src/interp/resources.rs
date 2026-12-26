//! Page resource extraction: fonts, xobjects, ExtGState, patterns, forms, rules.

use super::*;

pub(crate) fn helvetica_font() -> Font {
    Font::helvetica()
}

/// A replacement character that survives pdfium's `ActualText` precheck: any
/// non-ASCII character below U+FFFD, or printable ASCII (C `isprint`, which
/// includes space).  Non-printable ASCII and U+FFFD and above are not.
pub(crate) fn is_printable_actual_text(ch: char) -> bool {
    let code = u32::from(ch);
    (0x80 < code && code < 0xFFFD) || (code <= 0x80 && (ch.is_ascii_graphic() || ch == ' '))
}

/// The paragraph direction used for bracket mirroring.  Digits and
/// punctuation are neutral; the first letter with a strong direction wins.
pub(crate) fn base_direction(text: &str) -> torcular_layout::TextDirection {
    for ch in text.chars() {
        if is_rtl_char(ch) {
            return torcular_layout::TextDirection::Rtl;
        }
        if ch.is_alphabetic() {
            return torcular_layout::TextDirection::Ltr;
        }
    }
    torcular_layout::TextDirection::Ltr
}

/// Unicode bracket mirroring, applied when the paragraph resolves RTL.
pub(crate) fn mirror_bracket(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        _ => ch,
    }
}

/// OCG on/off state from `/OCProperties`: BaseState -> ON -> OFF -> AS,
/// with the View-intent `/Configs` entry preferred over `/D`.
pub(crate) fn ocg_visibility(doc: &Document) -> (BTreeMap<ObjectId, bool>, BTreeSet<Vec<u8>>) {
    let mut states = BTreeMap::new();
    let Some(catalog) = doc
        .trailer
        .get_deref(b"Root", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return (states, BTreeSet::new());
    };
    let Some(properties) = catalog
        .get_deref(b"OCProperties", doc)
        .ok()
        .and_then(|object| object.as_dict().ok())
    else {
        return (states, BTreeSet::new());
    };
    let all = properties
        .get_deref(b"OCGs", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| object.as_reference().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for id in &all {
        states.insert(*id, true);
    }
    let config = properties
        .get_deref(b"Configs", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
        .and_then(|configs| {
            configs.iter().find_map(|object| {
                let dict = match object {
                    Object::Reference(id) => doc.get_dictionary(*id).ok()?,
                    Object::Dictionary(dict) => dict,
                    _ => return None,
                };
                let intent = dict.get_opt(b"Intent")?;
                let has_view = match intent {
                    Object::Array(items) => items
                        .iter()
                        .any(|item| item.as_name().is_ok_and(|name| name == b"View")),
                    _ => false,
                };
                has_view.then_some(dict)
            })
        })
        .or_else(|| {
            properties
                .get_deref(b"D", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
        });
    let Some(config) = config else {
        return (states, BTreeSet::new());
    };
    if config
        .get_opt(b"BaseState")
        .and_then(|object| object.as_name().ok())
        .is_some_and(|state| state == b"OFF")
    {
        for value in states.values_mut() {
            *value = false;
        }
    }
    let apply = |states: &mut BTreeMap<ObjectId, bool>, key: &[u8], value: bool| {
        if let Some(array) = config
            .get_deref(key, doc)
            .ok()
            .and_then(|object| object.as_array().ok())
        {
            for item in array {
                if let Ok(id) = item.as_reference() {
                    states.insert(id, value);
                }
            }
        }
    };
    apply(&mut states, b"ON", true);
    apply(&mut states, b"OFF", false);
    if let Some(pairs) = config
        .get_deref(b"AS", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    {
        let mut index = 0;
        while index < pairs.len() {
            let entry = &pairs[index];
            // pdfium's AS reader takes an entry dictionary, matches /Event,
            // requires the OCG in /OCGs and reads /View << /ViewState >> for
            // the viewer context (cpdf_occontext.cpp:114-140).
            let dict = match entry {
                Object::Dictionary(dict) => Some(dict),
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                _ => None,
            };
            if let Some(dict) = dict {
                index += 1;
                let event = dict
                    .get_opt(b"Event")
                    .and_then(|object| object.as_name().ok())
                    .unwrap_or(b"View");
                if event != b"View" {
                    continue;
                }
                let Some(ocgs) = dict
                    .get_deref(b"OCGs", doc)
                    .ok()
                    .and_then(|object| object.as_array().ok())
                else {
                    continue;
                };
                let Some(view) = dict
                    .get_deref(b"View", doc)
                    .ok()
                    .and_then(|object| object.as_dict().ok())
                else {
                    // No /View state for this event: pdfium leaves the
                    // configuration state alone (cpdf_occontext.cpp:130-138).
                    continue;
                };
                let view_state = view
                    .get_deref(b"ViewState", doc)
                    .ok()
                    .and_then(|state| state.as_name().ok().map(Vec::from));
                let on = match view_state.as_deref() {
                    Some(state) => state != b"OFF",
                    None => true,
                };
                for ocg in ocgs {
                    if let Ok(id) = ocg.as_reference() {
                        states.insert(id, on);
                    }
                }
                continue;
            }
            // The legacy pair form [ocg /ON|/OFF ...].
            if let Ok(id) = entry.as_reference() {
                if let Some(state) = pairs.get(index + 1).and_then(|item| item.as_name().ok()) {
                    if state == b"ON" {
                        states.insert(id, true);
                    } else if state == b"OFF" {
                        states.insert(id, false);
                    }
                }
                index += 2;
                continue;
            }
            index += 1;
        }
    }
    // pdfium's HasIntent(.., "View", "View") rejects an /Intent that names
    // neither View nor All, and LoadOCGState then returns true before the
    // config is consulted (cpdf_occontext.cpp:139-142): Design-intent
    // content paints in a viewer even under /BaseState /OFF.  pdf.js hides
    // it; the corpus golden follows pdfium (octest.pdf).
    for id in &all {
        let Ok(dict) = doc.get_dictionary(*id) else {
            continue;
        };
        let has_view_intent = match dict.get_deref(b"Intent", doc).ok() {
            None => true,
            Some(Object::Name(name)) => name == b"View" || name == b"All",
            Some(Object::Array(items)) => items.iter().any(|item| {
                item.as_name()
                    .is_ok_and(|name| name == b"View" || name == b"All")
            }),
            _ => true,
        };
        if !has_view_intent {
            states.insert(*id, true);
            continue;
        }
        // pdfium checks the OCG's /Usage View /ViewState before the
        // configuration and returns it directly (cpdf_occontext.cpp:151-173),
        // so a usage state overrides /BaseState, /ON and /OFF.
        let view_state = dict
            .get_deref(b"Usage", doc)
            .ok()
            .and_then(|usage| usage.as_dict().ok())
            .and_then(|usage| usage.get_deref(b"View", doc).ok())
            .and_then(|view| view.as_dict().ok())
            .and_then(|view| view.get_deref(b"ViewState", doc).ok())
            .and_then(|state| state.as_name().ok().map(Vec::from));
        if let Some(state) = view_state {
            states.insert(*id, state == b"ON");
        }
    }

    let hidden_names = states
        .iter()
        .filter(|(_, on)| !**on)
        .filter_map(|(id, _)| {
            doc.get_dictionary(*id)
                .ok()
                .and_then(|dict| dict.get_opt(b"Name"))
                .and_then(|name| name.as_str().ok())
                .map(Vec::from)
        })
        .collect();
    (states, hidden_names)
}

pub(crate) fn collect_property_ids(
    doc: &Document,
    page_id: ObjectId,
) -> BTreeMap<Vec<u8>, ObjectId> {
    let mut ids = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        let Ok(properties) = resource
            .get_deref(b"Properties", doc)
            .and_then(Object::as_dict)
        else {
            continue;
        };
        for (name, value) in properties.iter() {
            if let Ok(id) = value.as_reference() {
                ids.entry(name.to_vec()).or_insert(id);
            }
        }
    }
    ids
}

/// The page's complete resource environment.  `page_resource_dicts` returns
/// the nearest dictionary (inheritance replaces the whole dictionary,
/// pdfium CPDF_PageObjectHolder::GetResources), so this is one scope; the
/// same builder serves forms and pattern cells.
pub(crate) fn page_resource_maps(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
    text_only: bool,
    font_cache: &mut FontCache,
    image_cache: &mut ImageCache,
) -> ResourceMaps {
    let mut cache = ResourceCache::default();
    page_resource_dicts(doc, page_id)
        .first()
        .map(|resource| {
            build_resource_maps(
                doc,
                resource,
                search,
                0,
                text_only,
                &mut cache,
                font_cache,
                image_cache,
                true,
            )
        })
        .unwrap_or_default()
}

pub(crate) fn extend_properties(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    properties: &mut BTreeMap<Vec<u8>, torcular_syntax::Dictionary>,
) {
    let Ok(entries) = resource
        .get_deref(b"Properties", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if properties.contains_key(name.as_slice()) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        };
        if let Some(dict) = dict {
            properties.insert(name.to_vec(), dict);
        }
    }
}

pub(crate) fn page_resource_dicts(
    doc: &Document,
    page_id: ObjectId,
) -> Vec<&torcular_syntax::Dictionary> {
    // The nearest /Resources dictionary wins as a whole (pdfium
    // CPDF_PageObjectHolder::GetResources).  pdf.js merges per
    // category/name instead; that is a registered disagreement and a repair
    // behaviour, not the inheritance contract.
    let mut current = Some(page_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 64 {
            break;
        }
        depth += 1;
        let Ok(page) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(object) = page.get(b"Resources") {
            match object {
                Object::Dictionary(dict) => return vec![dict],
                Object::Reference(resource_id) => {
                    if let Ok(dict) = doc.get_dictionary(*resource_id) {
                        return vec![dict];
                    }
                }
                _ => {}
            }
        }
        current = page
            .get_opt(b"Parent")
            .and_then(|object| object.as_reference().ok());
    }
    Vec::new()
}

/// Extracts axis-aligned table rules (borders, gridlines) from a page's
/// display list, in page micro-points.  A born-digital table draws its grid
/// as vector paths, so the cell structure is recoverable deterministically —
/// without a structure model — from the rules that cross the region.
pub fn page_rules(display: &DisplayList) -> torcular_layout::PageRules {
    const PT: i64 = torcular_layout::MICRO_POINTS_PER_POINT;
    use torcular_layout::Point;

    fn push(a: Point, b: Point, rules: &mut torcular_layout::PageRules) {
        let dx = (b.x - a.x).abs();
        let dy = (b.y - a.y).abs();
        if dy <= PT * 3 / 2 && dx >= PT * 3 {
            rules
                .horizontal
                .push((a.x.min(b.x), a.x.max(b.x), (a.y + b.y) / 2));
        } else if dx <= PT * 3 / 2 && dy >= PT * 3 {
            rules
                .vertical
                .push((a.y.min(b.y), a.y.max(b.y), (a.x + b.x) / 2));
        }
    }

    fn walk(ops: &[DrawOp], rules: &mut torcular_layout::PageRules) {
        for op in ops {
            match op {
                DrawOp::Path {
                    segments,
                    fill,
                    stroke,
                    ..
                } => {
                    // Invisible paths carry no border.
                    if fill.is_none() && stroke.is_none() {
                        continue;
                    }
                    let mut previous: Option<torcular_layout::Point> = None;
                    for segment in segments {
                        match segment {
                            PathSegment::MoveTo(point) => previous = Some(*point),
                            PathSegment::LineTo(point) => {
                                if let Some(from) = previous {
                                    push(from, *point, rules);
                                }
                                previous = Some(*point);
                            }
                            // Rules are straight; a curved outline
                            // contributes only its chord.
                            PathSegment::CubicTo { to, .. } => {
                                if let Some(from) = previous {
                                    push(from, *to, rules);
                                }
                                previous = Some(*to);
                            }
                            PathSegment::Close => previous = None,
                        }
                    }
                }
                DrawOp::GlyphPath {
                    outline,
                    fill,
                    glyph,
                    ..
                } => {
                    if fill.is_none() {
                        continue;
                    }
                    let origin = glyph.origin;
                    let map = |x: f32, y: f32| {
                        Point::new(
                            origin.x + (f64::from(x) * 1.0e6).round() as i64,
                            origin.y + (f64::from(y) * 1.0e6).round() as i64,
                        )
                    };
                    let mut previous: Option<torcular_layout::Point> = None;
                    for segment in &outline.segments {
                        match segment {
                            PathSegment::MoveTo(point) => {
                                previous = Some(map(point.x, point.y));
                            }
                            PathSegment::LineTo(point) => {
                                let to = map(point.x, point.y);
                                if let Some(from) = previous {
                                    push(from, to, rules);
                                }
                                previous = Some(to);
                            }
                            PathSegment::CubicTo { to, .. } => {
                                let to = map(to.x, to.y);
                                if let Some(from) = previous {
                                    push(from, to, rules);
                                }
                                previous = Some(to);
                            }
                            PathSegment::Close => previous = None,
                        }
                    }
                }
                DrawOp::Group { ops, .. }
                | DrawOp::Clip { ops, .. }
                | DrawOp::StencilMask { ops, .. } => walk(ops, rules),
                DrawOp::SoftMask { mask, ops, .. } => {
                    walk(&mask.ops, rules);
                    walk(ops, rules);
                }
                DrawOp::TilingPattern { pattern, .. } => walk(&pattern.cell.ops, rules),
                _ => {}
            }
        }
    }

    let mut rules = torcular_layout::PageRules::default();
    walk(&display.ops, &mut rules);
    rules
}

pub fn page_fonts(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Font> {
    page_fonts_with_search(doc, page_id, &crate::substitute::FontSearch::default())
}

/// Resolves a page's font resources with an explicit substitute-font search
/// configuration.
pub fn page_fonts_with_search(
    doc: &Document,
    page_id: ObjectId,
    search: &crate::substitute::FontSearch,
) -> BTreeMap<Vec<u8>, Font> {
    let mut fonts = BTreeMap::new();
    for resource in page_resource_dicts(doc, page_id) {
        extend_fonts(doc, resource, search, &mut fonts);
    }
    fonts
}

/// Extends `fonts` with page fonts resolved through the bundled font search.
pub(crate) fn extend_fonts_default(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    fonts: &mut BTreeMap<Vec<u8>, Font>,
) {
    extend_fonts(
        doc,
        resource,
        &crate::substitute::FontSearch::default(),
        fonts,
    );
}

/// Page fonts in the interpreter's shared form.  `Font` carries the full
/// `/Widths`, `/ToUnicode` and encoding tables; copying one per `Tf` or `q`
/// dominated text extraction on font-heavy documents, so the interpreter
/// keeps every font behind one `Arc` and clones only the handle.
pub(crate) fn extend_fonts(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Font>,
) {
    let Ok(entries) = resource.get_deref(b"Font", doc).and_then(Object::as_dict) else {
        return;
    };
    for (name, value) in entries.iter() {
        if fonts.contains_key(name.as_slice()) {
            continue;
        }
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict {
            fonts.insert(
                name.to_vec(),
                Font::from_dict_with_search(doc, dict, search),
            );
        }
    }
}

/// Fonts reachable from one resource dictionary (a page's or a Form XObject's
/// `/Resources`), keyed by resource name.
///
/// Text surgery resolves show-operator geometry from these: a form may carry
/// fonts the page's own resource dictionary never lists.
pub fn fonts_for_resources(
    doc: &Document,
    resources: &Object,
    search: &crate::substitute::FontSearch,
) -> BTreeMap<Vec<u8>, Font> {
    let mut fonts = BTreeMap::new();
    let dict = match resources {
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    };
    if let Some(dict) = dict {
        extend_fonts(doc, dict, search, &mut fonts);
    }
    fonts
}

pub(crate) fn extend_fonts_arc(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    fonts: &mut BTreeMap<Vec<u8>, Arc<Font>>,
    cache: &mut FontCache,
    image_cache: &mut ImageCache,
    text_only: bool,
    build_type3_scopes: bool,
) {
    let Ok(entries) = resource.get_deref(b"Font", doc).and_then(Object::as_dict) else {
        return;
    };
    for (name, value) in entries.iter() {
        if fonts.contains_key(name.as_slice()) {
            continue;
        }
        let (dict, cached_id) = match value {
            Object::Reference(id) => (doc.get_dictionary(*id).ok(), Some(*id)),
            Object::Dictionary(dict) => (Some(dict), None),
            _ => (None, None),
        };
        let Some(dict) = dict else {
            continue;
        };
        let font = match cached_id.and_then(|id| cache.get(id)) {
            Some(font) => font,
            None => {
                let font = Arc::new(Font::from_dict_with_search(doc, dict, search));
                if let Some(id) = cached_id {
                    cache.insert(id, &font);
                }
                font
            }
        };
        // A Type3 font with its own /Resources gives its CharProcs that
        // dictionary alone (pdf.js loadType3Data takes
        // `dict.get("Resources") || resources`); build it here, where the
        // document and the font search are in hand, and never recursively, so
        // a font that lists itself cannot loop.
        if build_type3_scopes && font.type3 && font.type3_scope.get().is_none() {
            if let Ok(own) = dict.get_deref(b"Resources", doc).and_then(Object::as_dict) {
                let mut scope_cache = ResourceCache::default();
                let maps = build_resource_maps(
                    doc,
                    own,
                    search,
                    0,
                    text_only,
                    &mut scope_cache,
                    cache,
                    image_cache,
                    false,
                );
                let _ = font.type3_scope.set(Arc::new(maps));
            }
        }
        fonts.insert(name.to_vec(), font);
    }
}

/// Collects a resource scope's XObject entries once: every name gets its
/// classification, and - unless images is None, which is the text-only mode
/// that deliberately skips image data - every image gets its decoded pixels.
///
/// One pass keeps the two records consistent by construction.  When they came
/// from separate passes a name could be classified as an image while its data
/// was never collected, and Do then neither painted it nor fell back to the
/// forms map (xfermodes painted those swatches blank that way).
pub(crate) fn extend_xobjects(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    mut images: Option<&mut FxHashMap<Vec<u8>, Arc<ImageData>>>,
    names: &mut FxHashMap<Vec<u8>, bool>,
    defaults: &DefaultColorSpaces,
    notes: &mut Vec<String>,
    image_cache: &mut ImageCache,
) {
    let Ok(xobjects) = resource
        .get_deref(b"XObject", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in xobjects.iter() {
        let stream = match value {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
            Object::Stream(stream) => Some(stream),
            _ => None,
        };
        // An entry whose object cannot be read is not recorded at all: the
        // name is then unknown here and Do falls back to the forms map
        // instead of treating it as an image that paints nothing.
        let Some(stream) = stream else {
            continue;
        };
        let is_image = stream
            .dict
            .get_opt(b"Subtype")
            .and_then(|object| object.as_name().ok())
            .is_some_and(|subtype| subtype == b"Image");
        names.insert(name.to_vec(), is_image);
        if !is_image {
            continue;
        }
        if let Some(images) = images.as_deref_mut() {
            let color_override = image_xobject_color_override(doc, resource, stream);
            let cache_key = if color_override.is_none() {
                value
                    .as_reference()
                    .ok()
                    .and_then(|id| image_cache_key(id, defaults))
            } else {
                None
            };
            if let Some(key) = cache_key.as_ref() {
                if let Some(cached) = image_cache.get(key) {
                    images.insert(name.to_vec(), cached);
                    continue;
                }
            }
            if let Some((image, note)) =
                image_xobject_data_with_override(doc, stream, defaults, color_override.as_ref())
            {
                if let Some(note) = note {
                    notes.push(format!("{name:?}: {note}"));
                }
                let image = Arc::new(image);
                if let Some(key) = cache_key {
                    image_cache.insert(key, Arc::clone(&image));
                }
                images.insert(name.to_vec(), image);
            }
        }
    }
}

/// Builds the renderer's [ImageData] for one image XObject named from a
/// resource scope: resolves a named `/ColorSpace` resource entry and folds a
/// multi-component Separation/DeviceN tint transform into RGB.  The second
/// value is a diagnostic when the DeviceN pixels cannot be converted.
///
/// Shared by the interpreter's `Do` resource map and the image extractor so
/// both see identical parsed images.
pub(crate) fn image_xobject_data(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
) -> Option<(ImageData, Option<String>)> {
    let color_override = image_xobject_color_override(doc, resource, stream);
    image_xobject_data_with_override(doc, stream, defaults, color_override.as_ref())
}

/// A /ColorSpace that names a resource entry is resolved here so the image
/// parser sees the array/name it stands for.  Device names and the
/// abbreviations are stock spaces, not entries.
fn image_xobject_color_override(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    stream: &torcular_syntax::lopdf::Stream,
) -> Option<Object> {
    match stream.dict.get(b"ColorSpace") {
        Ok(Object::Name(cs_name))
            if !matches!(
                cs_name.as_slice(),
                b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" | b"G" | b"RGB" | b"CMYK"
            ) =>
        {
            resource
                .get_deref(b"ColorSpace", doc)
                .ok()
                .and_then(|object| object.as_dict().ok())
                .and_then(|spaces| spaces.get(cs_name.as_slice()).ok())
                .and_then(|object| {
                    doc.dereference(object)
                        .ok()
                        .map(|(_, object)| object.clone())
                })
        }
        _ => None,
    }
}

fn image_xobject_data_with_override(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    defaults: &DefaultColorSpaces,
    color_override: Option<&Object>,
) -> Option<(ImageData, Option<String>)> {
    let mut image = image_data(doc, stream, defaults, color_override)?;
    // A multi-component Separation/DeviceN image's samples are tints, not RGB
    // components, and the renderer's one-byte index model cannot shade them
    // per pixel.  Fold the tint transform into RGB at parse time instead
    // (pdf.js bakes the same per-pixel conversion in PDFImage.createImageData).
    let note = multi_component_device_n_space(doc, stream, color_override, defaults)
        .and_then(|space| convert_device_n_image(&mut image, &space).err());
    Some((image, note))
}

pub(crate) fn extend_extgstates(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    states: &mut ExtGStateMap,
    text_only: bool,
    cache: &mut ResourceCache,
) {
    let Ok(extgstates) = resource
        .get_deref(b"ExtGState", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in extgstates.iter() {
        let dict = match value {
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        let Some(dict) = dict else {
            continue;
        };
        // Text extraction only needs the `/Font` override (PDF 2.0 text
        // state in an ExtGState).  PGF/TikZ pages can name thousands of
        // alpha-only states per Form XObject; building an `ExtGState` for
        // each one dominated both time and memory while contributing
        // nothing to glyph geometry.
        if text_only && !dict.has(b"Font") {
            continue;
        }
        let fill_alpha = dict
            .get_deref(b"ca", doc)
            .and_then(Object::as_float)
            .ok()
            .map(|value| f64::from(value));
        let stroke_alpha = dict
            .get_deref(b"CA", doc)
            .and_then(Object::as_float)
            .ok()
            .map(|value| f64::from(value));
        let blend = dict
            .get_deref(b"BM", doc)
            .and_then(Object::as_name)
            .ok()
            .map(BlendMode::from_pdf_name);
        let render_intent = dict
            .get_deref(b"RI", doc)
            .and_then(Object::as_name)
            .ok()
            .and_then(render_intent_index);
        // PDF 1.7 names the flag /UseBlackPointCompensation (a boolean);
        // PDF 2.0 renames it /UseBlackPtComp and makes it ON/OFF/Default.
        // /Default resets the policy to the implementation default, which is
        // distinct from an absent key (that keeps the current value).
        let black_point_name = dict
            .get_deref(b"UseBlackPtComp", doc)
            .and_then(Object::as_name)
            .ok()
            .and_then(|name| match name {
                b"ON" => Some(Some(true)),
                b"OFF" => Some(Some(false)),
                b"Default" => Some(None),
                _ => None,
            });
        let black_point = black_point_name.or_else(|| {
            dict.get_deref(b"UseBlackPointCompensation", doc)
                .and_then(Object::as_bool)
                .ok()
                .map(Some)
        });
        let soft_mask_specified = dict.has(b"SMask");
        let (soft_mask, soft_mask_luminosity, soft_mask_transfer, soft_mask_backdrop) = if text_only
        {
            // A soft mask only affects pixels; skipping it also avoids
            // decoding the mask form's images during text extraction.
            (None, true, None, None)
        } else {
            dict.get_deref(b"SMask", doc)
                .and_then(Object::as_dict)
                .ok()
                .map(|mask| {
                    let luminosity = mask
                        .get_deref(b"S", doc)
                        .and_then(Object::as_name)
                        .map(|name| name == b"Luminosity")
                        .unwrap_or(true);
                    let form = mask
                        .get_deref(b"G", doc)
                        .and_then(Object::as_stream)
                        .ok()
                        .and_then(|stream| form_data(doc, stream, 0, search, false, cache))
                        .map(|mut form| {
                            // A mask form without /Resources takes the page's
                            // resources, not the resources of the stream that
                            // set /SMask (ISO 32000-1 7.8.3; pdfium LoadSMask,
                            // cpdf_renderstatus.cpp:1509-1511).
                            form.page_fallback = !form.own_resources;
                            form
                        });
                    let transfer = mask
                        .get_opt(b"TR2")
                        .or_else(|| mask.get_opt(b"TR"))
                        .and_then(|object| parse_function(doc, object));
                    // An alpha mask clears to transparent; a luminosity mask is
                    // cleared to /BC, default opaque black (pdfium
                    // cpdf_renderstatus.cpp:1531-1536,1604-1638).
                    let backdrop = luminosity.then(|| soft_mask_backdrop(doc, mask));
                    (form, luminosity, transfer, backdrop)
                })
                .unwrap_or((None, true, None, None))
        };
        let line_width = dict
            .get_deref(b"LW", doc)
            .and_then(Object::as_float)
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0);
        let line_cap = dict
            .get_deref(b"LC", doc)
            .and_then(Object::as_i64)
            .ok()
            .and_then(|value| match value {
                0 => Some(StrokeCap::Butt),
                1 => Some(StrokeCap::Round),
                2 => Some(StrokeCap::Square),
                _ => None,
            });
        let line_join = dict
            .get_deref(b"LJ", doc)
            .and_then(Object::as_i64)
            .ok()
            .and_then(|value| match value {
                0 => Some(StrokeJoin::Miter),
                1 => Some(StrokeJoin::Round),
                2 => Some(StrokeJoin::Bevel),
                _ => None,
            });
        let miter_limit = dict
            .get_deref(b"ML", doc)
            .and_then(Object::as_float)
            .ok()
            .filter(|value| value.is_finite() && *value >= 1.0);
        let dash = dict
            .get_deref(b"D", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let values = array
                    .first()?
                    .as_array()
                    .ok()?
                    .iter()
                    .filter_map(|item| item.as_float().ok())
                    .collect::<Vec<f32>>();
                if values.is_empty()
                    || values
                        .iter()
                        .any(|value| !value.is_finite() || *value < 0.0)
                {
                    return None;
                }
                let phase = array.get(1).and_then(|item| item.as_float().ok())?;
                Some((values, phase))
            });
        let font = dict
            .get_deref(b"Font", doc)
            .ok()
            .and_then(|object| object.as_array().ok())
            .and_then(|array| {
                let name = array.first()?.as_name().ok()?.to_vec();
                let size = array.get(1).and_then(|item| item.as_float().ok())?;
                Some((name, size))
            });
        states.insert(
            name.to_vec(),
            ExtGState {
                fill_alpha: fill_alpha.map(|value| value.clamp(0.0, 1.0) as f32),
                stroke_alpha: stroke_alpha.map(|value| value.clamp(0.0, 1.0) as f32),
                blend,
                soft_mask_specified,
                soft_mask,
                soft_mask_luminosity,
                soft_mask_transfer,
                soft_mask_backdrop,
                line_width,
                line_cap,
                line_join,
                miter_limit,
                dash,
                font,
                render_intent,
                black_point,
            },
        );
    }
}

/// `/SMask /BC` converted to RGB through the mask group's `/Group /CS`.
/// pdfium's `GetBackgroundColor` (cpdf_renderstatus.cpp:1620-1650) returns
/// opaque black when `/BC` is absent, when the group has no usable
/// `/CS` (Lab, Separation, DeviceN and non-normal ICCBased are refused), and
/// for any unsupported family; missing `/BC` components read as zero.
pub(crate) fn soft_mask_backdrop(doc: &Document, mask: &Dictionary) -> [f32; 4] {
    const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
    let Some(bc) = mask
        .get_deref(b"BC", doc)
        .ok()
        .and_then(|object| object.as_array().ok())
    else {
        return BLACK;
    };
    let cs_name = mask
        .get_deref(b"G", doc)
        .ok()
        .and_then(|object| object.as_stream().ok())
        .and_then(|stream| stream.dict.get_deref(b"Group", doc).ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|group| group.get_deref(b"CS", doc).ok())
        .and_then(|object| match object {
            Object::Name(name) => Some(Vec::from(name.as_slice())),
            Object::Array(array) => array
                .first()
                .and_then(|first| first.as_name().ok())
                .map(Vec::from),
            _ => None,
        });
    let components = match cs_name.as_deref() {
        Some(b"DeviceGray") => 1,
        Some(b"DeviceRGB") => 3,
        Some(b"DeviceCMYK") => 4,
        _ => return BLACK,
    };
    let values = bc
        .iter()
        .take(8)
        .map(|object| {
            doc.dereference(object)
                .ok()
                .and_then(|(_, object)| object.as_float().ok())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
        })
        .collect::<Vec<_>>();
    let component = |index: usize| values.get(index).copied().unwrap_or(0.0);
    match components {
        1 => {
            let gray = component(0);
            [gray, gray, gray, 1.0]
        }
        3 => [component(0), component(1), component(2), 1.0],
        _ => {
            let rgb = torcular_display::cmyk::to_rgb_f32(
                component(0),
                component(1),
                component(2),
                component(3),
            );
            [
                f32::from(rgb[0]) / 255.0,
                f32::from(rgb[1]) / 255.0,
                f32::from(rgb[2]) / 255.0,
                1.0,
            ]
        }
    }
}

pub(crate) fn extend_patterns(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    patterns: &mut BTreeMap<Vec<u8>, Arc<PatternData>>,
    shading_patterns: &mut BTreeMap<Vec<u8>, Arc<ShadingPatternData>>,
    depth: usize,
    cache: &mut ResourceCache,
) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = resource
        .get_deref(b"Pattern", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in entries.iter() {
        if patterns.contains_key(name.as_slice()) {
            continue;
        }
        let object = match value {
            Object::Reference(id) => doc.get_object(*id).ok(),
            object => Some(object),
        };
        let Some(object) = object else {
            continue;
        };
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => continue,
        };
        let pattern_type = dict.get(b"PatternType").and_then(Object::as_i64).ok();
        if pattern_type == Some(2) {
            // The pattern stays registered even when its `/Shading` cannot be
            // built: a selected pattern colour paints nothing (pdfium keeps
            // the pattern in the colour state and DrawPathWithPattern fails),
            // whereas dropping the name would fall back to the previous solid
            // colour.  Mesh shading types 4-7 require a stream, so a plain
            // dictionary is one such damaged case (bug_481_*).
            let shading = dict
                .get_deref(b"Shading", doc)
                .ok()
                .and_then(|shading_object| {
                    let (shading_dict, shading_stream) = match shading_object {
                        Object::Dictionary(shading) => (shading, None),
                        Object::Stream(stream) => (&stream.dict, Some(stream)),
                        _ => return None,
                    };
                    parse_shading(doc, shading_dict, shading_stream)
                });
            let matrix = dict
                .get_deref(b"Matrix", doc)
                .ok()
                .and_then(|object| object.as_array().ok())
                .and_then(|array| {
                    let values = array
                        .iter()
                        .filter_map(|object| {
                            doc.dereference(object)
                                .ok()
                                .and_then(|(_, object)| object.as_float().ok())
                        })
                        .collect::<Vec<_>>();
                    (values.len() == 6).then(|| {
                        Matrix::new(
                            f64::from(values[0]),
                            f64::from(values[1]),
                            f64::from(values[2]),
                            f64::from(values[3]),
                            f64::from(values[4]),
                            f64::from(values[5]),
                        )
                    })
                })
                .unwrap_or(Matrix::IDENTITY);
            shading_patterns.insert(
                name.to_vec(),
                Arc::new(ShadingPatternData {
                    shading: shading.map(Arc::new),
                    matrix,
                }),
            );
            continue;
        }
        if pattern_type != Some(1) {
            continue;
        }
        let Some(stream) = object.as_stream().ok() else {
            continue;
        };
        // A missing /BBox is malformed; keep the pattern registered with a
        // degenerate box so a selected pattern paints nothing instead of
        // falling back to the previous solid colour (pdfium
        // cpdf_tilingpattern.cpp:57 requires GetRectFor("BBox")).
        let bbox = dict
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
                    [
                        f64::from(values[0].min(values[2])),
                        f64::from(values[1].min(values[3])),
                        f64::from(values[0].max(values[2])),
                        f64::from(values[1].max(values[3])),
                    ]
                })
            })
            .unwrap_or([0.0, 0.0, 0.0, 0.0]);
        let step = |key: &[u8]| -> Option<f64> {
            dict.get_deref(key, doc)
                .and_then(Object::as_float)
                .ok()
                .map(f64::from)
        };
        // A missing /XStep or /YStep is malformed, but pdfium still loads
        // the pattern (its GetFloatFor defaults to 0) and skips the fill at
        // render time instead of falling back to a solid colour.  Keep the
        // pattern registered with zero steps and let the emit path decide.
        let x_step = step(b"XStep").unwrap_or(0.0);
        let y_step = step(b"YStep").unwrap_or(0.0);
        let Some(form) = form_data(doc, stream, depth + 1, search, false, cache) else {
            continue;
        };
        let colored = dict
            .get_deref(b"PaintType", doc)
            .and_then(Object::as_i64)
            .map(|paint_type| paint_type == 1)
            .unwrap_or(false);
        patterns.insert(
            name.to_vec(),
            Arc::new(PatternData {
                form: Arc::new(form),
                bbox,
                x_step,
                y_step,
                colored,
            }),
        );
    }
}

pub(crate) fn extend_forms(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    forms: &mut BTreeMap<Vec<u8>, Arc<FormData>>,
    depth: usize,
    text_only: bool,
    cache: &mut ResourceCache,
) {
    if depth > 8 {
        return;
    }
    let Ok(xobjects) = resource
        .get_deref(b"XObject", doc)
        .and_then(Object::as_dict)
    else {
        return;
    };
    for (name, value) in xobjects.iter() {
        if forms.contains_key(name.as_slice()) {
            continue;
        }
        let stream = match value {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
            Object::Stream(stream) => Some(stream),
            _ => None,
        };
        let Some(stream) = stream else {
            continue;
        };
        if stream
            .dict
            .get_opt(b"Subtype")
            .and_then(|object| object.as_name().ok())
            != Some(b"Form")
        {
            continue;
        }
        if let Some(mut form) = form_data(doc, stream, depth, search, text_only, cache) {
            form.object_id = value.as_reference().ok();
            forms.insert(name.to_vec(), Arc::new(form));
        }
    }
}

pub(crate) fn build_resource_maps(
    doc: &Document,
    resource: &torcular_syntax::Dictionary,
    search: &crate::substitute::FontSearch,
    depth: usize,
    text_only: bool,
    cache: &mut ResourceCache,
    font_cache: &mut FontCache,
    image_cache: &mut ImageCache,
    build_type3_scopes: bool,
) -> ResourceMaps {
    let mut maps = ResourceMaps::default();
    extend_fonts_arc(
        doc,
        resource,
        search,
        &mut maps.fonts,
        font_cache,
        image_cache,
        text_only,
        build_type3_scopes,
    );
    if !text_only {
        // Parse the colour spaces first: an image's DeviceRGB/DeviceCMYK name
        // resolves through this scope's /DefaultRGB//DefaultCMYK (ISO
        // 32000-1 8.6.5.6).
        extend_color_spaces(
            doc,
            resource,
            &mut maps.color_spaces,
            &mut maps.default_color_spaces,
        );
        if depth == 0 {
            if let Some(profile) = output_intent_profile(doc) {
                maps.default_color_spaces.seed_output(&profile);
            }
        }
    }
    let mut xobject_names = FxHashMap::default();
    if text_only {
        extend_xobjects(
            doc,
            resource,
            None,
            &mut xobject_names,
            &maps.default_color_spaces,
            &mut maps.notes,
            image_cache,
        );
    } else {
        extend_xobjects(
            doc,
            resource,
            Some(&mut maps.images),
            &mut xobject_names,
            &maps.default_color_spaces,
            &mut maps.notes,
            image_cache,
        );
    }
    maps.xobject_names = Arc::new(xobject_names);
    if !text_only {
        extend_shadings(doc, resource, &mut maps.shadings);
        extend_patterns(
            doc,
            resource,
            search,
            &mut maps.patterns,
            &mut maps.shading_patterns,
            depth,
            cache,
        );
    }
    let mut extgstates = ExtGStateMap::default();
    extend_extgstates(doc, resource, search, &mut extgstates, text_only, cache);
    maps.extgstates = Arc::new(extgstates);
    extend_properties(doc, resource, &mut maps.properties);
    extend_forms(
        doc,
        resource,
        search,
        &mut maps.forms,
        depth + 1,
        text_only,
        cache,
    );
    maps
}

pub(crate) fn form_data(
    doc: &Document,
    stream: &torcular_syntax::lopdf::Stream,
    depth: usize,
    search: &crate::substitute::FontSearch,
    text_only: bool,
    cache: &mut ResourceCache,
) -> Option<FormData> {
    let content = stream.get_plain_content().ok()?;
    let matrix = stream
        .dict
        .get_deref(b"Matrix", doc)
        .and_then(Object::as_array)
        .ok()
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 6).then(|| {
                Matrix::new(
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                    f64::from(values[3]),
                    f64::from(values[4]),
                    f64::from(values[5]),
                )
            })
        })
        .unwrap_or(Matrix::IDENTITY);
    // The form's own resource dictionary supplies the /Default* spaces its
    // `/Group /CS` device names resolve through; parsing only those entries
    // here keeps the group independent of the full resource-map build below.
    let resource = stream
        .dict
        .get_deref(b"Resources", doc)
        .and_then(Object::as_dict)
        .ok();
    let mut group_defaults = DefaultColorSpaces::default();
    if let Some(resource) = resource {
        parse_default_color_spaces(doc, resource, &mut group_defaults);
    }
    // `/Group` is a transparency group only for `/S /Transparency`
    // (ISO 32000-1 table 143); `/I` isolates it from the page backdrop and
    // `/K` makes its children knock out against the initial backdrop.
    let group = stream
        .dict
        .get_deref(b"Group", doc)
        .and_then(Object::as_dict)
        .ok()
        .filter(|group| {
            group
                .get_deref(b"S", doc)
                .and_then(Object::as_name)
                .is_ok_and(|subtype| subtype == b"Transparency")
        })
        .map(|group| {
            let isolated = group
                .get_deref(b"I", doc)
                .and_then(Object::as_bool)
                .unwrap_or(false);
            // ISO 32000-1 11.4.7: /CS is the space the group's elements
            // blend in, and Table 145 makes it an isolated-group
            // property - a non-isolated group blends in its parent's
            // space, so its /CS is ignored.
            let space = isolated.then(|| group.get_deref(b"CS", doc).ok()).flatten();
            let components = space
                .and_then(|space| parse_color_space_with_defaults(doc, space, &group_defaults))
                .map(|space| space.components());
            FormGroup {
                isolated,
                knockout: group
                    .get_deref(b"K", doc)
                    .and_then(Object::as_bool)
                    .unwrap_or(false),
                gray: components == Some(1),
                cmyk: components == Some(4),
                // An ICCBased /CS keeps its profile so the combined inks
                // convert through it rather than the device table.
                icc: if components == Some(4) {
                    space.and_then(|space| icc_profile(doc, space))
                } else {
                    None
                },
            }
        });
    let bbox = stream
        .dict
        .get_deref(b"BBox", doc)
        .and_then(Object::as_array)
        .ok()
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|object| {
                    doc.dereference(object)
                        .ok()
                        .and_then(|(_, object)| object.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() == 4).then(|| {
                // BabelDOC and some generators write an inverted BBox
                // (`[0 799 595 0]`); pdfium normalises the rectangle, and an
                // unnormalised box makes the whole form's clip empty.
                let x0 = to_micro(f64::from(values[0]));
                let y0 = to_micro(f64::from(values[1]));
                let x1 = to_micro(f64::from(values[2]));
                let y1 = to_micro(f64::from(values[3]));
                Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
            })
        });
    let own_resources = resource.is_some();
    let resources = match resource {
        Some(resource) => {
            // Interning pays for the fingerprint scan only on the large
            // dictionaries that TeX/PGF repeats on every glyph form; a small
            // resource dictionary is cheaper to parse than to hash and share.
            let intern = !text_only && resource_weight(doc, resource) >= 16;
            let cached = if intern { cache.get(resource) } else { None };
            if let Some(cached) = cached {
                cached
            } else {
                let maps = build_resource_maps(
                    doc,
                    resource,
                    search,
                    depth,
                    text_only,
                    cache,
                    &mut FontCache::default(),
                    &mut ImageCache::new(),
                    true,
                );
                if intern {
                    cache.intern(resource, maps)
                } else {
                    Arc::new(maps)
                }
            }
        }
        None => Arc::new(ResourceMaps::default()),
    };
    Some(FormData {
        object_id: None,
        content: Arc::new(content),
        matrix,
        bbox,
        group,
        resources,
        own_resources,
        page_fallback: false,
    })
}
