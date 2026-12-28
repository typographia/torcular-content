use super::*;
use crate::ps_vm::{
    ContextRegisters, HostCommand, PageContent, RunOutcome, Vm, VmMode, COLOR_SPACE_RGB,
};
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

fn type3_document(
    content: &[u8],
    charprocs: &[(&str, &[u8])],
    font_resources: Option<Dictionary>,
) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let mut charproc_dict = Dictionary::new();
    let mut differences = vec![Object::Integer(65)];
    let mut widths = Vec::new();
    for (name, data) in charprocs {
        let stream_id = document.add_object(Stream::new(dictionary! {}, data.to_vec()));
        charproc_dict.set(*name, Object::Reference(stream_id));
        differences.push(Object::Name(name.as_bytes().to_vec().into()));
        widths.push(Object::Real(10.0));
    }
    let first_char = 65;
    let last_char = first_char + charprocs.len().saturating_sub(1) as i64;
    let mut font = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "FontMatrix" => vec![
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => Object::Dictionary(charproc_dict),
        "Encoding" => dictionary! { "Differences" => Object::Array(differences) },
        "FirstChar" => first_char,
        "LastChar" => last_char,
        "Widths" => Object::Array(widths),
    };
    if let Some(resources) = font_resources {
        font.set("Resources", Object::Dictionary(resources));
    }
    let font_id = document.add_object(font);
    let resources = dictionary! { "Font" => dictionary! { "F3" => Object::Reference(font_id) } };
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => resources,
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

fn run_page(document: &Document, page_id: ObjectId) -> (PageContent, Vm<()>) {
    let content = pdf_page_content(
        document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("pdf page content");
    let bytes = content.encode().expect("encode page content");
    let decoded = PageContent::decode(&bytes).expect("decode page content");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore page content");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    (decoded, vm)
}

fn command_names(vm: &Vm<()>) -> Vec<&'static str> {
    vm.host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect()
}

fn commands_named<'a>(vm: &'a Vm<()>, name: &str) -> Vec<&'a HostCommand> {
    vm.host_commands()
        .iter()
        .filter(|command| command.opcode_name() == Some(name))
        .collect()
}

#[test]
fn type3_charproc_paints_vector_at_transformed_text_matrix() {
    let (document, page_id) = type3_document(
        b"1 0 0 1 5 5 cm BT /F3 10 Tf 2 0 0 3 30 40 Tm (A) Tj ET",
        &[("A", b"10 0 d0 0 0 10 10 re f")],
        None,
    );
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert!(names.contains(&"fill"), "{names:?}");
    assert!(!names.contains(&"show_text"), "{names:?}");
    let concats = commands_named(&vm, "concat");
    assert_eq!(concats.len(), 2, "{names:?}");
    assert_eq!(concats[0].args[..6], [1.0, 0.0, 0.0, 1.0, 5.0, 5.0]);
    // FontMatrix 0.1 * size 10 is identity, so the glyph delta is the
    // transformed text matrix before the page CTM.
    assert_eq!(concats[1].args[..6], [2.0, 0.0, 0.0, 3.0, 30.0, 40.0]);
    let rects = commands_named(&vm, "rect");
    assert!(rects
        .iter()
        .any(|command| command.args[..4] == [0.0, 0.0, 10.0, 10.0]));
    assert_eq!(commands_named(&vm, "save_state").len(), 1);
    assert_eq!(commands_named(&vm, "restore_state").len(), 1);
}

#[test]
fn type3_multiple_glyphs_advance_text_matrix() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf 1 0 0 1 5 7 Tm (AB) Tj ET",
        &[
            ("A", b"1 0 0 rg 0 0 10 10 re f"),
            ("B", b"0 0 1 rg 0 0 5 10 re f"),
        ],
        None,
    );
    let (_content, vm) = run_page(&document, page_id);
    let concats = commands_named(&vm, "concat");
    assert_eq!(concats.len(), 2);
    assert_eq!(concats[0].args[..6], [1.0, 0.0, 0.0, 1.0, 5.0, 7.0]);
    assert_eq!(concats[1].args[..6], [1.0, 0.0, 0.0, 1.0, 15.0, 7.0]);
    assert_eq!(commands_named(&vm, "fill").len(), 2);
    let colors: Vec<[f32; 4]> = commands_named(&vm, "set_fill_color")
        .iter()
        .map(|command| {
            [
                command.args[0],
                command.args[1],
                command.args[2],
                command.args[3],
            ]
        })
        .collect();
    assert!(
        colors.contains(&[COLOR_SPACE_RGB, 1.0, 0.0, 0.0]),
        "{colors:?}"
    );
    assert!(
        colors.contains(&[COLOR_SPACE_RGB, 0.0, 0.0, 1.0]),
        "{colors:?}"
    );
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::TextMatrixE), 25.0);
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::TextMatrixF), 7.0);
}

