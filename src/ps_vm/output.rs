//! Output adapters that translate a VM page execution into the legacy
//! [`torcular_layout::LayoutPage`] (and, in later slices, a
//! `DisplayList`).  The VM remains the execution source; these builders only
//! consume its host-command stream and resource tables.

use std::sync::Arc;

use torcular_display::{
    BlendMode, ClipStroke, DisplayList, DrawOp, ImageColorSpace, ImageData,
    ImageFilter as DisplayImageFilter, PathSegment, ShadingData, ShadingKind, StrokeCap,
    StrokeJoin, StrokeStyle, TilingPatternData,
};
use torcular_layout::{LayoutPage, PageBox, Point, Rect};

use super::{
    ContextRegister, FontMetrics, HostCommandOpcode, HostRegister, ImageAlphaKind, ImageFilter,
    ImageSpec, PageContent, StepOutcome, Vm, VmPattern, VmShading, VmShadingKind, VmSoftMask,
    VmTileCommand, VmTileStyle,
};
use crate::{ContentInterpreter, DecodedText, GlyphInput, TextState};

fn context_matrix(vm: &Vm<()>) -> crate::Matrix {
    crate::Matrix::new(
        f64::from(vm.read_context(ContextRegister::MatrixA)),
        f64::from(vm.read_context(ContextRegister::MatrixB)),
        f64::from(vm.read_context(ContextRegister::MatrixC)),
        f64::from(vm.read_context(ContextRegister::MatrixD)),
        f64::from(vm.read_context(ContextRegister::MatrixE)),
        f64::from(vm.read_context(ContextRegister::MatrixF)),
    )
}

fn fill_rgb(vm: &Vm<()>) -> [u8; 3] {
    let context = |register: ContextRegister| f32::from(vm.read_context(register)).clamp(0.0, 1.0);
    let space = vm.read_host(HostRegister::FillColorSpace) as i32;
    let to_byte = |value: f32| (value * 255.0).round().clamp(0.0, 255.0) as u8;
    if space == 4 {
        let cyan = f32::from(vm.read_host(HostRegister::FillCyan)).clamp(0.0, 1.0);
        let magenta = f32::from(vm.read_host(HostRegister::FillMagenta)).clamp(0.0, 1.0);
        let yellow = f32::from(vm.read_host(HostRegister::FillYellow)).clamp(0.0, 1.0);
        let black = f32::from(vm.read_host(HostRegister::FillBlack)).clamp(0.0, 1.0);
        [
            to_byte(1.0 - (cyan + black).min(1.0)),
            to_byte(1.0 - (magenta + black).min(1.0)),
            to_byte(1.0 - (yellow + black).min(1.0)),
        ]
    } else {
        [
            to_byte(context(ContextRegister::FillRed)),
            to_byte(context(ContextRegister::FillGreen)),
            to_byte(context(ContextRegister::FillBlue)),
        ]
    }
}

fn decode_vm_text(metrics: Option<&FontMetrics>, code: u32) -> DecodedText {
    if let Some(text) = metrics.and_then(|metrics| metrics.text_for_code(code)) {
        return text.into();
    }
    let shape = metrics.map_or(1, FontMetrics::code_bytes);
    match shape {
        1 => {
            let byte = (code & 0xff) as u8;
            if byte < 0x20 || byte == 0x7f {
                return DecodedText::Unmapped;
            }
            let bytes = [byte];
            let (text, _, _) = encoding_rs::WINDOWS_1252.decode(&bytes);
            if text.is_empty() {
                DecodedText::Unmapped
            } else {
                DecodedText::Owned(text.into_owned())
            }
        }
        2 => {
            let units = [(code & 0xffff) as u16];
            if units[0] == 0 {
                DecodedText::Unmapped
            } else {
                DecodedText::from_utf16(&units)
            }
        }
        3 | 4 => {
            let bytes = if code > 0xff {
                [(code >> 8) as u8, code as u8]
            } else {
                [code as u8, 0]
            };
            let length = if code > 0xff { 2 } else { 1 };
            let encoding = if shape == 3 {
                encoding_rs::SHIFT_JIS
            } else {
                encoding_rs::GBK
            };
            let (text, _, _) = encoding.decode(&bytes[..length]);
            if text.is_empty() {
                DecodedText::Unmapped
            } else {
                DecodedText::Owned(text.into_owned())
            }
        }
        _ => DecodedText::Unmapped,
    }
}

fn text_state(vm: &Vm<()>) -> TextState {
    let host = vm.host_registers();
    let font_size = if host.is_set(HostRegister::TextSize) {
        f64::from(vm.read_host(HostRegister::TextSize))
    } else {
        1.0
    };
    let h_scale = if host.is_set(HostRegister::TextHorizontalScale) {
        f64::from(vm.read_host(HostRegister::TextHorizontalScale)) / 100.0
    } else {
        1.0
    };
    TextState {
        font_size,
        char_spacing: f64::from(vm.read_host(HostRegister::TextCharSpacing)),
        word_spacing: f64::from(vm.read_host(HostRegister::TextWordSpacing)),
        h_scale,
        leading: 0.0,
        rise: f64::from(vm.read_host(HostRegister::TextRise)),
        render_mode: vm.read_host(HostRegister::TextRenderMode).max(0.0) as u8,
    }
}

struct GlyphRecorder {
    serial: u32,
}

impl GlyphRecorder {
    fn new() -> Self {
        Self { serial: 0 }
    }

