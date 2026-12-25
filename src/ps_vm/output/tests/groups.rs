use super::*;
use torcular_syntax::lopdf::{dictionary, Dictionary, Stream};
use torcular_syntax::{Document, Object, ObjectId};

fn group_pdf(
    content: Vec<u8>,
    resources: Dictionary,
    form: Option<Dictionary>,
    form_content: Vec<u8>,
    page_group: Option<Dictionary>,
) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut resources = resources;
    if let Some(mut form) = form {
        form.set("Type", "XObject");
        form.set("Subtype", "Form");
        let form_id = document.add_object(Stream::new(form, form_content));
        let mut xobjects = resources
            .get_opt(b"XObject")
            .and_then(|object| object.as_dict().ok())
            .cloned()
            .unwrap_or_default();
        xobjects.set("Fm1", Object::Reference(form_id));
        resources.set("XObject", Object::Dictionary(xobjects));
    }
    let content_id = document.add_object(Stream::new(dictionary! {}, content));
    let mut page = dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => resources,
    };
    if let Some(group) = page_group {
        page.set("Group", group);
    }
    let page_id = document.add_object(page);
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

fn render_pixels(list: &DisplayList) -> Vec<u8> {
    let viewport = torcular_render::Viewport {
        x: 0.0,
        y: 0.0,
        width: 100.0,
        height: 100.0,
        scale: 1.0,
        rotate: 0,
    };
    torcular_render::render(list, &viewport)
        .expect("renders")
        .data()
        .to_vec()
}

