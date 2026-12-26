use super::*;
use crate::ps_vm::{
    display_list_from_page_content, layout_page_from_page_content, ContextRegisters, PageContent,
    RunOutcome, Vm, VmMode,
};
use torcular_display::DrawOp;
use torcular_layout::PageBox;
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

fn page_document(content: Vec<u8>, resources: Dictionary) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, content));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => Object::Dictionary(resources),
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

fn run_vm_page(document: &Document, page_id: ObjectId) -> PageContent {
    let content = pdf_page_content(
        document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower form page");
    let bytes = content.encode().expect("encode form page");
    let decoded = PageContent::decode(&bytes).expect("decode form page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore form page");
    assert_eq!(vm.run().expect("run form page"), RunOutcome::Completed);
    decoded
}

fn legacy_page(
    document: &Document,
    page_id: ObjectId,
) -> (torcular_layout::LayoutPage, torcular_display::DisplayList) {
    let mut legacy = crate::Interpreter::for_page_with_search(
        document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(document, page_id).expect("legacy page");
    legacy.finish_page()
}

fn assert_layouts_close(
    vm_page: &torcular_layout::LayoutPage,
    legacy_page: &torcular_layout::LayoutPage,
) {
    assert_eq!(
        vm_page.glyphs.len(),
        legacy_page.glyphs.len(),
        "glyph count differs"
    );
    assert!(!vm_page.glyphs.is_empty(), "expected form text glyphs");
    for index in 0..vm_page.glyphs.len() {
        let vm_glyph = vm_page.glyph(index).expect("vm glyph");
        let legacy_glyph = legacy_page.glyph(index).expect("legacy glyph");
        assert_eq!(
            vm_glyph.glyph.text.as_char(),
            legacy_glyph.glyph.text.as_char(),
            "glyph {index} text"
        );
        let close = |left: i64, right: i64| (left - right).abs() <= 2;
        assert!(
            close(vm_glyph.origin.x, legacy_glyph.origin.x)
                && close(vm_glyph.origin.y, legacy_glyph.origin.y),
            "glyph {index} origin: {:?} vs {:?}",
            vm_glyph.origin,
            legacy_glyph.origin
        );
        assert!(
            close(vm_glyph.glyph.advance[0], legacy_glyph.glyph.advance[0])
                && close(vm_glyph.glyph.advance[1], legacy_glyph.glyph.advance[1]),
            "glyph {index} advance: {:?} vs {:?}",
            vm_glyph.glyph.advance,
            legacy_glyph.glyph.advance
        );
        let vm_style = &vm_page.styles[vm_glyph.glyph.style as usize];
        let legacy_style = &legacy_page.styles[legacy_glyph.glyph.style as usize];
        assert!(
            vm_style
                .trm
                .iter()
                .zip(legacy_style.trm.iter())
                .all(|(left, right)| close(*left, *right)),
            "glyph {index} trm: {:?} vs {:?}",
            vm_style.trm,
            legacy_style.trm
        );
        assert!(
            close(vm_style.font_size, legacy_style.font_size),
            "glyph {index} size"
        );
    }
}

fn count_draw_ops<F>(ops: &[DrawOp], predicate: &F) -> usize
where
    F: Fn(&DrawOp) -> bool,
{
    ops.iter()
        .map(|op| {
            let own = usize::from(predicate(op));
            let children = match op {
                DrawOp::Clip { ops, .. }
                | DrawOp::Group { ops, .. }
                | DrawOp::SoftMask { ops, .. }
                | DrawOp::StencilMask { ops, .. } => count_draw_ops(ops, predicate),
                DrawOp::CmykGroup { cmy, k, .. } => {
                    count_draw_ops(cmy, predicate) + count_draw_ops(k, predicate)
                }
                _ => 0,
            };
            own + children
        })
        .sum()
}

fn count_images(ops: &[DrawOp]) -> usize {
    count_draw_ops(ops, &|op| matches!(op, DrawOp::Image { .. }))
}

#[test]
fn transformed_form_xobject_matches_legacy_layout_and_display_list() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 20.into(), 10.into()],
            "Matrix" => vec![
                2.into(),
                0.into(),
                0.into(),
                1.5.into(),
                3.into(),
                4.into()
            ],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => Object::Reference(font_id) },
            },
        },
        b"0.25 0.5 0.75 rg 0 0 10 10 re f BT /F1 12 Tf 1 0 0 1 2 3 Tm (Hi) Tj ET".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 1 0 0 1 10 20 cm /Fm1 Do Q 0 0 5 5 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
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

    let content = run_vm_page(&document, page_id);
    let vm_layout = layout_page_from_page_content(&content).expect("vm form layout");
    let vm_list = display_list_from_page_content(&content).expect("vm form display list");
    let (legacy_layout, legacy_list) = legacy_page(&document, page_id);
    assert_layouts_close(&vm_layout, &legacy_layout);
    assert_eq!(vm_list.ops.len(), 2);
    assert_eq!(vm_list.ops.len(), legacy_list.ops.len());
    match (&vm_list.ops[0], &legacy_list.ops[0]) {
        (
            DrawOp::Clip {
                bbox: vm_bbox,
                ops: vm_children,
                ..
            },
            DrawOp::Clip {
                bbox: legacy_bbox,
                ops: legacy_children,
                ..
            },
        ) => {
            assert_eq!(vm_bbox, legacy_bbox);
            assert_eq!(vm_children.len(), legacy_children.len());
            assert_eq!(
                format!("{:?}", vm_children[0]),
                format!("{:?}", legacy_children[0]),
                "form path differs"
            );
        }
        other => panic!("expected form clip op, got {other:?}"),
    }
    assert_eq!(
        format!("{:?}", vm_list.ops[1]),
        format!("{:?}", legacy_list.ops[1]),
        "page path after form differs"
    );
}