    fn record(
        &mut self,
        interp: &mut ContentInterpreter,
        vm: &Vm<()>,
        font_id: u32,
        code: u32,
        paint: (f64, f64),
        state: &TextState,
        ctm: crate::Matrix,
    ) {
        let metrics = vm.font_metrics(font_id).cloned();
        let width = metrics
            .as_ref()
            .map_or(0.0, |metrics| f64::from(metrics.width_for_code(code)));
        let vertical = metrics.as_ref().is_some_and(FontMetrics::is_vertical);
        let code_bytes = metrics.as_ref().map_or(1, FontMetrics::code_bytes);
        interp.text_state = *state;
        interp.ctm = ctm;
        interp.text_object = self.serial;
        interp.show_object = self.serial;
        let (a, b, c, d) = (1.0, 0.0, 0.0, 1.0);
        let text_matrix = crate::Matrix::new(a, b, c, d, paint.0, paint.1);
        interp.text_matrix = text_matrix;
        let trm = state.rendering_matrix(text_matrix, ctm);
        let sx = trm.a.hypot(trm.b);
        let sy = trm.c.hypot(trm.d);
        let origin = ctm.apply_xy(paint.0, paint.1);
        let origin_x = crate::to_micro(origin.0);
        let origin_y = crate::to_micro(origin.1);
        let width_micro = (width * sx * 1_000_000.0).abs().max(1.0) as i64;
        let height_micro = (sy * 1_000_000.0).abs().max(1.0) as i64;
        let bbox = Rect::new(
            origin_x,
            origin_y - height_micro / 4,
            origin_x + width_micro,
            origin_y + height_micro * 3 / 4,
        );
        interp.record_glyph(GlyphInput {
            text: decode_vm_text(metrics.as_ref(), code),
            char_code: code,
            gid: code,
            mcid: None,
            font: None,
            font_id: u32::MAX,
            w_glyph: width * 1000.0,
            font_matrix_a: 0.001,
            tj: 0.0,
            bbox_tight: bbox,
            bbox_loose: bbox,
            origin_offset: (0.0, 0.0),
            word_space: !vertical && code_bytes == 1 && code == 0x20,
            vertical,
            w_vertical: width * 1000.0,
            fill_rgb: fill_rgb(vm),
            rise: state.rise,
            italic_angle_mdeg: 0,
            style_id: u32::MAX,
        });
        self.serial = self.serial.saturating_add(1);
    }
}

#[derive(Clone, Copy, Debug)]
enum RawSegment {
    Move(f64, f64),
    Line(f64, f64),
    Cubic(f64, f64, f64, f64, f64, f64),
    Close,
}

fn transform_segments(raw: &[RawSegment], ctm: crate::Matrix) -> Vec<PathSegment> {
    let point = |x: f64, y: f64| {
        let (px, py) = ctm.apply_xy(x, y);
        Point::new(crate::to_micro(px), crate::to_micro(py))
    };
    raw.iter()
        .map(|segment| match *segment {
            RawSegment::Move(x, y) => PathSegment::MoveTo(point(x, y)),
            RawSegment::Line(x, y) => PathSegment::LineTo(point(x, y)),
            RawSegment::Cubic(x1, y1, x2, y2, x, y) => PathSegment::CubicTo {
                control1: point(x1, y1),
                control2: point(x2, y2),
                to: point(x, y),
            },
            RawSegment::Close => PathSegment::Close,
        })
        .collect()
}

fn segment_bbox(segments: &[PathSegment]) -> Rect {
    let mut left = i64::MAX;
    let mut bottom = i64::MAX;
    let mut right = i64::MIN;
    let mut top = i64::MIN;
    let mut include = |point: Point| {
        left = left.min(point.x);
        right = right.max(point.x);
        bottom = bottom.min(point.y);
        top = top.max(point.y);
    };
    for segment in segments {
        match segment {
            PathSegment::MoveTo(point) | PathSegment::LineTo(point) => include(*point),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => {
                include(*control1);
                include(*control2);
                include(*to);
            }
            PathSegment::Close => {}
        }
    }
    if left > right || bottom > top {
        Rect::ZERO
    } else {
        Rect::new(left, bottom, right, top)
    }
}

fn paint_color(vm: &Vm<()>, fill: bool) -> [f32; 4] {
    let channel = |register: ContextRegister| vm.read_context(register).clamp(0.0, 1.0);
    let alpha_register = if fill {
        ContextRegister::FillAlpha
    } else {
        ContextRegister::StrokeAlpha
    };
    let alpha = vm.read_context(alpha_register);
    let alpha = if alpha > 0.0 { alpha.min(1.0) } else { 1.0 };
    let space = vm.read_host(if fill {
        HostRegister::FillColorSpace
    } else {
        HostRegister::StrokeColorSpace
    }) as i32;
    let (red, green, blue) = if space == 4 {
        let host = |register: HostRegister| vm.read_host(register).clamp(0.0, 1.0);
        let cyan = host(if fill {
            HostRegister::FillCyan
        } else {
            HostRegister::StrokeCyan
        });
        let magenta = host(if fill {
            HostRegister::FillMagenta
        } else {
            HostRegister::StrokeMagenta
        });
        let yellow = host(if fill {
            HostRegister::FillYellow
        } else {
            HostRegister::StrokeYellow
        });
        let black = host(if fill {
            HostRegister::FillBlack
        } else {
            HostRegister::StrokeBlack
        });
        (
            1.0 - (cyan + black).min(1.0),
            1.0 - (magenta + black).min(1.0),
            1.0 - (yellow + black).min(1.0),
        )
    } else if fill {
        (
            channel(ContextRegister::FillRed),
            channel(ContextRegister::FillGreen),
            channel(ContextRegister::FillBlue),
        )
    } else {
        (
            channel(ContextRegister::StrokeRed),
            channel(ContextRegister::StrokeGreen),
            channel(ContextRegister::StrokeBlue),
        )
    };
    [red, green, blue, alpha]
}

fn blend_mode(vm: &Vm<()>) -> BlendMode {
    match vm.read_host(HostRegister::BlendMode).round() as i32 {
        1 => BlendMode::Multiply,
        2 => BlendMode::Screen,
        3 => BlendMode::Overlay,
        4 => BlendMode::Darken,
        5 => BlendMode::Lighten,
        6 => BlendMode::ColorDodge,
        7 => BlendMode::ColorBurn,
        8 => BlendMode::HardLight,
        9 => BlendMode::SoftLight,
        10 => BlendMode::Difference,
        11 => BlendMode::Exclusion,
        12 => BlendMode::Hue,
        13 => BlendMode::Saturation,
        14 => BlendMode::Color,
        15 => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

fn stroke_style(vm: &Vm<()>) -> Option<Arc<StrokeStyle>> {
    let cap = match vm.read_host(HostRegister::LineCap).round() as i32 {
        1 => StrokeCap::Round,
        2 => StrokeCap::Square,
        _ => StrokeCap::Butt,
    };
    let join = match vm.read_host(HostRegister::LineJoin).round() as i32 {
        1 => StrokeJoin::Round,
        2 => StrokeJoin::Bevel,
        _ => StrokeJoin::Miter,
    };
    let miter_limit = vm.read_context(ContextRegister::MiterLimit);
    let miter_limit = if miter_limit > 0.0 { miter_limit } else { 10.0 };
    let count = vm.read_host(HostRegister::DashCount).max(0.0).min(8.0) as usize;
    let registers = [
        HostRegister::Dash0,
        HostRegister::Dash1,
        HostRegister::Dash2,
        HostRegister::Dash3,
        HostRegister::Dash4,
        HostRegister::Dash5,
        HostRegister::Dash6,
        HostRegister::Dash7,
    ];
    let dash: Vec<f32> = registers
        .into_iter()
        .take(count)
        .map(|register| vm.read_host(register).max(0.0))
        .collect();
    let dash_offset = vm.read_context(ContextRegister::DashPhase);
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit,
        dash,
        dash_offset,
        residual: None,
    }))
}

