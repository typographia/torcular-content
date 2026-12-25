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
