use std::sync::Arc;

use torcular_display::{
    BlendMode, Bpc, DisplayList, DrawOp, IccProfile, ImageColorSpace, ImageData,
    ImageFilter as DisplayImageFilter, InkPass, PathSegment, ShadingData, ShadingKind,
    ShadingSource, StrokeCap, StrokeJoin, StrokeStyle, TilingPatternData,
};
use torcular_layout::{PageBox, Rect};

use super::super::{
    black_point_from_code, blend_mode, cell_ctm, cell_paint_color, find_group_end,
    host_black_point, host_render_intent, nested_cell_op_unsupported, nested_image_missing,
    paint_color, pattern_selection, push_output_op, segment_bbox, stroke_pattern_clip_with,
    style_color, style_policy, tile_blend_mode, tile_matrix, tile_paint_color, tile_stroke_style,
    transform_segments, CellStateSave, ClipFrame, ContextRegister, GroupFrame, HostRegister,
    InkContext, OutputFrame, PatternSelection, RawSegment, Vm, VmTileStyle, INK_FALLBACK,
};
use super::{CellConverter, TextGlyphContext, TextOutput, TextSink};
use crate::ps_vm::{
    HostCommandOpcode, ImageAlphaKind, ImageFilter, ImageSpec, VmShading, VmShadingKind,
    VmSoftMask, VmTileCommand,
};

pub(crate) fn close_cell_output_frame(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    frame: OutputFrame,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    convert: CellConverter,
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
            op = soft_mask_op_with_base(vm, mask, cache, mask_id, base, vec![op], convert)?;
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
        DrawOp::Group {
            alpha: 1.0,
            blend: BlendMode::Normal,
            isolated: false,
            knockout: false,
            gray: false,
            ops: frame.ops,
        }
    };
    push_output_op(frames, list, op);
    Ok(restore_mask)
}

pub(crate) fn close_cell_frames_to(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    depth: usize,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    convert: CellConverter,
) -> Result<Option<Option<u32>>, String> {
    let mut restore_mask = None;
    while frames.len() > depth {
        let frame = frames
            .pop()
            .ok_or_else(|| nested_cell_op_unsupported(HostCommandOpcode::RestoreState))?;
        if let Some(mask) = close_cell_output_frame(frames, list, frame, vm, cache, base, convert)?
        {
            restore_mask = Some(mask);
        }
    }
    Ok(restore_mask)
}

pub(crate) fn cell_group_frame(
    style: Option<&VmTileStyle>,
    flags: u32,
    previous_mask: Option<u32>,
) -> OutputFrame {
    let blend = style.map_or(BlendMode::Normal, |style| tile_blend_mode(style.blend_mode));
    if flags & 4 != 0 {
        return OutputFrame {
            group: Some(GroupFrame {
                alpha: 1.0,
                blend,
                isolated: false,
                knockout: false,
                gray: false,
                passthrough: false,
                mask: previous_mask,
                previous_mask,
            }),
            clip: None,
            ops: Vec::new(),
        };
    }
    let isolated = flags & 1 != 0;
    let knockout = flags & 8 != 0;
    let alpha = style.map_or(1.0, |style| tile_paint_color(style, true)[3]);
    let passthrough = alpha >= 0.999 && blend == BlendMode::Normal && !isolated && !knockout;
    OutputFrame {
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
    }
}