fn stroke_width(vm: &Vm<()>) -> f32 {
    let width = vm.read_context(ContextRegister::LineWidth);
    if width > 0.0 {
        width
    } else {
        1.0
    }
}

#[cold]
fn page_output_error(error: super::VmError) -> String {
    format!("vm page output: {error}")
}

#[cold]
fn display_list_unsupported(opcode: HostCommandOpcode) -> String {
    format!("vm display list output does not support {opcode:?} yet")
}

fn tile_paint_color(style: &VmTileStyle, fill: bool) -> [f32; 4] {
    let alpha = if fill {
        if style.fill_alpha > 0.0 {
            style.fill_alpha.min(1.0)
        } else {
            1.0
        }
    } else if style.stroke_alpha > 0.0 {
        style.stroke_alpha.min(1.0)
    } else {
        1.0
    };
    let entry = if fill { &style.fill } else { &style.stroke };
    let space = entry[3] as i32;
    let (red, green, blue) = if space == 4 {
        let cyan = entry[4].clamp(0.0, 1.0);
        let magenta = entry[5].clamp(0.0, 1.0);
        let yellow = entry[6].clamp(0.0, 1.0);
        let black = entry[7].clamp(0.0, 1.0);
        (
            1.0 - (cyan + black).min(1.0),
            1.0 - (magenta + black).min(1.0),
            1.0 - (yellow + black).min(1.0),
        )
    } else {
        (
            entry[0].clamp(0.0, 1.0),
            entry[1].clamp(0.0, 1.0),
            entry[2].clamp(0.0, 1.0),
        )
    };
    [red, green, blue, alpha]
}

fn tile_stroke_style(style: &VmTileStyle) -> Option<Arc<StrokeStyle>> {
    let cap = match style.line_cap.round() as i32 {
        1 => StrokeCap::Round,
        2 => StrokeCap::Square,
        _ => StrokeCap::Butt,
    };
    let join = match style.line_join.round() as i32 {
        1 => StrokeJoin::Round,
        2 => StrokeJoin::Bevel,
        _ => StrokeJoin::Miter,
    };
    let count = usize::from(style.dash_count).min(8);
    let dash = style.dash[..count]
        .iter()
        .map(|value| value.max(0.0))
        .collect();
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit: if style.miter_limit > 0.0 {
            style.miter_limit
        } else {
            10.0
        },
        dash,
        dash_offset: style.dash_phase,
        residual: None,
    }))
}

fn tile_blend_mode(value: f32) -> BlendMode {
    match value.round() as i32 {
        1 => BlendMode::Multiply,
        2 => BlendMode::Screen,
        3 => BlendMode::Overlay,
        4 => BlendMode::Darken,
        5 => BlendMode::Lighten,
        6 => BlendMode::ColorDodge,
        7 => BlendMode::ColorBurn,
        8 => BlendMode::HardLight,
        9 => BlendMode::SoftLight,
        10 => BlendMode::Difference,
        11 => BlendMode::Exclusion,
        12 => BlendMode::Hue,
        13 => BlendMode::Saturation,
        14 => BlendMode::Color,
        15 => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

fn tile_matrix(ctm: [f32; 6]) -> crate::Matrix {
    crate::Matrix::new(
        f64::from(ctm[0]),
        f64::from(ctm[1]),
        f64::from(ctm[2]),
        f64::from(ctm[3]),
        f64::from(ctm[4]),
        f64::from(ctm[5]),
    )
}

#[cold]
fn nested_cell_op_unsupported(opcode: HostCommandOpcode) -> String {
    format!("vm nested output does not support {opcode:?}")
}

#[cold]
fn nested_image_missing(image_id: u32) -> String {
    format!("vm nested output image {image_id} is not registered")
}

fn convert_cell_commands(
    commands: &[VmTileCommand],
    vm: &Vm<()>,
    base: Option<crate::Matrix>,
) -> Result<DisplayList, String> {
    let mut list = DisplayList::default();
    let mut raw: Vec<RawSegment> = Vec::new();
    for command in commands {
        let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
            continue;
        };
        let args = &command.args;
        match opcode {
            HostCommandOpcode::MoveTo => {
                raw.push(RawSegment::Move(f64::from(args[0]), f64::from(args[1])))
            }
            HostCommandOpcode::LineTo => {
                raw.push(RawSegment::Line(f64::from(args[0]), f64::from(args[1])))
            }
            HostCommandOpcode::CurveTo => raw.push(RawSegment::Cubic(
                f64::from(args[0]),
                f64::from(args[1]),
                f64::from(args[2]),
                f64::from(args[3]),
                f64::from(args[4]),
                f64::from(args[5]),
            )),
            HostCommandOpcode::ClosePath => raw.push(RawSegment::Close),
            HostCommandOpcode::Rect => {
                let (x, y, w, h) = (
                    f64::from(args[0]),
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                );
                raw.push(RawSegment::Move(x, y));
                raw.push(RawSegment::Line(x + w, y));
                raw.push(RawSegment::Line(x + w, y + h));
                raw.push(RawSegment::Line(x, y + h));
                raw.push(RawSegment::Close);
            }
            HostCommandOpcode::NewPath => raw.clear(),
            HostCommandOpcode::Fill
            | HostCommandOpcode::Eofill
            | HostCommandOpcode::Stroke
            | HostCommandOpcode::FillStroke
            | HostCommandOpcode::EofillStroke => {
                let Some(style) = &command.style else {
                    return Err(format!("vm nested output {opcode:?} has no style snapshot"));
                };
                if raw.is_empty() {
                    continue;
                }
                let ctm = match base {
                    Some(base) => tile_matrix(style.ctm).then(base),
                    None => tile_matrix(style.ctm),
                };
                let segments = transform_segments(&raw, ctm);
                raw.clear();
                let fill = matches!(
                    opcode,
                    HostCommandOpcode::Fill
                        | HostCommandOpcode::Eofill
                        | HostCommandOpcode::FillStroke
                        | HostCommandOpcode::EofillStroke
                );
                let stroke = matches!(
                    opcode,
                    HostCommandOpcode::Stroke
                        | HostCommandOpcode::FillStroke
                        | HostCommandOpcode::EofillStroke
                );
                let even_odd = matches!(
                    opcode,
                    HostCommandOpcode::Eofill | HostCommandOpcode::EofillStroke
                );
                let bbox = segment_bbox(&segments);
                list.push(DrawOp::Path {
                    segments,
                    bbox,
                    fill: fill.then(|| tile_paint_color(style, true)),
                    stroke: stroke.then(|| Box::new(tile_paint_color(style, false))),
                    width: if style.line_width > 0.0 {
                        style.line_width
                    } else {
                        1.0
                    },
                    stroke_style: stroke.then(|| tile_stroke_style(style)).flatten(),
                    even_odd,
                    glyph: None,
                    rect_aa: false,
                    blend: tile_blend_mode(style.blend_mode),
                });
            }
            HostCommandOpcode::ShowImage => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowImage has no style snapshot".to_string());
                };
                let image_id = args[0].max(0.0).trunc() as u32;
                let spec = vm
                    .image_spec(image_id)
                    .ok_or_else(|| nested_image_missing(image_id))?;
                let image = Arc::new(image_data_from_spec(spec)?);
                let mut matrix = [args[1], args[2], args[3], args[4], args[5], args[6]];
                if let Some(base) = base {
                    let combined = tile_matrix(matrix).then(base);
                    matrix = [
                        combined.a as f32,
                        combined.b as f32,
                        combined.c as f32,
                        combined.d as f32,
                        combined.e as f32,
                        combined.f as f32,
                    ];
                }
                let bbox = image_bbox(matrix);
                let fill = tile_paint_color(style, true);
                let tint = image.image_mask.then_some(fill);
                list.push(DrawOp::Image {
                    bbox,
                    image,
                    matrix,
                    tint,
                    ink: None,
                    intent: 0,
                    bpc: None,
                    alpha: fill[3],
                    blend: tile_blend_mode(style.blend_mode),
                });
            }
            HostCommandOpcode::Clip | HostCommandOpcode::Eoclip => raw.clear(),
            _ => return Err(nested_cell_op_unsupported(opcode)),
        }
    }
    Ok(list)
}

