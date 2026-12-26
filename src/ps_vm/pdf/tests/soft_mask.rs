use super::*;
use crate::ps_vm::{
    ContextRegisters, HostCommand, HostCommandOpcode, PageContent, PageSnapshot, RunOutcome, Vm,
    VmCheckpoint, VmMode, VmSoftMask, VmTileCommand, VmTileStyle,
};
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream};
use torcular_syntax::{Document, ObjectId};

fn soft_mask_page_document(content: Vec<u8>, resources: Dictionary) -> (Document, ObjectId) {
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

fn mask_form(
    content: Vec<u8>,
    bbox: [f32; 4],
    matrix: Option<[f32; 6]>,
    resources: Option<Dictionary>,
    group_cs: Option<&str>,
) -> Object {
    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Form",
        "BBox" => vec![
            bbox[0].into(),
            bbox[1].into(),
            bbox[2].into(),
            bbox[3].into(),
        ],
        "Group" => dictionary! { "S" => "Transparency" },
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
    if let Some(cs) = group_cs {
        dict.set(
            "Group",
            Object::Dictionary(dictionary! {
                "S" => "Transparency",
                "CS" => cs,
            }),
        );
    }
    if let Some(resources) = resources {
        dict.set("Resources", Object::Dictionary(resources));
    }
    Object::Stream(Stream::new(dict, content))
}

fn soft_mask_dict(
    form: Object,
    luminosity: bool,
    backdrop: Option<Vec<Object>>,
    transfer: Option<Object>,
) -> Object {
    let mut dict = dictionary! {
        "S" => if luminosity { "Luminosity" } else { "Alpha" },
        "G" => form,
    };
    if let Some(backdrop) = backdrop {
        dict.set("BC", backdrop);
    }
    if let Some(transfer) = transfer {
        dict.set("TR", transfer);
    }
    Object::Dictionary(dict)
}

fn run_page(document: &Document, page_id: ObjectId) -> (PageContent, Vm<()>) {
    let content = pdf_page_content(
        document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("lower soft mask page");
    let bytes = content.encode().expect("encode soft mask page");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 21);
    let decoded = PageContent::decode(&bytes).expect("decode soft mask page");
    assert_eq!(decoded.soft_masks(), content.soft_masks());
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore soft mask page");
    assert_eq!(vm.run().expect("run soft mask page"), RunOutcome::Completed);
    assert_eq!(vm.soft_masks(), content.soft_masks());
    (decoded, vm)
}

fn command_names(vm: &Vm<()>) -> Vec<&'static str> {
    vm.host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect()
}

#[test]
fn pdf_alpha_soft_mask_captures_group_commands_and_emits_selection() {
    let form = mask_form(
        b"0.5 g 0 0 100 100 re f".to_vec(),
        [0.0, 0.0, 100.0, 100.0],
        Some([1.0, 0.0, 0.0, 1.0, 10.0, 20.0]),
        None,
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(form, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 100 100 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.soft_masks().len(), 1);
    let (mask_id, mask) = &content.soft_masks()[0];
    assert_eq!(*mask_id, 1);
    assert!(!mask.luminosity);
    assert_eq!(mask.backdrop, None);
    assert_eq!(mask.transfer, None);
    assert_eq!(mask.bbox, [0.0, 0.0, 100.0, 100.0]);
    assert!(mask.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::Clip as u16
            && command.style.as_ref().is_some_and(|style| {
                style.ctm[..4] == [1.0, 0.0, 0.0, 1.0] && style.ctm[4..6] == [10.0, 20.0]
            })
    }));
    assert!(mask.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::Fill as u16
            && command
                .style
                .as_ref()
                .is_some_and(|style| style.fill[0] == 0.5 && style.ctm[4..6] == [10.0, 20.0])
    }));

    let names = command_names(&vm);
    let select = names
        .iter()
        .position(|name| *name == "set_soft_mask")
        .expect("set_soft_mask command");
    let fill = names
        .iter()
        .position(|name| *name == "fill")
        .expect("fill command");
    assert!(select < fill, "{names:?}");
    let select = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("set_soft_mask"))
        .expect("set_soft_mask args");
    assert_eq!(select.args[0], 1.0);
    assert_eq!(vm.soft_mask_spec(1), Some(mask));
}