#[test]
fn nested_forms_with_own_resources_fonts_and_images_match_legacy() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let page_font = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let outer_font = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Courier",
    });
    let inner_font = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Times-Roman",
    });
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8,
        },
        vec![128],
    ));
    let inner_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Matrix" => vec![
                1.5.into(),
                0.into(),
                0.into(),
                1.5.into(),
                2.into(),
                3.into()
            ],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => Object::Reference(inner_font) },
            },
        },
        b"BT /F1 8 Tf 1 0 0 1 1 1 Tm (B) Tj ET 0 0 4 4 re f".to_vec(),
    ));
    let outer_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 50.into(), 20.into()],
            "Matrix" => vec![
                1.into(),
                0.into(),
                0.into(),
                1.into(),
                5.into(),
                6.into()
            ],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => Object::Reference(outer_font) },
                "XObject" => dictionary! {
                    "Inner" => Object::Reference(inner_id),
                    "Im1" => Object::Reference(image_id),
                },
            },
        },
        b"BT /F1 10 Tf 0 0 Td (A) Tj ET /Inner Do q 10 0 0 10 20 4 cm /Im1 Do Q".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf 0 100 Td (P) Tj ET /Outer Do".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(page_font) },
            "XObject" => dictionary! { "Outer" => Object::Reference(outer_id) },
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

    let content = run_vm_page(&document, page_id);
    let vm_layout = layout_page_from_page_content(&content).expect("vm nested form layout");
    let vm_list = display_list_from_page_content(&content).expect("vm nested display list");
    let (legacy_layout, legacy_list) = legacy_page(&document, page_id);
    assert_layouts_close(&vm_layout, &legacy_layout);
    assert_eq!(vm_layout.glyphs.len(), 3);
    let vm_images = count_images(&vm_list.ops);
    let legacy_images = count_images(&legacy_list.ops);
    assert_eq!(vm_images, 1);
    assert_eq!(legacy_images, 1);
    assert_eq!(vm_list.ops.len(), legacy_list.ops.len());
}

#[test]
fn repeated_form_invocations_keep_call_site_ctms() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 1.into(), 1.into()],
            "Matrix" => vec![
                2.into(),
                0.into(),
                0.into(),
                2.into(),
                0.into(),
                0.into()
            ],
        },
        b"0 0 1 1 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"1 0 0 1 10 0 cm /Fm1 Do 1 0 0 1 0 20 cm /Fm1 Do".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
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

    let content = run_vm_page(&document, page_id);
    let vm_list = display_list_from_page_content(&content).expect("vm repeated form list");
    let (_, legacy_list) = legacy_page(&document, page_id);
    assert_eq!(
        format!("{:?}", vm_list.ops),
        format!("{:?}", legacy_list.ops),
        "repeated form invocations differ"
    );
}