fn soft_mask_op(
    vm: &Vm<()>,
    mask: &VmSoftMask,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    mask_id: u32,
    ops: Vec<DrawOp>,
) -> Result<DrawOp, String> {
    let mask_list = if let Some((_, existing)) = cache.iter().find(|(id, _)| *id == mask_id) {
        Arc::clone(existing)
    } else {
        let converted = Arc::new(convert_cell_commands(&mask.commands, vm, None)?);
        cache.push((mask_id, Arc::clone(&converted)));
        converted
    };
    Ok(DrawOp::SoftMask {
        mask: mask_list,
        luminance: mask.luminosity,
        blend: BlendMode::Normal,
        transfer: mask.transfer.map(Arc::new),
        backdrop: mask.backdrop,
        ops,
    })
}

struct GroupFrame {
    alpha: f32,
    blend: BlendMode,
    isolated: bool,
    gray: bool,
}

struct ClipFrame {
    bbox: Rect,
    segments: torcular_display::ClipPath,
    even_odd: bool,
}

struct OutputFrame {
    group: Option<GroupFrame>,
    clip: Option<ClipFrame>,
    ops: Vec<DrawOp>,
}

fn push_output_op(frames: &mut Vec<OutputFrame>, list: &mut DisplayList, op: DrawOp) {
    if let Some(frame) = frames.last_mut() {
        frame.ops.push(op);
    } else {
        list.push(op);
    }
}

fn push_mark_op(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
) -> Result<(), String> {
    let op = if let Some(mask_id) = active_soft_mask {
        let mask = vm
            .soft_mask_spec(mask_id)
            .ok_or_else(|| format!("vm display list soft mask {mask_id} is not registered"))?;
        soft_mask_op(vm, mask, cache, mask_id, vec![op])?
    } else {
        op
    };
    push_output_op(frames, list, op);
    Ok(())
}

fn close_output_frame(frames: &mut Vec<OutputFrame>, list: &mut DisplayList, frame: OutputFrame) {
    let op = if let Some(group) = frame.group {
        DrawOp::Group {
            alpha: group.alpha,
            blend: group.blend,
            isolated: group.isolated,
            knockout: false,
            gray: group.gray,
            ops: frame.ops,
        }
    } else if let Some(clip) = frame.clip {
        DrawOp::Clip {
            bbox: clip.bbox,
            segments: clip.segments,
            even_odd: clip.even_odd,
            stroke: None,
            ops: frame.ops,
        }
    } else {
        return;
    };
    push_output_op(frames, list, op);
}

fn close_frames_to(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    depth: usize,
) -> Result<(), String> {
    while frames.len() > depth {
        let frame = frames
            .pop()
            .ok_or_else(|| display_list_unsupported(HostCommandOpcode::RestoreState))?;
        close_output_frame(frames, list, frame);
    }
    Ok(())
}

fn begin_group_frame(vm: &Vm<()>, flags: u32) -> Result<OutputFrame, String> {
    if flags & 4 != 0 {
        return Err(display_list_unsupported(HostCommandOpcode::BeginGroup));
    }
    let isolated = flags & 1 != 0;
    let alpha = paint_color(vm, true)[3];
    Ok(OutputFrame {
        group: Some(GroupFrame {
            alpha,
            blend: blend_mode(vm),
            isolated,
            gray: isolated && flags & 2 != 0,
        }),
        clip: None,
        ops: Vec::new(),
    })
}

