use super::*;
use crate::interp::{generated_free_text_appearance, identity_h_font, Interpreter};
use skrifa::outline::OutlinePen;
use torcular_display::DrawOp;
use torcular_layout::{PageBox, Rect};
use torcular_syntax::lopdf::{dictionary, Document, Object, ObjectId, Stream};

const ARABIC_FACE: &[u8] = include_bytes!("../../data/fonts/test/noto-arabic-subset.ttf");
const VERTICAL_FACE: &[u8] = include_bytes!("../../data/fonts/NotoSansSC-CID.subset.otf");

const ARABIC_TEXT: &str = "\u{0627}\u{0644}\u{0633}\u{0644}\u{0627}\u{0645}";

#[derive(Default)]
struct CountingPen {
    segments: usize,
}

impl OutlinePen for CountingPen {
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

    fn close(&mut self) {
        self.segments += 1;
    }
}

fn page_document(doc: &mut Document, font: Dictionary, content: &[u8]) -> ObjectId {
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(font);
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    page_id
}

fn arabic_document(content: &[u8]) -> (Document, ObjectId) {
    let mut doc = Document::new();
    let file_id = doc.add_object(Stream::new(dictionary! {}, ARABIC_FACE.to_vec()));
    let descriptor_id = doc.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "NotoArabicSubset",
        "Flags" => 32,
        "FontBBox" => vec![0.into(), (-200).into(), 2000.into(), 1000.into()],
        "Ascent" => 900,
        "Descent" => (-300),
        "FontFile2" => file_id,
    });
    let descendant_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "NotoArabicSubset",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal(b"Adobe".to_vec()),
            "Ordering" => Object::string_literal(b"Identity".to_vec()),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW" => 1000,
    });
    let to_unicode = r#"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
4 beginbfchar
<0002> <0627>
<0004> <0644>
<0017> <0633>
<000F> <0645>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
    let cmap_id = doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
    let font = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "NotoArabicSubset",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
        "ToUnicode" => cmap_id,
    };
    let page_id = page_document(&mut doc, font, content);
    (doc, page_id)
}

fn vertical_document(content: &[u8]) -> (Document, ObjectId) {
    let mut doc = Document::new();
    let file_id = doc.add_object(Stream::new(
        dictionary! { "Subtype" => "OpenType" },
        VERTICAL_FACE.to_vec(),
    ));
    let descriptor_id = doc.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "NotoSansSCSubset",
        "Flags" => 4,
        "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 800.into()],
        "Ascent" => 880,
        "Descent" => (-120),
        "FontFile3" => file_id,
    });
    let descendant_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType0",
        "BaseFont" => "NotoSansSCSubset",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal(b"Adobe".to_vec()),
            "Ordering" => Object::string_literal(b"Identity".to_vec()),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW2" => vec![880.into(), (-1000).into()],
        "W2" => vec![
            Object::Integer(1391),
            Object::Array(vec![(-1200).into(), 300.into(), 800.into()]),
        ],
    });
    let to_unicode = r#"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<056F> <3002>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
    let cmap_id = doc.add_object(Stream::new(dictionary! {}, to_unicode.as_bytes().to_vec()));
    let font = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "NotoSansSCSubset",
        "Encoding" => "Identity-V",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
        "ToUnicode" => cmap_id,
    };
    let page_id = page_document(&mut doc, font, content);
    (doc, page_id)
}

#[test]
fn shape_text_joins_arabic_in_visual_order() {
    let run = shape_text(ARABIC_FACE, 0, ARABIC_TEXT, ShapeDirection::Auto).expect("shaped");
    assert_eq!(run.glyphs.len(), 5, "{:?}", run.glyphs);
    assert_eq!(run.units_per_em, 1000);
    assert!(run.glyphs.iter().all(|glyph| glyph.glyph_id != 0));
    assert!(
        run.glyphs
            .windows(2)
            .any(|pair| pair[0].cluster > pair[1].cluster),
        "RTL glyphs must be in visual order with decreasing clusters: {:?}",
        run.glyphs
    );
    let base = [2, 4, 23, 4, 2, 15];
    assert!(
        run.glyphs.len() != base.len()
            || run
                .glyphs
                .iter()
                .zip(base)
                .any(|(glyph, base_gid)| glyph.glyph_id != base_gid),
        "joining must change the cmap glyphs: {:?}",
        run.glyphs
    );
}