fn nested_chain_document(depth: usize) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut child: Option<ObjectId> = None;
    for index in (0..depth).rev() {
        let content = if child.is_some() {
            format!("/F{} Do", index + 1).into_bytes()
        } else {
            b"0 0 5 5 re f".to_vec()
        };
        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        };
        if let Some(child) = child {
            let mut xobjects = Dictionary::new();
            xobjects.set(
                format!("F{}", index + 1).into_bytes(),
                Object::Reference(child),
            );
            form_dict.set(
                "Resources",
                Object::Dictionary(dictionary! { "XObject" => xobjects }),
            );
        }
        let form_id = document.add_object(Stream::new(form_dict, content));
        child = Some(form_id);
    }
    let first = child.expect("non-empty chain");
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/F1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "F1" => Object::Reference(first) },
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
    (document, page_id)
}

#[test]
fn nested_forms_support_bounded_depth_and_reject_deeper_chains() {
    let max_depth = usize::from(crate::ps_vm::pdf_resources::MAX_FORM_FRAME_DEPTH);
    let (document, page_id) = nested_chain_document(max_depth);
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("forms at the supported depth should lower");
    let bytes = content.encode().expect("encode nested forms");
    let decoded = PageContent::decode(&bytes).expect("decode nested forms");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore nested forms");
    assert_eq!(vm.run().expect("run nested forms"), RunOutcome::Completed);
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("fill")));

    let (document, page_id) = nested_chain_document(max_depth + 1);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("forms past the supported depth must reject");
    assert!(
        error.contains("nesting is too deep") || error.contains("not resolved"),
        "{error}"
    );
}

#[test]
fn self_recursive_form_is_rejected() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.new_object_id();
    let form = Object::Stream(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Self" => Object::Reference(form_id) },
            },
        },
        b"/Self Do 0 0 10 10 re f".to_vec(),
    ));
    document.objects.insert(form_id, form);
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Self Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Self" => Object::Reference(form_id) },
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
    .expect_err("recursive form must reject");
    assert!(error.to_ascii_lowercase().contains("recursive"), "{error}");
}

#[test]
fn mutually_recursive_forms_are_rejected() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let a_id = document.new_object_id();
    let b_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "A" => Object::Reference(a_id) },
            },
        },
        b"/A Do".to_vec(),
    ));
    let a = Object::Stream(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "B" => Object::Reference(b_id) },
            },
        },
        b"/B Do".to_vec(),
    ));
    document.objects.insert(a_id, a);
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/A Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "A" => Object::Reference(a_id) },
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
    .expect_err("mutually recursive forms must reject");
    assert!(error.to_ascii_lowercase().contains("recursive"), "{error}");
}

#[test]
fn form_without_resources_inherits_caller_scope() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8,
        },
        vec![64],
    ));
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 30.into(), 30.into()],
        },
        b"BT /F1 10 Tf 1 0 0 1 2 4 Tm (C) Tj ET q 5 0 0 5 10 10 cm /Im1 Do Q".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
            "XObject" => dictionary! {
                "Fm1" => Object::Reference(form_id),
                "Im1" => Object::Reference(image_id),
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

    let content = run_vm_page(&document, page_id);
    let vm_layout = layout_page_from_page_content(&content).expect("vm inherited form layout");
    let vm_list = display_list_from_page_content(&content).expect("vm inherited display list");
    let (legacy_layout, legacy_list) = legacy_page(&document, page_id);
    assert_layouts_close(&vm_layout, &legacy_layout);
    assert_eq!(vm_layout.glyphs.len(), 1);
    assert_eq!(count_images(&vm_list.ops), count_images(&legacy_list.ops));
    assert_eq!(count_images(&vm_list.ops), 1);
}

fn frame_definition_count(source: &str) -> usize {
    source
        .lines()
        .filter(|line| line.starts_with("__torcular_pdf_forms /f") && line.contains(" { "))
        .count()
}

fn frame_call_count(source: &str, frame: &str) -> usize {
    source
        .lines()
        .filter(|line| line.starts_with("__torcular_pdf_forms /f") && line.contains(" get exec"))
        .filter(|line| line.contains(&format!("/{frame} ")))
        .count()
}

