//! XFA template painting for pages whose content stream is only the
//! "Please wait..." fallback.
//!
//! The geometry comes from torcular_xfa::layout; this module only turns the
//! layout IR into the page's normal marks.  Text goes through
//! Interpreter::draw_xfa_text, which reuses the content interpreter's font
//! substitution, encoding and glyph rasterisation, so XFA fields land in the
//! same LayoutPage as page text (text extraction, search, item lines and
//! translation all see them).
//!
//! Only documents whose form model is XFA *and* whose page content stream is
//! the placeholder are replaced.  A page with real content keeps it: the
//! "content background + XFA foreground" combination is not handled here.
//! Scripts and FormCalc are never executed; the layout reports them as
//! warnings.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use torcular_display::{DisplayList, IccProfile, ImageColorSpace, ImageData, ImageFilter};
use torcular_layout::{LayoutPage, PageBox, Rect};
use torcular_syntax::lopdf::{dictionary, Document, Object};
use torcular_syntax::ObjectId;
use torcular_xfa::image::{image_placement, jpeg_dpi, png_dpi};
use torcular_xfa::layout::{
    self, TextMeasure, XfaBox, XfaFont, XfaImageFormat, XfaImageSource, XfaItem, XfaItemKind,
    XfaLayoutPage, XfaTextRun, ASCENT_FACTOR,
};
use torcular_xfa::{FormModel, XfaError, XfaFieldValue, XfaForm, XfaInstanceUpdate};

use crate::font::Font;
use crate::substitute::{FontSearch, SubstituteFont};
use crate::to_micro;
use crate::xfa_marks::{barcode_ops, border_ops, special_ui_ops, text_clip_ops};
use crate::Interpreter;

/// What a page needs from the XFA painter.
#[derive(Debug)]
pub enum XfaPaintOutcome {
    /// Not an XFA-owned page, or the content stream is not the placeholder.
    NotXfa,
    /// The XFA template was painted; the page content stream was not run.
    Painted { warnings: Vec<String> },
    /// The document is XFA-owned but the template could not be laid out.
    /// The caller should fall back to the content stream and report this.
    Failed(String),
}

/// A finished XFA page: the normal layout + display list pair the renderer
/// and the text layer consume.
#[derive(Debug)]
pub struct XfaPageRender {
    pub layout: LayoutPage,
    pub display_list: DisplayList,
    pub warnings: Vec<String>,
}

/// The XFA page's placeholder text.  The checked-in dynamic-XFA corpus ships
/// one 960-byte content stream that prints this and nothing else; a page that
/// carries real marks keeps them.
fn is_fallback_content(document: &Document, page_id: ObjectId) -> bool {
    let content = document.get_page_content(page_id);
    content.len() <= 2048
        && content
            .windows(b"Please wait".len())
            .any(|window| window.eq_ignore_ascii_case(b"Please wait"))
}

/// True when the page is an XFA-owned page whose stream only holds the
/// fallback text.
pub fn page_is_xfa_fallback(document: &Document, page_id: ObjectId) -> bool {
    torcular_xfa::form_model(document) == FormModel::Xfa
        && XfaForm::from_document(document).ok().flatten().is_some()
        && is_fallback_content(document, page_id)
}

/// Cache key for a fallback face: the character plus the requested style.
type FallbackKey = (char, bool, bool);

/// Typefaces XFA documents name but the host cannot supply, mapped to the
/// installed family that matches their advance widths.
///
/// pdfium keeps a per-platform XFA font map (xfa/fgas/font/fgas_fontutils.cpp;
/// the POSIX branch is the one this build follows): "MyriadPro" tries
/// "Ubuntu Condensed", then "Droid Sans Japanese", and finally "FreeSerif", a
/// Times-metric serif; "MinionPro" likewise ends on a serif.  Ubuntu
/// Condensed is not reachable through the installed variable Ubuntu face
/// (only its default width is exposed), so FreeSerif is the first slot that
/// exists here.
///
/// Liberation Serif carries the same Times advances, and the goldens agree:
/// on Date_FormCale the label "Date Field" at 10 pt is 41 px wide in the
/// golden (Myriad Pro), 41 px with Liberation Serif and 45 px with the
/// previous Chrome Sans, which measures ~10 % wide.  The serif face is thus
/// the metric match rather than only the last resort.  Bold Times New Roman
/// maps the same way (Test_CheckBox's bold caption matches Liberation Serif
/// Bold better than the Foxit serif); regular Times New Roman keeps its
/// existing Times substitution because Liberation Serif regresses
/// Test_NumericField slightly.
fn xfa_typeface_alias(family: &str, bold: bool) -> Option<&'static str> {
    let key: String = family
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    match key.as_str() {
        "myriadpro"
        | "myriadproregular"
        | "myriadprolight"
        | "myriadprosemibold"
        | "myriadprolightit"
        | "myriadprosemiboldit"
        | "minionpro"
        | "minionproregular"
        | "minionprosmbd" => Some("Liberation Serif"),
        "timesnewromanbold"
        | "timesnewromanboldmt"
        | "timesnewromanpsbold"
        | "timesnewromanpsboldmt" => Some("Liberation Serif"),
        "timesnewroman" | "timesnewromanpsmt" | "timesnewromanps" => {
            bold.then_some("Liberation Serif")
        }
        _ => None,
    }
}

/// Fonts for XFA typefaces, resolved through the ordinary substitute path.
///
/// XFA names a typeface ("Myriad Pro") but embeds nothing; known XFA
/// typefaces go through [xfa_typeface_alias], and any other family the host
/// cannot supply falls back to the default sans, the same direction pdfium's
/// font mapper takes for an unknown family.  Widths and glyph outlines then
/// come from the same face, so centre/right alignment and the painter agree.
struct XfaFonts<'a> {
    search: &'a FontSearch,
    document: Document,
    cache: RefCell<HashMap<(String, bool, bool), Arc<Font>>>,
    /// Faces tried for a character the run's own face cannot encode, keyed
    /// by (character, bold, italic).
    fallback_cache: RefCell<HashMap<FallbackKey, Option<Arc<Font>>>>,
}

impl<'a> XfaFonts<'a> {
    fn new(search: &'a FontSearch) -> Self {
        Self {
            search,
            document: Document::new(),
            cache: RefCell::new(HashMap::new()),
            fallback_cache: RefCell::new(HashMap::new()),
        }
    }

    fn resolve(&self, spec: &XfaFont) -> Arc<Font> {
        let key = (spec.family.clone(), spec.bold, spec.italic);
        if let Some(font) = self.cache.borrow().get(&key) {
            return Arc::clone(font);
        }
        let font = Arc::new(self.build(&spec.family, spec.bold, spec.italic));
        self.cache.borrow_mut().insert(key, Arc::clone(&font));
        font
    }

    fn build(&self, family: &str, bold: bool, italic: bool) -> Font {
        let family = {
            let trimmed = family.trim();
            if trimmed.is_empty() {
                "Helvetica"
            } else {
                trimmed
            }
        };
        let family = xfa_typeface_alias(family, bold).unwrap_or(family);
        let mut named = family.to_string();
        match (bold, italic) {
            (true, true) => named.push_str(",BoldItalic"),
            (true, false) => named.push_str(",Bold"),
            (false, true) => named.push_str(",Italic"),
            (false, false) => {}
        }
        let font = self.load(&named);
        if font.substitute.is_none() && !font.is_embedded() {
            // Unknown typeface: pdfium falls back to the default sans rather
            // than painting nothing (cfx_fontmapper.cpp, GetDefaultFont).
            let mut fallback = String::from("Helvetica");
            match (bold, italic) {
                (true, true) => fallback.push_str(",BoldItalic"),
                (true, false) => fallback.push_str(",Bold"),
                (false, true) => fallback.push_str(",Italic"),
                (false, false) => {}
            }
            return self.load(&fallback);
        }
        font
    }

    fn load(&self, base_font: &str) -> Font {
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => base_font,
        };
        Font::from_dict_with_search(&self.document, &dict, self.search)
    }

    fn load_identity(&self, base_font: &str) -> Font {
        let descendant = dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => base_font,
            "CIDSystemInfo" => dictionary! {
                "Registry" => "Adobe",
                "Ordering" => "Identity",
                "Supplement" => 0,
            },
            "DW" => 1000,
        };
        let dict = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => base_font,
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Dictionary(descendant)],
        };
        Font::from_dict_with_search(&self.document, &dict, self.search)
    }

    /// Advances for one text run in points.
    fn run_width(&self, text: &str, spec: &XfaFont) -> f64 {
        text_width(&self.resolve(spec), text, spec.size)
    }

    /// A face that can encode `ch`, tried through pdfium's substitution
    /// families for the character's script (font.rs `fallback_families`).
    /// The run's own face is always tried first by the caller.
    fn fallback_face(&self, spec: &XfaFont, ch: char) -> Option<Arc<Font>> {
        let key: FallbackKey = (ch, spec.bold, spec.italic);
        if let Some(cached) = self.fallback_cache.borrow().get(&key) {
            return cached.clone();
        }
        let mut found = None;
        'outer: for family in crate::font::fallback_families(ch) {
            for (bold, italic) in [(spec.bold, spec.italic), (false, false)] {
                let mut named = (*family).to_string();
                match (bold, italic) {
                    (true, true) => named.push_str(",BoldItalic"),
                    (true, false) => named.push_str(",Bold"),
                    (false, true) => named.push_str(",Italic"),
                    (false, false) => {}
                }
                let font = self.load_identity(&named);
                if font
                    .substitute
                    .as_ref()
                    .is_some_and(|face| face.glyph_bbox(ch).is_some())
                {
                    found = Some(Arc::new(font));
                    break 'outer;
                }
            }
        }
        self.fallback_cache.borrow_mut().insert(key, found.clone());
        found
    }

    /// Splits a run the primary face cannot encode into same-face segments,
    /// leaving every encodable character in the primary face.  Characters no
    /// face can encode are skipped (they painted nothing before either).
    fn split_runs(
        &self,
        spec: &XfaFont,
        primary: &Arc<Font>,
        text: &str,
    ) -> Vec<(Arc<Font>, String)> {
        let mut runs: Vec<(Arc<Font>, String)> = Vec::new();
        let mut buffer = [0u8; 4];
        for ch in text.chars() {
            let encoded = ch.encode_utf8(&mut buffer);
            let face = if primary.encode_text_pieces(encoded).is_some() {
                Some(Arc::clone(primary))
            } else {
                self.fallback_face(spec, ch)
            };
            let Some(face) = face else {
                continue;
            };
            match runs.last_mut() {
                Some((current, segment)) if Arc::ptr_eq(current, &face) => segment.push(ch),
                _ => runs.push((face, ch.to_string())),
            }
        }
        runs
    }
}

/// Advances of a fallback segment.  The identity-composite fallback reports
/// the CID default width (1000) for every code, so take each character's
/// advance from the substitute face when it has one.
fn segment_width(font: &Font, text: &str, size: f64) -> f64 {
    if font.composite {
        if let Some(substitute) = &font.substitute {
            let units: f64 = text
                .chars()
                .map(|ch| substitute.width(ch).unwrap_or(1000.0))
                .sum();
            return units / 1000.0 * size;
        }
    }
    text_width(font, text, size)
}

