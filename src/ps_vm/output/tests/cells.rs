use super::*;
use torcular_syntax::lopdf::{dictionary, Object, Stream};
use torcular_syntax::Document;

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

fn cell_ops(list: &DisplayList) -> Vec<&DrawOp> {
    fn find_pattern(ops: &[DrawOp]) -> Option<&TilingPatternData> {
        for op in ops {
            match op {
                DrawOp::TilingPattern { pattern, .. } => return Some(pattern),
                DrawOp::Clip { ops, .. }
                | DrawOp::Group { ops, .. }
                | DrawOp::SoftMask { ops, .. } => {
                    if let Some(pattern) = find_pattern(ops) {
                        return Some(pattern);
                    }
                }
                _ => {}
            }
        }
        None
    }
    let mut out = Vec::new();
    for op in &list.ops {
        match op {
            DrawOp::TilingPattern { pattern, .. } => {
                fn collect<'a>(ops: &'a [DrawOp], out: &mut Vec<&'a DrawOp>) {
                    for op in ops {
                        out.push(op);
                        match op {
                            DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                                collect(ops, out)
                            }
                            _ => {}
                        }
                    }
                }
                collect(&pattern.cell.ops, &mut out);
            }
            DrawOp::Clip { ops, .. } => {
                if let Some(pattern) = find_pattern(ops) {
                    fn collect<'a>(ops: &'a [DrawOp], out: &mut Vec<&'a DrawOp>) {
                        for op in ops {
                            out.push(op);
                            match op {
                                DrawOp::Clip { ops, .. } | DrawOp::Group { ops, .. } => {
                                    collect(ops, out)
                                }
                                _ => {}
                            }
                        }
                    }
                    collect(&pattern.cell.ops, &mut out);
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn tiling_pattern_cell_supports_clipped_nested_group() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![2.into(), 2.into(), 18.into(), 18.into()],
            "Group" => dictionary! { "S" => "Transparency", "I" => true },
        },
        b"1 0 0 rg 0 0 20 20 re f".to_vec(),
    ));
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 20.into(), 20.into()],
            "XStep" => 20,
            "YStep" => 20,
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
            },
        },
        b"/Fm1 Do".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 40 40 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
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
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(
        format!("{vm_list:?}"),
        format!("{legacy_list:?}"),
        "nested group cell differs"
    );
    let ops = cell_ops(&vm_list);
    assert!(ops.iter().any(|op| matches!(op, DrawOp::Group { .. })));
    assert!(ops.iter().any(|op| matches!(op, DrawOp::Clip { .. })));
}

#[test]
fn tiling_pattern_cell_supports_image_shading_and_nested_pattern() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        vec![255, 0, 0],
    ));
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.into(), 0.into(), 20.into(), 0.into()],
        "Function" => dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1,
        },
        "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
    });
    let inner_pattern_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
        },
        b"0 0 1 rg 0 0 5 5 re f".to_vec(),
    ));
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern",
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 20.into(), 20.into()],
            "XStep" => 20,
            "YStep" => 20,
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
                "Shading" => dictionary! { "Sh1" => Object::Reference(shading_id) },
                "Pattern" => dictionary! { "Pin" => Object::Reference(inner_pattern_id) },
            },
        },
        b"q 5 0 0 5 0 0 cm /Im1 Do Q /Sh1 sh /Pattern cs /Pin scn 5 5 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 40 40 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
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
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(render_pixels(&vm_list), render_pixels(&legacy_list));
    let ops = cell_ops(&vm_list);
    assert!(ops.iter().any(|op| matches!(op, DrawOp::Image { .. })));
    assert!(ops.iter().any(|op| matches!(op, DrawOp::Shading { .. })));
    assert!(ops
        .iter()
        .any(|op| matches!(op, DrawOp::TilingPattern { .. })));
}

#[test]
fn soft_mask_cell_supports_nested_group_and_image() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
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
    let nested_form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! { "S" => "Transparency", "I" => true },
        },
        b"0.5 g 0 0 10 10 re f".to_vec(),
    ));
    let mask_form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! { "S" => "Transparency", "I" => true },
            "Resources" => dictionary! {
                "XObject" => dictionary! {
                    "Im1" => Object::Reference(image_id),
                    "Fm1" => Object::Reference(nested_form_id),
                },
            },
        },
        b"q 5 0 0 5 0 0 cm /Im1 Do Q /Fm1 Do".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/GS1 gs 0 0 20 20 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => dictionary! {
                    "SMask" => dictionary! {
                        "S" => "Alpha",
                        "G" => Object::Reference(mask_form_id),
                    },
                },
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
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(
        format!("{vm_list:?}"),
        format!("{legacy_list:?}"),
        "soft mask cell differs"
    );
    let DrawOp::SoftMask { mask, .. } = &vm_list.ops[0] else {
        panic!("expected soft mask: {:?}", vm_list.ops);
    };
    let mut found_image = false;
    let mut found_group = false;
    fn scan(ops: &[DrawOp], image: &mut bool, group: &mut bool) {
        for op in ops {
            match op {
                DrawOp::Image { .. } => *image = true,
                DrawOp::Group { ops, .. } => {
                    *group = true;
                    scan(ops, image, group);
                }
                DrawOp::Clip { ops, .. } | DrawOp::SoftMask { ops, .. } => scan(ops, image, group),
                _ => {}
            }
        }
    }
    scan(&mask.ops, &mut found_image, &mut found_group);
    assert!(found_image, "{:?}", mask.ops);
    assert!(found_group, "{:?}", mask.ops);
}

#[test]
fn tiling_pattern_cell_supports_cmyk_group() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
        },
        b"0 1 0 0 k 0 0 10 10 re f".to_vec(),
    ));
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
                "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
            },
        },
        b"/Fm1 Do".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 20 20 re f".to_vec(),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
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
    let (vm_list, legacy_list) = display_lists_for_pdf(&document, page_id);
    assert_eq!(
        format!("{vm_list:?}"),
        format!("{legacy_list:?}"),
        "CMYK group cell differs"
    );
    let ops = cell_ops(&vm_list);
    assert!(ops.iter().any(|op| matches!(op, DrawOp::CmykGroup { .. })));
}