fn image_data_from_spec(spec: &ImageSpec) -> Result<ImageData, String> {
    let color_space = match spec.components {
        1 => ImageColorSpace::Gray,
        3 => ImageColorSpace::Rgb,
        4 => ImageColorSpace::Cmyk,
        _ => {
            return Err(format!(
                "vm display list image has {} components",
                spec.components
            ))
        }
    };
    let filter = match spec.filter {
        ImageFilter::Raw => DisplayImageFilter::Raw,
        ImageFilter::Dct => DisplayImageFilter::Dct,
        ImageFilter::Jpx => DisplayImageFilter::Jpx,
        ImageFilter::Ccitt => DisplayImageFilter::Ccitt {
            k: 0,
            columns: 0,
            black_is_1: false,
        },
        ImageFilter::Jbig2 => DisplayImageFilter::Jbig2 { globals: None },
        ImageFilter::Mask => {
            return Err("vm display list image mask metadata is not lowered".to_string())
        }
    };
    let mut smask = None;
    let mut mask_ranges = None;
    let mut matte = None;
    if let Some(alpha) = &spec.alpha {
        if let Some(values) = alpha.matte {
            matte = Some(Arc::new(values.to_vec()));
        }
        match &alpha.kind {
            ImageAlphaKind::Coverage {
                width,
                height,
                data,
            } => {
                smask = Some(Arc::new(ImageData {
                    lab: false,
                    width: *width,
                    height: *height,
                    bits_per_component: 8,
                    color_space: ImageColorSpace::Gray,
                    filter: DisplayImageFilter::Raw,
                    data: Arc::new(data.clone()),
                    palette: None,
                    cmyk_palette: None,
                    cmyk_palette_icc: None,
                    palette_icc: None,
                    palette_src: None,
                    mask_ranges: None,
                    decode: None,
                    image_mask: false,
                    smask: None,
                    mask_image: None,
                    matte: None,
                    icc: None,
                    interpolate: false,
                }));
            }
            ImageAlphaKind::Ranges { ranges, .. } => {
                mask_ranges = Some(Arc::new(ranges.clone()));
            }
        }
    }
    Ok(ImageData {
        lab: false,
        width: spec.width,
        height: spec.height,
        bits_per_component: 8,
        color_space,
        filter,
        data: Arc::new(spec.data.clone()),
        palette: None,
        cmyk_palette: None,
        cmyk_palette_icc: None,
        palette_icc: None,
        palette_src: None,
        mask_ranges,
        decode: None,
        image_mask: false,
        smask,
        mask_image: None,
        matte,
        icc: None,
        interpolate: false,
    })
}

fn image_bbox(matrix: [f32; 6]) -> Rect {
    let m = crate::Matrix::new(
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    );
    let corners = [
        m.apply_xy(0.0, 0.0),
        m.apply_xy(1.0, 0.0),
        m.apply_xy(1.0, 1.0),
        m.apply_xy(0.0, 1.0),
    ];
    let mut left = i64::MAX;
    let mut bottom = i64::MAX;
    let mut right = i64::MIN;
    let mut top = i64::MIN;
    for (x, y) in corners {
        let x = crate::to_micro(x);
        let y = crate::to_micro(y);
        left = left.min(x);
        right = right.max(x);
        bottom = bottom.min(y);
        top = top.max(y);
    }
    Rect::new(left, bottom, right, top)
}

fn rect_from_points(points: [f32; 4]) -> Rect {
    Rect::new(
        crate::to_micro(f64::from(points[0])),
        crate::to_micro(f64::from(points[1])),
        crate::to_micro(f64::from(points[2])),
        crate::to_micro(f64::from(points[3])),
    )
}

fn transform_bbox(matrix: crate::Matrix, points: [f32; 4]) -> Rect {
    let corners = [
        matrix.apply_xy(f64::from(points[0]), f64::from(points[1])),
        matrix.apply_xy(f64::from(points[2]), f64::from(points[1])),
        matrix.apply_xy(f64::from(points[2]), f64::from(points[3])),
        matrix.apply_xy(f64::from(points[0]), f64::from(points[3])),
    ];
    let mut left = i64::MAX;
    let mut bottom = i64::MAX;
    let mut right = i64::MIN;
    let mut top = i64::MIN;
    for (x, y) in corners {
        let x = crate::to_micro(x);
        let y = crate::to_micro(y);
        left = left.min(x);
        right = right.max(x);
        bottom = bottom.min(y);
        top = top.max(y);
    }
    Rect::new(left, bottom, right, top)
}

fn shading_from_vm(shading: &VmShading, command: crate::Matrix) -> Result<ShadingData, String> {
    let spec_matrix = crate::Matrix::new(
        f64::from(shading.matrix[0]),
        f64::from(shading.matrix[1]),
        f64::from(shading.matrix[2]),
        f64::from(shading.matrix[3]),
        f64::from(shading.matrix[4]),
        f64::from(shading.matrix[5]),
    );
    let full = command.then(spec_matrix);
    let scale = ((full.a.hypot(full.b) + full.c.hypot(full.d)) / 2.0) as f32;
    let (kind, bbox) = match &shading.kind {
        VmShadingKind::Axial { start, end } => {
            let (sx, sy) = full.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = full.apply_xy(f64::from(end[0]), f64::from(end[1]));
            (
                ShadingKind::Axial {
                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                },
                PageBox::default().crop,
            )
        }
        VmShadingKind::Radial {
            start,
            start_radius,
            end,
            end_radius,
        } => {
            let (sx, sy) = full.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = full.apply_xy(f64::from(end[0]), f64::from(end[1]));
            (
                ShadingKind::Radial {
                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                    start_radius: *start_radius * scale * 1_000_000.0,
                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                    end_radius: *end_radius * scale * 1_000_000.0,
                },
                PageBox::default().crop,
            )
        }
        VmShadingKind::Raster {
            width,
            height,
            bottom_up,
            bounds,
            pixels,
        } => {
            let bounds = transform_bbox(full, *bounds);
            let clip = shading.bbox.map(|bbox| transform_bbox(full, bbox));
            (
                ShadingKind::Sampled {
                    bounds,
                    clip,
                    background: shading.background,
                    width: *width,
                    height: *height,
                    bottom_up: *bottom_up,
                    pixels: Arc::new(pixels.to_vec()),
                },
                bounds,
            )
        }
    };
    Ok(ShadingData {
        kind,
        matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        stops: shading.stops.clone(),
        extend: shading.extend,
        background: shading.background,
        bbox: shading.bbox.map(rect_from_points),
        cmyk_stops: None,
        cmyk_background: None,
        cmyk_pixels: None,
        icc: None,
        source: None,
    })
}

#[derive(Clone, Copy)]
struct ShadingSelection {
    id: u32,
    matrix: crate::Matrix,
}

fn shading_selection(args: &[f32; 8]) -> ShadingSelection {
    ShadingSelection {
        id: args[0].max(0.0).trunc() as u32,
        matrix: crate::Matrix::new(
            f64::from(args[1]),
            f64::from(args[2]),
            f64::from(args[3]),
            f64::from(args[4]),
            f64::from(args[5]),
            f64::from(args[6]),
        ),
    }
}

fn selected_shading_mark(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let shading = vm
        .shading_spec(selection.id)
        .ok_or_else(|| format!("vm display list shading {} is not registered", selection.id))?;
    let data = shading_from_vm(shading, selection.matrix)?;
    let shading_bbox = match &data.kind {
        ShadingKind::Sampled { bounds, .. } => *bounds,
        _ => bbox,
    };
    let alpha = paint_color(vm, fill)[3];
    Ok(DrawOp::Shading {
        bbox: shading_bbox,
        shading: Arc::new(data),
        alpha,
        flip_y: selection.matrix.d < 0.0,
        blend: blend_mode(vm),
    })
}