#[test]
fn type3_missing_charproc_paints_nothing_but_advances() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf 1 0 0 1 5 7 Tm (AB) Tj ET",
        &[("A", b"0 0 10 10 re f")],
        None,
    );
    // B has an encoding name in /Encoding?  Differences only lists /A, so B
    // has no glyph name and no charproc.
    let (_content, vm) = run_page(&document, page_id);
    assert_eq!(commands_named(&vm, "fill").len(), 1);
    assert_eq!(commands_named(&vm, "concat").len(), 1);
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::TextMatrixE), 15.0);
}

#[test]
fn type3_charproc_reads_font_resource_colour_space() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf (A) Tj ET",
        &[("A", b"/CS cs 1 0 0 sc 0 0 10 10 re f")],
        Some(dictionary! {
            "ColorSpace" => dictionary! { "CS" => "DeviceRGB" }
        }),
    );
    let (_content, vm) = run_page(&document, page_id);
    let colors: Vec<&HostCommand> = commands_named(&vm, "set_fill_color");
    assert!(colors
        .iter()
        .any(|command| { command.args[..4] == [COLOR_SPACE_RGB, 1.0, 0.0, 0.0] }));
    assert_eq!(commands_named(&vm, "fill").len(), 1);
}

#[test]
fn type3_charproc_unsupported_operator_rejects_page() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf (A) Tj ET",
        &[("A", b"0 0 10 10 re BX")],
        None,
    );
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("unsupported charproc operator must reject the page");
    assert!(error.contains("not lowered"), "{error}");
}

#[test]
fn type3_invisible_render_mode_skips_charproc() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf 3 Tr 1 0 0 1 5 7 Tm (AB) Tj ET",
        &[("A", b"0 0 10 10 re f"), ("B", b"0 0 10 10 re f")],
        None,
    );
    let (_content, vm) = run_page(&document, page_id);
    assert!(commands_named(&vm, "fill").is_empty());
    assert_eq!(commands_named(&vm, "concat").len(), 0);
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::TextMatrixE), 25.0);
}