fn lowered_source(document: &Document, page_id: ObjectId) -> String {
    let (resources, _, _) = crate::ps_vm::pdf_resources::build_page_resources(document, page_id);
    let content = document.get_page_content(page_id);
    super::super::lower_full(&content, &resources, 1, None)
        .expect("lower page source")
        .source
}

fn run_vm_page_with_vm(document: &Document, page_id: ObjectId) -> (PageContent, Vm<()>) {
    let content = pdf_page_content(
        document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower form page");
    let bytes = content.encode().expect("encode form page");
    let decoded = PageContent::decode(&bytes).expect("decode form page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore form page");
    assert_eq!(vm.run().expect("run form page"), RunOutcome::Completed);
    (decoded, vm)
}

#[test]
fn repeated_form_calls_share_frame_across_call_site_ctms_and_pages() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 20.into(), 20.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 2.into(), 3.into()],
        },
        b"0 0 1 rg 0 0 10 10 re f".to_vec(),
    ));
    let content = b"q 1 0 0 1 10 0 cm /Fm1 Do Q q 1 0 0 1 0 20 cm /Fm1 Do Q".to_vec();
    let mut page_ids = Vec::new();
    for _ in 0..2 {
        let content_id = document.add_object(Stream::new(dictionary! {}, content.clone()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
            },
        });
        page_ids.push(page_id);
    }
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => page_ids.iter().map(|id| Object::Reference(*id)).collect::<Vec<_>>(),
            "Count" => page_ids.len() as i64,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);

    for page_id in &page_ids {
        let source = lowered_source(&document, *page_id);
        assert_eq!(frame_definition_count(&source), 1, "{source}");
        assert_eq!(frame_call_count(&source, "f1"), 2, "{source}");
        let content = run_vm_page(&document, *page_id);
        let vm_list = display_list_from_page_content(&content).expect("vm form display list");
        let (_, legacy_list) = legacy_page(&document, *page_id);
        assert_eq!(
            format!("{:?}", vm_list.ops),
            format!("{:?}", legacy_list.ops),
            "repeated form display list differs"
        );
    }
}

#[test]
fn form_with_ctm_dependent_pattern_gets_distinct_frames() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
            "Matrix" => vec![
                2.into(),
                0.into(),
                0.into(),
                2.into(),
                5.into(),
                6.into()
            ],
        },
        b"0 0 1 rg 0 0 10 10 re f".to_vec(),
    ));
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 20.into(), 30.into()],
            "Resources" => dictionary! {
                "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
            },
        },
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 1 0 0 1 10 0 cm /Fm1 Do Q q 1 0 0 1 0 50 cm /Fm1 Do Q".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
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

    let source = lowered_source(&document, page_id);
    assert_eq!(frame_definition_count(&source), 2, "{source}");
    assert_eq!(frame_call_count(&source, "f1"), 1, "{source}");
    assert_eq!(frame_call_count(&source, "f2"), 1, "{source}");
    let (_content, vm) = run_vm_page_with_vm(&document, page_id);
    let selections: Vec<&crate::ps_vm::HostCommand> = vm
        .host_commands()
        .iter()
        .filter(|command| command.opcode_name() == Some("set_fill_pattern"))
        .collect();
    assert_eq!(selections.len(), 2);
    assert_eq!(selections[0].args[1..7], [2.0, 0.0, 0.0, 2.0, 35.0, 36.0]);
    assert_eq!(selections[1].args[1..7], [2.0, 0.0, 0.0, 2.0, 25.0, 86.0]);
}

