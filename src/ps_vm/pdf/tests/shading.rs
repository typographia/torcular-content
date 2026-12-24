use super::*;
use crate::ps_vm::pdf_resources::resolve_color_space;
use crate::ps_vm::{HostCommand, RunOutcome, Vm, VmShadingKind};
use torcular_syntax::lopdf::{dictionary, Stream};

fn shading_page_document(
    content: Vec<u8>,
    resources: torcular_syntax::lopdf::Dictionary,
) -> (torcular_syntax::Document, ObjectId) {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, content));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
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

fn exponential_function(c1: [f32; 3]) -> Object {
    Object::Dictionary(dictionary! {
        "FunctionType" => 2,
        "Domain" => vec![0.0.into(), 1.0.into()],
        "C0" => vec![0.0.into(), 0.0.into(), 0.0.into()],
        "C1" => vec![c1[0].into(), c1[1].into(), c1[2].into()],
        "N" => 1,
    })
}

fn axial_shading_object(background: bool) -> Object {
    let mut dict = dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.0.into(), 0.0.into(), 100.0.into(), 0.0.into()],
        "Function" => exponential_function([1.0, 0.0, 0.0]),
        "Extend" => vec![Object::Boolean(true), Object::Boolean(false)],
        "BBox" => vec![0.0.into(), (-10).into(), 100.0.into(), 10.0.into()],
    };
    if background {
        dict.set("Background", vec![0.2.into(), 0.3.into(), 0.4.into()]);
    }
    Object::Dictionary(dict)
}

fn radial_shading_object() -> Object {
    Object::Dictionary(dictionary! {
        "ShadingType" => 3,
        "ColorSpace" => "DeviceGray",
        "Coords" => vec![
            10.0.into(),
            20.0.into(),
            5.0.into(),
            10.0.into(),
            20.0.into(),
            40.0.into(),
        ],
        "Function" => exponential_function([1.0, 1.0, 1.0]),
        "Extend" => vec![Object::Boolean(false), Object::Boolean(false)],
    })
}

fn shading_pattern_object(matrix: [f32; 6]) -> Object {
    Object::Dictionary(dictionary! {
        "PatternType" => 2,
        "Matrix" => vec![
            matrix[0].into(),
            matrix[1].into(),
            matrix[2].into(),
            matrix[3].into(),
            matrix[4].into(),
            matrix[5].into(),
        ],
        "Shading" => axial_shading_object(true),
    })
}

fn sampled_shading_object(domain: [f32; 4], matrix: [f32; 6], bbox: Option<[f32; 4]>) -> Object {
    let mut dict = dictionary! {
        "ShadingType" => 1,
        "ColorSpace" => "DeviceRGB",
        "Domain" => vec![
            domain[0].into(),
            domain[1].into(),
            domain[2].into(),
            domain[3].into(),
        ],
        "Matrix" => vec![
            matrix[0].into(),
            matrix[1].into(),
            matrix[2].into(),
            matrix[3].into(),
            matrix[4].into(),
            matrix[5].into(),
        ],
        "Function" => exponential_function([0.0, 0.0, 1.0]),
        "Background" => vec![0.2.into(), 0.3.into(), 0.4.into()],
    };
    if let Some(bbox) = bbox {
        dict.set(
            "BBox",
            vec![
                bbox[0].into(),
                bbox[1].into(),
                bbox[2].into(),
                bbox[3].into(),
            ],
        );
    }
    Object::Dictionary(dict)
}

fn mesh_shading_stream(background: bool) -> Object {
    let mut data = Vec::new();
    for vertex in [
        [0u8, 0, 0, 255, 0, 0],
        [0, 255, 0, 0, 255, 0],
        [0, 255, 255, 0, 0, 255],
    ] {
        data.extend_from_slice(&vertex);
    }
    let mut dict = dictionary! {
        "ShadingType" => 4,
        "ColorSpace" => "DeviceRGB",
        "BitsPerCoordinate" => 8,
        "BitsPerComponent" => 8,
        "BitsPerFlag" => 8,
        "Decode" => vec![
            0.into(),
            100.into(),
            0.into(),
            100.into(),
            0.into(),
            1.into(),
            0.into(),
            1.into(),
            0.into(),
            1.into(),
        ],
        "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
    };
    if background {
        dict.set("Background", vec![0.25.into(), 0.5.into(), 0.75.into()]);
    }
    Object::Stream(Stream::new(dict, data))
}