pub(crate) fn convert_cell_commands(
    commands: &[VmTileCommand],
    vm: &Vm<()>,
    base: Option<crate::Matrix>,
    force_outline_text: bool,
    ink: Option<InkContext>,
) -> Result<DisplayList, String> {
    let convert: CellConverter = convert_cell_commands;
    let mut list = DisplayList::default();
    let mut frames: Vec<OutputFrame> = Vec::new();
    let mut save_depths: Vec<usize> = Vec::new();
    let mut state_saves: Vec<CellStateSave> = Vec::new();
    let mut soft_mask_cache: Vec<(u32, Arc<DisplayList>)> = Vec::new();
    let mut raw: Vec<RawSegment> = Vec::new();
    let mut text = TextOutput::new_cell(force_outline_text);
    let mut pending_text_matrix: Option<(f64, f64, f64, f64, f64, f64)> = None;
    let mut fill_shading: Option<ShadingSelection> = None;
    let mut stroke_shading: Option<ShadingSelection> = None;
    let mut fill_pattern: Option<PatternSelection> = None;
    let mut stroke_pattern: Option<PatternSelection> = None;
    let mut active_soft_mask: Option<u32> = None;
    let mut index = 0usize;
    while index < commands.len() {
        let command = &commands[index];
        let Some(opcode) = HostCommandOpcode::from_u16(command.opcode) else {
            index += 1;
            continue;
        };
        let args = &command.args;
        if let Some(style) = &command.style {
            text.refresh_render_mode_from_style(style);
        }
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
                let Some(style) = &command.style else {
                    return Err(format!("vm nested output {opcode:?} has no style snapshot"));
                };
                if raw.is_empty() {
                    index += 1;
                    continue;
                }
                let ctm = cell_ctm(style.ctm, base);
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
                let blend = tile_blend_mode(style.blend_mode);
                let mut pattern_fill = false;
                let mut pattern_stroke = false;
                let (intent, bpc) = style_policy(style);
                if fill {
                    if let Some(selection) = fill_shading {
                        let alpha = style_color(vm, style, true)[3];
                        let op = shading_clip_op(
                            vm,
                            selection.with_policy(intent, bpc),
                            bbox,
                            even_odd,
                            segments.clone(),
                            alpha,
                            blend,
                            ink.as_ref(),
                        )?;
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink.clone(),
                            convert,
                        )?;
                        pattern_fill = true;
                    } else if let Some(selection) = fill_pattern {
                        let color = cell_paint_color(vm, style, true, ink.as_ref())?;
                        let op = tiling_pattern_op_with(
                            vm,
                            selection,
                            bbox,
                            segments.clone(),
                            even_odd,
                            color,
                            blend,
                            ink.clone(),
                            convert,
                        )?;
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink.clone(),
                            convert,
                        )?;
                        pattern_fill = true;
                    }
                }
                if stroke {
                    if let Some(selection) = stroke_shading {
                        let alpha = style_color(vm, style, false)[3];
                        let mark = shading_mark_op(
                            vm,
                            selection.with_policy(intent, bpc),
                            bbox,
                            alpha,
                            blend,
                            ink.as_ref(),
                        )?;
                        let width = if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        };
                        let op = stroke_pattern_clip_with(
                            width,
                            tile_stroke_style(style),
                            mark,
                            bbox,
                            segments.clone(),
                            even_odd,
                        );
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink.clone(),
                            convert,
                        )?;
                        pattern_stroke = true;
                    } else if let Some(selection) = stroke_pattern {
                        let color = cell_paint_color(vm, style, false, ink.as_ref())?;
                        let mark = tiling_pattern_mark_with(
                            vm,
                            selection,
                            bbox,
                            color,
                            blend,
                            ink.clone(),
                            convert,
                        )?;
                        let width = if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        };
                        let op = stroke_pattern_clip_with(
                            width,
                            tile_stroke_style(style),
                            mark,
                            bbox,
                            segments.clone(),
                            even_odd,
                        );
                        push_cell_op(
                            &mut frames,
                            &mut list,
                            op,
                            vm,
                            &mut soft_mask_cache,
                            base,
                            active_soft_mask,
                            ink.clone(),
                            convert,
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
                        fill: if path_fill {
                            Some(cell_paint_color(vm, style, true, ink.as_ref())?)
                        } else {
                            None
                        },
                        stroke: if path_stroke {
                            Some(Box::new(cell_paint_color(vm, style, false, ink.as_ref())?))
                        } else {
                            None
                        },
                        width: if style.line_width > 0.0 {
                            style.line_width
                        } else {
                            1.0
                        },
                        stroke_style: if path_stroke {
                            tile_stroke_style(style)
                        } else {
                            None
                        },
                        even_odd,
                        glyph: None,
                        rect_aa: false,
                        blend,
                    };
                    push_cell_op(
                        &mut frames,
                        &mut list,
                        op,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        active_soft_mask,
                        ink.clone(),
                        convert,
                    )?;
                }
            }
            HostCommandOpcode::ShowImage => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowImage has no style snapshot".to_string());
                };
                let image_id = args[0].max(0.0).trunc() as u32;
                let spec = vm
                    .image_spec(image_id)
                    .ok_or_else(|| nested_image_missing(image_id))?;
                let icc = vm
                    .metadata()
                    .image(image_id)
                    .and_then(|meta| vm.metadata().profile(meta.icc));
                let image = Arc::new(image_data_from_spec(spec, icc)?);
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
                let fill = style_color(vm, style, true);
                if let Some(ink) = &ink {
                    if !crate::interp::image_ink_supported(&image, ink.group.as_ref()) {
                        return Err(INK_FALLBACK.to_string());
                    }
                }
                let (intent, bpc) = style_policy(style);
                let tint = image.image_mask.then_some(fill);
                let op = DrawOp::Image {
                    bbox,
                    image,
                    matrix,
                    tint,
                    ink: ink.as_ref().map(|ink| ink.pass),
                    intent,
                    bpc,
                    alpha: fill[3],
                    blend: tile_blend_mode(style.blend_mode),
                };
                push_cell_op(
                    &mut frames,
                    &mut list,
                    op,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    active_soft_mask,
                    ink.clone(),
                    convert,
                )?;
            }
            HostCommandOpcode::ShowShading => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowShading has no style snapshot".to_string());
                };
                let id = args[0].max(0.0).trunc() as u32;
                let mut command_matrix =
                    tile_matrix([args[1], args[2], args[3], args[4], args[5], args[6]]);
                if let Some(base) = base {
                    command_matrix = command_matrix.then(base);
                }
                let (intent, bpc) = style_policy(style);
                let op = show_shading_op_at(
                    vm,
                    id,
                    command_matrix,
                    style_color(vm, style, true)[3],
                    tile_blend_mode(style.blend_mode),
                    intent,
                    bpc,
                    ink.as_ref(),
                )?;
                push_cell_op(
                    &mut frames,
                    &mut list,
                    op,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    active_soft_mask,
                    ink.clone(),
                    convert,
                )?;
            }
            HostCommandOpcode::ShowText => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowText has no style snapshot".to_string());
                };
                let font_id = args[0].max(0.0).trunc() as u32;
                let code = args[7].max(0.0).trunc() as u32;
                let linear = (
                    f64::from(args[1]),
                    f64::from(args[2]),
                    f64::from(args[3]),
                    f64::from(args[4]),
                );
                let paint = (f64::from(args[5]), f64::from(args[6]));
                let ctm = cell_ctm(style.ctm, base);
                let render_mode = text.render_mode();
                let context =
                    TextGlyphContext::from_cell(vm, style, ctm, render_mode, ink.clone())?;
                let mut sink = TextSink::new_in(
                    &mut frames,
                    &mut list,
                    active_soft_mask,
                    &mut soft_mask_cache,
                    base,
                    ink.clone(),
                    convert_cell_commands,
                );
                text.emit_glyph(vm, &mut sink, context, font_id, code, linear, paint)?;
            }
            HostCommandOpcode::ShowTextWide => {
                let Some(style) = &command.style else {
                    return Err("vm nested output ShowTextWide has no style snapshot".to_string());
                };
                let font_id = args[0].max(0.0).trunc() as u32;
                let code =
                    ((args[1].max(0.0).trunc() as u32) << 16) | args[2].max(0.0).trunc() as u32;
                let (a, b, c, d, e, f) = pending_text_matrix.take().unwrap_or_else(|| {
                    (
                        f64::from(style.text[7]),
                        f64::from(style.text[8]),
                        f64::from(style.text[9]),
                        f64::from(style.text[10]),
                        f64::from(style.text[11]),
                        f64::from(style.text[12]),
                    )
                });
                let ctm = cell_ctm(style.ctm, base);
                let render_mode = text.render_mode();
                let context =
                    TextGlyphContext::from_cell(vm, style, ctm, render_mode, ink.clone())?;
                let mut sink = TextSink::new_in(
                    &mut frames,
                    &mut list,
                    active_soft_mask,
                    &mut soft_mask_cache,
                    base,
                    ink.clone(),
                    convert_cell_commands,
                );
                text.emit_glyph(vm, &mut sink, context, font_id, code, (a, b, c, d), (e, f))?;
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
            HostCommandOpcode::EndText => {}
            HostCommandOpcode::Clip | HostCommandOpcode::Eoclip => {
                let Some(style) = &command.style else {
                    return Err(format!("vm nested output {opcode:?} has no style snapshot"));
                };
                if raw.is_empty() {
                    index += 1;
                    continue;
                }
                let ctm = cell_ctm(style.ctm, base);
                let even_odd = opcode == HostCommandOpcode::Eoclip;
                let segments = transform_segments(&raw, ctm);
                raw.clear();
                let bbox = segment_bbox(&segments);
                let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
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
            HostCommandOpcode::SaveState => {
                save_depths.push(frames.len());
                state_saves.push(CellStateSave {
                    fill_shading,
                    stroke_shading,
                    fill_pattern,
                    stroke_pattern,
                    active_soft_mask,
                });
            }
            HostCommandOpcode::RestoreState => {
                if let Some(depth) = save_depths.pop() {
                    if let Some(mask) = close_cell_frames_to(
                        &mut frames,
                        &mut list,
                        depth,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        convert,
                    )? {
                        active_soft_mask = mask;
                    }
                }
                if let Some(saved) = state_saves.pop() {
                    fill_shading = saved.fill_shading;
                    stroke_shading = saved.stroke_shading;
                    fill_pattern = saved.fill_pattern;
                    stroke_pattern = saved.stroke_pattern;
                    active_soft_mask = saved.active_soft_mask;
                }
            }
            HostCommandOpcode::SetFillShading => {
                fill_shading = Some(shading_selection(args).translated(base));
                fill_pattern = None;
            }
            HostCommandOpcode::SetStrokeShading => {
                stroke_shading = Some(shading_selection(args).translated(base));
                stroke_pattern = None;
            }
            HostCommandOpcode::SetFillPattern => {
                fill_pattern = Some(pattern_selection(args).translated(base));
                fill_shading = None;
            }
            HostCommandOpcode::SetStrokePattern => {
                stroke_pattern = Some(pattern_selection(args).translated(base));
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
            HostCommandOpcode::SetSoftMask => {
                active_soft_mask = Some(args[0].max(0.0).trunc() as u32);
            }
            HostCommandOpcode::ClearSoftMask => active_soft_mask = None,
            HostCommandOpcode::BeginGroup => {
                let flags = args[0].max(0.0).trunc() as u32;
                if flags & 16 != 0 {
                    if ink.is_some() {
                        return Err(INK_FALLBACK.to_string());
                    }
                    let Some(style) = &command.style else {
                        return Err(
                            "vm nested output CMYK BeginGroup has no style snapshot".to_string()
                        );
                    };
                    let Some(end) = find_group_end(commands, index) else {
                        return Err("vm nested output CMYK BeginGroup has no EndGroup".to_string());
                    };
                    let inner = &commands[index + 1..end];
                    let profile_id = args[1].max(0.0).trunc() as u32;
                    let group = vm.metadata().profile(profile_id);
                    let intent = args[2].clamp(0.0, 3.0).trunc() as u8;
                    let bpc = black_point_from_code(args[3]);
                    let passes = (|| -> Result<(Vec<DrawOp>, Vec<DrawOp>), String> {
                        let cmy = convert_cell_commands(
                            inner,
                            vm,
                            base,
                            force_outline_text,
                            Some(InkContext {
                                pass: InkPass::Cmy,
                                group: group.clone(),
                                intent,
                                bpc,
                            }),
                        )?;
                        let k = convert_cell_commands(
                            inner,
                            vm,
                            base,
                            force_outline_text,
                            Some(InkContext {
                                pass: InkPass::K,
                                group: group.clone(),
                                intent,
                                bpc,
                            }),
                        )?;
                        Ok((cmy.ops, k.ops))
                    })();
                    let alpha = style_color(vm, style, true)[3];
                    let blend = tile_blend_mode(style.blend_mode);
                    let previous_mask = active_soft_mask;
                    let op = match passes {
                        Ok((cmy, k)) => DrawOp::CmykGroup {
                            alpha,
                            blend,
                            cmy,
                            k,
                            icc: group,
                            intent,
                            bpc,
                        },
                        Err(error) if error == INK_FALLBACK => {
                            let normal =
                                convert_cell_commands(inner, vm, base, force_outline_text, None)?;
                            DrawOp::Group {
                                alpha,
                                blend,
                                isolated: flags & 1 != 0,
                                knockout: flags & 8 != 0,
                                gray: flags & 1 != 0 && flags & 2 != 0,
                                ops: normal.ops,
                            }
                        }
                        Err(error) => return Err(error),
                    };
                    push_cell_op(
                        &mut frames,
                        &mut list,
                        op,
                        vm,
                        &mut soft_mask_cache,
                        base,
                        previous_mask,
                        ink.clone(),
                        convert,
                    )?;
                    active_soft_mask = previous_mask;
                    index = end + 1;
                    continue;
                }
                let previous_mask = active_soft_mask;
                active_soft_mask = None;
                frames.push(cell_group_frame(
                    command.style.as_ref(),
                    flags,
                    previous_mask,
                ));
            }
            HostCommandOpcode::EndGroup => {
                let group_index = frames
                    .iter()
                    .rposition(|frame| frame.group.is_some())
                    .ok_or_else(|| nested_cell_op_unsupported(opcode))?;
                if let Some(mask) = close_cell_frames_to(
                    &mut frames,
                    &mut list,
                    group_index + 1,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    convert,
                )? {
                    active_soft_mask = mask;
                }
                let frame = frames
                    .pop()
                    .ok_or_else(|| nested_cell_op_unsupported(opcode))?;
                if let Some(mask) = close_cell_output_frame(
                    &mut frames,
                    &mut list,
                    frame,
                    vm,
                    &mut soft_mask_cache,
                    base,
                    convert,
                )? {
                    active_soft_mask = mask;
                }
            }
            HostCommandOpcode::BeginText
            | HostCommandOpcode::SetFont
            | HostCommandOpcode::Concat
            | HostCommandOpcode::SetFillColorSpace
            | HostCommandOpcode::SetStrokeColorSpace
            | HostCommandOpcode::SetLineWidth
            | HostCommandOpcode::SetLineCap
            | HostCommandOpcode::SetLineJoin
            | HostCommandOpcode::SetMiterLimit
            | HostCommandOpcode::SetDash
            | HostCommandOpcode::SetFlat
            | HostCommandOpcode::SetStrokeAdjust
            | HostCommandOpcode::SetOverprint => {}
            HostCommandOpcode::SetPageDevice | HostCommandOpcode::ShowPage => {
                return Err(nested_cell_op_unsupported(opcode))
            }
        }
        index += 1;
    }
    text.flush_clip(&mut frames);
    close_cell_frames_to(
        &mut frames,
        &mut list,
        0,
        vm,
        &mut soft_mask_cache,
        base,
        convert,
    )?;
    Ok(list)
}