/// Advances of `text` in `font` at `size` points.  A face that cannot encode
/// the text at all keeps the historical 0.5 em estimate.
fn text_width(font: &Font, text: &str, size: f64) -> f64 {
    let code_len = usize::from(font.code_len.clamp(1, 4));
    let mut units = 0.0;
    match font.encode_text_pieces(text) {
        Some(pieces) => {
            for piece in pieces {
                match piece {
                    crate::font::TextPiece::Codes(bytes) => {
                        for chunk in bytes.chunks(code_len) {
                            let code = chunk
                                .iter()
                                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                            units += font.width(code) * font.font_matrix_a;
                        }
                    }
                    crate::font::TextPiece::Gap(advance) => units += advance / 1000.0,
                }
            }
        }
        None => units = text.chars().count() as f64 * 0.5,
    }
    units * size
}

impl TextMeasure for XfaFonts<'_> {
    fn width(&self, text: &str, font: &XfaFont) -> f64 {
        self.run_width(text, font)
    }
}

/// Lays out page page_number of an XFA form, mirroring
/// torcular_xfa::layout::layout_page but with the real substitute font, so
/// centre/right alignment and the painter use the same advances.
fn layout_page_with_fonts<'a>(
    form: &XfaForm,
    page_number: u32,
    page_count: u32,
    search: &'a FontSearch,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> Result<(XfaLayoutPage, XfaFonts<'a>), XfaError> {
    let fonts = XfaFonts::new(search);
    let page = layout::layout_page_with_options(
        form,
        page_number,
        page_count,
        &fonts,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    )?;
    Ok((page, fonts))
}

/// Paints the XFA template into interpreter when the page is an XFA-owned
/// fallback page.  The caller still runs the content stream and annotations
/// for every other outcome.
pub fn paint_xfa_page(
    interpreter: &mut Interpreter,
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    search: &FontSearch,
) -> XfaPaintOutcome {
    paint_xfa_page_with_datasets(interpreter, document, page_id, page_number, search, false)
}

/// Like [paint_xfa_page], but binds field values to the static datasets
/// packet.  `translate --xfa-datasets` uses this after the rewrite so the
/// painted page shows the translated data instead of the template value.
pub fn paint_xfa_page_with_datasets(
    interpreter: &mut Interpreter,
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    search: &FontSearch,
    bind_datasets: bool,
) -> XfaPaintOutcome {
    paint_xfa_page_with_options(
        interpreter,
        document,
        page_id,
        page_number,
        search,
        bind_datasets,
        true,
        true,
    )
}

