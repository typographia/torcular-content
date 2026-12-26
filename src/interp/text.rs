//! Text state helpers, text-showing operators, ActualText and XFA text.

use super::*;

impl Interpreter {
    /// Mark the last painted glyph as the end of a line.  Rule: a line
    /// advance (T*, Td/TD with a vertical component, or a Tm that changes the
    /// baseline) ends the preceding line; a horizontal Td/TD or same-baseline
    /// Tm does not.
    pub(crate) fn mark_eol(&mut self) {
        if !self.showed_since_eol {
            return;
        }
        if let Some(glyph) = self.core.page.glyphs.last_mut() {
            glyph.flags.set_eol(true);
        }
        self.showed_since_eol = false;
    }

    pub(crate) fn move_text_line(&mut self, tx: f64, ty: f64) {
        let vertical = self.current_font.as_ref().is_some_and(|font| font.vertical);
        let leading = self.core.text_state.leading.abs();
        let threshold = if leading > 1e-6 {
            leading * 0.5
        } else {
            (self.core.text_state.font_size.abs() * 0.5).max(1e-6)
        };
        if (if vertical { tx.abs() } else { ty.abs() }) > threshold {
            self.mark_eol();
        }
        self.line_matrix = Matrix::translate(tx, ty).then(self.line_matrix);
        self.core.text_matrix = self.line_matrix;
    }

    pub(crate) fn next_line(&mut self) {
        self.mark_eol();
        self.move_text_line(0.0, -self.core.text_state.leading);
    }

    pub(crate) fn path_point(&self, operands: &[Object], index: usize) -> Option<Point> {
        let x = number(operands, index)?;
        let y = number(operands, index + 1)?;
        let (x, y) = self.core.ctm.apply_xy(x, y);
        Some(Point::new(to_micro(x), to_micro(y)))
    }

    /// Remembers the user→page matrix in force when the path starts.  The
    /// whole path is re-mapped to the CTM at paint time (see emit_path):
    /// pdfium, MuPDF, Ghostscript and pdf.js all rotate a path built before
    /// a later `cm` (corpus/fx/matrix/bug_cm_rotate.pdf).
    pub(crate) fn note_path_start(&mut self) {
        if self.path.is_empty() && self.path_ctm.is_none() {
            self.path_ctm = Some(self.core.ctm);
        }
    }

    pub(crate) fn close_path(&mut self) {
        if self.subpath_start.is_some() && !matches!(self.path.last(), Some(PathSegment::Close)) {
            self.path.push(PathSegment::Close);
            self.current_point = self.subpath_start;
        }
    }

    pub(crate) fn rectangle_path(&mut self, operands: &[Object]) {
        self.note_path_start();
        let Some(x) = number(operands, 0) else {
            return;
        };
        let Some(y) = number(operands, 1) else {
            return;
        };
        let Some(width) = number(operands, 2) else {
            return;
        };
        let Some(height) = number(operands, 3) else {
            return;
        };
        let points = [
            (x, y),
            (x + width, y),
            (x + width, y + height),
            (x, y + height),
        ];
        let mut transformed = [Point::new(0, 0); 4];
        for (slot, (x, y)) in transformed.iter_mut().zip(points) {
            let (x, y) = self.core.ctm.apply_xy(x, y);
            *slot = Point::new(to_micro(x), to_micro(y));
        }
        self.path.push(PathSegment::MoveTo(transformed[0]));
        for point in &transformed[1..] {
            self.path.push(PathSegment::LineTo(*point));
        }
        self.path.push(PathSegment::Close);
        self.current_point = Some(transformed[0]);
        self.subpath_start = Some(transformed[0]);
    }

