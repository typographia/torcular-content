//! Output adapters that translate a VM page execution into the legacy
//! [`torcular_layout::LayoutPage`] (and, in later slices, a
//! `DisplayList`).  The VM remains the execution source; these builders only
//! consume its host-command stream and resource tables.

use std::sync::Arc;

use torcular_display::{
    BlendMode, DisplayList, DrawOp, PathSegment, StrokeCap, StrokeJoin, StrokeStyle,
};
use torcular_layout::{LayoutPage, PageBox, Point, Rect};

use super::{
    ContextRegister, FontMetrics, HostCommandOpcode, HostRegister, PageContent, StepOutcome, Vm,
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
            if (0x20..=0x7e).contains(&byte) || byte >= 0xa0 {
                DecodedText::Char(char::from(byte))
            } else {
                DecodedText::Unmapped
            }
        }
        2 => {
            let value = code & 0xffff;
            unsigned_to_text(value)
        }
        _ => DecodedText::Unmapped,
    }
}

fn unsigned_to_text(value: u32) -> DecodedText {
    if value == 0 {
        return DecodedText::Unmapped;
    }
    char::from_u32(value).map_or(DecodedText::Unmapped, DecodedText::Char)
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

/// Runs a VM-target [`PageContent`] and converts its path and paint host
/// commands into a [`DisplayList`].  Path/paint ops, clip scopes and
/// isolated/gray transparency groups are converted; text, images, shadings,
/// patterns and soft masks are rejected with an error so callers keep the
/// legacy path for those pages until the remaining output slices land.
pub fn display_list_from_page_content(content: &PageContent) -> Result<DisplayList, String> {
    let mut vm = Vm::<()>::default();
    content
        .restore_vm(&mut vm)
        .map_err(|error| format!("vm page content restore: {error}"))?;
    let mut list = DisplayList::default();
    let mut frames: Vec<OutputFrame> = Vec::new();
    let mut save_depths: Vec<usize> = Vec::new();
    let mut raw: Vec<RawSegment> = Vec::new();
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
                    let op = DrawOp::Path {
                        segments,
                        bbox,
                        fill: fill.then(|| paint_color(&vm, true)),
                        stroke: stroke.then(|| Box::new(paint_color(&vm, false))),
                        width: stroke_width(&vm),
                        stroke_style: stroke_style(&vm),
                        even_odd,
                        glyph: None,
                        rect_aa: false,
                        blend: blend_mode(&vm),
                    };
                    push_output_op(&mut frames, &mut list, op);
                }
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
                HostCommandOpcode::SaveState => save_depths.push(frames.len()),
                HostCommandOpcode::RestoreState => {
                    if let Some(depth) = save_depths.pop() {
                        close_frames_to(&mut frames, &mut list, depth)?;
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
                HostCommandOpcode::ShowText
                | HostCommandOpcode::ShowTextWide
                | HostCommandOpcode::ShowImage
                | HostCommandOpcode::ShowShading
                | HostCommandOpcode::SetFillPattern
                | HostCommandOpcode::SetStrokePattern
                | HostCommandOpcode::SetFillShading
                | HostCommandOpcode::SetStrokeShading
                | HostCommandOpcode::SetSoftMask
                | HostCommandOpcode::ClearSoftMask => {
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
