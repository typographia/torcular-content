use super::*;
use crate::ps_vm::{compile_program, parse_ps_program};
use torcular_display::ClipPoint;
use torcular_syntax::lopdf::{dictionary, Stream};

#[test]
fn layout_page_from_vm_content_records_show_text_glyphs() {
    let mut vm = Vm::<()>::default();
    let mut metrics = FontMetrics::new_with_code_bytes(vec![0.0; 128], 0.5, 1);
    metrics.widths[0x48] = 0.7;
    metrics.widths[0x69] = 0.3;
    let metrics = metrics.with_text_map(vec![(0x48, "H".to_string()), (0x69, "i".to_string())]);
    vm.define_font(1, metrics);
    let program = compile_program(
        &parse_ps_program("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (Hi) show")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let page = layout_page_from_page_content(&content).expect("layout page");
    assert_eq!(page.glyphs.len(), 2);
    let texts: Vec<char> = (0..page.glyphs.len())
        .filter_map(|index| page.glyph(index).and_then(|view| view.glyph.text.as_char()))
        .collect();
    assert_eq!(texts, vec!['H', 'i']);
    let first = page.glyph(0).expect("first glyph");
    assert_eq!(first.origin, Point::new(10_000_000, 20_000_000));
    let second = page.glyph(1).expect("second glyph");
    assert_eq!(second.origin.x, 18_400_000);
    assert_eq!(second.origin.y, 20_000_000);
}

#[test]
fn display_list_from_vm_content_converts_transformed_path_fill() {
    let mut vm = Vm::<()>::default();
    let program = compile_program(
        &parse_ps_program("0.25 0.5 0.75 setrgbcolor 1 0 0 1 5 6 concat 0 0 10 10 rect fill")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Path {
        segments,
        fill,
        stroke,
        even_odd,
        ..
    } = &list.ops[0]
    else {
        panic!("expected a path op");
    };
    assert_eq!(segments.len(), 5);
    assert_eq!(
        segments[0],
        PathSegment::MoveTo(Point::new(5_000_000, 6_000_000))
    );
    assert_eq!(
        segments[1],
        PathSegment::LineTo(Point::new(15_000_000, 6_000_000))
    );
    assert_eq!(
        segments[3],
        PathSegment::LineTo(Point::new(5_000_000, 16_000_000))
    );
    assert_eq!(segments[4], PathSegment::Close);
    let fill = fill.expect("fill colour");
    assert!((fill[0] - 0.25).abs() < 1e-6);
    assert!((fill[1] - 0.5).abs() < 1e-6);
    assert!((fill[2] - 0.75).abs() < 1e-6);
    assert!((fill[3] - 1.0).abs() < 1e-6);
    assert!(stroke.is_none());
    assert!(!even_odd);
}

#[test]
fn display_list_from_vm_content_wraps_isolated_groups() {
    let mut vm = Vm::<()>::default();
    let program = compile_program(
        &parse_ps_program("1 begingroup 0.25 0.5 0.75 setrgbcolor 0 0 1 1 rect fill endgroup")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Group {
        isolated,
        gray,
        ops,
        blend,
        ..
    } = &list.ops[0]
    else {
        panic!("expected a group op");
    };
    assert!(isolated);
    assert!(!gray);
    assert_eq!(*blend, BlendMode::Normal);
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
}

#[test]
fn display_list_from_vm_content_wraps_clip_frames() {
    let mut vm = Vm::<()>::default();
    let program = compile_program(
        &parse_ps_program("0 0 5 5 rect clip newpath 0 0 2 2 rect fill").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Clip {
        bbox,
        even_odd,
        ops,
        ..
    } = &list.ops[0]
    else {
        panic!("expected a clip op");
    };
    assert_eq!(*bbox, Rect::new(0, 0, 5_000_000, 5_000_000));
    assert!(!even_odd);
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
}

#[test]
fn display_list_from_vm_content_converts_showimage_with_alpha_mask() {
    let mut vm = Vm::<()>::default();
    vm.define_image(
        7,
        ImageSpec {
            width: 2,
            height: 1,
            components: 3,
            filter: ImageFilter::Raw,
            data: vec![255, 0, 0, 0, 0, 255],
            alpha: Some(crate::ps_vm::ImageAlphaMask {
                kind: ImageAlphaKind::Coverage {
                    width: 2,
                    height: 1,
                    data: vec![128, 255],
                },
                matte: None,
            }),
        },
    );
    let program = compile_program(
        &parse_ps_program("0.5 setfillalpha 1 0 0 1 10 20 concat 7 showimageid").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Image {
        bbox,
        image,
        matrix,
        alpha,
        ..
    } = &list.ops[0]
    else {
        panic!("expected image op");
    };
    assert_eq!(
        *bbox,
        Rect::new(10_000_000, 20_000_000, 11_000_000, 21_000_000)
    );
    assert_eq!(*matrix, [1.0, 0.0, 0.0, 1.0, 10.0, 20.0]);
    assert_eq!(image.color_space, ImageColorSpace::Rgb);
    assert_eq!(image.filter, DisplayImageFilter::Raw);
    let smask = image.smask.as_ref().expect("coverage smask");
    assert_eq!(smask.width, 2);
    assert_eq!(smask.data.as_slice(), &[128, 255]);
    assert!((alpha - 0.5).abs() < 1e-6);
}

#[test]
fn display_list_from_vm_content_converts_show_shading() {
    let mut vm = Vm::<()>::default();
    vm.define_shading(
        3,
        VmShading {
            kind: VmShadingKind::Axial {
                start: [0.0, 0.0],
                end: [10.0, 0.0],
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: vec![(0.0, [1.0, 0.0, 0.0, 1.0]), (1.0, [0.0, 0.0, 1.0, 1.0])],
            extend: [true, true],
            background: None,
            bbox: None,
        },
    );
    let program =
        compile_program(&parse_ps_program("1 0 0 1 10 20 concat 3 showshading").expect("parse"));
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Shading { shading, alpha, .. } = &list.ops[0] else {
        panic!("expected shading op");
    };
    assert!((alpha - 1.0).abs() < 1e-6);
    match &shading.kind {
        ShadingKind::Axial { start, end } => {
            assert!((start[0] - 10_000_000.0).abs() < 1.0);
            assert!((start[1] - 20_000_000.0).abs() < 1.0);
            assert!((end[0] - 20_000_000.0).abs() < 1.0);
            assert!((end[1] - 20_000_000.0).abs() < 1.0);
        }
        other => panic!("unexpected shading kind {other:?}"),
    }
}

fn simple_mask_style() -> VmTileStyle {
    VmTileStyle {
        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        fill: [1.0, 1.0, 1.0, 3.0, 0.0, 0.0, 0.0, 0.0],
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
        text: [
            0.0, 1.0, 0.0, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
        ],
    }
}

fn simple_mask_definition() -> VmSoftMask {
    VmSoftMask {
        bbox: [0.0, 0.0, 10.0, 10.0],
        luminosity: false,
        backdrop: Some([0.0, 0.0, 0.0, 1.0]),
        transfer: None,
        commands: vec![
            VmTileCommand {
                opcode: HostCommandOpcode::Rect as u16,
                args: [0.0, 0.0, 10.0, 10.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::Fill as u16,
                args: [0.0; 8],
                style: Some(simple_mask_style()),
            },
        ],
    }
}

#[test]
fn display_list_from_vm_content_restores_mask_after_regular_groups() {
    let mut vm = Vm::<()>::default();
    vm.define_soft_mask(1, simple_mask_definition());
    let program = compile_program(
        &parse_ps_program(
            "1 setsoftmask 1 begingroup 0 0 5 5 rect fill endgroup 0 0 2 2 rect fill",
        )
        .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 2);
    let DrawOp::Group { ops, .. } = &list.ops[0] else {
        panic!("expected the group to stay unwrapped");
    };
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
    let DrawOp::SoftMask { ops, .. } = &list.ops[1] else {
        panic!("expected the invocation mask restored after the group");
    };
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
}

#[test]
fn display_list_from_vm_content_wraps_mask_only_form_groups_once() {
    let mut vm = Vm::<()>::default();
    vm.define_soft_mask(1, simple_mask_definition());
    let program = compile_program(
        &parse_ps_program(
            "1 setsoftmask 4 begingroup 0 0 5 5 rect fill endgroup 0 0 2 2 rect fill",
        )
        .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 2);
    let DrawOp::SoftMask { ops, .. } = &list.ops[0] else {
        panic!("expected mask-only group soft mask");
    };
    assert_eq!(ops.len(), 1);
    let DrawOp::Group { ops: group_ops, .. } = &ops[0] else {
        panic!("expected group inside soft mask");
    };
    assert_eq!(group_ops.len(), 1);
    assert!(matches!(group_ops[0], DrawOp::Path { .. }));
    let DrawOp::SoftMask { ops, .. } = &list.ops[1] else {
        panic!("expected the restored mask on the later mark");
    };
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
}

#[test]
fn display_list_from_vm_content_wraps_soft_masked_marks() {
    let mut vm = Vm::<()>::default();
    let style = VmTileStyle {
        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        fill: [1.0, 1.0, 1.0, 3.0, 0.0, 0.0, 0.0, 0.0],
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
        text: [
            0.0, 1.0, 0.0, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
        ],
    };
    let mask = VmSoftMask {
        bbox: [0.0, 0.0, 10.0, 10.0],
        luminosity: false,
        backdrop: Some([0.0, 0.0, 0.0, 1.0]),
        transfer: None,
        commands: vec![
            VmTileCommand {
                opcode: HostCommandOpcode::MoveTo as u16,
                args: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::LineTo as u16,
                args: [10.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::LineTo as u16,
                args: [10.0, 10.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::LineTo as u16,
                args: [0.0, 10.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::ClosePath as u16,
                args: [0.0; 8],
                style: None,
            },
            VmTileCommand {
                opcode: HostCommandOpcode::Fill as u16,
                args: [0.0; 8],
                style: Some(style),
            },
        ],
    };
    vm.define_soft_mask(1, mask);
    let program = compile_program(
        &parse_ps_program("1 setsoftmask 0 0 5 5 rect fill clearsoftmask").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::SoftMask {
        mask,
        luminance,
        backdrop,
        ops,
        ..
    } = &list.ops[0]
    else {
        panic!("expected soft mask op");
    };
    assert!(!luminance);
    assert_eq!(*backdrop, Some([0.0, 0.0, 0.0, 1.0]));
    assert_eq!(mask.ops.len(), 1);
    assert!(matches!(mask.ops[0], DrawOp::Path { .. }));
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Path { .. }));
}

#[test]
fn display_list_from_vm_content_converts_fill_shading_patterns() {
    let mut vm = Vm::<()>::default();
    vm.define_shading(
        3,
        VmShading {
            kind: VmShadingKind::Axial {
                start: [0.0, 0.0],
                end: [10.0, 0.0],
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: vec![(0.0, [1.0, 0.0, 0.0, 1.0]), (1.0, [0.0, 0.0, 1.0, 1.0])],
            extend: [true, true],
            background: None,
            bbox: None,
        },
    );
    let program = compile_program(
        &parse_ps_program("3 1 0 0 1 10 20 setfillshading 0 0 5 5 rect fill").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Clip { ops, bbox, .. } = &list.ops[0] else {
        panic!("expected shading clip op");
    };
    assert_eq!(*bbox, Rect::new(0, 0, 5_000_000, 5_000_000));
    assert_eq!(ops.len(), 1);
    let DrawOp::Shading { shading, .. } = &ops[0] else {
        panic!("expected shading child");
    };
    assert!(matches!(shading.kind, ShadingKind::Axial { .. }));
}

#[test]
fn display_list_from_vm_content_converts_tiling_pattern_fills() {
    let mut vm = Vm::<()>::default();
    let style = VmTileStyle {
        ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        fill: [0.0, 0.0, 1.0, 3.0, 0.0, 0.0, 0.0, 0.0],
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
        text: [
            0.0, 1.0, 0.0, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
        ],
    };
    vm.define_pattern(
        4,
        VmPattern {
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            bbox: [0.0, 0.0, 2.0, 2.0],
            x_step: 2.0,
            y_step: 2.0,
            colored: true,
            commands: vec![
                VmTileCommand {
                    opcode: HostCommandOpcode::Rect as u16,
                    args: [0.0, 0.0, 2.0, 2.0, 0.0, 0.0, 0.0, 0.0],
                    style: None,
                },
                VmTileCommand {
                    opcode: HostCommandOpcode::Fill as u16,
                    args: [0.0; 8],
                    style: Some(style),
                },
            ],
        },
    );
    let program = compile_program(
        &parse_ps_program("4 1 0 0 1 10 20 setfillpattern 0 0 5 5 rect fill").expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Clip { ops, bbox, .. } = &list.ops[0] else {
        panic!("expected tiling pattern clip op");
    };
    assert_eq!(*bbox, Rect::new(0, 0, 5_000_000, 5_000_000));
    assert_eq!(ops.len(), 1);
    let DrawOp::TilingPattern {
        pattern,
        tint,
        alpha,
        ..
    } = &ops[0]
    else {
        panic!("expected tiling pattern child");
    };
    assert!(pattern.colored);
    assert!(tint.is_none());
    assert!((alpha - 1.0).abs() < 1e-6);
    assert_eq!(pattern.cell.ops.len(), 1);
    let DrawOp::Path { bbox, .. } = &pattern.cell.ops[0] else {
        panic!("expected cell path");
    };
    assert_eq!(
        *bbox,
        Rect::new(10_000_000, 20_000_000, 12_000_000, 22_000_000)
    );
}

#[test]
fn display_list_from_vm_content_converts_stroke_shading_patterns() {
    let mut vm = Vm::<()>::default();
    vm.define_shading(
        3,
        VmShading {
            kind: VmShadingKind::Axial {
                start: [0.0, 0.0],
                end: [10.0, 0.0],
            },
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            stops: vec![(0.0, [1.0, 0.0, 0.0, 1.0]), (1.0, [0.0, 0.0, 1.0, 1.0])],
            extend: [true, true],
            background: None,
            bbox: None,
        },
    );
    let program = compile_program(
        &parse_ps_program("2 setlinewidth 3 1 0 0 1 0 0 setstrokeshading 0 0 10 10 rect stroke")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 1);
    let DrawOp::Clip { stroke, ops, .. } = &list.ops[0] else {
        panic!("expected stroke pattern clip");
    };
    let stroke = stroke.as_ref().expect("stroke band clip");
    assert!((stroke.width - 2.0).abs() < 1e-6);
    assert_eq!(ops.len(), 1);
    assert!(matches!(ops[0], DrawOp::Shading { .. }));
}

#[test]
fn display_list_from_vm_content_rejects_text_without_registered_font() {
    let mut vm = Vm::<()>::default();
    let program = compile_program(
        &parse_ps_program("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (A) show")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let error = display_list_from_page_content(&content).expect_err("missing font");
    assert!(error.contains("ShowText"), "{error}");
    assert!(error.contains("not registered"), "{error}");
}

#[test]
fn display_list_from_vm_content_rejects_unsupported_font_program_format() {
    let mut vm = Vm::<()>::default();
    let metrics = FontMetrics::new(vec![0.5; 128], 0.5).with_font_program(9, vec![1, 2, 3]);
    vm.define_font(1, metrics);
    let program = compile_program(
        &parse_ps_program("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (A) show")
            .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let error = display_list_from_page_content(&content).expect_err("bad font format");
    assert!(error.contains("program format"), "{error}");
}

fn simple_pdf(content: &[u8]) -> (torcular_syntax::Document, torcular_syntax::ObjectId) {
    simple_pdf_with_font(content, "Helvetica")
}

fn simple_pdf_with_font(
    content: &[u8],
    base_font: &str,
) -> (torcular_syntax::Document, torcular_syntax::ObjectId) {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => base_font,
    });
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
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
fn layout_page_from_pdf_vm_matches_legacy_interpreter() {
    let (document, page_id) = simple_pdf(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (Hi) Tj ET 0 0 5 5 re f");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_page = layout_page_from_page_content(&content).expect("vm layout page");
    let mut legacy = crate::Interpreter::for_text(&document, page_id, 1, PageBox::default());
    legacy.run_page(&document, page_id).expect("legacy page");
    let (legacy_page, _) = legacy.finish_page();
    assert_eq!(vm_page.glyphs.len(), legacy_page.glyphs.len());
    assert!(!vm_page.glyphs.is_empty());
    for index in 0..vm_page.glyphs.len() {
        let vm_glyph = vm_page.glyph(index).expect("vm glyph");
        let legacy_glyph = legacy_page.glyph(index).expect("legacy glyph");
        assert_eq!(
            vm_glyph.glyph.text.as_char(),
            legacy_glyph.glyph.text.as_char(),
            "glyph {index}"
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
        assert!(
            close(i64::from(vm_style.tfs), i64::from(legacy_style.tfs)),
            "glyph {index} tfs"
        );
    }
}

#[test]
fn layout_page_from_pdf_vm_matches_legacy_for_rotated_text() {
    let (document, page_id) = simple_pdf(b"BT /F1 14 Tf 0.8 0.6 -0.6 0.8 20 30 Tm (Hi) Tj ET");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_page = layout_page_from_page_content(&content).expect("vm layout page");
    let mut legacy = crate::Interpreter::for_text(&document, page_id, 1, PageBox::default());
    legacy.run_page(&document, page_id).expect("legacy page");
    let (legacy_page, _) = legacy.finish_page();
    assert_eq!(vm_page.glyphs.len(), 2);
    assert_eq!(legacy_page.glyphs.len(), 2);
    for index in 0..2 {
        let vm_glyph = vm_page.glyph(index).expect("vm glyph");
        let legacy_glyph = legacy_page.glyph(index).expect("legacy glyph");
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
        assert!(
            close(i64::from(vm_style.tfs), i64::from(legacy_style.tfs)),
            "glyph {index} tfs"
        );
    }
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_clipped_stroke_and_fill() {
    let (document, page_id) = simple_pdf(
        b"1 0 0 RG 2 w 1 J 1 j 4 M 0 0 m 20 5 l 10 20 l S 0 0 20 20 re W n 0.25 0.5 0.75 rg 5 5 10 10 re f",
    );
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_eq!(vm_list.ops.len(), legacy_list.ops.len());
    assert_eq!(
        format!("{:?}", vm_list.ops[0]),
        format!("{:?}", legacy_list.ops[0]),
        "stroke path differs"
    );
    match (&vm_list.ops[1], &legacy_list.ops[1]) {
        (
            DrawOp::Clip {
                bbox: vm_bbox,
                segments: vm_segments,
                even_odd: vm_even_odd,
                stroke: vm_stroke,
                ops: vm_children,
            },
            DrawOp::Clip {
                bbox: legacy_bbox,
                segments: legacy_segments,
                even_odd: legacy_even_odd,
                stroke: legacy_stroke,
                ops: legacy_children,
            },
        ) => {
            assert_eq!(vm_bbox, legacy_bbox);
            assert_eq!(vm_even_odd, legacy_even_odd);
            assert_eq!(vm_stroke, legacy_stroke);
            assert_eq!(vm_segments.len(), 0);
            assert_eq!(legacy_segments.len(), 0);
            assert_eq!(
                format!("{vm_children:?}"),
                format!("{legacy_children:?}"),
                "clipped fill differs"
            );
        }
        other => panic!("expected clip ops, got {other:?}"),
    }
}

#[test]
fn layout_page_from_vm_content_keeps_per_glyph_matrix_for_wide_text() {
    let mut vm = Vm::<()>::default();
    let metrics = FontMetrics::new(Vec::new(), 0.0)
        .with_codespaces(vec![crate::ps_vm::CodespaceRange::new(
            0x0100_0000,
            0x01ff_ffff,
            4,
        )])
        .with_width_overrides(vec![(0x0102_0304, 0.5), (0x0102_0305, 0.5)])
        .with_text_map(vec![
            (0x0102_0304, "A".to_string()),
            (0x0102_0305, "B".to_string()),
        ]);
    vm.define_font(1, metrics);
    let program = compile_program(
        &parse_ps_program(
            "1 setfontid 10 setfontsize 1 0 0 1 10 20 settextmatrix <0102030401020305> show",
        )
        .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let page = layout_page_from_page_content(&content).expect("layout page");
    assert_eq!(page.glyphs.len(), 2);
    assert_eq!(
        page.glyph(0).expect("first glyph").origin,
        Point::new(10_000_000, 20_000_000)
    );
    assert_eq!(
        page.glyph(1).expect("second glyph").origin,
        Point::new(15_000_000, 20_000_000)
    );
}

fn simple_image_pdf() -> (torcular_syntax::Document, torcular_syntax::ObjectId) {
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 10 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 1,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        vec![255, 0, 0, 0, 0, 255],
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => image_id } },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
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
fn display_list_from_pdf_vm_matches_legacy_for_raw_image() {
    let (document, page_id) = simple_image_pdf();
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_eq!(vm_list.ops.len(), 1);
    assert_eq!(legacy_list.ops.len(), 1);
    let (
        DrawOp::Image {
            image: vm_image,
            matrix: vm_matrix,
            bbox: vm_bbox,
            ..
        },
        DrawOp::Image {
            image: legacy_image,
            matrix: legacy_matrix,
            bbox: legacy_bbox,
            ..
        },
    ) = (&vm_list.ops[0], &legacy_list.ops[0])
    else {
        panic!("expected image ops");
    };
    assert_eq!(vm_bbox, legacy_bbox);
    assert_eq!(vm_matrix, legacy_matrix);
    assert_eq!(format!("{vm_image:?}"), format!("{legacy_image:?}"));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_text() {
    let (document, page_id) = simple_pdf(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (Hi) Tj ET");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_eq!(
        format!("{vm_list:?}"),
        format!("{legacy_list:?}"),
        "text display list differs"
    );
}

fn assert_text_lists_close(vm_list: &DisplayList, legacy_list: &DisplayList) {
    assert_eq!(vm_list.ops.len(), legacy_list.ops.len());
    for (vm_op, legacy_op) in vm_list.ops.iter().zip(&legacy_list.ops) {
        let (
            DrawOp::GlyphPath {
                outline: vm_outline,
                bbox: vm_bbox,
                fill: vm_fill,
                blend: vm_blend,
                glyph: vm_glyph,
            },
            DrawOp::GlyphPath {
                outline: legacy_outline,
                bbox: legacy_bbox,
                fill: legacy_fill,
                blend: legacy_blend,
                glyph: legacy_glyph,
            },
        ) = (vm_op, legacy_op)
        else {
            panic!("expected glyph paths, got {vm_op:?} vs {legacy_op:?}");
        };
        assert_eq!(vm_fill, legacy_fill);
        assert_eq!(vm_blend, legacy_blend);
        assert_eq!(vm_outline.segments.len(), legacy_outline.segments.len());
        let close = |left: i64, right: i64| (left - right).abs() <= 2;
        assert!(close(vm_bbox.left, legacy_bbox.left));
        assert!(close(vm_bbox.bottom, legacy_bbox.bottom));
        assert!(close(vm_bbox.right, legacy_bbox.right));
        assert!(close(vm_bbox.top, legacy_bbox.top));
        assert!(close(vm_glyph.origin.x, legacy_glyph.origin.x));
        assert!(close(vm_glyph.origin.y, legacy_glyph.origin.y));
        assert!(close(vm_glyph.advance.x, legacy_glyph.advance.x));
        assert!(close(vm_glyph.advance.y, legacy_glyph.advance.y));
        assert!((vm_glyph.size - legacy_glyph.size).abs() < 1e-6);
        for (vm_segment, legacy_segment) in vm_outline.segments.iter().zip(&legacy_outline.segments)
        {
            let (vm_points, legacy_points): (Vec<ClipPoint>, Vec<ClipPoint>) =
                match (vm_segment, legacy_segment) {
                    (PathSegment::MoveTo(vm), PathSegment::MoveTo(legacy)) => {
                        (vec![*vm], vec![*legacy])
                    }
                    (PathSegment::LineTo(vm), PathSegment::LineTo(legacy)) => {
                        (vec![*vm], vec![*legacy])
                    }
                    (
                        PathSegment::CubicTo {
                            control1: vc1,
                            control2: vc2,
                            to: vt,
                        },
                        PathSegment::CubicTo {
                            control1: lc1,
                            control2: lc2,
                            to: lt,
                        },
                    ) => (vec![*vc1, *vc2, *vt], vec![*lc1, *lc2, *lt]),
                    (PathSegment::Close, PathSegment::Close) => (Vec::new(), Vec::new()),
                    other => panic!("segment kind differs: {other:?}"),
                };
            for (vm_point, legacy_point) in vm_points.iter().zip(&legacy_points) {
                assert!((vm_point.x - legacy_point.x).abs() < 0.01);
                assert!((vm_point.y - legacy_point.y).abs() < 0.01);
            }
        }
    }
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_rotated_scaled_text() {
    let (document, page_id) = simple_pdf(b"BT /F1 14 Tf 0.8 0.6 -0.6 0.8 20 30 Tm (Hi) Tj ET");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_text_lists_close(&vm_list, &legacy_list);
}

fn embedded_font_pdf(content: &[u8]) -> (torcular_syntax::Document, torcular_syntax::ObjectId) {
    let face = include_bytes!("../../../data/fonts/test/droid-fallback-subset.ttf").to_vec();
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_file_id = document.add_object(Stream::new(dictionary! {}, face));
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
        "Widths" => vec![torcular_syntax::Object::Integer(500); 256],
        "Encoding" => "WinAnsiEncoding",
        "FontDescriptor" => descriptor_id,
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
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
fn display_list_from_pdf_vm_matches_legacy_for_embedded_font_text() {
    let (document, page_id) = embedded_font_pdf(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (A) Tj ET");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_eq!(
        format!("{vm_list:?}"),
        format!("{legacy_list:?}"),
        "embedded font text display list differs"
    );
}

#[test]
fn display_list_from_vm_content_keeps_per_glyph_matrix_for_wide_text() {
    let mut vm = Vm::<()>::default();
    let metrics = FontMetrics::new(Vec::new(), 0.0)
        .with_codespaces(vec![crate::ps_vm::CodespaceRange::new(
            0x0100_0000,
            0x01ff_ffff,
            4,
        )])
        .with_width_overrides(vec![(0x0102_0304, 0.5), (0x0102_0305, 0.5)])
        .with_text_map(vec![
            (0x0102_0304, "A".to_string()),
            (0x0102_0305, "B".to_string()),
        ]);
    vm.define_font(1, metrics);
    let program = compile_program(
        &parse_ps_program(
            "1 setfontid 10 setfontsize 1 0 0 1 10 20 settextmatrix <0102030401020305> show",
        )
        .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    assert_eq!(list.ops.len(), 2);
    let DrawOp::GlyphPath { glyph: first, .. } = &list.ops[0] else {
        panic!("expected first glyph path");
    };
    let DrawOp::GlyphPath { glyph: second, .. } = &list.ops[1] else {
        panic!("expected second glyph path");
    };
    assert_eq!(first.origin, Point::new(10_000_000, 20_000_000));
    assert_eq!(second.origin, Point::new(15_000_000, 20_000_000));
    assert_eq!(first.advance, Point::new(5_000_000, 0));
}

#[test]
fn display_list_from_vm_content_converts_text_render_modes_and_clip() {
    let run = |source: &str| {
        let mut vm = Vm::<()>::default();
        let mut metrics = FontMetrics::new_with_code_bytes(vec![0.0; 128], 0.5, 1);
        metrics.widths[0x41] = 0.6;
        vm.define_font(1, metrics);
        let program = compile_program(&parse_ps_program(source).expect("parse"));
        vm.push_compiled(program);
        let content = PageContent::from_vm_minimal(&vm);
        display_list_from_page_content(&content).expect("display list")
    };
    let fill =
        run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 0 settextrendermode (A) show");
    assert!(matches!(fill.ops.as_slice(), [DrawOp::GlyphPath { .. }]));

    let stroke =
        run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 1 settextrendermode (A) show");
    let DrawOp::Path {
        fill: None,
        stroke: Some(stroke),
        width,
        stroke_style,
        ..
    } = &stroke.ops[0]
    else {
        panic!("expected stroke path");
    };
    assert!((width - 1.0).abs() < 1e-6);
    assert!(stroke_style.is_none());
    assert_eq!(stroke.as_ref(), &[0.0, 0.0, 0.0, 1.0]);

    let both =
        run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 2 settextrendermode (A) show");
    assert_eq!(both.ops.len(), 2);
    assert!(matches!(
        both.ops[0],
        DrawOp::Path {
            fill: Some(_),
            stroke: None,
            ..
        }
    ));
    assert!(matches!(
        both.ops[1],
        DrawOp::Path {
            fill: None,
            stroke: Some(_),
            ..
        }
    ));

    let invisible =
        run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 3 settextrendermode (A) show");
    assert!(invisible.ops.is_empty());

    let clipped =
        run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 4 settextrendermode (A) show");
    assert_eq!(clipped.ops.len(), 2);
    assert!(matches!(clipped.ops[0], DrawOp::Path { fill: Some(_), .. }));
    assert!(matches!(clipped.ops[1], DrawOp::Clip { .. }));

    let unclipped = run("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix 4 settextrendermode (A) show 0 settextrendermode");
    assert_eq!(unclipped.ops.len(), 1);
    assert!(matches!(
        unclipped.ops[0],
        DrawOp::Path { fill: Some(_), .. }
    ));
}

#[test]
fn display_list_from_vm_content_text_keeps_alpha_blend_and_nesting() {
    let mut vm = Vm::<()>::default();
    let mut metrics = FontMetrics::new_with_code_bytes(vec![0.0; 128], 0.5, 1);
    metrics.widths[0x41] = 0.6;
    vm.define_font(1, metrics);
    vm.define_soft_mask(1, simple_mask_definition());
    let program = compile_program(
        &parse_ps_program(
            "0 0 100 100 rect clip newpath 1 begingroup 1 0 0 setrgbcolor 0.5 setfillalpha 2 setblendmode 1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (A) show endgroup 1 setsoftmask 1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (A) show clearsoftmask",
        )
        .expect("parse"),
    );
    vm.push_compiled(program);
    let content = PageContent::from_vm_minimal(&vm);
    let list = display_list_from_page_content(&content).expect("display list");
    let DrawOp::Clip { ops: clip_ops, .. } = &list.ops[0] else {
        panic!("expected clip");
    };
    let DrawOp::Group { ops, .. } = &clip_ops[0] else {
        panic!("expected group");
    };
    let DrawOp::GlyphPath { fill, blend, .. } = &ops[0] else {
        panic!("expected glyph path");
    };
    let fill = fill.expect("fill");
    assert!((fill[0] - 1.0).abs() < 1e-6);
    assert!((fill[3] - 0.5).abs() < 1e-6);
    assert_eq!(*blend, BlendMode::Screen);
    let DrawOp::SoftMask { ops, .. } = &clip_ops[1] else {
        panic!("expected soft mask");
    };
    assert!(matches!(ops.as_slice(), [DrawOp::GlyphPath { .. }]));
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_times_text() {
    let (document, page_id) =
        simple_pdf_with_font(b"BT /F1 12 Tf 1 0 0 1 10 20 Tm (Hi) Tj ET", "Times-Roman");
    let content = crate::ps_vm::pdf_page_content(
        &document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        &document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(&document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    assert_text_lists_close(&vm_list, &legacy_list);
}

#[test]
fn display_list_from_pdf_vm_matches_legacy_for_text_render_modes() {
    let cases: [&[u8]; 4] = [
        b"BT /F1 12 Tf 1 Tr 1 0 0 1 10 20 Tm (Hi) Tj ET",
        b"BT /F1 12 Tf 2 Tr 1 0 0 1 10 20 Tm (Hi) Tj ET",
        b"BT /F1 12 Tf 4 Tr 1 0 0 1 10 20 Tm (Hi) Tj ET",
        b"BT /F1 12 Tf 4 Tr 1 0 0 1 10 20 Tm (Hi) Tj 0 Tr ET",
    ];
    for (index, source) in cases.iter().enumerate() {
        let (document, page_id) = simple_pdf(*source);
        let content = crate::ps_vm::pdf_page_content(
            &document,
            page_id,
            crate::ps_vm::ContextRegisters::default(),
            crate::ps_vm::VmMode::PostScript,
        )
        .expect("pdf page content");
        let vm_list = display_list_from_page_content(&content).expect("vm display list");
        let mut legacy = crate::Interpreter::for_page_with_search(
            &document,
            page_id,
            1,
            PageBox::default(),
            &crate::FontSearch::default(),
        );
        legacy.run_page(&document, page_id).expect("legacy page");
        let (_, legacy_list) = legacy.finish_page();
        assert_eq!(
            format!("{vm_list:?}"),
            format!("{legacy_list:?}"),
            "text render mode case {index} differs"
        );
    }
}

fn pdf_page_from_font_builder<F>(
    content: &[u8],
    build_font: F,
) -> (torcular_syntax::Document, torcular_syntax::ObjectId)
where
    F: FnOnce(&mut torcular_syntax::Document) -> torcular_syntax::Object,
{
    let mut document = torcular_syntax::Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let font_object = build_font(&mut document);
    let font_id = match font_object {
        torcular_syntax::Object::Reference(id) => id,
        other => document.add_object(other),
    };
    let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        "Contents" => content_id,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
    });
    document.objects.insert(
        pages_id,
        torcular_syntax::Object::Dictionary(dictionary! {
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

fn display_lists_for_pdf(
    document: &torcular_syntax::Document,
    page_id: torcular_syntax::ObjectId,
) -> (torcular_display::DisplayList, torcular_display::DisplayList) {
    let content = crate::ps_vm::pdf_page_content(
        document,
        page_id,
        crate::ps_vm::ContextRegisters::default(),
        crate::ps_vm::VmMode::PostScript,
    )
    .expect("pdf page content");
    let encoded = content.encode().expect("encode page content");
    let content = crate::ps_vm::PageContent::decode(&encoded).expect("decode page content");
    let vm_list = display_list_from_page_content(&content).expect("vm display list");
    let mut legacy = crate::Interpreter::for_page_with_search(
        document,
        page_id,
        1,
        PageBox::default(),
        &crate::FontSearch::default(),
    );
    legacy.run_page(document, page_id).expect("legacy page");
    let (_, legacy_list) = legacy.finish_page();
    (vm_list, legacy_list)
}

mod cells;
mod groups;
mod text_metadata;