fn annotation_appearance_document(
    page_content: &[u8],
    appearance_content: &[u8],
    appearance_resources: Option<Dictionary>,
    rect: [f32; 4],
    bbox: [f32; 4],
    matrix: Option<[f32; 6]>,
    flags: i64,
    page_resources: Dictionary,
) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let mut appearance = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Form",
        "FormType" => 1,
        "BBox" => vec![
            Object::Real(bbox[0]),
            Object::Real(bbox[1]),
            Object::Real(bbox[2]),
            Object::Real(bbox[3]),
        ],
    };
    if let Some(matrix) = matrix {
        appearance.set(
            "Matrix",
            vec![
                Object::Real(matrix[0]),
                Object::Real(matrix[1]),
                Object::Real(matrix[2]),
                Object::Real(matrix[3]),
                Object::Real(matrix[4]),
                Object::Real(matrix[5]),
            ],
        );
    }
    if let Some(resources) = appearance_resources {
        appearance.set("Resources", Object::Dictionary(resources));
    }
    let appearance_id = document.add_object(Stream::new(appearance, appearance_content.to_vec()));
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Square",
        "Rect" => vec![
            Object::Real(rect[0]),
            Object::Real(rect[1]),
            Object::Real(rect[2]),
            Object::Real(rect[3]),
        ],
        "F" => flags,
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
    });
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, page_content.to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => page_resources,
        "Annots" => vec![Object::Reference(annot_id)],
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
fn annotation_appearance_stream_is_placed_after_page_content() {
    let resources = dictionary! {
        "ColorSpace" => dictionary! { "CS" => "DeviceRGB" }
    };
    let (document, page_id) = annotation_appearance_document(
        b"0 0 1 rg 0 0 5 5 re f",
        b"/CS cs 1 0 0 sc 0 0 10 10 re f",
        Some(resources),
        [10.0, 20.0, 110.0, 120.0],
        [0.0, 0.0, 10.0, 10.0],
        Some([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]),
        0,
        dictionary! {},
    );
    let (_content, vm) = run_page(&document, page_id);
    let commands = vm.host_commands();
    let fills: Vec<usize> = commands
        .iter()
        .enumerate()
        .filter(|(_, command)| command.opcode_name() == Some("fill"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(fills.len(), 2, "{:?}", command_names(&vm));
    let clip_rect = commands.iter().position(|command| {
        command.opcode_name() == Some("rect") && command.args[..4] == [10.0, 20.0, 100.0, 100.0]
    });
    let clip_rect = clip_rect.expect("annotation /Rect clip");
    assert!(fills[0] < clip_rect, "page content must come first");
    assert!(clip_rect < fills[1], "annotation paints after its clip");
    let concats: Vec<&HostCommand> = commands
        .iter()
        .filter(|command| command.opcode_name() == Some("concat"))
        .collect();
    assert_eq!(concats.len(), 2);
    assert_eq!(concats[0].args[..6], [5.0, 0.0, 0.0, 5.0, 10.0, 20.0]);
    assert_eq!(concats[1].args[..6], [2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
    let red_fill = commands.iter().position(|command| {
        command.opcode_name() == Some("set_fill_color")
            && command.args[..5] == [COLOR_SPACE_RGB, 1.0, 0.0, 0.0, 0.0]
    });
    let red_fill = red_fill.expect("annotation resource colour space resolved");
    assert!(red_fill < fills[1]);
    assert!(commands.iter().any(|command| {
        command.opcode_name() == Some("rect") && command.args[..4] == [0.0, 0.0, 10.0, 10.0]
    }));
}

#[test]
fn hidden_annotations_are_skipped() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let appearance = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Form",
        "BBox" => vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(10),
            Object::Integer(10),
        ],
    };
    let appearance_id =
        document.add_object(Stream::new(appearance, b"1 0 0 rg 0 0 10 10 re f".to_vec()));
    let mut annots = Vec::new();
    for flags in [1i64, 2, 0x20] {
        let annot_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![0.into(), 0.into(), 20.into(), 20.into()],
            "F" => flags,
            "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
        });
        annots.push(Object::Reference(annot_id));
    }
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 0 1 rg 0 0 5 5 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => Object::Array(annots),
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

    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert_eq!(commands_named(&vm, "fill").len(), 1, "{names:?}");
    assert!(commands_named(&vm, "save_state").is_empty(), "{names:?}");
    assert!(commands_named(&vm, "clip").is_empty(), "{names:?}");
}

#[test]
fn annotation_appearance_without_resources_uses_page_resources() {
    let (document, page_id) = annotation_appearance_document(
        b"0 0 1 rg 0 0 5 5 re f",
        b"/CS cs 0 1 0 sc 0 0 10 10 re f",
        None,
        [10.0, 20.0, 110.0, 120.0],
        [0.0, 0.0, 10.0, 10.0],
        None,
        0,
        dictionary! {
            "ColorSpace" => dictionary! { "CS" => "DeviceRGB" }
        },
    );
    let (_content, vm) = run_page(&document, page_id);
    let green = commands_named(&vm, "set_fill_color")
        .iter()
        .any(|command| command.args[..4] == [COLOR_SPACE_RGB, 0.0, 1.0, 0.0]);
    assert!(green, "{:?}", command_names(&vm));
}

#[test]
fn annotation_unsupported_appearance_resource_rejects_page() {
    let (document, page_id) = annotation_appearance_document(
        b"0 0 1 rg 0 0 5 5 re f",
        b"/Missing cs 0 0 0 sc 0 0 10 10 re f",
        None,
        [10.0, 20.0, 110.0, 120.0],
        [0.0, 0.0, 10.0, 10.0],
        None,
        0,
        dictionary! {},
    );
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("unsupported appearance resource must reject the page");
    assert!(
        error.contains("colour space resource") || error.contains("not resolved"),
        "{error}"
    );
}