fn selected_shading_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    even_odd: bool,
    segments: Vec<PathSegment>,
    fill: bool,
) -> Result<DrawOp, String> {
    let shading_op = selected_shading_mark(vm, selection, bbox, fill)?;
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![shading_op],
    })
}

#[derive(Clone, Copy)]
struct PatternSelection {
    id: u32,
    matrix: crate::Matrix,
}

fn pattern_selection(args: &[f32; 8]) -> PatternSelection {
    PatternSelection {
        id: args[0].max(0.0).trunc() as u32,
        matrix: crate::Matrix::new(
            f64::from(args[1]),
            f64::from(args[2]),
            f64::from(args[3]),
            f64::from(args[4]),
            f64::from(args[5]),
            f64::from(args[6]),
        ),
    }
}

fn tiling_pattern_mark(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let pattern = vm
        .pattern_spec(selection.id)
        .ok_or_else(|| format!("vm display list pattern {} is not registered", selection.id))?;
    let cell = Arc::new(convert_cell_commands(
        &pattern.commands,
        vm,
        Some(selection.matrix),
    )?);
    let pattern_data = Arc::new(TilingPatternData {
        cell,
        matrix: [
            selection.matrix.a as f32,
            selection.matrix.b as f32,
            selection.matrix.c as f32,
            selection.matrix.d as f32,
            selection.matrix.e as f32,
            selection.matrix.f as f32,
        ],
        bbox: pattern.bbox,
        x_step: pattern.x_step,
        y_step: pattern.y_step,
        colored: pattern.colored,
    });
    let color = paint_color(vm, fill);
    Ok(DrawOp::TilingPattern {
        bbox,
        pattern: pattern_data,
        tint: (!pattern.colored).then(|| [color[0], color[1], color[2], 1.0]),
        alpha: color[3].clamp(0.0, 1.0),
        blend: blend_mode(vm),
    })
}

fn tiling_pattern_op(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> Result<DrawOp, String> {
    let op = tiling_pattern_mark(vm, selection, bbox, true)?;
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![op],
    })
}