/// Like [paint_xfa_page_with_datasets], but controls whether the pageArea's
/// own draw/field children are included.
///
/// `render` passes `false` for a document's page 1 and `true` for a virtual
/// XFA page N>1 (there is nothing else on a later page); page 1 keeps the
/// pre-multi-page output.  `translate` passes `false`.  `layout dump`/`text`
/// pass `true`, so the page area's static text is visible to layout and text
/// extraction.
#[allow(clippy::too_many_arguments)]
pub fn paint_xfa_page_with_options(
    interpreter: &mut Interpreter,
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    search: &FontSearch,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> XfaPaintOutcome {
    if !page_is_xfa_fallback(document, page_id) {
        return XfaPaintOutcome::NotXfa;
    }
    let Ok(Some(form)) = XfaForm::from_document(document) else {
        return XfaPaintOutcome::NotXfa;
    };
    paint_form_with_options(
        interpreter,
        &form,
        page_number,
        search,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    )
}

/// Paints an XFA fallback page with runtime field values (e.g. updates
/// produced by [`XfaForm::run_scripts`]) overlaid on the template/datasets.
pub fn paint_xfa_page_with_updates(
    interpreter: &mut Interpreter,
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    search: &FontSearch,
    updates: &[XfaFieldValue],
) -> XfaPaintOutcome {
    paint_xfa_page_with_updates_and_instances(
        interpreter,
        document,
        page_id,
        page_number,
        search,
        updates,
        &[],
    )
}

/// Paints an XFA fallback page with runtime field values and repeated-subform
/// instance counts (for example from `XfaForm::run_scripts`).
pub fn paint_xfa_page_with_updates_and_instances(
    interpreter: &mut Interpreter,
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    search: &FontSearch,
    updates: &[XfaFieldValue],
    instances: &[XfaInstanceUpdate],
) -> XfaPaintOutcome {
    if !page_is_xfa_fallback(document, page_id) {
        return XfaPaintOutcome::NotXfa;
    }
    let Ok(Some(mut form)) = XfaForm::from_document(document) else {
        return XfaPaintOutcome::NotXfa;
    };
    form = form.with_updates(updates).with_instance_updates(instances);
    paint_form_with_options(interpreter, &form, page_number, search, false, true, true)
}

fn paint_form_with_options(
    interpreter: &mut Interpreter,
    form: &XfaForm,
    page_number: u32,
    search: &FontSearch,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> XfaPaintOutcome {
    // The XFA page set decides how many logical pages the template has; the
    // PDF page tree of a dynamic XFA document only carries one placeholder
    // page, so it cannot be the page count.  `page_number` is the XFA page
    // to lay out (the CLI maps a virtual `--page N` onto the placeholder
    // page's object, keeping this number as the XFA page).
    let page_count = layout::page_count(form).unwrap_or(1).max(1);
    let page_number = page_number.clamp(1, page_count);
    let (page, fonts) = match layout_page_with_fonts(
        form,
        page_number,
        page_count,
        search,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    ) {
        Ok(result) => result,
        Err(err) => return XfaPaintOutcome::Failed(err.to_string()),
    };
    let mut warnings = page.warnings;
    for item in &page.items {
        if let Some(warning) = paint_item(interpreter, &fonts, item) {
            warnings.push(warning);
        }
    }
    XfaPaintOutcome::Painted { warnings }
}

/// Convenience entry: the whole XFA page as (LayoutPage, DisplayList).
///
/// Equivalent to building an interpreter, calling paint_xfa_page and then
/// finish_page().  Ok(None) means the page is not an XFA fallback page.
pub fn layout_xfa_page(
    document: &Document,
    page_id: ObjectId,
    page_index: u32,
    page_box: &PageBox,
    search: &FontSearch,
    paint_glyphs: bool,
) -> Result<Option<XfaPageRender>, XfaError> {
    layout_xfa_page_with_datasets(
        document,
        page_id,
        page_index,
        page_box,
        search,
        paint_glyphs,
        false,
    )
}

/// Like [layout_xfa_page], with optional datasets binding.
pub fn layout_xfa_page_with_datasets(
    document: &Document,
    page_id: ObjectId,
    page_index: u32,
    page_box: &PageBox,
    search: &FontSearch,
    paint_glyphs: bool,
    bind_datasets: bool,
) -> Result<Option<XfaPageRender>, XfaError> {
    layout_xfa_page_with_values(
        document,
        page_id,
        page_index,
        page_box,
        search,
        paint_glyphs,
        bind_datasets,
        None,
        None,
    )
}

/// Like [layout_xfa_page], with runtime field updates overlaid (for example
/// the updates returned by [`torcular_xfa::XfaForm::run_scripts`]).
#[allow(clippy::too_many_arguments)]
pub fn layout_xfa_page_with_updates(
    document: &Document,
    page_id: ObjectId,
    page_index: u32,
    page_box: &PageBox,
    search: &FontSearch,
    paint_glyphs: bool,
    updates: &[XfaFieldValue],
) -> Result<Option<XfaPageRender>, XfaError> {
    layout_xfa_page_with_updates_and_instances(
        document,
        page_id,
        page_index,
        page_box,
        search,
        paint_glyphs,
        updates,
        &[],
    )
}

/// Like [layout_xfa_page_with_updates], also applying runtime repeated-subform
/// instance counts from the script outcome.
#[allow(clippy::too_many_arguments)]
pub fn layout_xfa_page_with_updates_and_instances(
    document: &Document,
    page_id: ObjectId,
    page_index: u32,
    page_box: &PageBox,
    search: &FontSearch,
    paint_glyphs: bool,
    updates: &[XfaFieldValue],
    instances: &[XfaInstanceUpdate],
) -> Result<Option<XfaPageRender>, XfaError> {
    layout_xfa_page_with_values(
        document,
        page_id,
        page_index,
        page_box,
        search,
        paint_glyphs,
        false,
        Some(updates),
        Some(instances),
    )
}

#[allow(clippy::too_many_arguments)]
fn layout_xfa_page_with_values(
    document: &Document,
    page_id: ObjectId,
    page_index: u32,
    page_box: &PageBox,
    search: &FontSearch,
    paint_glyphs: bool,
    bind_datasets: bool,
    updates: Option<&[XfaFieldValue]>,
    instances: Option<&[XfaInstanceUpdate]>,
) -> Result<Option<XfaPageRender>, XfaError> {
    if !page_is_xfa_fallback(document, page_id) {
        return Ok(None);
    }
    let mut interpreter =
        Interpreter::for_page_with_search(document, page_id, page_index, page_box.clone(), search);
    interpreter.set_paint_glyphs(paint_glyphs);
    let outcome = match (updates, instances) {
        (Some(updates), Some(instances)) => paint_xfa_page_with_updates_and_instances(
            &mut interpreter,
            document,
            page_id,
            page_index,
            search,
            updates,
            instances,
        ),
        _ => paint_xfa_page_with_datasets(
            &mut interpreter,
            document,
            page_id,
            page_index,
            search,
            bind_datasets,
        ),
    };
    let warnings = match outcome {
        XfaPaintOutcome::Painted { warnings } => warnings,
        XfaPaintOutcome::NotXfa => return Ok(None),
        XfaPaintOutcome::Failed(message) => {
            return Err(XfaError::Malformed(message));
        }
    };
    let (layout, display_list) = interpreter.finish_page();
    Ok(Some(XfaPageRender {
        layout,
        display_list,
        warnings,
    }))
}

/// Lays out one logical XFA page and returns its item IR without painting.
///
/// This is the multi-page writer's entry point: it reuses the same
/// font-aware layout the painter runs (so centre/right alignment and the
/// baseline formula agree) but stops at the items and warnings.  `None`
/// means the page is not an XFA placeholder page.
#[allow(clippy::too_many_arguments)]
pub fn layout_xfa_page_items(
    document: &Document,
    page_id: ObjectId,
    page_number: u32,
    page_count: u32,
    search: &FontSearch,
    bind_datasets: bool,
    include_page_area_furniture: bool,
) -> Option<XfaLayoutPage> {
    if !page_is_xfa_fallback(document, page_id) {
        return None;
    }
    let form = XfaForm::from_document(document).ok().flatten()?;
    let page_count = page_count.max(1);
    let page_number = page_number.clamp(1, page_count);
    layout_page_with_fonts(
        &form,
        page_number,
        page_count,
        search,
        bind_datasets,
        include_page_area_furniture,
        false,
    )
    .ok()
    .map(|(page, _)| page)
}

/// Lays out the whole XFA form as a sequence of pages, continuing the body
/// flow across the template's page areas.
///
/// This is the multi-page writer's entry point: it returns pages 1..N, each
/// with its own pageArea furniture and the body items that fit on it.  The
/// page count is the template's page set count or the number of pages the body
/// overflows into, whichever is larger.  `None` means the page is not an XFA
/// placeholder page.
pub fn layout_xfa_pages(
    document: &Document,
    page_id: ObjectId,
    search: &FontSearch,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> Option<Vec<XfaLayoutPage>> {
    if !page_is_xfa_fallback(document, page_id) {
        return None;
    }
    let form = XfaForm::from_document(document).ok().flatten()?;
    let fonts = XfaFonts::new(search);
    layout::layout_pages_with_options(
        &form,
        &fonts,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    )
    .ok()
}

/// The substitute face the painter resolves for an XFA typeface spec.
///
/// The multi-page writer needs the exact same face to subset a font whose
/// advances match the painted page.
pub fn xfa_substitute_face(search: &FontSearch, spec: &XfaFont) -> Option<Arc<SubstituteFont>> {
    let fonts = XfaFonts::new(search);
    fonts.resolve(spec).substitute.clone()
}

fn paint_item(
    interpreter: &mut Interpreter,
    fonts: &XfaFonts<'_>,
    item: &XfaItem,
) -> Option<String> {
    match item.kind {
        XfaItemKind::Border => paint_border(interpreter, item),
        XfaItemKind::Text => {
            if let Some(run) = &item.text {
                paint_text(interpreter, fonts, run);
            }
        }
        XfaItemKind::Barcode => return paint_barcode(interpreter, fonts, item),
        XfaItemKind::Image => return paint_image(interpreter, item),
    }
    None
}

/// Paints a barcode widget.  QR, PDF417, Data Matrix and Code 128 are
/// implemented; other symbologies are left unpainted and reported by the
/// layout as unsupported.
fn paint_barcode(
    interpreter: &mut Interpreter,
    fonts: &XfaFonts<'_>,
    item: &XfaItem,
) -> Option<String> {
    let (ops, warning) = barcode_ops(item);
    if !ops.is_empty() {
        let _ = interpreter.run(ops.as_bytes());
        if let Some(run) = &item.text {
            paint_text(interpreter, fonts, run);
        }
    }
    warning
}

/// One decoded template image ready for a `DrawOp::Image`: the colour
/// plane plus an optional grayscale /SMask equivalent.
struct PaintedImage {
    width: u32,
    height: u32,
    dpi: f64,
    color_space: ImageColorSpace,
    filter: ImageFilter,
    data: Arc<Vec<u8>>,
    smask: Option<Arc<ImageData>>,
    icc: Option<Arc<IccProfile>>,
}

/// Decodes an inline PNG into raw samples.  Every input is normalised to
/// 8-bit RGB or Gray: palettes expand to RGB (and a palette tRNS chunk to
/// alpha), sub-8-bit samples expand, and 16-bit samples drop to their high
/// byte.  An alpha channel becomes a Gray [ImageData] the renderer
/// composites like a PDF /SMask; a fully opaque channel is dropped.
#[cfg(feature = "image-png")]
fn decode_png_image(data: &[u8]) -> Result<PaintedImage, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|error| format!("PNG header parse failed: {error}; image skipped"))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer is too large; image skipped".to_string())?;
    let icc = reader
        .info()
        .icc_profile
        .as_deref()
        .and_then(IccProfile::parse)
        .map(Arc::new);
    let mut buffer = vec![0u8; size];
    let output = reader
        .next_frame(&mut buffer)
        .map_err(|error| format!("PNG decode failed: {error}; image skipped"))?;
    buffer.truncate(output.buffer_size());
    let pixels = output.width as usize * output.height as usize;
    let (color_space, base, alpha): (ImageColorSpace, Vec<u8>, Option<Vec<u8>>) =
        match output.color_type {
            png::ColorType::Rgb => (ImageColorSpace::Rgb, buffer, None),
            png::ColorType::Grayscale => (ImageColorSpace::Gray, buffer, None),
            png::ColorType::Rgba => {
                let mut rgb = Vec::with_capacity(pixels * 3);
                let mut mask = Vec::with_capacity(pixels);
                for pixel in buffer.chunks_exact(4) {
                    rgb.extend_from_slice(&pixel[..3]);
                    mask.push(pixel[3]);
                }
                (ImageColorSpace::Rgb, rgb, Some(mask))
            }
            png::ColorType::GrayscaleAlpha => {
                let mut gray = Vec::with_capacity(pixels);
                let mut mask = Vec::with_capacity(pixels);
                for pixel in buffer.chunks_exact(2) {
                    gray.push(pixel[0]);
                    mask.push(pixel[1]);
                }
                (ImageColorSpace::Gray, gray, Some(mask))
            }
            // `normalize_to_color8` expands a palette to RGB/RGBA, so this
            // is unreachable unless the decoder changes that contract.
            png::ColorType::Indexed => {
                return Err("PNG palette expansion failed; image skipped".to_string())
            }
        };
    let smask = alpha
        .filter(|mask| mask.iter().any(|sample| *sample != 255))
        .map(|mask| {
            Arc::new(ImageData {
                lab: false,
                width: output.width,
                height: output.height,
                bits_per_component: 8,
                color_space: ImageColorSpace::Gray,
                filter: ImageFilter::Raw,
                data: Arc::new(mask),
                palette: None,
                cmyk_palette: None,
                cmyk_palette_icc: None,
                palette_icc: None,
                palette_src: None,
                mask_ranges: None,
                decode: None,
                image_mask: false,
                smask: None,
                mask_image: None,
                matte: None,
                icc: None,
                interpolate: false,
            })
        });
    Ok(PaintedImage {
        width: output.width,
        height: output.height,
        dpi: png_dpi(data).unwrap_or(96.0),
        color_space,
        filter: ImageFilter::Raw,
        data: Arc::new(base),
        smask,
        icc,
    })
}

#[cfg(not(feature = "image-png"))]
fn decode_png_image(_data: &[u8]) -> Result<PaintedImage, String> {
    Err("PNG image requires the image-png feature; image skipped".to_string())
}

/// Paints an XFA template image with every `aspect` mode and alignment:
/// a JPEG's intrinsic size comes from the SOF marker and its bytes go
/// straight to the renderer's DCT decoder (Gray/RGB/CMYK); a PNG is decoded
/// only when the `image-png` feature is on and its alpha rides along as a
/// Gray smask. href and a PNG without the feature warn and skip the image
/// (never the page); the rectangle comes from the same [image_placement]
/// geometry the multi-page writer uses.
fn paint_image(interpreter: &mut Interpreter, item: &XfaItem) -> Option<String> {
    let image = item.image.as_ref()?;
    let data = match &image.source {
        XfaImageSource::Inline(data) => Arc::clone(data),
        XfaImageSource::Href(href) => {
            return Some(format!(
                "{}: image href {href:?} is not resolved; image skipped",
                item.name
            ));
        }
    };
    let painted = match image.format {
        XfaImageFormat::Jpeg => {
            let Some((width, height, precision, components)) = jpeg_sof(&data) else {
                return Some(format!(
                    "{}: could not read JPEG frame header; image skipped",
                    item.name
                ));
            };
            if width == 0 || height == 0 {
                return Some(format!(
                    "{}: JPEG reports a zero dimension; image skipped",
                    item.name
                ));
            }
            if precision != 8 {
                return Some(format!(
                    "{}: {precision}-bit JPEG is not supported; image skipped",
                    item.name
                ));
            }
            let color_space = match components {
                1 => ImageColorSpace::Gray,
                3 => ImageColorSpace::Rgb,
                4 => ImageColorSpace::Cmyk,
                other => {
                    return Some(format!(
                        "{}: JPEG with {other} components is not supported; image skipped",
                        item.name
                    ));
                }
            };
            let icc = torcular_display::embedded_icc(&ImageFilter::Dct, &data);
            PaintedImage {
                width,
                height,
                dpi: jpeg_dpi(&data).unwrap_or(96.0),
                color_space,
                filter: ImageFilter::Dct,
                data,
                smask: None,
                icc,
            }
        }
        XfaImageFormat::Png => match decode_png_image(&data) {
            Ok(painted) => painted,
            Err(message) => return Some(format!("{}: {message}", item.name)),
        },
        XfaImageFormat::Bmp | XfaImageFormat::Gif | XfaImageFormat::Tiff => {
            match crate::xfa_image_decode::decode_image(image.format, &data) {
                Ok(decoded) => {
                    let smask = decoded.alpha.map(|mask| {
                        Arc::new(ImageData {
                            lab: false,
                            width: decoded.width,
                            height: decoded.height,
                            bits_per_component: 8,
                            color_space: ImageColorSpace::Gray,
                            filter: ImageFilter::Raw,
                            data: Arc::new(mask),
                            palette: None,
                            cmyk_palette: None,
                            cmyk_palette_icc: None,
                            palette_icc: None,
                            palette_src: None,
                            mask_ranges: None,
                            decode: None,
                            image_mask: false,
                            smask: None,
                            mask_image: None,
                            matte: None,
                            icc: None,
                            interpolate: false,
                        })
                    });
                    PaintedImage {
                        width: decoded.width,
                        height: decoded.height,
                        dpi: decoded.dpi,
                        color_space: if decoded.gray {
                            ImageColorSpace::Gray
                        } else {
                            ImageColorSpace::Rgb
                        },
                        filter: ImageFilter::Raw,
                        data: Arc::new(decoded.samples),
                        smask,
                        icc: decoded
                            .icc
                            .as_deref()
                            .and_then(IccProfile::parse)
                            .map(Arc::new),
                    }
                }
                Err(message) => return Some(format!("{}: {message}", item.name)),
            }
        }
        other => {
            return Some(format!(
                "{}: image format {:?} is not implemented; image skipped",
                item.name, other
            ));
        }
    };
    // Resolve the aspect/alignment rectangle exactly as the writer's
    // image_ops does, so the painted page and a written page place the pixels
    // identically.  The draw matrix uses the full rect; a rect that spills
    // past the frame is clipped to it, and the bbox reports the visible part.
    let frame = item.rect;
    let Some(placement) = image_placement(
        frame,
        f64::from(painted.width),
        f64::from(painted.height),
        image.aspect,
        painted.dpi,
        image.h_align,
        image.v_align,
    ) else {
        return Some(format!(
            "{}: image frame has no drawable area; image skipped",
            item.name
        ));
    };
    let spills = placement.x < frame.left - 1e-9
        || placement.y < frame.bottom - 1e-9
        || placement.right() > frame.right + 1e-9
        || placement.top() > frame.top + 1e-9;
    let visible = if spills {
        placement.clip
    } else {
        XfaBox {
            left: placement.x,
            bottom: placement.y,
            right: placement.right(),
            top: placement.top(),
        }
    };
    let bbox = Rect::new(
        to_micro(visible.left),
        to_micro(visible.bottom),
        to_micro(visible.right),
        to_micro(visible.top),
    );
    let matrix = [
        placement.width as f32,
        0.0,
        0.0,
        placement.height as f32,
        placement.x as f32,
        placement.y as f32,
    ];
    let image_data = Arc::new(ImageData {
        lab: false,
        width: painted.width,
        height: painted.height,
        bits_per_component: 8,
        color_space: painted.color_space,
        filter: painted.filter,
        data: painted.data,
        palette: None,
        cmyk_palette: None,
        cmyk_palette_icc: None,
        palette_icc: None,
        palette_src: None,
        mask_ranges: None,
        decode: None,
        image_mask: false,
        smask: painted.smask,
        mask_image: None,
        matte: None,
        icc: painted.icc,
        interpolate: false,
    });
    // Overflowing images need the frame clip; a fitted image stays inside it,
    // which keeps the default display list (and its bytes) unchanged.
    if spills {
        let _ = interpreter.run(format!("q {}", text_clip_ops(frame)).as_bytes());
    }
    interpreter.draw_xfa_image(bbox, image_data, matrix);
    if spills {
        let _ = interpreter.run(b"Q\n");
    }
    None
}

/// Reads a JPEG's frame size from its first SOF marker: (width, height,
/// sample precision, component count).  Only the header is scanned; the
/// painter never re-encodes or decodes the samples itself.
fn jpeg_sof(data: &[u8]) -> Option<(u32, u32, u8, u8)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = data[i + 1];
        // Fill bytes are a run of 0xFF before the marker code.
        if marker == 0xFF {
            i += 1;
            continue;
        }
        i += 2;
        // Standalone markers carry no segment length.
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        // EOI or the start of entropy-coded data means no SOF was found.
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if i + 2 > data.len() {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
        if length < 2 || i + length > data.len() {
            return None;
        }
        let segment = &data[i + 2..i + length];
        // SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC).
        let is_sof = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if is_sof {
            if segment.len() < 6 {
                return None;
            }
            let precision = segment[0];
            let height = u32::from(u16::from_be_bytes([segment[1], segment[2]]));
            let width = u32::from(u16::from_be_bytes([segment[3], segment[4]]));
            let components = segment[5];
            return Some((width, height, precision, components));
        }
        i += length;
    }
    None
}