pub(crate) fn wrap_mark_op_with(
    vm: &Vm<()>,
    op: DrawOp,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    _ink: Option<InkContext>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    if let Some(mask_id) = active_soft_mask {
        let mask = vm
            .soft_mask_spec(mask_id)
            .ok_or_else(|| format!("vm display list soft mask {mask_id} is not registered"))?;
        soft_mask_op_with_base(vm, mask, cache, mask_id, base, vec![op], convert)
    } else {
        Ok(op)
    }
}

pub(crate) fn push_cell_op(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    active_soft_mask: Option<u32>,
    ink: Option<InkContext>,
    convert: CellConverter,
) -> Result<(), String> {
    let op = wrap_mark_op_with(vm, op, active_soft_mask, cache, base, ink, convert)?;
    push_output_op(frames, list, op);
    Ok(())
}

pub(crate) fn soft_mask_op_with_base(
    vm: &Vm<()>,
    mask: &VmSoftMask,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    mask_id: u32,
    base: Option<crate::Matrix>,
    ops: Vec<DrawOp>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let mask_list = if let Some((_, existing)) = cache.iter().find(|(id, _)| *id == mask_id) {
        Arc::clone(existing)
    } else {
        let converted = Arc::new(convert(&mask.commands, vm, base, false, None)?);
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

pub(crate) fn soft_mask_op(
    vm: &Vm<()>,
    mask: &VmSoftMask,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    mask_id: u32,
    ops: Vec<DrawOp>,
) -> Result<DrawOp, String> {
    soft_mask_op_with_base(vm, mask, cache, mask_id, None, ops, convert_cell_commands)
}

pub(crate) fn push_mark_op(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
) -> Result<(), String> {
    push_mark_op_with(
        frames,
        list,
        op,
        vm,
        active_soft_mask,
        cache,
        None,
        None,
        convert_cell_commands,
    )
}

pub(crate) fn push_mark_op_with(
    frames: &mut Vec<OutputFrame>,
    list: &mut DisplayList,
    op: DrawOp,
    vm: &Vm<()>,
    active_soft_mask: Option<u32>,
    cache: &mut Vec<(u32, Arc<DisplayList>)>,
    base: Option<crate::Matrix>,
    ink: Option<InkContext>,
    convert: CellConverter,
) -> Result<(), String> {
    let op = wrap_mark_op_with(vm, op, active_soft_mask, cache, base, ink, convert)?;
    push_output_op(frames, list, op);
    Ok(())
}

pub(crate) fn tiling_pattern_mark_with(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    color: [f32; 4],
    blend: BlendMode,
    ink: Option<InkContext>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let pattern = vm
        .pattern_spec(selection.id)
        .ok_or_else(|| format!("vm display list pattern {} is not registered", selection.id))?;
    let cell_ink = if pattern.colored { ink } else { None };
    let cell = Arc::new(convert(
        &pattern.commands,
        vm,
        Some(selection.matrix),
        !pattern.colored,
        cell_ink,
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
    Ok(DrawOp::TilingPattern {
        bbox,
        pattern: pattern_data,
        tint: (!pattern.colored).then(|| [color[0], color[1], color[2], 1.0]),
        alpha: color[3].clamp(0.0, 1.0),
        blend,
    })
}

pub(crate) fn tiling_pattern_mark(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let color = paint_color(vm, fill);
    tiling_pattern_mark_with(
        vm,
        selection,
        bbox,
        color,
        blend_mode(vm),
        None,
        convert_cell_commands,
    )
}

pub(crate) fn tiling_pattern_op_with(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
    color: [f32; 4],
    blend: BlendMode,
    ink: Option<InkContext>,
    convert: CellConverter,
) -> Result<DrawOp, String> {
    let op = tiling_pattern_mark_with(vm, selection, bbox, color, blend, ink, convert)?;
    let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![op],
    })
}

pub(crate) fn tiling_pattern_op(
    vm: &Vm<()>,
    selection: PatternSelection,
    bbox: Rect,
    segments: Vec<PathSegment>,
    even_odd: bool,
) -> Result<DrawOp, String> {
    let color = paint_color(vm, true);
    tiling_pattern_op_with(
        vm,
        selection,
        bbox,
        segments,
        even_odd,
        color,
        blend_mode(vm),
        None,
        convert_cell_commands,
    )
}

pub(crate) fn text_stroke_scale(ctm: crate::Matrix) -> f64 {
    ctm.a.abs().max(ctm.b.abs())
}

fn text_stroke_residual(ctm: crate::Matrix) -> Option<[f32; 6]> {
    let scale = text_stroke_scale(ctm);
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

pub(crate) fn text_stroke_width(vm: &Vm<()>, ctm: crate::Matrix) -> f32 {
    let width = if vm.context_registers().is_set(ContextRegister::LineWidth) {
        vm.read_context(ContextRegister::LineWidth).max(0.0)
    } else {
        1.0
    };
    (f64::from(width) * text_stroke_scale(ctm)) as f32
}

pub(crate) fn text_stroke_style(vm: &Vm<()>, ctm: crate::Matrix) -> Option<Arc<StrokeStyle>> {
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
    text_stroke_style_values(cap, join, miter_limit, dash, dash_offset, ctm)
}

pub(crate) fn text_stroke_style_values(
    cap: StrokeCap,
    join: StrokeJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
    ctm: crate::Matrix,
) -> Option<Arc<StrokeStyle>> {
    let miter_limit = if miter_limit >= 1.0 {
        miter_limit
    } else {
        10.0
    };
    let residual = text_stroke_residual(ctm);
    if cap == StrokeCap::Butt
        && join == StrokeJoin::Miter
        && (miter_limit - 10.0).abs() < f32::EPSILON
        && dash.is_empty()
        && residual.is_none()
    {
        return None;
    }
    let scale = text_stroke_scale(ctm);
    Some(Arc::new(StrokeStyle {
        cap,
        join,
        miter_limit,
        dash: dash
            .into_iter()
            .map(|value| (f64::from(value) * scale) as f32)
            .collect(),
        dash_offset: (f64::from(dash_offset) * scale) as f32,
        residual,
    }))
}

pub(crate) fn image_data_from_spec(
    spec: &ImageSpec,
    icc: Option<Arc<IccProfile>>,
) -> Result<ImageData, String> {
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
        icc,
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

fn shading_from_vm(
    vm: &Vm<()>,
    id: u32,
    shading: &VmShading,
    command: crate::Matrix,
    intent: u8,
    bpc: Option<bool>,
) -> Result<ShadingData, String> {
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
    let (kind, _bbox) = match &shading.kind {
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
    let mut data = ShadingData {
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
    };
    if let Some(meta) = vm.metadata().shading(id) {
        if meta.icc != 0 {
            data.icc = vm.metadata().profile(meta.icc);
        }
        data.cmyk_stops = meta
            .cmyk_stops
            .as_ref()
            .map(|stops| Arc::new(stops.clone()));
        data.cmyk_background = meta.cmyk_background;
        data.cmyk_pixels = meta
            .cmyk_pixels
            .as_ref()
            .map(|pixels| Arc::new(pixels.clone()));
        if let Some(source) = &meta.source {
            if let Some(profile) = vm.metadata().profile(source.profile) {
                data.source = Some(ShadingSource {
                    profile,
                    stops: Arc::new(source.stops.clone()),
                    background: source.background,
                    pixels: source
                        .pixels
                        .as_ref()
                        .map(|pixels| Arc::new(pixels.clone())),
                });
            }
        }
    }
    if let Some(policied) = crate::interp::shading_with_policy(&data, intent, Bpc::from(bpc)) {
        data = policied;
    }
    Ok(data)
}

fn ink_shading(data: ShadingData, ink: Option<&InkContext>) -> Result<ShadingData, String> {
    let Some(ink) = ink else {
        return Ok(data);
    };
    if !data.ink_supported()
        || !crate::interp::shading_ink_matches(data.icc.as_ref(), ink.group.as_ref())
    {
        return Err(INK_FALLBACK.to_string());
    }
    crate::interp::shading_for_ink(
        &data,
        Some(ink.pass),
        ink.group.as_ref(),
        ink.intent,
        Bpc::from(ink.bpc),
    )
    .ok_or_else(|| INK_FALLBACK.to_string())
}

#[derive(Clone, Copy)]
pub(crate) struct ShadingSelection {
    id: u32,
    matrix: crate::Matrix,
    intent: u8,
    bpc: Option<bool>,
}

pub(crate) fn shading_selection(args: &[f32; 8]) -> ShadingSelection {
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
        intent: 0,
        bpc: None,
    }
}

impl ShadingSelection {
    pub(super) fn translated(self, base: Option<crate::Matrix>) -> Self {
        match base {
            Some(base) => Self {
                matrix: self.matrix.then(base),
                ..self
            },
            None => self,
        }
    }

    pub(super) fn with_policy(self, intent: u8, bpc: Option<bool>) -> Self {
        Self {
            intent,
            bpc,
            ..self
        }
    }
}

pub(crate) fn shading_mark_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    alpha: f32,
    blend: BlendMode,
    ink: Option<&InkContext>,
) -> Result<DrawOp, String> {
    let shading = vm
        .shading_spec(selection.id)
        .ok_or_else(|| format!("vm display list shading {} is not registered", selection.id))?;
    let data = shading_from_vm(
        vm,
        selection.id,
        shading,
        selection.matrix,
        selection.intent,
        selection.bpc,
    )?;
    let data = ink_shading(data, ink)?;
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

pub(crate) fn shading_clip_op(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    even_odd: bool,
    segments: Vec<PathSegment>,
    alpha: f32,
    blend: BlendMode,
    ink: Option<&InkContext>,
) -> Result<DrawOp, String> {
    let shading_op = shading_mark_op(vm, selection, bbox, alpha, blend, ink)?;
    let segments = crate::interp::simplify_clip_segments(segments, bbox, even_odd);
    Ok(DrawOp::Clip {
        bbox,
        segments: segments.into(),
        even_odd,
        stroke: None,
        ops: vec![shading_op],
    })
}

pub(crate) fn selected_shading_mark(
    vm: &Vm<()>,
    selection: ShadingSelection,
    bbox: Rect,
    fill: bool,
) -> Result<DrawOp, String> {
    let alpha = paint_color(vm, fill)[3];
    shading_mark_op(
        vm,
        selection.with_policy(host_render_intent(vm), host_black_point(vm)),
        bbox,
        alpha,
        blend_mode(vm),
        None,
    )
}

pub(crate) fn selected_shading_op(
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
        selection.with_policy(host_render_intent(vm), host_black_point(vm)),
        bbox,
        even_odd,
        segments,
        alpha,
        blend_mode(vm),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn show_shading_mark(
    vm: &Vm<()>,
    id: u32,
    command: crate::Matrix,
    alpha: f32,
    blend: BlendMode,
    intent: u8,
    bpc: Option<bool>,
    ink: Option<&InkContext>,
) -> Result<DrawOp, String> {
    let shading = vm
        .shading_spec(id)
        .ok_or_else(|| format!("vm display list shading {id} is not registered"))?;
    let data = shading_from_vm(vm, id, shading, command, intent, bpc)?;
    let data = ink_shading(data, ink)?;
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn show_shading_op_at(
    vm: &Vm<()>,
    id: u32,
    command: crate::Matrix,
    alpha: f32,
    blend: BlendMode,
    intent: u8,
    bpc: Option<bool>,
    ink: Option<&InkContext>,
) -> Result<DrawOp, String> {
    show_shading_mark(vm, id, command, alpha, blend, intent, bpc, ink)
}

pub(crate) fn show_shading_op(vm: &Vm<()>, args: &[f32; 8]) -> Result<DrawOp, String> {
    let id = args[0].max(0.0).trunc() as u32;
    let command = crate::Matrix::new(
        f64::from(args[1]),
        f64::from(args[2]),
        f64::from(args[3]),
        f64::from(args[4]),
        f64::from(args[5]),
        f64::from(args[6]),
    );
    show_shading_mark(
        vm,
        id,
        command,
        paint_color(vm, true)[3],
        blend_mode(vm),
        host_render_intent(vm),
        host_black_point(vm),
        None,
    )
}

pub(crate) fn show_image_op(vm: &Vm<()>, args: &[f32; 8]) -> Result<DrawOp, String> {
    let image_id = args[0].max(0.0).trunc() as u32;
    let spec = vm
        .image_spec(image_id)
        .ok_or_else(|| format!("vm display list image {image_id} is not registered"))?;
    let icc = vm
        .metadata()
        .image(image_id)
        .and_then(|meta| vm.metadata().profile(meta.icc));
    let image = Arc::new(image_data_from_spec(spec, icc)?);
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
        intent: host_render_intent(vm),
        bpc: host_black_point(vm),
        alpha: fill[3],
        blend: blend_mode(vm),
    })
}