#[test]
fn annotation_missing_free_text_appearance_generates_text() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "Contents" => Object::string_literal("Free text note"),
        "F" => 4,
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 0 1 rg 0 0 5 5 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert!(!commands_named(&vm, "show_text").is_empty(), "{names:?}");
    assert!(!commands_named(&vm, "fill").is_empty(), "{names:?}");
}

#[test]
fn annotation_missing_widget_appearance_generates_text_and_border() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::string_literal("Name"),
        "V" => Object::string_literal("Hello field"),
        "DA" => Object::string_literal("/Helv 12 Tf 0 g"),
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "F" => 4,
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
        "AcroForm" => dictionary! {
            "DR" => dictionary! {
                "Font" => dictionary! {
                    "Helv" => dictionary! {
                        "Type" => "Font",
                        "Subtype" => "Type1",
                        "BaseFont" => "Helvetica",
                    },
                },
            },
        },
    });
    document.trailer.set("Root", catalog_id);
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert!(!commands_named(&vm, "show_text").is_empty(), "{names:?}");
    assert!(
        !vm.fonts.is_empty(),
        "generated widget registers its /DA font"
    );
}

#[test]
fn annotation_widget_with_need_appearances_generates_over_stored_appearance() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let stored_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        },
        b"0 1 0 rg 0 0 100 100 re f".to_vec(),
    ));
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::string_literal("Name"),
        "V" => Object::string_literal("Generated"),
        "DA" => Object::string_literal("/Helv 12 Tf 0 g"),
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "F" => 4,
        "AP" => dictionary! {
            "N" => Object::Reference(stored_id),
        },
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
        "AcroForm" => dictionary! {
            "NeedAppearances" => true,
            "DR" => dictionary! {
                "Font" => dictionary! {
                    "Helv" => dictionary! {
                        "Type" => "Font",
                        "Subtype" => "Type1",
                        "BaseFont" => "Helvetica",
                    },
                },
            },
        },
    });
    document.trailer.set("Root", catalog_id);
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert!(!commands_named(&vm, "show_text").is_empty(), "{names:?}");
    let stored_green = commands_named(&vm, "set_fill_color")
        .iter()
        .any(|command| command.args[..4] == [COLOR_SPACE_RGB, 0.0, 1.0, 0.0]);
    assert!(
        !stored_green,
        "NeedAppearances regenerates the widget instead of using stored /AP"
    );
}

#[test]
fn annotation_as_state_selects_named_normal_appearance() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let make_stream = |document: &mut Document, color: &str| {
        document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            },
            format!("{color} rg 0 0 10 10 re f").into_bytes(),
        ))
    };
    let on_id = make_stream(&mut document, "1 0 0");
    let off_id = make_stream(&mut document, "0 1 0");
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "F" => 4,
        "AS" => "Off",
        "AP" => dictionary! {
            "N" => dictionary! {
                "On" => Object::Reference(on_id),
                "Off" => Object::Reference(off_id),
            }
        },
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
    let (_content, vm) = run_page(&document, page_id);
    let colors = commands_named(&vm, "set_fill_color");
    let has_green = colors
        .iter()
        .any(|command| command.args[..4] == [COLOR_SPACE_RGB, 0.0, 1.0, 0.0]);
    let has_red = colors
        .iter()
        .any(|command| command.args[..4] == [COLOR_SPACE_RGB, 1.0, 0.0, 0.0]);
    assert!(has_green, "{:?}", command_names(&vm));
    assert!(!has_red, "{:?}", command_names(&vm));
}

