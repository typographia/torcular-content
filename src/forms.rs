//! AcroForm field enumeration (read-only).
//!
//! Filling, appearance regeneration and XFA are separate features.  This module
//! resolves the field tree, inherited `/FT`/`/Ff` values and widget rectangles
//! so a reader can list or inspect form fields.

use std::collections::BTreeMap;

use torcular_layout::Rect;
use torcular_syntax::{Dictionary, Document, Object, ObjectId};

use crate::forms_support::{FormPages, string_value};
use crate::metadata::decode_pdf_string;
use crate::to_micro;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Text,
    Button,
    Choice,
    Signature,
    Unknown,
}

impl FieldType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Button => "button",
            Self::Choice => "choice",
            Self::Signature => "signature",
            Self::Unknown => "unknown",
        }
    }
}

/// JavaScript entries from the field's additional-actions dictionary
/// (`/AA`).  They are kept as source text: executing them is the job of a
/// JS provider (`torcular-js`), never of the content crate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldActions {
    /// `/AA /C` — recalculate dependent fields.
    pub calculate: Option<String>,
    /// `/AA /F` — format the value for display.
    pub format: Option<String>,
    /// `/AA /V` — validate a committed value.
    pub validate: Option<String>,
    /// `/AA /K` — keystroke filter.
    pub keystroke: Option<String>,
}

impl FieldActions {
    pub fn is_empty(&self) -> bool {
        self.calculate.is_none()
            && self.format.is_none()
            && self.validate.is_none()
            && self.keystroke.is_none()
    }
}

/// One `/Opt` entry: the export value and the display label.  A plain string
/// option supplies the same text for both (pdf.js annotation.js:3940-3965).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    pub export: String,
    pub display: String,
}

/// One widget control of a field (radio groups and checkboxes have one per
/// choice; a text field normally has one).
#[derive(Clone, Debug, PartialEq)]
pub struct FormWidget {
    pub rect: Option<Rect>,
    /// 1-based page carrying this widget, when resolved.
    pub page: Option<u32>,
    /// `/AP /N` on-state name (the export value when `/Opt` is absent).
    pub on_state: Option<String>,
    /// `/AS` current appearance state.
    pub current_state: Option<String>,
    /// Annotation `/F` flags on this widget dictionary, when present.
    pub annotation_flags: Option<u32>,
    pub text_color: Option<[f32; 3]>,
    pub fill_color: Option<[f32; 3]>,
    pub border_color: Option<[f32; 3]>,
    pub border_width: Option<f32>,
    pub border_style: Option<String>,
    /// Normalized `/MK /R` widget rotation (0, 90, 180, 270).
    pub rotation: Option<i64>,
    pub caption: Option<String>,
    pub rollover_caption: Option<String>,
    pub down_caption: Option<String>,
    pub icon: Option<String>,
    pub rollover_icon: Option<String>,
    pub down_icon: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormField {
    /// Fully qualified field name (`parent.child`).
    pub name: String,
    pub field_type: FieldType,
    /// `/TU` alternate user-facing field name.
    pub user_name: Option<String>,
    /// `/TM` mapping name used when submitting form data.
    pub submit_name: Option<String>,
    /// The effective value: `/V`, else `/DV`, else a non-authoritative XFA
    /// datasets node (pdf.js annotation.js:1975-2005).
    pub value: Option<String>,
    /// `/DV` (inherited).
    pub default_value: Option<String>,
    /// /RV (inherited): the rich-text value as an XML fragment.
    pub rich_text: Option<String>,
    /// Choice options from `/Opt`; the export values, one per entry.
    pub options: Vec<String>,
    /// Display labels parallel to [`Self::options`] (`/Opt` pairs).
    pub option_labels: Vec<String>,
    /// Valid `/I` entries, zero-based into `/Opt`.  When non-empty these
    /// outrank `/V` (pdf.js annotation.js:3966-3985).
    pub selected_indices: Vec<usize>,
    /// `/TI` — the first visible list row.
    pub top_index: usize,
    /// `/Ff` bit 17 (Combo) on a `/Ch` field.
    pub choice_is_combo: bool,
    /// `/Ff` bit 21 (MultiSelect) on a `/Ch` field.
    pub choice_is_multi: bool,
    /// Widget rectangle, when the field has one.
    pub rect: Option<Rect>,
    /// 1-based page carrying the widget, when it can be resolved (`/P` or the
    /// page's `/Annots`).  A viewer uses it to overlay the field.
    pub page: Option<u32>,
    /// Widget controls with their own rect/page/button states.
    pub widgets: Vec<FormWidget>,
    pub flags: u32,
    pub read_only: bool,
    pub required: bool,
    /// Additional-actions scripts (`/AA`), if any.
    pub actions: FieldActions,
    /// The activation action's object id (`/A`): a `/SubmitForm` action
    /// rides here for button fields (ISO 32000-1 Table 201).
    pub activate_action: Option<ObjectId>,
    /// Indirect object carrying the field dictionary (absent for a direct
    /// dictionary).  Calculation-order lookups compare this id.
    pub object_id: Option<ObjectId>,
    /// Inherited `/DA`.
    pub default_appearance: Option<String>,
    /// Inherited `/Q` text alignment (0 left, 1 centre, 2 right).
    pub alignment: Option<i64>,
    /// Inherited `/MaxLen`, also accepted on a widget kid.
    pub max_len: Option<usize>,
    /// Explicit `/BS /W` or `/Border[2]` border width in points.
    pub border_width: Option<f32>,
    /// Canonical `/BS /S` border style (`solid`, `dashed`, `beveled`,
    /// `inset`, `underline`); `None` without a border dictionary/array.
    pub border_style: Option<String>,
    /// Text colour from inherited `/DA` (`g`/`rg`/`k`), normalized to RGB.
    pub text_color: Option<[f32; 3]>,
    /// Widget background colour from `/MK /BG`.
    pub fill_color: Option<[f32; 3]>,
    /// Widget border colour from `/MK /BC`.
    pub border_color: Option<[f32; 3]>,
}

impl FormField {
    /// `/Ff` bit 16 — a push button has no value and never calculates.
    pub fn is_push_button(&self) -> bool {
        self.field_type == FieldType::Button && self.flags & (1 << 16) != 0
    }

    /// A list box is the `/Ch` field without the Combo bit.
    pub fn is_list_box(&self) -> bool {
        self.field_type == FieldType::Choice && !self.choice_is_combo
    }
}

/// One AcroForm signature field and, when signed, the metadata a reader can
/// present without performing cryptographic verification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureField {
    /// Fully qualified field name.
    pub name: String,
    /// /V is a signature dictionary (not merely a blank signature field).
    pub signed: bool,
    /// /SubFilter, e.g. adbe.pkcs7.detached or ETSI.CAdES.detached.
    pub sub_filter: Option<String>,
    /// /Filter, e.g. Adobe.PPKLite.
    pub filter: Option<String>,
    /// /ByteRange in file order: [offset length offset length].
    pub byte_range: Vec<i64>,
    /// /Name from the signature dictionary.
    pub signer_name: Option<String>,
    /// /M, the signing time as written in the dictionary.
    pub signing_time: Option<String>,
    /// /Reason.
    pub reason: Option<String>,
    /// /Location.
    pub location: Option<String>,
    /// /ContactInfo.
    pub contact_info: Option<String>,
    /// Raw byte length of /Contents (the PKCS#7 blob).
    pub contents_len: usize,
    /// Raw /Contents bytes (DER/BER or ASCII hex as stored by the producer).
    pub contents: Vec<u8>,
}