fn paint_text(interpreter: &mut Interpreter, fonts: &XfaFonts<'_>, run: &XfaTextRun) {
    // Fixed-h static text that overflows its box is clipped to that run's
    // rect: the q/W/n ring is opened here and closed after every segment, so
    // tab segments share the same clip and a wrapped line uses its own rect.
    let clip = run.clip.then(|| format!("q {}", text_clip_ops(run.rect)));
    if let Some(ops) = &clip {
        let _ = interpreter.run(ops.as_bytes());
    }
    let font = fonts.resolve(&run.font);
    // Baseline inside the line box.  Static XFA text is laid out by
    // CFGAS_TxtBreak, whose GetDisplayPos (cfgas_txtbreak.cpp:679-682) uses
    // the ascent normalised to the font's ascent..descent span.  A widget's
    // value and caption are painted by the FWL control, which keeps the
    // face's raw ascent (the M3a baseline).  The layout already centred the
    // line box, so only this intra-line offset is font dependent.
    let span = font.ascent - font.descent;
    let ascent = if run.role == "draw" && span > 0.0 {
        font.ascent / span
    } else if span > 0.0 {
        font.ascent
    } else {
        ASCENT_FACTOR
    };
    let baseline = if run.role == "barcode" {
        run.baseline
    } else {
        run.rect.top - ascent * run.font.size
    };
    // A line with tabs paints each tab-separated segment at its own x
    // (origin_x + dx), so a tab jumps to the next stop instead of taking a
    // space width.  A line without tabs is one segment at dx 0.
    // Key off the tab in the text, not the segment list: a run of only tabs
    // has no segment to paint.
    let segments: Vec<(f64, &str)> = if run.text.contains('\t') {
        run.tabs
            .iter()
            .map(|(dx, text)| (*dx, text.as_str()))
            .collect()
    } else {
        vec![(0.0, run.text.as_str())]
    };
    for (dx, text) in segments {
        let mut origin_x = run.origin_x + dx;
        if font.encode_text_pieces(text).is_some() {
            interpreter.draw_xfa_text(
                &font,
                run.font.size,
                origin_x,
                baseline,
                text,
                run.font.color,
                run.word_spacing,
            );
            continue;
        }
        // A glyph the run's face lacks (a full-width colon in a Latin face)
        // does not drop the whole string: keep the encodable characters in
        // their own face and paint the missing ones with a fallback face,
        // advancing by each segment's own width on the same baseline.
        for (face, piece) in fonts.split_runs(&run.font, &font, text) {
            interpreter.draw_xfa_text(
                &face,
                run.font.size,
                origin_x,
                baseline,
                &piece,
                run.font.color,
                run.word_spacing,
            );
            origin_x += segment_width(&face, &piece, run.font.size)
                + piece.matches(' ').count() as f64 * run.word_spacing;
        }
    }
    if clip.is_some() {
        let _ = interpreter.run(b"Q\n");
    }
}

