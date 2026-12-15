    use super::*;
    use torcular_syntax::lopdf::{dictionary, Stream};

    /// Counts outline segments without needing a rendering surface.
    #[derive(Default)]
    struct CountingPen {
        segments: usize,
    }

    impl skrifa::outline::OutlinePen for CountingPen {
        fn move_to(&mut self, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn line_to(&mut self, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn quad_to(&mut self, _cx: f32, _cy: f32, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn curve_to(&mut self, _cx0: f32, _cy0: f32, _cx1: f32, _cy1: f32, _x: f32, _y: f32) {
            self.segments += 1;
        }

        fn close(&mut self) {}
    }

    #[test]
    fn vertical_origin_uses_half_width_and_dw2_origin() {
        let mut font = Font {
            vertical: true,
            composite: true,
            default_width: 1000.0,
            ..Font::default()
        };
        font.cid_widths.insert(7, 600.0);
        // No /W2 entry: half the horizontal width, DW2[0] default 880.
        assert_eq!(font.vertical_origin(5), (500.0, 880.0));
        assert_eq!(font.vertical_origin(7), (300.0, 880.0));
        font.default_vertical_origin_y = 900.0;
        assert_eq!(font.vertical_origin(7), (300.0, 900.0));
        // A /W2 entry supplies both origin components.
        font.vertical_widths.insert(7, (-1000.0, 250.0, 750.0));
        assert_eq!(font.vertical_origin(7), (250.0, 750.0));
    }

    #[derive(Default)]
    struct RecordingPen {
        points: Vec<(f32, f32)>,
        segments: usize,
    }

    impl skrifa::outline::OutlinePen for RecordingPen {
        fn move_to(&mut self, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn line_to(&mut self, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn quad_to(&mut self, _cx: f32, _cy: f32, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn curve_to(&mut self, _cx0: f32, _cy0: f32, _cx1: f32, _cy1: f32, x: f32, y: f32) {
            self.points.push((x, y));
            self.segments += 1;
        }

        fn close(&mut self) {}
    }

    #[cfg(feature = "freetype-hinting")]
    #[test]
    fn tricky_font_outline_uses_freetype_hinting() {
        // Same 4.9 KB Liberation Sans subset twice, only the family name
        // differs: "cpop Test" is in FreeType's hard-coded TRICKY list, the
        // other is not.  The TRICKY face must take the FreeType hinted
        // outline; the ordinary face keeps skrifa's unhinted one.
        let tricky = include_bytes!("../../tests/data/tricky.ttf");
        let plain = include_bytes!("../../tests/data/nontricky.ttf");
        let font = |data: &[u8]| Font {
            font_data: Some(Arc::new(data.to_vec())),
            code_len: 1,
            ..Font::default()
        };
        let mut tricky_pen = RecordingPen::default();
        assert!(font(tricky).outline_to(65, 1, 100.0, &mut tricky_pen));
        let mut plain_pen = RecordingPen::default();
        assert!(font(plain).outline_to(65, 1, 100.0, &mut plain_pen));
        assert!(!tricky_pen.points.is_empty());
        assert_ne!(
            tricky_pen.points, plain_pen.points,
            "the TRICKY face must not use the same unhinted outline"
        );

        let gid = torcular_freetype::glyph_index(tricky, 0, 'A').expect("glyph index");
        let events = torcular_freetype::glyph_outline_events(tricky, gid, 100.0, true)
            .expect("FreeType hinted outline");
        let first = events
            .iter()
            .find_map(|event| match event {
                torcular_freetype::OutlineEvent::MoveTo(x, y) => Some((*x as f32, *y as f32)),
                _ => None,
            })
            .expect("move_to");
        let point = tricky_pen.points[0];
        assert!(
            (point.0 - first.0).abs() < 0.01 && (point.1 - first.1).abs() < 0.01,
            "outline {point:?} != FreeType hinted {first:?}"
        );
    }

    #[test]
    fn cff_endchar_seac_draws_base_and_accent_at_its_offset() {
        // Type 2 charstrings: base "A" is a triangle, accent "acute" a small
        // triangle, and "Aacute" is the four-argument endchar seac.
        let base = vec![139, 139, 21, 239, 139, 5, 139, 239, 5, 39, 39, 5, 14];
        let accent = vec![139, 139, 21, 159, 139, 5, 139, 159, 5, 14];
        // adx=100, ady=200, bchar='A' (65), achar=194 (StandardEncoding acute).
        let composite = vec![239, 28, 0, 200, 204, 28, 0, 194, 14];
        let cff = CffFont {
            name: "SeacTest".to_string(),
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            font_bbox: [0.0, 0.0, 1.0, 1.0],
            char_strings: vec![Vec::new(), base, accent, composite],
            charset: vec![
                ".notdef".to_string(),
                "A".to_string(),
                "acute".to_string(),
                "Aacute".to_string(),
            ],
            encoding: vec![0; 256],
            default_width_x: 0.0,
            nominal_width_x: 0.0,
            local_subrs: Vec::new(),
            global_subrs: Vec::new(),
            is_cid: false,
            fd_array: Vec::new(),
            fd_select: Vec::new(),
            ros: None,
            cid_to_gid: Vec::new(),
        };
        let font = Font {
            parsed_cff: Some(Arc::new(cff)),
            ..Font::default()
        };
        let cff = font.parsed_cff.as_ref().unwrap();
        let mut pen = RecordingPen::default();
        assert!(font.cff_outline_to(cff, 3, 1000.0, &mut pen));
        assert_eq!(pen.segments, 7);
        assert!(pen.points.contains(&(100.0, 200.0)));
    }

    #[test]
    fn type1_seac_composes_base_and_accent() {
        // Plain (lenIV -1) Type 1 charstrings: "A" and "acute" triangles, and
        // "Aacute" with `0 100 200 65 194 seac`.
        let base = vec![
            139, 239, 13, 139, 139, 21, 239, 139, 5, 139, 239, 5, 39, 39, 5, 14,
        ];
        let accent = vec![139, 239, 13, 139, 139, 21, 159, 139, 5, 139, 159, 5, 14];
        let composite = vec![139, 239, 247, 92, 204, 247, 86, 12, 6];
        let mut encoding = vec![String::new(); 256];
        encoding[0] = "Aacute".to_string();
        let type1 = stet_fonts::type1_parser::Type1Font {
            font_name: "SeacTest".to_string(),
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            font_bbox: [0.0, 0.0, 1.0, 1.0],
            paint_type: 0,
            encoding,
            charstrings: [
                ("A".to_string(), base),
                ("acute".to_string(), accent),
                ("Aacute".to_string(), composite),
            ]
            .into_iter()
            .collect(),
            subrs: Vec::new(),
            len_iv: usize::MAX,
            weight_vector: None,
        };
        let font = Font {
            parsed_type1: Some(Arc::new(type1)),
            ..Font::default()
        };
        let mut pen = RecordingPen::default();
        assert!(font.stet_outline_to(0, 1000.0, &mut pen));
        assert_eq!(pen.segments, 7);
        assert!(pen.points.contains(&(100.0, 200.0)));
    }

    #[test]
    fn symbolic_truetype_uses_windows_symbol_cmap_and_first_char_fallback() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../../data/fonts/SymbolCmapTest.ttf").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "SymbolCmapTest",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 600.into(), 800.into()],
            "FontFile2" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "SymbolCmapTest",
            "FirstChar" => 33,
            "LastChar" => 33,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        // The fixture's only (3,0) entry is 0xF021 -> "exclam".
        let mut pen = CountingPen::default();
        assert!(font.outline_to(0x21, 1, 100.0, &mut pen));
        assert!(pen.segments > 0);
        // No cmap: glyph id = code - FirstChar + 3.
        assert_eq!(first_char_glyph(33, 33), 3);
        assert_eq!(first_char_glyph(33, 34), 4);
        assert_eq!(first_char_glyph(33, 32), 0);
    }

    /// A Type 1 font whose outlines are a bare CFF (/FontFile3 /Type1C) has no
    /// sfnt tables, so skrifa cannot open it and the glyph used to fall back
    /// to an outline.  pdfium rasterises such a face with FreeType, unhinted,
    /// and applies its text gamma; drawing the outline instead left every stem
    /// about 1.5% lighter (3bigpreview 0.0132 -> 0.0054 once routed).  The
    /// bundled FoxitSans CFF is the fixture.
    #[test]
    fn a_type1c_face_is_rasterised_through_freetype() {
        let mut doc = Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../../data/fonts/FoxitSans.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "FoxitSans",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile3" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "FoxitSans",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(
            font.cff_glyph_index(65, 1).is_some(),
            "the CFF charset must resolve the code for A"
        );
        let face = font
            .render_face(65, 1)
            .expect("a Type1C face must reach the bitmap path");
        assert!(!face.3, "a CFF face loads unhinted");
    }

    /// A bare Type 1 program (/FontFile) with no /Encoding has no name from
    /// the PDF side, so the bitmap path has to take the program's built-in
    /// encoding - which is what pdfium does (cpdf_type1font.cpp) and what our
    /// outline path already used.  example_065 is the page that exposed the
    /// gap: 313 glyphs of outline text, 0.0072 -> 0.0003 once routed.
    #[test]
    fn a_bare_type1_face_without_differences_uses_its_builtin_names() {
        let mut doc = Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../../data/fonts/FoxitSansMM.t1").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "FoxitSansMM",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile" => file_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "FoxitSansMM",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "FontDescriptor" => descriptor_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.simple_glyph_names.iter().all(|name| name.is_empty()));
        let face = font
            .render_face(65, 1)
            .expect("a bare Type 1 face must reach the bitmap path");
        assert!(!face.3, "a Type 1 face loads unhinted");
    }

    #[test]
    fn missing_widths_use_face_advance_and_missing_width() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../../data/fonts/LiberationSans-Regular.ttf").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "EmbeddedNoWidths",
            "Flags" => 32,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "MissingWidth" => 500,
            "FontFile2" => file_id,
        });
        let no_widths = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "EmbeddedNoWidths",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let empty_widths = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "EmbeddedNoWidths",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => Vec::<Object>::new(),
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => descriptor_id,
        });
        let load = |id| {
            let dict = doc
                .get_object(id)
                .and_then(Object::as_dict)
                .unwrap()
                .clone();
            Font::from_dict(&doc, &dict)
        };
        let no_widths = load(no_widths);
        // Liberation Sans "A": 1366/2048 em, in 1/1000 units.
        assert!((no_widths.width(65) - 667.0).abs() < 0.01);
        // An empty /Widths array is not a licence for standard-14 metrics.
        let empty_widths = load(empty_widths);
        assert_eq!(empty_widths.width(65), 500.0);
    }

    #[test]
    fn embedded_cid_truetype_with_predefined_cmap_uses_face_charmap() {
        let data = include_bytes!("../../data/fonts/LiberationSans-Regular.ttf");
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(dictionary! {}, data.to_vec()));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "EmbeddedCID",
            "Flags" => 32,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile2" => file_id,
        });
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "EmbeddedCID",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Japan1".to_vec()),
                "Supplement" => 6,
            },
            "FontDescriptor" => descriptor_id,
        });
        let mut make_font = |encoding: &[u8]| {
            let font_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => Object::Name(encoding.to_vec().into()),
                "DescendantFonts" => vec![Object::Reference(descendant_id)],
            });
            let dict = doc
                .get_object(font_id)
                .and_then(Object::as_dict)
                .unwrap()
                .clone();
            Font::from_dict(&doc, &dict)
        };
        let font_ref = FontRef::new(data).unwrap();
        let expected = font_ref
            .charmap()
            .map('A')
            .expect("Liberation Sans maps A")
            .to_u32();
        let predefined = make_font(b"UniJIS-UTF16-H");
        assert_eq!(predefined.glyph_id(&font_ref, 0x41, 2), Some(expected));
        let identity = make_font(b"Identity-H");
        assert_eq!(identity.glyph_id(&font_ref, 0x41, 2), Some(0x41));
    }

    #[test]
    fn chinese_truetype_without_program_becomes_gbk_cid_font() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        // GBK-encoded "宋体" (Song typeface).
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => Object::Name(vec![0xCB, 0xCE, 0xCC, 0xE5].into()),
            "FirstChar" => 0,
            "LastChar" => 255,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.composite);
        assert!(font.gb2312);
        assert_eq!(font.base_name.as_ref(), "SimSun");
        assert_eq!(font.width(0x20), 500.0);
        assert_eq!(font.width(0x41), 500.0);
        assert_eq!(font.width(0x1f), 0.0);
        // GBK 0xBABA is 汉; GB1 supplies the Unicode value.
        assert_eq!(font.decode(0xbaba, 2), "汉");
        assert_eq!(font.code_chunks(&[0xba, 0xba]).len(), 1);
    }

    #[test]
    fn standard_font_cid_base_table_survives_partial_to_unicode() {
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
<0000><ffff>
endcodespacerange
1 beginbfchar
<0001><0041>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Arial",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Arial",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert!(font.standard_font_cid);
        // ToUnicode overrides code 1; code 2 keeps the standard-font table.
        assert_eq!(font.decode(1, 2), "A");
        let base = unicode_for_cid(2, false, false).expect("standard-font CID 2");
        assert_eq!(font.decode(2, 2), base.to_string());
    }

    /// A subset Identity-H font whose ToUnicode maps the math glyphs but has
    /// no destination for U+0020 — CambriaMath subsets omit the space glyph,
    /// so the source line's word spaces have no code at all.  Falling
    /// through to the codepoint-as-code identity branch emitted 0x0020,
    /// which this map extracts as '=', plus UTF-16 surrogates for the
    /// non-BMP math letters, which extract as U+FFFD: 16 verbatim lines on
    /// TUD_thesis came back as gibberish.
    fn math_subset_font() -> Font {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let to_unicode_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0000><ffff>
endcodespacerange
3 beginbfchar
<0D4E><D835DC3C>
<0D6B><D835DC5A>
<12C6><003D>
endbfchar
2 beginbfchar
<0020><003D>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "LKUKNY+CambriaMath",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "LKUKNY+CambriaMath",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => to_unicode_id,
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        Font::from_dict(&doc, &dict)
    }

    #[test]
    fn incomplete_to_unicode_does_not_fall_back_to_codepoint_codes() {
        let font = math_subset_font();
        assert!(font.composite && font.identity_encoding);
        // The mapped characters still encode through the reverse map.
        assert_eq!(font.encode_text("𝐼"), Some(vec![0x0D, 0x4E]));
        assert_eq!(font.encode_text("𝑚"), Some(vec![0x0D, 0x6B]));
        // Code 0x0020 extracts as '=' through this very map; emitting the
        // space codepoint would paint '=' into the clone.
        assert_eq!(font.decode(0x0020, 2), "=");
        assert_eq!(font.encode_text(" = "), None);
        // A code without a ToUnicode entry extracts as its own value
        // (pdfium identity semantics), so ',' has the exact code 0x002C —
        // the same code the source page painted for it.
        assert_eq!(font.encode_text(","), Some(vec![0x00, 0x2C]));
        // A character beyond the two-byte code space has no identity code
        // and no mapping: the line stays unencodable.
        assert_eq!(font.encode_text("\u{1D465}"), None);
    }

    #[test]
    fn encode_text_pieces_turns_unmapped_whitespace_into_advances() {
        let font = math_subset_font();
        assert_eq!(
            font.encode_text_pieces(" = "),
            Some(vec![
                TextPiece::Gap(250.0),
                TextPiece::Codes(vec![0x12, 0xC6]),
                TextPiece::Gap(250.0),
            ])
        );
        assert_eq!(
            font.encode_text_pieces("𝐼 𝑚"),
            Some(vec![
                TextPiece::Codes(vec![0x0D, 0x4E]),
                TextPiece::Gap(250.0),
                TextPiece::Codes(vec![0x0D, 0x6B]),
            ])
        );
        // A line with a character the font cannot represent still fails
        // whole (the writer then falls back to the substitute font).
        assert_eq!(font.encode_text_pieces("𝐼\u{1D465}"), None);
    }

    #[test]
    fn identity_font_without_to_unicode_keeps_codepoint_codes() {
        // pdfium extracts an Identity-H font's CID as a UTF-16 code unit
        // when no ToUnicode exists; the identity encoding is the only
        // sensible mapping and must survive the incomplete-map guard.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Arial",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Arial",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.encode_text("A"), Some(vec![0x00, 0x41]));
    }

    #[test]
    fn substitute_glyph_spacing_matches_declared_width() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "LiberationSans",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![500.into()],
            "Encoding" => "WinAnsiEncoding",
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict_with_search(&doc, &dict, &FontSearch::bundled());
        assert!(font.substitute.is_some(), "bundled Liberation Sans");
        // Liberation Sans "A" is 667; the PDF declares 500, so x scales by
        // 500/667 (pdfium cpdf_font.cpp:460-475).
        let (dx, scale) = font.spacing_adjust(65, Some(667.0), 1000.0).unwrap();
        assert_eq!(dx, 0.0);
        assert!((scale - 500.0 / 667.0).abs() < 1e-9);

        let nominal = {
            let substitute = font.substitute.as_ref().unwrap();
            let font_ref = substitute.font_ref().unwrap();
            let gid = font.glyph_id(&font_ref, 65, 1).unwrap();
            let glyph = font_ref
                .outline_glyphs()
                .get(skrifa::GlyphId::new(gid))
                .unwrap();
            let mut pen = RecordingPen::default();
            glyph
                .draw(
                    DrawSettings::unhinted(Size::new(1000.0), LocationRef::default()),
                    &mut pen,
                )
                .unwrap();
            pen.points
        };
        let mut painted = RecordingPen::default();
        assert!(font.outline_to(65, 1, 1000.0, &mut painted));
        assert_eq!(painted.points.len(), nominal.len());
        for ((x, y), (nx, ny)) in painted.points.iter().zip(&nominal) {
            assert!((x - nx * scale as f32).abs() < 0.01, "{x} vs {nx}");
            assert!((y - ny).abs() < 0.01);
        }

        // A declared width wider than the face shifts the origin by half the
        // excess instead of scaling: (500 - 400) * 1000 / 2000.
        let (dx, scale) = font.spacing_adjust(65, Some(400.0), 1000.0).unwrap();
        assert_eq!(dx, 50.0);
        assert_eq!(scale, 1.0);
    }

    #[test]
    fn sfnt_cid_keyed_cff_maps_cid_through_charset() {
        let data = include_bytes!("../../data/fonts/NotoSansSC-CID.subset.otf");
        let mut doc = torcular_syntax::lopdf::Document::new();
        let file_id = doc.add_object(Stream::new(
            dictionary! { "Subtype" => "OpenType" },
            data.to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "NotoSansSC",
            "Flags" => 4,
            "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
            "FontFile3" => file_id,
        });
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType0",
            "BaseFont" => "NotoSansSC",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "FontDescriptor" => descriptor_id,
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "NotoSansSC",
            "Encoding" => Object::Name(b"Identity-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let cff = font.parsed_cff.as_ref().expect("CID-keyed CFF table");
        assert!(cff.is_cid);
        assert_eq!(cff.cid_to_gid.get(1391), Some(&2));
        let font_ref = FontRef::new(data).unwrap();
        assert_eq!(font.glyph_id(&font_ref, 1391, 2), Some(2));
        let mut pen = CountingPen::default();
        assert!(font.outline_to(1391, 2, 100.0, &mut pen));
        assert!(pen.segments > 0);
    }

    #[test]
    fn truetype_cmap_mask_and_post_name_fallback() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let symbol_data = include_bytes!("../../data/fonts/SymbolCmapTest.ttf");
        let symbol_file = doc.add_object(Stream::new(dictionary! {}, symbol_data.to_vec()));
        let symbol_desc = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "SymbolCmapTest",
            "Flags" => 32,
            "FontFile2" => symbol_file,
        });
        let symbol_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "SymbolCmapTest",
            "FirstChar" => 33,
            "LastChar" => 33,
            "Widths" => vec![600.into()],
            "Encoding" => "WinAnsiEncoding",
            "FontDescriptor" => symbol_desc,
        });
        let symbol_dict = doc
            .get_object(symbol_font)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let symbol = Font::from_dict(&doc, &symbol_dict);
        let symbol_ref = FontRef::new(symbol_data).unwrap();
        // 33 -> 0xF021 in the (3,0) table.
        assert_eq!(symbol.glyph_id(&symbol_ref, 0x21, 1), Some(1));

        let post_data = include_bytes!("../../data/fonts/PostNameTest.ttf");
        let post_file = doc.add_object(Stream::new(dictionary! {}, post_data.to_vec()));
        let post_desc = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "PostNameTest",
            "Flags" => 32,
            "FontFile2" => post_file,
        });
        let encoding = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![65.into(), "A".into()],
        });
        let post_font = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "TrueType",
            "BaseFont" => "PostNameTest",
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => vec![600.into()],
            "Encoding" => encoding,
            "FontDescriptor" => post_desc,
        });
        let post_dict = doc
            .get_object(post_font)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let post = Font::from_dict(&doc, &post_dict);
        let post_ref = FontRef::new(post_data).unwrap();
        // The cmap only maps 'B', so the /Differences name "A" resolves
        // through the post table.
        assert_eq!(post.glyph_id(&post_ref, 65, 1), Some(1));
    }

    #[test]
    fn type3_width_falls_back_to_charproc_d0_and_font_bbox() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let a = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 100 100 re f".to_vec(),
        ));
        let b = doc.add_object(Stream::new(
            dictionary! {},
            b"600 0 0 0 200 200 d1 0 0 200 200 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => a, "B" => b },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            // A's /Widths entry is zero, so its d0 width wins; B is outside
            // the array and resolves through StandardEncoding's "B".
            "Widths" => vec![0.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        assert_eq!(font.width(65), 500.0);
        assert_eq!(font.width(66), 600.0);
        assert!((font.bbox[0] - 0.0).abs() < 1e-6);
        assert!((font.bbox[1] - 0.0).abs() < 1e-6);
        assert!((font.bbox[2] - 1.0).abs() < 1e-6);
        assert!((font.bbox[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn type3_band_uses_the_charproc_outline() {
        // pdfium CPDF_Type3Font::GetCharBBox returns the CharProc's bbox, not
        // the font dictionary /FontBBox.  A 100x40 rectangle under a 0.001
        // FontMatrix is 0.1 x 0.04 em.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 100 40 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.04).abs() < 1e-6, "top={top}");
        assert!(bottom.abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn type3_band_prefers_a_valid_d1_bbox() {
        // pdfium's CPDF_Type3Char keeps the d1 bbox and transforms it by the
        // font matrix; the painted rectangle is deliberately smaller.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 10 20 200 120 d1 0 0 100 40 re f".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.12).abs() < 1e-6, "top={top}");
        assert!((bottom - 0.02).abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn fallback_face_has_a_latin_glyph() {
        assert!(fallback_glyph_bbox('A').is_some());
    }

    #[cfg(feature = "cjk-bundled-fonts")]
    #[test]
    fn bundled_fallback_face_covers_hangul() {
        // Batang is a host face; the chain must still reach the bundled CJK
        // font, so the band does not depend on a Korean system font.
        assert!(fallback_glyph_bbox('한').is_some());
    }

    #[test]
    fn type3_band_includes_nested_type3_text() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let inner_glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 0 0 1000 1000 re f".to_vec(),
        ));
        let inner = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => inner_glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let outer_glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 BT /Inner 100 Tf 0 0 Td (A) Tj ET".to_vec(),
        ));
        let outer = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => outer_glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "Font" => dictionary! { "Inner" => inner },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(outer)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!(top > 0.0 && top < 0.5, "top={top}");
        assert!(bottom < 0.0 && bottom > -0.5, "bottom={bottom}");
    }

    #[test]
    fn type3_band_includes_nested_text() {
        // A CharProc that only sets text: no path, no d1.  The band must come
        // from the nested Helvetica glyph, not the 1-em /FontBBox.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 BT /F1 100 Tf 0 0 Td (A) Tj ET".to_vec(),
        ));
        let nested = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => nested },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!(top > 0.0 && top < 0.2, "top={top}");
        assert!(bottom < 0.0 && bottom > -0.1, "bottom={bottom}");
    }

    #[test]
    fn type3_band_includes_image_xobject_boxes() {
        // No d1 bbox and no path: the glyph paints a unit-square image under a
        // 100x CTM, which is 0.1 em with the 0.001 FontMatrix.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
            },
            Vec::new(),
        ));
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => image },
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let (top, bottom) = font.show_band(&[65]);
        assert!((top - 0.1).abs() < 1e-6, "top={top}");
        assert!(bottom.abs() < 1e-6, "bottom={bottom}");
    }

    #[test]
    fn type3_outline_applies_each_ctm_when_the_path_is_recorded() {
        // A balanced q/Q restores the identity CTM by the end of the
        // CharProc; the rectangle must keep the 10x scale it was drawn under.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let glyph = doc.add_object(Stream::new(
            dictionary! {},
            b"500 0 d0 q 10 0 0 10 0 0 cm 0 0 10 10 re f Q".to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "FontMatrix" => vec![
                0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into(),
            ],
            "CharProcs" => dictionary! { "A" => glyph },
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), "A".into()],
            },
            "FirstChar" => 65,
            "Widths" => vec![500.into()],
        });
        let dict = doc
            .get_object(font_id)
            .and_then(Object::as_dict)
            .unwrap()
            .clone();
        let font = Font::from_dict(&doc, &dict);
        let mut pen = RecordingPen::default();
        assert!(font.outline_to(65, 1, 1000.0, &mut pen));
        let max_x = pen.points.iter().map(|(x, _)| *x).fold(0.0, f32::max);
        assert!((max_x - 100.0).abs() < 1e-3, "max_x={max_x}");
    }

    #[test]
    fn differences_names_drive_cff_outline_lookup() {
        // A FontFile3/Type1C (bare CFF) simple font whose PDF `/Encoding
        // /Differences` re-maps the content codes: the outline lookup must
        // resolve the code through the Differences glyph name into the CFF
        // charset.  Producers often leave the CFF's own `/Encoding` as a
        // standard encoding that does not match the subset codes at all,
        // which rendered such runs as layout boxes.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            dictionary! {},
            include_bytes!("../../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(1),
                Object::Name(b"H".to_vec().into()),
                Object::Name(b"e".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "FirstChar" => 1,
            "LastChar" => 2,
            "Widths" => vec![700.into(), 500.into()],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(font.outline_to(1, 1, 12.0, &mut pen), "code 1 -> /H");
        assert!(pen.segments > 0, "the /H outline reached the pen");
        pen.segments = 0;
        assert!(font.outline_to(2, 1, 12.0, &mut pen), "code 2 -> /e");
        assert!(pen.segments > 0, "the /e outline reached the pen");
        // A code outside the Differences map still resolves through the
        // CFF's own encoding ('a' is a standard-code glyph in FoxitSans).
        assert!(
            font.outline_to(u32::from(b'a'), 1, 12.0, &mut pen),
            "code 'a' via the CFF encoding"
        );
    }

    #[test]
    fn differences_names_survive_a_to_unicode_map() {
        // Regression: when /ToUnicode is present, /Encoding /Differences must
        // still be parsed into the glyph-name map.  The early return that
        // skipped it for text reasons also dropped outline names, so fonts
        // with both (TeX/PDFium-produced papers) rendered ligatures like
        // `fi` as .notdef (the arXiv "Unified" title bug).
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(2),
                Object::Name(b"H".to_vec().into()),
            ],
        });
        // A valid ToUnicode present alongside the Differences; the old early
        // return skipped the Differences whenever this key existed.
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
<41><0048>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(
            font.outline_to(2, 1, 12.0, &mut pen),
            "code 2 -> /H still resolves with a ToUnicode present"
        );
        assert!(pen.segments > 0);
    }

    #[test]
    fn unknown_differences_names_leave_only_their_code_unmapped() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(65),
                Object::Name(b"A".to_vec().into()),
                Object::Name(b"definitelyNotAGlyph".to_vec().into()),
                Object::Name(b"B".to_vec().into()),
                Object::Integer(300),
                Object::Name(b"C".to_vec().into()),
                Object::Integer(68),
                Object::Name(b"D".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        assert_eq!(font.decode(65, 1), "A");
        // Code 66 has no Differences entry; the base encoding still applies.
        assert_eq!(font.decode(66, 1), "B");
        // The name after the unknown one still maps.
        assert_eq!(font.decode(67, 1), "B");
        // Out-of-range code skips its name; the next valid code resumes.
        assert_eq!(font.decode(68, 1), "D");
    }

    #[test]
    fn predefined_type0_encoding_uses_its_cid_table() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Test",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Japan1".to_vec()),
                "Supplement" => 6,
            },
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Test",
            "Encoding" => Object::Name(b"UniJIS-UTF16-H".to_vec().into()),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let expected = crate::cmap::predefined(b"UniJIS-UTF16-H")
            .expect("table")
            .get(&0x3042)
            .copied()
            .expect("hiragana A");
        assert_eq!(font.cid(0x3042), u32::from(expected));
        let table = crate::cmap::predefined(b"UniJIS-UTF16-H").expect("table");
        let absent = (0xe000u32..=0xf8ff)
            .find(|code| !table.contains_key(code))
            .expect("private-use code outside the table");
        assert_eq!(font.cid(absent), 0);
        assert_eq!(font.code_chunks(&[0x30, 0x42]).len(), 1);
    }

    #[test]
    fn embedded_cmap_stream_drives_code_splitting_and_cids() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