fn patch_mesh_shading_stream() -> Object {
    let mut data = vec![0u8];
    for (x, y) in [
        (0u8, 0u8),
        (0, 85),
        (0, 170),
        (0, 255),
        (85, 255),
        (170, 255),
        (255, 255),
        (255, 170),
        (255, 85),
        (255, 0),
        (170, 0),
        (85, 0),
    ] {
        data.push(x);
        data.push(y);
    }
    for (r, g, b) in [(255u8, 0u8, 0u8), (0, 255, 0), (0, 0, 255), (255, 255, 255)] {
        data.push(r);
        data.push(g);
        data.push(b);
    }
    Object::Stream(Stream::new(
        dictionary! {
            "ShadingType" => 6,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "Decode" => vec![
                0.into(),
                100.into(),
                0.into(),
                100.into(),
                0.into(),
                1.into(),
                0.into(),
                1.into(),
                0.into(),
                1.into(),
            ],
        },
        data,
    ))
}

fn shading_pattern_with(shading: Object, matrix: [f32; 6]) -> Object {
    Object::Dictionary(dictionary! {
        "PatternType" => 2,
        "Matrix" => vec![
            matrix[0].into(),
            matrix[1].into(),
            matrix[2].into(),
            matrix[3].into(),
            matrix[4].into(),
            matrix[5].into(),
        ],
        "Shading" => shading,
    })
}

