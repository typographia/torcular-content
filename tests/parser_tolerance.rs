//! Parser tolerance for the two tiny pdfium crash fixtures (ISO 32000-1
//! Table 1 white-space and malformed nested stream dictionaries), using
//! constructed bytes so the tests do not depend on `refs/`.

use torcular_content::{document_info, Interpreter};
use torcular_syntax::PdfFile;

fn page_texts(bytes: Vec<u8>) -> (usize, Vec<String>) {
    let document = PdfFile::from_bytes(bytes)
        .document_with_password(None)
        .expect("document opens");
    let info = document_info(&document).expect("page tree resolves");
    let mut lines = Vec::new();
    for page in &info.pages {
        let mut interpreter =
            Interpreter::for_text(&document, page.object_id, page.index, page.page_box.clone());
        interpreter
            .run_page(&document, page.object_id)
            .expect("text page runs");
        let layout = interpreter.finish_ungrouped();
        let text_page = layout.build_pdfium_text_page();
        lines.extend(text_page.lines.into_iter().map(|line| line.text));
    }
    (info.pages.len(), lines)
}

#[test]
fn nul_whitespace_in_references_still_resolves_and_extracts_text() {
    let content = b"BT /F1 12 Tf 10 100 Td (Hi) Tj ET";
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(b"1 0 obj<</Type/Catalog/Pages 2 0\0R>>endobj\n");
    pdf.extend_from_slice(
        b"2 0 obj<</Type/Pages/Kids[3 0\0R]/Count 1/MediaBox[0 0 200 200]>>endobj\n",
    );
    pdf.extend_from_slice(
        b"3 0 obj<</Type/Page/Parent 2 0\0R/Contents 4 0\0R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n",
    );
    pdf.extend_from_slice(format!("4 0 obj<</Length {}>>stream\n", content.len()).as_bytes());
    pdf.extend_from_slice(content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(b"5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n");
    pdf.extend_from_slice(b"trailer<</Root 1 0\0R>>");

    let (pages, lines) = page_texts(pdf);
    assert_eq!(pages, 1);
    assert!(
        lines.iter().any(|line| line.contains("Hi")),
        "NUL references should resolve the page and font: {lines:?}"
    );
}

#[test]
fn nul_in_reference_crash_fixture_opens_as_one_page() {
    // Constructed equivalent of pdfium's 93-byte bug_782596.pdf: a NUL byte
    // in a reference (`1 0\0R`), a bare `%PDF` header and no xref table.
    let fixture = b"%PDF\n1 0 obj<</Pages 1 0\0R/Contents 1 1 R>>stream\n9 Tf(\xad )'(\xad)'\nendobj trailer<</Root 1 0\0R>>";
    assert_eq!(fixture.len(), 93);
    let (pages, lines) = page_texts(fixture.to_vec());
    assert_eq!(pages, 1);
    assert!(
        lines.is_empty(),
        "the dangling `/Contents 1 1 R` has no stream: {lines:?}"
    );
}

#[test]
fn malformed_nested_dict_crash_fixture_opens_as_one_page() {
    // Constructed equivalent of pdfium's 330-byte bug_828049.pdf: the
    // stream dictionary is missing the closing `>>` of two nested dicts
    // before `stream`.
    let mut fixture = b"%PDF\n1 0 obj<</Pages<</Contents \n<<\n>>stream\n".to_vec();
    fixture.extend(std::iter::repeat_n(b'0', 256));
    fixture.extend_from_slice(b"\nendobj\ntrailer<</Root 1 0 R>>");
    let (pages, lines) = page_texts(fixture);
    assert_eq!(pages, 1);
    assert!(lines.is_empty(), "no content stream survives: {lines:?}");
}

#[test]
fn malformed_nested_dict_without_stream_terminator_is_rejected() {
    // The stream-keyword recovery must stay scoped to stream dictionaries; a
    // genuinely malformed nested dictionary elsewhere still fails.
    let malformed =
        b"%PDF-1.4\n1 0 obj<</Pages<</Contents<<\n>>BOGUS\nendobj\ntrailer<</Root 1 0 R>>".to_vec();
    assert!(PdfFile::from_bytes(malformed).document().is_err());
}
