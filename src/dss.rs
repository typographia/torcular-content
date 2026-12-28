//! `/DSS` validation data extraction for offline PAdES LTV checks.

use torcular_syntax::lopdf::Object;
use torcular_syntax::Document;

/// Raw validation data embedded in a document's catalog `/DSS`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DssData {
    /// DER-encoded certificates from `/Certs` and VRI `/Cert` entries.
    pub certs: Vec<Vec<u8>>,
    /// DER-encoded OCSP responses from `/OCSPs` and VRI `/OCSP` entries.
    pub ocsps: Vec<Vec<u8>>,
    /// DER-encoded CRLs from `/CRLs` and VRI `/CRL` entries.
    pub crls: Vec<Vec<u8>>,
}

impl DssData {
    pub fn is_empty(&self) -> bool {
        self.certs.is_empty() && self.ocsps.is_empty() && self.crls.is_empty()
    }
}

/// Reads the document catalog `/DSS` validation stores, including VRI-only
/// entries, with duplicate objects collapsed.
pub fn document_dss(document: &Document) -> DssData {
    let mut data = DssData::default();
    let Ok(catalog) = document.catalog() else {
        return data;
    };
    let Ok(dss) = catalog.get_deref(b"DSS", document) else {
        return data;
    };
    let Ok(dss) = dss.as_dict() else {
        return data;
    };
    collect_keys(document, dss, b"Certs", &mut data.certs);
    collect_keys(document, dss, b"OCSPs", &mut data.ocsps);
    collect_keys(document, dss, b"CRLs", &mut data.crls);
    if let Ok(vri) = dss.get_deref(b"VRI", document) {
        if let Ok(vri) = vri.as_dict() {
            for (_, entry) in vri.iter() {
                let entry = match entry {
                    Object::Reference(id) => document.get_dictionary(*id).ok(),
                    other => other.as_dict().ok(),
                };
                let Some(entry) = entry else {
                    continue;
                };
                collect_keys(document, entry, b"Cert", &mut data.certs);
                collect_keys(document, entry, b"OCSP", &mut data.ocsps);
                collect_keys(document, entry, b"CRL", &mut data.crls);
            }
        }
    }
    data
}

fn collect_keys(
    document: &Document,
    dict: &torcular_syntax::lopdf::Dictionary,
    key: &[u8],
    out: &mut Vec<Vec<u8>>,
) {
    let Ok(value) = dict.get_deref(key, document) else {
        return;
    };
    let Ok(array) = value.as_array() else {
        return;
    };
    for item in array {
        if let Some(bytes) = item_stream_bytes(document, item) {
            if !out.iter().any(|existing| existing == &bytes) {
                out.push(bytes);
            }
        }
    }
}

fn item_stream_bytes(document: &Document, item: &Object) -> Option<Vec<u8>> {
    let stream = match item {
        Object::Reference(id) => document.get_object(*id).ok()?.as_stream().ok()?,
        Object::Stream(stream) => stream,
        _ => return None,
    };
    stream
        .decompressed_content()
        .ok()
        .or_else(|| Some(stream.content.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, ObjectId, Stream};

    fn pdf_with_dss() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.0.into(), 200.into(), 200.into()],
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let cert_id = document.add_object(Stream::new(dictionary! {}, vec![1, 2, 3]));
        let ocsp_id = document.add_object(Stream::new(dictionary! {}, vec![4, 5]));
        let crl_id = document.add_object(Stream::new(dictionary! {}, vec![6, 7]));
        let vri_entry = dictionary! {
            "Cert" => vec![Object::Reference(cert_id)],
            "OCSP" => vec![Object::Reference(ocsp_id)],
            "CRL" => vec![Object::Reference(crl_id)],
        };
        let dss_id = document.add_object(dictionary! {
            "Certs" => vec![Object::Reference(cert_id)],
            "OCSPs" => vec![Object::Reference(ocsp_id)],
            "CRLs" => vec![Object::Reference(crl_id)],
            "VRI" => dictionary! { "AABB" => vri_entry },
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "DSS" => dss_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn reads_global_and_vri_entries_without_duplicates() {
        let bytes = pdf_with_dss();
        let document = Document::load_mem(&bytes).unwrap();
        let data = document_dss(&document);
        assert_eq!(data.certs, vec![vec![1, 2, 3]]);
        assert_eq!(data.ocsps, vec![vec![4, 5]]);
        assert_eq!(data.crls, vec![vec![6, 7]]);
        assert!(!data.is_empty());
    }

    #[test]
    fn missing_dss_is_empty() {
        let mut document = Document::new();
        let pages_id: ObjectId = document.new_object_id();
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        assert!(document_dss(&document).is_empty());
    }
}