#[test]
fn pdf_shading_resources_parse_axial_radial_patterns_and_reject_unsupported() {
    use crate::ps_vm::pdf_resources::{PdfPatternResource, PdfShadingResource};
    let mesh = Object::Dictionary(dictionary! { "ShadingType" => 4 });
    let sampled = Object::Dictionary(dictionary! { "ShadingType" => 1 });
    let tiling = Object::Dictionary(dictionary! {
        "PatternType" => 1,
        "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "XStep" => 10,
        "YStep" => 10,
        "PaintType" => 1,
    });
    let resources = dictionary! {
        "Shading" => dictionary! {
            "Axial" => axial_shading_object(true),
            "Radial" => radial_shading_object(),
            "Mesh" => mesh,
            "Sampled" => sampled,
        },
        "Pattern" => dictionary! {
            "P1" => tiling,
            "P2" => shading_pattern_object([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
        },
    };
    let (document, page_id) = shading_page_document(Vec::new(), resources);
    let (maps, _, _) = build_page_resources(&document, page_id);

    match maps
        .shadings
        .get(b"Axial".as_slice())
        .expect("axial resource")
    {
        PdfShadingResource::Supported(def) => {
            assert_eq!(def.id, 1);
            assert_eq!(def.shading.stops.len(), 2048);
            match &def.shading.kind {
                VmShadingKind::Axial { start, end } => {
                    assert_eq!(*start, [0.0, 0.0]);
                    assert_eq!(*end, [100.0, 0.0]);
                }
                other => panic!("expected axial, got {other:?}"),
            }
            assert_eq!(def.shading.extend, [true, false]);
            assert_eq!(def.shading.bbox, Some([0.0, -10.0, 100.0, 10.0]));
            let background = def.shading.background.expect("background");
            for (got, want) in background.iter().zip([0.2f32, 0.3, 0.4, 1.0]) {
                assert!((got - want).abs() < 1e-5, "{got} vs {want}");
            }
            assert_eq!(def.shading.stops[0].1, [0.0, 0.0, 0.0, 1.0]);
            assert_eq!(def.shading.stops[2047].1, [1.0, 0.0, 0.0, 1.0]);
        }
        other => panic!("expected supported axial shading, got {other:?}"),
    }
    match maps
        .shadings
        .get(b"Radial".as_slice())
        .expect("radial resource")
    {
        PdfShadingResource::Supported(def) => {
            assert_eq!(def.id, 2);
            assert_eq!(
                def.shading.kind,
                VmShadingKind::Radial {
                    start: [10.0, 20.0],
                    start_radius: 5.0,
                    end: [10.0, 20.0],
                    end_radius: 40.0,
                }
            );
            assert_eq!(def.shading.extend, [false, false]);
        }
        other => panic!("expected supported radial shading, got {other:?}"),
    }
    assert!(matches!(
        maps.shadings.get(b"Mesh".as_slice()),
        Some(PdfShadingResource::Unsupported(reason)) if reason.contains("mesh shading")
    ));
    assert!(matches!(
        maps.shadings.get(b"Sampled".as_slice()),
        Some(PdfShadingResource::Unsupported(reason)) if reason.contains("sampled shading")
    ));
    assert!(matches!(
        maps.patterns.get(b"P1".as_slice()),
        Some(PdfPatternResource::Unsupported(reason)) if reason.contains("tiling pattern")
    ));
    match maps.patterns.get(b"P2".as_slice()).expect("pattern P2") {
        PdfPatternResource::Shading(pattern) => {
            assert_eq!(pattern.matrix, [2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
            assert_eq!(pattern.shading.id, 3);
            assert!(matches!(
                pattern.shading.shading.kind,
                VmShadingKind::Axial { .. }
            ));
        }
        other => panic!("expected supported shading pattern, got {other:?}"),
    }
}

#[test]
fn pdf_shading_resources_parse_sampled_and_mesh_shadings() {
    use crate::ps_vm::pdf_resources::PdfShadingResource;
    use crate::ps_vm::SHADING_RASTER_MAX_PIXELS;
    let resources = dictionary! {
        "Shading" => dictionary! {
            "Sampled" => sampled_shading_object(
                [0.0, 1.0, 0.0, 1.0],
                [10.0, 0.0, 0.0, 10.0, 5.0, 6.0],
                Some([0.0, 0.0, 1.0, 1.0]),
            ),
            "SampledOwned" => sampled_shading_object(
                [0.0, 1000.0, 0.0, 1000.0],
                [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                None,
            ),
            "Mesh" => mesh_shading_stream(true),
            "Patch" => patch_mesh_shading_stream(),
        },
    };
    let (document, page_id) = shading_page_document(Vec::new(), resources);
    let (maps, _, _) = build_page_resources(&document, page_id);

    match maps
        .shadings
        .get(b"Sampled".as_slice())
        .expect("sampled resource")
    {
        PdfShadingResource::Supported(def) => {
            assert_eq!(def.shading.matrix, [10.0, 0.0, 0.0, 10.0, 5.0, 6.0]);
            assert_eq!(def.shading.bbox, Some([0.0, 0.0, 1.0, 1.0]));
            assert_eq!(def.shading.extend, [false, false]);
            assert!(def.shading.stops.is_empty());
            let background = def.shading.background.expect("background");
            for (got, want) in background.iter().zip([0.2f32, 0.3, 0.4, 1.0]) {
                assert!((got - want).abs() < 1e-5, "{got} vs {want}");
            }
            match &def.shading.kind {
                VmShadingKind::Raster {
                    width,
                    height,
                    bottom_up,
                    bounds,
                    pixels,
                } => {
                    assert_eq!((*width, *height), (129, 129));
                    assert!(*bottom_up);
                    assert_eq!(*bounds, [0.0, 0.0, 1.0, 1.0]);
                    assert_eq!(pixels.len(), 129 * 129 * 4);
                    assert!(pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
                }
                other => panic!("expected raster shading, got {other:?}"),
            }
        }
        other => panic!("expected supported sampled shading, got {other:?}"),
    }
    match maps
        .shadings
        .get(b"SampledOwned".as_slice())
        .expect("sampled owned resource")
    {
        PdfShadingResource::Supported(def) => match &def.shading.kind {
            VmShadingKind::Raster {
                width,
                height,
                bounds,
                pixels,
                ..
            } => {
                assert_eq!(*bounds, [0.0, 0.0, 1000.0, 1000.0]);
                assert_eq!((*width, *height), (513, 513));
                assert_eq!(pixels.len(), 513 * 513 * 4);
            }
            other => panic!("expected raster shading, got {other:?}"),
        },
        other => panic!("expected supported sampled shading, got {other:?}"),
    }
    match maps
        .shadings
        .get(b"Mesh".as_slice())
        .expect("mesh resource")
    {
        PdfShadingResource::Supported(def) => {
            assert_eq!(def.shading.matrix, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
            assert_eq!(def.shading.bbox, Some([0.0, 0.0, 100.0, 100.0]));
            let background = def.shading.background.expect("mesh background");
            for (got, want) in background.iter().zip([0.25f32, 0.5, 0.75, 1.0]) {
                assert!((got - want).abs() < 1e-5, "{got} vs {want}");
            }
            match &def.shading.kind {
                VmShadingKind::Raster {
                    width,
                    height,
                    bottom_up,
                    bounds,
                    pixels,
                } => {
                    assert_eq!((*width, *height), (128, 128));
                    assert!(!*bottom_up);
                    assert_eq!(*bounds, [0.0, 0.0, 100.0, 100.0]);
                    assert_eq!(pixels.len(), 128 * 128 * 4);
                    assert_eq!(&pixels[..4], &[64, 128, 191, 255]);
                    assert!(pixels.len() / 4 <= SHADING_RASTER_MAX_PIXELS);
                }
                other => panic!("expected raster shading, got {other:?}"),
            }
        }
        other => panic!("expected supported mesh shading, got {other:?}"),
    }
    match maps
        .shadings
        .get(b"Patch".as_slice())
        .expect("patch resource")
    {
        PdfShadingResource::Supported(def) => match &def.shading.kind {
            VmShadingKind::Raster {
                width,
                height,
                bottom_up,
                bounds,
                pixels,
            } => {
                assert_eq!((*width, *height), (128, 128));
                assert!(!*bottom_up);
                assert_eq!(*bounds, [0.0, 0.0, 100.0, 100.0]);
                assert_eq!(pixels.len(), 128 * 128 * 4);
            }
            other => panic!("expected raster shading, got {other:?}"),
        },
        other => panic!("expected supported patch shading, got {other:?}"),
    }
}

#[test]
fn pdf_lowering_emits_sampled_and_mesh_raster_shadings_and_patterns() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "Sampled" => sampled_shading_object(
                [0.0, 1.0, 0.0, 1.0],
                [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                None,
            ),
            "Mesh" => mesh_shading_stream(false),
        },
        "ColorSpace" => dictionary! {
            "PCS" => vec![Object::Name("Pattern".into()), Object::Name("DeviceRGB".into())],
        },
        "Pattern" => dictionary! {
            "Pm" => shading_pattern_with(mesh_shading_stream(false), [2.0, 0.0, 0.0, 2.0, 7.0, 8.0]),
        },
    };
    let (document, page_id) = shading_page_document(
        b"q 2 0 0 2 10 20 cm /Sampled sh /Mesh sh Q           /PCS cs 0.5 /Pm scn 0 0 10 10 re f"
            .to_vec(),
        resources,
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower raster shading page");
    assert_eq!(content.shadings().len(), 3);
    assert!(content
        .shadings()
        .iter()
        .all(|(_, shading)| matches!(shading.kind, VmShadingKind::Raster { .. })));

    let bytes = content.encode().expect("encode raster shading page");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 10);
    let decoded = PageContent::decode(&bytes).expect("decode raster shading page");
    assert_eq!(decoded.shadings(), content.shadings());
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore raster shading page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    let shows: Vec<&HostCommand> = commands
        .iter()
        .filter(|command| command.opcode_name() == Some("show_shading"))
        .collect();
    assert_eq!(shows.len(), 2);
    for show in &shows {
        assert_eq!(show.args[1..7], [2.0, 0.0, 0.0, 2.0, 10.0, 20.0]);
        assert_eq!(show.args[7], 0.0);
    }
    let fill = commands
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_shading"))
        .expect("set_fill_shading command");
    assert_eq!(fill.args[1..7], [2.0, 0.0, 0.0, 2.0, 7.0, 8.0]);
    assert_eq!(fill.args[7], 1.0);
    let pattern_id = fill.args[0] as u32;
    assert!(matches!(
        vm.shading_spec(pattern_id).map(|shading| &shading.kind),
        Some(VmShadingKind::Raster { .. })
    ));
}

#[test]
fn pdf_sh_operator_lowers_to_show_shading_with_ctm_and_serializes_table() {
    let resources = dictionary! {
        "Shading" => dictionary! { "Axial" => axial_shading_object(true) },
    };
    let (document, page_id) = shading_page_document(
        b"q 0 0 50 50 re W n 2 0 0 2 10 20 cm /Axial sh Q".to_vec(),
        resources,
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower sh page");
    assert_eq!(content.shadings().len(), 1);
    let (shading_id, shading) = &content.shadings()[0];
    assert_eq!(*shading_id, 1);
    match &shading.kind {
        VmShadingKind::Axial { start, end } => {
            assert_eq!(*start, [0.0, 0.0]);
            assert_eq!(*end, [100.0, 0.0]);
        }
        other => panic!("expected axial shading, got {other:?}"),
    }

    let bytes = content.encode().expect("encode sh page");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 10);
    let decoded = PageContent::decode(&bytes).expect("decode sh page");
    assert_eq!(decoded.shadings(), content.shadings());
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore sh page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    assert_eq!(vm.shading_spec(1), Some(shading));
    let commands = vm.host_commands();
    let names: Vec<&str> = commands
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    assert!(names.contains(&"clip"));
    assert!(names.contains(&"show_shading"), "{names:?}");
    let show = commands
        .iter()
        .find(|command| command.opcode_name() == Some("show_shading"))
        .expect("show_shading command");
    assert_eq!(show.args[..7], [1.0, 2.0, 0.0, 0.0, 2.0, 10.0, 20.0]);
    assert_eq!(show.args[7], 0.0);
}

#[test]
fn pdf_shading_pattern_fill_and_stroke_emit_matrix_anchored_at_stream_start() {
    let pattern = shading_pattern_object([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "PCS" => vec![Object::Name("Pattern".into()), Object::Name("DeviceRGB".into())],
        },
        "Pattern" => dictionary! { "P1" => pattern },
    };
    let (document, page_id) = shading_page_document(
        b"/PCS cs 0.2 0.3 0.4 /P1 scn 1 0 0 1 10 0 cm 0 0 50 50 re f \
          /Pattern CS /P1 SCN 0 0 m 50 50 l S"
            .to_vec(),
        resources,
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower shading pattern page");
    assert_eq!(content.shadings().len(), 1);
    let id = content.shadings()[0].0;
    let bytes = content.encode().expect("encode pattern page");
    let decoded = PageContent::decode(&bytes).expect("decode pattern page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore pattern page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    let fill = commands
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_shading"))
        .expect("set_fill_shading command");
    assert_eq!(fill.args[..7], [id as f32, 2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
    assert_eq!(fill.args[7], 1.0);
    let stroke = commands
        .iter()
        .find(|command| command.opcode_name() == Some("set_stroke_shading"))
        .expect("set_stroke_shading command");
    assert_eq!(stroke.args[..7], [id as f32, 2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
    assert_eq!(stroke.args[7], 1.0);
    let names: Vec<&str> = commands
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    assert!(names.contains(&"fill"));
    assert!(names.contains(&"stroke"));
}

#[test]
fn pdf_shading_pattern_inside_form_uses_form_stream_anchor() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.0.into(), 100.into(), 100.0.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 20.into(), 30.into()],
            "Resources" => dictionary! {
                "Pattern" => dictionary! {
                    "P1" => shading_pattern_object([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
                },
            },
        },
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => form_id },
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

    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower form shading pattern");
    let id = content.shadings()[0].0;
    let bytes = content.encode().expect("encode form pattern page");
    let decoded = PageContent::decode(&bytes).expect("decode form pattern page");
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore form pattern page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let fill = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_shading"))
        .expect("set_fill_shading command");
    assert_eq!(fill.args[..7], [id as f32, 2.0, 0.0, 0.0, 2.0, 25.0, 36.0]);
    assert_eq!(fill.args[7], 1.0);
}

#[test]
fn pdf_unsupported_shadings_patterns_and_soft_masks_reject_lowering() {
    let tiling_resources = dictionary! {
        "Pattern" => dictionary! {
            "P1" => Object::Dictionary(dictionary! {
                "PatternType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "PaintType" => 1,
            }),
        },
    };
    let (document, page_id) = shading_page_document(
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
        tiling_resources,
    );
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("tiling pattern must reject");
    assert!(error.contains("tiling pattern"), "{error}");

    let mesh_resources = dictionary! {
        "Shading" => dictionary! {
            "Mesh" => Object::Dictionary(dictionary! { "ShadingType" => 4 }),
        },
    };
    let (document, page_id) = shading_page_document(b"/Mesh sh".to_vec(), mesh_resources);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("mesh shading must reject");
    assert!(error.contains("mesh shading"), "{error}");

    let sampled_resources = dictionary! {
        "Shading" => dictionary! {
            "Sampled" => Object::Dictionary(dictionary! { "ShadingType" => 1 }),
        },
    };
    let (document, page_id) = shading_page_document(b"/Sampled sh".to_vec(), sampled_resources);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("sampled shading must reject");
    assert!(error.contains("sampled shading"), "{error}");

    let mask_resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => Object::Dictionary(dictionary! {
                "SMask" => Object::Dictionary(dictionary! { "S" => "Luminosity" }),
            }),
        },
    };
    let (document, page_id) = shading_page_document(b"/GS1 gs".to_vec(), mask_resources);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("soft mask must reject");
    assert!(error.contains("soft mask"), "{error}");
}
