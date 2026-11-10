//! Regression: real-world /ToUnicode quirks must still decode.
//!
//! - bug921409.pdf: pdfapi2 misspells `currentdict` as `currendict` in the
//!   endcmap tail; the section parser must tolerate it like pdfium and
//!   pdf.js do (both parse word-wise).
//! - bug898853.pdf: pdfapi2 writes 1-byte bfrange keys (`<42> <5f>`) for an
//!   Identity-H font whose content paints 2-byte codes; lookups must fall
//!   back to the numeric value, matching pdf.js's value-keyed map.

use torcular_content::Font;
use torcular_syntax::lopdf::Object;
use torcular_syntax::{Document, PdfFile};

fn font_of(name: &str) -> Font {
    let path = format!(
        "{}/../../../refs/engines/pdf.js/test/pdfs/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
    let doc = PdfFile::from_bytes(bytes).document().expect("parse");
    for (_, object) in &doc.objects {
        let Ok(dict) = object.as_dict() else {
            continue;
        };
        let is_type0 = dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .is_ok_and(|sub| sub == b"Type0");
        if is_type0 {
            return Font::from_dict(&doc, dict);
        }
    }
    panic!("no Type0 font in {name}");
}

#[test]
fn probe_simple_font_encoding_source() {
    let name = std::env::var("TORCULAR_PROBE_PDF").unwrap_or_else(|_| String::new());
    if name.is_empty() {
        return;
    }
    let path = format!(
        "{}/../../../refs/engines/pdf.js/test/pdfs/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    let bytes = std::fs::read(&path).expect("fixture");
    let doc = PdfFile::from_bytes(bytes).document().expect("parse");
    for (_, object) in &doc.objects {
        let Ok(dict) = object.as_dict() else { continue };
        let is_font = dict
            .get(b"Type")
            .and_then(Object::as_name)
            .is_ok_and(|name| name == b"Font");
        if !is_font {
            continue;
        }
        let font = Font::from_dict(&doc, dict);
        eprintln!(
            "font: base={:?} type1={} cff={} flags={:#x} simple_text@0xA6={:?} @0x1A={:?} @0xE8={:?} @0x41={:?} @0x72={:?} names@0x41={:?}",
            font.base_name,
            font.type1_data.is_some(),
            font.parsed_cff.is_some(),
            font.flags,
            font.simple_text.get(&0xA6),
            font.simple_text.get(&0x1A),
            font.simple_text.get(&0xE8),
            font.simple_text.get(&0x41),
            font.simple_text.get(&0x72),
            font.simple_glyph_names.get(0x41usize),
        );
        let encoding = dict
            .get(b"Encoding")
            .map(|object| format!("{object:?}"))
            .unwrap_or_else(|_| "none".to_string());
        let truncated: String = encoding.chars().take(240).collect();
        eprintln!("  PDF /Encoding: {}", truncated);
        eprintln!(
            "  cid: utf16={} identity={} cid_from_code={} cid_unicode={} to_unicode={} decode(0x41,2)={:?} decode(0x72,2)={:?}",
            font.unicode_utf16,
            font.identity_encoding,
            font.cid_from_code.is_some(),
            font.cid_unicode.is_some(),
            font.to_unicode.is_some(),
            font.decode(0x41, 2),
            font.decode(0x72, 2),
        );

    }
}

#[test]
fn currendict_misspelling_still_parses_tounicode() {
    let font = font_of("bug921409.pdf");
    assert!(font.to_unicode.is_some(), "ToUnicode must parse");
    // <0055> -> <0074> 't', <0046> -> <0065> 'e': the painted codes spell
    // "test", not the raw "UFTU".
    assert_eq!(font.decode(0x55, 2), "t");
    assert_eq!(font.decode(0x46, 2), "e");
    assert_eq!(font.decode(0x54, 2), "s");
}

#[test]
fn one_byte_keys_resolve_two_byte_codes() {
    let font = font_of("bug898853.pdf");
    assert!(font.to_unicode.is_some(), "ToUnicode must parse");
    // <09> <40> <0028>: code 0x24 -> 'C'; <42> <5f> <0061>: 0x4f -> 'n'.
    assert_eq!(font.decode(0x24, 2), "C");
    assert_eq!(font.decode(0x4f, 2), "n");
    assert_eq!(font.decode(0x42, 2), "a");
    // The extracted word is "Canadian".
    let codes = [0x24u32, 0x42, 0x4f, 0x42, 0x45, 0x4a, 0x42, 0x4f];
    let word = codes
        .iter()
        .map(|code| font.decode(*code, 2))
        .collect::<String>();
    assert_eq!(word, "Canadian");
}
