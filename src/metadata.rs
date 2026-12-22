//! Document-level metadata: the `/Info` dictionary and the XMP packet.
//!
//! PDF strings are byte strings in PDFDocEncoding or UTF-16BE with a BOM.  The
//! helper here decodes both, plus UTF-8-with-BOM seen in some real files.
//!
//! # Precedence
//!
//! ISO 32000-1 §14.3.3 makes `/Info` the document information dictionary and
//! the catalog `/Metadata` stream the Extensible Metadata Platform (XMP, ISO
//! 16684-1) carrier.  When both describe the same property, the standard's
//! rule is that the values shall be equivalent; real files disagree.  We read
//! `/Info` first and use the XMP packet only to fill keys `/Info` does not
//! carry, so a key present in `/Info` always wins on a per-key basis.  A
//! packet that cannot be parsed is ignored silently.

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

/// The values carried by an XMP packet, already decoded.
///
/// `dc:creator` is the author; `dc:description` is the subject.  Dates are
/// returned verbatim (XMP uses ISO 8601 here, `/Info` uses `D:…`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XmpMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
    pub creation_date: Option<String>,
    pub modification_date: Option<String>,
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
    metadata.xmp = xmp_stream_bytes(document);
    if let Some(bytes) = &metadata.xmp {
        // XMP is UTF-8 by definition (ISO 16684-1).  A packet that does not
        // decode is treated like an unparseable one: `/Info` stands alone.
        if let Ok(packet) = std::str::from_utf8(bytes) {
            let xmp = parse_xmp(packet);
            metadata.title = metadata.title.or(xmp.title);
            metadata.author = metadata.author.or(xmp.author);
            metadata.subject = metadata.subject.or(xmp.subject);
            metadata.keywords = metadata.keywords.or(xmp.keywords);
            metadata.creator = metadata.creator.or(xmp.creator);
            metadata.producer = metadata.producer.or(xmp.producer);
            metadata.creation_date = metadata.creation_date.or(xmp.creation_date);
            metadata.modification_date = metadata.modification_date.or(xmp.modification_date);
        }
    }
    metadata
}