/// True when byte_range is a well-formed pair list covering 0..file_len
/// without gaps or overlaps.  The signature bytes themselves are the one gap
/// between the pairs; this checks only the declared range structure.
pub fn byte_range_covers_document(byte_range: &[i64], file_len: u64) -> bool {
    if byte_range.len() < 4 || byte_range.len() % 2 != 0 {
        return false;
    }
    let mut cursor = 0i64;
    for pair in byte_range.chunks_exact(2) {
        let (offset, length) = (pair[0], pair[1]);
        if offset < 0 || length <= 0 || offset < cursor {
            return false;
        }
        cursor = match offset.checked_add(length) {
            Some(next) => next,
            None => return false,
        };
        if cursor as u64 > file_len {
            return false;
        }
    }
    cursor <= file_len as i64
}

/// Signature fields in document order.  Cryptographic verification is
/// deliberately not attempted here; this is the reader-facing inventory
/// (signed/unsigned, range, filter, signer metadata).
pub fn document_signatures(document: &Document) -> Vec<SignatureField> {
    let mut signatures = Vec::new();
    for field in document_form_fields(document) {
        if field.field_type != FieldType::Signature {
            continue;
        }
        let mut info = SignatureField {
            name: field.name.clone(),
            ..SignatureField::default()
        };
        if let Some(dict) = field
            .object_id
            .and_then(|id| document.get_dictionary(id).ok())
        {
            if let Ok(value) = dict.get_deref(b"V", document) {
                if let Some(signature) = value.as_dict().ok() {
                    info.signed = true;
                    info.sub_filter = name_string(signature, b"SubFilter");
                    info.filter = name_string(signature, b"Filter");
                    info.byte_range = signature
                        .get_deref(b"ByteRange", document)
                        .ok()
                        .and_then(|object| object.as_array().ok())
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(|value| {
                                    document
                                        .dereference(value)
                                        .ok()
                                        .and_then(|(_, value)| value.as_i64().ok())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    info.signer_name = signature_text(document, signature, b"Name");
                    info.signing_time = signature_text(document, signature, b"M");
                    info.reason = signature_text(document, signature, b"Reason");
                    info.location = signature_text(document, signature, b"Location");
                    info.contact_info = signature_text(document, signature, b"ContactInfo");
                    if let Some(contents) = signature
                        .get(b"Contents")
                        .ok()
                        .and_then(|object| object.as_str().ok())
                    {
                        info.contents_len = contents.len();
                        info.contents = contents.to_vec();
                    }
                }
            }
        }
        signatures.push(info);
    }
    signatures
}

fn name_string(dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get(key)
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
}

fn signature_text(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get_deref(key, document)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string)
}

/// Document-wide AcroForm flags needed by appearance generation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormInfo {
    /// `/NeedAppearances` is true.
    pub needs_appearances: bool,
    /// The `/CO` calculation order resolved to field objects, array order.
    pub calculation_order: Vec<ObjectId>,
}
pub fn document_form_fields(document: &Document) -> Vec<FormField> {
    let mut fields = Vec::new();
    let pages = FormPages::collect(document);
    let Some(acroform) = acroform(document) else {
        return fields;
    };
    let Some(root_fields) = acroform
        .get_deref(b"Fields", document)
        .and_then(Object::as_array)
        .ok()
    else {
        return fields;
    };
    let xfa_values = xfa_dataset_values(document);
    for field in root_fields {
        walk_field(
            document,
            field,
            "",
            &Inherited::default(),
            &xfa_values,
            0,
            &pages,
            &mut fields,
        );
    }
    fields
}

/// Reads the AcroForm entries that gate generated appearances and scripts.
pub fn document_form_info(document: &Document) -> FormInfo {
    let Some(acroform) = acroform(document) else {
        return FormInfo::default();
    };
    let needs_appearances = acroform
        .get(b"NeedAppearances")
        .map(|object| match object {
            Object::Boolean(value) => *value,
            Object::Name(name) => name == b"true",
            _ => false,
        })
        .unwrap_or(false);
    let calculation_order = acroform
        .get_deref(b"CO", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_reference().ok())
                .collect()
        })
        .unwrap_or_default();
    FormInfo {
        needs_appearances,
        calculation_order,
    }
}

/// True when the AcroForm asks viewers to regenerate widget appearances.
pub fn document_needs_appearances(document: &Document) -> bool {
    document_form_info(document).needs_appearances
}