2 begincodespacerange
<00><7f>
<8000><ffff>
endcodespacerange
1 begincidchar
<41> 5
endcidchar
1 begincidrange
<8000><8002> 10
endcidrange
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
        .to_vec();
        let encoding_id = doc.add_object(Stream::new(Dictionary::default(), cmap));
        let descendant_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "Test",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "DW" => 1000,
            "W" => vec![
                5.into(),
                Object::Array(vec![500.into()]),
                10.into(),
                Object::Array(vec![600.into(), 610.into(), 620.into()]),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "Test",
            "Encoding" => Object::Reference(encoding_id),
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let chunks = font.code_chunks(&[0x41, 0x80, 0x01, 0x00]);
        assert_eq!(
            chunks.iter().map(|chunk| chunk.len()).collect::<Vec<_>>(),
            vec![1, 2, 1]
        );
        assert_eq!(font.cid(0x41), 5);
        assert_eq!(font.cid(0x8001), 11);
        assert_eq!(font.cid(0x99), 0);
        assert_eq!(font.width(0x41), 500.0);
        assert_eq!(font.width(0x8001), 610.0);
        assert_eq!(font.width(0x99), 1000.0);
    }

    #[test]
    fn symbol_and_dingbats_use_their_own_encodings() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let symbol_encoding = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
        });
        let symbol_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Symbol",
            "Encoding" => symbol_encoding,
        });
        let Object::Dictionary(symbol) = doc.get_object(symbol_id).unwrap() else {
            panic!("font object is a dict");
        };
        let symbol = Font::from_dict(&doc, symbol);
        // 0x41 is Alpha in the Adobe Symbol encoding, not Latin 'A'.
        assert_eq!(symbol.decode(0x41, 1), "\u{0391}");
        assert_eq!(symbol.decode(0x61, 1), "\u{03B1}");
        // Alpha's Symbol advance (722), not the Helvetica 'A' table (667).
        assert_eq!(symbol.width(0x41), 722.0);

        let dingbat_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "ZapfDingbats",
        });
        let Object::Dictionary(dingbat) = doc.get_object(dingbat_id).unwrap() else {
            panic!("font object is a dict");
        };
        let dingbat = Font::from_dict(&doc, dingbat);
        // 0x21 is a1 (U+2701) in ZapfDingbats.
        assert_eq!(dingbat.decode(0x21, 1), "\u{2701}");
    }

    #[test]
    fn truetype_simple_glyph_prefers_the_encoding_name() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let program = include_bytes!("../../data/fonts/LiberationSans-Regular.ttf").to_vec();
        let file_id = doc.add_object(Stream::new(Dictionary::default(), program.clone()));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+LiberationSans",
            "FontFile2" => file_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(65),
                Object::Name(b"A".to_vec().into()),
            ],
        });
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
<41><0042>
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
            "BaseFont" => "AAAAAA+LiberationSans",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let font_ref = FontRef::new(&program).unwrap();
        let by_name = font_ref.charmap().map('A').unwrap().to_u32();
        let by_text = font_ref.charmap().map('B').unwrap().to_u32();
        assert_ne!(by_name, by_text);
        assert_eq!(font.decode(65, 1), "B");
        assert_eq!(font.glyph_id(&font_ref, 65, 1), Some(by_name));
    }

    #[test]
    fn partial_to_unicode_falls_back_to_differences_text() {
        // A /ToUnicode map is authoritative only for the codes it contains.
        // Missing codes must fall back to /Encoding /Differences, not to
        // U+FFFD or a raw byte (pdfium cpdf_simplefont.cpp:123-133).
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
1 beginbfchar
<41><0048>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec(),
        ));
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(0x42),
                Object::Name(b"A".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "Encoding" => encoding_id,
            "ToUnicode" => to_unicode_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        assert_eq!(font.decode(0x41, 1), "H");
        assert_eq!(font.decode(0x42, 1), "A");
    }

    /// A subset CFF whose charset spells glyphs with plain AGL names (`A`,
    /// `percent`) and whose /Differences defines only the fi/ff ligatures has
    /// no glyph name for the ASCII codes.  The decoded character must resolve
    /// through the charset's names; otherwise the whole page falls back to
    /// layout boxes (BabelDOC's Shaker2Lancet pages).
    #[test]
    fn plain_agl_charset_names_resolve_without_differences() {
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "BaseEncoding" => "WinAnsiEncoding",
            "Differences" => vec![
                Object::Integer(29),
                Object::Name(b"fi".to_vec().into()),
                Object::Name(b"ff".to_vec().into()),
                Object::Name(b"ffi".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(font.outline_to(u32::from(b'A'), 1, 12.0, &mut pen));
        assert!(pen.segments > 0);
    }

    #[test]
    fn unicode_charset_names_bridge_through_to_unicode() {
        // PDFlib-style subsets name charset entries `uniXXXX` while the PDF
        // /Encoding /Differences uses AGL names.  The bridge: code ->
        // ToUnicode char -> charset entry named `uniXXXX`.
        let charset = vec![
            ".notdef".to_string(),
            "uni2264".to_string(), // <=
            "uni2265".to_string(), // >=
        ];
        assert_eq!(charset_pos_by_unicode(&charset, 0x2264), Some(1));
        assert_eq!(charset_pos_by_unicode(&charset, 0x2265), Some(2));
        assert_eq!(charset_pos_by_unicode(&charset, 0x0041), None);

        // Also matches the single-`u` convention used for wider scalars.
        let charset = vec![".notdef".to_string(), "u1F600".to_string()];
        assert_eq!(charset_pos_by_unicode(&charset, 0x1F600), Some(1));
    }

    #[test]
    fn missing_math_glyphs_follow_pdfium() {
        // The bundled standard-14 faces have no math glyphs: a /Differences
        // name absent from the charset falls back to the CFF encoding and
        // then to no glyph — exactly pdfium's behaviour for the same input.
        let mut doc = torcular_syntax::lopdf::Document::new();
        let cff_id = doc.add_object(Stream::new(
            Dictionary::default(),
            include_bytes!("../../data/fonts/FoxitFixed.cff").to_vec(),
        ));
        let descriptor_id = doc.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "AAAAAA+Subset",
            "FontFile3" => cff_id,
        });
        let encoding_id = doc.add_object(dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(30),
                Object::Name(b"lessequal".to_vec().into()),
            ],
        });
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "AAAAAA+Subset",
            "FontDescriptor" => descriptor_id,
            "Encoding" => encoding_id,
        });
        let Object::Dictionary(dict) = doc.get_object(font_id).unwrap() else {
            panic!("font object is a dict");
        };
        let font = Font::from_dict(&doc, dict);
        let mut pen = CountingPen::default();
        assert!(
            !font.outline_to(30, 1, 12.0, &mut pen),
            "lessequal does not exist in FoxitSans: no glyph, like pdfium"
        );
    }
