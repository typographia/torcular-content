use super::*;
use crate::ps_vm::pdf_resources::resolve_color_space;
use crate::ps_vm::{HostCommand, RunOutcome, Vm, VmShadingKind};
use torcular_syntax::lopdf::{dictionary, Stream};

fn run_source(source: &str) -> Vm<()> {
    let tokens = parse_ps_program(source).expect("parse lowered pdf");
    let mut vm = Vm::<()>::default();
    vm.push_program(&tokens);
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    vm
}

fn opcode_names(vm: &Vm<()>) -> Vec<&'static str> {
    vm.host_commands()
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect()
}

#[test]
fn resource_colour_spaces_lower_to_device_operators() {
    let mut resources = super::super::pdf_resources::ResourceMaps::default();
    resources
        .color_spaces
        .insert(b"CS1".to_vec(), PdfColorSpace::Rgb);
    resources
        .color_spaces
        .insert(b"CS2".to_vec(), PdfColorSpace::Cmyk);
    resources.color_spaces.insert(
        b"Idx".to_vec(),
        PdfColorSpace::Indexed {
            base: Box::new(PdfColorSpace::Rgb),
            hival: 1,
            lookup: vec![255, 0, 0, 0, 0, 255],
        },
    );
    resources
        .color_spaces
        .insert(b"Icc".to_vec(), PdfColorSpace::Gray);
    let content =
        b"/CS1 cs 1 0 0 sc /CS2 CS 0 0 0 1 SC /Idx cs 1 sc /Icc CS 0.5 SCN 0 0 10 10 re f";
    let source = lower_with_provider(content, &resources).expect("lower").0;
    assert!(source.contains("1 0 0 setfillrgbcolor"), "{source}");
    assert!(source.contains("0 0 0 1 setstrokecmykcolor"), "{source}");
    assert!(source.contains("0 0 1 setfillrgbcolor"), "{source}");
    assert!(source.contains("0.5 setstrokegray"), "{source}");
    let vm = run_source(&source);
    let names = opcode_names(&vm);
    assert!(names.contains(&"set_fill_color"));
    assert!(names.contains(&"set_stroke_color"));
    assert!(names.contains(&"rect"));
    assert!(names.contains(&"fill"));
}

#[test]
fn ext_gstate_emits_line_and_dash_operators_and_keeps_alpha_parseable() {
    let mut resources = super::super::pdf_resources::ResourceMaps::default();
    resources.ext_gstates.insert(
        b"GS1".to_vec(),
        ExtGState {
            line_width: Some(2.5),
            line_cap: Some(1.0),
            line_join: Some(2.0),
            miter_limit: Some(8.0),
            dash: Some((vec![3.0, 1.0], 0.5)),
            overprint: Some(true),
            fill_alpha: Some(0.5),
            stroke_alpha: Some(0.25),
            blend_mode: Some(b"Multiply".to_vec()),
            unsupported_soft_mask: false,
        },
    );
    let source = lower_with_provider(b"/GS1 gs 0 0 m 10 10 l S", &resources)
        .expect("lower")
        .0;
    assert!(source.contains("2.5 setlinewidth"), "{source}");
    assert!(source.contains("1 setlinecap"), "{source}");
    assert!(source.contains("2 setlinejoin"), "{source}");
    assert!(source.contains("8 setmiterlimit"), "{source}");
    assert!(source.contains("[3 1 ] 0.5 setdash"), "{source}");
    assert!(source.contains("true setoverprint"), "{source}");
    assert!(source.contains("0.5 setfillalpha"), "{source}");
    assert!(source.contains("0.25 setstrokealpha"), "{source}");
    assert!(source.contains("1 setblendmode"), "{source}");
    let vm = run_source(&source);
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::LineWidth),
        2.5
    );
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::LineCap), 1.0);
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::DashCount), 2.0);
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::FillAlpha),
        0.5
    );
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::StrokeAlpha),
        0.25
    );
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::BlendMode), 1.0);
    let names = opcode_names(&vm);
    assert_eq!(
        names,
        vec![
            "set_line_width",
            "set_line_cap",
            "set_line_join",
            "set_miter_limit",
            "set_dash",
            "set_overprint",
            "moveto",
            "lineto",
            "stroke",
        ]
    );
}

#[test]
fn text_render_mode_lowers_to_its_operator() {
    let source = lower_pdf_content_to_ps(b"BT 3 Tr 0 0 Td ET").expect("lower Tr");
    assert!(source.contains("3 settextrendermode"), "{source}");
    let vm = run_source(&source);
    assert_eq!(
        vm.read_host(crate::ps_vm::HostRegister::TextRenderMode),
        3.0
    );
    let names = opcode_names(&vm);
    assert!(!names.contains(&"show_text"));
}

