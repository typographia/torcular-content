use super::*;
use crate::ps_vm::{ContextRegisters, PageContent, Vm, VmMode};
use torcular_syntax::lopdf::{dictionary, Stream};

#[test]
fn embedded_font_program_travels_with_font_metrics() {
    let face = include_bytes!("../../../../data/fonts/test/droid-fallback-subset.ttf").to_vec();
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_file_id = document.add_object(Stream::new(dictionary! {}, face.clone()));
    let descriptor_id = document.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "DroidSans",
        "Flags" => 32,
        "FontBBox" => vec![(-200).into(), (-300).into(), 1200.into(), 1000.into()],
        "ItalicAngle" => 0,
        "Ascent" => 800,
        "Descent" => -200,
        "CapHeight" => 700,
        "StemV" => 80,
        "FontFile2" => font_file_id,
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "TrueType",
        "BaseFont" => "DroidSans",
        "FirstChar" => 0,
        "LastChar" => 255,
        "Widths" => vec![Object::Integer(500); 256],
        "Encoding" => "WinAnsiEncoding",
        "FontDescriptor" => descriptor_id,
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 12 Tf (A) Tj ET".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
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

    let page = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("embedded font page");
    let program = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .and_then(|(_, metrics)| metrics.font_program.as_ref())
        .expect("embedded font program");
    assert_eq!(program.format, 1);
    assert_eq!(program.data, face);

    let bytes = page.encode().expect("encode page content");
    let decoded = PageContent::decode(&bytes).expect("decode page content");
    let restored = decoded
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .and_then(|(_, metrics)| metrics.font_program.as_ref())
        .expect("decoded font program");
    assert_eq!(restored, program);

    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore page");
    let metrics = vm.font_metrics(1).expect("restored metrics");
    assert_eq!(metrics.font_program.as_ref(), Some(program));
}

fn font_page_document(
    build_font: impl FnOnce(&mut Document) -> Object,
    content: Vec<u8>,
) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_object = build_font(&mut document);
    let font_id = match font_object {
        Object::Reference(id) => id,
        other => document.add_object(other),
    };
    let content_id = document.add_object(Stream::new(dictionary! {}, content));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.0.into(), 612.into(), 792.0.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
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
    (document, page_id)
}

#[test]
fn font_metrics_carry_descriptor_flags_widths_and_differences_names() {
    let (document, page_id) = font_page_document(
        |_| {
            Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "AGaramond",
                "FirstChar" => 0,
                "LastChar" => 255,
                "Widths" => vec![Object::Integer(500); 256],
                "Encoding" => dictionary! {
                    "Type" => "Encoding",
                    "Differences" => vec![Object::Integer(65), Object::Name("B".into())],
                },
                "FontDescriptor" => dictionary! {
                    "Type" => "FontDescriptor",
                    "FontName" => "AGaramond",
                    "Flags" => 34,
                    "FontWeight" => 600,
                    "ItalicAngle" => -12,
                },
            })
        },
        b"BT /F1 12 Tf (A) Tj ET".to_vec(),
    );
    let page = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("font metadata page");
    let metrics = &page.fonts()[0].1;
    assert_eq!(metrics.base_name, "AGaramond");
    assert!(metrics.has_descriptor);
    assert_eq!(metrics.flags, 34);
    assert_eq!(metrics.font_weight, Some(600.0));
    assert_eq!(metrics.italic_angle, Some(-12.0));
    assert!(metrics.has_widths);
    assert_eq!(metrics.glyph_names, vec![(65, "B".to_string())]);
    assert_eq!(metrics.text_for_code(65), Some("B"));
}

#[test]
fn font_metrics_carry_embedded_cmap_cid_to_gid_and_ordering() {
    let (document, page_id) = font_page_document(
        |doc| {
            let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<8000> <FFFF>
endcodespacerange
1 begincidchar
<8001> 10
endcidchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
            .to_vec();
            let encoding_id = doc.add_object(Stream::new(dictionary! {}, cmap));
            let cid_to_gid_id =
                doc.add_object(Stream::new(dictionary! {}, vec![0u8, 0, 0, 0, 0, 2, 0, 3]));
            let descendant_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "CIDFontType2",
                "BaseFont" => "TestCMap",
                "CIDSystemInfo" => dictionary! {
                    "Registry" => "Adobe",
                    "Ordering" => "Japan1",
                    "Supplement" => 6,
                },
                "DW" => 1000,
                "CIDToGIDMap" => cid_to_gid_id,
            });
            Object::Dictionary(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "TestCMap",
                "Encoding" => encoding_id,
                "DescendantFonts" => vec![Object::Reference(descendant_id)],
            })
        },
        b"BT /F1 10 Tf <8001> Tj ET".to_vec(),
    );
    let page = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("composite metadata page");
    let metrics = &page.fonts()[0].1;
    assert_eq!(metrics.base_name, "TestCMap");
    assert_eq!(metrics.embedded_cmap, Some(vec![(0x8001, 10)]));
    assert_eq!(metrics.cid_to_gid, Some(vec![0, 0, 2, 3]));
    assert_eq!(metrics.cid_ordering.as_deref(), Some("Japan1"));
    assert!(!metrics.identity_encoding);
    assert!(metrics.cid_from_code.is_none());
}
