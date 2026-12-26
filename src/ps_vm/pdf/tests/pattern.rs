use super::*;
use crate::ps_vm::{
    ContextRegisters, HostCommandOpcode, PageContent, PageSnapshot, RunOutcome, Vm, VmCheckpoint,
    VmMode, VmPattern, VmTileCommand, VmTileStyle,
};
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

fn pattern_page_document(content: Vec<u8>, resources: Dictionary) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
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

fn tiling_pattern_stream(
    paint_type: i64,
    content: Vec<u8>,
    matrix: Option<[f32; 6]>,
    resources: Option<Dictionary>,
) -> Object {
    let mut dict = dictionary! {
        "PatternType" => 1,
        "PaintType" => paint_type,
        "TilingType" => 1,
        "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "XStep" => 10,
        "YStep" => 10,
    };
    if let Some(matrix) = matrix {
        dict.set(
            "Matrix",
            vec![
                matrix[0].into(),
                matrix[1].into(),
                matrix[2].into(),
                matrix[3].into(),
                matrix[4].into(),
                matrix[5].into(),
            ],
        );
    }
    if let Some(resources) = resources {
        dict.set("Resources", Object::Dictionary(resources));
    }
    Object::Stream(Stream::new(dict, content))
}

fn run_page(document: &Document, page_id: ObjectId) -> (PageContent, Vm<()>) {
    let content = pdf_page_content(
        document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower tiling pattern page");
    let bytes = content.encode().expect("encode tiling pattern page");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 21);
    let decoded = PageContent::decode(&bytes).expect("decode tiling pattern page");
    assert_eq!(decoded.patterns(), content.patterns());
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore tiling pattern page");
    assert_eq!(
        vm.run().expect("run tiling pattern page"),
        RunOutcome::Completed
    );
    assert_eq!(vm.patterns(), content.patterns());
    (decoded, vm)
}

fn paint_commands(vm: &Vm<()>) -> Vec<&HostCommand> {
    vm.host_commands()
        .iter()
        .filter(|command| {
            matches!(
                command.opcode_name(),
                Some("fill") | Some("eofill") | Some("stroke") | Some("clip") | Some("eoclip")
            )
        })
        .collect()
}