#[test]
fn form_xobject_is_inlined_between_implicit_save_and_restore() {
    let mut resources = super::super::pdf_resources::ResourceMaps::default();
    let mut inner = super::super::pdf_resources::ResourceMaps::default();
    inner
        .color_spaces
        .insert(b"CS".to_vec(), PdfColorSpace::Rgb);
    resources.forms.insert(
        b"Fm1".to_vec(),
        PdfForm {
            content: b"/CS cs 1 0 0 sc 1 1 3 3 re f".to_vec(),
            matrix: Some([2.0, 0.0, 0.0, 2.0, 5.0, 6.0]),
            resources: inner,
            bbox: Some([0.0, 0.0, 10.0, 20.0]),
            raw_resources: None,
        },
    );
    let source = lower_with_provider(b"/Fm1 Do", &resources)
        .expect("lower")
        .0;
    assert!(source.starts_with("gsave\n"), "{source}");
    assert!(source.contains("2 0 0 2 5 6 concat"), "{source}");
    assert!(source.contains("0 0 10 20 rect clip newpath"), "{source}");
    assert!(source.contains("1 0 0 setfillrgbcolor"), "{source}");
    assert!(source.trim_end().ends_with("grestore"), "{source}");
    let vm = run_source(&source);
    let names = opcode_names(&vm);
    assert_eq!(
        names,
        vec![
            "save_state",
            "concat",
            "rect",
            "clip",
            "newpath",
            "set_fill_color_space",
            "set_fill_color",
            "rect",
            "fill",
            "restore_state",
        ]
    );
}

#[test]
fn pdf_page_resources_resolve_icc_colour_space_extgstate_and_form() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS1 cs 1 0 0 sc /GS1 gs /Fm1 Do /Im1 Do 0 0 10 10 re f".to_vec(),
    ));
    let icc = Stream::new(dictionary! { "N" => 3 }, Vec::new());
    let icc_object = Object::Array(vec![Object::Name("ICCBased".into()), Object::Stream(icc)]);
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 4.into(), 4.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 2.into(), 2.into()],
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! { "FCS" => "DeviceCMYK" }
            },
        },
        b"/FCS cs 0 0 0 1 sc 0 0 4 4 re f".to_vec(),
    ));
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
    let resources = dictionary! {
        "ColorSpace" => dictionary! { "CS1" => icc_object },
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "LW" => 2,
                "LC" => 1,
                "LJ" => 1,
                "D" => vec![vec![3.into(), 1.into()].into(), 0.into()],
            }
        },
        "XObject" => dictionary! { "Fm1" => form_id, "Im1" => image_id },
    };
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

    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("pdf page content");
    assert_eq!(content.images().len(), 1);
    let bytes = content.encode().expect("encode page content");
    let decoded = PageContent::decode(&bytes).expect("decode page content");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore page content");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    let names: Vec<&str> = commands
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    let fill_colors: Vec<&HostCommand> = names
        .iter()
        .zip(commands.iter())
        .filter_map(|(name, command)| (*name == "set_fill_color").then_some(command))
        .collect();
    assert_eq!(fill_colors.len(), 2);
    assert_eq!(
        fill_colors[0].args[..4],
        [crate::ps_vm::COLOR_SPACE_RGB, 1.0, 0.0, 0.0]
    );
    assert_eq!(
        fill_colors[1].args[..5],
        [crate::ps_vm::COLOR_SPACE_CMYK, 0.0, 0.0, 0.0, 1.0]
    );
    assert!(names.contains(&"set_line_width"));
    assert!(names.contains(&"set_line_cap"));
    assert!(names.contains(&"set_line_join"));
    assert!(names.contains(&"set_dash"));
    assert!(names.contains(&"show_image"));
    assert!(names.contains(&"save_state"));
    assert!(names.contains(&"restore_state"));
    assert_eq!(vm.read_context(crate::ps_vm::ContextRegister::FillRed), 1.0);
    assert_eq!(
        vm.read_context(crate::ps_vm::ContextRegister::LineWidth),
        2.0
    );
    assert_eq!(vm.read_host(crate::ps_vm::HostRegister::FillCyan), 0.0);
}

#[test]
fn unresolved_resource_colour_space_rejects_the_page() {
    assert!(lower_pdf_content_to_ps(b"/Missing cs 0 0 0 sc 0 0 m 1 1 l S").is_err());
}