#[test]
fn type3_charproc_form_and_image_use_font_resources() {
    let mut document = Document::with_version("1.7");
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        vec![0, 255, 0],
    ));
    let charproc_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Fm Do q 10 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "FontMatrix" => vec![
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => dictionary! { "A" => Object::Reference(charproc_id) },
        "Encoding" => dictionary! {
            "Differences" => vec![Object::Integer(65), Object::Name("A".into())]
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![Object::Real(10.0)],
        "Resources" => dictionary! {
            "XObject" => dictionary! {
                "Fm" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
            }
        },
    });
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F3 10 Tf (A) Tj ET".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F3" => Object::Reference(font_id) } },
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

    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.images().len(), 1);
    assert_eq!(commands_named(&vm, "show_image").len(), 1);
    let colors = commands_named(&vm, "set_fill_color");
    assert!(colors
        .iter()
        .any(|command| { command.args[..4] == [COLOR_SPACE_RGB, 1.0, 0.0, 0.0] }));
    assert!(command_names(&vm).contains(&"fill"));
}

#[test]
fn nested_type3_text_uses_font_resources() {
    let mut document = Document::with_version("1.7");
    let inner_proc_id =
        document.add_object(Stream::new(dictionary! {}, b"0 0 10 10 re f".to_vec()));
    let inner_font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "FontMatrix" => vec![
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => dictionary! { "A" => Object::Reference(inner_proc_id) },
        "Encoding" => dictionary! {
            "Differences" => vec![Object::Integer(65), Object::Name("A".into())]
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![Object::Real(10.0)],
    });
    let outer_proc_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /Inner 10 Tf 0 0 Td (A) Tj ET".to_vec(),
    ));
    let outer_font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "FontMatrix" => vec![
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => dictionary! { "A" => Object::Reference(outer_proc_id) },
        "Encoding" => dictionary! {
            "Differences" => vec![Object::Integer(65), Object::Name("A".into())]
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![Object::Real(10.0)],
        "Resources" => dictionary! {
            "Font" => dictionary! { "Inner" => Object::Reference(inner_font_id) }
        },
    });
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F3 10 Tf 1 0 0 1 5 6 Tm (A) Tj ET".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F3" => Object::Reference(outer_font_id) } },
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

    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.fonts().len(), 2);
    let concats = commands_named(&vm, "concat");
    assert_eq!(concats.len(), 2);
    assert_eq!(concats[0].args[..6], [1.0, 0.0, 0.0, 1.0, 5.0, 6.0]);
    // The outer CharProc reset its text matrices, so the nested glyph's
    // delta is local to the translated outer glyph CTM.
    assert_eq!(concats[1].args[..6], [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    assert_eq!(commands_named(&vm, "fill").len(), 1);
}

#[test]
fn recursive_type3_glyph_rejects_page() {
    let mut document = Document::with_version("1.7");
    let charproc_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F3 10 Tf (A) Tj ET".to_vec(),
    ));
    let outer_id = document.new_object_id();
    let font = dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "FontMatrix" => vec![
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.1),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => dictionary! { "A" => Object::Reference(charproc_id) },
        "Encoding" => dictionary! {
            "Differences" => vec![Object::Integer(65), Object::Name("A".into())]
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![Object::Real(10.0)],
        "Resources" => dictionary! {
            "Font" => dictionary! { "F3" => Object::Reference(outer_id) }
        },
    };
    document.objects.insert(outer_id, Object::Dictionary(font));
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F3 10 Tf (A) Tj ET".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Font" => dictionary! { "F3" => Object::Reference(outer_id) }
        },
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
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("recursive Type3 glyph must reject the page");
    assert!(error.contains("Type3 glyph nesting is too deep"), "{error}");
}

#[test]
fn annotation_hidden_by_optional_content_is_skipped() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let ocg_id = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::string_literal(b"HiddenLayer".to_vec()),
    });
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(10),
            ],
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Square",
        "Rect" => vec![0.into(), 0.into(), 20.into(), 20.into()],
        "F" => 0,
        "OC" => Object::Reference(ocg_id),
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 0 1 rg 0 0 5 5 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
        "OCProperties" => dictionary! {
            "OCGs" => vec![Object::Reference(ocg_id)],
            "D" => dictionary! {
                "BaseState" => "ON",
                "OFF" => vec![Object::Reference(ocg_id)],
            },
        },
    });
    document.trailer.set("Root", catalog_id);

    let (_content, vm) = run_page(&document, page_id);
    assert_eq!(commands_named(&vm, "fill").len(), 1);
    assert!(commands_named(&vm, "save_state").is_empty());
}