#[test]
fn pdf_tiling_resources_parse_colored_uncolored_and_reject_malformed() {
    use crate::ps_vm::pdf_resources::{PdfPatternResource, PdfTilingPattern};
    let colored = tiling_pattern_stream(
        1,
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
        Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
        None,
    );
    let uncolored = tiling_pattern_stream(2, b"0 0 10 10 re f".to_vec(), None, None);
    let missing_paint = Object::Stream(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
        },
        Vec::new(),
    ));
    let zero_step = Object::Stream(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 0,
            "YStep" => 10,
        },
        Vec::new(),
    ));
    let bad_bbox = Object::Stream(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "BBox" => vec![0.into(), 0.into(), 0.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
        },
        Vec::new(),
    ));
    let resources = dictionary! {
        "Pattern" => dictionary! {
            "Pc" => colored,
            "Pu" => uncolored,
            "Pm" => missing_paint,
            "Pz" => zero_step,
            "Pb" => bad_bbox,
            "Pd" => Object::Dictionary(dictionary! {
                "PatternType" => 1,
                "PaintType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
            }),
        },
    };
    let (document, page_id) = pattern_page_document(Vec::new(), resources);
    let (maps, _, _) = build_page_resources(&document, page_id);

    match maps
        .patterns
        .get(b"Pc".as_slice())
        .expect("colored pattern")
    {
        PdfPatternResource::Tiling(PdfTilingPattern {
            id,
            matrix,
            bbox,
            x_step,
            y_step,
            colored,
            ..
        }) => {
            assert_eq!(*id, 1);
            assert_eq!(*matrix, [2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
            assert_eq!(*bbox, [0.0, 0.0, 10.0, 10.0]);
            assert_eq!((*x_step, *y_step), (10.0, 10.0));
            assert!(*colored);
        }
        other => panic!("expected tiling pattern, got {other:?}"),
    }
    match maps
        .patterns
        .get(b"Pu".as_slice())
        .expect("uncolored pattern")
    {
        PdfPatternResource::Tiling(pattern) => {
            assert!(!pattern.colored);
            assert_eq!(pattern.matrix, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        }
        other => panic!("expected tiling pattern, got {other:?}"),
    }
    for (name, needle) in [
        (b"Pm".as_slice(), "PaintType"),
        (b"Pz".as_slice(), "XStep"),
        (b"Pb".as_slice(), "degenerate"),
        (b"Pd".as_slice(), "not a stream"),
    ] {
        match maps.patterns.get(name).expect("malformed pattern") {
            PdfPatternResource::Unsupported(reason) => {
                assert!(reason.contains(needle), "{name:?}: {reason}");
            }
            other => panic!("expected unsupported pattern for {name:?}, got {other:?}"),
        }
    }
}

#[test]
fn pdf_colored_tiling_pattern_lowers_cell_commands_and_fill_selection() {
    let pattern = tiling_pattern_stream(
        1,
        b"1 0 0 rg 0 0 10 10 re f 0 0 1 RG 10 10 m 10 20 l S".to_vec(),
        Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
        None,
    );
    let resources = dictionary! {
        "Pattern" => dictionary! { "P1" => pattern },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P1 scn 0 0 50 50 re f".to_vec(), resources);
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower colored tiling pattern");
    assert_eq!(content.patterns().len(), 1);
    let (pattern_id, pattern) = &content.patterns()[0];
    assert_eq!(*pattern_id, 1);
    assert!(pattern.colored);
    assert_eq!(pattern.matrix, [2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
    assert_eq!(pattern.bbox, [0.0, 0.0, 10.0, 10.0]);
    assert_eq!((pattern.x_step, pattern.y_step), (10.0, 10.0));
    // Cell commands include the bbox clip, the red fill and the blue stroke.
    assert!(pattern.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::Fill as u16
            && command
                .style
                .as_ref()
                .is_some_and(|style| style.fill[..3] == [1.0, 0.0, 0.0])
    }));
    assert!(pattern.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::Stroke as u16
            && command
                .style
                .as_ref()
                .is_some_and(|style| style.stroke[..3] == [0.0, 0.0, 1.0])
    }));
    assert!(pattern
        .commands
        .iter()
        .take(3)
        .any(|command| command.opcode == HostCommandOpcode::Clip as u16));

    let (decoded, vm) = run_page(&document, page_id);
    assert_eq!(decoded.patterns(), content.patterns());
    let select = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_pattern"))
        .expect("set_fill_pattern command");
    assert_eq!(select.args[0], 1.0);
    assert_eq!(select.args[1..7], [2.0, 0.0, 0.0, 2.0, 5.0, 6.0]);
    assert_eq!(select.args[7], 1.0);
    assert_eq!(paint_commands(&vm).len(), 1);
    assert_eq!(vm.pattern_spec(1), Some(pattern));
}

#[test]
fn pdf_uncolored_tiling_pattern_uses_base_colour_space_and_scn_tint() {
    let pattern = tiling_pattern_stream(2, b"0 0 10 10 re f".to_vec(), None, None);
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "PCS" => vec![Object::Name("Pattern".into()), Object::Name("DeviceRGB".into())],
        },
        "Pattern" => dictionary! { "P1" => pattern },
    };
    let (document, page_id) = pattern_page_document(
        b"/PCS cs 0.25 0.5 0.75 /P1 scn 0 0 20 20 re f".to_vec(),
        resources,
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower uncolored tiling pattern");
    let pattern = &content.patterns()[0].1;
    assert!(!pattern.colored);
    let (_, vm) = run_page(&document, page_id);
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::FillRed),
        0.25
    );
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::FillGreen),
        0.5
    );
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::FillBlue),
        0.75
    );
    let commands: Vec<&str> = vm
        .host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    let tint = commands
        .iter()
        .position(|name| *name == "set_fill_color")
        .expect("tint color command");
    let select = commands
        .iter()
        .position(|name| *name == "set_fill_pattern")
        .expect("pattern selection");
    assert!(
        tint < select,
        "tint is set before pattern selection: {commands:?}"
    );

    // A CMYK base space reaches the K register path too.
    let cmyk_resources = dictionary! {
        "ColorSpace" => dictionary! {
            "PCS" => vec![Object::Name("Pattern".into()), Object::Name("DeviceCMYK".into())],
        },
        "Pattern" => dictionary! { "P1" => tiling_pattern_stream(2, b"0 0 10 10 re f".to_vec(), None, None) },
    };
    let (document, page_id) = pattern_page_document(
        b"/PCS cs 0.1 0.2 0.3 0.4 /P1 scn 0 0 10 10 re f".to_vec(),
        cmyk_resources,
    );
    let (_, vm) = run_page(&document, page_id);
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::FillBlack), 0.4);
    assert_eq!(
        vm.read_host(crate::ps_vm::HostRegister::FillColorSpace),
        crate::ps_vm::COLOR_SPACE_CMYK
    );
}

