//! Operator dispatch: operand checking, run_operation and the per-operator bodies.

use super::*;

impl Interpreter {
    pub(crate) fn run_operations(
        &mut self,
        operations: &[torcular_syntax::lopdf::content::Operation],
    ) -> Result<(), InterpretError> {
        for operation in operations {
            self.run_operation(operation);
        }
        Ok(())
    }

    /// The non-default stroking parameters for a `DrawOp::Path`, or `None`
    /// when the PDF defaults are in force.
    /// pdfium's `CFX_AggDeviceDriver::DrawPath` splits the object -> device
    /// matrix into an isotropic scale and a shape: `matrix1.a` is
    /// `max(|a|, |b|)`, the path is built with it and the stroker receives
    /// `line_width * matrix1.a`.  Path segments here are already in page
    /// space, so the same factor comes from the user -> page matrix.
    pub(crate) fn stroke_scale(&self) -> f64 {
        self.core.ctm.a.abs().max(self.core.ctm.b.abs())
    }

    /// The stroke width in page units (see [`Self::stroke_scale`]).
    pub(crate) fn stroke_width(&self) -> f32 {
        (f64::from(self.line_width) * self.stroke_scale()) as f32
    }

    /// The pen's mean device scale, (GetXUnit + GetYUnit) / 2
    /// (cfx_agg_devicedriver.cpp:335-343, fx_coordinates.cpp).  pdfium strokes
    /// in the isotropic matrix1 space and then distorts the pen with the
    /// residual shape matrix, so the mean device width is line_width *
    /// mean_unit; the renderer floors it at one device pixel.  A uniform
    /// scale gives the same factor as stroke_scale().
    /// The residual shape matrix of the user -> page CTM: the CTM divided by
    /// its isotropic scale S = max(|a|, |b|) (`cfx_agg_devicedriver.cpp:1656-1676`).
    /// The renderer strokes in the isotropic space and puts the outline back
    /// through this matrix, which is what gives a non-uniform CTM its
    /// elliptical pen; a uniform scale has no residual to apply.
    pub(crate) fn stroke_residual(&self) -> Option<[f32; 6]> {
        let ctm = self.core.ctm;
        let scale = self.stroke_scale();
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

    /// The pen's mean device scale, (GetXUnit + GetYUnit) / 2
    /// (cfx_agg_devicedriver.cpp:335-343, fx_coordinates.cpp).  pdfium strokes
    /// in the isotropic matrix1 space and then distorts the pen with the
    /// residual shape matrix, so the mean device width is line_width *
    /// mean_unit; the renderer floors it at one device pixel.  A uniform
    /// scale gives the same factor as stroke_scale().
    pub(crate) fn stroke_style(&self) -> Option<Arc<StrokeStyle>> {
        self.stroke_style_with(self.stroke_scale())
    }

    /// `scale` converts the user-space dash array to page units; the text
    /// path passes the text rendering matrix's factor instead of the CTM's.
    pub(crate) fn stroke_style_with(&self, scale: f64) -> Option<Arc<StrokeStyle>> {
        if self.line_cap == StrokeCap::Butt
            && self.line_join == StrokeJoin::Miter
            && (self.miter_limit - 10.0).abs() < f32::EPSILON
            && self.dash.is_empty()
            && self.stroke_residual().is_none()
        {
            return None;
        }
        Some(Arc::new(StrokeStyle {
            cap: self.line_cap,
            join: self.line_join,
            miter_limit: self.miter_limit,
            dash: self
                .dash
                .iter()
                .map(|value| (f64::from(*value) * scale) as f32)
                .collect(),
            dash_offset: (f64::from(self.dash_offset) * scale) as f32,
            residual: self.stroke_residual(),
        }))
    }

    /// Reports unknown operators and operand-count mismatches without
    /// interrupting interpretation.  The operator still runs with whatever
    /// operands are present (missing numeric operands read as 0 in the
    /// handlers), which is pdfium's tolerance model: `GetNumber` returns 0
    /// past the end of the parameter stack and unknown operators are skipped
    /// (cpdf_streamcontentparser.cpp:574-597, 1700).
    pub(crate) fn check_operands(&mut self, operator: &str, operands: &[Object]) {
        let count = operands.len();
        match operand_arity(operator) {
            OperandArity::Fixed(min, max) => {
                if count < min {
                    self.diagnostics.push(format!(
                        "operator {operator:?} has {count} operand(s), expected {min} to {max}; \
                         missing operands read as 0"
                    ));
                } else if count > max {
                    self.diagnostics.push(format!(
                        "operator {operator:?} has {count} operand(s), expected {min} to {max}; \
                         surplus operands ignored"
                    ));
                }
            }
            OperandArity::Variable => {}
            OperandArity::Unknown => {
                self.diagnostics
                    .push(format!("unknown content operator {operator:?} skipped"));
            }
        }
    }

    pub(crate) fn run_operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        self.run_operation_parts(operation.operator.as_ref(), &operation.operands);
    }

