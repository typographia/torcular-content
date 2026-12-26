//! Output adapters that translate a VM page execution into the legacy
//! [`torcular_layout::LayoutPage`] (and, in later slices, a
//! `DisplayList`).  The VM remains the execution source; these builders only
//! consume its host-command stream and resource tables.

use std::sync::Arc;

use torcular_display::{
    BlendMode, ClipPoint, ClipStroke, DisplayList, DrawOp, GlyphOutline, ImageColorSpace,
    ImageData, ImageFilter as DisplayImageFilter, InkPass, PathSegment, ShadingData, ShadingKind,
    StrokeCap, StrokeJoin, StrokeStyle,
};
use torcular_layout::{LayoutPage, PageBox, Point, Rect};

#[cfg(test)]
use super::{VmPattern, VmSoftMask};
#[cfg(test)]
use torcular_display::TilingPatternData;

use super::pdf_resources::{cell_command_style, CellCommandStyle};
use super::{
    ContextRegister, FontMetrics, HostCommandOpcode, HostRegister, ImageAlphaKind, ImageFilter,
    ImageSpec, PageContent, StepOutcome, Vm, VmShading, VmShadingKind, VmTileCommand, VmTileStyle,
};
use crate::{ContentInterpreter, DecodedText, GlyphInput, TextState};

mod text;
use text::{
    convert_cell_commands, push_mark_op, soft_mask_op, tiling_pattern_mark, tiling_pattern_op,
    TextGlyphContext, TextOutput, TextSink,
};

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
        linear: (f64, f64, f64, f64),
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
        let (a, b, c, d) = linear;
        let text_matrix = crate::Matrix::new(a, b, c, d, paint.0, paint.1);
        interp.text_matrix = text_matrix;
        let trm = state.rendering_matrix(text_matrix, ctm);
        let corners = [
            trm.apply_xy(0.0, -0.25),
            trm.apply_xy(width, -0.25),
            trm.apply_xy(width, 0.75),
            trm.apply_xy(0.0, 0.75),
        ];
        let mut left = f64::INFINITY;
        let mut right = f64::NEG_INFINITY;
        let mut bottom = f64::INFINITY;
        let mut top = f64::NEG_INFINITY;
        for (x, y) in corners {
            left = left.min(x);
            right = right.max(x);
            bottom = bottom.min(y);
            top = top.max(y);
        }
        let bbox = Rect::new(
            crate::to_micro(left).min(crate::to_micro(right)),
            crate::to_micro(bottom).min(crate::to_micro(top)),
            crate::to_micro(left).max(crate::to_micro(right)),
            crate::to_micro(bottom).max(crate::to_micro(top)),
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
    let alpha = if vm.context_registers().is_set(alpha_register) {
        vm.read_context(alpha_register).clamp(0.0, 1.0)
    } else {
        1.0
    };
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

fn stroke_scale(ctm: crate::Matrix) -> f64 {
    ctm.a.abs().max(ctm.b.abs())
}

fn stroke_residual(ctm: crate::Matrix) -> Option<[f32; 6]> {
    let scale = stroke_scale(ctm);
    if scale <= 0.0 {
        return None;
    }
    let x_unit = if ctm.b == 0.0 {
        ctm.a.abs()
    } else {
        ctm.a.hypot(ctm.b)
    };
    let y_unit = if ctm.c == 0.0 {
        ctm.d.abs()
    } else {
        ctm.c.hypot(ctm.d)
    };
    if (x_unit - y_unit).abs() <= 1e-4 * scale.max(1.0) {
        return None;
    }
    Some([
        (ctm.a / scale) as f32,
        (ctm.b / scale) as f32,
        (ctm.c / scale) as f32,
        (ctm.d / scale) as f32,
        0.0,
        0.0,
    ])
}

fn stroke_style(vm: &Vm<()>) -> Option<Arc<StrokeStyle>> {
    let ctm = context_matrix(vm);
    let scale = stroke_scale(ctm);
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
        .map(|register| (f64::from(vm.read_host(register).max(0.0)) * scale) as f32)
        .collect();
    let dash_offset = (f64::from(vm.read_context(ContextRegister::DashPhase)) * scale) as f32;
    let residual = stroke_residual(ctm);
    if cap == StrokeCap::Butt
        && join == StrokeJoin::Miter
        && (miter_limit - 10.0).abs() < f32::EPSILON
        && dash.is_empty()
        && residual.is_none()
    {
        return None;
    }
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit,
        dash,
        dash_offset,
        residual,
    }))
}