fn find_group(ops: &[DrawOp]) -> Option<&DrawOp> {
    for op in ops {
        match op {
            DrawOp::Group { .. } => return Some(op),
            DrawOp::Clip { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                if let Some(group) = find_group(ops) {
                    return Some(group);
                }
            }
            DrawOp::CmykGroup { cmy, k, .. } => {
                if let Some(group) = find_group(cmy).or_else(|| find_group(k)) {
                    return Some(group);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_cmyk_group(ops: &[DrawOp]) -> Option<&DrawOp> {
    for op in ops {
        match op {
            DrawOp::CmykGroup { .. } => return Some(op),
            DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } | DrawOp::SoftMask { ops, .. } => {
                if let Some(group) = find_cmyk_group(ops) {
                    return Some(group);
                }
            }
            _ => {}
        }
    }
    None
}

fn knockout_form(isolated: bool, knockout: bool) -> (Document, ObjectId) {
    let mut group = dictionary! { "S" => "Transparency" };
    if isolated {
        group.set("I", true);
    }
    if knockout {
        group.set("K", true);
    }
    group_pdf(
        b"0 0 1 rg 0 0 100 100 re f q /Fm1 Do Q".to_vec(),
        dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => dictionary! { "Type" => "ExtGState", "ca" => 0.5 },
            },
        },
        Some(dictionary! {
            "BBox" => vec![0.into(), 0.0.into(), 100.into(), 100.0.into()],
            "Group" => group,
            "Resources" => dictionary! {
                "ExtGState" => dictionary! {
                    "GS1" => dictionary! { "Type" => "ExtGState", "ca" => 0.5 },
                },
            },
        }),
        b"q /GS1 gs 1 0 0 rg 0 0 60 100 re f 0 1 0 rg 30 0 60 100 re f Q".to_vec(),
        None,
    )
}

#[test]
fn knockout_form_over_backdrop_matches_legacy_and_differs_from_normal() {
    let (document, page_id) = knockout_form(false, true);
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    let vm_pixel = render_pixels(&vm_list);
    let legacy_pixel = render_pixels(&legacy_list);
    assert_eq!(vm_pixel, legacy_pixel);
    let Some(DrawOp::Group {
        isolated, knockout, ..
    }) = find_group(&vm_list.ops)
    else {
        panic!("expected a knockout group: {:?}", vm_list.ops);
    };
    assert!(!*isolated);
    assert!(*knockout);
    let offset = (50 * 100 + 45) * 4;
    let knockout_pixel = &vm_pixel[offset..offset + 4];

    let (normal_document, normal_page) = knockout_form(false, false);
    let (normal_vm, normal_legacy) = display_lists_for_pdf(&normal_document, normal_page);
    assert_eq!(render_pixels(&normal_vm), render_pixels(&normal_legacy));
    let normal_pixel = &render_pixels(&normal_vm)[offset..offset + 4];
    assert_ne!(knockout_pixel, normal_pixel);
}

#[test]
fn isolated_knockout_form_matches_legacy() {
    let (document, page_id) = knockout_form(true, true);
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
    let Some(DrawOp::Group {
        isolated, knockout, ..
    }) = find_group(&vm_list.ops)
    else {
        panic!("expected an isolated knockout group: {:?}", vm_list.ops);
    };
    assert!(*isolated);
    assert!(*knockout);

    let (normal_document, normal_page) = knockout_form(true, false);
    let (normal_vm, _) = display_lists_for_pdf(&normal_document, normal_page);
    assert_eq!(render_pixels(&vm_list), render_pixels(&normal_vm));
}

#[test]
fn page_knockout_gray_group_matches_legacy_pixels() {
    let (document, page_id) = group_pdf(
        b"0 0 1 rg 0 0 100 100 re f".to_vec(),
        dictionary! {},
        None,
        Vec::new(),
        Some(dictionary! {
            "S" => "Transparency",
            "CS" => "DeviceGray",
            "K" => true,
        }),
    );
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
    let Some(DrawOp::Group {
        isolated,
        knockout,
        gray,
        ..
    }) = find_group(&vm_list.ops)
    else {
        panic!("expected a page group: {:?}", vm_list.ops);
    };
    assert!(*isolated && *gray && *knockout);
}

fn cmyk_form_pdf() -> (Document, ObjectId) {
    group_pdf(
        b"q /Fm1 Do Q".to_vec(),
        dictionary! {},
        Some(dictionary! {
            "BBox" => vec![0.into(), 0.0.into(), 100.into(), 100.0.into()],
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        }),
        b"0 1 0 0 k 0 0 100 100 re f 0 0 0 1 k 0 0 50 50 re f".to_vec(),
        None,
    )
}

fn path_fills(ops: &[DrawOp]) -> Vec<[f32; 4]> {
    let mut fills = Vec::new();
    for op in ops {
        match op {
            DrawOp::Path {
                fill: Some(fill), ..
            } => fills.push(*fill),
            DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                fills.extend(path_fills(ops));
            }
            _ => {}
        }
    }
    fills
}

#[test]
fn cmyk_form_group_records_two_ink_passes_and_matches_legacy() {
    let (document, page_id) = cmyk_form_pdf();
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    let Some(DrawOp::CmykGroup { cmy, k, .. }) = find_cmyk_group(&vm_list.ops) else {
        panic!("expected a CMYK group: {:?}", vm_list.ops);
    };
    assert_eq!(cmy.len(), 2);
    assert_eq!(k.len(), 2);
    assert_eq!(path_fills(cmy)[0], [1.0, 0.0, 1.0, 1.0]);
    assert_eq!(path_fills(cmy)[1], [1.0, 1.0, 1.0, 1.0]);
    assert_eq!(path_fills(k)[0], [1.0, 1.0, 1.0, 1.0]);
    assert_eq!(path_fills(k)[1], [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
}

#[test]
fn cmyk_page_group_records_two_ink_passes_and_matches_legacy() {
    let (document, page_id) = group_pdf(
        b"0 1 0 0 k 0 0 100 100 re f 0 0 0 1 k 0 0 50 50 re f".to_vec(),
        dictionary! {},
        None,
        Vec::new(),
        Some(dictionary! {
            "S" => "Transparency",
            "CS" => "DeviceCMYK",
        }),
    );
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    let Some(DrawOp::CmykGroup { cmy, k, .. }) = find_cmyk_group(&vm_list.ops) else {
        panic!("expected a CMYK page group: {:?}", vm_list.ops);
    };
    assert_eq!(cmy.len(), 2);
    assert_eq!(k.len(), 2);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
}

#[test]
fn cmyk_group_with_non_cmyk_mark_rejects_clearly() {
    let (document, page_id) = group_pdf(
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
        dictionary! {},
        None,
        Vec::new(),
        Some(dictionary! {
            "S" => "Transparency",
            "CS" => "DeviceCMYK",
        }),
    );
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("page content");
    let error = display_list_from_page_content(&content).expect_err("non-CMYK mark");
    assert!(error.contains("not DeviceCMYK"), "{error}");
}

#[test]
fn cmyk_page_group_supports_device_cmyk_image() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "DeviceCMYK",
            "BitsPerComponent" => 8,
        },
        vec![0, 255, 0, 0],
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
        },
        "Group" => dictionary! { "S" => "Transparency", "CS" => "DeviceCMYK" },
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
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    let Some(DrawOp::CmykGroup { cmy, k, .. }) = find_cmyk_group(&vm_list.ops) else {
        panic!("expected a CMYK page group: {:?}", vm_list.ops);
    };
    let inks = |ops: &[DrawOp]| -> Vec<Option<torcular_display::InkPass>> {
        ops.iter()
            .filter_map(|op| match op {
                DrawOp::Image { ink, .. } => Some(*ink),
                DrawOp::Clip { ops, .. } => ops.iter().find_map(|op| match op {
                    DrawOp::Image { ink, .. } => Some(*ink),
                    _ => None,
                }),
                _ => None,
            })
            .collect()
    };
    assert_eq!(inks(cmy), vec![Some(torcular_display::InkPass::Cmy)]);
    assert_eq!(inks(k), vec![Some(torcular_display::InkPass::K)]);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
}

#[test]
fn cmyk_group_with_shading_rejects_clearly() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceCMYK",
        "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
        "Function" => dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()],
            "N" => 1,
        },
        "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 1 0 0 k 0 0 50 50 re f /Sh1 sh".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
        },
        "Group" => dictionary! { "S" => "Transparency", "CS" => "DeviceCMYK" },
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
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("page content");
    let error = display_list_from_page_content(&content).expect_err("CMYK shading");
    assert!(error.contains("shading"), "{error}");
}