#[test]
fn pdf_luminosity_soft_mask_uses_group_cs_backdrop_and_transfer_table() {
    let gradient = Object::Dictionary(dictionary! {
        "FunctionType" => 2,
        "Domain" => vec![0.into(), 1.into()],
        "C0" => vec![0.into()],
        "C1" => vec![1.into()],
        "N" => 2,
    });
    let form = mask_form(
        b"0.5 g 0 0 50 50 re f".to_vec(),
        [0.0, 0.0, 50.0, 50.0],
        None,
        None,
        Some("DeviceRGB"),
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(
                    form,
                    true,
                    Some(vec![0.25.into(), 0.5.into(), 0.75.into()]),
                    Some(gradient),
                ),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 50 50 re f".to_vec(), resources);
    let (content, _vm) = run_page(&document, page_id);
    let mask = &content.soft_masks()[0].1;
    assert!(mask.luminosity);
    let backdrop = mask.backdrop.expect("luminosity backdrop");
    for (actual, expected) in backdrop.iter().zip([0.25, 0.5, 0.75, 1.0]) {
        assert!((actual - expected).abs() < 1e-6, "{backdrop:?}");
    }
    let table = mask.transfer.expect("transfer table");
    assert_eq!(table[0], 0);
    assert_eq!(table[255], 255);
    assert!((60..=68).contains(&table[128]), "table[128]={}", table[128]);
}

#[test]
fn pdf_soft_mask_none_clears_and_page_scope_fallback_resolves_page_xobject() {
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
        vec![255],
    ));
    let mask = mask_form(
        b"/Im1 Do".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        None,
        None,
    );
    let form_id = document.add_object(mask_form(
        b"/GS1 gs 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        Some(dictionary! {
            "ExtGState" => dictionary! {
                "GS1" => dictionary! {
                    "SMask" => soft_mask_dict(mask, false, None, None),
                },
            },
        }),
        None,
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Fm1 Do /GSClear gs 0 0 10 10 re f".to_vec(),
    ));
    let resources = dictionary! {
        "XObject" => dictionary! {
            "Fm1" => form_id,
            "Im1" => image_id,
        },
        "ExtGState" => dictionary! {
            "GSClear" => dictionary! { "SMask" => Object::Name("None".into()) },
        },
    };
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.0.into(), 100.into(), 100.0.into()],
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
    let catalog_id = document.new_object_id();
    document.objects.insert(
        catalog_id,
        Object::Dictionary(dictionary! { "Type" => "Catalog", "Pages" => pages_id }),
    );
    document.trailer.set("Root", catalog_id);

    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.soft_masks().len(), 1);
    let mask = &content.soft_masks()[0].1;
    assert!(mask.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::ShowImage as u16 && command.args[0] > 0.0
    }));
    assert!(content.images().iter().any(|(id, _)| *id == 1));
    let names = command_names(&vm);
    assert!(names.contains(&"set_soft_mask"), "{names:?}");
    assert!(names.contains(&"clear_soft_mask"), "{names:?}");
    let select = names
        .iter()
        .position(|name| *name == "set_soft_mask")
        .expect("set_soft_mask");
    let clear = names
        .iter()
        .rposition(|name| *name == "clear_soft_mask")
        .expect("clear_soft_mask");
    assert!(select < clear, "{names:?}");
}

#[test]
fn pdf_soft_mask_allows_nested_and_rejects_malformed_inputs() {
    let inner = mask_form(
        b"0.5 g 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        None,
        None,
    );
    let nested = mask_form(
        b"/GS2 gs 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        Some(dictionary! {
            "ExtGState" => dictionary! {
                "GS2" => dictionary! {
                    "SMask" => soft_mask_dict(inner, false, None, None),
                },
            },
        }),
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(nested, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 10 10 re f".to_vec(), resources);
    let (content, _vm) = run_page(&document, page_id);
    assert_eq!(content.soft_masks().len(), 2);
    let nested_ids: Vec<u32> = content.soft_masks().iter().map(|(id, _)| *id).collect();
    assert!(content.soft_masks().iter().any(|(_, mask)| {
        mask.commands.iter().any(|command| {
            command.opcode == HostCommandOpcode::SetSoftMask as u16
                && nested_ids.contains(&(command.args[0] as u32))
        })
    }));

    let malformed = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => dictionary! { "S" => "Alpha" },
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 10 10 re f".to_vec(), malformed);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("missing SMask group must reject");
    assert!(error.contains("soft mask"), "{error}");
}

