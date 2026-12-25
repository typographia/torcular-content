use super::*;

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_nonstandard_unembedded_font() {
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (A) Tj ET", |doc| {
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "AGaramond",
                "Flags" => 34,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "AGaramond",
                "FirstChar" => 0,
                "LastChar" => 255,
                "Widths" => vec![torcular_syntax::Object::Integer(500); 256],
                "FontDescriptor" => descriptor_id,
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_differences_glyph_name() {
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (A) Tj ET", |doc| {
            let face = include_bytes!("../../../../data/fonts/PostNameTest.ttf").to_vec();
            let file_id = doc.add_object(Stream::new(dictionary! {}, face));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "PostNameTest",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "TrueType",
                "BaseFont" => "PostNameTest",
                "FirstChar" => 65,
                "LastChar" => 65,
                "Widths" => vec![600.into()],
                "Encoding" => dictionary! {
                    "Type" => "Encoding",
                    "Differences" => vec![65.into(), "A".into()],
                },
                "FontDescriptor" => descriptor_id,
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_predefined_non_identity_cmap() {
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm <00410042> Tj ET", |doc| {
            let face = include_bytes!("../../../../data/fonts/LiberationSans-Regular.ttf").to_vec();
            let file_id = doc.add_object(Stream::new(dictionary! {}, face));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "EmbeddedCID",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "EmbeddedCID",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Identity",
                    "Supplement" => 0,
                },
                "DW" => 1000,
                "FontDescriptor" => descriptor_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => "UniJIS-UTF16-H",
                "DescendantFonts" => vec![torcular_syntax::Object::Reference(descendant_id)],
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_cid_to_gid_map() {
    let face = include_bytes!("../../../../data/fonts/LiberationSans-Regular.ttf").to_vec();
    let gid_a = {
        let font = skrifa::FontRef::new(&face).expect("font");
        use skrifa::MetadataProvider as _;
        font.charmap().map('A').expect("A glyph").to_u32()
    };
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm <0005> Tj ET", |doc| {
            let file_id = doc.add_object(Stream::new(dictionary! {}, face.clone()));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "EmbeddedCID",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            let mut cid_to_gid = vec![0u16; 6];
            cid_to_gid[5] = gid_a as u16;
            let mut stream = Vec::with_capacity(cid_to_gid.len() * 2);
            for gid in cid_to_gid {
                stream.extend_from_slice(&gid.to_be_bytes());
            }
            let cid_to_gid_id = doc.add_object(Stream::new(dictionary! {}, stream));
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "EmbeddedCID",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Identity",
                    "Supplement" => 0,
                },
                "DW" => 1000,
                "CIDToGIDMap" => cid_to_gid_id,
                "FontDescriptor" => descriptor_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => "Identity-H",
                "DescendantFonts" => vec![torcular_syntax::Object::Reference(descendant_id)],
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_end_text_clip_boundaries() {
    let cases: [&[u8]; 3] = [
        b"BT /F1 12 Tf 4 Tr 1 0 0 1 10 20 Tm (A) Tj ET 0 0 10 10 re f",
        b"BT /F1 12 Tf 4 Tr 1 0 0 1 10 20 Tm (A) Tj 0 Tr ET 0 0 10 10 re f",
        b"BT /F1 12 Tf 4 Tr 1 0 0 1 10 20 Tm (A) Tj ET BT /F1 12 Tf 4 Tr 1 0 0 1 40 20 Tm (B) Tj ET 0 0 10 10 re f",
    ];
    for (index, source) in cases.iter().enumerate() {
        let (document, page_id) = simple_pdf(source);
        let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
        assert_eq!(
            format!("{vm_list:?}"),
            format!("{legacy_list:?}"),
            "end-text clip case {index} differs"
        );
    }
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_tiling_pattern_cell_text() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "FirstChar" => 0,
        "LastChar" => 255,
        "Widths" => vec![torcular_syntax::Object::Integer(600); 256],
    });
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            },
        },
        b"BT /F1 6 Tf 1 0 0 1 1 1 Tm (A) Tj ET".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 20 20 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Pattern" => dictionary! { "P1" => pattern_id },
        },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_soft_mask_cell_text() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "FirstChar" => 0,
        "LastChar" => 255,
        "Widths" => vec![torcular_syntax::Object::Integer(600); 256],
    });
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! { "S" => "Transparency" },
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
        },
        b"BT /F1 6 Tf 1 0 0 1 1 1 Tm (A) Tj ET".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/GS1 gs 0 0 20 20 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => dictionary! {
                    "SMask" => dictionary! {
                        "S" => "Luminosity",
                        "G" => form_id,
                    },
                },
            },
        },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_scaled_and_horizontally_scaled_text() {
    let (document, page_id) =
        simple_pdf(b"q 1.5 0 0 2 10 20 cm BT /F1 12 Tf 110 Tz 1 0 0 1 5 6 Tm (Hi) Tj ET Q");
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_text_lists_close(&vm_list, &legacy_list);
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_vertical_cid_text() {
    let face = include_bytes!("../../../../data/fonts/LiberationSans-Regular.ttf").to_vec();
    let gid_a = {
        let font = skrifa::FontRef::new(&face).expect("font");
        use skrifa::MetadataProvider as _;
        font.charmap().map('A').expect("A glyph").to_u32()
    };
    let (document, page_id) = pdf_page_from_font_builder(
        b"BT /F1 12 Tf 1 0 0 1 40 60 Tm <00010001> Tj ET",
        |doc| {
            let file_id = doc.add_object(Stream::new(dictionary! {}, face.clone()));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "EmbeddedCID",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            let mut cid_to_gid = vec![0u16; 2];
            cid_to_gid[1] = gid_a as u16;
            let mut stream = Vec::with_capacity(cid_to_gid.len() * 2);
            for gid in cid_to_gid {
                stream.extend_from_slice(&gid.to_be_bytes());
            }
            let cid_to_gid_id = doc.add_object(Stream::new(dictionary! {}, stream));
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "EmbeddedCID",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Identity",
                    "Supplement" => 0,
                },
                "DW" => 1000,
                "DW2" => vec![torcular_syntax::Object::Integer(880), torcular_syntax::Object::Integer(-1000)],
                "W" => vec![
                    torcular_syntax::Object::Integer(1),
                    torcular_syntax::Object::Array(vec![torcular_syntax::Object::Integer(500)]),
                ],
                "W2" => vec![
                    torcular_syntax::Object::Integer(1),
                    torcular_syntax::Object::Array(vec![
                        torcular_syntax::Object::Integer(-1000),
                        torcular_syntax::Object::Integer(250),
                        torcular_syntax::Object::Integer(750),
                    ]),
                ],
                "CIDToGIDMap" => cid_to_gid_id,
                "FontDescriptor" => descriptor_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => "Identity-V",
                "DescendantFonts" => vec![torcular_syntax::Object::Reference(descendant_id)],
            })
        },
    );
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_four_byte_cmap_wide_text() {
    let face = include_bytes!("../../../../data/fonts/LiberationSans-Regular.ttf").to_vec();
    let gid_a = {
        let font = skrifa::FontRef::new(&face).expect("font");
        use skrifa::MetadataProvider as _;
        font.charmap().map('A').expect("A glyph").to_u32()
    };
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm <01020304> Tj ET", |doc| {
            let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<01000000> <01FFFFFF>
endcodespacerange
1 begincidchar
<01020304> 5
endcidchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec();
            let encoding_id = doc.add_object(Stream::new(dictionary! {}, cmap));
            let file_id = doc.add_object(Stream::new(dictionary! {}, face.clone()));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "EmbeddedCID",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            let mut cid_to_gid = vec![0u16; 6];
            cid_to_gid[5] = gid_a as u16;
            let mut stream = Vec::with_capacity(cid_to_gid.len() * 2);
            for gid in cid_to_gid {
                stream.extend_from_slice(&gid.to_be_bytes());
            }
            let cid_to_gid_id = doc.add_object(Stream::new(dictionary! {}, stream));
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "EmbeddedCID",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Identity",
                    "Supplement" => 0,
                },
                "DW" => 1000,
                "CIDToGIDMap" => cid_to_gid_id,
                "FontDescriptor" => descriptor_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => encoding_id,
                "DescendantFonts" => vec![torcular_syntax::Object::Reference(descendant_id)],
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_pattern_cell_text_clip_boundaries() {
    let cases: [&[u8]; 2] = [
        b"BT /F1 6 Tf 4 Tr 1 0 0 1 1 1 Tm (A) Tj ET 0 0 5 5 re f",
        b"BT /F1 6 Tf 4 Tr 1 0 0 1 1 1 Tm (A) Tj 0 Tr ET 0 0 5 5 re f",
    ];
    for (index, cell_content) in cases.iter().enumerate() {
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "FirstChar" => 0,
            "LastChar" => 255,
            "Widths" => vec![torcular_syntax::Object::Integer(600); 256],
        });
        let pattern_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "Pattern",
                "PatternType" => 1,
                "PaintType" => 1,
                "TilingType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => font_id },
                },
            },
            cell_content.to_vec(),
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"/Pattern cs /P1 scn 0 0 20 20 re f".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "Pattern" => dictionary! { "P1" => pattern_id },
            },
        });
        document.objects.insert(
            pages_id,
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
        assert_eq!(
            format!("{vm_list:?}"),
            format!("{legacy_list:?}"),
            "pattern cell text clip case {index} differs"
        );
    }
}