#[test]
fn fixed_print_watermark_applies_matrix_and_media_box_offsets() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(10),
            ],
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Watermark",
        "Rect" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "F" => Object::Integer(4),
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
        "FixedPrint" => dictionary! {
            "Type" => "FixedPrint",
            "Matrix" => vec![
                Object::Real(0.5),
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(0.5),
                Object::Integer(10),
                Object::Integer(20),
            ],
            "H" => Object::Real(0.25),
            "V" => Object::Real(0.5),
        },
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, b"q Q\n".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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

    let (_content, vm) = run_page(&document, page_id);
    let concats = commands_named(&vm, "concat");
    assert!(
        concats.iter().any(|command| {
            command.args.len() >= 6
                && command.args[..6] == [10.0, 0.0, 0.0, 10.0, 60.0, 120.0]
        }),
        "{:?}",
        command_names(&vm)
    );
    assert!(commands_named(&vm, "fill").len() >= 1);
}

fn generated_annotation_document(annotations: Vec<Dictionary>) -> (Document, ObjectId) {
    use torcular_syntax::lopdf::dictionary;
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut annots = Vec::new();
    for mut annotation in annotations {
        annotation.set("Type", "Annot");
        annotation.set("F", 4);
        let id = document.add_object(annotation);
        annots.push(Object::Reference(id));
    }
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => Object::Array(annots),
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
fn generated_vector_annotations_lower_as_appearances() {
    use torcular_syntax::lopdf::dictionary;
    let square = dictionary! {
        "Subtype" => "Square",
        "Rect" => vec![10.into(), 20.into(), 60.into(), 70.into()],
        "C" => vec![0.into(), 0.into(), 1.into()],
        "IC" => vec![1.into(), 0.into(), 0.into()],
        "BS" => dictionary! { "W" => 2 },
    };
    let note = dictionary! {
        "Subtype" => "Text",
        "Rect" => vec![80.into(), 90.into(), 85.into(), 95.into()],
    };
    let highlight = dictionary! {
        "Subtype" => "Highlight",
        "Rect" => vec![10.into(), 20.into(), 100.into(), 120.into()],
        "QuadPoints" => vec![
            10.into(), 110.into(), 90.into(), 110.into(),
            10.into(), 100.into(), 90.into(), 100.into(),
        ],
        "C" => vec![1.into(), 1.into(), 0.into()],
    };
    let (document, page_id) = generated_annotation_document(vec![square, note, highlight]);
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("generated vector annotations lower");
    let bytes = content.encode().expect("encode generated annotation page");
    let decoded = PageContent::decode(&bytes).expect("decode generated annotation page");
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore generated annotation page");
    assert_eq!(
        vm.run().expect("run generated annotations"),
        RunOutcome::Completed
    );
    let names = command_names(&vm);
    assert!(names.contains(&"fill"), "{names:?}");
    assert!(names.contains(&"fill_stroke"), "{names:?}");
    assert!(names.contains(&"eofill_stroke"), "{names:?}");
    assert!(!commands_named(&vm, "fill_stroke").is_empty(), "{names:?}");
    assert!(
        !commands_named(&vm, "eofill_stroke").is_empty(),
        "{names:?}"
    );
}

#[test]
fn annotation_generated_free_text_uses_type3_font() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let charproc_id = document.add_object(Stream::new(
        dictionary! {},
        b"1000 0 d0 0 0 1000 1000 re f".to_vec(),
    ));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "FontMatrix" => vec![
            Object::Real(0.001),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(0.001),
            Object::Real(0.0),
            Object::Real(0.0),
        ],
        "CharProcs" => dictionary! {
            "A" => Object::Reference(charproc_id),
        },
        "Encoding" => dictionary! {
            "Differences" => vec![Object::Integer(65), Object::Name("A".as_bytes().to_vec().into())],
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![1000.into()],
    });
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "Contents" => Object::string_literal("A"),
        "DA" => Object::string_literal("/F3 12 Tf 0 g"),
        "F" => 4,
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
        "AcroForm" => dictionary! {
            "DR" => dictionary! {
                "Font" => dictionary! {
                    "F3" => Object::Reference(font_id),
                },
            },
        },
    });
    document.trailer.set("Root", catalog_id);
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    assert!(!commands_named(&vm, "fill").is_empty(), "{names:?}");
    assert!(!commands_named(&vm, "concat").is_empty(), "{names:?}");
}