fn info_dictionary(document: &Document) -> Option<&torcular_syntax::Dictionary> {
    match document.trailer.get_opt(b"Info")? {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

/// The catalog `/Metadata` stream's decoded bytes, if it carries an XMP packet.
fn xmp_stream_bytes(document: &Document) -> Option<Vec<u8>> {
    let catalog = document.catalog().ok()?;
    let object = match catalog.get_opt(b"Metadata")? {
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

/// Returns the verbatim XMP packet from the catalog `/Metadata` stream.
pub fn xmp_packet(document: &Document) -> Option<String> {
    let bytes = xmp_stream_bytes(document)?;
    String::from_utf8(bytes).ok()
}

/// Reads the Dublin Core / `pdf:` keys out of an XMP packet.
///
/// This is a deliberately small scanner, not an XML parser: XMP packets are
/// regular enough that the leaf value can be found by element name.  Any
/// missing or malformed key simply yields `None`.
pub fn parse_xmp(packet: &str) -> XmpMetadata {
    XmpMetadata {
        title: element_text(packet, "dc:title"),
        author: element_text(packet, "dc:creator"),
        subject: element_text(packet, "dc:description"),
        keywords: element_text(packet, "pdf:Keywords"),
        creator: element_text(packet, "xmp:CreatorTool"),
        producer: element_text(packet, "pdf:Producer"),
        creation_date: element_text(packet, "xmp:CreateDate"),
        modification_date: element_text(packet, "xmp:ModifyDate"),
    }
}

/// Finds `<tag ...>…</tag>` and returns the inner text.
fn find_element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(offset) = xml[from..].find('<') {
        let start = from + offset;
        if let Some(rest) = xml[start + 1..].strip_prefix(tag) {
            let boundary = rest.as_bytes().first().copied().unwrap_or(b'>');
            if matches!(boundary, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
                if boundary == b'/' {
                    return None;
                }
                let open_end = start + 1 + tag.len() + rest.find('>')?;
                let body = &xml[open_end + 1..];
                let close_rel = body.find(&format!("</{tag}>")[..])?;
                return Some(&body[..close_rel]);
            }
        }
        from = start + 1;
    }
    None
}

/// The leaf value of an element: the first `<rdf:li>` when the element wraps
/// an RDF container (`dc:title`, `dc:creator`, `dc:description`), otherwise
/// the element's own text.
fn element_text(xml: &str, tag: &str) -> Option<String> {
    let inner = find_element(xml, tag)?;
    let leaf = find_element(inner, "rdf:li").unwrap_or(inner);
    let text = strip_cdata(leaf).trim();
    if text.is_empty() {
        None
    } else {
        Some(unescape_xml(text))
    }
}

fn strip_cdata(text: &str) -> &str {
    let trimmed = text.trim();
    trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|rest| rest.strip_suffix("]]>"))
        .unwrap_or(trimmed)
}

fn unescape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let entity = &rest[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                if let Some(code) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|dec| dec.parse::<u32>().ok())
                    })
                    .and_then(char::from_u32)
                {
                    out.push(code);
                } else {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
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

    #[test]
    fn xmp_values_fill_only_the_keys_info_does_not_carry() {
        let mut document = Document::new();
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal(b"Info title".to_vec()),
        });
        document.trailer.set("Info", Object::Reference(info_id));
        let packet = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:dc="http://purl.org/dc/elements/1.1/"
    xmlns:pdf="http://ns.adobe.com/pdf/1.3/"
    xmlns:xmp="http://ns.adobe.com/xap/1.0/">
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">XMP title</rdf:li></rdf:Alt></dc:title>
   <dc:creator><rdf:Seq><rdf:li>XMP author</rdf:li></rdf:Seq></dc:creator>
   <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Subject &amp; more</rdf:li></rdf:Alt></dc:description>
   <pdf:Keywords>one, two</pdf:Keywords>
   <pdf:Producer>torcular</pdf:Producer>
   <xmp:CreateDate>2024-01-02T03:04:05Z</xmp:CreateDate>
   <xmp:ModifyDate>2024-02-03T04:05:06Z</xmp:ModifyDate>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let stream = document.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            packet.as_bytes().to_vec(),
        ));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Metadata" => Object::Reference(stream),
        });
        document.trailer.set("Root", catalog_id);

        let metadata = document_metadata(&document);
        // /Info wins for a key it carries.
        assert_eq!(metadata.title.as_deref(), Some("Info title"));
        assert_eq!(metadata.author.as_deref(), Some("XMP author"));
        assert_eq!(metadata.subject.as_deref(), Some("Subject & more"));
        assert_eq!(metadata.keywords.as_deref(), Some("one, two"));
        assert_eq!(metadata.producer.as_deref(), Some("torcular"));
        assert_eq!(
            metadata.creation_date.as_deref(),
            Some("2024-01-02T03:04:05Z")
        );
        assert_eq!(
            metadata.modification_date.as_deref(),
            Some("2024-02-03T04:05:06Z")
        );

        // xmp_packet returns the stream verbatim.
        assert_eq!(xmp_packet(&document).as_deref(), Some(packet));
    }

    #[test]
    fn malformed_packets_fall_back_to_info() {
        let mut document = Document::new();
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal(b"Info title".to_vec()),
            "Author" => Object::string_literal(b"Info author".to_vec()),
        });
        document.trailer.set("Info", Object::Reference(info_id));
        let stream = document.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<dc:title>unterminated".to_vec(),
        ));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Metadata" => Object::Reference(stream),
        });
        document.trailer.set("Root", catalog_id);

        let metadata = document_metadata(&document);
        assert_eq!(metadata.title.as_deref(), Some("Info title"));
        assert_eq!(metadata.author.as_deref(), Some("Info author"));
    }
}