#[test]
fn shape_text_applies_vertical_vrt2_glyph_substitution() {
    let horizontal =
        shape_text(VERTICAL_FACE, 0, "\u{3002}", ShapeDirection::LeftToRight).expect("horizontal");
    let vertical =
        shape_text(VERTICAL_FACE, 0, "\u{3002}", ShapeDirection::Vertical).expect("vertical");
    assert_eq!(horizontal.glyphs.len(), 1);
    assert_eq!(vertical.glyphs.len(), 1);
    assert_eq!(horizontal.glyphs[0].glyph_id, 2);
    assert_eq!(vertical.glyphs[0].glyph_id, 10);
    assert_eq!(horizontal.units_per_em, 1000);
    assert_eq!(vertical.units_per_em, 1000);
}

#[test]
fn vertical_variants_map_source_codes_one_to_one() {
    let mut cid_to_gid = vec![0u16; 1392];
    cid_to_gid[1391] = 2;
    let to_unicode = r#"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfchar
<056F> <3002>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
"#;
    let cmap = torcular_syntax::lopdf::ToUnicodeCMap::parse(to_unicode.as_bytes().to_vec())
        .expect("ToUnicode map");
    let font = Font {
        font_data: Some(Arc::new(VERTICAL_FACE.to_vec())),
        parsed_cff: None,
        composite: true,
        vertical: true,
        code_len: 2,
        identity_encoding: true,
        to_unicode: Some(Arc::new(cmap)),
        cid_to_gid: Some(cid_to_gid),
        ..Font::default()
    };
    let gids = font
        .vertical_variant_gids(&[0x05, 0x6F])
        .expect("vertical substitutes");
    assert_eq!(gids, vec![10]);
    let mut horizontal = CountingPen::default();
    assert!(font.outline_to(0x056F, 2, 20.0, &mut horizontal));
    let mut vertical = CountingPen::default();
    assert!(font.outline_gid_to(10, 20.0, &mut vertical));
    assert!(horizontal.segments > 0);
    assert!(vertical.segments > 0);
}

#[test]
fn page_text_shapes_arabic_joining_and_keeps_extracted_text() {
    let (doc, page_id) =
        arabic_document(b"BT /F1 20 Tf 20 200 Td <00020004001700040002000F> Tj ET");
    let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
    interpreter.run_page(&doc, page_id).expect("page runs");
    let (layout, display_list) = interpreter.finish_page();

    let shaped =
        shape_text(ARABIC_FACE, 0, ARABIC_TEXT, ShapeDirection::RightToLeft).expect("shaped");
    assert_eq!(layout.glyphs.len(), ARABIC_TEXT.chars().count());
    let mut expected_gids: Vec<u32> = shaped
        .glyphs
        .iter()
        .take(shaped.glyphs.len() - 1)
        .map(|glyph| glyph.glyph_id)
        .collect();
    let last = shaped.glyphs.last().expect("last shaped glyph").glyph_id;
    expected_gids.extend([last, last]);
    assert_eq!(
        layout
            .paint
            .iter()
            .map(|paint| paint.gid)
            .collect::<Vec<_>>(),
        expected_gids
    );
    let runs = layout.build_text_runs();
    let text: String = runs
        .iter()
        .map(|run| layout.run_text(run).into_owned())
        .collect();
    assert_eq!(text, ARABIC_TEXT);
    let total_advance: i64 = (0..layout.glyphs.len())
        .map(|index| layout.glyph_advance(index).x)
        .sum();
    let expected: i64 = shaped
        .glyphs
        .iter()
        .map(|glyph| i64::from(glyph.x_advance) * 20_000_000 / 1000)
        .sum();
    assert!(
        (total_advance - expected).abs() <= 6,
        "advance {total_advance} vs shaped {expected}"
    );
    let origins: Vec<_> = (0..layout.glyphs.len())
        .map(|index| layout.glyph_origin(index).x)
        .collect();
    assert!(
        origins.windows(2).all(|pair| pair[0] <= pair[1]),
        "{origins:?}"
    );
    assert!(origins[1..].iter().any(|origin| *origin > origins[0]));
    let glyph_ops: Vec<_> = display_list
        .ops
        .iter()
        .filter(|op| matches!(op, DrawOp::GlyphPath { .. }))
        .collect();
    assert_eq!(glyph_ops.len(), shaped.glyphs.len(), "{display_list:?}");
    assert!(glyph_ops.iter().all(|op| match op {
        DrawOp::GlyphPath { outline, .. } => !outline.segments.is_empty(),
        _ => false,
    }));
}