fn acroform(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get_opt(b"AcroForm")? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

/// Inheritable field attributes (`/FT /Ff /DA /Q /MaxLen /Opt /V /DV`).
/// A key is captured from the nearest ancestor that carries it.
#[derive(Clone, Debug, Default)]
struct Inherited {
    field_type: Option<FieldType>,
    user_name: Option<String>,
    submit_name: Option<String>,
    flags: Option<u32>,
    default_appearance: Option<String>,
    alignment: Option<i64>,
    max_len: Option<usize>,
    value: Option<String>,
    default_value: Option<String>,
    rich_text: Option<String>,
    options: Option<Vec<ChoiceOption>>,
    border_width: Option<f32>,
    border_style: Option<String>,
}

fn merge_inherited(document: &Document, dict: &Dictionary, inherited: &Inherited) -> Inherited {
    let mut merged = inherited.clone();
    if let Some(field_type) = dict
        .get(b"FT")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(field_type)
    {
        merged.field_type = Some(field_type);
    }
    if let Some(name) = string_value(dict.get_opt(b"TU")) {
        merged.user_name = Some(name);
    }
    if let Some(name) = string_value(dict.get_opt(b"TM")) {
        merged.submit_name = Some(name);
    }
    if let Some(flags) = dict.get_opt(b"Ff").and_then(|object| object.as_i64().ok()) {
        merged.flags = Some(flags as u32);
    }
    if let Some(da) = string_value(dict.get_opt(b"DA")) {
        merged.default_appearance = Some(da);
    }
    if let Some(alignment) = dict.get_opt(b"Q").and_then(|object| object.as_i64().ok()) {
        merged.alignment = Some(alignment);
    }
    if let Some(max_len) = dict
        .get(b"MaxLen")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .filter(|value| *value >= 0)
    {
        merged.max_len = Some(max_len as usize);
    }
    if let Some(value) = field_value(document, dict.get_opt(b"V")) {
        merged.value = Some(value);
    }
    if let Some(value) = field_value(document, dict.get_opt(b"DV")) {
        merged.default_value = Some(value);
    }
    if let Some(value) = field_value(document, dict.get_opt(b"RV")) {
        merged.rich_text = Some(value);
    }
    if let Some(options) = choice_options(document, dict) {
        merged.options = Some(options);
    }
    let (width, style, _, _) = crate::annotations::extracted_border(document, dict);
    if width.is_some() || style.is_some() {
        merged.border_width = width;
        merged.border_style = style;
    }
    merged
}

#[allow(clippy::too_many_arguments)]
fn walk_field(
    document: &Document,
    object: &Object,
    parent_name: &str,
    inherited: &Inherited,
    xfa_values: &[(String, String)],
    depth: usize,
    pages: &FormPages,
    fields: &mut Vec<FormField>,
) {
    if depth > 32 {
        return;
    }
    let (dict, object_id) = match object {
        Object::Reference(id) => match document.get_dictionary(*id) {
            Ok(dict) => (Some(dict), Some(*id)),
            Err(_) => (None, Some(*id)),
        },
        Object::Dictionary(dict) => (Some(dict), None),
        _ => (None, None),
    };
    let Some(dict) = dict else {
        return;
    };
    let partial = dict
        .get(b"T")
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let name = match (parent_name.is_empty(), partial.is_empty()) {
        (true, _) => partial,
        (false, true) => parent_name.to_string(),
        (false, false) => format!("{parent_name}.{partial}"),
    };
    let merged = merge_inherited(document, dict, inherited);
    let field_type = merged.field_type;
    let flags = merged.flags.unwrap_or(0);
    let kids = dict
        .get_deref(b"Kids", document)
        .and_then(Object::as_array)
        .ok();
    // A terminal field's widget kids are controls, not child fields: pushing
    // them would list the same field once per widget (pdfium
    // cpdf_formfield.cpp:308-320 keeps one field with N controls).  A parent
    // that is not itself a field still recurses so a widget carrying /FT can
    // supply the field.
    let is_widget = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget");
    let current_is_field = dict.has(b"FT") || is_widget;
    if let Some(kids) = kids {
        for kid in kids {
            if current_is_field && crate::forms_support::is_widget_object(document, kid) {
                continue;
            }
            walk_field(
                document,
                kid,
                &name,
                &merged,
                xfa_values,
                depth + 1,
                pages,
                fields,
            );
        }
        // A field with kids may also carry a value (parent value, widget kids).
    }
    let is_terminal = is_widget || kids.is_none() || dict.has(b"FT");
    if !is_terminal || name.is_empty() {
        return;
    }
    let rect = field_rect(document, dict).or_else(|| {
        kids.and_then(|kids| kids.iter().find_map(|kid| field_rect_object(document, kid)))
    });
    let choice_is_combo = merged.field_type == Some(FieldType::Choice) && flags & (1 << 17) != 0;
    let choice_is_multi = merged.field_type == Some(FieldType::Choice) && flags & (1 << 21) != 0;
    let options = merged.options.clone().unwrap_or_default();
    let selected_indices = crate::forms_support::selected_indices(document, dict, options.len());
    let mut value = if selected_indices.is_empty() || merged.field_type != Some(FieldType::Choice) {
        merged.value.clone()
    } else {
        let values = selected_indices
            .iter()
            .filter_map(|index| options.get(*index))
            .map(|option| option.export.clone())
            .collect::<Vec<_>>();
        (!values.is_empty()).then(|| values.join(", "))
    };
    // `/DV` supplies the value when `/V` is absent; a matching XFA datasets
    // node is the non-authoritative last resort.
    if value.is_none() {
        value = merged.default_value.clone();
    }
    if value.is_none() {
        value = xfa_value(xfa_values, &name);
    }
    let max_len = merged.max_len.or_else(|| {
        kids.and_then(|kids| {
            kids.iter().find_map(|kid| {
                let dict = match kid {
                    Object::Reference(id) => document.get_dictionary(*id).ok(),
                    Object::Dictionary(dict) => Some(dict),
                    _ => None,
                }?;
                dict.get(b"MaxLen")
                    .ok()
                    .and_then(|object| object.as_i64().ok())
                    .filter(|value| *value >= 0)
                    .map(|value| value as usize)
            })
        })
    });
    // Controls for radio groups and checkboxes: each widget carries its own
    // rect, page and `/AP /N` on-state; `/AS` is the current state.
    let mut widget_dicts: Vec<(Option<ObjectId>, Dictionary)> = Vec::new();
    if is_widget {
        widget_dicts.push((object_id, dict.clone()));
    }
    if let Some(kids) = kids {
        for kid in kids {
            match kid {
                Object::Reference(id) => {
                    if let Ok(widget) = document.get_dictionary(*id) {
                        if widget.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget")
                        {
                            widget_dicts.push((Some(*id), widget.clone()));
                        }
                    }
                }
                Object::Dictionary(widget)
                    if widget.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget") =>
                {
                    widget_dicts.push((None, widget.clone()));
                }
                _ => {}
            }
        }
    }
    if widget_dicts.is_empty() {
        widget_dicts.push((object_id, dict.clone()));
    }
    let widgets = widget_dicts
        .iter()
        .map(|(id, widget)| {
            let colours = crate::forms_support::widget_colours(document, widget);
            let (caption, rollover_caption, down_caption) =
                crate::forms_support::widget_captions(document, widget);
            let (icon, rollover_icon, down_icon) =
                crate::forms_support::widget_icons(document, widget);
            let (border_width, border_style, _, _) =
                crate::annotations::extracted_border(document, widget);
            FormWidget {
            rect: field_rect(document, widget),
            page: pages.widget_page(widget, *id),
            on_state: widget
                .get_deref(b"AP", document)
                .ok()
                .and_then(|ap| ap.as_dict().ok())
                .and_then(|ap| ap.get_deref(b"N", document).ok())
                .and_then(|normal| normal.as_dict().ok())
                .and_then(|states| {
                    states
                        .iter()
                        .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
                        .find(|name| name != "Off")
                }),
            current_state: widget
                .get(b"AS")
                .ok()
                .and_then(|object| object.as_name().ok())
                .map(|name| String::from_utf8_lossy(name).into_owned()),
            annotation_flags: widget
                .get(b"F")
                .ok()
                .and_then(|object| object.as_i64().ok())
                .and_then(|flags| u32::try_from(flags.max(0)).ok()),
            text_color: colours.0,
            fill_color: colours.1,
            border_color: colours.2,
            border_width,
            border_style,
            rotation: crate::forms_support::widget_rotation(document, widget),
            caption,
            rollover_caption,
            down_caption,
            icon,
            rollover_icon,
            down_icon,
            }
        })
        .collect::<Vec<_>>();
    let rect = rect.or_else(|| widgets.first().and_then(|widget| widget.rect));
    let widget_page = pages.widget_page(dict, object_id).or_else(|| {
        kids.and_then(|kids| {
            kids.iter().find_map(|kid| {
                let (dict, id) = match kid {
                    Object::Reference(id) => (document.get_dictionary(*id).ok()?, Some(*id)),
                    Object::Dictionary(dict) => (dict, None),
                    _ => return None,
                };
                pages.widget_page(dict, id)
            })
        })
    });
    let widget_page = widget_page.or_else(|| widgets.first().and_then(|widget| widget.page));
    let (text_color, fill_color, border_color) = crate::forms_support::field_colours(
        document,
        dict,
        widget_dicts.first().map(|(_, widget)| widget),
        merged.default_appearance.as_deref(),
    );
    fields.push(FormField {
        name,
        field_type: field_type.unwrap_or(FieldType::Unknown),
        user_name: merged.user_name.clone(),
        submit_name: merged.submit_name.clone(),
        value,
        default_value: merged.default_value.clone(),
        rich_text: merged.rich_text.clone(),
        options: options.iter().map(|option| option.export.clone()).collect(),
        option_labels: options
            .iter()
            .map(|option| option.display.clone())
            .collect(),
        selected_indices,
        top_index: dict
            .get(b"TI")
            .ok()
            .and_then(|object| object.as_i64().ok())
            .filter(|value| *value >= 0)
            .unwrap_or(0) as usize,
        choice_is_combo,
        choice_is_multi,
        rect,
        page: widget_page,
        widgets,
        flags,
        read_only: flags & 1 != 0,
        required: flags & 2 != 0,
        actions: read_actions(document, dict),
        activate_action: dict
            .get(b"A")
            .ok()
            .and_then(|object| document.dereference(object).ok())
            .and_then(|(id, object)| {
                let is_submit = object
                    .as_dict()
                    .ok()
                    .and_then(|dict| dict.get_opt(b"S"))
                    .and_then(|object| object.as_name().ok())
                    .is_some_and(|name| name == b"SubmitForm");
                is_submit.then(|| id.unwrap_or_else(|| object_id.unwrap_or((0, 0))))
            }),
        object_id,
        default_appearance: merged.default_appearance.clone(),
        alignment: merged.alignment,
        max_len,
        border_width: merged.border_width,
        border_style: merged.border_style.clone(),
        text_color,
        fill_color,
        border_color,
    });
}

/// XFA `datasets` leaf values, loaded once per enumeration.
fn xfa_dataset_values(document: &Document) -> Vec<(String, String)> {
    let Ok(Some(form)) = torcular_xfa::XfaForm::from_document(document) else {
        return Vec::new();
    };
    form.field_values()
        .into_iter()
        .map(|value| (value.path, value.value))
        .collect()
}

/// Matches a field's fully qualified name against a datasets path.  XFA
/// datasets mirror the field tree; an exact match wins, otherwise the
/// shortest path with the same suffix is used.
fn xfa_value(values: &[(String, String)], name: &str) -> Option<String> {
    if let Some((_, value)) = values.iter().find(|(path, _)| path == name) {
        return Some(value.clone());
    }
    values
        .iter()
        .filter(|(path, _)| path.ends_with(&format!(".{name}")))
        .min_by_key(|(path, _)| path.len())
        .map(|(_, value)| value.clone())
}

fn field_type(name: &[u8]) -> FieldType {
    match name {
        b"Tx" => FieldType::Text,
        b"Btn" => FieldType::Button,
        b"Ch" => FieldType::Choice,
        b"Sig" => FieldType::Signature,
        _ => FieldType::Unknown,
    }
}
fn field_value(document: &Document, object: Option<&Object>) -> Option<String> {
    match object? {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Array(values) => {
            let values = values
                .iter()
                .filter_map(|value| field_value(document, Some(value)))
                .collect::<Vec<_>>();
            (!values.is_empty()).then(|| values.join(", "))
        }
        Object::Reference(id) => field_value(document, document.get_object(*id).ok()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Real(value) => Some(value.to_string()),
        _ => None,
    }
}

/// Reads the `/C`, `/F`, `/V` and `/K` entries of the field's `/AA`
/// additional-actions dictionary.  Each entry is a JavaScript action
/// dictionary whose `/JS` is either a text string or a (possibly filtered)
/// stream.
fn read_actions(document: &Document, dict: &Dictionary) -> FieldActions {
    let Some(actions) = dict
        .get_deref(b"AA", document)
        .and_then(Object::as_dict)
        .ok()
    else {
        return FieldActions::default();
    };
    FieldActions {
        calculate: action_script(document, actions.get_opt(b"C")),
        format: action_script(document, actions.get_opt(b"F")),
        validate: action_script(document, actions.get_opt(b"V")),
        keystroke: action_script(document, actions.get_opt(b"K")),
    }
}

/// Plain text of a rich-text value: tags removed, XML entities decoded and
/// paragraph/line breaks kept as newlines.  This is a display helper, not a
/// full XML parser; the raw markup stays available on FormField::rich_text.
pub fn rich_text_plain(markup: &str) -> String {
    let mut out = String::new();
    let mut chars = markup.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '<' => {
                let Some(end) = markup[index..].find('>') else {
                    break;
                };
                let tag = markup[index + 1..index + end].trim().to_ascii_lowercase();
                if tag.starts_with("br") || tag == "/p" || tag == "/div" || tag == "/li" {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                for _ in 0..end {
                    chars.next();
                }
            }
            '&' => {
                let mut entity = String::new();
                while let Some(&(_, next)) = chars.peek() {
                    if next == ';' || entity.len() > 10 {
                        break;
                    }
                    entity.push(next);
                    chars.next();
                }
                if let Some(&(_, next)) = chars.peek() {
                    if next == ';' {
                        chars.next();
                    }
                }
                match entity.as_str() {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    other if other.starts_with("#x") || other.starts_with("#X") => {
                        if let Ok(code) = u32::from_str_radix(&other[2..], 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                    }
                    other if other.starts_with('#') => {
                        if let Ok(code) = other[1..].parse::<u32>() {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn action_script(document: &Document, entry: Option<&Object>) -> Option<String> {
    let action = resolve(document, entry?)?;
    let dict = action.as_dict().ok()?;
    // Ignore non-JavaScript actions (sound, submit-form, …) rather than
    // trying to interpret their /JS key.
    if let Some(subtype) = dict.get_opt(b"S").and_then(|object| object.as_name().ok()) {
        if subtype != b"JavaScript" {
            return None;
        }
    }
    javascript_text(document, dict.get_opt(b"JS")?)
}

fn javascript_text(document: &Document, object: &Object) -> Option<String> {
    match resolve(document, object)? {
        Object::String(bytes, _) => Some(decode_script_bytes(bytes)),
        Object::Stream(stream) => {
            // Scripts are small; a bounded decode keeps a hostile stream from
            // turning field inspection into a decompression bomb.
            const MAX_SCRIPT_BYTES: usize = 1 << 20;
            let data = stream
                .decompressed_content_with_limit(MAX_SCRIPT_BYTES)
                .ok()?;
            Some(decode_script_bytes(&data))
        }
        _ => None,
    }
}

pub(crate) fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

/// JS action streams are UTF-8, UTF-16 (with a BOM) or PDFDocEncoding in
/// practice; try them in that order rather than assuming one.
fn decode_script_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect::<Vec<_>>();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        return String::from_utf16_lossy(&units);
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(body) {
        Ok(text) => text.to_string(),
        Err(_) => decode_pdf_string(body),
    }
}

fn choice_options(document: &Document, dict: &Dictionary) -> Option<Vec<ChoiceOption>> {
    let options = dict.get_deref(b"Opt", document).ok()?.as_array().ok()?;
    Some(
        options
            .iter()
            .map(|option| match option {
                Object::String(bytes, _) => {
                    let text = decode_pdf_string(bytes);
                    ChoiceOption {
                        export: text.clone(),
                        display: text,
                    }
                }
                Object::Name(name) => {
                    let text = String::from_utf8_lossy(name).into_owned();
                    ChoiceOption {
                        export: text.clone(),
                        display: text,
                    }
                }
                Object::Array(pair) => {
                    let export = pair
                        .first()
                        .and_then(|value| value.as_str().ok().map(decode_pdf_string))
                        .unwrap_or_default();
                    let display = pair
                        .get(1)
                        .and_then(|value| value.as_str().ok().map(decode_pdf_string))
                        .unwrap_or_else(|| export.clone());
                    ChoiceOption { export, display }
                }
                _ => ChoiceOption {
                    export: String::new(),
                    display: String::new(),
                },
            })
            .collect(),
    )
}

fn field_rect(document: &Document, dict: &Dictionary) -> Option<Rect> {
    dict.get(b"Rect")
        .ok()
        .and_then(|object| rect_object(document, object))
}

fn field_rect_object(document: &Document, object: &Object) -> Option<Rect> {
    match object {
        Object::Reference(id) => document
            .get_dictionary(*id)
            .ok()
            .and_then(|dict| field_rect(document, dict)),
        Object::Dictionary(dict) => field_rect(document, dict),
        _ => None,
    }
}

fn rect_object(document: &Document, object: &Object) -> Option<Rect> {
    let object = match object {
        Object::Reference(id) => document.get_object(*id).ok()?,
        other => other,
    };
    let array = object.as_array().ok()?;
    if array.len() < 4 {
        return None;
    }
    let mut values = [0i64; 4];
    for (slot, value) in values.iter_mut().zip(array.iter()) {
        *slot = to_micro(f64::from(value.as_float().ok()?));
    }
    Some(Rect::new(
        values[0].min(values[2]),
        values[1].min(values[3]),
        values[0].max(values[2]),
        values[1].max(values[3]),
    ))
}

/// A submit-form request the embedder sends: the engine builds the
/// payload, the host performs the HTTP transfer.
#[derive(Clone, Debug, PartialEq)]
pub struct SubmitRequest {
    /// The action's `/F` URL (empty when the action carries none).
    pub url: String,
    /// `application/vnd.fdf`, `application/x-www-form-urlencoded`, or
    /// `application/xml` (XFDF).
    pub content_type: String,
    /// The encoded field values, ready to POST.
    pub body: Vec<u8>,
}

/// Builds the payload for a `/S /SubmitForm` action (ISO 32000-1
/// Table 238).  Exportable, non-read-only fields are encoded; the default
/// format is FDF like Acrobat's, HTML or XFDF when `/Format` asks for
/// them.  The embedder decides where the POST goes.
pub fn build_submit_request(document: &Document, action: &Object) -> Option<SubmitRequest> {
    let action = match action {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    if action.get(b"S").and_then(Object::as_name).ok()? != b"SubmitForm" {
        return None;
    }
    let url = action
        .get(b"F")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .map(|(_, object)| object)
        .and_then(|object| match object {
            Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
            Object::Dictionary(file_spec) => file_spec
                .get(b"UF")
                .or_else(|_| file_spec.get(b"F"))
                .ok()
                .and_then(|object| match object {
                    Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
                    _ => None,
                }),
            _ => None,
        })
        .unwrap_or_default();
    let format = action
        .get(b"Format")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .map(|(_, object)| object)
        .and_then(|object| object.as_name().ok())
        .map(|name| name.to_ascii_lowercase())
        .unwrap_or_else(|| b"fdf".to_vec());
    let values: Vec<(String, Option<String>)> = document_form_fields(document)
        .into_iter()
        .filter(|field| !field.read_only)
        .map(|field| (field.name, field.value))
        .collect();
    let (content_type, body) = match format.as_slice() {
        b"html" | b"htmlform" => (
            "application/x-www-form-urlencoded",
            encode_html_form(&values),
        ),
        b"xfdf" | b"xml" => ("application/xml", encode_xfdf(&values)),
        _ => ("application/vnd.fdf", encode_fdf(&values)),
    };
    Some(SubmitRequest {
        url,
        content_type: content_type.to_string(),
        body,
    })
}

/// HTML form encoding: `name=value` pairs, url-encoded; empty values are
/// included (Acrobat sends empty fields too).
fn encode_html_form(values: &[(String, Option<String>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in values {
        if !body.is_empty() {
            body.push(b'&');
        }
        body.extend_from_slice(&url_encode(name));
        body.push(b'=');
        body.extend_from_slice(&url_encode(value.as_deref().unwrap_or("")));
    }
    body
}

/// XFDF: an `<xfdf>` document with one `<field>` per name.
fn encode_xfdf(values: &[(String, Option<String>)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    body.extend_from_slice(b"<xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">");
    body.extend_from_slice(b"<fields>");
    for (name, value) in values {
        body.extend_from_slice(b"<field name=\"");
        body.extend_from_slice(&xml_escape(name));
        body.extend_from_slice(b"\">");
        if let Some(value) = value {
            body.extend_from_slice(b"<value>");
            body.extend_from_slice(&xml_escape(value));
            body.extend_from_slice(b"</value>");
        }
        body.extend_from_slice(b"</field>");
    }
    body.extend_from_slice(b"</fields></xfdf>");
    body
}

/// A PDF string literal with every byte escaped, so the payload survives
/// any consumer.
fn pdf_string(text: &str) -> String {
    let escaped: String = text
        .bytes()
        .map(|byte| match byte {
            b'(' => "\\(".to_string(),
            b')' => "\\)".to_string(),
            b'\\' => "\\\\".to_string(),
            byte if (0x20..=0x7e).contains(&byte) => (byte as char).to_string(),
            byte => format!("\\{byte:03o}"),
        })
        .collect();
    format!("({escaped})")
}

/// FDF: a minimal PDF-like file — header, catalog, `/FDF` dict with
/// `/Fields`, an xref table and trailer (ISO 32000-1 12.7.7).
fn encode_fdf(values: &[(String, Option<String>)]) -> Vec<u8> {
    let mut fields = String::new();
    for (name, value) in values {
        match value {
            Some(value) => fields.push_str(&format!(
                "<< /T {} /V {} >> ",
                pdf_string(name),
                pdf_string(value)
            )),
            None => fields.push_str(&format!("<< /T {} >> ", pdf_string(name))),
        }
    }
    let mut out: Vec<(u32, String)> = Vec::new();
    out.push((1, "<< /Type /Catalog /FDF 2 0 R >>".to_string()));
    let fields_ref = format!("[{fields}]");
    out.push((2, format!("<< /Fields {fields_ref} >>")));
    let mut file: Vec<u8> = Vec::new();
    file.extend_from_slice(b"%FDF-1.2\n%\xe2\xe3\xcf\xd3\n");
    let mut offsets: Vec<(u32, usize)> = Vec::new();
    for (number, body) in &out {
        offsets.push((*number, file.len()));
        file.extend_from_slice(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    let start_xref = file.len();
    file.extend_from_slice(format!("xref\n0 {}\n", out.len() + 1).as_bytes());
    file.extend_from_slice(b"0000000000 65535 f \n");
    for (number, offset) in &offsets {
        let _ = number;
        file.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    file.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start_xref}\n%%EOF\n",
            out.len() + 1
        )
        .as_bytes(),
    );
    file
}

fn url_encode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(byte),
            b' ' => out.push(b'+'),
            other => out.extend_from_slice(format!("%{other:02X}").as_bytes()),
        }
    }
    out
}

fn xml_escape(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for ch in text.chars() {
        match ch {
            '<' => out.extend_from_slice(b"&lt;"),
            '>' => out.extend_from_slice(b"&gt;"),
            '&' => out.extend_from_slice(b"&amp;"),
            '"' => out.extend_from_slice(b"&quot;"),
            '\'' => out.extend_from_slice(b"&apos;"),
            other => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

    #[test]
    fn reads_nested_text_and_choice_fields() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let text_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"name".to_vec()),
            "V" => Object::string_literal(b"Alice".to_vec()),
            "Rect" => vec![10.into(), 20.into(), 110.into(), 40.into()],
            "Ff" => 1,
        });
        let parent_id = document.add_object(dictionary! {
            "T" => Object::string_literal(b"group".to_vec()),
            "Kids" => vec![Object::Reference(text_id)],
        });
        let choice_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Ch",
            "T" => Object::string_literal(b"color".to_vec()),
            "Opt" => vec![
                Object::string_literal(b"Red".to_vec()),
                Object::string_literal(b"Blue".to_vec()),
            ],
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(parent_id),
                Object::Reference(choice_id),
            ],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "group.name");
        assert_eq!(fields[0].value.as_deref(), Some("Alice"));
        assert!(fields[0].read_only);
        assert_eq!(fields[1].field_type, FieldType::Choice);
        assert_eq!(fields[1].options, ["Red", "Blue"]);
    }

    #[test]
    fn field_with_widget_kids_lists_once() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let widget_one = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Rect" => vec![10.into(), 20.into(), 110.into(), 40.into()],
        });
        let widget_two = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Rect" => vec![10.into(), 50.into(), 110.into(), 70.into()],
        });
        let field_id = document.add_object(dictionary! {
            "T" => Object::string_literal(b"name".to_vec()),
            "FT" => "Tx",
            "V" => Object::string_literal(b"Alice".to_vec()),
            "Kids" => vec![
                Object::Reference(widget_one),
                Object::Reference(widget_two),
            ],
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        assert_eq!(fields.len(), 1, "{fields:?}");
        assert_eq!(fields[0].name, "name");
        assert_eq!(fields[0].value.as_deref(), Some("Alice"));
        assert_eq!(fields[0].field_type, FieldType::Text);
    }

    #[test]
    fn reads_field_action_scripts_from_strings_and_streams() {
        use torcular_syntax::lopdf::Stream;

        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let calculate_id = document.add_object(dictionary! {
            "S" => "JavaScript",
            "JS" => Object::string_literal(b"event.value = this.value * 2;".to_vec()),
        });
        let format_id = document.add_object(dictionary! {
            "S" => "JavaScript",
            "JS" => Object::Stream(Stream::new(dictionary! {}, b"event.value = 3;".to_vec())),
        });
        // Non-JavaScript actions are not scripts, even if they carry /JS.
        let submit_id = document.add_object(dictionary! {
            "S" => "SubmitForm",
            "JS" => Object::string_literal(b"ignored".to_vec()),
        });
        // UTF-16BE with BOM, as Acrobat writes non-ASCII scripts.
        let validate_id = document.add_object(dictionary! {
            "S" => "JavaScript",
            "JS" => Object::string_literal(vec![0xFE, 0xFF, 0x00, 0x41, 0x00, 0x3D, 0x00, 0x31]),
        });
        let field_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"amount".to_vec()),
            "AA" => Object::Dictionary(dictionary! {
                "C" => Object::Reference(calculate_id),
                "F" => Object::Reference(format_id),
                "V" => Object::Reference(validate_id),
                "K" => Object::Reference(submit_id),
            }),
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        assert_eq!(fields.len(), 1);
        let actions = &fields[0].actions;
        assert_eq!(
            actions.calculate.as_deref(),
            Some("event.value = this.value * 2;")
        );
        assert_eq!(actions.format.as_deref(), Some("event.value = 3;"));
        assert_eq!(actions.validate.as_deref(), Some("A=1"));
        assert_eq!(actions.keystroke, None);
        assert!(!actions.is_empty());
    }

    #[test]
    fn choice_indices_outrank_value_and_keep_display_labels() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let field_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Ch",
            "Ff" => (1 << 17) | (1 << 21),
            "T" => Object::string_literal(b"color".to_vec()),
            "V" => Object::string_literal(b"Red".to_vec()),
            "I" => vec![1.into()],
            "TI" => 2,
            "Opt" => vec![
                Object::Array(vec![
                    Object::string_literal(b"R".to_vec()),
                    Object::string_literal(b"Red".to_vec()),
                ]),
                Object::Array(vec![
                    Object::string_literal(b"G".to_vec()),
                    Object::string_literal(b"Green".to_vec()),
                ]),
                Object::string_literal(b"Blue".to_vec()),
            ],
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        let field = &fields[0];
        // `/I` outranks the stale `/V` (pdf.js annotation.js:3966-3985).
        assert_eq!(field.value.as_deref(), Some("G"));
        assert_eq!(field.selected_indices, vec![1]);
        assert_eq!(field.options, ["R", "G", "Blue"]);
        assert_eq!(field.option_labels, ["Red", "Green", "Blue"]);
        assert_eq!(field.top_index, 2);
        assert!(field.choice_is_combo);
        assert!(field.choice_is_multi);
        assert!(!field.is_list_box());

        // An out-of-range `/I` leaves `/V` as the selection.
        if let Ok(dict) = document.get_dictionary_mut(field_id) {
            dict.set("I", Object::Array(vec![9.into()]));
        }
        let fields = document_form_fields(&document);
        assert_eq!(fields[0].value.as_deref(), Some("Red"));
        assert!(fields[0].selected_indices.is_empty());
    }

    #[test]
    fn field_value_falls_back_to_dv_then_xfa_datasets() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let xfa_stream = document.add_object(torcular_syntax::lopdf::Stream::new(
            dictionary! {},
            b"<xfa:datasets xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\">\
                  <xfa:data><form1><city>Oslo</city><zip>0150</zip></form1></xfa:data>\
                  </xfa:datasets>"
                .to_vec(),
        ));
        let dv_only = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"dv_only".to_vec()),
            "DV" => Object::string_literal(b"default text".to_vec()),
        });
        let xfa_only = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"form1.city".to_vec()),
        });
        let dv_wins = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"form1.zip".to_vec()),
            "DV" => Object::string_literal(b"9999".to_vec()),
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(dv_only),
                Object::Reference(xfa_only),
                Object::Reference(dv_wins),
            ],
            "XFA" => vec![
                Object::string_literal(b"datasets".to_vec()),
                Object::Reference(xfa_stream),
            ],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        let dv_only = fields.iter().find(|field| field.name == "dv_only").unwrap();
        assert_eq!(dv_only.value.as_deref(), Some("default text"));
        assert_eq!(dv_only.default_value.as_deref(), Some("default text"));
        let xfa_only = fields
            .iter()
            .find(|field| field.name == "form1.city")
            .unwrap();
        assert_eq!(xfa_only.value.as_deref(), Some("Oslo"));
        assert_eq!(xfa_only.default_value, None);
        // `/DV` is preferred over a datasets node.
        let dv_wins = fields
            .iter()
            .find(|field| field.name == "form1.zip")
            .unwrap();
        assert_eq!(dv_wins.value.as_deref(), Some("9999"));
    }

    #[test]
    fn every_field_attribute_inherits_through_parent() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let widget_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Rect" => vec![10.into(), 20.into(), 110.into(), 40.into()],
            "MK" => dictionary! {
                "C" => vec![Object::Real(0.0), Object::Real(1.0), Object::Real(0.0)],
                "R" => Object::Integer(450),
                "CA" => Object::string_literal(b"Go".to_vec()),
                "RC" => Object::string_literal(b"Roll".to_vec()),
                "AC" => Object::string_literal(b"Down".to_vec()),
                "I" => Object::string_literal(b"Icon".to_vec()),
                "RI" => Object::string_literal(b"IconRoll".to_vec()),
                "IX" => Object::string_literal(b"IconDown".to_vec()),
            },
            "BS" => dictionary! {
                "W" => Object::Real(1.5),
                "S" => "D",
            },
        });
        let local_id = document.add_object(dictionary! {
            "T" => Object::string_literal(b"local".to_vec()),
            "Q" => 0,
            "V" => Object::string_literal(b"local value".to_vec()),
        });
        let parent_id = document.add_object(dictionary! {
            "T" => Object::string_literal(b"group".to_vec()),
            "FT" => "Tx",
            "Ff" => 4,
            "DA" => Object::string_literal(b"/F1 9 Tf 0 g".to_vec()),
            "MK" => dictionary! {
                "BG" => vec![Object::Real(0.25), Object::Real(0.5), Object::Real(0.75)],
                "BC" => vec![Object::Real(1.0), Object::Real(0.0), Object::Real(0.0)],
            },
            "Q" => 2,
            "MaxLen" => 7,
            "V" => Object::string_literal(b"parent value".to_vec()),
            "DV" => Object::string_literal(b"parent default".to_vec()),
            "Opt" => vec![
                Object::Array(vec![
                    Object::string_literal(b"E".to_vec()),
                    Object::string_literal(b"Export".to_vec()),
                ]),
            ],
            "Kids" => vec![
                Object::Reference(widget_id),
                Object::Reference(local_id),
            ],
        });
        let widget_max_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "MaxLen" => 3,
        });
        let widget_max_field = document.add_object(dictionary! {
            "FT" => "Tx",
            "T" => Object::string_literal(b"widget_max".to_vec()),
            "Kids" => vec![Object::Reference(widget_max_id)],
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(parent_id),
                Object::Reference(widget_max_field),
            ],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let fields = document_form_fields(&document);
        let child = fields.iter().find(|field| field.name == "group").unwrap();
        assert_eq!(child.field_type, FieldType::Text);
        assert_eq!(child.flags, 4);
        assert_eq!(child.default_appearance.as_deref(), Some("/F1 9 Tf 0 g"));
        assert_eq!(child.text_color, Some([0.0, 0.0, 0.0]));
        assert_eq!(child.fill_color, Some([0.25, 0.5, 0.75]));
        assert_eq!(child.border_color, Some([1.0, 0.0, 0.0]));
        assert_eq!(child.widgets[0].text_color, Some([0.0, 1.0, 0.0]));
        assert_eq!(child.widgets[0].border_width, Some(1.5));
        assert_eq!(child.widgets[0].border_style.as_deref(), Some("dashed"));
        assert_eq!(child.widgets[0].rotation, Some(90));
        assert_eq!(child.widgets[0].caption.as_deref(), Some("Go"));
        assert_eq!(child.widgets[0].rollover_caption.as_deref(), Some("Roll"));
        assert_eq!(child.widgets[0].down_caption.as_deref(), Some("Down"));
        assert_eq!(child.widgets[0].icon.as_deref(), Some("Icon"));
        assert_eq!(child.widgets[0].rollover_icon.as_deref(), Some("IconRoll"));
        assert_eq!(child.widgets[0].down_icon.as_deref(), Some("IconDown"));
        assert_eq!(child.alignment, Some(2));
        assert_eq!(child.max_len, Some(7));
        assert_eq!(child.value.as_deref(), Some("parent value"));
        assert_eq!(child.default_value.as_deref(), Some("parent default"));

        // A local key overrides the ancestor; `MaxLen` on the field level is
        // inherited by the child, and a widget-kid `/MaxLen` is accepted when
        // no field level carries one.
        let local = fields
            .iter()
            .find(|field| field.name == "group.local")
            .unwrap();
        assert_eq!(local.alignment, Some(0));
        assert_eq!(local.max_len, Some(7));
        assert_eq!(local.value.as_deref(), Some("local value"));
        assert_eq!(local.default_appearance.as_deref(), Some("/F1 9 Tf 0 g"));
        assert_eq!(local.options, ["E"]);
        assert_eq!(local.option_labels, ["Export"]);

        let widget_max = fields
            .iter()
            .find(|field| field.name == "widget_max")
            .unwrap();
        assert_eq!(widget_max.max_len, Some(3));
    }

    #[test]
    fn form_info_exposes_need_appearances_and_calculation_order() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let first_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"first".to_vec()),
        });
        let second_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"second".to_vec()),
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(first_id)],
            "NeedAppearances" => true,
            "CO" => vec![
                Object::Reference(second_id),
                Object::Reference(first_id),
            ],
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        assert!(document_needs_appearances(&document));
        let info = document_form_info(&document);
        assert!(info.needs_appearances);
        assert_eq!(info.calculation_order, vec![second_id, first_id]);
    }
}