    pub(crate) fn emit_path(&mut self, fill: bool, stroke: bool, even_odd: bool) {
        if self.path.is_empty() {
            return;
        }
        let paint_ctm = self.core.ctm;
        let mut segments = std::mem::take(&mut self.path);
        if let Some(start) = self.path_ctm.take() {
            if let Some(delta) = start.inverse().map(|inverse| inverse.then(paint_ctm)) {
                if delta != Matrix::IDENTITY {
                    transform_segments(&mut segments, delta);
                }
            }
        }
        let bbox = path_bbox(&segments);
        let shading_pattern = fill.then(|| self.fill_shading_pattern.clone()).flatten();
        let pattern = fill.then(|| self.fill_pattern.clone()).flatten();
        // A pattern selected as the stroke colour paints the stroke band
        // (pdfium `ProcessPathPattern` -> `DrawPathWithPattern(.., stroke)`).
        let stroke_pattern = stroke.then(|| self.stroke_pattern.clone()).flatten();
        let stroke_shading = stroke
            .then(|| self.stroke_shading_pattern.clone())
            .flatten();
        let stroke_patterned = stroke_pattern.is_some() || stroke_shading.is_some();
        let shading_drawn = shading_pattern.as_ref().is_some_and(|shading_pattern| {
            self.emit_shading_pattern(
                shading_pattern,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                self.fill_alpha,
            )
        });
        if shading_drawn {
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(Box::new(with_alpha(self.stroke, self.stroke_alpha))),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if shading_pattern.is_some() {
            // A shading pattern was selected but produced no paint (the
            // /Shading is damaged, or the pattern covers the path with
            // nothing). pdfium keeps the pattern colour and draws only the
            // stroke; it never falls back to the previous solid fill.
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(Box::new(with_alpha(self.stroke, self.stroke_alpha))),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if let Some(pattern) = pattern {
            self.emit_tiling_pattern(
                &pattern,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                with_alpha(self.fill, self.fill_alpha),
            );
            if stroke && !stroke_patterned {
                self.push_op(DrawOp::Path {
                    segments: segments.clone(),
                    bbox,
                    fill: None,
                    stroke: Some(Box::new(with_alpha(self.stroke, self.stroke_alpha))),
                    width: self.stroke_width(),
                    stroke_style: self.stroke_style(),
                    even_odd,
                    glyph: None,
                    rect_aa: self.core.type3_char_depth > 0,
                    blend: self.blend,
                });
            }
        } else if fill || (stroke && !stroke_patterned) {
            self.push_op(DrawOp::Path {
                segments: segments.clone(),
                bbox,
                fill: fill.then_some(with_alpha(self.fill, self.fill_alpha)),
                stroke: (stroke && !stroke_patterned)
                    .then(|| Box::new(with_alpha(self.stroke, self.stroke_alpha))),
                width: self.stroke_width(),
                stroke_style: self.stroke_style(),
                even_odd,
                glyph: None,
                rect_aa: self.core.type3_char_depth > 0,
                blend: self.blend,
            });
        }
        if stroke_patterned {
            self.emit_stroke_pattern(
                stroke_shading.as_ref(),
                stroke_pattern.as_ref(),
                &segments,
                bbox,
            );
        }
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
        self.current_point = None;
        self.subpath_start = None;
    }

    /// `anchor` is the CTM at the start of the stream that named the pattern;
    /// a CharProc or form that inherits it keeps the pattern in that space
    /// rather than in its own (ISO 32000-1 8.7.3.1).
    pub(crate) fn emit_shading_pattern(
        &mut self,
        pattern: &ShadingPatternData,
        anchor: Matrix,
        segments: &[PathSegment],
        bbox: Rect,
        alpha: f32,
    ) -> bool {
        // A pattern whose /Shading could not be built paints nothing; the
        // caller must not fall back to the previous solid colour.
        let Some(shading_data) = &pattern.shading else {
            return false;
        };
        let combined = pattern.matrix.then(anchor);
        // The shading geometry stays in PATTERN space (raw /Coords scaled
        // to micro-points); the pattern matrix rides on the op and the
        // renderer composes the full inverse for its per-pixel evaluation
        // — pdfium composes pattern.matrix into mtObject2Bitmap the same
        // way (cpdf_rendershading.cpp DrawAxialShading).
        let (shading, gradient_bbox, sampled_background, sampled_clip) = match &shading_data.kind {
            ShadingKind::Sampled {
                bounds,
                clip,
                background,
                ..
            } => (
                shading_data.clone(),
                transform_bbox(
                    combined,
                    bounds.left as f64 / 1_000_000.0,
                    bounds.bottom as f64 / 1_000_000.0,
                    bounds.right as f64 / 1_000_000.0,
                    bounds.top as f64 / 1_000_000.0,
                ),
                *background,
                clip.as_ref().map(|clip| {
                    transform_bbox(
                        combined,
                        clip.left as f64 / 1_000_000.0,
                        clip.bottom as f64 / 1_000_000.0,
                        clip.right as f64 / 1_000_000.0,
                        clip.top as f64 / 1_000_000.0,
                    )
                }),
            ),
            ShadingKind::Axial { start, end } => {
                let mut shading = (**shading_data).clone();
                // pattern space -> page space (points), anchored at the
                // CTM the content stream began with (pdfium parent_matrix).
                let full = pattern.matrix.then(anchor);
                shading.matrix = [
                    full.a as f32,
                    full.b as f32,
                    full.c as f32,
                    full.d as f32,
                    full.e as f32,
                    full.f as f32,
                ];
                shading.kind = ShadingKind::Axial {
                    start: [
                        (f64::from(start[0]) * 1_000_000.0) as f32,
                        (f64::from(start[1]) * 1_000_000.0) as f32,
                    ],
                    end: [
                        (f64::from(end[0]) * 1_000_000.0) as f32,
                        (f64::from(end[1]) * 1_000_000.0) as f32,
                    ],
                };
                (Arc::new(shading), bbox, None, None)
            }
            ShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => {
                let full = pattern.matrix.then(anchor);
                let mut shading = (**shading_data).clone();
                shading.matrix = [
                    full.a as f32,
                    full.b as f32,
                    full.c as f32,
                    full.d as f32,
                    full.e as f32,
                    full.f as f32,
                ];
                shading.kind = ShadingKind::Radial {
                    start: [
                        (f64::from(start[0]) * 1_000_000.0) as f32,
                        (f64::from(start[1]) * 1_000_000.0) as f32,
                    ],
                    start_radius: (f64::from(*start_radius) * 1_000_000.0) as f32,
                    end: [
                        (f64::from(end[0]) * 1_000_000.0) as f32,
                        (f64::from(end[1]) * 1_000_000.0) as f32,
                    ],
                    end_radius: (f64::from(*end_radius) * 1_000_000.0) as f32,
                };
                (Arc::new(shading), bbox, None, None)
            }
        };
        let shading =
            match shading_with_policy(&shading, self.render_intent, Bpc::from(self.black_point)) {
                Some(policied) => Arc::new(policied),
                None => shading,
            };
        let background = sampled_background.or(shading.background);
        let shading_clip = sampled_clip.or_else(|| {
            shading_data.bbox.map(|rect| {
                transform_bbox(
                    combined,
                    rect.left as f64 / 1_000_000.0,
                    rect.bottom as f64 / 1_000_000.0,
                    rect.right as f64 / 1_000_000.0,
                    rect.top as f64 / 1_000_000.0,
                )
            })
        });
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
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
        if let Some(background) = background {
            let rect = shading_clip.unwrap_or(bbox);
            self.push_op(fill_rect_op(
                rect,
                with_alpha(background, alpha),
                self.blend,
            ));
        }
        if shading_data.extend == [false, false] {
            if let Some(segments) = shading_domain_segments(&shading_data.kind, combined) {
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
        // The page CTM stays out of the row order: pdfium renders the
        // shading into a bitmap whose own matrix carries the same device
        // flip (cfx_renderdevice/skia), so the two cancel and only the
        // pattern matrix decides which way the rows run.
        let flip_y = shading_flip_y(&shading, &pattern.matrix);
        let shading = match shading_for_ink(
            &shading,
            self.ink,
            self.ink_group.as_ref(),
            self.render_intent,
            Bpc::from(self.black_point),
        ) {
            Some(tinted) => Arc::new(tinted),
            None => {
                self.ink_unsupported = true;
                shading.clone()
            }
        };
        self.push_op(DrawOp::Shading {
            bbox: gradient_bbox,
            shading,
            alpha,
            flip_y,
            blend: self.blend,
        });
        for _ in 0..depth {
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        }
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
        true
    }

    /// An `/ImageMask` painted while a fill pattern is selected uses the
    /// stencil as the pattern's mask instead of tinting with the last solid
    /// colour (pdfium cpdf_imagerenderer.cpp:330-390 `DrawPatternImage`;
    /// pdf.js canvas.js:4080-4120 fills the mask canvas with the pattern
    /// using `source-in`).
    pub(crate) fn emit_stencil_pattern(
        &mut self,
        image: &Arc<ImageData>,
        matrix: [f32; 6],
        bbox: Rect,
    ) -> bool {
        if !image.image_mask {
            return false;
        }
        let pattern = self.fill_pattern.clone();
        let shading_pattern = self.fill_shading_pattern.clone();
        if pattern.is_none() && shading_pattern.is_none() {
            return false;
        }
        let segments = unit_square_segments(self.core.ctm);
        let saved_fill_alpha = self.fill_alpha;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        // The pattern is painted at full alpha and Normal blend; the stencil
        // op applies the graphics-state alpha and blend to the result once.
        self.fill_alpha = 1.0;
        self.blend = BlendMode::Normal;
        let mut drawn = false;
        if let Some(shading) = &shading_pattern {
            drawn = self.emit_shading_pattern(
                shading,
                self.fill_pattern_ctm,
                &segments,
                bbox,
                self.fill_alpha,
            );
        }
        if !drawn {
            if let Some(pattern) = &pattern {
                self.emit_tiling_pattern(
                    pattern,
                    self.fill_pattern_ctm,
                    &segments,
                    bbox,
                    with_alpha(self.fill, self.fill_alpha),
                );
                drawn = true;
            }
        }
        self.fill_alpha = saved_fill_alpha;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        let frame = self.frames.pop().expect("pushed above");
        if !drawn {
            return false;
        }
        self.push_op(DrawOp::StencilMask {
            mask: image.clone(),
            matrix,
            bbox,
            alpha: saved_fill_alpha,
            blend: saved_blend,
            ops: frame.ops,
        });
        true
    }

    /// Emits one `DrawOp::TilingPattern`: the cell is rendered once at the
    /// pattern origin and the backend replicates it over the `/XStep` grid
    /// (pdfium `CPDF_RenderTiling::Draw`, cpdf_rendertiling.cpp:82-276).
    /// `paint` is the pattern colour for an uncoloured (`PaintType 2`) cell
    /// and supplies the composite alpha.
    pub(crate) fn emit_tiling_pattern(
        &mut self,
        pattern: &PatternData,
        anchor: Matrix,
        segments: &[PathSegment],
        bbox: Rect,
        paint: [f32; 4],
    ) {
        // pdfium draws nothing for a tiling pattern whose /XStep or /YStep
        // is missing or zero (CPDF_RenderTiling::Draw bails), so the marked
        // path stays unfilled rather than falling back to a solid colour.
        if !pattern.x_step.is_finite()
            || !pattern.y_step.is_finite()
            || pattern.x_step == 0.0
            || pattern.y_step == 0.0
        {
            return;
        }
        let [left, bottom, right, top] = pattern.bbox;
        if right <= left || top <= bottom {
            return;
        }
        let pattern_to_page = pattern.form.matrix.then(anchor);
        let saved_fill_pattern = self.fill_pattern.take();
        let saved_stroke_pattern = self.stroke_pattern.take();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_glyphs = self.core.page.glyphs.len();
        // The cell marks carry no object alpha or blend: pdfium composites
        // the whole tiled result once, so the op carries them instead.
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.fill_alpha = 1.0;
        self.stroke_alpha = 1.0;
        self.blend = BlendMode::Normal;
        // An uncoloured cell paints with the caller's colour, so pdfium hands
        // the cell the *path object's* graphic state
        // (cpdf_rendertiling.cpp:154-159).  That state's fill colour is the
        // pattern itself, and text painted with a pattern colour takes the
        // outline path (cpdf_renderstatus.cpp:953-957), never the glyph
        // bitmap: its coverage is a path fill, not a FreeType bitmap.
        let saved_ft_text = self.ft_text;
        if !pattern.colored {
            self.ft_text = false;
        }
        let cell = self.build_form_display_list_at(&pattern.form, pattern_to_page);
        self.ft_text = saved_ft_text;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.core.page.glyphs.truncate(saved_glyphs);
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        let Some(cell) = cell else {
            return;
        };
        let data = TilingPatternData {
            cell: Arc::new(cell),
            matrix: [
                pattern_to_page.a as f32,
                pattern_to_page.b as f32,
                pattern_to_page.c as f32,
                pattern_to_page.d as f32,
                pattern_to_page.e as f32,
                pattern_to_page.f as f32,
            ],
            bbox: [
                pattern.bbox[0] as f32,
                pattern.bbox[1] as f32,
                pattern.bbox[2] as f32,
                pattern.bbox[3] as f32,
            ],
            x_step: pattern.x_step as f32,
            y_step: pattern.y_step as f32,
            colored: pattern.colored,
        };
        self.frames.push(Frame {
            clip: Some(bbox),
            clip_segments: Some(segments.to_vec()),
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        self.push_op(DrawOp::TilingPattern {
            bbox,
            pattern: Arc::new(data),
            tint: (!pattern.colored).then(|| [paint[0], paint[1], paint[2], 1.0]),
            alpha: paint[3].clamp(0.0, 1.0),
            blend: self.blend,
        });
        let frame = self.frames.pop().expect("pushed above");
        self.push_frame_to_parent(frame);
    }

    /// Paints the selected tiling or shading pattern through the *stroke
    /// band* of `segments`.  pdfium clips to the stroked path
    /// (`SetClip_PathStroke`, cpdf_renderstatus.cpp `SelectClipPath`) and then
    /// draws the pattern into that clip, so the stroke-colour pattern never
    /// leaks into the filled area or outside the band.
    pub(crate) fn emit_stroke_pattern(
        &mut self,
        shading: Option<&Arc<ShadingPatternData>>,
        tiling: Option<&Arc<PatternData>>,
        segments: &[PathSegment],
        bbox: Rect,
    ) {
        // The pattern only has to cover the stroke band; the miter limit is
        // the furthest a join can extend beyond the path's bbox.
        let half = f64::from(self.stroke_width()) * f64::from(self.miter_limit.max(1.0)) * 0.5;
        let half_micro = to_micro(half);
        let extent = Rect::new(
            bbox.left - half_micro,
            bbox.bottom - half_micro,
            bbox.right + half_micro,
            bbox.top + half_micro,
        );
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: None,
            blend: BlendMode::Normal,
            ops: Vec::new(),
            isolated: false,
            knockout: false,
            gray: false,
        });
        // The pattern cell carries the stroke alpha; the extruded band is the
        // clip, not a group, so the alpha applies per mark as pdfium's
        // pattern renderer does for the object's stroke state.
        let saved_fill_alpha = self.fill_alpha;
        self.fill_alpha = self.stroke_alpha;
        let mut drawn = false;
        if let Some(shading) = shading {
            drawn = self.emit_shading_pattern(
                shading,
                self.stroke_pattern_ctm,
                &[],
                extent,
                self.stroke_alpha,
            );
        }
        if !drawn {
            if let Some(tiling) = tiling {
                self.emit_tiling_pattern(
                    tiling,
                    self.stroke_pattern_ctm,
                    &[],
                    extent,
                    with_alpha(self.stroke, self.stroke_alpha),
                );
                drawn = true;
            }
        }
        self.fill_alpha = saved_fill_alpha;
        let frame = self.frames.pop().expect("pushed above");
        if !drawn || frame.ops.is_empty() {
            return;
        }
        self.push_op(DrawOp::Clip {
            bbox: extent,
            segments: segments.to_vec().into(),
            even_odd: false,
            stroke: Some(Arc::new(ClipStroke {
                width: self.stroke_width(),
                style: self.stroke_style(),
            })),
            ops: frame.ops,
        });
    }

    /// Replaces the glyphs emitted inside an `ActualText` span with one
    /// synthetic glyph per replacement character, laid out across the rect of
    /// the span's *first* text object (pdfium `CPDF_TextPage::ProcessMarkedContent`,
    /// cpdf_textpage.cpp:1176-1228).  Each replacement character is one slice
    /// of that rect, left to right in the paragraph direction, or from the
    /// right edge for an RTL run.  Later text objects under the same span
    /// produce no characters: pdfium's `PreMarkedContent` returns `kDone` when
    /// the same mark set repeats on a following text object.
    ///
    /// pdfium keeps every replacement character at the text object's start
    /// position (its bidi pass may reorder them), so the character box carries
    /// the placement rather than the origin.  The last glyph carries the
    /// span's total advance, which keeps the following glyph in the same
    /// layout run without inventing a gap.
    pub(crate) fn apply_actual_text(&mut self, span: MarkedSpan) {
        let page = &mut self.core.page;
        let end = page.glyphs.len();
        if span.start >= end {
            return;
        }
        let paint_enabled = page.paint.len() == page.glyphs.len();
        let first_object = page.styles[page.glyphs[span.start].style as usize].text_object;
        let first_end = (span.start..end)
            .position(|index| {
                page.styles[page.glyphs[index].style as usize].text_object != first_object
            })
            .map_or(end, |offset| span.start + offset);
        let first = page.glyphs[span.start];
        let first_origin = page.glyph_origin(span.start);
        let first_pen = page.glyph_pen(span.start);
        let mut first_tight = page.glyph_bbox(span.start);
        let mut first_loose = if paint_enabled {
            page.paint[span.start].bbox_loose
        } else {
            first_tight
        };
        for index in span.start + 1..first_end {
            first_tight = first_tight.union(page.glyph_bbox(index));
            if paint_enabled {
                first_loose = first_loose.union(page.paint[index].bbox_loose);
            }
        }
        if !span.actual.chars().any(is_printable_actual_text) {
            page.glyphs.drain(span.start..end);
            page.bboxes.drain(span.start..end);
            if paint_enabled {
                page.paint.drain(span.start..end);
            }
            return;
        }
        let chars: Vec<char> = span
            .actual
            .chars()
            .filter(|ch| u32::from(*ch) < 0xFFFD)
            .map(|ch| {
                let code = u32::from(ch);
                if code <= 0x80 && !ch.is_ascii_graphic() && ch != ' ' {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        if chars.is_empty() {
            page.glyphs.drain(span.start..end);
            page.bboxes.drain(span.start..end);
            if paint_enabled {
                page.paint.drain(span.start..end);
            }
            return;
        }

        let first_text = page.glyphs[span.start..first_end]
            .iter()
            .map(|glyph| page.text(glyph.text))
            .collect::<String>();
        let previous_rtl = if span.start == 0 {
            false
        } else {
            let previous_object =
                page.styles[page.glyphs[span.start - 1].style as usize].text_object;
            let previous_start = page.glyphs[..span.start]
                .iter()
                .rposition(|glyph| page.styles[glyph.style as usize].text_object != previous_object)
                .map_or(0, |index| index + 1);
            let previous_text = page.glyphs[previous_start..span.start]
                .iter()
                .map(|glyph| page.text(glyph.text))
                .collect::<String>();
            base_direction(&previous_text) == torcular_layout::TextDirection::Rtl
        };
        let rtl = base_direction(&first_text) == torcular_layout::TextDirection::Rtl
            || (previous_rtl
                && base_direction(&span.actual) == torcular_layout::TextDirection::Rtl);

        let origin = span.origin.unwrap_or(first_origin);
        let total_dx: i64 = (span.start..end)
            .map(|index| page.glyph_advance(index).x)
            .sum();
        let total_dy: i64 = (span.start..end)
            .map(|index| page.glyph_advance(index).y)
            .sum();
        let count = chars.len() as i64;
        let width = first_tight.width() as f64;
        let step = width / count as f64;
        let (cell_left, cell_right, placement_step) = if rtl {
            (
                first_tight.right as f64 - step,
                first_tight.right as f64,
                -step,
            )
        } else {
            (
                first_tight.left as f64,
                first_tight.left as f64 + step,
                step,
            )
        };
        let base = base_direction(&span.actual);
        let mut direction = base;
        let compact_origin = page.compact_origin(origin);
        let paint = paint_enabled.then(|| page.paint[span.start]);

        let mut synthetic = Vec::with_capacity(chars.len());
        let mut synthetic_bboxes = Vec::with_capacity(chars.len());
        let mut synthetic_paint = Vec::with_capacity(chars.len());
        for (index, ch) in chars.iter().enumerate() {
            let index = index as i64;
            if is_rtl_char(*ch) {
                direction = torcular_layout::TextDirection::Rtl;
            } else if ch.is_alphabetic() {
                direction = torcular_layout::TextDirection::Ltr;
            }
            let text = if base == torcular_layout::TextDirection::Rtl {
                mirror_bracket(*ch)
            } else {
                *ch
            };
            let advance = if index + 1 == count {
                Point::new(total_dx, total_dy)
            } else {
                Point::new(0, 0)
            };
            let advance_id = page.compact_advance(advance);
            let pen_delta = page.compact_pen(first_pen, advance);
            let mut glyph = first;
            glyph.text = torcular_layout::GlyphText::char(text);
            glyph.text_flags = torcular_layout::text_flags_for_char(text);
            glyph.origin = compact_origin;
            glyph.flags.set_actual_text(true);
            glyph.dir = direction;
            glyph.advance = advance_id;
            glyph.pen_delta = pen_delta;

            let offset = placement_step * index as f64;
            let left = round_to_i64(cell_left + offset);
            let right = round_to_i64(cell_right + offset);
            let bbox = Rect::new(
                left.min(right),
                first_tight.bottom,
                left.max(right),
                first_tight.top,
            );
            synthetic.push(glyph);
            synthetic_bboxes.push(bbox);
            if let Some(paint) = paint {
                synthetic_paint.push(torcular_layout::GlyphPaint {
                    bbox_loose: Rect::new(
                        left.min(right),
                        first_loose.bottom,
                        left.max(right),
                        first_loose.top,
                    ),
                    render_mode: paint.render_mode,
                    gid: 0,
                    trm_e: paint.trm_e,
                    trm_f: paint.trm_f,
                });
            }
        }
        page.glyphs.splice(span.start..end, synthetic);
        page.bboxes.splice(span.start..end, synthetic_bboxes);
        if paint_enabled {
            page.paint.splice(span.start..end, synthetic_paint);
        }
    }

    pub(crate) fn show_array(&mut self, items: &[Object]) {
        for item in items {
            match item {
                Object::String(bytes, _) => {
                    let space = self
                        .pending_tj
                        .take()
                        .is_some_and(|tj| self.tj_wants_space(tj, bytes));
                    let start = self.core.page.glyphs.len();
                    self.show_string(bytes);
                    if space {
                        if let Some(glyph) = self.core.page.glyphs.get_mut(start) {
                            glyph.flags.set_synthetic_space_before(true);
                        }
                    }
                }
                Object::Integer(_) | Object::Real(_) => {
                    if let Ok(value) = item.as_float() {
                        let value = f64::from(value);
                        self.pending_tj = Some(self.pending_tj.unwrap_or(0.0) + value);
                        if self.current_font.as_ref().is_some_and(|font| font.vertical) {
                            // In vertical writing a TJ number moves the
                            // text matrix down, not left.
                            let dy = -value / 1000.0 * self.core.text_state.font_size;
                            self.core.text_matrix =
                                Matrix::translate(0.0, dy).then(self.core.text_matrix);
                        } else {
                            let dx = -value / 1000.0
                                * self.core.text_state.font_size
                                * self.core.text_state.h_scale;
                            self.core.text_matrix =
                                Matrix::translate(dx, 0.0).then(self.core.text_matrix);
                        }
                    }
                }
                _ => {}
            }
        }
        self.pending_tj = None;
    }

    /// pdfium's within-text-object space (`ProcessTextObjectItems`): a TJ
    /// adjustment wider than `CalculateSpaceThreshold` becomes a generated
    /// space before the next string's first code.
    pub(crate) fn tj_wants_space(&self, tj: f64, bytes: &[u8]) -> bool {
        let Some(font) = self.current_font.as_ref() else {
            return false;
        };
        let code_len = usize::from(font.code_len.max(1));
        let chunk = if font.embedded_cmap.is_none() && !font.shift_jis && !font.gbk {
            bytes.get(..code_len)
        } else {
            font.code_chunks(bytes).into_iter().next()
        };
        let Some(chunk) = chunk else {
            return false;
        };
        let code = chunk
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
        let trm = self
            .core
            .text_state
            .rendering_matrix(self.core.text_matrix, self.core.ctm);
        let font_size_h = column_length(trm.a, trm.b);
        if font_size_h <= 0.0 {
            return false;
        }
        let mut spacing = -font_size_h * tj / 1000.0;
        // `CalculateBaseSpace` removes the character-spacing baseline.
        let font_size = self.core.text_state.font_size.abs();
        if font_size > 0.0 {
            spacing -= self.core.text_state.char_spacing * (font_size_h / font_size);
        }
        if spacing <= 0.0 {
            return false;
        }
        let space_width = self
            .space_code(font)
            .map(|space| Self::char_width_units(font, space))
            .filter(|width| *width > 0.0);
        let mut threshold = space_width.map_or(0.0, |width| font_size_h * width / 1000.0);
        if threshold > font_size_h / 3.0 {
            threshold = 0.0;
        } else {
            threshold /= 2.0;
        }
        if threshold == 0.0 {
            threshold = normalize_width_threshold(Self::char_width_units(font, code)) * font_size_h
                / 1000.0;
        }
        threshold > 0.0 && spacing >= threshold
    }

    /// `GetCharWidth` (cpdf_textpage.cpp:167-189): the declared width,
    /// falling back to the embedded face's own advance when the /Widths or
    /// /W table does not cover the code.
    pub(crate) fn char_width_units(font: &Font, code: u32) -> f64 {
        let declared = font.width(code);
        if declared > 0.0 {
            return declared;
        }
        let Some(data) = &font.font_data else {
            return 0.0;
        };
        let Ok(face) = skrifa::FontRef::new(data.as_slice()) else {
            return 0.0;
        };
        let Some(gid) = font.glyph_id(&face, code, font.code_len.max(1)) else {
            return 0.0;
        };
        let metrics = face.glyph_metrics(
            skrifa::instance::Size::new(1000.0),
            skrifa::instance::LocationRef::default(),
        );
        metrics
            .advance_width(skrifa::GlyphId::new(gid))
            .map(f64::from)
            .unwrap_or(0.0)
    }

    pub(crate) fn space_code(&self, font: &Font) -> Option<u32> {
        let code_len = font.code_len.max(1);
        if font.decode(32, code_len) == " " {
            return Some(32);
        }
        // Composite fonts map the space through ToUnicode at an arbitrary
        // code; pdfium's `CharCodeFromUnicode(' ')` reverse-looks it up.
        let code = font.reverse_code_for_char(' ')?;
        (font.decode(code, code_len) == " ").then_some(code)
    }

    pub(crate) fn show_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.current_font.clone() else {
            return;
        };
        // The glyph vector is the largest text-side allocation.  Reserve one
        // slot per character code (the common one-code-one-glyph case) so a
        // page with many show operations does not repeatedly reallocate it.
        let estimate = bytes.len() / usize::from(font.code_len.max(1));
        if estimate > 0 {
            self.core.page.glyphs.reserve(estimate);
        }
        // The rendering matrix's linear part only changes if the text matrix
        // rotates/scales, and Tj advances by translation; compute the shared
        // font-size/matrix micro values once per show operation.
        let mut trm = self
            .core
            .text_state
            .rendering_matrix(self.core.text_matrix, self.core.ctm);
        let mut text_to_user = self.core.text_matrix.then(self.core.ctm);
        let metrics = self.core.prepare_glyph_metrics(trm);
        let font_id = self.core.font_id_for(&font.base_name);
        let effective_size = metrics.map_or_else(
            || column_length(trm.a, trm.b).min(column_length(trm.c, trm.d)),
            |metrics| metrics.effective_size,
        );
        let font_size_micro = metrics.map_or_else(
            || to_micro(effective_size),
            |metrics| metrics.font_size_micro,
        );
        let tfs_micro = metrics.map_or_else(
            || to_micro(self.core.text_state.font_size),
            |metrics| metrics.tfs_micro,
        );
        let trm_abcd = metrics.map_or_else(
            || {
                let micro = trm.to_micro();
                [micro[0], micro[1], micro[2], micro[3]]
            },
            |metrics| metrics.trm_abcd_micro,
        );
        let rise_device = if self.core.text_state.rise == 0.0 {
            0
        } else {
            to_micro(text_to_user.apply_xy(0.0, self.core.text_state.rise).1 - text_to_user.f)
        };
        let mcid = self
            .mcid_stack
            .last()
            .copied()
            .flatten()
            .map_or(NO_MCID, |id| id.saturating_add(1));
        // The colour pipeline works in LINEAR sRGB; the probe/write path
        // re-emits `rg` in gamma-encoded sRGB, so encode here with the
        // same piecewise transfer the blitter uses.
        let encode = torcular_display::icc::encode_srgb_value;
        let fill_rgb = [
            (encode(self.fill[0]) * 255.0).round() as u8,
            (encode(self.fill[1]) * 255.0).round() as u8,
            (encode(self.fill[2]) * 255.0).round() as u8,
        ];
        let (band_top, band_bottom) = if self.core.paint_glyphs {
            (0, 0)
        } else {
            let (top_em, bottom_em) = font.show_band(bytes);
            let scale = column_length(trm.c, trm.d);
            (
                (top_em * scale * 1_000_000.0) as i64,
                (bottom_em * scale * 1_000_000.0) as i64,
            )
        };
        let ink = if self.core.paint_glyphs {
            [0; 4]
        } else {
            match font.show_ink_box(bytes) {
                Some([x_min, y_min, x_max, y_max]) => {
                    let mut left = f64::INFINITY;
                    let mut bottom = f64::INFINITY;
                    let mut right = f64::NEG_INFINITY;
                    let mut top = f64::NEG_INFINITY;
                    for (x, y) in [
                        (x_min, y_min),
                        (x_max, y_min),
                        (x_max, y_max),
                        (x_min, y_max),
                    ] {
                        let (px, py) = trm.apply_xy(x, y);
                        left = left.min(px - trm.e);
                        right = right.max(px - trm.e);
                        bottom = bottom.min(py - trm.f);
                        top = top.max(py - trm.f);
                    }
                    [
                        to_micro(left),
                        to_micro(bottom),
                        to_micro(right),
                        to_micro(top),
                    ]
                }
                None => [0; 4],
            }
        };
        let style_id = self.core.page.intern_style(GlyphStyle {
            trm: trm_abcd,
            font_size: font_size_micro,
            font: font_id,
            text_object: self.core.text_object,
            show_object: self.core.show_object,
            mcid,
            marked: self.marked_epoch,
            tfs: clamp_i32(tfs_micro),
            rise: clamp_i32(rise_device),
            // The face's own /ItalicAngle drives the synthetic-oblique
            // shear in the translation writer (tan(angle)); 0 = upright.
            italic_angle_mdeg: font
                .italic_angle
                .map(|angle| clamp_i32((angle * 1000.0) as i64))
                .unwrap_or(0),
            vertical: font.vertical,
            fill_rgb,
            band_top,
            band_bottom,
            ink,
            metric_bits: GlyphStyle::compute_metrics(trm_abcd, font.vertical),
        });
        if let Some(glyphs) = font.shape_page_run(bytes) {
            for glyph in glyphs {
                let (dx, dy) = self.show_code_with(
                    &font,
                    &[],
                    Some(glyph),
                    metrics,
                    trm,
                    text_to_user,
                    font_id,
                    style_id,
                );
                let de = dx * text_to_user.a + dy * text_to_user.c;
                let df = dx * text_to_user.b + dy * text_to_user.d;
                text_to_user.e += de;
                text_to_user.f += df;
                trm.e += de;
                trm.f += df;
            }
            self.showed_since_eol = true;
            return;
        }
        let vertical_gids = if font.vertical {
            font.vertical_variant_gids(bytes)
        } else {
            None
        };
        // Fixed-width simple fonts are the common case: iterate the byte
        // slices directly instead of collecting them into a Vec first.
        let mut chunk_index = 0usize;
        if font.embedded_cmap.is_none() && !font.shift_jis && !font.gbk {
            let code_len = usize::from(font.code_len.max(1));
            for chunk in bytes.chunks(code_len) {
                let shaped = vertical_gids
                    .as_ref()
                    .and_then(|gids| gids.get(chunk_index))
                    .map(|&gid| {
                        let code = chunk
                            .iter()
                            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                        crate::font::PageShapedGlyph::vertical(code, chunk.len() as u8, gid)
                    });
                chunk_index += 1;
                let (dx, dy) = self.show_code_with(
                    &font,
                    chunk,
                    shaped,
                    metrics,
                    trm,
                    text_to_user,
                    font_id,
                    style_id,
                );
                let de = dx * text_to_user.a + dy * text_to_user.c;
                let df = dx * text_to_user.b + dy * text_to_user.d;
                text_to_user.e += de;
                text_to_user.f += df;
                trm.e += de;
                trm.f += df;
            }
        } else {
            for chunk in font.code_chunks(bytes) {
                let shaped = vertical_gids
                    .as_ref()
                    .and_then(|gids| gids.get(chunk_index))
                    .map(|&gid| {
                        let code = chunk
                            .iter()
                            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                        crate::font::PageShapedGlyph::vertical(code, chunk.len() as u8, gid)
                    });
                chunk_index += 1;
                let (dx, dy) = self.show_code_with(
                    &font,
                    chunk,
                    shaped,
                    metrics,
                    trm,
                    text_to_user,
                    font_id,
                    style_id,
                );
                let de = dx * text_to_user.a + dy * text_to_user.c;
                let df = dx * text_to_user.b + dy * text_to_user.d;
                text_to_user.e += de;
                text_to_user.f += df;
                trm.e += de;
                trm.f += df;
            }
        }
        self.showed_since_eol = true;
    }

    /// Paints one positioned text run that did not come from a content
    /// stream (the XFA template layout).  The run is shaped with `font`
    /// (already resolved through the substitute path), then goes through the
    /// exact glyph/marking path a `Tj` would: the glyphs enter
    /// `LayoutPage` (text, search, item lines, translate) and the paint ops
    /// come from the same outline/bitmap emitters.
    ///
    /// `origin_x`/`baseline` are page-space points; `color` is sRGB.
    pub fn draw_xfa_text(
        &mut self,
        font: &Arc<Font>,
        size: f64,
        origin_x: f64,
        baseline: f64,
        text: &str,
        color: [u8; 4],
        word_spacing: f64,
    ) {
        if text.is_empty() || size <= 0.0 {
            return;
        }
        let Some(pieces) = font.encode_text_pieces(text) else {
            return;
        };
        let saved_state = self.core.text_state;
        let saved_matrix = self.core.text_matrix;
        let saved_ctm = self.core.ctm;
        let saved_font = self.current_font.take();
        let saved_fill = self.fill;
        let saved_space = self.fill_space.clone();
        let saved_showed = self.showed_since_eol;
        self.core.text_state = TextState {
            font_size: size,
            ..TextState::default()
        };
        self.core.ctm = Matrix::IDENTITY;
        self.core.text_matrix = Matrix::translate(origin_x, baseline);
        self.fill = [
            f32::from(color[0]) / 255.0,
            f32::from(color[1]) / 255.0,
            f32::from(color[2]) / 255.0,
            1.0,
        ];
        self.fill_space = PdfColorSpace::Rgb { icc: None };
        self.current_font = Some(Arc::clone(font));
        // One text object per run: glyph grouping never joins two fields.
        self.core.text_object = self.core.text_object.wrapping_add(1);
        // A justified run widens each inter-word space by `word_spacing`
        // points.  The shaper has no per-space adjustment, so fixed-length
        // code strings are shown in slices that end at a whitespace code and
        // the text matrix is advanced by each slice's own width plus the
        // extra spacing.  `word_spacing == 0` keeps the old single show.
        let split_fixed = font.embedded_cmap.is_none() && !font.shift_jis && !font.gbk;
        let step = usize::from(font.code_len.clamp(1, 4));
        for piece in pieces {
            match piece {
                crate::font::TextPiece::Codes(bytes) => {
                    if word_spacing == 0.0 || !split_fixed || step == 0 || bytes.len() < step {
                        self.core.show_object = self.core.show_object.wrapping_add(1);
                        self.show_string(&bytes);
                        continue;
                    }
                    let mut start = 0;
                    let mut offset = 0;
                    while offset + step <= bytes.len() {
                        let code = bytes[offset..offset + step]
                            .iter()
                            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                        offset += step;
                        if Self::is_word_space(&font.decode_text(code, font.code_len.max(1))) {
                            self.core.show_object = self.core.show_object.wrapping_add(1);
                            self.show_string(&bytes[start..offset]);
                            let advance = Self::xfa_span_width(font, &bytes[start..offset], size)
                                + word_spacing;
                            self.core.text_matrix =
                                Matrix::translate(advance, 0.0).then(self.core.text_matrix);
                            start = offset;
                        }
                    }
                    if start < bytes.len() {
                        self.core.show_object = self.core.show_object.wrapping_add(1);
                        self.show_string(&bytes[start..]);
                    }
                }
                crate::font::TextPiece::Gap(advance) => {
                    let dx = advance / 1000.0 * size + word_spacing;
                    self.core.text_matrix = Matrix::translate(dx, 0.0).then(self.core.text_matrix);
                }
            }
        }
        self.core.text_state = saved_state;
        self.core.text_matrix = saved_matrix;
        self.core.ctm = saved_ctm;
        self.current_font = saved_font;
        self.fill = saved_fill;
        self.fill_space = saved_space;
        self.showed_since_eol = saved_showed;
    }

    /// Paints one positioned image that did not come from a content stream
    /// (the XFA template's `<value><image>`).  `bbox` is the image's
    /// page-space rectangle; `matrix` maps its unit square to page space, so
    /// an upright fit is `[w, 0, 0, h, x, y]`.  The bytes reach the
    /// renderer's DCT decoder unchanged, exactly like a `Do` on a DCTDecode
    /// image XObject.
    pub fn draw_xfa_image(&mut self, bbox: Rect, image: Arc<ImageData>, matrix: [f32; 6]) {
        self.push_op(DrawOp::Image {
            bbox,
            image,
            matrix,
            tint: None,
            ink: None,
            intent: self.render_intent,
            bpc: self.black_point,
            alpha: self.fill_alpha,
            blend: self.blend,
        });
    }

    /// True only for an ASCII space: justification counts the same character
    /// the XML paragraph wrapping does, so a tab or no-break space is not
    /// stretched.
    pub(crate) fn is_word_space(text: &crate::DecodedText) -> bool {
        match text {
            crate::DecodedText::Char(ch) => *ch == ' ',
            crate::DecodedText::Shared(text) => text.as_ref() == " ",
            crate::DecodedText::Owned(text) => text == " ",
            crate::DecodedText::Unmapped => false,
        }
    }

    /// Advance in points of a fixed-length code slice, matching the metrics
    /// `show_string` uses (glyph width times the font matrix).  Used to step
    /// the text matrix between slices of a justified run.
    pub(crate) fn xfa_span_width(font: &Font, bytes: &[u8], size: f64) -> f64 {
        let step = usize::from(font.code_len.clamp(1, 4)).max(1);
        let mut units = 0.0;
        for chunk in bytes.chunks(step) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            units += font.width(code) * font.font_matrix_a;
        }
        units / 1000.0 * size
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn show_code_with(
        &mut self,
        font: &Arc<Font>,
        chunk: &[u8],
        shaped: Option<crate::font::PageShapedGlyph>,
        metrics: Option<GlyphMetrics>,
        trm: Matrix,
        text_to_user: Matrix,
        font_id: FontId,
        style_id: u32,
    ) -> (f64, f64) {
        let (
            code,
            actual_len,
            override_gid,
            glyph_text,
            width_override,
            vertical_width_override,
            shaped_offset,
            char_code,
            word_space,
        ) = match shaped {
            Some(glyph) => (
                glyph.code,
                glyph.code_len,
                Some(glyph.gid),
                glyph
                    .text
                    .unwrap_or_else(|| font.decode_text(glyph.code, glyph.code_len)),
                glyph.width,
                glyph.vertical_width,
                glyph.offset,
                glyph.char_code.unwrap_or(glyph.code),
                glyph
                    .word_space
                    .unwrap_or(!font.composite && glyph.code == 32),
            ),
            None => {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                let actual_len = chunk.len() as u8;
                (
                    code,
                    actual_len,
                    None,
                    font.decode_text(code, actual_len),
                    None,
                    None,
                    (0.0, 0.0),
                    code,
                    !font.composite && code == 32,
                )
            }
        };
        let w_glyph = width_override.unwrap_or_else(|| font.width(code));
        let w_text = w_glyph * font.font_matrix_a;
        let bbox_tight = transform_bbox(
            trm,
            shaped_offset.0,
            font.descent + shaped_offset.1,
            shaped_offset.0 + w_text,
            font.ascent + shaped_offset.1,
        );
        let bbox_loose = if self.core.paint_glyphs {
            transform_bbox(
                trm,
                shaped_offset.0,
                font.bbox[1] + shaped_offset.1,
                shaped_offset.0 + w_text,
                font.bbox[3] + shaped_offset.1,
            )
        } else {
            torcular_layout::Rect::ZERO
        };

        let origin_offset = if font.vertical {
            let (v1x, v1y) = font.vertical_origin(code);
            (
                -v1x / 1000.0 + shaped_offset.0,
                -v1y / 1000.0 + shaped_offset.1,
            )
        } else {
            shaped_offset
        };
        // Vertical glyphs are centred on the text position: pdfium shifts
        // the glyph origin by (-v1x, -v1y)*font_size/1000
        // (`cpdf_font.cpp:479-481`).
        let glyph_to_user = if font.vertical {
            Matrix::translate(
                origin_offset.0 * self.core.text_state.font_size * self.core.text_state.h_scale,
                origin_offset.1 * self.core.text_state.font_size,
            )
            .then(text_to_user)
        } else {
            text_to_user
        };
        let mut pen = GlyphPen::new(
            glyph_to_user,
            self.core.text_state.h_scale,
            self.core.text_state.rise,
        );
        let mut mode = self.core.text_state.render_mode;
        // Type3 glyphs are always painted as fills (except invisible):
        // pdfium cpdf_streamcontentparser.cpp:1500-1502; pdf.js
        // canvas.js:2817-2822,3116-3117.
        if font.type3 && mode != 3 {
            mode = 0;
        }
        let outline_key = (!self.text_only && !font.type3).then(|| match override_gid {
            Some(gid) => GlyphOutlineKey::new(
                font,
                gid,
                0,
                glyph_to_user,
                self.core.text_state.font_size,
                self.core.text_state.h_scale,
                self.core.text_state.rise,
            ),
            None => GlyphOutlineKey::new(
                font,
                code,
                actual_len,
                glyph_to_user,
                self.core.text_state.font_size,
                self.core.text_state.h_scale,
                self.core.text_state.rise,
            ),
        });
        let cached_outline = outline_key.and_then(|key| self.cached_glyph_outline(key));
        let mut has_outline = cached_outline.is_some();
        // Outline execution is only needed to paint or clip the glyph.
        // Layout metrics come from the font's /Widths and bbox, so text
        // extraction must not pay for Type2/CFF charstring interpretation.
        if !has_outline && !self.text_only {
            has_outline = match override_gid {
                Some(gid) => font.outline_gid_to(gid, self.core.text_state.font_size, &mut pen),
                None => font.outline_to(code, actual_len, self.core.text_state.font_size, &mut pen),
            };
        }
        let glyphs_before = self.core.page.glyphs.len();
        let (dx, dy) = self.core.record_glyph_prepared(
            GlyphInput {
                text: glyph_text,
                char_code,
                gid: override_gid.unwrap_or(code),
                rise: self.core.text_state.rise,
                style_id,
                mcid: None,
                font: None,
                fill_rgb: [0, 0, 0],
                font_id,
                w_glyph,
                font_matrix_a: font.font_matrix_a,
                tj: 0.0,
                bbox_tight,
                bbox_loose,
                origin_offset,
                word_space,
                italic_angle_mdeg: font
                    .italic_angle
                    .map(|angle| clamp_i32((angle * 1000.0) as i64))
                    .unwrap_or(0),
                vertical: font.vertical,
                w_vertical: if font.vertical {
                    vertical_width_override.unwrap_or_else(|| font.vertical_width(code))
                } else {
                    0.0
                },
            },
            trm,
            text_to_user,
            metrics,
        );
        // Zero-size text and invisible glyphs are still valid PDF, but the
        // layout records no glyph for them (`MIN_TEXT_SIZE`), so the
        // painting path must not address a phantom entry.
        let glyph_index =
            (self.core.page.glyphs.len() > glyphs_before).then(|| self.core.page.glyphs.len() - 1);
        let outline_origin = glyph_index.map(|index| self.core.page.glyph_origin(index));
        if cached_outline.is_some()
            && has_outline
            && (mode != 0
                || glyph_index.is_none()
                || self.fill_pattern.is_some()
                || self.fill_shading_pattern.is_some())
        {
            has_outline = match override_gid {
                Some(gid) => font.outline_gid_to(gid, self.core.text_state.font_size, &mut pen),
                None => font.outline_to(code, actual_len, self.core.text_state.font_size, &mut pen),
            };
        }
        // `ActualText` is positioned at the first glyph of the marked
        // span.  Capture that origin before the text matrix advances.
        if let Some(Some(span)) = self.marked_stack.last_mut() {
            if span.origin.is_none() {
                span.origin = self
                    .core
                    .page
                    .glyphs
                    .last()
                    .map(|_| self.core.page.glyph_origin(self.core.page.glyphs.len() - 1));
            }
        }

        // No outline means nothing is painted here.  For a *simple* font the
        // font layer has already painted the face's .notdef box for a code it
        // has no glyph for (ISO 32000-1 9.6.6), so this branch is the missing
        // font case and the composite one: pdfium has no placeholder marks for
        // either, and a diagnostic layout box there would be visible output no
        // reference produces
        // (bug_481_*: a malformed `Tf` at 298 pt).  The glyph is still in
        // the layout for text extraction and selection.
        //
        // Type3 glyphs are painted by *executing* their CharProc stream with
        // the text object's graphics state (pdfium ProcessType3Text,
        // cpdf_renderstatus.cpp:1004-1075), so a CharProc that sets its own
        // colour or paints several paths comes out as written.  The flattened
        // outline below stays for layout-only runs and for glyphs without a
        // CharProc.
        if font.type3 && mode != 3 && !self.text_only && self.hidden_depth == 0 {
            let _ = self.run_type3_char(font, code, glyph_to_user);
        }
        if mode != 3
            && !font.type3
            && has_outline
            && (cached_outline.is_some() || !pen.segments.is_empty())
        {
            let bbox = if !pen.segments.is_empty() {
                path_bbox(&pen.segments)
            } else if let (Some(cached), Some(origin)) = (&cached_outline, outline_origin) {
                Rect {
                    left: origin.x + cached.bbox.left,
                    bottom: origin.y + cached.bbox.bottom,
                    right: origin.x + cached.bbox.right,
                    top: origin.y + cached.bbox.top,
                }
            } else {
                Rect::ZERO
            };
            if (4..=7).contains(&mode) && self.hidden_depth == 0 {
                self.text_clip.extend_from_slice(&pen.segments);
            }
            // pdfium only snaps bitmap glyph origins for fill-only
            // text (mode 0, DrawNormalText).  Stroke/fill+stroke and
            // Type3/pattern text take the outline path, which keeps
            // the exact position.  The outline and its shape hash are
            // resolved lazily below, once per unique interned outline.
            // Fill-only text can hand the glyph to FreeType's rasteriser:
            // the op carries the face bytes and gid, and the renderer blits
            // the LCD/grayscale bitmap with pdfium's gamma table.
            // pdfium draws text whose em is larger than 50 device units as
            // outlines instead of glyph bitmaps (cfx_renderdevice.cpp:1184-1194:
            // |char2device.a| + |char2device.b| over 50 falls back to
            // DrawTextPath), which also skips hinting and the text gamma.
            let device_em = trm.a.abs() + trm.b.abs();
            let mut glyph_op_drawn = false;
            // A glyph whose text matrix is rotated away from the page axes
            // needs a rotated bitmap, and the bitmap path composites an
            // axis-aligned one, so it is drawn as an outline instead.
            // ER2003PT1Dori.pdf is a landscape slide on a /Rotate 90 page:
            // its text matrix carries the 90-degree rotation, and the bitmap
            // path (which undoes the page transpose) turned every glyph 180
            // degrees - 0.0996 against PyMuPDF where the outlines give 0.0128.
            // Only the combination is wrong: a rotated page displays through a
            // transposed matrix, and the bitmap path undoes that transpose,
            // which turns a glyph that is itself rotated 180 degrees.  Upright
            // text on a rotated page, and rotated text (vertical CJK) on an
            // upright page, both keep their bitmaps.
            let rotated_glyph = trm.b.abs() >= 1e-4 || trm.c.abs() >= 1e-4;
            let rotated_page = self.core.page.page_box.rotate % 180 == 90;
            let axis_aligned_glyph = !(rotated_glyph && rotated_page);
            if mode == 0
                && self.ft_text
                && axis_aligned_glyph
                && device_em <= 50.0
                && self.hidden_depth == 0
                && !font.vertical
                && self.fill_pattern.is_none()
                && self.fill_shading_pattern.is_none()
            {
                if let (Some(index), Some((face, face_index, legacy_gid, hinted))) =
                    (glyph_index, font.render_face(code, actual_len))
                {
                    let gid = override_gid.unwrap_or(legacy_gid);
                    let origin = self.core.page.glyph_origin(index);
                    // A generic substitute face is a multiple master: pdfium
                    // sets its weight axis from the requested weight and its
                    // width axis so the glyph's advance matches the one the
                    // font declares (cfx_face.cpp AdjustVariationParams).
                    let mm_weight = match font.substitute.as_ref() {
                        Some(substitute) if substitute.type1_program().is_some() => {
                            // synthetic_bold carries the requested weight for a
                            // face that is not itself bold.
                            if substitute.synthetic_bold {
                                700
                            } else {
                                400
                            }
                        }
                        _ => 0,
                    };
                    let mm_width = if mm_weight > 0 {
                        let advance = self.core.page.glyph_advance(index).x as f64 / 1_000_000.0;
                        let size = self.core.page.styles
                            [self.core.page.glyphs[index].style as usize]
                            .font_size as f64
                            / 1_000_000.0;
                        if size > 0.0 {
                            advance / size * 1000.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    self.push_op(DrawOp::Glyph {
                        face,
                        face_index,
                        gid,
                        hinted,
                        mm_weight,
                        mm_width,
                        linear: [trm.a as f32, trm.b as f32, trm.c as f32, trm.d as f32],
                        origin,
                        fill: with_alpha(self.fill, self.fill_alpha),
                        bbox,
                        blend: self.blend,
                    });
                    glyph_op_drawn = true;
                }
            }
            if matches!(mode, 0 | 2 | 4 | 6) && !glyph_op_drawn {
                let shading_pattern = self.fill_shading_pattern.clone();
                let pattern = self.fill_pattern.clone();
                let shading_drawn = shading_pattern.as_ref().is_some_and(|shading| {
                    self.emit_shading_pattern(
                        shading,
                        self.fill_pattern_ctm,
                        &pen.segments,
                        bbox,
                        self.fill_alpha,
                    )
                });
                if !shading_drawn {
                    if let Some(pattern) = pattern {
                        self.emit_tiling_pattern(
                            &pattern,
                            self.fill_pattern_ctm,
                            &pen.segments,
                            bbox,
                            with_alpha(self.fill, self.fill_alpha),
                        );
                    } else if let Some(outline_snap) =
                        (mode == 0).then_some(glyph_index).flatten().map(|index| {
                            let glyph = &self.core.page.glyphs[index];
                            let origin = self.core.page.glyph_origin(index);
                            let advance = self.core.page.glyph_advance(index);
                            let size = self.core.page.styles[glyph.style as usize].font_size as f32
                                / 1_000_000.0;
                            let run = self.core.text_object;
                            let outline = match &cached_outline {
                                Some(cached) => Arc::clone(&cached.outline),
                                None => {
                                    let key = outline_key.expect("outline key available");
                                    self.intern_glyph_outline(key, &pen.segments, origin)
                                }
                            };
                            (origin, advance, size, run, outline)
                        })
                    {
                        let (origin, advance, size, run, outline) = outline_snap;
                        let snap = GlyphSnap {
                            origin,
                            advance,
                            run,
                            size,
                            shape: outline.shape,
                        };
                        self.push_op(DrawOp::GlyphPath {
                            outline,
                            bbox,
                            fill: Some(with_alpha(self.fill, self.fill_alpha)),
                            blend: self.blend,
                            glyph: snap,
                        });
                    } else {
                        self.push_op(DrawOp::Path {
                            segments: pen.segments.clone(),
                            bbox,
                            fill: Some(with_alpha(self.fill, self.fill_alpha)),
                            stroke: None,
                            width: 0.0,
                            stroke_style: None,
                            even_odd: false,
                            glyph: None,
                            rect_aa: self.core.type3_char_depth > 0,
                            blend: self.blend,
                        });
                    }
                }
            }
            if matches!(mode, 1 | 2 | 5 | 6) {
                let stroke_shading = self.stroke_shading_pattern.clone();
                let stroke_tiling = self.stroke_pattern.clone();
                if stroke_shading.is_some() || stroke_tiling.is_some() {
                    self.emit_stroke_pattern(
                        stroke_shading.as_ref(),
                        stroke_tiling.as_ref(),
                        &pen.segments,
                        bbox,
                    );
                } else {
                    self.push_op(DrawOp::Path {
                        segments: pen.segments,
                        bbox,
                        fill: None,
                        stroke: Some(Box::new(with_alpha(self.stroke, self.stroke_alpha))),
                        width: self.stroke_width(),
                        stroke_style: self.stroke_style(),
                        even_odd: false,
                        glyph: None,
                        rect_aa: self.core.type3_char_depth > 0,
                        blend: self.blend,
                    });
                }
            }
        }
        (dx, dy)
    }
}