#[test]
fn one_to_one_arabic_letter_keeps_declared_advance() {
    let (doc, page_id) = arabic_document(b"BT /F1 20 Tf 20 200 Td <0002> Tj ET");
    let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
    interpreter.run_page(&doc, page_id).expect("page runs");
    let (layout, _display_list) = interpreter.finish_page();
    assert_eq!(layout.glyphs.len(), 1);
    assert_eq!(layout.paint[0].gid, 2);
    assert_eq!(layout.glyph_advance(0).x, 20_000_000);
    let runs = layout.build_text_runs();
    let text: String = runs
        .iter()
        .map(|run| layout.run_text(run).into_owned())
        .collect();
    assert_eq!(text, "\u{0627}");
}

#[test]
fn vertical_page_text_uses_vert_glyph_and_keeps_w2_metrics() {
    let (doc, page_id) = vertical_document(b"BT /F1 20 Tf 100 700 Td <056F> Tj ET");
    let mut interpreter = Interpreter::for_page(&doc, page_id, 1, PageBox::default());
    interpreter.run_page(&doc, page_id).expect("page runs");
    let (layout, display_list) = interpreter.finish_page();
    assert_eq!(layout.glyphs.len(), 1);
    assert_eq!(layout.paint[0].gid, 10);
    assert_eq!(layout.glyph_advance(0).y, -24_000_000);
    assert_eq!(layout.glyph_origin(0).x, 94_000_000);
    assert_eq!(layout.glyph_origin(0).y, 684_000_000);
    let runs = layout.build_text_runs();
    let text: String = runs
        .iter()
        .map(|run| layout.run_text(run).into_owned())
        .collect();
    assert_eq!(text, "\u{3002}");
    let glyph_ops: Vec<_> = display_list
        .ops
        .iter()
        .filter(|op| matches!(op, DrawOp::GlyphPath { .. }))
        .collect();
    assert_eq!(glyph_ops.len(), 1, "{display_list:?}");
    let Some(DrawOp::GlyphPath { outline, .. }) = glyph_ops.first() else {
        panic!("expected one glyph outline");
    };
    let mut pen = CountingPen::default();
    let font = vertical_font(&doc, page_id);
    assert!(font.outline_gid_to(10, 20.0, &mut pen));
    assert_eq!(outline.segments.len(), pen.segments);
}

fn vertical_font(doc: &Document, page_id: ObjectId) -> Font {
    let page = doc.get_dictionary(page_id).expect("page dict");
    let resources = page
        .get_deref(b"Resources", doc)
        .and_then(Object::as_dict)
        .expect("resources");
    let fonts = resources
        .get_deref(b"Font", doc)
        .and_then(Object::as_dict)
        .expect("fonts");
    let font_dict = fonts
        .get_deref(b"F1", doc)
        .and_then(Object::as_dict)
        .expect("font");
    Font::from_dict(doc, font_dict)
}

#[test]
fn free_text_rtl_shapes_with_the_pure_rust_bridge() {
    let mut doc = Document::new();
    let metrics_dict = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    };
    let search = crate::substitute::FontSearch::default();
    let metrics = Font::from_dict_with_search(&doc, &metrics_dict, &search);
    let hb_font = identity_h_font(ARABIC_FACE, 0, "NotoArabicSubset", &[], &metrics, &search)
        .expect("identity font");
    let mut fonts = std::collections::BTreeMap::new();
    fonts.insert(b"F1".to_vec(), hb_font);
    let mut rc = vec![0xFEu8, 0xFF];
    let rich = format!("<body><p>{ARABIC_TEXT}</p></body>");
    for unit in rich.encode_utf16() {
        rc.extend_from_slice(&unit.to_be_bytes());
    }
    let annot_id = doc.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![100.into(), 600.into(), 300.into(), 640.into()],
        "RC" => Object::string_literal(rc),
        "DA" => Object::string_literal("/F1 12 Tf 0 0 0 rg"),
        "Q" => 0,
    });
    let rect = Rect::new(100_000_000, 600_000_000, 300_000_000, 640_000_000);
    let (form, _bbox) = generated_free_text_appearance(
        &doc,
        doc.get_dictionary(annot_id).expect("annotation"),
        rect,
        &fonts,
        &search,
    )
    .expect("generated RTL free text");
    let content = String::from_utf8(form.content.to_vec()).expect("UTF-8");
    assert!(content.contains("/HB0 12 Tf"), "{content}");
    assert!(
        content.contains('<') && content.contains(" Tj\n"),
        "{content}"
    );
    assert!(form.resources.fonts.contains_key(b"HB0".as_slice()));
}
