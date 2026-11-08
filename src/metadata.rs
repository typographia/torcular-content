//! Document-level metadata: the `/Info` dictionary and the XMP packet.
//!
//! PDF strings are byte strings in PDFDocEncoding or UTF-16BE with a BOM.  The
//! helper here decodes both, plus UTF-8-with-BOM seen in some real files.

use std::collections::BTreeMap;

use torcular_syntax::{Document, Object};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
    pub creation_date: Option<String>,
    pub modification_date: Option<String>,
    /// Non-standard `/Info` entries, kept as decoded strings.
    pub custom: BTreeMap<String, String>,
    /// Raw XMP packet from the catalog `/Metadata` stream.
    pub xmp: Option<Vec<u8>>,
}

pub fn document_metadata(document: &Document) -> DocumentMetadata {
    let mut metadata = DocumentMetadata::default();
    if let Some(info) = info_dictionary(document) {
        for (key, value) in info.iter() {
            let Some(text) = object_text(document, value) else {
                continue;
            };
            match key.as_slice() {
                b"Title" => metadata.title = Some(text),
                b"Author" => metadata.author = Some(text),
                b"Subject" => metadata.subject = Some(text),
                b"Keywords" => metadata.keywords = Some(text),
                b"Creator" => metadata.creator = Some(text),
                b"Producer" => metadata.producer = Some(text),
                b"CreationDate" => metadata.creation_date = Some(text),
                b"ModDate" => metadata.modification_date = Some(text),
                _ => {
                    metadata
                        .custom
                        .insert(String::from_utf8_lossy(key).into_owned(), text);
                }
            }
        }
    }
    metadata.xmp = xmp_packet(document);
    metadata
}

fn info_dictionary(document: &Document) -> Option<&torcular_syntax::Dictionary> {
    match document.trailer.get(b"Info").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn xmp_packet(document: &Document) -> Option<Vec<u8>> {
    let catalog = document.catalog().ok()?;
    let object = match catalog.get(b"Metadata").ok()? {
        Object::Reference(id) => document.get_object(*id).ok()?,
        object => object,
    };
    let stream = object.as_stream().ok()?;
    // ISO 32000-1 table 315: XMP is a stream with /Type /Metadata and
    // /Subtype /XML (pdfium IsMetaDataStreamDictionary,
    // cpdf_stream.cpp:36-40).  Both are required.
    let name_is = |key: &[u8], expected: &[u8]| {
        stream
            .dict
            .get(key)
            .ok()
            .and_then(|object| object.as_name().ok())
            .is_some_and(|name| name == expected)
    };
    if !name_is(b"Type", b"Metadata") || !name_is(b"Subtype", b"XML") {
        return None;
    }
    stream.get_plain_content().ok()
}

fn object_text(document: &Document, object: &Object) -> Option<String> {
    match object {
        Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
        Object::Reference(id) => object_text(document, document.get_object(*id).ok()?),
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

/// Decodes a PDF text string.  UTF-16BE/LE with a BOM and UTF-8 with a BOM are
/// recognised; otherwise the bytes are interpreted as PDFDocEncoding, which
/// agrees with Latin-1 for the common printable range.
pub fn decode_pdf_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (pairs, _) = bytes[2..].as_chunks::<2>();
        let units = pairs
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
        return String::from_utf16_lossy(&units.collect::<Vec<_>>());
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (pairs, _) = bytes[2..].as_chunks::<2>();
        let units = pairs
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        return String::from_utf16_lossy(&units.collect::<Vec<_>>());
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};
    use torcular_syntax::Stream;

    #[test]
    fn decodes_utf16_and_latin1_strings() {
        assert_eq!(decode_pdf_string(&[0xFE, 0xFF, 0x00, 0x41]), "A");
        assert_eq!(decode_pdf_string(&[0x41, 0xE9]), "Aé");
    }

    #[test]
    fn reads_info_and_custom_entries() {
        let mut document = Document::new();
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal("Title".as_bytes().to_vec()),
            "Author" => Object::string_literal("Auteur".as_bytes().to_vec()),
            "Custom" => Object::string_literal("value".as_bytes().to_vec()),
        });
        document.trailer.set("Info", Object::Reference(info_id));
        let metadata = document_metadata(&document);
        assert_eq!(metadata.title.as_deref(), Some("Title"));
        assert_eq!(metadata.author.as_deref(), Some("Auteur"));
        assert_eq!(
            metadata.custom.get("Custom").map(String::as_str),
            Some("value")
        );
    }
    #[test]
    fn xmp_requires_metadata_and_xml_and_supports_direct_streams() {
        let mut document = Document::new();
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal(b"Info title".to_vec()),
        });
        document.trailer.set("Info", Object::Reference(info_id));
        let stream = document.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta/>".to_vec(),
        ));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Metadata" => Object::Reference(stream),
        });
        document.trailer.set("Root", catalog_id);

        let metadata = document_metadata(&document);
        assert_eq!(metadata.title.as_deref(), Some("Info title"));
        assert_eq!(metadata.xmp.as_deref(), Some(b"<x:xmpmeta/>".as_slice()));

        // A stream without /Type /Metadata or /Subtype /XML is not XMP.
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Metadata" => Object::Stream(Stream::new(
                dictionary! { "Type" => "Metadata" },
                b"<x/>".to_vec(),
            )),
        });
        document.trailer.set("Root", catalog_id);
        assert_eq!(document_metadata(&document).xmp, None);
    }
}