#[test]
fn pdf_uncolored_tiling_without_base_space_rejects_to_fallback() {
    let resources = dictionary! {
        "Pattern" => dictionary! {
            "P1" => tiling_pattern_stream(2, b"0 0 10 10 re f".to_vec(), None, None),
        },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P1 scn 0 0 20 20 re f".to_vec(), resources);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("uncolored pattern needs base space");
    assert!(error.contains("base colour space"), "{error}");
}

#[test]
fn pdf_tiling_pattern_inside_form_anchors_matrix_at_form_stream_start() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let pattern = tiling_pattern_stream(
        1,
        b"0 0 1 rg 0 0 10 10 re f".to_vec(),
        Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
        None,
    );
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 20.into(), 30.into()],
            "Resources" => dictionary! {
                "Pattern" => dictionary! { "P1" => pattern },
            },
        },
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.0.into(), 612.into(), 792.0.into()],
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

    let (_, vm) = run_page(&document, page_id);
    let select = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_pattern"))
        .expect("set_fill_pattern command");
    assert_eq!(select.args[1..7], [2.0, 0.0, 0.0, 2.0, 25.0, 36.0]);
    assert_eq!(
        vm.pattern_spec(1).map(|pattern| pattern.matrix),
        Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0])
    );
}

#[test]
fn pdf_tiling_pattern_supports_fill_and_stroke_selection() {
    let resources = dictionary! {
        "Pattern" => dictionary! {
            "P1" => tiling_pattern_stream(1, b"0 0 1 rg 0 0 10 10 re f".to_vec(), None, None),
        },
    };
    let (document, page_id) = pattern_page_document(
        b"/Pattern cs /P1 scn 0 0 50 50 re f /Pattern CS /P1 SCN 0 0 m 50 50 l S".to_vec(),
        resources,
    );
    let (_, vm) = run_page(&document, page_id);
    let names: Vec<&str> = vm
        .host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    assert!(names.contains(&"set_fill_pattern"), "{names:?}");
    assert!(names.contains(&"set_stroke_pattern"), "{names:?}");
}

#[test]
fn pdf_tiling_pattern_rejects_recursive_pattern_cell() {
    // A pattern cell that selects itself is a nested tiling pattern.
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let pattern_id = document.new_object_id();
    document.objects.insert(
        pattern_id,
        Object::Stream(Stream::new(
            dictionary! {
                "PatternType" => 1,
                "PaintType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "XStep" => 10,
                "YStep" => 10,
                "Resources" => dictionary! {
                    "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
                },
            },
            b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
        )),
    );
    let resources = dictionary! {
        "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) },
    };
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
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
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("self-referential pattern must reject");
    assert!(
        error.contains("recursive") || error.contains("nesting is too deep"),
        "{error}"
    );
}