#[test]
fn soft_mask_roundtrips_psvc_psps_pspc_and_rejects_old_versions() {
    let mask = VmSoftMask {
        bbox: [0.0, 0.0, 20.0, 10.0],
        luminosity: true,
        backdrop: Some([0.1, 0.2, 0.3, 1.0]),
        transfer: Some([7; 256]),
        commands: vec![
            VmTileCommand {
                opcode: HostCommandOpcode::Rect as u16,
                args: [0.0, 0.0, 20.0, 10.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::Fill as u16,
                args: [0.0; 8],
                style: Some(VmTileStyle {
                    ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    fill: [0.5, 0.5, 0.5, 3.0, 0.0, 0.0, 0.0, 0.0],
                    stroke: [0.0, 0.0, 0.0, 3.0, 0.0, 0.0, 0.0, 0.0],
                    line_width: 1.0,
                    miter_limit: 10.0,
                    line_cap: 0.0,
                    line_join: 0.0,
                    dash_phase: 0.0,
                    dash_count: 0,
                    dash: [0.0; 8],
                    fill_alpha: 1.0,
                    stroke_alpha: 1.0,
                    blend_mode: 0.0,
                    fill_profile: 0.0,
                    stroke_profile: 0.0,
                    render_intent: 0.0,
                    black_point: 0.0,
                    text: [0.0; 13],
                }),
            },
        ],
    };
    let tokens = parse_ps_program("3 setsoftmask clearsoftmask").expect("parse");
    let program = compile_program(&tokens);
    let mut vm = Vm::<()>::default();
    vm.define_soft_mask(3, mask.clone());
    vm.push_compiled(Arc::clone(&program));
    assert_eq!(vm.run().expect("run mask selection"), RunOutcome::Completed);
    let names: Vec<&str> = vm
        .host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    assert_eq!(names, ["set_soft_mask", "clear_soft_mask"]);
    assert_eq!(vm.host_commands()[0].args[0], 3.0);

    let psvc = vm.checkpoint().encode().expect("encode PSVC");
    assert_eq!(&psvc[..4], b"PSVC");
    assert_eq!(u32::from_le_bytes([psvc[4], psvc[5], psvc[6], psvc[7]]), 22);
    let checkpoint = VmCheckpoint::<()>::decode(&psvc).expect("decode PSVC");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(checkpoint);
    assert_eq!(restored.soft_mask_spec(3), Some(&mask));
    let mut old_checkpoint = psvc.clone();
    old_checkpoint[4..8].copy_from_slice(&19u32.to_le_bytes());
    assert!(VmCheckpoint::<()>::decode(&old_checkpoint).is_err());

    let snapshot = vm.page_snapshot().expect("PSPS");
    assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
    assert_eq!(snapshot.as_bytes()[4], 19);
    let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
    jumped
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore PSPS");
    assert_eq!(jumped.soft_mask_spec(3), Some(&mask));
    let mut old_snapshot = snapshot.as_bytes().to_vec();
    old_snapshot[4] = 16;
    assert!(PageSnapshot::from_bytes(old_snapshot).is_err());

    let content = PageContent::from_vm_minimal(&vm);
    let bytes = content.encode().expect("encode PSPC");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 21);
    let decoded = PageContent::decode(&bytes).expect("decode PSPC");
    assert_eq!(decoded.soft_masks(), &[(3, mask.clone())]);
    let mut content_vm = Vm::<()>::default();
    decoded.restore_vm(&mut content_vm).expect("restore PSPC");
    assert_eq!(content_vm.soft_mask_spec(3), Some(&mask));
    let mut old_content = bytes.clone();
    old_content[4] = 18;
    assert!(PageContent::decode(&old_content).is_err());
}

#[test]
fn pdf_soft_mask_uses_own_form_resources() {
    let own_form = mask_form(
        b"/GSHalf gs 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        Some(dictionary! {
            "ExtGState" => dictionary! {
                "GSHalf" => dictionary! { "ca" => 0.5 },
            },
        }),
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(own_form, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 10 10 re f".to_vec(), resources);
    let (content, _vm) = run_page(&document, page_id);
    let mask = &content.soft_masks()[0].1;
    assert!(mask.commands.iter().any(|command| {
        command.opcode == HostCommandOpcode::Fill as u16
            && command
                .style
                .as_ref()
                .is_some_and(|style| (style.fill_alpha - 0.5).abs() < 1e-6)
    }));
}