fn stroke_pattern_clip(
    vm: &Vm<()>,
    mark: DrawOp,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> DrawOp {
    let style = stroke_style(vm);
    let width = stroke_width(vm);
    let miter_limit = style
        .as_ref()
        .map_or(10.0, |style| style.miter_limit.max(1.0));
    let half = crate::to_micro(f64::from(width) * f64::from(miter_limit) * 0.5);
    let extent = Rect::new(
        bbox.left.saturating_sub(half),
        bbox.bottom.saturating_sub(half),
        bbox.right.saturating_add(half),
        bbox.top.saturating_add(half),
    );
    DrawOp::Clip {
        bbox: extent,
        segments: segments.into(),
        even_odd,
        stroke: Some(Arc::new(ClipStroke { width, style })),
        ops: vec![mark],
    }
}

fn show_shading_op(vm: &Vm<()>, args: &[f32; 8]) -> Result<DrawOp, String> {
    let id = args[0].max(0.0).trunc() as u32;
    let shading = vm
        .shading_spec(id)
        .ok_or_else(|| format!("vm display list shading {id} is not registered"))?;
    let command = crate::Matrix::new(
        f64::from(args[1]),
        f64::from(args[2]),
        f64::from(args[3]),
        f64::from(args[4]),
        f64::from(args[5]),
        f64::from(args[6]),
    );
    let data = shading_from_vm(shading, command)?;
    let bbox = match &data.kind {
        ShadingKind::Sampled { bounds, .. } => *bounds,
        _ => PageBox::default().crop,
    };
    let alpha = paint_color(vm, true)[3];
    Ok(DrawOp::Shading {
        bbox,
        shading: Arc::new(data),
        alpha,
        flip_y: command.d < 0.0,
        blend: blend_mode(vm),
    })
}

fn show_image_op(vm: &Vm<()>, args: &[f32; 8]) -> Result<DrawOp, String> {
    let image_id = args[0].max(0.0).trunc() as u32;
    let spec = vm
        .image_spec(image_id)
        .ok_or_else(|| format!("vm display list image {image_id} is not registered"))?;
    let image = Arc::new(image_data_from_spec(spec)?);
    let matrix = [args[1], args[2], args[3], args[4], args[5], args[6]];
    let bbox = image_bbox(matrix);
    let fill = paint_color(vm, true);
    let tint = image.image_mask.then_some(fill);
    Ok(DrawOp::Image {
        bbox,
        image,
        matrix,
        tint,
        ink: None,
        intent: 0,
        bpc: None,
        alpha: fill[3],
        blend: blend_mode(vm),
    })
}

/// Runs a VM-target [`PageContent`] and converts its path and paint host
/// commands into a [`DisplayList`].  Path/paint ops, images, `sh` shadings,
/// clip scopes, isolated/gray groups, soft-masked path/image/shading marks
/// (with path/image mask cells), and fill/stroke shading and tiling patterns
/// are converted; text and unsupported nested cell commands are rejected with
/// an error so callers keep the legacy path for those pages until the
/// remaining output slices land.
pub fn display_list_from_page_content(content: &PageContent) -> Result<DisplayList, String> {
    let mut vm = Vm::<()>::default();
    content
        .restore_vm(&mut vm)
        .map_err(|error| format!("vm page content restore: {error}"))?;
    let mut list = DisplayList::default();
    let mut frames: Vec<OutputFrame> = Vec::new();
    let mut save_depths: Vec<usize> = Vec::new();
    let mut raw: Vec<RawSegment> = Vec::new();
    let mut active_soft_mask: Option<u32> = None;
    let mut soft_mask_cache: Vec<(u32, Arc<DisplayList>)> = Vec::new();
    let mut fill_shading: Option<ShadingSelection> = None;
    let mut stroke_shading: Option<ShadingSelection> = None;
    let mut fill_pattern: Option<PatternSelection> = None;
    let mut stroke_pattern: Option<PatternSelection> = None;
    let mut shading_saves: Vec<(
        Option<ShadingSelection>,
        Option<ShadingSelection>,
        Option<PatternSelection>,
        Option<PatternSelection>,
    )> = Vec::new();
    let mut steps = 0u64;
    loop {
        let outcome = vm.step().map_err(page_output_error)?;
        steps = steps.saturating_add(1);
        if steps > 2_000_000 {
            return Err("vm page output exceeded its step limit".to_string());
        }
        let emitted = vm.take_host_commands();
        for command in emitted {
            let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
                continue;
            };
            let args = command.args;
            match opcode {
                HostCommandOpcode::MoveTo => {
                    raw.push(RawSegment::Move(f64::from(args[0]), f64::from(args[1])))
                }
                HostCommandOpcode::LineTo => {
                    raw.push(RawSegment::Line(f64::from(args[0]), f64::from(args[1])))
                }
                HostCommandOpcode::CurveTo => raw.push(RawSegment::Cubic(
                    f64::from(args[0]),
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                    f64::from(args[4]),
                    f64::from(args[5]),
                )),
                HostCommandOpcode::ClosePath => raw.push(RawSegment::Close),
                HostCommandOpcode::Rect => {
                    let (x, y, w, h) = (
                        f64::from(args[0]),
                        f64::from(args[1]),
                        f64::from(args[2]),
                        f64::from(args[3]),
                    );
                    raw.push(RawSegment::Move(x, y));
                    raw.push(RawSegment::Line(x + w, y));
                    raw.push(RawSegment::Line(x + w, y + h));
                    raw.push(RawSegment::Line(x, y + h));
                    raw.push(RawSegment::Close);
                }
                HostCommandOpcode::NewPath => raw.clear(),
                HostCommandOpcode::Fill
                | HostCommandOpcode::Eofill
                | HostCommandOpcode::Stroke
                | HostCommandOpcode::FillStroke
                | HostCommandOpcode::EofillStroke => {
                    if raw.is_empty() {
                        continue;
                    }
                    let ctm = context_matrix(&vm);
                    let segments = transform_segments(&raw, ctm);
                    raw.clear();
                    let fill = matches!(
                        opcode,
                        HostCommandOpcode::Fill
                            | HostCommandOpcode::Eofill
                            | HostCommandOpcode::FillStroke
                            | HostCommandOpcode::EofillStroke
                    );
                    let stroke = matches!(
                        opcode,
                        HostCommandOpcode::Stroke
                            | HostCommandOpcode::FillStroke
                            | HostCommandOpcode::EofillStroke
                    );
                    let even_odd = matches!(
                        opcode,
                        HostCommandOpcode::Eofill | HostCommandOpcode::EofillStroke
                    );
                    let bbox = segment_bbox(&segments);
                    let mut pattern_fill = false;
                    let mut pattern_stroke = false;
                    if fill {
                        if let Some(selection) = fill_shading {
                            let op = selected_shading_op(
                                &vm,
                                selection,
                                bbox,
                                even_odd,
                                segments.clone(),
                                true,
                            )?;
                            push_mark_op(
                                &mut frames,
                                &mut list,
                                op,
                                &vm,
                                active_soft_mask,
                                &mut soft_mask_cache,
                            )?;
                            pattern_fill = true;
                        } else if let Some(selection) = fill_pattern {
                            let op = tiling_pattern_op(
                                &vm,
                                selection,
                                bbox,
                                segments.clone(),
                                even_odd,
                            )?;
                            push_mark_op(
                                &mut frames,
                                &mut list,
                                op,
                                &vm,
                                active_soft_mask,
                                &mut soft_mask_cache,
                            )?;
                            pattern_fill = true;
                        }
                    }
                    if stroke {
                        if let Some(selection) = stroke_shading {
                            let mark = selected_shading_mark(&vm, selection, bbox, false)?;
                            let op =
                                stroke_pattern_clip(&vm, mark, bbox, segments.clone(), even_odd);
                            push_mark_op(
                                &mut frames,
                                &mut list,
                                op,
                                &vm,
                                active_soft_mask,
                                &mut soft_mask_cache,
                            )?;
                            pattern_stroke = true;
                        } else if let Some(selection) = stroke_pattern {
                            let mark = tiling_pattern_mark(&vm, selection, bbox, false)?;
                            let op =
                                stroke_pattern_clip(&vm, mark, bbox, segments.clone(), even_odd);
                            push_mark_op(
                                &mut frames,
                                &mut list,
                                op,
                                &vm,
                                active_soft_mask,
                                &mut soft_mask_cache,
                            )?;
                            pattern_stroke = true;
                        }
                    }
                    let path_fill = fill && !pattern_fill;
                    let path_stroke = stroke && !pattern_stroke;
                    if path_fill || path_stroke {
                        let op = DrawOp::Path {
                            segments,
                            bbox,
                            fill: path_fill.then(|| paint_color(&vm, true)),
                            stroke: path_stroke.then(|| Box::new(paint_color(&vm, false))),
                            width: stroke_width(&vm),
                            stroke_style: stroke_style(&vm),
                            even_odd,
                            glyph: None,
                            rect_aa: false,
                            blend: blend_mode(&vm),
                        };
                        push_mark_op(
                            &mut frames,
                            &mut list,
                            op,
                            &vm,
                            active_soft_mask,
                            &mut soft_mask_cache,
                        )?;
                    }
                }
                HostCommandOpcode::ShowImage => {
                    let op = show_image_op(&vm, &args)?;
                    push_mark_op(
                        &mut frames,
                        &mut list,
                        op,
                        &vm,
                        active_soft_mask,
                        &mut soft_mask_cache,
                    )?;
                }
                HostCommandOpcode::ShowShading => {
                    let op = show_shading_op(&vm, &args)?;
                    push_mark_op(
                        &mut frames,
                        &mut list,
                        op,
                        &vm,
                        active_soft_mask,
                        &mut soft_mask_cache,
                    )?;
                }
                HostCommandOpcode::SetSoftMask => {
                    active_soft_mask = Some(args[0].max(0.0).trunc() as u32);
                }
                HostCommandOpcode::ClearSoftMask => active_soft_mask = None,
                HostCommandOpcode::Clip | HostCommandOpcode::Eoclip => {
                    if !raw.is_empty() {
                        let ctm = context_matrix(&vm);
                        let segments = transform_segments(&raw, ctm);
                        raw.clear();
                        let bbox = segment_bbox(&segments);
                        frames.push(OutputFrame {
                            group: None,
                            clip: Some(ClipFrame {
                                bbox,
                                segments: segments.into(),
                                even_odd: opcode == HostCommandOpcode::Eoclip,
                            }),
                            ops: Vec::new(),
                        });
                    }
                }
                HostCommandOpcode::SaveState => {
                    save_depths.push(frames.len());
                    shading_saves.push((
                        fill_shading,
                        stroke_shading,
                        fill_pattern,
                        stroke_pattern,
                    ));
                }
                HostCommandOpcode::RestoreState => {
                    if let Some(depth) = save_depths.pop() {
                        close_frames_to(&mut frames, &mut list, depth)?;
                    }
                    if let Some((fill, stroke, fill_pat, stroke_pat)) = shading_saves.pop() {
                        fill_shading = fill;
                        stroke_shading = stroke;
                        fill_pattern = fill_pat;
                        stroke_pattern = stroke_pat;
                    }
                }
                HostCommandOpcode::BeginGroup => {
                    frames.push(begin_group_frame(&vm, args[0].max(0.0).trunc() as u32)?);
                }
                HostCommandOpcode::EndGroup => {
                    let group_index = frames
                        .iter()
                        .rposition(|frame| frame.group.is_some())
                        .ok_or_else(|| display_list_unsupported(HostCommandOpcode::EndGroup))?;
                    close_frames_to(&mut frames, &mut list, group_index + 1)?;
                    let frame = frames
                        .pop()
                        .ok_or_else(|| display_list_unsupported(HostCommandOpcode::EndGroup))?;
                    close_output_frame(&mut frames, &mut list, frame);
                }
                HostCommandOpcode::SetFillShading => {
                    fill_shading = Some(shading_selection(&args));
                    fill_pattern = None;
                }
                HostCommandOpcode::SetStrokeShading => {
                    stroke_shading = Some(shading_selection(&args));
                    stroke_pattern = None;
                }
                HostCommandOpcode::SetFillPattern => {
                    fill_pattern = Some(pattern_selection(&args));
                    fill_shading = None;
                }
                HostCommandOpcode::SetStrokePattern => {
                    stroke_pattern = Some(pattern_selection(&args));
                    stroke_shading = None;
                }
                HostCommandOpcode::SetFillColor => {
                    fill_shading = None;
                    fill_pattern = None;
                }
                HostCommandOpcode::SetStrokeColor => {
                    stroke_shading = None;
                    stroke_pattern = None;
                }
                HostCommandOpcode::ShowText | HostCommandOpcode::ShowTextWide => {
                    return Err(display_list_unsupported(opcode));
                }
                _ => {}
            }
        }
        match outcome {
            StepOutcome::Executed => {}
            StepOutcome::Completed | StepOutcome::PageBoundary | StepOutcome::Breakpoint => break,
        }
    }
    close_frames_to(&mut frames, &mut list, 0)?;
    Ok(list)
}