#[test]
fn pdf_tiling_pattern_roundtrips_psvc_psps_and_page_content() {
    let pattern = VmPattern {
        matrix: [2.0, 0.0, 0.0, 2.0, 5.0, 6.0],
        bbox: [0.0, 0.0, 10.0, 10.0],
        x_step: 10.0,
        y_step: 20.0,
        colored: false,
        commands: vec![
            VmTileCommand {
                opcode: HostCommandOpcode::Rect as u16,
                args: [0.0, 0.0, 10.0, 10.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::Fill as u16,
                args: [0.0; 8],
                style: Some(VmTileStyle {
                    ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    fill: [0.2, 0.3, 0.4, 3.0, 0.0, 0.0, 0.0, 0.0],
                    stroke: [0.0, 0.0, 0.0, 3.0, 0.0, 0.0, 0.0, 0.0],
                    line_width: 1.0,
                    miter_limit: 10.0,
                    line_cap: 0.0,
                    line_join: 0.0,
                    dash_phase: 0.0,
                    dash_count: 2,
                    dash: [3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    fill_alpha: 0.5,
                    stroke_alpha: 1.0,
                    blend_mode: 1.0,
                    fill_profile: 0.0,
                    stroke_profile: 0.0,
                    render_intent: 0.0,
                    black_point: 0.0,
                    text: [
                        1.0, 12.0, 0.0, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                    ],
                }),
            },
        ],
    };
    let tokens = parse_ps_program("4 1 2 3 4 5 6 setfillpattern").expect("parse");
    let program = compile_program(&tokens);
    let mut vm = Vm::<()>::default();
    vm.define_pattern(4, pattern.clone());
    vm.push_compiled(Arc::clone(&program));
    let outcome = vm.run().expect("run pattern selection");
    assert_eq!(outcome, RunOutcome::Completed);
    let select = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("set_fill_pattern"))
        .expect("set_fill_pattern");
    assert_eq!(select.opcode, HostCommandOpcode::SetFillPattern as u16);
    assert_eq!(select.args[..8], [4.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 1.0]);

    let checkpoint_bytes = vm.checkpoint().encode().expect("PSVC");
    assert_eq!(&checkpoint_bytes[..4], b"PSVC");
    let mut old_checkpoint = checkpoint_bytes.clone();
    old_checkpoint[4..8].copy_from_slice(&19u32.to_le_bytes());
    assert!(VmCheckpoint::<()>::decode(&old_checkpoint).is_err());
    let checkpoint = VmCheckpoint::<()>::decode(&checkpoint_bytes).expect("decode PSVC");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(checkpoint);
    assert_eq!(restored.pattern_spec(4), Some(&pattern));

    let snapshot = vm.page_snapshot().expect("PSPS");
    assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
    assert_eq!(snapshot.as_bytes()[4], 19);
    let mut old_snapshot = snapshot.as_bytes().to_vec();
    old_snapshot[4] = 16;
    assert!(PageSnapshot::from_bytes(old_snapshot).is_err());
    let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
    jumped
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore PSPS");
    assert_eq!(jumped.pattern_spec(4), Some(&pattern));

    let content = PageContent::from_vm_minimal(&vm);
    let encoded = content.encode().expect("PSPC");
    assert_eq!(&encoded[..4], b"PSPC");
    assert_eq!(encoded[4], 21);
    let mut old_content = encoded.clone();
    old_content[4] = 18;
    assert!(PageContent::decode(&old_content).is_err());
    let decoded = PageContent::decode(&encoded).expect("decode PSPC");
    assert_eq!(decoded.patterns(), vm.patterns());
    let mut content_vm = Vm::<()>::default();
    decoded.restore_vm(&mut content_vm).expect("restore PSPC");
    assert_eq!(content_vm.pattern_spec(4), Some(&pattern));

    // Malformed serialized patterns reject cleanly.
    let mut bytes = Vec::new();
    crate::ps_vm::put_pattern(&pattern, &mut bytes).expect("encode raw pattern");
    let mut bad = bytes.clone();
    bad[0..4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
    assert!(crate::ps_vm::get_pattern(&mut crate::ps_vm::CpReader {
        bytes: &bad,
        pos: 0
    })
    .is_err());
    let truncated = &bytes[..bytes.len() - 1];
    assert!(crate::ps_vm::get_pattern(&mut crate::ps_vm::CpReader {
        bytes: truncated,
        pos: 0
    })
    .is_err());
}

#[test]
fn vm_tiling_pattern_step_capture_handles_empty_and_unsupported_cells() {
    // A degenerate cell that paints nothing still produces a valid pattern
    // record (empty command list beyond the bbox clip/save-restore).
    let empty_cell = tiling_pattern_stream(1, Vec::new(), None, None);
    let resources = dictionary! {
        "Pattern" => dictionary! { "P1" => empty_cell },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(), resources);
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("empty cell lowers");
    assert_eq!(content.patterns().len(), 1);
    assert!(content.patterns()[0].1.commands.iter().all(|command| {
        command.opcode != HostCommandOpcode::Fill as u16
            && command.opcode != HostCommandOpcode::Stroke as u16
    }));

    // An unsupported content-stream operator rejects to the viewer fallback.
    let bad_cell = tiling_pattern_stream(1, b"definitely-not-an-operator".to_vec(), None, None);
    let resources = dictionary! {
        "Pattern" => dictionary! { "P1" => bad_cell },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(), resources);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("bad cell operator must reject");
    assert!(
        error.contains("tiling pattern") || error.contains("not lowered"),
        "{error}"
    );
}

#[test]
fn tiling_pattern_cells_allow_combined_fill_and_stroke() {
    let pattern = tiling_pattern_stream(1, b"1 0 0 RG 0 0 10 10 re B".to_vec(), None, None);
    let resources = dictionary! {
        "Pattern" => dictionary! { "P" => pattern },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P scn 0 0 10 10 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.patterns().len(), 1);
    let pattern = &content.patterns()[0].1;
    let combined = pattern
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::FillStroke as u16)
        .expect("combined fill+stroke command");
    assert!(combined.style.is_some());
    assert_eq!(combined.args, [0.0; 8]);
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| { command.opcode_name() == Some("set_fill_pattern") }));
}