#[test]
fn lab_separation_and_device_n_resolve_to_device_components() {
    let document = torcular_syntax::Document::with_version("1.7");
    let lab = Object::Array(vec![
        Object::Name("Lab".into()),
        Object::Dictionary(dictionary! {
            "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
            "Range" => vec![
                (-100).into(),
                100.into(),
                (-100).into(),
                100.into()
            ],
        }),
    ]);
    let lab_space = resolve_color_space(&document, &lab, 0).expect("Lab space");
    assert!(matches!(lab_space, PdfColorSpace::Lab));
    let (space, components) = lab_space
        .resolve(&[50.0, 0.0, 0.0])
        .expect("Lab resolves to RGB");
    assert!(matches!(space, PdfColorSpace::Rgb));
    let expected = crate::interp::lab_to_rgba(&[50.0, 0.0, 0.0]);
    for (got, want) in components.iter().zip(expected.iter().take(3)) {
        assert!((got - want).abs() < 1e-5, "{got} vs {want}");
    }

    let separation = Object::Array(vec![
        Object::Name("Separation".into()),
        Object::Name("Spot".into()),
        Object::Name("DeviceCMYK".into()),
        Object::Dictionary(dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => vec![1.into(), 0.into(), 0.into(), 0.into()],
            "N" => 1,
        }),
    ]);
    let separation_space =
        resolve_color_space(&document, &separation, 0).expect("Separation space");
    assert_eq!(separation_space.components(), 1);
    let (space, components) = separation_space
        .resolve(&[0.5])
        .expect("Separation alternate resolves");
    assert!(matches!(space, PdfColorSpace::Cmyk));
    assert_eq!(components, vec![0.5, 0.0, 0.0, 0.0]);

    let mut document = torcular_syntax::Document::with_version("1.7");
    let function_id = document.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 4,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Range" => vec![
                0.into(),
                1.into(),
                0.into(),
                1.into(),
                0.into(),
                1.into(),
                0.into(),
                1.into()
            ],
        },
        b"{ pop pop 0.25 0.5 0.25 0.5 }".to_vec(),
    ));
    let device_n = Object::Array(vec![
        Object::Name("DeviceN".into()),
        Object::Array(vec![
            Object::Name("Cyan".into()),
            Object::Name("Magenta".into()),
        ]),
        Object::Name("DeviceCMYK".into()),
        Object::Reference(function_id),
    ]);
    let device_n_space = resolve_color_space(&document, &device_n, 0).expect("DeviceN space");
    assert_eq!(device_n_space.components(), 2);
    let (space, components) = device_n_space
        .resolve(&[0.25, 0.75])
        .expect("DeviceN alternate resolves");
    assert!(matches!(space, PdfColorSpace::Cmyk));
    assert_eq!(components, vec![0.25, 0.5, 0.25, 0.5]);
}

#[test]
fn extgstate_fill_overprint_is_not_masked_by_false_stroke_overprint() {
    use super::super::pdf_resources::parse_ext_gstate;
    let document = torcular_syntax::Document::with_version("1.7");
    let object = Object::Dictionary(dictionary! { "OP" => false, "op" => true });
    assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(true));
    let object = Object::Dictionary(dictionary! { "OP" => true, "op" => false });
    assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(true));
    let object = Object::Dictionary(dictionary! { "OP" => false, "op" => false });
    assert_eq!(parse_ext_gstate(&document, &object).overprint, Some(false));
}

