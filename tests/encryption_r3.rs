//! Regression vector for ISO 32000-1 §7.6.3.3 V1 / R 3 (40-bit RC4) and the
//! pdfium bug_1124998 fixture.  The fixture is password-protected with the
//! documented user password "test" (not an empty password): its `/O`, `/U`,
//! `/P` and `/ID` values pin the 50-round MD5 key derivation and R3 /U check.

use torcular_syntax::lopdf::{dictionary, Document, Object};
use torcular_syntax::PdfFile;

const O: [u8; 32] = [
    0xeb, 0xbe, 0xe0, 0xaa, 0x91, 0x88, 0xac, 0x6d, 0x4c, 0x94, 0xcb, 0x11, 0x3e, 0x6f, 0xc4, 0x65,
    0xb2, 0xd0, 0x5e, 0xfe, 0x9b, 0x9c, 0x81, 0xe5, 0x49, 0x03, 0xf2, 0xa1, 0xd9, 0xcb, 0x27, 0x2b,
];
const U: [u8; 32] = [
    0x84, 0x83, 0x18, 0x1e, 0xbc, 0x92, 0xa0, 0x76, 0x65, 0xb8, 0x4c, 0x2e, 0x06, 0xc3, 0x9f, 0x0f,
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08,
];
const ID: [u8; 16] = [
    0x67, 0x5e, 0x56, 0x0b, 0xcc, 0xc1, 0x50, 0x27, 0xc9, 0xf2, 0x38, 0x73, 0x0f, 0x13, 0x64, 0x82,
];

fn vector_document() -> Document {
    let mut document = Document::new();
    let encrypt_id = document.add_object(dictionary! {
        "Filter" => "Standard",
        "V" => 1,
        "R" => 3,
        "Length" => 40,
        "P" => 4_294_967_292i64,
        "O" => Object::string_literal(O.to_vec()),
        "U" => Object::string_literal(U.to_vec()),
    });
    document
        .trailer
        .set("Encrypt", Object::Reference(encrypt_id));
    document.trailer.set(
        "ID",
        vec![
            Object::string_literal(ID.to_vec()),
            Object::string_literal(ID.to_vec()),
        ],
    );
    document
}

#[test]
fn v1_r3_matches_the_bug_1124998_algorithm_vector() {
    let document = vector_document();
    assert!(document.authenticate_password("test").is_ok());
    assert!(document.authenticate_password("").is_err());
    assert!(document.authenticate_password("wrong").is_err());
    assert!(document.authenticate_user_password("test").is_ok());
    assert!(document.authenticate_owner_password("").is_err());
}

#[test]
fn bug_1124998_fixture_opens_with_test_and_rejects_empty_password() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../refs/engines/pdfium/testing/resources/bug_1124998.pdf"
    );
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let file = PdfFile::from_bytes(bytes);
    assert!(file.document_with_password(None).is_err());
    assert!(file.document_with_password(Some("")).is_err());
    let document = file
        .document_with_password(Some("test"))
        .expect("documented user password authenticates");
    let pages = document.get_pages();
    assert_eq!(pages.len(), 1);
    let content = document.get_page_content(*pages.get(&1).unwrap());
    let text = String::from_utf8_lossy(&content);
    assert!(text.contains("(Hello, world!)"), "{text}");
}