#[test]
fn display_list_from_vm_content_rejects_cell_text_without_registered_font() {
    let mut vm = Vm::<()>::default();
    let mut style = simple_mask_style();
    style.text = [
        9.0, 12.0, 0.0, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
    ];
    vm.define_pattern(
        4,
        VmPattern {
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            bbox: [0.0, 0.0, 2.0, 2.0],
            x_step: 2.0,
            y_step: 2.0,
            colored: true,
            commands: vec![VmTileCommand {
                opcode: HostCommandOpcode::ShowText as u16,
                args: [9.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 65.0],
                style: Some(style),
            }],
        },
    );
    let program = compile_program(
        &parse_ps_program("4 1 0 0 1 0 0 setfillpattern 0 0 5 5 rect fill").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let error = display_list_from_page_content(&content).expect_err("missing cell font");
    assert!(error.contains("ShowText"), "{error}");
    assert!(error.contains("not registered"), "{error}");
}

#[test]
fn display_list_from_vm_content_rejects_unsupported_cell_commands() {
    let mut vm = Vm::<()>::default();
    vm.define_pattern(
        4,
        VmPattern {
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            bbox: [0.0, 0.0, 2.0, 2.0],
            x_step: 2.0,
            y_step: 2.0,
            colored: true,
            commands: vec![VmTileCommand {
                opcode: HostCommandOpcode::BeginGroup as u16,
                args: [0.0; 8],
                style: None,
            }],
        },
    );
    let program = compile_program(
        &parse_ps_program("4 1 0 0 1 0 0 setfillpattern 0 0 5 5 rect fill").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let error = display_list_from_page_content(&content).expect_err("unsupported cell command");
    assert!(error.contains("does not support BeginGroup"), "{error}");
}

#[test]
fn display_list_and_layout_match_legacy_for_composite_tounicode() {
    let face = include_bytes!("../../../../data/fonts/LiberationSans-Regular.ttf").to_vec();
    let gid_a = {
        let font = skrifa::FontRef::new(&face).expect("font");
        use skrifa::MetadataProvider as _;
        font.charmap().map('A').expect("A glyph").to_u32()
    };
    let to_unicode = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<0001> <0041>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
    .to_vec();
    let (document, page_id) =
        pdf_page_from_font_builder(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm <0001> Tj ET", |doc| {
            let file_id = doc.add_object(Stream::new(dictionary! {}, face.clone()));
            let descriptor_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => "EmbeddedCID",
                "Flags" => 32,
                "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
                "ItalicAngle" => 0,
                "Ascent" => 800,
                "Descent" => -200,
                "CapHeight" => 700,
                "StemV" => 80,
                "FontFile2" => file_id,
            });
            let mut cid_to_gid = vec![0u16; 2];
            cid_to_gid[1] = gid_a as u16;
            let mut stream = Vec::with_capacity(cid_to_gid.len() * 2);
            for gid in cid_to_gid {
                stream.extend_from_slice(&gid.to_be_bytes());
            }
            let cid_to_gid_id = doc.add_object(Stream::new(dictionary! {}, stream));
            let to_unicode_id = doc.add_object(Stream::new(dictionary! {}, to_unicode.clone()));
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "EmbeddedCID",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Identity",
                    "Supplement" => 0,
                },
                "DW" => 1000,
                "W" => vec![
                    torcular_syntax::Object::Integer(1),
                    torcular_syntax::Object::Array(vec![torcular_syntax::Object::Integer(500)]),
                ],
                "CIDToGIDMap" => cid_to_gid_id,
                "FontDescriptor" => descriptor_id,
            });
            torcular_syntax::Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "EmbeddedCID",
                "Encoding" => "Identity-H",
                "DescendantFonts" => vec![torcular_syntax::Object::Reference(descendant_id)],
                "ToUnicode" => to_unicode_id,
            })
        });
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(format!("{vm_list:?}"), format!("{legacy_list:?}"));

    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("page content");
    let vm_page = layout_page_from_page_content(&content).expect("layout page");
    let mut legacy = crate::Interpreter::for_text(&document, page_id, 1, PageBox::default());
    legacy.run_page(&document, page_id).expect("legacy page");
    let (legacy_page, _) = legacy.finish_page();
    assert_eq!(vm_page.glyphs.len(), legacy_page.glyphs.len());
    let vm_glyph = vm_page.glyph(0).expect("vm glyph");
    let legacy_glyph = legacy_page.glyph(0).expect("legacy glyph");
    assert_eq!(vm_glyph.glyph.text.as_char(), Some('A'));
    assert_eq!(
        vm_glyph.glyph.text.as_char(),
        legacy_glyph.glyph.text.as_char()
    );
}