#[test]
fn soft_mask_groups_allow_combined_fill_and_stroke() {
    let form = mask_form(
        b"1 0 0 RG 0 0 100 100 re B".to_vec(),
        [0.0, 0.0, 100.0, 100.0],
        None,
        None,
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(form, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 100 100 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.soft_masks().len(), 1);
    let mask = &content.soft_masks()[0].1;
    let combined = mask
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::FillStroke as u16)
        .expect("combined fill+stroke command");
    let style = combined.style.as_ref().expect("combined style");
    assert_eq!(style.fill[0..4], [0.0, 0.0, 0.0, 0.0]);
    assert_eq!(style.stroke[0..4], [1.0, 0.0, 0.0, 3.0]);
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("set_soft_mask")));
}

#[test]
fn soft_mask_groups_allow_shadings() {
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
        "Coords" => vec![0.0.into(), 0.0.into(), 100.0.into(), 0.0.into()],
        "Function" => function,
    });
    let form = mask_form(
        b"/Sh1 sh".to_vec(),
        [0.0, 0.0, 100.0, 100.0],
        None,
        Some(dictionary! {
            "Shading" => dictionary! { "Sh1" => shading },
        }),
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(form, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 100 100 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.shadings().len(), 1);
    let mask = &content.soft_masks()[0].1;
    let show = mask
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::ShowShading as u16)
        .expect("show_shading command");
    assert!(show.style.is_some());
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("set_soft_mask")));
}

#[test]
fn soft_mask_groups_allow_tiling_patterns() {
    let tile = Object::Stream(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
        },
        b"0 0 1 rg 0 0 10 10 re f".to_vec(),
    ));
    let form = mask_form(
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        Some(dictionary! {
            "Pattern" => dictionary! { "P1" => tile },
        }),
        None,
    );
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(form, false, None, None),
            },
        },
    };
    let (document, page_id) =
        soft_mask_page_document(b"/GS1 gs 0 0 10 10 re f".to_vec(), resources);
    let (content, vm) = run_page(&document, page_id);
    assert_eq!(content.patterns().len(), 1);
    let mask = &content.soft_masks()[0].1;
    let select = mask
        .commands
        .iter()
        .find(|command| command.opcode == HostCommandOpcode::SetFillPattern as u16)
        .expect("set_fill_pattern command");
    assert_eq!(select.args[0], 1.0);
    assert!(select.style.is_none());
    assert!(mask
        .commands
        .iter()
        .any(|command| command.opcode == HostCommandOpcode::Fill as u16));
    assert!(vm
        .host_commands()
        .iter()
        .any(|command| command.opcode_name() == Some("set_soft_mask")));
}

#[test]
fn inlined_form_under_soft_mask_emits_single_mask_group() {
    let mask = mask_form(
        b"0.5 g 0 0 10 10 re f".to_vec(),
        [0.0, 0.0, 10.0, 10.0],
        None,
        None,
        None,
    );
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        },
        b"0 0 5 5 re f 0 0 10 10 re f".to_vec(),
    ));
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => soft_mask_dict(mask, false, None, None),
            },
        },
        "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
    };
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/GS1 gs /Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.0.into(), 100.into(), 100.0.into()],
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

    let (_content, vm) = run_page(&document, page_id);
    let names = command_names(&vm);
    let select = names
        .iter()
        .position(|name| *name == "set_soft_mask")
        .expect("set_soft_mask");
    let begin = names
        .iter()
        .position(|name| *name == "begin_group")
        .expect("begin_group");
    let end = names
        .iter()
        .position(|name| *name == "end_group")
        .expect("end_group");
    assert!(select < begin && begin < end, "{names:?}");
    assert_eq!(names.iter().filter(|name| **name == "fill").count(), 2);
    let begin = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("begin_group"))
        .expect("begin_group command");
    assert_eq!(begin.args[0], 4.0);
    let fills_inside = names
        .iter()
        .enumerate()
        .filter(|(index, name)| *index > begin_index(&names, "begin_group") && **name == "fill")
        .count();
    assert!(fills_inside <= 2);
}

fn begin_index(names: &[&'static str], wanted: &str) -> usize {
    names
        .iter()
        .position(|name| *name == wanted)
        .expect("command")
}
