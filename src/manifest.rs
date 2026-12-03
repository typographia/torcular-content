//! Canonical content manifest for reproducibility checks.
//!
//! The manifest hashes the file bytes and every page's *decrypted and
//! decompressed* content stream, then folds them into a root hash.  It is
//! independent of cross-reference layout, so two writers that produce the
//! same page content agree even when object ordering differs.

use sha2::{Digest, Sha256};
use torcular_syntax::lopdf::Document;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestPage {
    /// Zero-based page index.
    pub index: u32,
    pub content_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub file_sha256: String,
    pub bytes: usize,
    pub version: String,
    pub pages: Vec<ManifestPage>,
    /// Hash over the version and every page content hash.
    pub root_sha256: String,
}

/// Build the manifest for an already-loaded document and its file bytes.
pub fn document_manifest(document: &Document, bytes: &[u8]) -> Manifest {
    let pages = document
        .get_pages()
        .into_iter()
        .map(|(number, id)| {
            let content = document.get_page_content(id);
            ManifestPage {
                index: number.saturating_sub(1),
                content_sha256: hex(&Sha256::digest(&content)),
            }
        })
        .collect::<Vec<_>>();
    let mut root = Sha256::new();
    root.update(b"torcular-manifest-v1\n");
    root.update(document.version.as_bytes());
    for page in &pages {
        root.update(page.content_sha256.as_bytes());
    }
    let root_sha256 = hex(&root.finalize());
    Manifest {
        file_sha256: hex(&Sha256::digest(bytes)),
        bytes: bytes.len(),
        version: document.version.clone(),
        pages,
        root_sha256,
    }
}

fn hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 2);
    for byte in data {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_stable_and_covers_every_page() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/a11y_160f.pdf"
        ))
        .expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes.clone());
        let document = file.document().expect("document");
        let manifest = document_manifest(&document, &bytes);
        assert_eq!(manifest.pages.len(), document.get_pages().len());
        assert_eq!(manifest.file_sha256.len(), 64);
        assert_eq!(manifest.root_sha256.len(), 64);
        let again = document_manifest(&document, &bytes);
        assert_eq!(manifest, again);
    }
}