#[test]
fn inline_images_raw_flate_dct_jpx_and_indexed_register_and_emit_show_image() {
    let resources = super::super::pdf_resources::ResourceMaps::default();

    let raw = lower_full(
        b"q 10 0 0 10 5 6 cm BI /W 1 /H 1 /BPC 8 /CS /RGB ID \xff\x00\x00 EI Q",
        &resources,
        1,
        None,
    )
    .expect("raw inline image");
    assert_eq!(raw.images.len(), 1);
    let (id, spec) = &raw.images[0];
    assert_eq!(*id, 1);
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
    assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(spec.data, vec![255, 0, 0]);
    let low_level_vm = run_source(&raw.source);
    let names = opcode_names(&low_level_vm);
    assert_eq!(
        names,
        vec!["save_state", "concat", "show_image", "restore_state"]
    );
    let show = low_level_vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("show_image"))
        .expect("show_image command");
    assert_eq!(show.args[0], 1.0);
    assert_eq!(show.args[1..7], [10.0, 0.0, 0.0, 10.0, 5.0, 6.0]);

    let flate = lower_full(
            b"BI /W 2 /H 1 /BPC 8 /CS /G /F /Fl ID \x78\x01\x01\x02\x00\xfd\xff\x80\xff\x02\x01\x01\x80 EI",
            &resources,
            1,
            None,
        )
        .expect("flate inline image");
    assert_eq!(flate.images.len(), 1);
    assert_eq!(flate.images[0].1.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(flate.images[0].1.data, vec![128, 255]);

    let dct = lower_full(
        b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /DCT ID \xff\xd8\xff\xd9 EI",
        &resources,
        1,
        None,
    )
    .expect("dct inline image");
    assert_eq!(dct.images.len(), 1);
    assert_eq!(dct.images[0].1.filter, crate::ps_vm::ImageFilter::Dct);
    assert_eq!(dct.images[0].1.components, 3);
    assert_eq!(dct.images[0].1.data, vec![0xff, 0xd8, 0xff, 0xd9]);

    let jpx = lower_full(
        b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /JPX ID \x00\x00\x00\x0c\x6a\x50\x00 EI",
        &resources,
        1,
        None,
    )
    .expect("jpx inline image");
    assert_eq!(jpx.images.len(), 1);
    assert_eq!(jpx.images[0].1.filter, crate::ps_vm::ImageFilter::Jpx);
    assert_eq!(jpx.images[0].1.components, 3);
    assert_eq!(
        jpx.images[0].1.data,
        vec![0x00, 0x00, 0x00, 0x0c, 0x6a, 0x50, 0x00]
    );

    let indexed = lower_full(
        b"BI /W 2 /H 1 /BPC 8 /CS [/Indexed /RGB 1 <FF00000000FF>] ID \x00\x01 EI",
        &resources,
        1,
        None,
    )
    .expect("indexed inline image");
    assert_eq!(indexed.images.len(), 1);
    assert_eq!(indexed.images[0].1.components, 3);
    assert_eq!(indexed.images[0].1.data, vec![255, 0, 0, 0, 0, 255]);
}

#[test]
fn inline_image_uses_resource_colour_space_name() {
    let mut resources = super::super::pdf_resources::ResourceMaps::default();
    resources
        .color_spaces
        .insert(b"CS1".to_vec(), PdfColorSpace::Rgb);
    let lowered = lower_full(
        b"BI /W 1 /H 1 /BPC 8 /CS /CS1 ID \x00\xff\x00 EI",
        &resources,
        1,
        None,
    )
    .expect("inline image with resource colour space");
    assert_eq!(lowered.images.len(), 1);
    let spec = &lowered.images[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
    assert_eq!(spec.data, vec![0, 255, 0]);
}

#[test]
fn pdf_page_content_registers_inline_and_xobject_image_ids_without_collision() {
    let (document, page_id) = {
        let mut document = torcular_syntax::Document::with_version("1.7");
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
            vec![64],
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BI /W 1 /H 1 /BPC 8 /CS /G ID \x80 EI /Im1 Do".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => image_id } },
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
    };
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("page content");
    assert_eq!(content.images().len(), 2);
    let mut ids: Vec<u32> = content.images().iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
    let bytes = content.encode().expect("encode");
    let decoded = PageContent::decode(&bytes).expect("decode");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let show_ids: Vec<u32> = vm
        .host_commands()
        .iter()
        .filter(|command| command.opcode_name() == Some("show_image"))
        .map(|command| command.args[0] as u32)
        .collect();
    assert_eq!(show_ids.len(), 2);
    let mut sorted = show_ids.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![1, 2]);
}

#[test]
fn xobject_image_resolves_resource_colour_space_and_icc_components() {
    let icc = Stream::new(dictionary! { "N" => 3 }, Vec::new());
    let icc_object = Object::Array(vec![Object::Name("ICCBased".into()), Object::Stream(icc)]);
    let (document, page_id) = {
        let mut document = torcular_syntax::Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "CS1",
                "BitsPerComponent" => 8,
            },
            vec![10, 20, 30],
        ));
        let content_id = document.add_object(Stream::new(dictionary! {}, b"/Im1 Do".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! { "CS1" => icc_object },
                "XObject" => dictionary! { "Im1" => image_id },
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
    };
    let (resources, _, images) = build_page_resources(&document, page_id);
    assert!(resources.images.contains_key(b"Im1".as_slice()));
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].1.components, 3);
    assert_eq!(images[0].1.data, vec![10, 20, 30]);
}

struct FakeRasterizer {
    result: Option<(u32, u32, Vec<u8>)>,
}

