    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::Stream;

    #[test]
    fn differences_named_code_suppresses_base_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    97.into(),
                    Object::Name(b"LW010000".to_vec().into()),
                    Object::Name(b"LX010000".to_vec().into()),
                ],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // 97/98 are named (unmappable): char-code identity, no florin.
        assert_eq!(font.decode(97, 1), "a");
        assert_eq!(font.decode(98, 1), "b");
        // 166 stays at its base StandardEncoding text.
        assert_eq!(font.decode(166, 1), "\u{192}"); // florin, not named
                                                    // An AGL name in Differences still maps through the AGL.
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![166.into(), Object::Name(b"Thorn".to_vec().into())],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(166, 1), "\u{de}"); // Thorn
    }

    #[test]
    fn differences_notdef_code_contributes_no_printable_text() {
        // issue11403_reduced.pdf: /Differences names codes 0xC2 and 0xA0
        // /.notdef.  pdfium resolves the codes to whitespace through the
        // /Differences table (' 2. Eat a healthy diet.'); the raw-char
        // fallback printed "Â" for 0xC2.  pdf.js alone shows "´2.".
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    160.into(),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    Object::Name(b".notdef".to_vec().into()),
                    194.into(),
                    Object::Name(b".notdef".to_vec().into()),
                ],
            },
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // Both .notdef codes resolve to whitespace, not raw Latin-1 chars.
        assert_eq!(font.decode(194, 1), " ");
        assert_eq!(font.decode(160, 1), " ");
        assert_eq!(font.decode(163, 1), " ");
        // An unnamed neighbour keeps its base text.
        assert_eq!(font.decode(97, 1), "a");
    }

    #[test]
    fn empty_to_unicode_does_not_suppress_the_default_ladder() {
        // issue1350: the embedded symbolic Arial subsets carry a shell
        // /ToUnicode CMap (`0 beginbfchar` — no entries).  pdf.js gates on
        // the map's size, so the codes fall to the symbolic default
        // (MacRoman: 0xA5 -> U+2022 bullet, 0xD5 -> U+2019); the raw
        // Latin-1 code points '¥'/'Õ' would be the presence-gated result.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
0 beginbfchar

endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "AACADT+ArialMT",
            "FirstChar" => 32,
            "LastChar" => 255,
            "Widths" => vec![500.into()],
            "FontDescriptor" => dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "AACADT+ArialMT",
                "Flags" => 4, // symbolic
                "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            },
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(0xA5, 1), "\u{2022}"); // bullet, not '¥'
        assert_eq!(font.decode(0xD5, 1), "\u{2019}"); // quoteright, not 'Õ'
                                                      // A ToUnicode that maps something still suppresses the ladder
                                                      // (issue6721: codes it omits stay at the raw char).
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00><ff>
endcodespacerange
1 beginbfchar
<41><0041>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "AACADT+ArialMT",
            "FontDescriptor" => dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "AACADT+ArialMT",
                "Flags" => 4,
                "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            },
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(0xE0, 1), "\u{e0}"); // raw, not MacRoman dagger-double
    }

    #[test]
    fn type1_builtin_encoding_overlays_differences_base() {
        // issue6132: TeX cmr fonts with an /Encoding dict that names
        // /Differences but no /BaseEncoding.  The ligature slots
        // (0x0E ffi, 0x0D fl, ...) are absent from both the Differences
        // array and StandardEncoding; pdf.js's adjustType1ToUnicode fills
        // them from the font program's built-in encoding.
        let type1_program = b"%!PS-AdobeFont-1.0: TeXLigTest 001.001
/FontName /TeXLigTest def
/Encoding 256 array
0 1 255 {1 index exch /.notdef put} for
dup 13 /fl put
dup 14 /ffi put
readonly def
currentfile eexec
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
cleartomark
";
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {
                "Length1" => type1_program.len() as i64,
            },
            type1_program.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "TeXLigTest",
            "Flags" => 4,
            "FontFile" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(0),
                Object::Name(b"Gamma".to_vec().into()),
                Object::Integer(13),
                Object::Name(b"fl".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "TeXLigTest",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // Differences name still wins on its own codes.
        assert_eq!(font.decode(13, 1), "\u{fb02}"); // fl via the Differences AGL name
                                                    // 0x0E comes from the font program's built-in encoding, not
                                                    // StandardEncoding (empty) or the raw char.
        assert_eq!(font.decode(0x0E, 1), "\u{fb03}"); // ffi
                                                      // Codes the built-in encoding leaves at .notdef keep the base text.
        assert_eq!(font.decode(0x41, 1), "A"); // base StandardEncoding
    }

    #[test]
    fn type1_differences_with_base_encoding_keep_the_explicit_base() {
        // adjustType1ToUnicode only fills from the built-in encoding when
        // the /Encoding dict names no /BaseEncoding; an explicit base keeps
        // its text for codes the Differences do not name.
        let type1_program = b"%!PS-AdobeFont-1.0: TeXLigTest 001.001
/FontName /TeXLigTest def
/Encoding 256 array
0 1 255 {1 index exch /.notdef put} for
dup 14 /ffi put
readonly def
currentfile eexec
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
0000000000000000000000000000000000000000000000000000000000000000
cleartomark
";
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {
                "Length1" => type1_program.len() as i64,
            },
            type1_program.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "TeXLigTest",
            "FontFile" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(0),
                Object::Name(b"Gamma".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "TeXLigTest",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // WinAnsi 0x0E is unmapped: the code has no character (the built-in
        // 'ffi' must not leak through an explicit base encoding), but it stays
        // an advance-only glyph for the layout's width budget.
        assert_eq!(font.decode(0x0E, 1), "");
        assert!(matches!(
            font.decode_text(0x0E, 1),
            DecodedText::Unmapped
        ));
    }

    #[test]
    fn differences_named_codes_take_the_named_advance() {
        // bug1815476.pdf: a non-embedded Times-Roman declares /Encoding
        // /Differences [... 243 /oacute ...] with no /BaseEncoding and no
        // /Widths.  The text map decodes 0xF3 as 'oacute' through the
        // Differences name, but the advance took the StandardEncoding slot
        // for the same code (osuperior, 250) where both oracles measure the
        // glyph (pdf.js AFM t.oacute = 500; pdfium resolves the code through
        // the encoding before the base-14 lookup).  The one-space-width
        // shortfall pushed the next glyph past the run-gap space threshold:
        // extraction read 'abo nada' where both read 'abonada'.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(128),
                Object::Name(b"Euro".to_vec().into()),
                Object::Integer(186),
                Object::Name(b"ordmasculine".to_vec().into()),
                Object::Integer(225),
                Object::Name(b"aacute".to_vec().into()),
                Object::Integer(243),
                Object::Name(b"oacute".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Times-Roman",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(243, 1), "\u{f3}"); // ó via the Differences name
                                                   // Width follows the glyph (oacute 500), not the StandardEncoding
                                                   // slot (osuperior 250).
        assert_eq!(font.width(243), 500.0);
        // aacute rides the same name-driven path (Times a = 444).
        assert_eq!(font.width(225), 444.0);
        // Codes the Differences do not name keep the StandardEncoding
        // advances (0xF3's high-table neighbour osuperior stays 250 for its
        // own code 242).
        assert_eq!(font.width(242), 250.0);
        // An explicit /BaseEncoding /WinAnsiEncoding keeps the plain
        // WinAnsi-code behaviour.
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(243),
                Object::Name(b"oacute".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Times-Roman",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.width(243), 500.0);
    }

    #[test]
    fn hex_only_cxx_differences_switch_the_whole_font_to_hex() {
        // issue9655_reduced.pdf: a Type3 font names every /Differences code
        // Cxx with xx the code in hex (/C20 /C2c /C41 ... /C50).  pdf.js's
        // _simpleFontToUnicode parses C/c names as decimal first, but when
        // any one of them fails decimal while parsing as hex ('C2c'), it
        // rebuilds the entire map in hex mode (evaluator.js:3917-3925
        // forceGlyphs) — so /C50 at code 0x50 decodes 'P', not decimal 50
        // '2'.  A per-name decimal-then-hex fallback cannot reproduce this:
        // 'C50' decimal-parses and would stay '2' for every pure-hex name
        // that has no hex-only sibling.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(32),
                Object::Name(b"C20".to_vec().into()),
                Object::Integer(44),
                Object::Name(b"C2c".to_vec().into()),
                Object::Integer(80),
                Object::Name(b"C50".to_vec().into()),
                Object::Integer(114),
                Object::Name(b"C72".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "BaseFont" => "AH614E13",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(80, 1), "P"); // 0x50, not decimal 50 '2'
        assert_eq!(font.decode(32, 1), " "); // 0x20, not decimal 20 control
        assert_eq!(font.decode(44, 1), ","); // 0x2c
        assert_eq!(font.decode(114, 1), "r"); // 0x72

        // Without a hex-only name the C/c names stay decimal (pdf.js only
        // retries when a name actually fails decimal): 'C80' has no sibling
        // forcing hex, so decimal 80 'P'... decodes as 'P' only because
        // decimal and hex agree at this boundary-free value; use 'C33'
        // where decimal 33 '!' differs from hex 0x33 '3'.
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(33),
                Object::Name(b"C33".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "BaseFont" => "AH614E13",
            "Encoding" => encoding_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.decode(33, 1), "!"); // decimal mode keeps 33 -> '!'
    }