#[test]
fn same_content_forms_with_distinct_resources_do_not_share_frames() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content = b"/CS cs 1 sc 0 0 10 10 re f".to_vec();
    let first_resources = dictionary! {
        "ColorSpace" => dictionary! {
            "CS" => Object::Array(vec![
                Object::Name("Indexed".into()),
                Object::Name("DeviceRGB".into()),
                Object::Integer(1),
                Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
            ]),
        },
    };
    let second_resources = dictionary! {
        "ColorSpace" => dictionary! {
            "CS" => Object::Array(vec![
                Object::Name("Indexed".into()),
                Object::Name("DeviceRGB".into()),
                Object::Integer(1),
                Object::string_literal(vec![0, 0, 255, 0, 255, 0]),
            ]),
        },
    };
    let first_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => first_resources,
        },
        content.clone(),
    ));
    let second_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => second_resources,
        },
        content,
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/F1 Do /F2 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! {
                "F1" => Object::Reference(first_id),
                "F2" => Object::Reference(second_id),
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

    let source = lowered_source(&document, page_id);
    assert_eq!(frame_definition_count(&source), 2, "{source}");
    assert_eq!(frame_call_count(&source, "f1"), 1, "{source}");
    assert_eq!(frame_call_count(&source, "f2"), 1, "{source}");
    let (_content, vm) = run_vm_page_with_vm(&document, page_id);
    let colours: Vec<&crate::ps_vm::HostCommand> = vm
        .host_commands()
        .iter()
        .filter(|command| command.opcode_name() == Some("set_fill_color"))
        .collect();
    assert_eq!(colours.len(), 2);
    assert_eq!(
        colours[0].args[..4],
        [crate::ps_vm::COLOR_SPACE_RGB, 0.0, 0.0, 1.0]
    );
    assert_eq!(
        colours[1].args[..4],
        [crate::ps_vm::COLOR_SPACE_RGB, 0.0, 1.0, 0.0]
    );
}

#[test]
fn cached_form_frames_preserve_save_restore_state() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.0f32.into(), 0.0f32.into(), 10.0f32.into(), 10.0f32.into()],
        },
        b"q 0 0 1 rg 7 w 0 0 10 10 re f Q 0 0 1 rg 0 0 2 2 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 1 0 RG 1 0 0 rg /Fm1 Do 0 0 5 5 re f /Fm1 Do 0 0 6 6 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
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

    let source = lowered_source(&document, page_id);
    assert_eq!(frame_definition_count(&source), 1, "{source}");
    assert_eq!(frame_call_count(&source, "f1"), 2, "{source}");
    let content = run_vm_page(&document, page_id);
    let vm_list = display_list_from_page_content(&content).expect("cached form display list");
    let (_, legacy_list) = legacy_page(&document, page_id);
    assert_eq!(
        format!("{:?}", vm_list.ops),
        format!("{:?}", legacy_list.ops),
        "cached form save/restore differs"
    );
}

#[test]
fn frame_caches_are_bounded_and_evict_old_entries() {
    use super::super::frame_cache::{
        CachedPdfFrame, FrameContext, FrameDeps, FrameOwner, FORM_FRAME_CACHE_CAPACITY,
        TYPE3_FRAME_CACHE_CAPACITY,
    };
    use super::super::LowerState;

    let mut state = LowerState::default();
    let context = FrameContext {
        active_soft_mask: false,
        form_depth: 0,
        type3_depth: 0,
        pattern_depth: 0,
        soft_mask_depth: 0,
        inline_scope: false,
    };
    for index in 0..FORM_FRAME_CACHE_CAPACITY + 3 {
        let owner = FrameOwner::Form(index);
        let seed = state.capture_seed(crate::Matrix::IDENTITY);
        state.record_form_frame_cache(CachedPdfFrame {
            owner,
            context,
            deps: FrameDeps::default(),
            seed,
            frame_id: index as u32 + 1,
        });
    }
    assert_eq!(state.form_frame_cache.len(), FORM_FRAME_CACHE_CAPACITY);
    assert!(state
        .lookup_form_frame(FrameOwner::Form(0), context)
        .is_none());
    assert!(state
        .lookup_form_frame(FrameOwner::Form(FORM_FRAME_CACHE_CAPACITY + 2), context)
        .is_some());

    for index in 0..TYPE3_FRAME_CACHE_CAPACITY + 3 {
        let owner = FrameOwner::Type3 {
            font: 1,
            code: index as u32,
            scope: None,
        };
        let seed = state.capture_seed(crate::Matrix::IDENTITY);
        state.record_type3_frame_cache(CachedPdfFrame {
            owner,
            context,
            deps: FrameDeps::default(),
            seed,
            frame_id: index as u32 + 1,
        });
    }
    assert_eq!(state.type3_frame_cache.len(), TYPE3_FRAME_CACHE_CAPACITY);
    assert!(state
        .lookup_type3_frame(
            FrameOwner::Type3 {
                font: 1,
                code: 0,
                scope: None,
            },
            context
        )
        .is_none());
}