impl torcular_display::ImageRasterizer for FakeRasterizer {
    fn decode(
        &self,
        image: &torcular_display::ImageData,
        _intent: u8,
        _bpc: torcular_display::Bpc,
    ) -> Option<(u32, u32, Vec<u8>)> {
        assert_eq!((image.width, image.height), (2, 2));
        self.result.clone()
    }
}

fn dct_page_document() -> (torcular_syntax::Document, ObjectId) {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 2,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        vec![0xff, 0xd8, 0xff, 0xd9],
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Im1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => image_id } },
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
fn rasterizer_page_content_predecodes_xobject_images_to_raw_rgba() {
    let (document, page_id) = dct_page_document();
    let rgba: Vec<u8> = (1..=24).collect();
    let rasterizer = FakeRasterizer {
        result: Some((3, 2, rgba.clone())),
    };
    let content = pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("rasterized page content");
    assert_eq!(content.images().len(), 1);
    let spec = &content.images()[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (3, 2, 4));
    assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(spec.data, rgba);
}

#[test]
fn rasterizer_page_content_falls_back_to_compressed_spec_on_decode_failure() {
    let (document, page_id) = dct_page_document();
    let rasterizer = FakeRasterizer { result: None };
    let content = pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("fallback page content");
    assert_eq!(content.images().len(), 1);
    let spec = &content.images()[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (2, 2, 3));
    assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Dct);
    assert_eq!(spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);

    let plain = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("plain page content");
    let plain_spec = &plain.images()[0].1;
    assert_eq!(plain_spec.filter, crate::ps_vm::ImageFilter::Dct);
    assert_eq!(plain_spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);
}

#[test]
fn xobject_indexed_and_lab_images_convert_to_device_samples() {
    let indexed = Object::Array(vec![
        Object::Name("Indexed".into()),
        Object::Name("DeviceRGB".into()),
        Object::Integer(1),
        Object::string_literal(vec![255, 0, 0, 0, 0, 255]),
    ]);
    let lab = Object::Array(vec![
        Object::Name("Lab".into()),
        Object::Dictionary(dictionary! {
            "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
            "Range" => vec![
                (-100).into(),
                100.into(),
                (-100).into(),
                100.into()
            ],
        }),
    ]);
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let indexed_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 1,
            "ColorSpace" => "CSIdx",
            "BitsPerComponent" => 8,
        },
        vec![0, 1],
    ));
    let lab_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "ColorSpace" => "CSLab",
            "BitsPerComponent" => 8,
        },
        vec![255, 0, 0],
    ));
    let content_id =
        document.add_object(Stream::new(dictionary! {}, b"/ImIdx Do /ImLab Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "ColorSpace" => dictionary! { "CSIdx" => indexed, "CSLab" => lab },
            "XObject" => dictionary! { "ImIdx" => indexed_id, "ImLab" => lab_id },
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

    let (resources, _, images) = build_page_resources(&document, page_id);
    let indexed_spec = &images
        .iter()
        .find(|(id, _)| Some(id) == resources.images.get(b"ImIdx".as_slice()))
        .expect("indexed image")
        .1;
    assert_eq!(
        (
            indexed_spec.width,
            indexed_spec.height,
            indexed_spec.components
        ),
        (2, 1, 3)
    );
    assert_eq!(indexed_spec.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(indexed_spec.data, vec![255, 0, 0, 0, 0, 255]);

    let lab_spec = &images
        .iter()
        .find(|(id, _)| Some(id) == resources.images.get(b"ImLab".as_slice()))
        .expect("lab image")
        .1;
    let expected_rgba = crate::interp::lab_to_rgba(&[100.0, -128.0, -128.0]);
    let expected: Vec<u8> = expected_rgba
        .iter()
        .take(3)
        .map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect();
    assert_eq!(
        (lab_spec.width, lab_spec.height, lab_spec.components),
        (1, 1, 3)
    );
    assert_eq!(lab_spec.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(lab_spec.data, expected);
}
#[derive(Default)]
struct InlineFakeRasterizer {
    result: Option<(u32, u32, Vec<u8>)>,
    seen: std::cell::RefCell<Vec<(u32, u32, u8, bool, torcular_display::ImageColorSpace)>>,
}

impl torcular_display::ImageRasterizer for InlineFakeRasterizer {
    fn decode(
        &self,
        image: &torcular_display::ImageData,
        _intent: u8,
        _bpc: torcular_display::Bpc,
    ) -> Option<(u32, u32, Vec<u8>)> {
        self.seen.borrow_mut().push((
            image.width,
            image.height,
            image.bits_per_component,
            image.image_mask,
            image.color_space,
        ));
        self.result.clone()
    }
}

fn inline_page_document(content: Vec<u8>) -> (torcular_syntax::Document, ObjectId) {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, content));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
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
fn rasterizer_decodes_inline_terminal_codecs_to_raw_rgba() {
    let content = b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /DCT ID \xff\xd8\xff\xd9 EI".to_vec();
    let (document, page_id) = inline_page_document(content);
    let rgba: Vec<u8> = (1..=4).collect();
    let rasterizer = InlineFakeRasterizer {
        result: Some((1, 1, rgba.clone())),
        ..Default::default()
    };
    let page = pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("rasterized inline page");
    assert_eq!(page.images().len(), 1);
    let spec = &page.images()[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 4));
    assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
    assert_eq!(spec.data, rgba);
    let seen = rasterizer.seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].0, seen[0].1, seen[0].2, seen[0].3),
        (1, 1, 8, false)
    );

    let plain = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("plain inline page");
    let plain_spec = &plain.images()[0].1;
    assert_eq!(plain_spec.filter, crate::ps_vm::ImageFilter::Dct);
    assert_eq!(plain_spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);
}