/// Paints a widget/draw border.
///
/// Solid edges are a centred stroke.  The 3-D styles follow
/// CXFA_Rectangle::StrokeLowered/StrokeRaised (cxfa_rectangle.cpp:420-470):
/// a band inside the box, light on the top/left and dark on the bottom/right.
/// The goldens (Acrobat) place the light band on top/left for lowered, which
/// is the opposite assignment from pdfium's own painter; the golden is the
/// content reference for appearance, so the colours follow it.
fn paint_border(interpreter: &mut Interpreter, item: &XfaItem) {
    // Special UI marks (check marks, combo arrows, round frames, choice
    // highlights) share their operators with the multi-page writer.
    if let Some(ops) = special_ui_ops(item) {
        if !ops.is_empty() {
            let _ = interpreter.run(ops.as_bytes());
        }
        return;
    }
    if let Some(ops) = border_ops(item) {
        if !ops.is_empty() {
            let _ = interpreter.run(ops.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xfa_marks::{qr_code, qr_ecc};
    use torcular_layout::PageBox;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="TextField1" x="189pt" y="189pt" w="100pt" h="20pt">
            <ui><textEdit><border><edge stroke="lowered"/></border><margin/></textEdit></ui>
            <font typeface="Myriad Pro"/>
            <margin topInset="2pt" bottomInset="2pt" leftInset="2pt" rightInset="2pt"/>
            <para vAlign="middle"/>
            <caption reserve="60pt"><para vAlign="middle"/><value><text>Text Field</text></value></caption>
            <value><text>abcdefg</text></value>
          </field>
        </subform>
      </subform>
    </template>"#;

    #[test]
    fn xfa_typefaces_alias_to_the_times_metric_face() {
        // pdfium's POSIX XFA map for MyriadPro ends on FreeSerif; Liberation
        // Serif is the installed face with the same Times advances.
        for family in ["Myriad Pro", "MyriadPro", "Minion Pro", "MinionPro"] {
            assert_eq!(
                xfa_typeface_alias(family, false),
                Some("Liberation Serif"),
                "{family}"
            );
        }
        assert_eq!(xfa_typeface_alias("Arial", false), None);
        assert_eq!(xfa_typeface_alias("Times New Roman", false), None);
        for family in [
            "Times New Roman",
            "TimesNewRomanPS-BoldMT",
            "TimesNewRoman Bold",
        ] {
            assert_eq!(
                xfa_typeface_alias(family, true),
                Some("Liberation Serif"),
                "{family}"
            );
        }
        assert_eq!(
            xfa_typeface_alias("TimesNewRomanPS-BoldMT", false),
            Some("Liberation Serif")
        );

        let search = FontSearch::bundled();
        let fonts = XfaFonts::new(&search);
        let spec = XfaFont {
            family: "Myriad Pro".to_string(),
            size: 10.0,
            bold: false,
            italic: false,
            color: [0, 0, 0, 255],
        };
        let font = fonts.resolve(&spec);
        assert_eq!(
            font.substitute.as_ref().map(|face| face.family.as_str()),
            Some("Liberation Serif")
        );
        let bold_times = XfaFont {
            family: "Times New Roman".to_string(),
            size: 14.0,
            bold: true,
            italic: false,
            color: [0, 0, 0, 255],
        };
        let font = fonts.resolve(&bold_times);
        assert_eq!(
            font.substitute.as_ref().map(|face| face.family.as_str()),
            Some("Liberation Serif")
        );
    }

    fn document(content: &[u8]) -> (Document, ObjectId) {
        document_with_template(TEMPLATE, content)
    }

    fn document_with_template(template: &str, content: &[u8]) -> (Document, ObjectId) {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {},
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        (document, page_id)
    }

    #[test]
    fn fallback_page_paints_fields_into_the_text_layer() {
        let (document, page_id) = document(b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        assert!(page_is_xfa_fallback(&document, page_id));
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let items = page.layout.text_items();
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert!(texts.contains(&"Text Field"), "captions: {texts:?}");
        // The 100pt field reserves a 60pt caption, so the 36pt value box
        // wraps "abcdefg" into pieces; the characters survive in order.
        let value: String = texts
            .iter()
            .copied()
            .filter(|text| *text != "Text Field")
            .collect();
        assert_eq!(value, "abcdefg", "values: {texts:?}");
        assert!(!page.display_list.ops.is_empty());
    }

    #[test]
    fn runtime_script_updates_replace_the_rendered_value() {
        let (document, page_id) = document(b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let updates = [XfaFieldValue {
            path: "form1.TextField1".to_string(),
            value: "scripted".to_string(),
        }];
        let page = layout_xfa_page_with_updates(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            &updates,
        )
        .expect("layout")
        .expect("xfa page");
        let items = page.layout.text_items();
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        let value: String = texts
            .iter()
            .copied()
            .filter(|text| *text != "Text Field")
            .collect();
        assert_eq!(value, "scripted", "values: {texts:?}");
    }

    const JUSTIFY_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Just" x="0pt" y="0pt" w="200pt">
            <font typeface="Helvetica" size="10pt"/>
            <para hAlign="justify"/>
            <value><text>alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#;

    #[test]
    fn justified_painted_line_fills_the_box_and_the_last_line_does_not() {
        let (document, page_id) = document_with_template(
            JUSTIFY_TEMPLATE,
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        // Measure the painted ink span of a line: glyph origin to the end of
        // the last glyph's advance.  The first line fills the 200pt box because
        // every space took its share of the leftover width.
        let items = render.layout.text_items();
        let span = |baseline: f64| {
            let mut left = f64::INFINITY;
            let mut right = f64::NEG_INFINITY;
            for index in 0..render.layout.glyphs.len() {
                let Some(glyph) = render.layout.glyph(index) else {
                    continue;
                };
                const SCALE: f64 = 1_000_000.0;
                let y = glyph.origin.y as f64 / SCALE;
                let x = glyph.origin.x as f64 / SCALE;
                let advance = glyph.advance.x as f64 / SCALE;
                if (y - baseline).abs() > 0.5 {
                    continue;
                }
                left = left.min(x);
                right = right.max(x + advance);
            }
            right - left
        };
        let first = items
            .iter()
            .find(|item| item.text.starts_with("alpha"))
            .expect("first line item");
        let first_span = span(first.origin[1]);
        assert!(
            (first_span - 200.0).abs() < 0.5,
            "first line span {first_span} (text {:?})",
            first.text
        );
        let last = items
            .iter()
            .rev()
            .find(|item| item.text.contains("lima"))
            .expect("last line item");
        let last_span = span(last.origin[1]);
        assert!(
            last_span < 199.5,
            "last line was stretched: {last_span} (text {:?})",
            last.text
        );
    }

    #[test]
    fn painter_places_text_after_a_tab_on_the_next_stop() {
        // "A\tB" at 20pt: the tab must jump to the 36pt default stop, so B's
        // pen sits 36pt to the right of A's pen (not at A's advance).
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Tabbed" x="0pt" y="0pt" w="300pt">
            <font typeface="Helvetica" size="20pt"/>
            <value><text>A{tab}B</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#,
            tab = '\t'
        );
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        const SCALE: f64 = 1_000_000.0;
        let (mut left, mut right) = (f64::INFINITY, f64::NEG_INFINITY);
        for index in 0..render.layout.glyphs.len() {
            let Some(glyph) = render.layout.glyph(index) else {
                continue;
            };
            let x = glyph.origin.x as f64 / SCALE;
            left = left.min(x);
            right = right.max(x);
        }
        assert!(
            (right - left - 36.0).abs() < 0.5,
            "B pen at {right}, A at {left}: gap {}",
            right - left
        );
    }

    #[test]
    fn painter_right_tab_stop_anchors_the_segment_end() {
        // "A\tB" at 20pt with a right stop at 72: B's pen is at 62, i.e. its
        // own width (10pt) before the stop.
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Tabbed" x="0pt" y="0pt" w="300pt">
            <font typeface="Helvetica" size="20pt"/>
            <para tabStops="right 72pt"/>
            <value><text>A{tab}B</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#,
            tab = '\t'
        );
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        const SCALE: f64 = 1_000_000.0;
        let (mut left, mut right_edge) = (f64::INFINITY, f64::NEG_INFINITY);
        for index in 0..render.layout.glyphs.len() {
            let Some(glyph) = render.layout.glyph(index) else {
                continue;
            };
            let x = glyph.origin.x as f64 / SCALE;
            let advance = glyph.advance.x as f64 / SCALE;
            left = left.min(x);
            right_edge = right_edge.max(x + advance);
        }
        // B ends on the 72pt stop even though its real face is wider than the
        // layout's approximate 10pt, so the line reaches the stop exactly.
        assert!(
            (right_edge - left - 72.0).abs() < 0.5,
            "line right edge {right_edge}, A at {left}: span {}",
            right_edge - left
        );
    }

    #[test]
    fn repeated_subform_fixture_extracts_three_ordered_lines() {
        let path = format!(
            "{}/tests/fixtures/xfa/repeat_subforms.pdf",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document().expect("parse");
        let page_id = *document.get_pages().values().next().expect("page");
        let page = layout_xfa_page_with_datasets(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            true,
        )
        .expect("layout")
        .expect("xfa page");
        // One repeated instance per datasets element: each line is the value
        // the instance's own node carries, in top-to-bottom order.
        let items = page.layout.text_items();
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, ["A", "B", "C"]);
    }

    #[test]
    fn auto_height_fixture_stacks_three_lines() {
        let path = format!(
            "{}/tests/fixtures/xfa/flow_auto_height.pdf",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document().expect("parse");
        let page_id = *document.get_pages().values().next().expect("page");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let items = page.layout.text_items();
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, ["A", "B", "C"]);
        // Each no-h draw consumes 10pt * 1.2 + 4pt + 4pt = 20pt, so the
        // baselines step 20pt top to bottom and the runs do not overlap.
        let ys: Vec<f64> = items.iter().map(|item| item.origin[1]).collect();
        for pair in ys.windows(2) {
            assert!(
                (pair[0] - pair[1] - 20.0).abs() < 0.01,
                "baselines not 20pt apart: {ys:?}"
            );
        }
    }

    #[test]
    fn wrapped_fixture_extracts_three_lines_and_flows_the_next_leaf() {
        let path = format!(
            "{}/tests/fixtures/xfa/wrap_multi_line.pdf",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(path).expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document().expect("parse");
        let page_id = *document.get_pages().values().next().expect("page");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let items = page.layout.text_items();
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "absolute bootstrap",
                "creation dwelling",
                "elephant familiar",
                "After"
            ]
        );
        // The 100pt draw wraps at 10pt into three lines 12pt apart; the leaf
        // consumes 3 * 12 + 4 + 4 = 44pt, so "After" starts 44pt lower.
        let ys: Vec<f64> = items.iter().map(|item| item.origin[1]).collect();
        assert!((ys[0] - ys[1] - 12.0).abs() < 0.01, "baselines: {ys:?}");
        assert!((ys[1] - ys[2] - 12.0).abs() < 0.01, "baselines: {ys:?}");
        assert!(
            (ys[0] - ys[3] - 44.0).abs() < 0.01,
            "next leaf baseline: {ys:?}"
        );
    }

    #[test]
    fn page_with_real_content_is_not_replaced() {
        let (document, page_id) = document(b"0 0 100 100 re f");
        assert!(!page_is_xfa_fallback(&document, page_id));
        assert!(layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .is_none());
    }

    #[test]
    fn acroform_page_is_not_replaced() {
        let (mut document, page_id) = document(b"Please wait...");
        // A non-signature /Fields entry means the widget tree owns the form.
        let field_id = document
            .add_object(dictionary! { "FT" => "Tx", "T" => Object::string_literal(b"x".to_vec()) });
        let root = document
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .unwrap();
        let catalog = document.get_dictionary_mut(root).unwrap();
        let acroform_id = catalog
            .get(b"AcroForm")
            .and_then(Object::as_reference)
            .unwrap();
        let acroform = document.get_dictionary_mut(acroform_id).unwrap();
        acroform.set("Fields", vec![Object::Reference(field_id)]);
        assert!(!page_is_xfa_fallback(&document, page_id));
    }

    const QR_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="QRCodeBarcode1" x="100pt" y="100pt" w="72pt" h="72pt" access="readOnly">
            <ui><barcode type="QRCode" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in" errorCorrectionLevel="1"/></ui>
            <value><text>1234567890</text></value>
          </field>
        </subform>
      </subform>
    </template>"#;

    fn path_ops(page: &XfaPageRender) -> Vec<(i64, i64, i64, i64)> {
        page.display_list
            .ops
            .iter()
            .filter_map(|op| match op {
                torcular_display::DrawOp::Path { bbox, .. }
                | torcular_display::DrawOp::GlyphPath { bbox, .. } => {
                    Some((bbox.left, bbox.bottom, bbox.right, bbox.top))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn qr_fixture_paints_a_module_grid_inside_the_field() {
        let (document, page_id) = document_with_template(
            QR_TEMPLATE,
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");

        // 10 numeric characters at level M fit QR version 1 (21 modules).
        let code = qr_code("1234567890", qr_ecc(Some(1))).expect("encode");
        assert_eq!(code.size(), 21, "version 1 is 21 modules wide");
        let dark = (0..code.size())
            .flat_map(|y| (0..code.size()).map(move |x| (x, y)))
            .filter(|&(x, y)| code.get_module(x, y))
            .count();
        assert!(dark > 0);

        let paths = path_ops(&page);
        assert_eq!(paths.len(), dark, "one path per dark module");
        // moduleWidth is 1.2 pt, truncated to pdfium's 1-point module.
        for (x0, y0, x1, y1) in &paths {
            assert_eq!(x1 - x0, 1_000_000, "one-point module: {x0}");
            assert_eq!(y1 - y0, 1_000_000, "one-point module: {y0}");
        }
        // The 21x21 symbol sits inside the 72 x 72 pt field.
        let left = paths.iter().map(|path| path.0).min().expect("min x");
        let bottom = paths.iter().map(|path| path.1).min().expect("min y");
        let right = paths.iter().map(|path| path.2).max().expect("max x");
        let top = paths.iter().map(|path| path.3).max().expect("max y");
        assert_eq!(right - left, 21_000_000);
        assert_eq!(top - bottom, 21_000_000);
    }

    #[test]
    fn empty_qr_value_paints_nothing() {
        let template = QR_TEMPLATE.replace(
            "<value><text>1234567890</text></value>",
            "<value><text></text></value>",
        );
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(
            path_ops(&page).is_empty(),
            "no barcode marks for an empty value"
        );
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("has no value")),
            "warnings: {:?}",
            page.warnings
        );
    }

    /// A Code 128 field: the 101-module "123456" symbol plus two ten-module
    /// quiet zones (121 modules) fits a 200pt-wide field at a 1pt module.
    fn code128_template(value: &str) -> String {
        QR_TEMPLATE
            .replace(
                "<field name=\"QRCodeBarcode1\"",
                "<field name=\"Code128Barcode1\"",
            )
            .replace(
                "x=\"100pt\" y=\"100pt\" w=\"72pt\" h=\"72pt\"",
                "x=\"100pt\" y=\"100pt\" w=\"200pt\" h=\"40pt\"",
            )
            .replace(
                r#"<ui><barcode type="QRCode" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in" errorCorrectionLevel="1"/></ui>"#,
                r#"<ui><barcode type="code128" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in"/></ui>"#,
            )
            .replace(
                "<value><text>1234567890</text></value>",
                &format!("<value><text>{value}</text></value>"),
            )
    }

    #[test]
    fn code128_fixture_paints_bars_inside_its_quiet_zone() {
        let template = code128_template("123456");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            page.warnings
        );

        let symbol = crate::xfa_code128::encode("123456").expect("encode");
        // The human-readable label adds a white strip and one glyph path
        // per character; bars are the only full-height 40pt paths.
        let paths: Vec<(i64, i64, i64, i64)> = path_ops(&page)
            .into_iter()
            .filter(|(_, y0, _, y1)| y1 - y0 == 40_000_000)
            .collect();
        assert_eq!(
            paths.len(),
            symbol.dark_modules(),
            "one path per dark module"
        );
        // moduleWidth is 1.2 pt, truncated to pdfium's 1-point module; the
        // bars run the full 40pt field height.
        for (x0, y0, x1, y1) in &paths {
            assert_eq!(x1 - x0, 1_000_000, "one-point bar: {x0}");
            assert_eq!(y1 - y0, 40_000_000, "full-height bar: {y0}");
        }
        // (200 - 121) / 2 = 39pt of integer padding, then the ten-module
        // quiet zone: the first bar starts 49pt into the field and the stop
        // bar ends 150pt in (101 modules later).
        let left = paths.iter().map(|path| path.0).min().expect("min x");
        let right = paths.iter().map(|path| path.2).max().expect("max x");
        // The subform sits at the contentArea's x=0.25in (18pt), so the field
        // starts at 118pt and the ink at 118 + 49 = 167pt.
        let field_left = 118_000_000;
        assert_eq!(left - field_left, 49_000_000, "quiet zone starts the ink");
        assert_eq!(right - left, 101_000_000, "symbol is 101 modules wide");
    }

    #[test]
    fn code128_fixture_with_a_too_narrow_field_warns_and_paints_nothing() {
        let template = code128_template("123456").replace(
            "x=\"100pt\" y=\"100pt\" w=\"200pt\" h=\"40pt\"",
            "x=\"100pt\" y=\"100pt\" w=\"100pt\" h=\"40pt\"",
        );
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(path_ops(&page).is_empty(), "no bars in a 100pt field");
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("Code128") && warning.contains("no symbol painted")),
            "warnings: {:?}",
            page.warnings
        );
    }

    /// The pdf417 variant of [QR_TEMPLATE]: same field box, the module sizes
    /// and level used by `barcode_test.pdf`.
    fn pdf417_template(value: &str) -> String {
        QR_TEMPLATE
            .replace(
                "<field name=\"QRCodeBarcode1\"",
                "<field name=\"PDF417BarCode1\"",
            )
            .replace(
                r#"type="QRCode" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in" errorCorrectionLevel="1""#,
                r#"type="pdf417" dataLength="100" moduleWidth="0.0133in"
                         moduleHeight="0.02661in" errorCorrectionLevel="5""#,
            )
            .replace("w=\"72pt\" h=\"72pt\"", "w=\"189pt\" h=\"72pt\"")
            .replace("<value><text>1234567890</text></value>", value)
    }

    #[test]
    fn pdf417_fixture_paints_a_module_grid_inside_the_field() {
        let template = pdf417_template("<value><text>1234567890</text></value>");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");

        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("not implemented")),
            "warnings: {:?}",
            page.warnings
        );
        let symbol =
            crate::xfa_pdf417::encode("1234567890", Some(5), 189, 72).expect("reference symbol");
        let paths = path_ops(&page);
        assert_eq!(
            paths.len(),
            symbol.dark_modules(),
            "one path per dark module"
        );
        assert!(paths.len() > 0, "PDF417 must paint marks");
        // moduleWidth 0.9576pt and moduleHeight 1.9159pt both truncate to the
        // 1-point default; the vertical module is row_scale points (pdfium's
        // height factor fills the field).
        for (x0, y0, x1, y1) in &paths {
            assert_eq!(x1 - x0, 1_000_000, "one-point module: {x0}");
            assert_eq!(
                y1 - y0,
                i64::from(symbol.row_scale) * 1_000_000,
                "row height: {y0}"
            );
        }
        // The chosen symbol fits the 189pt field; only the quiet zone may be
        // clipped on the horizontal axis.
        let left = paths.iter().map(|path| path.0).min().expect("min x");
        let bottom = paths.iter().map(|path| path.1).min().expect("min y");
        let right = paths.iter().map(|path| path.2).max().expect("max x");
        let top = paths.iter().map(|path| path.3).max().expect("max y");
        assert!(
            right - left <= i64::from(symbol.width) * 1_000_000,
            "symbol width fit: {left}..{right}"
        );
        assert!(
            top - bottom <= i64::from(symbol.height) * 1_000_000,
            "symbol height fit: {bottom}..{top}"
        );
    }

    #[test]
    fn empty_pdf417_value_paints_nothing() {
        let template = pdf417_template("<value><text></text></value>");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(path_ops(&page).is_empty());
        assert!(page
            .warnings
            .iter()
            .any(|warning| warning.contains("pdf417 barcode has no value")));
    }

    /// The dataMatrix variant of [QR_TEMPLATE]: same field box, the module
    /// size pdfium would use, and no errorCorrectionLevel (ECC 200 derives it
    /// from the symbol).
    fn datamatrix_template(value: &str) -> String {
        QR_TEMPLATE
            .replace(
                "<field name=\"QRCodeBarcode1\"",
                "<field name=\"DataMatrixBarCode1\"",
            )
            .replace(
                r#"type="QRCode" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in" errorCorrectionLevel="1""#,
                r#"type="dataMatrix" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in""#,
            )
            .replace("<value><text>1234567890</text></value>", value)
    }

    #[test]
    fn datamatrix_fixture_paints_a_module_grid_inside_the_field() {
        let template = datamatrix_template("<value><text>12345</text></value>");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");

        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("not implemented")),
            "warnings: {:?}",
            page.warnings
        );
        let symbol = crate::xfa_datamatrix::encode("12345", 70, 70).expect("reference symbol");
        assert_eq!((symbol.cols, symbol.rows), (10, 10));
        let paths = path_ops(&page);
        assert_eq!(
            paths.len(),
            symbol.dark_modules(),
            "one path per dark module"
        );
        // moduleWidth 1.2 pt truncates to pdfium's 1-point module.
        for (x0, y0, x1, y1) in &paths {
            assert_eq!(x1 - x0, 1_000_000, "one-point module: {x0}");
            assert_eq!(y1 - y0, 1_000_000, "one-point module: {y0}");
        }
        // The 10x10 symbol is centred with a one-module quiet zone; the solid
        // left column and bottom/right edges make the dark bbox the full
        // 10x10 symbol.
        let left = paths.iter().map(|path| path.0).min().expect("min x");
        let bottom = paths.iter().map(|path| path.1).min().expect("min y");
        let right = paths.iter().map(|path| path.2).max().expect("max x");
        let top = paths.iter().map(|path| path.3).max().expect("max y");
        assert_eq!(right - left, 10_000_000);
        assert_eq!(top - bottom, 10_000_000);
    }

    #[test]
    fn empty_datamatrix_value_paints_nothing() {
        let template = datamatrix_template("<value><text></text></value>");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(
            path_ops(&page).is_empty(),
            "no barcode marks for an empty value"
        );
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("dataMatrix barcode has no value")),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn layout_xfa_pages_continues_the_body_on_a_second_page() {
        let draws: String = (1..=10)
            .map(|index| {
                format!(
                    r#"<draw name="D{index}" w="180pt" h="20pt"><font size="10pt"/><value><text>L{index}</text></value></draw>"#
                )
            })
            .collect();
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>
                  <pageArea name="Page1">
                    <contentArea x="0pt" y="0pt" w="200pt" h="100pt"/>
                    <medium short="612pt" long="792pt"/>
                  </pageArea>
                </pageSet>
                <subform w="200pt" h="100pt">{draws}</subform>
              </subform>
            </template>"#
        );
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let pages = layout_xfa_pages(
            &document,
            page_id,
            &FontSearch::bundled(),
            false,
            true,
            false,
        )
        .expect("xfa pages");
        assert_eq!(pages.len(), 2);
        let texts = |page: &torcular_xfa::layout::XfaLayoutPage| {
            page.items
                .iter()
                .filter_map(|item| item.text.as_ref().map(|run| run.text.clone()))
                .collect::<Vec<String>>()
        };
        assert_eq!(texts(&pages[0]), vec!["L1", "L2", "L3", "L4", "L5"]);
        assert_eq!(texts(&pages[1]), vec!["L6", "L7", "L8", "L9", "L10"]);
    }

    #[test]
    fn pdf417_too_small_field_warns_instead_of_panicking() {
        let template = pdf417_template("<value><text>1234567890</text></value>")
            .replace("w=\"189pt\" h=\"72pt\"", "w=\"20pt\" h=\"8pt\"");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let page = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(path_ops(&page).is_empty());
        assert!(
            page.warnings.iter().any(|warning| {
                warning.contains("PDF417") && warning.contains("no symbol painted")
            }),
            "warnings: {:?}",
            page.warnings
        );
    }

    /// The pdfium xfa_image_edit fixture: a dynamic XFA page with an inline
    /// base64 mona_lisa.jpg (120x120 RGB).  The page has no /Contents, so add
    /// the "Please wait..." placeholder the fallback guard expects instead of
    /// relaxing that global predicate.  Fit places 120x120 into the 425x80
    /// field as 80x80 at (18, 694) in user space -> pixels (18,18)-(97,97).
    #[test]
    fn paints_inline_jpeg_image_at_the_fit_rect() {
        let input = torcular_syntax::PdfFile::from_bytes(
            include_bytes!("../tests/fixtures/xfa_image_edit.pdf").to_vec(),
        );
        let mut document = input.document().expect("fixture document");
        let page_id = *document.get_pages().values().next().expect("one page");
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        document
            .get_dictionary_mut(page_id)
            .expect("page")
            .set("Contents", Object::Reference(content_id));

        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");

        let (bbox, image) = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { bbox, image, .. } => Some((*bbox, image.clone())),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.width, 120);
        assert_eq!(image.height, 120);
        assert_eq!(image.bits_per_component, 8);
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.filter, ImageFilter::Dct);
        assert_eq!(image.data.len(), 6167);
        // 80x80 at (18, 694) in PDF user space (micro-points).
        assert_eq!(
            bbox,
            Rect::new(18_000_000, 694_000_000, 98_000_000, 774_000_000)
        );

        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 612.0,
            height: 792.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&render.display_list, &viewport).expect("renders");
        let width = pixmap.width() as usize;
        let height = pixmap.height() as usize;
        assert_eq!((width, height), (612, 792));
        let data = pixmap.data();

        // Non-white bounds: exactly the 80x80 image, with no spill.
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
        for y in 0..height {
            for x in 0..width {
                let pixel = &data[(y * width + x) * 4..][..3];
                if pixel.iter().any(|channel| *channel < 250) {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        assert_eq!((min_x, min_y, max_x, max_y), (18, 18, 97, 97));

        // Against pdfium's AGG golden, over the crop and the whole page.
        let golden_path = format!(
            "{}/../../../refs/engines/pdfium/testing/resources/embedder_tests/xfa_image_edit_agg.png",
            env!("CARGO_MANIFEST_DIR")
        );
        let Ok(golden_bytes) = std::fs::read(&golden_path) else {
            return;
        };
        let decoder = png::Decoder::new(std::io::Cursor::new(golden_bytes));
        let mut reader = decoder.read_info().expect("golden info");
        let mut buffer = vec![0; reader.output_buffer_size().expect("golden size")];
        let info = reader.next_frame(&mut buffer).expect("golden frame");
        let golden = &buffer[..info.buffer_size()];
        assert_eq!((info.width as usize, info.height as usize), (612, 792));
        let channels = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            other => panic!("unexpected golden colour type {other:?}"),
        };

        let mut full_diff = 0u64;
        let mut crop_diff = 0u64;
        let mut crop_samples = 0u64;
        for y in 0..792 {
            for x in 0..612 {
                for channel in 0..3 {
                    let ours = i32::from(data[(y * 612 + x) * 4 + channel]);
                    let reference = i32::from(golden[(y * 612 + x) * channels + channel]);
                    let diff = u64::from((ours - reference).unsigned_abs());
                    full_diff += diff;
                    if (18..98).contains(&x) && (18..98).contains(&y) {
                        crop_diff += diff;
                        crop_samples += 1;
                    }
                }
            }
        }
        let full_mae = full_diff as f64 / (612.0 * 792.0 * 3.0 * 255.0);
        let crop_mae = crop_diff as f64 / (crop_samples as f64 * 255.0);
        eprintln!("xfa image: full MAE {full_mae:.8}, crop MAE {crop_mae:.8}");
        // The AGG golden and this render resample the 120x120 JPEG to 80x80
        // through the same pdfium stretch engine; both agree to well under a
        // thousandth of a level over the crop.
        assert!(full_mae < 0.001, "full-page MAE {full_mae:.8}");
        assert!(crop_mae < 0.005, "crop MAE {crop_mae:.8}");
    }

    /// Rewrites the fixture's `aspect="fit"` image as a width-scaled,
    /// centre/middle image and paints it: the draw matrix must match the
    /// writer's `image_ops` rectangle (425x425 at 18,521.5) while the bbox
    /// reports the part the 694..774 frame clip shows.
    #[test]
    fn paints_width_image_with_centred_alignment_and_frame_clip() {
        let file = torcular_syntax::PdfFile::from_bytes(
            include_bytes!("../tests/fixtures/xfa_image_edit.pdf").to_vec(),
        );
        let source = file.document().expect("fixture document");
        let template = XfaForm::from_document(&source)
            .expect("xfa packets")
            .expect("xfa form")
            .packet("template")
            .expect("template packet")
            .to_string();
        let patched = template.replace(
            r#"<image contentType="image/jpg">"#,
            r#"<image contentType="image/jpg" aspect="width" hAlign="center" vAlign="middle">"#,
        );
        assert_ne!(patched, template, "fixture carries the image element");
        let (document, page_id) =
            document_with_template(&patched, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        // The overflowing image is nested under its frame clip.
        fn find_image(ops: &[torcular_display::DrawOp]) -> Option<(Rect, [f32; 6])> {
            for op in ops {
                match op {
                    torcular_display::DrawOp::Image { bbox, matrix, .. } => {
                        return Some((*bbox, *matrix))
                    }
                    torcular_display::DrawOp::Clip { ops, .. } => {
                        if let Some(found) = find_image(ops) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let (bbox, matrix) = find_image(&render.display_list.ops).expect("image op");
        // Visible area is exactly the 425x80 frame (18,694)-(443,774).
        assert_eq!(
            bbox,
            Rect::new(18_000_000, 694_000_000, 443_000_000, 774_000_000)
        );
        assert!((matrix[0] - 425.0).abs() < 1e-3, "matrix {matrix:?}");
        assert!((matrix[3] - 425.0).abs() < 1e-3, "matrix {matrix:?}");
        assert!((matrix[4] - 18.0).abs() < 1e-3, "matrix {matrix:?}");
        assert!((matrix[5] - 521.5).abs() < 1e-3, "matrix {matrix:?}");
    }

    // A 2x2 8-bit RGBA PNG.  Top row: red at alpha 0, blue at alpha 255.
    // Bottom row: green at alpha 128, yellow at alpha 0.  The three alpha
    // classes (transparent, half, opaque) pin the SMask compositing path.
    const PNG_RGBA_2X2: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAFElEQVR4nGP4zwAC/4HUf4YGEAUANl4GewhMaNgAAAAASUVORK5CYII=";

    fn png_image_template(base64: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="18pt" y="18pt" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="ImageField" x="18pt" y="18pt" w="80pt" h="80pt">
            <ui><imageEdit data="embed"/></ui>
            <value><image contentType="image/png" aspect="fit" transferEncoding="base64">{base64}</image></value>
          </field>
        </subform>
      </subform>
    </template>"#
        )
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn paints_rgba_png_with_a_gray_smask_and_blends_alpha() {
        let (document, page_id) = document_with_template(
            &png_image_template(PNG_RGBA_2X2),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");

        let (bbox, image) = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { bbox, image, .. } => Some((*bbox, image.clone())),
                _ => None,
            })
            .expect("image op");
        // The base plane is raw RGB; the alpha strip is a separate gray plane.
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 2);
        assert_eq!(image.bits_per_component, 8);
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.filter, ImageFilter::Raw);
        assert_eq!(
            image.data.as_slice(),
            &[255u8, 0, 0, 0, 0, 255, 0, 255, 0, 255, 255, 0]
        );
        let smask = image.smask.as_ref().expect("PNG alpha smask");
        assert_eq!(smask.width, 2);
        assert_eq!(smask.height, 2);
        assert_eq!(smask.bits_per_component, 8);
        assert_eq!(smask.color_space, ImageColorSpace::Gray);
        assert_eq!(smask.filter, ImageFilter::Raw);
        assert_eq!(smask.data.as_slice(), &[0u8, 255, 128, 0]);

        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 612.0,
            height: 792.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&render.display_list, &viewport).expect("renders");
        let width = pixmap.width() as usize;
        let height = pixmap.height() as usize;
        let data = pixmap.data();
        let sample = |user_x: f64, user_y: f64| -> [u8; 3] {
            let x = user_x.round() as usize;
            let y = (height as f64 - user_y).round() as usize;
            let pixel = &data[(y * width + x) * 4..][..3];
            [pixel[0], pixel[1], pixel[2]]
        };
        let left = bbox.left as f64 / 1e6;
        let right = bbox.right as f64 / 1e6;
        let top = bbox.top as f64 / 1e6;
        let bottom = bbox.bottom as f64 / 1e6;
        let xl = left + (right - left) / 4.0;
        let xr = left + 3.0 * (right - left) / 4.0;
        let yt = top - (top - bottom) / 4.0;
        let yb = top - 3.0 * (top - bottom) / 4.0;
        let near = |actual: [u8; 3], expected: [u8; 3]| {
            for channel in 0..3 {
                let diff = i32::from(actual[channel]) - i32::from(expected[channel]);
                assert!(
                    diff.abs() <= 3,
                    "pixel {actual:?} is not near {expected:?} (channel {channel})"
                );
            }
        };
        // alpha 0 paints nothing -> page white.
        near(sample(xl, yt), [255, 255, 255]);
        // alpha 255 paints the source colour straight.
        near(sample(xr, yt), [0, 0, 255]);
        // alpha 128 blends green over white: 0*128/255+255*127/255 ~= 127.
        near(sample(xl, yb), [127, 255, 127]);
        // The second transparent source pixel also leaves the page white.
        near(sample(xr, yb), [255, 255, 255]);
    }

    /// Base64 encoder for the image fixtures; the template path only accepts
    /// `transferEncoding="base64"`.
    fn base64(data: &[u8]) -> String {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(TABLE[(n >> 18) as usize & 63] as char);
            out.push(TABLE[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    #[cfg(any(feature = "image-bmp", feature = "image-gif"))]
    fn raster_image_template(content_type: &str, data: &[u8]) -> String {
        png_image_template(&base64(data)).replace("image/png", content_type)
    }

    /// The 4x4 RGB sample order shared by the BMP and palette TIFF fixtures.
    #[cfg(feature = "image-bmp")]
    const RGB_4X4_SAMPLES: [u8; 48] = [
        255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 128, 128, 128, 255,
        255, 255, 0, 0, 0, 64, 32, 16, 16, 32, 64, 200, 100, 50, 10, 20, 30, 40, 50, 60, 70, 80,
        90, 100, 110, 120,
    ];

    #[test]
    fn paints_inline_jpeg_with_embedded_icc_profile() {
        let data = include_bytes!("../../torcular-render/tests/fixtures/embedded-icc-gray.jpg");
        let template = png_image_template(&base64(data)).replace("image/png", "image/jpeg");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert!(image.icc.is_some(), "embedded JPEG ICC profile is attached");
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn paints_inline_tiff_with_embedded_icc_profile() {
        let data = include_bytes!("../tests/fixtures/xfa_image/gray8_icc.tif");
        let template = png_image_template(&base64(data)).replace("image/png", "image/tiff");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert!(image.icc.is_some(), "embedded TIFF ICC profile is attached");
    }

    #[test]
    fn paints_inline_cmyk_jpeg_as_cmyk_dct() {
        let data = include_bytes!("../tests/fixtures/xfa_image/cmyk.jpg");
        let template = png_image_template(&base64(data)).replace("image/png", "image/jpeg");
        let (document, page_id) =
            document_with_template(&template, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Cmyk);
        assert_eq!(image.filter, ImageFilter::Dct);
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.data.as_slice(), &data[..]);
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 612.0,
            height: 792.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&render.display_list, &viewport).expect("renders");
        let width = pixmap.width() as usize;
        let height = pixmap.height() as usize;
        let pixel = |x: usize, y: usize| -> [u8; 3] {
            let data = pixmap.data();
            let offset = (y * width + x) * 4;
            [data[offset], data[offset + 1], data[offset + 2]]
        };
        assert!(pixel(20, 792 - 20)[0] > 200, "red pixel");
        assert!(pixel(80, 792 - 20)[1] > 200, "green pixel");
        assert!(pixel(20, 792 - 80)[2] > 200, "blue pixel");
        assert!(pixel(80, 792 - 80).iter().all(|c| *c > 200), "white pixel");
    }

    #[cfg(feature = "image-bmp")]
    #[test]
    fn paints_bmp_as_raw_rgb() {
        let data = include_bytes!("../tests/fixtures/xfa_image/rgb24.bmp");
        let (document, page_id) = document_with_template(
            &raster_image_template("image/bmp", data),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(image.filter, ImageFilter::Raw);
        assert_eq!((image.width, image.height), (4, 4));
        assert_eq!(image.data.as_slice(), &RGB_4X4_SAMPLES[..]);
        assert!(image.smask.is_none(), "an opaque BMP needs no /SMask");
    }

    #[cfg(feature = "image-gif")]
    #[test]
    fn paints_gif_with_a_gray_smask() {
        let data = include_bytes!("../tests/fixtures/xfa_image/rgb.gif");
        let (document, page_id) = document_with_template(
            &raster_image_template("image/gif", data),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!((image.width, image.height), (4, 4));
        let smask = image.smask.as_ref().expect("GIF transparency smask");
        assert_eq!(smask.color_space, ImageColorSpace::Gray);
        assert_eq!(
            smask.data.as_slice(),
            &[255u8, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255]
        );
    }

    // A 2x2 8-bit indexed PNG: palette red/green, indices 0,1 per row, with
    // a tRNS chunk making palette entry 0 transparent.
    #[cfg(feature = "image-png")]
    const PNG_INDEXED_TRNS_2X2: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAMAAABFaP0WAAAABlBMVEX/AAAA/wDSh+9xAAAAAnRSTlMA/1uRIrUAAAAOSURBVHicY2BgZGBgBAAACwADUil4jwAAAABJRU5ErkJggg==";

    // A 2x2 4-bit grayscale PNG: 0 and 255 on the top row, 136 on the bottom.
    #[cfg(feature = "image-png")]
    const PNG_GRAY4_2X2: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACBAAAAACSLb/5AAAADElEQVR4nGPgZ+gAAAC5AJhlK9M1AAAAAElFTkSuQmCC";

    #[cfg(feature = "image-png")]
    #[test]
    fn paints_indexed_png_by_expanding_its_palette() {
        let (document, page_id) = document_with_template(
            &png_image_template(PNG_INDEXED_TRNS_2X2),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.color_space, ImageColorSpace::Rgb);
        assert_eq!(
            image.data.as_slice(),
            &[255u8, 0, 0, 0, 255, 0, 255, 0, 0, 0, 255, 0]
        );
        // The tRNS entry for index 0 becomes an alpha channel; index 1 is
        // opaque.  The mask is kept because it is not fully opaque.
        let smask = image.smask.as_ref().expect("tRNS alpha smask");
        assert_eq!(smask.color_space, ImageColorSpace::Gray);
        assert_eq!(smask.data.as_slice(), &[0u8, 255, 0, 255]);
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn paints_four_bit_grayscale_png_at_eight_bits() {
        let (document, page_id) = document_with_template(
            &png_image_template(PNG_GRAY4_2X2),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let image = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("image op");
        assert_eq!(image.bits_per_component, 8);
        assert_eq!(image.color_space, ImageColorSpace::Gray);
        assert_eq!(image.data.as_slice(), &[0u8, 255, 136, 136]);
        assert!(image.smask.is_none(), "no alpha channel in the source");
    }

    #[cfg(not(feature = "image-png"))]
    #[test]
    fn png_image_without_feature_warns_and_paints_nothing() {
        let (document, page_id) = document_with_template(
            &png_image_template(PNG_RGBA_2X2),
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        assert!(
            !render
                .display_list
                .ops
                .iter()
                .any(|op| matches!(op, torcular_display::DrawOp::Image { .. })),
            "PNG without the feature must paint no image"
        );
        assert!(
            render
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")
                    && warning.contains("requires the image-png feature")),
            "expected the feature gate warning: {:?}",
            render.warnings
        );
    }

    // 2x2 red placeholder (template) vs 4x4 blue image (form packet).
    const PLACEHOLDER_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAACAAIDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD50ooor8MP9Uz/2Q==";
    const FORM_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAAEAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD896KKK/1TPhz/2Q==";

    fn decode_b64(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0;
        for ch in text.bytes() {
            let value = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a' + 26,
                b'0'..=b'9' => ch - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                _ => continue,
            } as u32;
            acc = (acc << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1u32 << bits) - 1;
            }
        }
        out
    }

    #[test]
    fn script_updates_paint_controls_draws_and_one_repeated_instance() {
        const UPDATED_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0" y="0" w="400pt" h="400pt"/>
            <medium short="400pt" long="400pt"/>
          </pageArea>
        </pageSet>
        <subform name="body" x="0" y="0" w="400pt" h="400pt">
          <draw name="Label" x="10pt" y="10pt" w="180pt" h="18pt">
            <font typeface="Helvetica"/>
            <value><text>old label</text></value>
          </draw>
          <field name="Check" x="10pt" y="35pt" w="40pt" h="16pt">
            <ui><checkButton><border><edge stroke="lowered"/></border></checkButton></ui>
            <value><integer>0</integer></value>
            <items><integer>1</integer><integer>0</integer></items>
          </field>
          <field name="List" x="10pt" y="60pt" w="80pt" h="45pt">
            <ui><choiceList open="always"><border><edge stroke="lowered"/></border></choiceList></ui>
            <value><text>a</text></value>
            <items><text>a</text><text>b</text></items>
          </field>
          <subform name="Items" layout="tb" x="10pt" y="115pt" w="180pt">
            <occur initial="2" max="-1"/>
            <field name="V" x="0pt" y="0pt" w="100pt" h="16pt">
              <ui><textEdit/></ui><font typeface="Helvetica"/>
              <value><text>old</text></value>
            </field>
          </subform>
        </subform>
      </subform>
    </template>"#;
        let (document, page_id) = document_with_template(
            UPDATED_TEMPLATE,
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let updates = [
            XfaFieldValue {
                path: "form1.body.Label".to_string(),
                value: "scripted label".to_string(),
            },
            XfaFieldValue {
                path: "form1.body.Check".to_string(),
                value: "1".to_string(),
            },
            XfaFieldValue {
                path: "form1.body.List".to_string(),
                value: "b".to_string(),
            },
            XfaFieldValue {
                path: "form1.body.Items[1].V".to_string(),
                value: "second".to_string(),
            },
        ];
        let render = layout_xfa_page_with_updates(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            &updates,
        )
        .expect("layout")
        .expect("xfa page");
        let texts: Vec<String> = render
            .layout
            .text_items()
            .iter()
            .map(|item| item.text.clone())
            .collect();
        assert!(texts.contains(&"scripted label".to_string()), "{texts:?}");
        assert!(texts.contains(&"b".to_string()), "{texts:?}");
        assert!(texts.contains(&"old".to_string()), "{texts:?}");
        assert!(texts.contains(&"second".to_string()), "{texts:?}");
        assert!(!texts.contains(&"old label".to_string()), "{texts:?}");
        assert!(!render.display_list.ops.is_empty());
    }

    #[test]
    fn runtime_instance_updates_change_repeated_subform_count() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0" y="0" w="400pt" h="400pt"/>
            <medium short="400pt" long="400pt"/>
          </pageArea>
        </pageSet>
        <subform name="body" x="0" y="0" w="400pt" h="400pt">
          <subform name="Items" layout="tb" x="10pt" y="20pt" w="180pt">
            <occur max="-1"/>
            <field name="V" x="0pt" y="0pt" w="100pt" h="16pt">
              <ui><textEdit/></ui><font typeface="Helvetica"/>
              <value><text>row</text></value>
            </field>
          </subform>
        </subform>
      </subform>
    </template>"#;
        let (document, page_id) =
            document_with_template(TEMPLATE, b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET");
        let instances = [XfaInstanceUpdate {
            path: "form1.body.Items".to_string(),
            count: 3,
        }];
        let render = layout_xfa_page_with_updates_and_instances(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            &[],
            &instances,
        )
        .expect("layout")
        .expect("xfa page");
        let rows = render
            .layout
            .text_items()
            .iter()
            .filter(|item| item.text == "row")
            .count();
        assert_eq!(rows, 3);
    }

    #[test]
    fn script_updates_do_not_leak_between_same_named_fields() {
        const COLLIDING_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0" y="0" w="400pt" h="400pt"/>
            <medium short="400pt" long="400pt"/>
          </pageArea>
        </pageSet>
        <subform name="body" x="0" y="0" w="400pt" h="400pt">
          <subform name="Left" x="10pt" y="20pt" w="180pt" h="20pt">
            <field name="A" x="0pt" y="0pt" w="100pt" h="16pt">
              <ui><textEdit/></ui><font typeface="Helvetica"/>
              <value><text>left-old</text></value>
            </field>
          </subform>
          <subform name="Right" x="10pt" y="50pt" w="180pt" h="20pt">
            <field name="A" x="0pt" y="0pt" w="100pt" h="16pt">
              <ui><textEdit/></ui><font typeface="Helvetica"/>
              <value><text>right-old</text></value>
            </field>
          </subform>
        </subform>
      </subform>
    </template>"#;
        let (document, page_id) = document_with_template(
            COLLIDING_TEMPLATE,
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET",
        );
        let updates = [XfaFieldValue {
            path: "form1.body.Right.A".to_string(),
            value: "right-scripted".to_string(),
        }];
        let render = layout_xfa_page_with_updates(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            &updates,
        )
        .expect("layout")
        .expect("xfa page");
        let texts: Vec<String> = render
            .layout
            .text_items()
            .iter()
            .map(|item| item.text.clone())
            .collect();
        assert!(texts.contains(&"left-old".to_string()), "{texts:?}");
        assert!(texts.contains(&"right-scripted".to_string()), "{texts:?}");
        assert!(!texts.contains(&"right-old".to_string()), "{texts:?}");
    }

    fn document_with_form_packet(template: &str, form_xml: &str) -> (Document, ObjectId) {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {},
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let template_id =
            document.add_object(Stream::new(dictionary! {}, template.as_bytes().to_vec()));
        let form_id =
            document.add_object(Stream::new(dictionary! {}, form_xml.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Reference(template_id),
                Object::string_literal(b"form".to_vec()),
                Object::Reference(form_id),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        (document, page_id)
    }

    #[test]
    fn form_packet_image_is_painted_instead_of_the_template_placeholder() {
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet><pageArea name="Page1"><contentArea x="18pt" y="18pt" w="576pt" h="756pt"/><medium short="612pt" long="792pt"/></pageArea></pageSet>
        <subform w="576pt" h="756pt">
          <field name="Photo" x="0pt" y="0pt" w="100pt" h="100pt">
            <ui><imageEdit data="embed"/></ui>
            <value><image contentType="image/jpeg" aspect="fit">{ph}</image></value>
          </field>
        </subform>
      </subform>
    </template>"#,
            ph = PLACEHOLDER_JPEG_B64,
        );
        let form_xml = format!(
            r#"<form xmlns="http://www.xfa.org/schema/xfa-form/2.6/">
      <form1><Photo><value><image contentType="image/jpeg" transferEncoding="base64">{fm}</image></value></Photo></form1>
    </form>"#,
            fm = FORM_JPEG_B64,
        );
        let (document, page_id) = document_with_form_packet(&template, &form_xml);
        let render = layout_xfa_page(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let (_bbox, image) = render
            .display_list
            .ops
            .iter()
            .find_map(|op| match op {
                torcular_display::DrawOp::Image { bbox, image, .. } => Some((*bbox, image.clone())),
                _ => None,
            })
            .expect("image op");
        let expected = decode_b64(FORM_JPEG_B64);
        assert_eq!(image.width, 4, "the form packet's 4x4 JPEG wins");
        assert_eq!(image.height, 4);
        assert_eq!(image.filter, ImageFilter::Dct);
        assert_eq!(expected.len(), 634);
        assert_eq!(
            image.data.as_slice(),
            expected.as_slice(),
            "painted bytes are the form JPEG"
        );

        // Rasterise: the centre of the image is the form's blue, not the
        // template placeholder's red.
        let viewport = torcular_render::Viewport {
            x: 0.0,
            y: 0.0,
            width: 612.0,
            height: 792.0,
            scale: 1.0,
            rotate: 0,
        };
        let pixmap = torcular_render::render(&render.display_list, &viewport).expect("renders");
        let data = pixmap.data();
        let at = |x: usize, y: usize| -> [u8; 3] {
            let i = (y * pixmap.width() as usize + x) * 4;
            [data[i], data[i + 1], data[i + 2]]
        };
        let center = at(68, 68); // 100x100 image at pixels (18,18)-(117,117)
        assert!(
            center[2] > 150 && center[0] < 100,
            "expected blue form pixel, got {center:?}"
        );
    }

    fn document_with_packets(template: &str, datasets: &str) -> (Document, ObjectId) {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {},
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let template_id =
            document.add_object(Stream::new(dictionary! {}, template.as_bytes().to_vec()));
        let datasets_id =
            document.add_object(Stream::new(dictionary! {}, datasets.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Reference(template_id),
                Object::string_literal(b"datasets".to_vec()),
                Object::Reference(datasets_id),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        (document, page_id)
    }

    #[test]
    fn written_field_updates_render_from_the_saved_xfa_packets() {
        const SAVED_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="Page1">
                <contentArea x="0" y="0" w="400pt" h="400pt"/>
                <medium short="400pt" long="400pt"/>
              </pageArea>
            </pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <field name="A" x="10pt" y="10pt" w="180pt" h="18pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old A</text></value>
              </field>
              <subform name="Items" layout="tb" x="10pt" y="40pt" w="180pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="0pt" y="0pt" w="100pt" h="16pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old V</text></value>
                </field>
              </subform>
            </subform>
          </subform>
        </template>"#;
        const SAVED_DATASETS: &str = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
          <xfa:data><form1><body>
            <A>data A</A>
            <Items><V>one</V></Items>
            <Items><V>two</V></Items>
          </body></form1></xfa:data>
        </xfa:datasets>"#;
        let (mut document, page_id) = document_with_packets(SAVED_TEMPLATE, SAVED_DATASETS);
        let report = torcular_xfa::write_field_updates(
            &mut document,
            &[
                torcular_xfa::XfaFieldValue {
                    path: "form1.body.A".to_string(),
                    value: "saved A".to_string(),
                },
                torcular_xfa::XfaFieldValue {
                    path: "form1.body.Items[1].V".to_string(),
                    value: "second".to_string(),
                },
            ],
        )
        .expect("writeback")
        .expect("xfa packets");
        assert_eq!(report.datasets.len(), 2);
        assert_eq!(report.template.len(), 1);

        let render = layout_xfa_page_with_datasets(
            &document,
            page_id,
            1,
            &PageBox::default(),
            &FontSearch::bundled(),
            true,
            true,
        )
        .expect("layout")
        .expect("xfa page");
        let texts: Vec<String> = render
            .layout
            .text_items()
            .iter()
            .map(|item| item.text.clone())
            .collect();
        assert!(texts.contains(&"saved A".to_string()), "{texts:?}");
        assert!(texts.contains(&"one".to_string()), "{texts:?}");
        assert!(texts.contains(&"second".to_string()), "{texts:?}");
        assert!(!texts.contains(&"data A".to_string()), "{texts:?}");
        assert!(!texts.contains(&"two".to_string()), "{texts:?}");
        assert!(!texts.contains(&"old A".to_string()), "{texts:?}");
    }
}