fn annotation_group_document(group: Dictionary) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! { "CS1" => "DeviceGray" },
            },
            "Group" => group,
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let annot_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Square",
        "Rect" => vec![10.into(), 20.into(), 110.into(), 120.into()],
        "F" => 4,
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
    });
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {},
        "Annots" => vec![Object::Reference(annot_id)],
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
fn annotation_appearance_group_emits_begin_and_end_group() {
    let (document, page_id) = annotation_group_document(dictionary! {
        "S" => "Transparency",
        "I" => true,
        "CS" => "DeviceGray",
    });
    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    let begin = names
        .iter()
        .position(|name| *name == "begin_group")
        .expect("begin_group command");
    let fill = names
        .iter()
        .position(|name| *name == "fill")
        .expect("fill command");
    let end = names
        .iter()
        .position(|name| *name == "end_group")
        .expect("end_group command");
    assert!(begin < fill && fill < end, "{names:?}");
    let begin_command = &commands_named(&vm, "begin_group")[0];
    assert_eq!(begin_command.args[0], 3.0);
    let names_after_begin: Vec<&str> = names[begin + 1..fill].to_vec();
    assert!(names_after_begin.contains(&"clear_soft_mask"), "{names:?}");
    assert!(names_after_begin.contains(&"set_fill_color"), "{names:?}");
}

#[test]
fn annotation_group_resolves_named_color_space_from_appearance_resources() {
    let (document, page_id) = annotation_group_document(dictionary! {
        "S" => "Transparency",
        "I" => true,
        "CS" => "CS1",
    });
    let (_content, vm) = run_page(&document, page_id);
    let begin = &commands_named(&vm, "begin_group")[0];
    assert_eq!(begin.args[0], 3.0, "isolated gray group flags");
}

#[test]
fn annotation_appearance_knockout_and_cmyk_groups_emit_group_flags() {
    for (group, flags) in [
        (
            dictionary! {
                "S" => "Transparency",
                "I" => true,
                "K" => true,
            },
            9.0,
        ),
        (
            dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
            17.0,
        ),
    ] {
        let (document, page_id) = annotation_group_document(group);
        let (_content, vm) = run_page(&document, page_id);
        let begin = &commands_named(&vm, "begin_group")[0];
        assert_eq!(begin.args[0], flags);
    }
}

fn lowered_type3_source(document: &Document, page_id: ObjectId) -> String {
    let (resources, _, _) = crate::ps_vm::pdf_resources::build_page_resources(document, page_id);
    let content = document.get_page_content(page_id);
    super::super::lower_full(&content, &resources, 1, None)
        .expect("lower type3 page source")
        .source
}

fn type3_frame_definition_count(source: &str) -> usize {
    source
        .lines()
        .filter(|line| line.starts_with("__torcular_pdf_forms /f") && line.contains(" { "))
        .count()
}

fn type3_frame_call_count(source: &str) -> usize {
    source
        .lines()
        .filter(|line| line.starts_with("__torcular_pdf_forms /f") && line.contains(" get exec"))
        .count()
}

#[test]
fn type3_charproc_frames_reuse_across_glyphs_positions_and_sizes() {
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf 1 0 0 1 5 7 Tm (AA) Tj ET BT /F3 20 Tf 1 0 0 1 50 60 Tm (A) Tj ET",
        &[("A", b"1 0 0 rg 0 0 10 10 re f")],
        None,
    );
    let source = lowered_type3_source(&document, page_id);
    assert_eq!(type3_frame_definition_count(&source), 1, "{source}");
    assert_eq!(type3_frame_call_count(&source), 3, "{source}");
    let (_content, vm) = run_page(&document, page_id);
    let concats = commands_named(&vm, "concat");
    assert_eq!(concats.len(), 3);
    assert_eq!(concats[0].args[..6], [1.0, 0.0, 0.0, 1.0, 5.0, 7.0]);
    assert_eq!(concats[1].args[..6], [1.0, 0.0, 0.0, 1.0, 15.0, 7.0]);
    assert_eq!(concats[2].args[..6], [2.0, 0.0, 0.0, 2.0, 50.0, 60.0]);
    assert_eq!(commands_named(&vm, "fill").len(), 3);
    assert_eq!(commands_named(&vm, "save_state").len(), 3);
    assert_eq!(commands_named(&vm, "restore_state").len(), 3);
}