#[test]
fn rasterizer_decodes_inline_image_masks_and_low_bit_depth_samples() {
    let content =
        b"BI /W 2 /H 2 /BPC 1 /IM true ID \x00\x00 EI BI /W 2 /H 2 /BPC 4 /CS /G ID \x00\x00 EI"
            .to_vec();
    let (document, page_id) = inline_page_document(content);
    let rgba: Vec<u8> = (1..=16).collect();
    let rasterizer = InlineFakeRasterizer {
        result: Some((2, 2, rgba.clone())),
        ..Default::default()
    };
    let page = pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("rasterized mask/low-bpc page");
    assert_eq!(page.images().len(), 2);
    for (_, spec) in page.images() {
        assert_eq!((spec.width, spec.height, spec.components), (2, 2, 4));
        assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Raw);
        assert_eq!(spec.data, rgba);
    }
    let seen = rasterizer.seen.borrow();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].3, "first inline image is a mask: {:?}", seen[0]);
    assert_eq!(
        (seen[0].2, seen[0].4),
        (1, torcular_display::ImageColorSpace::Gray)
    );
    assert!(
        !seen[1].3,
        "second inline image is not a mask: {:?}",
        seen[1]
    );
    assert_eq!(
        (seen[1].2, seen[1].4),
        (4, torcular_display::ImageColorSpace::Gray)
    );
}

#[test]
fn rasterizer_inline_failure_falls_back_to_existing_inline_spec() {
    let content = b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /DCT ID \xff\xd8\xff\xd9 EI".to_vec();
    let (document, page_id) = inline_page_document(content);
    let rasterizer = InlineFakeRasterizer {
        result: None,
        ..Default::default()
    };
    let page = pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("fallback inline page");
    assert_eq!(page.images().len(), 1);
    let spec = &page.images()[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
    assert_eq!(spec.filter, crate::ps_vm::ImageFilter::Dct);
    assert_eq!(spec.data, vec![0xff, 0xd8, 0xff, 0xd9]);
}

#[test]
fn rasterizer_inline_inside_form_uses_form_resource_scope() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 4.into(), 4.into()],
            "Resources" => dictionary! {
                "ColorSpace" => dictionary! { "FCS" => "DeviceGray" }
            },
        },
        b"BI /W 1 /H 1 /BPC 8 /CS /FCS ID \x80 EI".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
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

    let rgba = vec![1u8, 2, 3, 4];
    let rasterizer = InlineFakeRasterizer {
        result: Some((1, 1, rgba)),
        ..Default::default()
    };
    pdf_page_content_with_rasterizer(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
        &rasterizer,
    )
    .expect("rasterized form inline page");
    let seen = rasterizer.seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].4, torcular_display::ImageColorSpace::Gray);
}

#[test]
fn inline_device_abbreviation_is_not_shadowed_by_a_resource_name() {
    let mut resources = super::super::pdf_resources::ResourceMaps::default();
    resources
        .color_spaces
        .insert(b"RGB".to_vec(), PdfColorSpace::Gray);
    let lowered = lower_full(
        b"BI /W 1 /H 1 /BPC 8 /CS /RGB ID \xff\x00\x00 EI",
        &resources,
        1,
        None,
    )
    .expect("inline device abbreviation");
    assert_eq!(lowered.images.len(), 1);
    let spec = &lowered.images[0].1;
    assert_eq!((spec.width, spec.height, spec.components), (1, 1, 3));
    assert_eq!(spec.data, vec![255, 0, 0]);
}