#[cfg(test)]
mod submit_tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    fn fixture_document() -> Document {
        let mut document = Document::new();
        // One text field with a value, one read-only field.
        let pages_id = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![],
            "Count" => 1,
        });
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let field_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Page" => page_id,
            "T" => Object::string_literal(b"customer".to_vec()),
            "V" => Object::string_literal(b"Acme".to_vec()),
            "Rect" => vec![0.into(), 0.into(), 100.into(), 20.into()],
            "FT" => "Tx",
        });
        let readonly_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Page" => page_id,
            "T" => Object::string_literal(b"locked".to_vec()),
            "V" => Object::string_literal(b"fixed".to_vec()),
            "Rect" => vec![0.into(), 30.into(), 100.into(), 50.into()],
            "FT" => "Tx",
            "Ff" => 1, // read-only
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![
                torcular_syntax::Object::Reference(field_id),
                torcular_syntax::Object::Reference(readonly_id),
            ],
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => acroform_id,
        });
        document.trailer.set("Root", catalog_id);
        document
    }

    #[test]
    fn submit_request_encodes_fdf_by_default() {
        let document = fixture_document();
        let action = dictionary! {
            "S" => "SubmitForm",
            "F" => Object::string_literal(b"https://example.test/submit".to_vec()),
        };
        let request =
            build_submit_request(&document, &Object::Dictionary(action)).expect("submit request");
        assert_eq!(request.url, "https://example.test/submit");
        assert_eq!(request.content_type, "application/vnd.fdf");
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("%FDF-1.2"), "{body}");
        assert!(body.contains("/T (customer)"), "{body}");
        assert!(body.contains("/V (Acme)"), "{body}");
        // The read-only field is not exported.
        assert!(!body.contains("locked"), "{body}");
        assert!(body.starts_with("xref") || body.contains("xref"), "{body}");
    }

    #[test]
    fn submit_request_encodes_html_form_on_format() {
        let document = fixture_document();
        let action = dictionary! {
            "S" => "SubmitForm",
            "F" => "https://example.test/submit",
            "Format" => "HTML",
        };
        let request =
            build_submit_request(&document, &Object::Dictionary(action)).expect("submit request");
        assert_eq!(request.content_type, "application/x-www-form-urlencoded");
        let body = String::from_utf8_lossy(&request.body);
        assert_eq!(body, "customer=Acme");
    }

    #[test]
    fn submit_request_encodes_xfdf_on_format() {
        let document = fixture_document();
        let action = dictionary! {
            "S" => "SubmitForm",
            "Format" => "XFDF",
        };
        let request =
            build_submit_request(&document, &Object::Dictionary(action)).expect("submit request");
        assert_eq!(request.content_type, "application/xml");
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("<xfdf"), "{body}");
        assert!(
            body.contains("<field name=\"customer\"><value>Acme</value></field>"),
            "{body}"
        );
    }

    #[test]
    fn non_submit_actions_are_rejected() {
        let document = fixture_document();
        let action = dictionary! { "S" => "JavaScript", "JS" => "x" };
        assert!(build_submit_request(&document, &Object::Dictionary(action)).is_none());
    }
}

