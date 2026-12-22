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

fn run_font_probe(pdf_name: &str) {
    let path = format!(
        "{}/../../../refs/engines/pdf.js/test/pdfs/{}",
        env!("CARGO_MANIFEST_DIR"),
        pdf_name
    );
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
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
            "font: base={:?} subtype={:?} flags={:#x} symbolic={}",
            font.base_name,
            dict.get(b"Subtype")
                .and_then(|o| o.as_name())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .unwrap_or_default(),
            font.flags,
            font.flags & 0x4 != 0,
        );
        eprintln!(
            "  cid_from_code={} cid_unicode={} to_unicode={} standard_font_cid={} utf16={} identity={}",
            font.cid_from_code.is_some(),
            font.cid_unicode.is_some(),
            font.to_unicode.is_some(),
            font.standard_font_cid,
            font.unicode_utf16,
            font.identity_encoding,
        );
        eprintln!("  simple_text@0x95: {:?}", font.simple_text.get(&0x95));
        eprintln!("  decode(0x95,1) = {:?}", font.decode(0x95, 1));
        eprintln!("  simple_text.len() = {}", font.simple_text.len());
        eprintln!("  has_encoding_entry: {}", dict.get(b"Encoding").is_ok());
        eprintln!("  has_tounicode: {}", dict.get(b"ToUnicode").is_ok());
        eprintln!(
            "  encoding value: {:?}",
            dict.get(b"Encoding").map(|o| format!("{o:?}"))
        );
        if let Ok(enc) = dict.get_deref(b"Encoding", &doc) {
            if let Ok(enc_dict) = enc.as_dict() {
                eprintln!("  enc dict keys: {:?}", {
                    let mut keys = Vec::new();
                    for (key, _) in enc_dict.iter() {
                        keys.push(String::from_utf8_lossy(key).into_owned());
                    }
                    keys
                });
            }
        }
        eprintln!("  has_encoding_entry: {}", dict.get(b"Encoding").is_ok());
        eprintln!("  has_tounicode: {}", dict.get(b"ToUnicode").is_ok());
        eprintln!(
            "  encoding value: {:?}",
            dict.get(b"Encoding").map(|o| format!("{o:?}"))
        );
        if let Ok(enc) = dict.get_deref(b"Encoding", &doc) {
            if let Ok(enc_dict) = enc.as_dict() {
                eprintln!("  enc dict keys: {:?}", {
                    let mut keys = Vec::new();
                    for (key, _) in enc_dict.iter() {
                        keys.push(String::from_utf8_lossy(key).into_owned());
                    }
                    keys
                });
            }
        }
        if let Ok(desc) = dict.get_deref(b"FontDescriptor", &doc) {
            if let Ok(desc_dict) = desc.as_dict() {
                eprintln!(
                    "  desc /Flags: {:?}",
                    desc_dict.get(b"Flags").and_then(|o| o.as_i64())
                );
            }
        }
    }
}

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
    if name.ends_with(".pdf") {
        run_font_probe(&name);
        return;
    }
    let path = format!(
        "{}/../../../refs/engines/pdf.js/test/pdfs/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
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

#[test]
fn issue20930_identity_v_tounicode_decodes() {
    let font = font_of("issue20930.pdf");
    assert!(font.to_unicode.is_some(), "ToUnicode must parse");
    assert_eq!(font.decode(0x24, 2), "A");
    assert_eq!(font.decode(0x28, 2), "E");
}