#[test]
fn type3_charproc_frames_are_not_shared_across_font_resources() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut font_ids = Vec::new();
    for palette in [vec![255u8, 0, 0, 0, 0, 255], vec![0u8, 0, 255, 0, 255, 0]] {
        let charproc_id = document.add_object(Stream::new(
            dictionary! {},
            b"/CS cs 1 sc 0 0 10 10 re f".to_vec(),
        ));
        let mut charprocs = Dictionary::new();
        charprocs.set("A", Object::Reference(charproc_id));
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type3",
            "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "FontMatrix" => vec![
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(0.1),
                Object::Real(0.0),
                Object::Real(0.0),
            ],
            "CharProcs" => Object::Dictionary(charprocs),
            "Encoding" => dictionary! {
                "Differences" => Object::Array(vec![
                    Object::Integer(65),
                    Object::Name(b"A".to_vec().into()),
                ]),
            },
            "FirstChar" => 65,
            "LastChar" => 65,
            "Widths" => Object::Array(vec![Object::Real(10.0)]),
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! {
                    "CS" => Object::Array(vec![
                        Object::Name("Indexed".into()),
                        Object::Name("DeviceRGB".into()),
                        Object::Integer(1),
                        Object::string_literal(palette),
                    ]),
                },
            },
        });
        font_ids.push(font_id);
    }
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf (A) Tj ET BT /F2 10 Tf (A) Tj ET".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Font" => dictionary! {
                "F1" => Object::Reference(font_ids[0]),
                "F2" => Object::Reference(font_ids[1]),
            },
        },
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

    let source = lowered_type3_source(&document, page_id);
    assert_eq!(type3_frame_definition_count(&source), 2, "{source}");
    assert_eq!(type3_frame_call_count(&source), 2, "{source}");
    let (_content, vm) = run_page(&document, page_id);
    let colours: Vec<[f32; 4]> = commands_named(&vm, "set_fill_color")
        .iter()
        .map(|command| {
            [
                command.args[0],
                command.args[1],
                command.args[2],
                command.args[3],
            ]
        })
        .collect();
    assert!(
        colours.contains(&[COLOR_SPACE_RGB, 0.0, 0.0, 1.0]),
        "{colours:?}"
    );
    assert!(
        colours.contains(&[COLOR_SPACE_RGB, 0.0, 1.0, 0.0]),
        "{colours:?}"
    );
}

#[test]
fn type3_charproc_with_pattern_splits_frames_by_glyph_ctm() {
    let pattern = Object::Stream(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
            "Matrix" => vec![
                Object::Real(2.0),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(2.0),
                Object::Real(5.0),
                Object::Real(6.0),
            ],
        },
        b"0 0 1 rg 0 0 10 10 re f".to_vec(),
    ));
    let (document, page_id) = type3_document(
        b"BT /F3 10 Tf 1 0 0 1 10 20 Tm (A) Tj ET BT /F3 10 Tf 1 0 0 1 30 40 Tm (A) Tj ET",
        &[("A", b"/Pattern cs /P1 scn 0 0 10 10 re f")],
        Some(dictionary! {
            "Pattern" => dictionary! { "P1" => pattern },
        }),
    );
    let source = lowered_type3_source(&document, page_id);
    assert_eq!(type3_frame_definition_count(&source), 2, "{source}");
    assert_eq!(type3_frame_call_count(&source), 2, "{source}");
    let (_content, vm) = run_page(&document, page_id);
    let selections: Vec<&HostCommand> = commands_named(&vm, "set_fill_pattern");
    assert_eq!(selections.len(), 2);
    assert_eq!(selections[0].args[1..7], [2.0, 0.0, 0.0, 2.0, 15.0, 26.0]);
    assert_eq!(selections[1].args[1..7], [2.0, 0.0, 0.0, 2.0, 35.0, 46.0]);
}