fn stroke_width(vm: &Vm<()>) -> f32 {
    let width = vm.read_context(ContextRegister::LineWidth);
    let width = if width > 0.0 { width } else { 1.0 };
    (f64::from(width) * stroke_scale(context_matrix(vm))) as f32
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
    let dash: Vec<f32> = style.dash[..count]
        .iter()
        .map(|value| value.max(0.0))
        .collect();
    let miter_limit = if style.miter_limit > 0.0 {
        style.miter_limit
    } else {
        10.0
    };
    if cap == StrokeCap::Butt
        && join == StrokeJoin::Miter
        && (miter_limit - 10.0).abs() < f32::EPSILON
        && dash.is_empty()
    {
        return None;
    }
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit,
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

#[cold]
fn soft_mask_missing(mask_id: u32) -> String {
    format!("vm display list soft mask {mask_id} is not registered")
}

struct GroupFrame {
    alpha: f32,
    blend: BlendMode,
    isolated: bool,
    knockout: bool,
    gray: bool,
    passthrough: bool,
    /// A soft mask applied to the whole group instead of each mark.
    mask: Option<u32>,
    /// The mask selection in force at the invocation; restored on close.
    previous_mask: Option<u32>,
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

fn close_output_frame(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    frame: OutputFrame,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
) -> Result<Option<Option<u32>>, String> {
    if frame.group.as_ref().is_some_and(|group| group.passthrough) {
        let group = frame.group.expect("checked above");
        for op in frame.ops {
            push_output_op(frames, list, op);
        }
        return Ok(Some(group.previous_mask));
    }
    let mut restore_mask = None;
    let op = if let Some(group) = frame.group {
        restore_mask = Some(group.previous_mask);
        let mut op = DrawOp::Group {
            alpha: group.alpha,
            blend: group.blend,
            isolated: group.isolated,
            knockout: group.knockout,
            gray: group.gray,
            ops: frame.ops,
        };
        if let Some(mask_id) = group.mask {
            let mask = vm
                .soft_mask_spec(mask_id)
                .ok_or_else(|| format!("vm display list soft mask {mask_id} is not registered"))?;
            op = soft_mask_op(vm, mask, cache, mask_id, vec![op])?;
        }
        op
    } else if let Some(clip) = frame.clip {
        let mut ops = frame.ops;
        if clip.segments.is_empty() && ops.len() == 1 {
            if let DrawOp::Clip {
                bbox: inner,
                stroke: None,
                ..
            } = &ops[0]
            {
                if clip.bbox.left <= inner.left
                    && clip.bbox.bottom <= inner.bottom
                    && clip.bbox.right >= inner.right
                    && clip.bbox.top >= inner.top
                {
                    let op = ops.pop().expect("checked one op");
                    push_output_op(frames, list, op);
                    return Ok(None);
                }
            }
        }
        DrawOp::Clip {
            bbox: clip.bbox,
            segments: clip.segments,
            even_odd: clip.even_odd,
            stroke: None,
            ops,
        }
    } else {
        return Ok(None);
    };
    push_output_op(frames, list, op);
    Ok(restore_mask)
}

fn close_frames_to(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    depth: usize,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
) -> Result<Option<Option<u32>>, String> {
    let mut restore_mask = None;
    while frames.len() > depth {
        let frame = frames
            .pop()
            .ok_or_else(|| display_list_unsupported(HostCommandOpcode::RestoreState))?;
        if let Some(mask) = close_output_frame(frames, list, frame, vm, cache)? {
            restore_mask = Some(mask);
        }
    }
    Ok(restore_mask)
}

fn begin_group_frame(
    vm: &Vm<()>,
    flags: u32,
    previous_mask: Option<u32>,
) -> Result<OutputFrame, String> {
    if flags & (4 | 16) != 0 {
        return Err(display_list_unsupported(HostCommandOpcode::BeginGroup));
    }
    let isolated = flags & 1 != 0;
    let knockout = flags & 8 != 0;
    let alpha = paint_color(vm, true)[3];
    let blend = blend_mode(vm);
    let passthrough = alpha >= 0.999 && blend == BlendMode::Normal && !isolated && !knockout;
    Ok(OutputFrame {
        group: Some(GroupFrame {
            alpha,
            blend,
            isolated,
            knockout,
            gray: isolated && flags & 2 != 0,
            passthrough,
            mask: None,
            previous_mask,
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

pub(super) fn shading_selection(args: &[f32; 8]) -> ShadingSelection {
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

impl ShadingSelection {
    pub(super) fn translated(self, base: Option<crate::Matrix>) -> Self {
        match base {
            Some(base) => Self {
                id: self.id,
                matrix: self.matrix.then(base),
            },
            None => self,
        }
    }
}

pub(super) fn shading_mark_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    alpha: f32,
    blend: BlendMode,
) -> Result<DrawOp, String> {
    let shading = vm
        .shading_spec(selection.id)
        .ok_or_else(|| format!("vm display list shading {} is not registered", selection.id))?;
    let data = shading_from_vm(shading, selection.matrix)?;
    let shading_bbox = match &data.kind {
        ShadingKind::Sampled { bounds, .. } => *bounds,
        _ => bbox,
    };
    Ok(DrawOp::Shading {
        bbox: shading_bbox,
        shading: Arc::new(data),
        alpha,
        flip_y: selection.matrix.d < 0.0,
        blend,
    })
}

pub(super) fn shading_clip_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    even_odd: bool,
    segments: Vec<PathSegment>,
    alpha: f32,
    blend: BlendMode,
) -> Result<DrawOp, String> {
    let shading_op = shading_mark_op(vm, selection, bbox, alpha, blend)?;
    let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![shading_op],
    })
}

fn selected_shading_mark(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let alpha = paint_color(vm, fill)[3];
    shading_mark_op(vm, selection, bbox, alpha, blend_mode(vm))
}

fn selected_shading_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    even_odd: bool,
    segments: Vec<PathSegment>,
    fill: bool,
) -> Result<DrawOp, String> {
    let alpha = paint_color(vm, fill)[3];
    shading_clip_op(
        vm,
        selection,
        bbox,
        even_odd,
        segments,
        alpha,
        blend_mode(vm),
    )
}

#[derive(Clone, Copy)]
struct PatternSelection {
    id: u32,
    matrix: crate::Matrix,
}

pub(super) fn pattern_selection(args: &[f32; 8]) -> PatternSelection {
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

impl PatternSelection {
    pub(super) fn translated(self, base: Option<crate::Matrix>) -> Self {
        match base {
            Some(base) => Self {
                id: self.id,
                matrix: self.matrix.then(base),
            },
            None => self,
        }
    }
}

pub(super) fn stroke_pattern_clip_with(
    width: f32,
    style: Option<Arc<StrokeStyle>>,
    mark: DrawOp,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> DrawOp {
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

fn stroke_pattern_clip(
    vm: &Vm<()>,
    mark: DrawOp,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> DrawOp {
    stroke_pattern_clip_with(
        stroke_width(vm),
        stroke_style(vm),
        mark,
        bbox,
        segments,
        even_odd,
    )
}

fn show_shading_mark(
    vm: &Vm<()>,
    id: u32,
    command: crate::Matrix,
    alpha: f32,
    blend: BlendMode,
) -> Result<DrawOp, String> {
    let shading = vm
        .shading_spec(id)
        .ok_or_else(|| format!("vm display list shading {id} is not registered"))?;
    let data = shading_from_vm(shading, command)?;
    let bbox = match &data.kind {
        ShadingKind::Sampled { bounds, .. } => *bounds,
        _ => PageBox::default().crop,
    };
    Ok(DrawOp::Shading {
        bbox,
        shading: Arc::new(data),
        alpha,
        flip_y: command.d < 0.0,
        blend,
    })
}

pub(super) fn show_shading_op_at(
    vm: &Vm<()>,
    id: u32,
    command: crate::Matrix,
    alpha: f32,
    blend: BlendMode,
) -> Result<DrawOp, String> {
    show_shading_mark(vm, id, command, alpha, blend)
}

fn show_shading_op(vm: &Vm<()>, args: &[f32; 8]) -> Result<DrawOp, String> {
    let id = args[0].max(0.0).trunc() as u32;
    let command = crate::Matrix::new(
        f64::from(args[1]),
        f64::from(args[2]),
        f64::from(args[3]),
        f64::from(args[4]),
        f64::from(args[5]),
        f64::from(args[6]),
    );
    show_shading_mark(vm, id, command, paint_color(vm, true)[3], blend_mode(vm))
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

struct CmykRecording {
    depth: u32,
    alpha: f32,
    blend: BlendMode,
    previous_mask: Option<u32>,
    commands: Vec<VmTileCommand>,
}

/// Runs a VM-target [`PageContent`] and converts its path and paint host
/// commands into a [`DisplayList`].  Path/paint ops, images, `sh` shadings,
/// clip scopes, isolated/gray groups, soft-masked path/image/shading marks
/// (with path/image mask cells), fill/stroke shading and tiling patterns,
/// and ShowText/ShowTextWide glyphs (embedded font programs, substitute
/// fallback for unembedded metrics, render modes, wide matrices and text
/// clips) are converted; unregistered text fonts and unsupported nested cell
/// commands are rejected with an error so callers keep the legacy path for
/// those pages until the remaining output slices land.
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
    let mut cmyk_record: Option<CmykRecording> = None;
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
    let mut text = TextOutput::new();
    let mut pending_text_matrix: Option<(f64, f64, f64, f64, f64, f64)> = None;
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
            if let Some(record) = cmyk_record.as_mut() {
                match opcode {
                    HostCommandOpcode::BeginGroup => record.depth = record.depth.saturating_add(1),
                    HostCommandOpcode::EndGroup if record.depth == 0 => {
                        let record = cmyk_record.take().expect("record checked above");
                        let cmy = convert_cell_commands(
                            &record.commands,
                            &vm,
                            None,
                            false,
                            Some(InkPass::Cmy),
                        )?;
                        let k = convert_cell_commands(
                            &record.commands,
                            &vm,
                            None,
                            false,
                            Some(InkPass::K),
                        )?;
                        let mut op = DrawOp::CmykGroup {
                            alpha: record.alpha,
                            blend: record.blend,
                            cmy: cmy.ops,
                            k: k.ops,
                            icc: None,
                            intent: 0,
                            bpc: None,
                        };
                        if let Some(mask_id) = record.previous_mask {
                            let mask = vm
                                .soft_mask_spec(mask_id)
                                .ok_or_else(|| soft_mask_missing(mask_id))?;
                            op = soft_mask_op(&vm, mask, &mut soft_mask_cache, mask_id, vec![op])?;
                        }
                        push_output_op(&mut frames, &mut list, op);
                        active_soft_mask = record.previous_mask;
                        continue;
                    }
                    HostCommandOpcode::EndGroup => {
                        record.depth = record.depth.saturating_sub(1);
                    }
                    _ => {}
                }
                match cell_command_style(opcode) {
                    CellCommandStyle::Skip => {}
                    CellCommandStyle::Unstyled => record.commands.push(VmTileCommand {
                        opcode: opcode as u16,
                        args,
                        style: None,
                    }),
                    CellCommandStyle::Styled => {
                        let style = vm.tile_style_snapshot();
                        record.commands.push(VmTileCommand {
                            opcode: opcode as u16,
                            args,
                            style: Some(style),
                        });
                    }
                    CellCommandStyle::PageDevice => {
                        return Err(
                            "page-device commands inside a CMYK transparency group are not supported"
                                .to_string(),
                        );
                    }
                }
                continue;
            }
            text.refresh_render_mode(&vm);
            if !matches!(
                opcode,
                HostCommandOpcode::ShowText
                    | HostCommandOpcode::ShowTextWide
                    | HostCommandOpcode::SetTextMatrix
            ) {
                text.flush_clip(&mut frames);
            }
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
                        let even_odd = opcode == HostCommandOpcode::Eoclip;
                        let segments = transform_segments(&raw, ctm);
                        raw.clear();
                        let bbox = segment_bbox(&segments);
                        let segments =
                            crate::interp::simplify_clip_segments(segments, bbox, even_odd);
                        frames.push(OutputFrame {
                            group: None,
                            clip: Some(ClipFrame {
                                bbox,
                                segments: segments.into(),
                                even_odd,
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
                        if let Some(mask) = close_frames_to(
                            &mut frames,
                            &mut list,
                            depth,
                            &vm,
                            &mut soft_mask_cache,
                        )? {
                            active_soft_mask = mask;
                        }
                    }
                    if let Some((fill, stroke, fill_pat, stroke_pat)) = shading_saves.pop() {
                        fill_shading = fill;
                        stroke_shading = stroke;
                        fill_pattern = fill_pat;
                        stroke_pattern = stroke_pat;
                    }
                }
                HostCommandOpcode::BeginGroup => {
                    let flags = args[0].max(0.0).trunc() as u32;
                    let previous_mask = active_soft_mask;
                    active_soft_mask = None;
                    if flags & 16 != 0 {
                        cmyk_record = Some(CmykRecording {
                            depth: 0,
                            alpha: paint_color(&vm, true)[3],
                            blend: blend_mode(&vm),
                            previous_mask,
                            commands: Vec::new(),
                        });
                    } else if flags & 4 != 0 {
                        frames.push(OutputFrame {
                            group: Some(GroupFrame {
                                alpha: 1.0,
                                blend: blend_mode(&vm),
                                isolated: false,
                                knockout: false,
                                gray: false,
                                passthrough: false,
                                mask: previous_mask,
                                previous_mask,
                            }),
                            clip: None,
                            ops: Vec::new(),
                        });
                    } else {
                        frames.push(begin_group_frame(&vm, flags, previous_mask)?);
                    }
                }
                HostCommandOpcode::EndGroup => {
                    let group_index = frames
                        .iter()
                        .rposition(|frame| frame.group.is_some())
                        .ok_or_else(|| display_list_unsupported(HostCommandOpcode::EndGroup))?;
                    if let Some(mask) = close_frames_to(
                        &mut frames,
                        &mut list,
                        group_index + 1,
                        &vm,
                        &mut soft_mask_cache,
                    )? {
                        active_soft_mask = mask;
                    }
                    let frame = frames
                        .pop()
                        .ok_or_else(|| display_list_unsupported(HostCommandOpcode::EndGroup))?;
                    if let Some(mask) = close_output_frame(
                        &mut frames,
                        &mut list,
                        frame,
                        &vm,
                        &mut soft_mask_cache,
                    )? {
                        active_soft_mask = mask;
                    }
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
                HostCommandOpcode::SetTextMatrix => {
                    pending_text_matrix = Some((
                        f64::from(args[0]),
                        f64::from(args[1]),
                        f64::from(args[2]),
                        f64::from(args[3]),
                        f64::from(args[4]),
                        f64::from(args[5]),
                    ));
                }
                HostCommandOpcode::ShowText => {
                    let font_id = args[0].max(0.0).trunc() as u32;
                    let code = args[7].max(0.0).trunc() as u32;
                    let linear = (
                        f64::from(args[1]),
                        f64::from(args[2]),
                        f64::from(args[3]),
                        f64::from(args[4]),
                    );
                    let paint = (f64::from(args[5]), f64::from(args[6]));
                    let selections = TextPaintSelections::new(
                        fill_shading,
                        stroke_shading,
                        fill_pattern,
                        stroke_pattern,
                    );
                    let context = TextGlyphContext::from_vm(
                        &vm,
                        selections,
                        context_matrix(&vm),
                        text.render_mode(),
                    );
                    let mut sink = TextSink::new(
                        &mut frames,
                        &mut list,
                        active_soft_mask,
                        &mut soft_mask_cache,
                    );
                    text.emit_glyph(&vm, &mut sink, context, font_id, code, linear, paint)?;
                }
                HostCommandOpcode::ShowTextWide => {
                    let font_id = args[0].max(0.0).trunc() as u32;
                    let code =
                        ((args[1].max(0.0).trunc() as u32) << 16) | args[2].max(0.0).trunc() as u32;
                    let (a, b, c, d, e, f) = pending_text_matrix.take().unwrap_or_else(|| {
                        (
                            f64::from(vm.read_host(HostRegister::TextMatrixA)),
                            f64::from(vm.read_host(HostRegister::TextMatrixB)),
                            f64::from(vm.read_host(HostRegister::TextMatrixC)),
                            f64::from(vm.read_host(HostRegister::TextMatrixD)),
                            f64::from(vm.read_host(HostRegister::TextMatrixE)),
                            f64::from(vm.read_host(HostRegister::TextMatrixF)),
                        )
                    });
                    let selections = TextPaintSelections::new(
                        fill_shading,
                        stroke_shading,
                        fill_pattern,
                        stroke_pattern,
                    );
                    let context = TextGlyphContext::from_vm(
                        &vm,
                        selections,
                        context_matrix(&vm),
                        text.render_mode(),
                    );
                    let mut sink = TextSink::new(
                        &mut frames,
                        &mut list,
                        active_soft_mask,
                        &mut soft_mask_cache,
                    );
                    text.emit_glyph(&vm, &mut sink, context, font_id, code, (a, b, c, d), (e, f))?;
                }
                _ => {}
            }
        }
        match outcome {
            StepOutcome::Executed => {}
            StepOutcome::Completed | StepOutcome::PageBoundary | StepOutcome::Breakpoint => break,
        }
    }
    if cmyk_record.is_some() {
        return Err("vm display list CMYK transparency group was not closed".to_string());
    }
    text.refresh_render_mode(&vm);
    text.flush_clip(&mut frames);
    close_frames_to(&mut frames, &mut list, 0, &vm, &mut soft_mask_cache)?;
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
    let mut pending_text_matrix: Option<(f64, f64, f64, f64, f64, f64)> = None;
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
                    let linear = (
                        f64::from(command.args[1]),
                        f64::from(command.args[2]),
                        f64::from(command.args[3]),
                        f64::from(command.args[4]),
                    );
                    let paint = (f64::from(command.args[5]), f64::from(command.args[6]));
                    let state = text_state(&vm);
                    let ctm = context_matrix(&vm);
                    recorder.record(&mut interp, &vm, font_id, code, linear, paint, &state, ctm);
                }
                HostCommandOpcode::SetTextMatrix => {
                    pending_text_matrix = Some((
                        f64::from(command.args[0]),
                        f64::from(command.args[1]),
                        f64::from(command.args[2]),
                        f64::from(command.args[3]),
                        f64::from(command.args[4]),
                        f64::from(command.args[5]),
                    ));
                }
                HostCommandOpcode::ShowTextWide => {
                    let font_id = command.args[0].max(0.0).trunc() as u32;
                    let code = ((command.args[1].max(0.0).trunc() as u32) << 16)
                        | command.args[2].max(0.0).trunc() as u32;
                    let state = text_state(&vm);
                    let ctm = context_matrix(&vm);
                    let (a, b, c, d, e, f) = pending_text_matrix.take().unwrap_or_else(|| {
                        (
                            f64::from(vm.read_host(HostRegister::TextMatrixA)),
                            f64::from(vm.read_host(HostRegister::TextMatrixB)),
                            f64::from(vm.read_host(HostRegister::TextMatrixC)),
                            f64::from(vm.read_host(HostRegister::TextMatrixD)),
                            f64::from(vm.read_host(HostRegister::TextMatrixE)),
                            f64::from(vm.read_host(HostRegister::TextMatrixF)),
                        )
                    });
                    recorder.record(
                        &mut interp,
                        &vm,
                        font_id,
                        code,
                        (a, b, c, d),
                        (e, f),
                        &state,
                        ctm,
                    );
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
mod tests;

fn glyph_outline(segments: &[PathSegment], origin: Point) -> Arc<GlyphOutline> {
    let to_clip = |point: Point| ClipPoint {
        x: (point.x.wrapping_sub(origin.x)) as f32 / 1_000_000.0,
        y: (point.y.wrapping_sub(origin.y)) as f32 / 1_000_000.0,
    };
    let mut normalized: Vec<PathSegment<ClipPoint>> = Vec::with_capacity(segments.len());
    for segment in segments {
        normalized.push(match segment {
            PathSegment::MoveTo(point) => PathSegment::MoveTo(to_clip(*point)),
            PathSegment::LineTo(point) => PathSegment::LineTo(to_clip(*point)),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => PathSegment::CubicTo {
                control1: to_clip(*control1),
                control2: to_clip(*control2),
                to: to_clip(*to),
            },
            PathSegment::Close => PathSegment::Close,
        });
    }
    Arc::new(GlyphOutline {
        segments: normalized,
        shape: crate::interp::glyph_shape_hash(segments, origin),
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct TextPaintSelections {
    fill_shading: Option<ShadingSelection>,
    stroke_shading: Option<ShadingSelection>,
    fill_pattern: Option<PatternSelection>,
    stroke_pattern: Option<PatternSelection>,
}

impl TextPaintSelections {
    pub(in crate::ps_vm::output) fn new(
        fill_shading: Option<ShadingSelection>,
        stroke_shading: Option<ShadingSelection>,
        fill_pattern: Option<PatternSelection>,
        stroke_pattern: Option<PatternSelection>,
    ) -> Self {
        Self {
            fill_shading,
            stroke_shading,
            fill_pattern,
            stroke_pattern,
        }
    }

    fn fill_shading(&self) -> Option<ShadingSelection> {
        self.fill_shading
    }

    fn stroke_shading(&self) -> Option<ShadingSelection> {
        self.stroke_shading
    }

    fn fill_pattern(&self) -> Option<PatternSelection> {
        self.fill_pattern
    }

    fn stroke_pattern(&self) -> Option<PatternSelection> {
        self.stroke_pattern
    }
}

fn cell_paint_color(
    style: &VmTileStyle,
    fill: bool,
    ink: Option<InkPass>,
) -> Result<[f32; 4], String> {
    let base = tile_paint_color(style, fill);
    let Some(pass) = ink else {
        return Ok(base);
    };
    let entry = if fill { &style.fill } else { &style.stroke };
    if entry[3].round() as i32 != 4 {
        return Err(format!(
            "vm display list CMYK transparency group {} colour is not DeviceCMYK",
            if fill { "fill" } else { "stroke" }
        ));
    }
    let mut color = crate::interp::ink_pass_color(pass, &[entry[4], entry[5], entry[6], entry[7]]);
    color[3] = base[3];
    Ok(color)
}

fn cell_ctm(ctm: [f32; 6], base: Option<crate::Matrix>) -> crate::Matrix {
    let matrix = tile_matrix(ctm);
    match base {
        Some(base) => matrix.then(base),
        None => matrix,
    }
}

struct CellStateSave {
    fill_shading: Option<ShadingSelection>,
    stroke_shading: Option<ShadingSelection>,
    fill_pattern: Option<PatternSelection>,
    stroke_pattern: Option<PatternSelection>,
    active_soft_mask: Option<u32>,
}

fn find_group_end(commands: &[VmTileCommand], start: usize) -> Option<usize> {
    let mut depth = 0u32;
    for (offset, command) in commands[start + 1..].iter().enumerate() {
        let opcode = HostCommandOpcode::from_u16(command.opcode)?;
        match opcode {
            HostCommandOpcode::BeginGroup => depth = depth.saturating_add(1),
            HostCommandOpcode::EndGroup => {
                if depth == 0 {
                    return Some(start + 1 + offset);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    None
}