#[test]
fn pdf_cid_font_metrics_and_two_byte_show() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let descendant_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "TestCID",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Identity",
            "Supplement" => 0,
        },
        "DW" => 1000,
        "W" => vec![
            Object::Integer(1),
            Object::Array(vec![Object::Integer(500)]),
        ],
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "TestCID",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf <0001> Tj ET".to_vec(),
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
    .expect("CID page content");
    let metrics = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .map(|(_, metrics)| metrics)
        .expect("CID font metrics");
    assert_eq!(metrics.code_bytes(), 2);
    assert_eq!(metrics.widths.len(), 65536);
    assert!((metrics.width(1) - 0.5).abs() < 1e-4);
    assert!((metrics.width(2) - 1.0).abs() < 1e-4);

    let bytes = page.encode().expect("encode CID page");
    let decoded = PageContent::decode(&bytes).expect("decode CID page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore CID page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].opcode_name(), Some("show_text"));
    assert_eq!(commands[0].args[0], 1.0);
    assert_eq!(commands[0].args[7], 1.0);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixE) - 5.0).abs() < 1e-4);
}

#[test]
fn pdf_vertical_cid_font_uses_vertical_advance() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let descendant_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "TestCIDV",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Identity",
            "Supplement" => 0,
        },
        "DW" => 1000,
        "DW2" => vec![Object::Integer(880), Object::Integer(-1000)],
        "W" => vec![
            Object::Integer(1),
            Object::Array(vec![Object::Integer(500)]),
        ],
        "W2" => vec![
            Object::Integer(1),
            Object::Array(vec![
                Object::Integer(-1000),
                Object::Integer(250),
                Object::Integer(750),
            ]),
        ],
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "TestCIDV",
        "Encoding" => "Identity-V",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf <0001> Tj ET".to_vec(),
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
    .expect("vertical CID page content");
    let metrics = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .map(|(_, metrics)| metrics)
        .expect("vertical CID font metrics");
    assert!(metrics.is_vertical());
    assert_eq!(metrics.code_bytes(), 2);
    assert!((metrics.width(1) - -1.0).abs() < 1e-4);

    let bytes = page.encode().expect("encode vertical page");
    let decoded = PageContent::decode(&bytes).expect("decode vertical page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore vertical page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].args[7], 1.0);
    assert!((commands[0].args[5] - -2.5).abs() < 1e-4);
    assert!((commands[0].args[6] - -7.5).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixE) - 0.0).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixF) - -10.0).abs() < 1e-4);
}

#[test]
fn pdf_shift_jis_font_lowers_mixed_one_and_two_byte_codes() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let descendant_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "TestRKSJ",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Japan1",
            "Supplement" => 6,
        },
        "DW" => 1000,
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "TestRKSJ",
        "Encoding" => "90ms-RKSJ-H",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf <82A041> Tj ET".to_vec(),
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
    .expect("shift-jis CID page content");
    let metrics = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .map(|(_, metrics)| metrics)
        .expect("shift-jis metrics");
    assert_eq!(metrics.code_bytes(), 3);
    assert!(!metrics.is_vertical());
    assert_eq!(metrics.widths.len(), 65536);

    let bytes = page.encode().expect("encode shift-jis page");
    let decoded = PageContent::decode(&bytes).expect("decode shift-jis page");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore shift-jis page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].args[7], 0x82a0 as f32);
    assert_eq!(commands[1].args[7], 0x0041 as f32);
    assert!((commands[1].args[5] - 10.0).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixE) - 20.0).abs() < 1e-4);
}