#[test]
fn tiling_pattern_cells_lower_shadings_and_inline_images() {
    let function = Object::Dictionary(dictionary! {
        "FunctionType" => 2,
        "Domain" => vec![0.0.into(), 1.0.into()],
        "C0" => vec![0.0.into(), 0.0.into(), 0.0.into()],
        "C1" => vec![1.0.into(), 0.0.into(), 0.0.into()],
        "N" => 1,
    });
    let shading = Object::Dictionary(dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.0.into(), 0.0.into(), 10.0.into(), 0.0.into()],
        "Function" => function,
    });
    let pattern = tiling_pattern_stream(
        1,
        b"BI /W 1 /H 1 /BPC 8 /CS /G ID \x80 EI /Sh1 sh".to_vec(),
        None,
        Some(dictionary! {
            "Shading" => dictionary! { "Sh1" => shading },
        }),
    );
    let resources = dictionary! {
        "Pattern" => dictionary! { "P" => pattern },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P scn 0 0 10 10 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.images().len(), 1);
    assert_eq!(content.shadings().len(), 1);
    let pattern = &content.patterns()[0].1;
    assert!(pattern
        .commands
        .iter()
        .any(|command| command.opcode == HostCommandOpcode::ShowImage as u16));
    let shading_command = pattern
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::ShowShading as u16)
        .expect("show_shading command");
    assert!(shading_command.style.is_some());
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("set_fill_pattern")));
}

#[test]
fn tiling_pattern_cells_allow_nested_patterns() {
    let inner = tiling_pattern_stream(1, b"1 0 0 rg 0 0 5 5 re f".to_vec(), None, None);
    let outer = tiling_pattern_stream(
        1,
        b"/Pattern cs /PB scn 0 0 5 5 re f".to_vec(),
        None,
        Some(dictionary! {
            "Pattern" => dictionary! { "PB" => inner },
        }),
    );
    let resources = dictionary! {
        "Pattern" => dictionary! { "PA" => outer },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /PA scn 0 0 10 10 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.patterns().len(), 2);
    let ids: Vec<u32> = content.patterns().iter().map(|(id, _)| *id).collect();
    let (outer_id, outer_pattern) = content
        .patterns()
        .iter()
        .find(|(_, pattern)| {
            pattern
                .commands
                .iter()
                .any(|command| command.opcode == HostCommandOpcode::SetFillPattern as u16)
        })
        .expect("outer pattern selects the nested pattern");
    let select = outer_pattern
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::SetFillPattern as u16)
        .expect("set_fill_pattern command");
    assert!(select.style.is_none());
    assert!(ids.contains(&(select.args[0] as u32)));
    assert_ne!(select.args[0] as u32, *outer_id);
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("set_fill_pattern")));
}

#[test]
fn tiling_pattern_cells_allow_soft_masks() {
    let mask_form = Object::Stream(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! { "S" => "Transparency" },
        },
        b"0.5 g 0 0 10 10 re f".to_vec(),
    ));
    let pattern = tiling_pattern_stream(
        1,
        b"/GS1 gs 0 0 10 10 re f".to_vec(),
        None,
        Some(dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => dictionary! {
                    "SMask" => dictionary! {
                        "S" => "Alpha",
                        "G" => mask_form,
                    },
                },
            },
        }),
    );
    let resources = dictionary! {
        "Pattern" => dictionary! { "P" => pattern },
    };
    let (document, page_id) =
        pattern_page_document(b"/Pattern cs /P scn 0 0 10 10 re f".to_vec(), resources);
    let (content, _vm) = run_page(&document, page_id);
    assert_eq!(content.patterns().len(), 1);
    assert_eq!(content.soft_masks().len(), 1);
    let mask_id = content.soft_masks()[0].0;
    let pattern = &content.patterns()[0].1;
    let select = pattern
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::SetSoftMask as u16)
        .expect("set_soft_mask command in cell");
    assert!(select.style.is_none());
    assert_eq!(select.args[0] as u32, mask_id);
    assert!(pattern
        .commands
        .iter()
        .any(|command| command.opcode == HostCommandOpcode::Fill as u16));
}
