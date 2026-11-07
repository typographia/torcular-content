//! AcroForm field enumeration (read-only).
//!
//! Filling, appearance regeneration and XFA are separate features.  This module
//! resolves the field tree, inherited `/FT`/`/Ff` values and widget rectangles
//! so a reader can list or inspect form fields.

use torcular_layout::Rect;
use torcular_syntax::{Dictionary, Document, Object};

use crate::metadata::decode_pdf_string;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    /// Fully qualified field name (`parent.child`).
    pub name: String,
    pub field_type: FieldType,
    pub value: Option<String>,
    /// Choice options from `/Opt`.
    pub options: Vec<String>,
    /// Widget rectangle, when the field has one.
    pub rect: Option<Rect>,
    pub flags: u32,
    pub read_only: bool,
    pub required: bool,
    /// Additional-actions scripts (`/AA`), if any.
    pub actions: FieldActions,
}

pub fn document_form_fields(document: &Document) -> Vec<FormField> {
    let mut fields = Vec::new();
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
    for field in root_fields {
        walk_field(document, field, "", None, None, 0, &mut fields);
    }
    fields
}

fn acroform(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get(b"AcroForm").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn walk_field(
    document: &Document,
    object: &Object,
    parent_name: &str,
    inherited_type: Option<FieldType>,
    inherited_flags: Option<u32>,
    depth: usize,
    fields: &mut Vec<FormField>,
) {
    if depth > 32 {
        return;
    }
    let dict = match object {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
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
    let field_type = dict
        .get(b"FT")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(field_type)
        .or(inherited_type);
    let flags = dict
        .get(b"Ff")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .map(|value| value as u32)
        .or(inherited_flags)
        .unwrap_or(0);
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
            if current_is_field && is_widget_object(document, kid) {
                continue;
            }
            walk_field(
                document,
                kid,
                &name,
                field_type,
                Some(flags),
                depth + 1,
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
    fields.push(FormField {
        name,
        field_type: field_type.unwrap_or(FieldType::Unknown),
        value: field_value(document, dict.get(b"V").ok()),
        options: choice_options(document, dict),
        rect,
        flags,
        read_only: flags & 1 != 0,
        required: flags & 2 != 0,
        actions: read_actions(document, dict),
    });
}

fn is_widget_object(document: &Document, object: &Object) -> bool {
    let dict = match object {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    };
    dict.and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
        .map(|name| name == b"Widget")
        .unwrap_or(false)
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
        calculate: action_script(document, actions.get(b"C").ok()),
        format: action_script(document, actions.get(b"F").ok()),
        validate: action_script(document, actions.get(b"V").ok()),
        keystroke: action_script(document, actions.get(b"K").ok()),
    }
}

fn action_script(document: &Document, entry: Option<&Object>) -> Option<String> {
    let action = resolve(document, entry?)?;
    let dict = action.as_dict().ok()?;
    // Ignore non-JavaScript actions (sound, submit-form, …) rather than
    // trying to interpret their /JS key.
    if let Some(subtype) = dict.get(b"S").ok().and_then(|object| object.as_name().ok()) {
        if subtype != b"JavaScript" {
            return None;
        }
    }
    javascript_text(document, dict.get(b"JS").ok()?)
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

fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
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

fn choice_options(document: &Document, dict: &Dictionary) -> Vec<String> {
    let Ok(options) = dict.get_deref(b"Opt", document).and_then(Object::as_array) else {
        return Vec::new();
    };
    options
        .iter()
        .filter_map(|option| match option {
            Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
            Object::Array(pair) => pair
                .first()
                .and_then(|value| value.as_str().ok().map(decode_pdf_string)),
            _ => None,
        })
        .collect()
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
        *slot = (f64::from(value.as_float().ok()?) * 1_000_000.0).round() as i64;
    }
    Some(Rect::new(
        values[0].min(values[2]),
        values[1].min(values[3]),
        values[0].max(values[2]),
        values[1].max(values[3]),
    ))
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
}