#[cfg(test)]
mod name_tree_regression_tests {
    use torcular_syntax::lopdf::{dictionary, Destination, Document, Object};

    // Fuzz crash-5bbf3b1c: a name-tree value that is a dict WITHOUT /D
    // panicked the parse (DictKey("D") unwrap).  Malformed entries must
    // skip without aborting; the valid sibling entry still resolves.
    #[test]
    fn name_tree_dict_without_d_is_skipped() {
        let mut doc = Document::new();
        let page = doc.add_object(dictionary! { "Type" => "Page" });
        let good_ref = doc.add_object(dictionary! {
            "D" => vec![Object::Reference(page), Object::Name(b"Fit".to_vec().into())],
        });
        let bad_dict = doc.add_object(dictionary! { "NotADest" => 1 });
        // The tree node carries /Names as the interleaved key/value array
        // itself (pdf.js NameTree, pdfium CPDF_NameTree).
        let tree_id = doc.add_object(dictionary! {
            "Names" => vec![
                Object::string_literal(b"good".to_vec()),
                Object::Reference(good_ref),
                Object::string_literal(b"bad".to_vec()),
                Object::Reference(bad_dict),
            ],
        });
        doc.trailer.set("Root", tree_id);
        let tree = doc.get_dictionary(tree_id).unwrap().clone();
        let mut destinations = indexmap::IndexMap::new();
        let result = doc.get_named_destinations(&tree, &mut destinations);
        if let Err(err) = &result {
            panic!("parse must not fail: {err:?}");
        }
        assert!(
            destinations.contains_key(b"good".as_slice()),
            "valid sibling must resolve, got {destinations:?}"
        );
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};

