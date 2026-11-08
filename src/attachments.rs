//! Embedded files (`/Names /EmbeddedFiles`).

use torcular_syntax::{Dictionary, Document, Object, ObjectId};

use crate::metadata::decode_pdf_string;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Display name from `/UF` or `/F`.
    pub name: String,
    pub description: Option<String>,
    /// `/Subtype` MIME name, decoded from a PDF name.
    pub mime_type: Option<String>,
    pub size: Option<u64>,
    pub modification_date: Option<String>,
    /// Embedded file stream object, when present.
    pub stream: Option<ObjectId>,
}

pub fn document_attachments(document: &Document) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let Some(root) = attachment_root(document) else {
        return attachments;
    };
    collect(document, root, &mut attachments, 0);
    attachments
}

fn attachment_root(document: &Document) -> Option<&Dictionary> {
    let catalog = document.catalog().ok()?;
    let names = match catalog.get(b"Names").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    match names.get(b"EmbeddedFiles").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn collect(
    document: &Document,
    node: &Dictionary,
    attachments: &mut Vec<Attachment>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(names) = node.get(b"Names").and_then(Object::as_array) {
        let mut iter = names.iter();
        while let (Some(name), Some(value)) = (iter.next(), iter.next()) {
            let name = match name {
                Object::String(bytes, _) => decode_pdf_string(bytes),
                Object::Name(bytes) => decode_name(bytes),
                _ => continue,
            };
            if let Some(attachment) = parse_filespec(document, &name, value) {
                attachments.push(attachment);
            }
        }
    }
    if let Ok(kids) = node.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            let dict = match kid {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                collect(document, dict, attachments, depth + 1);
            }
        }
    }
}

fn parse_filespec(document: &Document, name: &str, value: &Object) -> Option<Attachment> {
    let dict = match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    };
    let dict = dict?;
    let display = ["UF", "F", "DOS", "Mac", "Unix"]
        .iter()
        .find_map(|key| {
            dict.get(key.as_bytes())
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string)
        })
        .map(|name| strip_path(&name))
        .unwrap_or_else(|| name.to_string());
    let description = dict
        .get(b"Desc")
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string);
    let ef = dict
        .get_deref(b"EF", document)
        .and_then(Object::as_dict)
        .ok();
    let stream = ef.and_then(|ef| {
        [b"UF".as_slice(), b"F", b"DOS", b"Mac", b"Unix"]
            .iter()
            .find_map(|key| {
                let id = ef.get(key).ok()?.as_reference().ok()?;
                document
                    .get_object(id)
                    .ok()
                    .and_then(|object| object.as_stream().ok())
                    .map(|_| id)
            })
    });
    let (mime_type, size, modification_date) = stream
        .and_then(|id| document.get_object(id).ok())
        .and_then(|object| object.as_stream().ok())
        .map(|stream| {
            let mime = stream
                .dict
                .get(b"Subtype")
                .ok()
                .and_then(|object| object.as_name().ok())
                .map(decode_name);
            let params = stream
                .dict
                .get(b"Params")
                .ok()
                .and_then(|object| object.as_dict().ok());
            let size = params
                .and_then(|params| params.get(b"Size").ok())
                .and_then(|object| object.as_i64().ok())
                .and_then(|value| u64::try_from(value).ok());
            let modified = params
                .and_then(|params| params.get(b"ModDate").ok())
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string);
            (mime, size, modified)
        })
        .unwrap_or((None, None, None));
    Some(Attachment {
        name: display,
        description,
        mime_type,
        size,
        modification_date,
        stream,
    })
}

fn decode_name(name: &[u8]) -> String {
    let mut decoded = Vec::with_capacity(name.len());
    let mut index = 0;
    while index < name.len() {
        if name[index] == b'#' && index + 2 < name.len() {
            let hex = &name[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(name[index]);
        index += 1;
    }
    decode_pdf_string(&decoded)
}

/// A filespec name may carry a path; only the final component is a display
/// name (pdfium cpdf_filespec.cpp:95-155, pdf.js file_spec.js).
fn strip_path(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    #[test]
    fn reads_embedded_file_names_and_sizes() {
        let mut document = Document::new();
        let payload_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "EmbeddedFile",
                "Subtype" => "text#2Fplain",
                "Params" => dictionary! {
                    "Size" => 12,
                    "ModDate" => Object::string_literal(b"D:20260101".to_vec()),
                },
            },
            b"hello world!".to_vec(),
        ));
        let filespec_id = document.add_object(dictionary! {
            "Type" => "Filespec",
            "F" => Object::string_literal(b"a.txt".to_vec()),
            "UF" => Object::string_literal(b"a.txt".to_vec()),
            "EF" => dictionary! { "F" => payload_id },
        });
        let names_id = document.add_object(dictionary! {
            "Names" => vec![
                Object::string_literal(b"a.txt".to_vec()),
                Object::Reference(filespec_id),
            ],
        });
        let tree_id = document.add_object(dictionary! {
            "EmbeddedFiles" => Object::Reference(names_id),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Names" => Object::Reference(tree_id),
        });
        document.trailer.set("Root", catalog_id);

        let attachments = document_attachments(&document);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].name, "a.txt");
        assert_eq!(attachments[0].mime_type.as_deref(), Some("text/plain"));
        assert_eq!(attachments[0].size, Some(12));
        assert_eq!(
            attachments[0].modification_date.as_deref(),
            Some("D:20260101")
        );
    }
    #[test]
    fn filespec_names_and_ef_entries_fall_back_in_order() {
        let mut document = Document::new();
        let payload_f = document.add_object(Stream::new(dictionary! {}, b"f".to_vec()));
        let payload_dos = document.add_object(Stream::new(dictionary! {}, b"dos".to_vec()));
        let first = document.add_object(dictionary! {
            "Type" => "Filespec",
            "UF" => Object::string_literal(b"dir/sub/name.txt".to_vec()),
            "EF" => dictionary! {
                "UF" => Object::Reference((999, 0)),
                "F" => Object::Reference(payload_f),
            },
        });
        let second = document.add_object(dictionary! {
            "Type" => "Filespec",
            "F" => Object::string_literal(b"old.txt".to_vec()),
            "EF" => dictionary! { "DOS" => Object::Reference(payload_dos) },
        });
        let names_id = document.add_object(dictionary! {
            "Names" => vec![
                Object::string_literal(b"name.txt".to_vec()),
                Object::Reference(first),
                Object::string_literal(b"old.txt".to_vec()),
                Object::Reference(second),
            ],
        });
        let tree_id = document.add_object(dictionary! {
            "EmbeddedFiles" => Object::Reference(names_id),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Names" => Object::Reference(tree_id),
        });
        document.trailer.set("Root", catalog_id);

        let attachments = document_attachments(&document);
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].name, "name.txt");
        assert_eq!(attachments[0].stream, Some(payload_f));
        assert_eq!(attachments[1].name, "old.txt");
        assert_eq!(attachments[1].stream, Some(payload_dos));
    }
}