    pub(crate) fn run_operation_parts(&mut self, operator: &str, operands: &[Object]) {
        self.check_operands(operator, operands);
        if self.hidden_depth > 0 {
            match operator {
                "BDC" | "BMC" => {
                    self.hidden_depth += 1;
                    return;
                }
                "EMC" => {
                    self.leave_hidden();
                    return;
                }
                _ => {}
            }
        }
        match operator {
            "q" => self.stack.push(GraphicsState {
                ctm: self.core.ctm,
                text_state: self.core.text_state,
                text_matrix: self.core.text_matrix,
                line_matrix: self.line_matrix,
                font: self.current_font.clone(),
                fill: self.fill,
                stroke: self.stroke,
                fill_alpha: self.fill_alpha,
                stroke_alpha: self.stroke_alpha,
                line_width: self.line_width,
                line_cap: self.line_cap,
                line_join: self.line_join,
                miter_limit: self.miter_limit,
                dash: self.dash.clone(),
                dash_offset: self.dash_offset,
                frame_depth: self.frames.len(),
                blend: self.blend,
                render_intent: self.render_intent,
                black_point: self.black_point,
                soft_mask: self.soft_mask.clone(),
                fill_space: self.fill_space.clone(),
                stroke_space: self.stroke_space.clone(),
                fill_pattern: self.fill_pattern.clone(),
                stroke_pattern: self.stroke_pattern.clone(),
                fill_shading_pattern: self.fill_shading_pattern.clone(),
                stroke_shading_pattern: self.stroke_shading_pattern.clone(),
                fill_pattern_ctm: self.fill_pattern_ctm,
                stroke_pattern_ctm: self.stroke_pattern_ctm,
            }),
            "Q" => {
                if let Some(state) = self.stack.pop() {
                    self.core.ctm = state.ctm;
                    self.core.text_state = state.text_state;
                    self.core.text_matrix = state.text_matrix;
                    self.line_matrix = state.line_matrix;
                    self.current_font = state.font;
                    self.fill = state.fill;
                    self.stroke = state.stroke;
                    self.fill_alpha = state.fill_alpha;
                    self.stroke_alpha = state.stroke_alpha;
                    self.line_width = state.line_width;
                    self.line_cap = state.line_cap;
                    self.line_join = state.line_join;
                    self.miter_limit = state.miter_limit;
                    self.dash = state.dash;
                    self.dash_offset = state.dash_offset;
                    self.blend = state.blend;
                    self.render_intent = state.render_intent;
                    self.black_point = state.black_point;
                    self.soft_mask = state.soft_mask;
                    self.fill_space = state.fill_space;
                    self.stroke_space = state.stroke_space;
                    self.fill_pattern = state.fill_pattern;
                    self.stroke_pattern = state.stroke_pattern;
                    self.fill_shading_pattern = state.fill_shading_pattern;
                    self.stroke_shading_pattern = state.stroke_shading_pattern;
                    self.fill_pattern_ctm = state.fill_pattern_ctm;
                    self.stroke_pattern_ctm = state.stroke_pattern_ctm;
                    while self.frames.len() > state.frame_depth {
                        let frame = self.frames.pop().expect("checked above");
                        self.push_frame_to_parent(frame);
                    }
                }
            }
            "cm" => {
                if let Some(matrix) = matrix_from_operands(&operands) {
                    self.core.ctm = matrix.then(self.core.ctm);
                }
            }
            "w" => {
                if let Some(value) = number(&operands, 0) {
                    self.line_width = value.max(0.0) as f32;
                }
            }
            "J" => match number(&operands, 0).map(|value| value as i64) {
                Some(0) => self.line_cap = StrokeCap::Butt,
                Some(1) => self.line_cap = StrokeCap::Round,
                Some(2) => self.line_cap = StrokeCap::Square,
                _ => {}
            },
            "j" => match number(&operands, 0).map(|value| value as i64) {
                Some(0) => self.line_join = StrokeJoin::Miter,
                Some(1) => self.line_join = StrokeJoin::Round,
                Some(2) => self.line_join = StrokeJoin::Bevel,
                _ => {}
            },
            "M" => {
                if let Some(value) = number(&operands, 0) {
                    if value >= 1.0 && value.is_finite() {
                        self.miter_limit = value as f32;
                    }
                }
            }
            "d" => {
                if let Some(Object::Array(array)) = operands.first() {
                    // An empty array is a valid pattern meaning "solid":
                    // CPDF_AllStates::SetLineDash stores whatever the array
                    // holds (cpdf_allstates.cpp:34-37), so `[] 0 d` clears
                    // a dash instead of leaving the previous one in place.
                    if array.is_empty() {
                        self.dash.clear();
                        self.dash_offset = 0.0;
                    }
                    let mut values = Vec::with_capacity(array.len());
                    let mut valid = !array.is_empty();
                    for item in array {
                        match item.as_float() {
                            Ok(value) if value.is_finite() && value >= 0.0 => {
                                // pdfium/pdf.js replace a zero dash length with
                                // a sub-pixel length instead of dropping it.
                                values.push(if value == 0.0 { 0.1 } else { value });
                            }
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    let phase = number(&operands, 1).unwrap_or(0.0);
                    if valid && phase.is_finite() && phase >= 0.0 {
                        // ISO 32000-1 8.4.3.6: an odd-length array repeats
                        // once to give an even number of entries.  tiny-skia's
                        // StrokeDash rejects odd arrays (and single entries),
                        // which used to turn such patterns into solid lines.
                        if values.len() % 2 == 1 {
                            values.extend_from_within(..);
                        }
                        self.dash = values;
                        self.dash_offset = phase as f32;
                    }
                }
            }
            "ri" => {
                // A rendering intent is a graphics-state parameter (ISO
                // 32000-1 8.6.5.8); the next colour conversion uses it.
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(intent) = render_intent_index(name.as_slice()) {
                        self.render_intent = intent;
                    }
                }
            }
            "gs" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(state) = self.extgstate_lookup(name) {
                        // ISO 32000-1 Table 58: only the parameters the
                        // dictionary carries change; an omitted /ca, /CA or
                        // /BM leaves the current graphics state alone.
                        if let Some(alpha) = state.fill_alpha {
                            self.fill_alpha = alpha.clamp(0.0, 1.0);
                        }
                        if let Some(alpha) = state.stroke_alpha {
                            self.stroke_alpha = alpha.clamp(0.0, 1.0);
                        }
                        // A `gs` that carries /SMask replaces the current
                        // mask; one that does not carry it leaves the mask
                        // in place (ISO 32000-1 Table 58).
                        if state.soft_mask_specified {
                            self.soft_mask = None;
                        }
                        // Per ISO 32000 the blend mode is a graphics-state
                        // parameter: each following marking operation blends
                        // against the current backdrop directly, so it is
                        // carried on the emitted ops instead of forcing the
                        // content into an isolated group.
                        if let Some(blend) = state.blend {
                            self.blend = blend;
                        }
                        if let Some(intent) = state.render_intent {
                            self.render_intent = intent;
                        }
                        if let Some(black_point) = state.black_point {
                            self.black_point = black_point;
                        }
                        if let Some(width) = state.line_width {
                            self.line_width = width;
                        }
                        if let Some(cap) = state.line_cap {
                            self.line_cap = cap;
                        }
                        if let Some(join) = state.line_join {
                            self.line_join = join;
                        }
                        if let Some(limit) = state.miter_limit {
                            self.miter_limit = limit;
                        }
                        if let Some((dash, phase)) = state.dash {
                            self.dash = dash;
                            self.dash_offset = phase;
                        }
                        if let Some((font_name, size)) = state.font {
                            if let Some(font) = self.res().fonts.get(&font_name).cloned() {
                                self.current_font = Some(font);
                                self.core.text_state.font_size = f64::from(size);
                            }
                        }
                        if state.soft_mask_specified {
                            self.soft_mask = None;
                            if let Some(mask) = state.soft_mask {
                                if let Some(mask_list) = self.build_form_display_list(&mask) {
                                    let transfer =
                                        state.soft_mask_transfer.as_ref().map(|function| {
                                            let mut table = [0u8; 256];
                                            for (index, slot) in table.iter_mut().enumerate() {
                                                let value = function.eval(index as f32 / 255.0);
                                                *slot = (value
                                                    .first()
                                                    .copied()
                                                    .unwrap_or(0.0)
                                                    .clamp(0.0, 1.0)
                                                    * 255.0)
                                                    .round()
                                                    as u8;
                                            }
                                            Arc::new(table)
                                        });
                                    self.soft_mask = Some(ActiveSoftMask {
                                        list: Arc::new(mask_list),
                                        luminosity: state.soft_mask_luminosity,
                                        transfer,
                                        backdrop: state.soft_mask_backdrop,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            "g" | "G" => {
                if let Some(value) = number(&operands, 0) {
                    // A gray colour has no CMYK tint of its own: the group
                    // falls back to being drawn as before.
                    self.ink_unsupported |= self.ink.is_some();
                    if self.ink.is_none() && self.page_group == Some(PageGroup::Cmyk) {
                        self.page_ink_possible = false;
                    }
                    let space = self.scoped_default(DefaultSpaceKind::Gray);
                    let color = space.to_rgba_with_policy(
                        &[value as f32],
                        self.render_intent,
                        Bpc::from(self.black_point),
                    );
                    if operator == "g" {
                        self.fill = color;
                        self.fill_space = space;
                    } else {
                        self.stroke = color;
                        self.stroke_space = space;
                    }
                }
            }
            "rg" | "RG" => {
                // A DeviceRGB colour has no CMYK tint of its own.
                self.ink_unsupported |= self.ink.is_some();
                if self.ink.is_none() && self.page_group == Some(PageGroup::Cmyk) {
                    self.page_ink_possible = false;
                }
                let space = self.scoped_default(DefaultSpaceKind::Rgb);
                let color = space.to_rgba_with_policy(
                    &[
                        number(&operands, 0).unwrap_or(0.0) as f32,
                        number(&operands, 1).unwrap_or(0.0) as f32,
                        number(&operands, 2).unwrap_or(0.0) as f32,
                    ],
                    self.render_intent,
                    Bpc::from(self.black_point),
                );
                if operator == "rg" {
                    self.fill = color;
                    self.fill_space = space;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = space;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "k" | "K" => {
                let c = number(&operands, 0).unwrap_or(0.0) as f32;
                let m = number(&operands, 1).unwrap_or(0.0) as f32;
                let y = number(&operands, 2).unwrap_or(0.0) as f32;
                let k = number(&operands, 3).unwrap_or(0.0) as f32;
                let space = self.scoped_default(DefaultSpaceKind::Cmyk);
                let color = match self.ink {
                    Some(pass) => ink_pass_color(pass, &[c, m, y, k]),
                    None => space.to_rgba_with_policy(
                        &[c, m, y, k],
                        self.render_intent,
                        Bpc::from(self.black_point),
                    ),
                };
                if operator == "k" {
                    self.fill = color;
                    self.fill_space = space;
                    self.fill_pattern = None;
                    self.fill_shading_pattern = None;
                } else {
                    self.stroke = color;
                    self.stroke_space = space;
                    self.stroke_pattern = None;
                    self.stroke_shading_pattern = None;
                }
            }
            "cs" | "CS" => {
                if let Some(Object::Name(name)) = operands.first() {
                    let space = match name.as_slice() {
                        b"DeviceGray" => Some(self.scoped_default(DefaultSpaceKind::Gray)),
                        b"DeviceRGB" => Some(self.scoped_default(DefaultSpaceKind::Rgb)),
                        b"DeviceCMYK" => Some(self.scoped_default(DefaultSpaceKind::Cmyk)),
                        _ => self.scoped_color_space(name.as_slice()),
                    };
                    if let Some(space) = space {
                        if operator == "cs" {
                            self.fill_space = space;
                        } else {
                            self.stroke_space = space;
                        }
                    }
                }
            }
            "sc" | "scn" | "SC" | "SCN" => {
                let components = operands
                    .iter()
                    .take_while(|object| !matches!(object, Object::Name(_)))
                    .filter_map(|object| match object {
                        Object::Integer(value) => Some(*value as f32),
                        Object::Real(value) => Some(*value),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let is_fill = matches!(operator, "sc" | "scn");
                if !components.is_empty() {
                    let space = if is_fill {
                        &self.fill_space
                    } else {
                        &self.stroke_space
                    };
                    let color = match self.ink {
                        Some(pass) if matches!(space, PdfColorSpace::Cmyk { .. }) => {
                            match self.ink_components(space, &components) {
                                Some(mapped) => ink_pass_color(pass, &mapped),
                                None => {
                                    self.ink_unsupported = true;
                                    ink_pass_color(pass, &components)
                                }
                            }
                        }
                        Some(_) => {
                            // Every other space's tint is its RGB value, which
                            // a CMYK group would have to convert; decline.
                            self.ink_unsupported = true;
                            space.to_rgba_with_policy(
                                &components,
                                self.render_intent,
                                Bpc::from(self.black_point),
                            )
                        }
                        None => {
                            if !matches!(space, PdfColorSpace::Cmyk { .. })
                                && self.page_group == Some(PageGroup::Cmyk)
                            {
                                self.page_ink_possible = false;
                            }
                            space.to_rgba_with_policy(
                                &components,
                                self.render_intent,
                                Bpc::from(self.black_point),
                            )
                        }
                    };
                    if is_fill {
                        self.fill = color;
                    } else {
                        self.stroke = color;
                    }
                }
                let name = operands
                    .iter()
                    .rev()
                    .find_map(|object| object.as_name().ok());
                let pattern = name.and_then(|name| self.res().patterns.get(name).cloned());
                let shading_pattern =
                    name.and_then(|name| self.res().shading_patterns.get(name).cloned());
                if let Some(pattern) = pattern {
                    if is_fill {
                        self.fill_pattern = Some(pattern);
                        self.fill_shading_pattern = None;
                        self.fill_pattern_ctm = self.stream_ctm;
                    } else {
                        self.stroke_pattern = Some(pattern);
                        self.stroke_shading_pattern = None;
                        self.stroke_pattern_ctm = self.stream_ctm;
                    }
                } else if let Some(pattern) = shading_pattern {
                    if is_fill {
                        self.fill_shading_pattern = Some(pattern);
                        self.fill_pattern = None;
                        self.fill_pattern_ctm = self.stream_ctm;
                    } else {
                        self.stroke_shading_pattern = Some(pattern);
                        self.stroke_pattern = None;
                        self.stroke_pattern_ctm = self.stream_ctm;
                    }
                } else if !components.is_empty() {
                    if is_fill {
                        self.fill_pattern = None;
                        self.fill_shading_pattern = None;
                        self.fill_shading_pattern = None;
                    } else {
                        self.stroke_pattern = None;
                        self.stroke_shading_pattern = None;
                        self.stroke_shading_pattern = None;
                    }
                }
            }
            "m" => {
                if let Some(point) = self.path_point(&operands, 0) {
                    self.note_path_start();
                    self.path.push(PathSegment::MoveTo(point));
                    self.current_point = Some(point);
                    self.subpath_start = Some(point);
                }
            }
            "l" => {
                if let Some(point) = self.path_point(&operands, 0) {
                    self.note_path_start();
                    self.path.push(PathSegment::LineTo(point));
                    self.current_point = Some(point);
                }
            }
            "c" => {
                let control1 = self.path_point(&operands, 0);
                let control2 = self.path_point(&operands, 2);
                let to = self.path_point(&operands, 4);
                if let (Some(control1), Some(control2), Some(to)) = (control1, control2, to) {
                    self.note_path_start();
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "v" => {
                let control2 = self.path_point(&operands, 0);
                let to = self.path_point(&operands, 2);
                if let (Some(control1), Some(control2), Some(to)) =
                    (self.current_point, control2, to)
                {
                    self.note_path_start();
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "y" => {
                let control1 = self.path_point(&operands, 0);
                let to = self.path_point(&operands, 2);
                if let (Some(control1), Some(to)) = (control1, to) {
                    self.note_path_start();
                    self.path.push(PathSegment::CubicTo {
                        control1,
                        control2: to,
                        to,
                    });
                    self.current_point = Some(to);
                }
            }
            "h" => self.close_path(),
            "re" => self.rectangle_path(&operands),
            "S" => self.emit_path(false, true, false),
            "s" => {
                self.close_path();
                self.emit_path(false, true, false);
            }
            "f" | "F" => self.emit_path(true, false, false),
            "f*" => self.emit_path(true, false, true),
            "B" => self.emit_path(true, true, false),
            "B*" => self.emit_path(true, true, true),
            "b" => {
                self.close_path();
                self.emit_path(true, true, false);
            }
            "b*" => {
                self.close_path();
                self.emit_path(true, true, true);
            }
            "n" => {
                if let Some((clip, segments, even_odd)) = self.pending_clip.take() {
                    self.frames.push(Frame {
                        clip: Some(clip),
                        clip_segments: Some(segments),
                        clip_even_odd: even_odd,
                        alpha: None,
                        blend: BlendMode::Normal,
                        ops: Vec::new(),
                        isolated: false,
                        knockout: false,
                        gray: false,
                    });
                }
                self.path.clear();
                self.path_ctm = None;
                self.current_point = None;
                self.subpath_start = None;
            }
            "W" | "W*" => {
                if !self.path.is_empty() {
                    let mut path = self.path.clone();
                    if let Some(start) = self.path_ctm {
                        if let Some(delta) =
                            start.inverse().map(|inverse| inverse.then(self.core.ctm))
                        {
                            if delta != Matrix::IDENTITY {
                                transform_segments(&mut path, delta);
                            }
                        }
                    }
                    self.pending_clip = Some((path_bbox(&path), path, operator == "W*"));
                }
            }
            "sh" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(shading) = self.res().shadings.get(name.as_slice()).cloned() {
                        let page = self.core.page.page_box.crop;
                        let ctm = self.core.ctm;
                        let (bbox, shading, _sampled_background, sampled_clip) = match &shading.kind
                        {
                            ShadingKind::Sampled {
                                bounds,
                                clip,
                                background,
                                ..
                            } => (
                                transform_bbox(
                                    ctm,
                                    bounds.left as f64 / 1_000_000.0,
                                    bounds.bottom as f64 / 1_000_000.0,
                                    bounds.right as f64 / 1_000_000.0,
                                    bounds.top as f64 / 1_000_000.0,
                                ),
                                shading.clone(),
                                *background,
                                clip.as_ref().map(|clip| {
                                    transform_bbox(
                                        ctm,
                                        clip.left as f64 / 1_000_000.0,
                                        clip.bottom as f64 / 1_000_000.0,
                                        clip.right as f64 / 1_000_000.0,
                                        clip.top as f64 / 1_000_000.0,
                                    )
                                }),
                            ),
                            ShadingKind::Axial { start, end } => {
                                let (sx, sy) =
                                    ctm.apply_xy(f64::from(start[0]), f64::from(start[1]));
                                let (ex, ey) = ctm.apply_xy(f64::from(end[0]), f64::from(end[1]));
                                let mut transformed = (*shading).clone();
                                // Display-list unit is micro-points; the
                                // renderer divides the shading coordinates
                                // by 1M exactly like the op bboxes.
                                transformed.kind = ShadingKind::Axial {
                                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                                };
                                (page, Arc::new(transformed), None, None)
                            }
                            ShadingKind::Radial {
                                start,
                                start_radius,
                                end,
                                end_radius,
                            } => {
                                let (sx, sy) =
                                    ctm.apply_xy(f64::from(start[0]), f64::from(start[1]));
                                let (ex, ey) = ctm.apply_xy(f64::from(end[0]), f64::from(end[1]));
                                let (ox, oy) = ctm.apply_xy(0.0, 0.0);
                                let (ux, uy) = ctm.apply_xy(1.0, 0.0);
                                let (vx, vy) = ctm.apply_xy(0.0, 1.0);
                                let scale = (((ux - ox).hypot(uy - oy) + (vx - ox).hypot(vy - oy))
                                    / 2.0) as f32;
                                let mut transformed = (*shading).clone();
                                // Micro-points, like the coordinates.
                                transformed.kind = ShadingKind::Radial {
                                    start: [(sx * 1_000_000.0) as f32, (sy * 1_000_000.0) as f32],
                                    start_radius: (start_radius * scale * 1_000_000.0) as f32,
                                    end: [(ex * 1_000_000.0) as f32, (ey * 1_000_000.0) as f32],
                                    end_radius: (end_radius * scale * 1_000_000.0) as f32,
                                };
                                (page, Arc::new(transformed), None, None)
                            }
                        };
                        // `/Background` is not painted for the `sh` operator:
                        // pdfium only reads it when the shading is used
                        // through a `/PatternType 2` (`!IsShadingObject()`,
                        // cpdf_rendershading.cpp:1021-1035).  Painting it here
                        // floods the clip region with the background colour
                        // (2_shading_type4_h: blue page instead of white).
                        let shading_clip = sampled_clip.or_else(|| {
                            shading.bbox.map(|rect| {
                                transform_bbox(
                                    ctm,
                                    rect.left as f64 / 1_000_000.0,
                                    rect.bottom as f64 / 1_000_000.0,
                                    rect.right as f64 / 1_000_000.0,
                                    rect.top as f64 / 1_000_000.0,
                                )
                            })
                        });
                        let mut depth = 0usize;
                        if let Some(clip) = shading_clip {
                            self.frames.push(Frame {
                                clip: Some(clip),
                                clip_segments: None,
                                clip_even_odd: false,
                                alpha: None,
                                blend: BlendMode::Normal,
                                ops: Vec::new(),
                                isolated: false,
                                knockout: false,
                                gray: false,
                            });
                            depth += 1;
                        }
                        if shading.extend == [false, false] {
                            if let Some(segments) = shading_domain_segments(&shading.kind, ctm) {
                                let clip = path_bbox(&segments);
                                self.frames.push(Frame {
                                    clip: Some(clip),
                                    clip_segments: Some(segments),
                                    clip_even_odd: false,
                                    alpha: None,
                                    blend: BlendMode::Normal,
                                    ops: Vec::new(),
                                    isolated: false,
                                    knockout: false,
                                    gray: false,
                                });
                                depth += 1;
                            }
                        }
                        let flip_y = shading_flip_y(&shading, &ctm);
                        let shading = match shading_with_policy(
                            &shading,
                            self.render_intent,
                            Bpc::from(self.black_point),
                        ) {
                            Some(policied) => Arc::new(policied),
                            None => shading.clone(),
                        };
                        let shading = match shading_for_ink(
                            &shading,
                            self.ink,
                            self.ink_group.as_ref(),
                            self.render_intent,
                            Bpc::from(self.black_point),
                        ) {
                            Some(tinted) => Arc::new(tinted),
                            None => {
                                // The PCS link failed; the pass cannot use
                                // this shading, so the group falls back.
                                self.ink_unsupported = true;
                                Arc::new((*shading).clone())
                            }
                        };
                        self.push_op(DrawOp::Shading {
                            bbox,
                            shading,
                            alpha: self.fill_alpha,
                            flip_y,
                            blend: self.blend,
                        });
                        for _ in 0..depth {
                            let frame = self.frames.pop().expect("pushed above");
                            self.push_frame_to_parent(frame);
                        }
                    }
                }
            }
            "Do" => {
                if let Some(Object::Name(name)) = operands.first() {
                    if let Some(image) = self.res().images.get(name.as_slice()).cloned() {
                        // A form's own resources may omit /ColorSpace while
                        // the page above names /DefaultCMYK; the image was
                        // parsed with the form's (empty) defaults, so fill
                        // them in from the enclosing scopes at paint time.
                        let image = self.scoped_image(&image);
                        let bbox = unit_square_bbox(self.core.ctm);
                        let matrix = [
                            self.core.ctm.a as f32,
                            self.core.ctm.b as f32,
                            self.core.ctm.c as f32,
                            self.core.ctm.d as f32,
                            self.core.ctm.e as f32,
                            self.core.ctm.f as f32,
                        ];
                        if self.emit_stencil_pattern(&image, matrix, bbox) {
                            // Painted through the stencil below.
                        } else {
                            let tint = image
                                .image_mask
                                .then(|| with_alpha(self.fill, self.fill_alpha));
                            let ink = if image.color_space == ImageColorSpace::Cmyk
                                || (image.color_space == ImageColorSpace::Indexed
                                    && image.cmyk_palette.is_some())
                            {
                                self.ink
                            } else {
                                None
                            };
                            self.push_op(DrawOp::Image {
                                bbox,
                                matrix,
                                image,
                                tint,
                                ink,
                                intent: self.render_intent,
                                bpc: self.black_point,
                                alpha: self.fill_alpha,
                                blend: self.blend,
                            });
                        }
                    } else if self.image_name_is_image(name) {
                        // The name refers to an IMAGE (collected by name
                        // even in text-only mode, where image data is
                        // skipped).  Never fall through to the forms map:
                        // an outer-level form sharing the badge's name
                        // would run nested inside the current form — a
                        // Figure-2 page painted its companion figure's
                        // text through the badge transform, thousands of
                        // points off-page.
                    } else if let Some(form) = self.res().forms.get(name.as_slice()).cloned() {
                        let identity = form
                            .object_id
                            .map(FormKey::Object)
                            .unwrap_or(FormKey::Content(Arc::as_ptr(&form.content) as usize));
                        if self.active_forms.contains(&identity) {
                            self.diagnostics
                                .push(format!("form XObject cycle through {name:?} skipped"));
                        } else if self.form_depth < 40 {
                            self.active_forms.push(identity);
                            self.form_depth += 1;
                            self.run_form(&form);
                            self.form_depth -= 1;
                            self.active_forms.pop();
                        } else {
                            self.diagnostics
                                .push("form XObject recursion limit reached".to_string());
                        }
                    }
                }
            }
            "BI" => {
                // Every BI consumes one queue entry, including an image the
                // reader skipped: it still emits BI with no operands after its
                // EI scan.
                let inline_space = self.inline_spaces.pop_front().flatten();
                if self.text_only {
                    // Layout extraction does not decode images.
                } else if let Some(Object::Stream(stream)) = operands.first() {
                    // Inline image dictionaries contain direct values; a
                    // scratch document lets the shared decoder dereference
                    // them without threading the page document through.
                    let scratch = Document::new();
                    let defaults = self.scoped_default_color_spaces();
                    let mut image = image_data_depth(&scratch, stream, &defaults, None, 0);
                    if let (Some(image), Some(space)) = (image.as_mut(), inline_space.as_ref()) {
                        self.apply_inline_color_space(image, space);
                    }
                    if let Some(image) = image.map(Arc::new) {
                        let bbox = unit_square_bbox(self.core.ctm);
                        let tint = image
                            .image_mask
                            .then(|| with_alpha(self.fill, self.fill_alpha));
                        let ink = if image.color_space == ImageColorSpace::Cmyk
                            || (image.color_space == ImageColorSpace::Indexed
                                && image.cmyk_palette.is_some())
                        {
                            self.ink
                        } else {
                            None
                        };
                        self.push_op(DrawOp::Image {
                            bbox,
                            matrix: [
                                self.core.ctm.a as f32,
                                self.core.ctm.b as f32,
                                self.core.ctm.c as f32,
                                self.core.ctm.d as f32,
                                self.core.ctm.e as f32,
                                self.core.ctm.f as f32,
                            ],
                            image,
                            tint,
                            ink,
                            intent: self.render_intent,
                            bpc: self.black_point,
                            alpha: self.fill_alpha,
                            blend: self.blend,
                        });
                    }
                }
            }
            "BDC" | "BMC" => {
                self.marked_epoch = self.marked_epoch.wrapping_add(1);
                let (property, property_id) = match operands.get(1) {
                    Some(Object::Dictionary(dict)) => (Some(dict), None),
                    Some(Object::Name(name)) => (
                        self.res().properties.get(name.as_slice()),
                        self.property_ids.get(name.as_slice()).copied(),
                    ),
                    _ => (None, None),
                };
                if property.is_some_and(|dict| self.optional_content_is_hidden(dict, property_id)) {
                    self.enter_hidden();
                    return;
                }
                let actual = operands
                    .iter()
                    .rev()
                    .find_map(|object| {
                        let dict = match object {
                            Object::Dictionary(dict) => Some(dict),
                            Object::Name(name) => self.res().properties.get(name.as_slice()),
                            _ => None,
                        };
                        dict.and_then(|dict| dict.get_opt(b"ActualText"))
                            .and_then(|object| decode_text_string(object).ok())
                    })
                    .filter(|text| !text.is_empty());
                let mcid = operands
                    .get(1)
                    .and_then(|object| match object {
                        Object::Dictionary(dict) => Some(dict),
                        Object::Name(name) => self.res().properties.get(name.as_slice()),
                        _ => None,
                    })
                    .and_then(|dict| dict.get_opt(b"MCID"))
                    .and_then(|value| value.as_i64().ok())
                    .filter(|value| *value >= 0)
                    .map(|value| value as u32);
                self.mcid_stack.push(mcid);
                self.marked_stack.push(actual.map(|actual| MarkedSpan {
                    start: self.core.page.glyphs.len(),
                    actual,
                    origin: None,
                }));
            }
            "EMC" => {
                self.marked_epoch = self.marked_epoch.wrapping_add(1);
                self.mcid_stack.pop();
                if let Some(Some(span)) = self.marked_stack.pop() {
                    self.apply_actual_text(span);
                }
            }
            "BT" => {
                self.core.text_object = self.core.text_object.wrapping_add(1);
                self.core.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {
                if !self.text_clip.is_empty() {
                    let segments = std::mem::take(&mut self.text_clip);
                    // The clip is committed with the render mode in force at
                    // ET (pdfium cpdf_streamcontentparser.cpp:1049-1067):
                    // `4 Tr ... 0 Tr ET` installs no clip.
                    if (4..=7).contains(&self.core.text_state.render_mode) {
                        let clip = path_bbox(&segments);
                        self.frames.push(Frame {
                            clip: Some(clip),
                            clip_segments: Some(segments),
                            clip_even_odd: false,
                            alpha: None,
                            blend: BlendMode::Normal,
                            ops: Vec::new(),
                            isolated: false,
                            knockout: false,
                            gray: false,
                        });
                    }
                }
            }
            "Tf" => {
                // pdfium reads its parameter stack from the top: the size is
                // the last operand (`GetNumber(0)`) and the resource name is
                // the one before it (`GetString(1)`).  `14 Tf` is a 14-point
                // font with no usable resource; pdfium keeps the current font
                // (or none) and still reports text-page glyphs, while nothing
                // is painted.
                let size = operands
                    .last()
                    .and_then(|object| object.as_float().ok())
                    .map(f64::from)
                    .unwrap_or(0.0);
                self.core.text_state.font_size = size;
                let name = operands
                    .len()
                    .checked_sub(2)
                    .and_then(|index| operands.get(index))
                    .and_then(|object| object.as_name().ok());
                if let Some(name) = name {
                    match self.res().fonts.get(name) {
                        Some(font) => self.current_font = Some(font.clone()),
                        None => {
                            // Damaged files routinely reference a missing or
                            // null font resource.  pdfium falls back to
                            // Helvetica metrics; matching that keeps the text
                            // layer usable instead of dropping the whole run.
                            self.current_font = Some(Arc::new(helvetica_font()));
                            self.diagnostics.push(format!(
                                "font resource /{} is not in the current resources; using Helvetica",
                                String::from_utf8_lossy(name)
                            ));
                        }
                    }
                } else if self.current_font.is_none() {
                    self.diagnostics
                        .push("Tf without a font name; using Helvetica metrics".to_string());
                    self.current_font = Some(Arc::new(helvetica_font()));
                }
            }
            "Tc" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.char_spacing = value;
                }
            }
            "Tw" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
            }
            "Tz" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.h_scale = value / 100.0;
                }
            }
            "TL" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.leading = value;
                }
            }
            "Ts" => {
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.rise = value;
                }
            }
            "Tr" => {
                if let Some(value) = number(&operands, 0) {
                    // An out-of-range render mode is ignored (pdfium
                    // cpdf_textstate.cpp:142-148); clamping 9 to 7 would turn
                    // it into clip-only text.
                    if (0.0..=7.0).contains(&value) {
                        self.core.text_state.render_mode = value as u8;
                    }
                }
            }
            "Td" => {
                let tx = number(&operands, 0).unwrap_or(0.0);
                let ty = number(&operands, 1).unwrap_or(0.0);
                self.move_text_line(tx, ty);
            }
            "TD" => {
                let tx = number(&operands, 0).unwrap_or(0.0);
                let ty = number(&operands, 1).unwrap_or(0.0);
                self.core.text_state.leading = -ty;
                self.move_text_line(tx, ty);
            }
            "Tm" => {
                if let Some(matrix) = matrix_from_operands(&operands) {
                    let old = self.core.text_matrix;
                    let vertical = self.current_font.as_ref().is_some_and(|font| font.vertical);
                    let leading = self.core.text_state.leading.abs();
                    let threshold = if leading > 1e-6 {
                        leading * 0.5
                    } else {
                        (self.core.text_state.font_size.abs() * 0.5).max(1e-6)
                    };
                    let advanced = if vertical {
                        (matrix.e - old.e).abs() > threshold
                    } else {
                        (matrix.f - old.f).abs() > threshold
                    };
                    if advanced {
                        self.mark_eol();
                    }
                    self.line_matrix = matrix;
                    self.core.text_matrix = matrix;
                }
            }
            "T*" => self.next_line(),
            "Tj" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(Object::String(bytes, _)) = operands.first() {
                    self.show_string(bytes);
                }
            }
            "TJ" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(Object::Array(items)) = operands.first() {
                    self.show_array(items);
                }
            }
            "'" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                self.next_line();
                if let Some(Object::String(bytes, _)) = operands.first() {
                    self.show_string(bytes);
                }
            }
            "\"" => {
                self.core.show_object = self.core.show_object.wrapping_add(1);
                if let Some(value) = number(&operands, 0) {
                    self.core.text_state.word_spacing = value;
                }
                if let Some(value) = number(&operands, 1) {
                    self.core.text_state.char_spacing = value;
                }
                self.next_line();
                if let Some(Object::String(bytes, _)) = operands.get(2) {
                    self.show_string(bytes);
                }
            }
            _ => {}
        }
    }
}