    fn document_with_signature(value: Option<Object>) -> Document {
        let mut document = Document::new();
        let mut field = dictionary! {
            "FT" => "Sig",
            "T" => Object::string_literal(b"Signature1".to_vec()),
        };
        if let Some(value) = value {
            field.set("V", value);
        }
        let field_id = document.add_object(field);
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        document
    }

    #[test]
    fn signed_field_reports_range_and_metadata() {
        let mut document = Document::new();
        let sig_id = document.add_object(dictionary! {
            "Type" => "Sig",
            "Filter" => "Adobe.PPKLite",
            "SubFilter" => "adbe.pkcs7.detached",
            "ByteRange" => vec![0.into(), 10.into(), 20.into(), 90.into()],
            "Contents" => Object::string_literal(vec![0u8; 16]),
            "Name" => Object::string_literal(b"Alice".to_vec()),
            "M" => Object::string_literal(b"D:20260101000000Z".to_vec()),
            "Reason" => Object::string_literal(b"approval".to_vec()),
        });
        let field_id = document.add_object(dictionary! {
            "FT" => "Sig",
            "T" => Object::string_literal(b"Signature1".to_vec()),
            "V" => Object::Reference(sig_id),
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);

        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        let signature = &signatures[0];
        assert!(signature.signed);
        assert_eq!(signature.sub_filter.as_deref(), Some("adbe.pkcs7.detached"));
        assert_eq!(signature.filter.as_deref(), Some("Adobe.PPKLite"));
        assert_eq!(signature.byte_range, [0, 10, 20, 90]);
        assert_eq!(signature.signer_name.as_deref(), Some("Alice"));
        assert_eq!(signature.signing_time.as_deref(), Some("D:20260101000000Z"));
        assert_eq!(signature.reason.as_deref(), Some("approval"));
        assert_eq!(signature.contents_len, 16);
    }

    #[test]
    fn unsigned_signature_field_is_reported() {
        let document = document_with_signature(None);
        let signatures = document_signatures(&document);
        assert_eq!(signatures.len(), 1);
        assert!(!signatures[0].signed);
        assert!(signatures[0].byte_range.is_empty());
    }

    #[test]
    fn byte_range_must_cover_contiguously() {
        assert!(byte_range_covers_document(&[0, 10, 20, 90], 110));
        assert!(!byte_range_covers_document(&[0, 20, 10, 90], 110));
        assert!(!byte_range_covers_document(&[0, 10, 20, 91], 110));
        assert!(!byte_range_covers_document(&[5, 10], 20));
    }
}

#[cfg(test)]
mod rich_text_tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, StringFormat};

    fn literal(text: &str) -> Object {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    }

    #[test]
    fn reads_rv_and_flattens_markup() {
        let mut document = Document::with_version("1.7");
        let field = document.add_object(dictionary! {
            "T" => literal("rt"),
            "FT" => "Tx",
            "V" => literal("Hello"),
            "RV" => literal("<body><p>Hello <b>PubSec</b></p></body>"),
        });
        let acro = document.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field)],
        });
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
            "AcroForm" => Object::Reference(acro),
        });
        document.trailer.set("Root", catalog);
        let fields = document_form_fields(&document);
        let rich = fields
            .iter()
            .find(|field| field.name == "rt")
            .expect("field");
        assert_eq!(
            rich.rich_text.as_deref(),
            Some("<body><p>Hello <b>PubSec</b></p></body>")
        );
        assert_eq!(
            rich_text_plain(rich.rich_text.as_deref().unwrap()),
            "Hello PubSec\n"
        );
        assert_eq!(rich_text_plain("a &amp; b<br/>c"), "a & b\nc");
        assert_eq!(rich_text_plain("&#65;&#x42;"), "AB");
    }
}