/// Runs a VM-target [`PageContent`] and records its text host commands into a
/// [`LayoutPage`] suitable for text extraction and layout comparison against
/// the legacy interpreter.
pub fn layout_page_from_page_content(content: &PageContent) -> Result<LayoutPage, String> {
    let mut vm = Vm::<()>::default();
    content
        .restore_vm(&mut vm)
        .map_err(|error| format!("vm page content restore: {error}"))?;
    let mut interp = ContentInterpreter::new(LayoutPage::new(0, PageBox::default()));
    let mut recorder = GlyphRecorder::new();
    let mut steps = 0u64;
    loop {
        let outcome = vm.step().map_err(page_output_error)?;
        steps = steps.saturating_add(1);
        if steps > 2_000_000 {
            return Err("vm page output exceeded its step limit".to_string());
        }
        let emitted = vm.take_host_commands();
        for command in emitted {
            let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
                continue;
            };
            match opcode {
                HostCommandOpcode::ShowText => {
                    let font_id = command.args[0].max(0.0).trunc() as u32;
                    let code = command.args[7].max(0.0).trunc() as u32;
                    let paint = (f64::from(command.args[5]), f64::from(command.args[6]));
                    let state = text_state(&vm);
                    let ctm = context_matrix(&vm);
                    recorder.record(&mut interp, &vm, font_id, code, paint, &state, ctm);
                }
                HostCommandOpcode::ShowTextWide => {
                    let font_id = command.args[0].max(0.0).trunc() as u32;
                    let code = ((command.args[1].max(0.0).trunc() as u32) << 16)
                        | command.args[2].max(0.0).trunc() as u32;
                    let state = text_state(&vm);
                    let ctm = context_matrix(&vm);
                    let a = f64::from(vm.read_host(HostRegister::TextMatrixA));
                    let b = f64::from(vm.read_host(HostRegister::TextMatrixB));
                    let c = f64::from(vm.read_host(HostRegister::TextMatrixC));
                    let d = f64::from(vm.read_host(HostRegister::TextMatrixD));
                    let mut e = f64::from(vm.read_host(HostRegister::TextMatrixE));
                    let mut f = f64::from(vm.read_host(HostRegister::TextMatrixF));
                    let metrics = vm.font_metrics(font_id).cloned();
                    let width = metrics
                        .as_ref()
                        .map_or(0.0, |metrics| f64::from(metrics.width_for_code(code)));
                    let vertical = metrics.as_ref().is_some_and(FontMetrics::is_vertical);
                    let advance = if vertical {
                        width * state.font_size + state.char_spacing
                    } else {
                        (width * state.font_size + state.char_spacing) * state.h_scale
                    };
                    if vertical {
                        e -= advance * c;
                        f -= advance * d;
                    } else {
                        e -= advance * a;
                        f -= advance * b;
                    }
                    recorder.record(&mut interp, &vm, font_id, code, (e, f), &state, ctm);
                }
                _ => {}
            }
        }
        match outcome {
            StepOutcome::Executed => {}
            StepOutcome::Completed | StepOutcome::PageBoundary | StepOutcome::Breakpoint => break,
        }
    }
    interp.page.group();
    Ok(interp.page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps_vm::{compile_program, parse_ps_program};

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
            &parse_ps_program("0.5 setfillalpha 1 0 0 1 10 20 concat 7 showimageid")
                .expect("parse"),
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
        let program = compile_program(
            &parse_ps_program("1 0 0 1 10 20 concat 3 showshading").expect("parse"),
        );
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
            &parse_ps_program(
                "2 setlinewidth 3 1 0 0 1 0 0 setstrokeshading 0 0 10 10 rect stroke",
            )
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
    fn display_list_from_vm_content_reports_unsupported_ops() {
        let mut vm = Vm::<()>::default();
        let mut metrics = FontMetrics::new_with_code_bytes(vec![0.0; 128], 0.5, 1);
        metrics.widths[0x41] = 0.6;
        vm.define_font(1, metrics);
        let program = compile_program(
            &parse_ps_program("1 setfontid 12 setfontsize 1 0 0 1 10 20 settextmatrix (A) show")
                .expect("parse"),
        );
        vm.push_compiled(program);
        let content = PageContent::from_vm_minimal(&vm);
        let error = display_list_from_page_content(&content).expect_err("text unsupported");
        assert!(error.contains("ShowText"), "{error}");
    }
}