#[test]
fn pdf_embedded_cmap_codespaces_split_mixed_three_byte_codes() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
3 begincodespacerange
<00> <7F>
<8000> <FFFF>
<810000> <81FFFF>
endcodespacerange
3 begincidchar
<41> 5
<8001> 10
<810203> 12
endcidchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end"
    .to_vec();
    let encoding_id = document.add_object(Stream::new(dictionary! {}, cmap));
    let descendant_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "TestMixedCMap",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Identity",
            "Supplement" => 0,
        },
        "DW" => 1000,
        "W" => vec![
            Object::Integer(5),
            Object::Array(vec![Object::Integer(500)]),
            Object::Integer(10),
            Object::Array(vec![Object::Integer(600)]),
            Object::Integer(12),
            Object::Array(vec![Object::Integer(800)]),
        ],
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "TestMixedCMap",
        "Encoding" => Object::Reference(encoding_id),
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf <418001810203> Tj ET".to_vec(),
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
    .expect("embedded CMap page content");
    let metrics = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .map(|(_, metrics)| metrics)
        .expect("embedded CMap font metrics");
    assert_eq!(
        metrics.codespaces,
        vec![
            crate::ps_vm::CodespaceRange::new(0x00, 0x7f, 1),
            crate::ps_vm::CodespaceRange::new(0x8000, 0xffff, 2),
            crate::ps_vm::CodespaceRange::new(0x810000, 0x81ffff, 3),
        ]
    );
    assert!(metrics.widths.is_empty());
    assert!((metrics.width_for_code(0x41) - 0.5).abs() < 1e-6);
    assert!((metrics.width_for_code(0x8001) - 0.6).abs() < 1e-6);
    assert!((metrics.width_for_code(0x810203) - 0.8).abs() < 1e-6);
    assert!((metrics.width_for_code(0x99) - 1.0).abs() < 1e-6);

    let bytes = page.encode().expect("encode embedded CMap page");
    let decoded = PageContent::decode(&bytes).expect("decode embedded CMap page");
    assert_eq!(decoded.fonts(), page.fonts());
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore embedded CMap page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0].args[7] as u32, 0x41);
    assert_eq!(commands[1].args[7] as u32, 0x8001);
    assert_eq!(commands[2].args[7] as u32, 0x810203);
    assert!((commands[0].args[5] - 0.0).abs() < 1e-4);
    assert!((commands[1].args[5] - 5.0).abs() < 1e-4);
    assert!((commands[2].args[5] - 11.0).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixE) - 19.0).abs() < 1e-4);
}

#[test]
fn pdf_vertical_cid_font_uses_w2_origins_and_dw2_default() {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let descendant_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "TestCIDVOrigins",
        "CIDSystemInfo" => dictionary! {
            "Registry" => "Adobe",
            "Ordering" => "Identity",
            "Supplement" => 0,
        },
        "DW" => 1000,
        "DW2" => vec![Object::Integer(900), Object::Integer(-1000)],
        "W" => vec![
            Object::Integer(1),
            Object::Array(vec![Object::Integer(500)]),
            Object::Integer(2),
            Object::Array(vec![Object::Integer(700)]),
        ],
        "W2" => vec![
            Object::Integer(1),
            Object::Array(vec![
                Object::Integer(-1000),
                Object::Integer(250),
                Object::Integer(750),
            ]),
        ],
    });
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "TestCIDVOrigins",
        "Encoding" => "Identity-V",
        "DescendantFonts" => vec![Object::Reference(descendant_id)],
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf <00010002> Tj ET".to_vec(),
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
    .expect("vertical origin page content");
    let metrics = page
        .fonts()
        .iter()
        .find(|(id, _)| *id == 1)
        .map(|(_, metrics)| metrics)
        .expect("vertical origin metrics");
    assert_eq!(metrics.vertical_origin(1), (0.25, 0.75));
    let (default_x, default_y) = metrics.vertical_origin(2);
    assert!((default_x - 0.35).abs() < 1e-6);
    assert!((default_y - 0.9).abs() < 1e-6);
    assert!((metrics.width_for_code(1) - -1.0).abs() < 1e-6);
    assert!((metrics.width_for_code(2) - -1.0).abs() < 1e-6);

    let bytes = page.encode().expect("encode vertical origin page");
    let decoded = PageContent::decode(&bytes).expect("decode vertical origin page");
    assert_eq!(decoded.fonts(), page.fonts());
    let mut vm = Vm::<()>::default();
    decoded
        .restore_vm(&mut vm)
        .expect("restore vertical origin page");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].args[7] as u32, 1);
    assert_eq!(commands[1].args[7] as u32, 2);
    assert!((commands[0].args[5] - -2.5).abs() < 1e-4);
    assert!((commands[0].args[6] - -7.5).abs() < 1e-4);
    assert!((commands[1].args[5] - -3.5).abs() < 1e-4);
    assert!((commands[1].args[6] - -19.0).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixE) - 0.0).abs() < 1e-4);
    assert!((vm.read_host(crate::ps_vm::HostRegister::TextMatrixF) - -20.0).abs() < 1e-4);
}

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

#[test]
fn pdf_shading_resources_parse_axial_radial_patterns_and_reject_unsupported() {
    use super::super::pdf_resources::{PdfPatternResource, PdfShadingResource};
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
    assert_eq!(bytes[4], 9);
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
