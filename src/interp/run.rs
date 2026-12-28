//! Page/annotation/form execution: setup, streaming, groups, ink passes and finish.

use super::util::{glyph_shape_hash, simplify_clip_segments};
use super::*;

impl Interpreter {
    pub fn run(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        // Inline images whose /ColorSpace names a resource space need the
        // enclosing scope before the stream can be decoded, so the resolver
        // supplies the component count to the reader and records the space
        // for the BI handler.
        let resolver = self.inline_color_space_resolver();
        let resolve = |object: &Object| {
            resolver
                .as_ref()
                .and_then(|resolver| resolver.resolve(object))
        };
        let content =
            Content::decode_with_inline_colorspaces(content, &resolve).map_err(|err| {
                InterpretError {
                    message: format!("content stream decode failed: {err}"),
                }
            })?;
        let spaces = resolver
            .map(|resolver| resolver.spaces.into_inner())
            .unwrap_or_default();
        let saved_inline_spaces = std::mem::replace(&mut self.inline_spaces, spaces.into());

        // A pattern's /Matrix is anchored at the CTM the stream began with
        // (pdfium CPDF_Pattern::pattern_to_form = /Matrix * parent_matrix,
        // cpdf_pattern.cpp:36, and parent_matrix is fixed by
        // SetCTMAtBeginningOfContent, cpdf_streamcontentparser.cpp:1398-1405).
        let saved_stream_ctm = self.stream_ctm;
        self.stream_ctm = self.core.ctm;
        let result = self.run_operations(&content.operations);
        self.inline_spaces = saved_inline_spaces;
        self.stream_ctm = saved_stream_ctm;
        result
    }

    /// Paints annotation appearance streams on top of page content.
    ///
    /// Text extraction deliberately excludes these appearances; rendering and
    /// viewers include them.  `layout dump` therefore does not call this.
    /// Paints annotation appearance streams on top of page content.
    ///
    /// Paints annotation appearance streams on top of page content.
    ///
    /// Text extraction deliberately excludes these appearances; rendering and
    /// viewers include them, so layout dump does not call this.
    ///
    /// An appearance's own /Group is honoured like any form's.  The page's
    /// own group does not include the appearances, though: pdf.js draws
    /// annotations on a canvas of their own and MuPDF paints them after the
    /// page group (measured: an appearance keeps its blend in the device
    /// space under a /CS /DeviceCMYK page), so wrap_page_group appends them
    /// after the page's group.
    pub fn run_annotations(
        &mut self,
        doc: &Document,
        page_id: ObjectId,
        search: &crate::substitute::FontSearch,
    ) -> Result<(), InterpretError> {
        let page = doc.get_dictionary(page_id).map_err(|err| InterpretError {
            message: format!("page dictionary read failed: {err}"),
        })?;
        let Ok(annots) = page.get_deref(b"Annots", doc).and_then(Object::as_array) else {
            return Ok(());
        };
        let acroform = doc
            .catalog()
            .ok()
            .and_then(|catalog| catalog.get_deref(b"AcroForm", doc).ok())
            .and_then(|object| object.as_dict().ok());
        let need_appearances = acroform.is_some_and(|acroform| {
            acroform
                .get_opt(b"NeedAppearances")
                .and_then(|object| object.as_bool().ok())
                .unwrap_or(false)
        });
        for object in annots {
            let annotation = match object {
                Object::Reference(id) => doc.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            let Some(annotation) = annotation else {
                continue;
            };
            let flags = annotation.get(b"F").and_then(Object::as_i64).unwrap_or(0);
            let hidden = match self.annotation_visibility {
                AnnotationVisibility::Screen => flags & 0x23 != 0,
                AnnotationVisibility::Print => flags & 0x03 != 0,
                AnnotationVisibility::All => false,
            };
            if hidden {
                continue;
            }
            // An annotation's /OC entry hides it when its OCG/OCMD resolves
            // off, independently of the /F visibility flags.
            if self.annotation_hidden_by_oc(doc, annotation) {
                continue;
            }
            let Some(mut rect) = annotation.get_deref(b"Rect", doc).ok().and_then(|object| {
                let array = object.as_array().ok()?;
                let values = array
                    .iter()
                    .filter_map(|value| {
                        doc.dereference(value)
                            .ok()
                            .and_then(|(_, value)| value.as_float().ok())
                    })
                    .collect::<Vec<_>>();
                (values.len() == 4).then(|| {
                    let left = f64::from(values[0].min(values[2]));
                    let bottom = f64::from(values[1].min(values[3]));
                    let right = f64::from(values[0].max(values[2]));
                    let top = f64::from(values[1].max(values[3]));
                    Rect::new(
                        to_micro(left),
                        to_micro(bottom),
                        to_micro(right),
                        to_micro(top),
                    )
                })
            }) else {
                continue;
            };
            // Watermark annotations with /FixedPrint use the transformed
            // rectangle for placement and clipping (ISO 32000-1 12.5.6.22).
            rect = effective_annotation_rect(doc, page_id, annotation, rect);
            // pdfium's GenerateTextAP enlarges a /Text annotation to 20x20
            // for its generated icon (cpdf_generateap.cpp:1239-1243); the
            // placement and the /Rect clip follow that box.
            if annotation
                .get_opt(b"Subtype")
                .and_then(|object| object.as_name().ok())
                == Some(b"Text")
                && !has_normal_appearance(doc, annotation)
            {
                rect = Rect::new(
                    rect.left,
                    rect.bottom,
                    rect.left + 20_000_000,
                    rect.bottom + 20_000_000,
                );
            }
            let (form, bbox) = if need_appearances {
                generated_annotation_appearance(doc, annotation, rect, acroform, search)
            } else {
                None
            }
            .or_else(|| stored_annotation_appearance(doc, annotation, search))
            // No stored /AP: pdfium generates a widget appearance from /FT,
            // /V, /MK and /BS (cpdf_appearancegenerator_forms.cpp), whatever
            // /NeedAppearances says, and a shape appearance for Square,
            // Circle and the other geometric subtypes.
            .or_else(|| generated_annotation_appearance(doc, annotation, rect, acroform, search))
            .or_else(|| {
                generated_shape_appearance(doc, annotation, rect, Some(&self.res().fonts), search)
            })
            .map_or((None, None), |(form, bbox)| (Some(form), Some(bbox)));
            let (Some(form), Some(bbox)) = (form, bbox) else {
                continue;
            };
            // pdfium's `CFX_Matrix::MatchRect` (fx_coordinates.cpp:438-449):
            // scale each axis by rect/aabb, but keep scale 1 for a degenerate
            // axis, and translate the transformed bbox's corner to the rect's.
            // The form /Matrix is in POINTS while `bbox` is in µpt: scale
            // the matrix's translation so the mapped BBox lands in µpt too
            // (linear parts are unitless).  Without this the mapped box
            // stays at the raw /Rect coordinates, `extra` collapses to a
            // no-op and the whole appearance paints at the page origin —
            // outside the /Rect clip, i.e. invisible (Acrobat freetext
            // fixtures).
            let matrix_micro = Matrix::new(
                form.matrix.a,
                form.matrix.b,
                form.matrix.c,
                form.matrix.d,
                form.matrix.e * 1_000_000.0,
                form.matrix.f * 1_000_000.0,
            );
            let transformed = transformed_bbox(bbox, matrix_micro);
            let scale_x = if transformed.width() == 0 {
                1.0
            } else {
                rect.width() as f64 / transformed.width() as f64
            };
            let scale_y = if transformed.height() == 0 {
                1.0
            } else {
                rect.height() as f64 / transformed.height() as f64
            };
            let rect_left = rect.left as f64 / 1_000_000.0;
            let rect_bottom = rect.bottom as f64 / 1_000_000.0;
            let rect_top = rect.top as f64 / 1_000_000.0;
            let mut extra = Matrix::new(
                scale_x,
                0.0,
                0.0,
                scale_y,
                rect_left - transformed.left as f64 / 1_000_000.0 * scale_x,
                rect_bottom - transformed.bottom as f64 / 1_000_000.0 * scale_y,
            );
            // `/F` bit 5 (NoRotate) counter-rotates the appearance about the
            // rect's top-left by the page rotation (pdfium
            // cpdf_annot.cpp:64-75).
            let rotation = self.core.page.page_box.rotate;
            if flags & 0x10 != 0 && rotation % 360 != 0 {
                let angle = std::f64::consts::PI / 2.0 * f64::from(rotation / 90);
                let (sin, cos) = angle.sin_cos();
                extra = extra
                    .then(Matrix::translate(-rect_left, -rect_top))
                    .then(Matrix::new(cos, sin, -sin, cos, 0.0, 0.0))
                    .then(Matrix::translate(rect_left, rect_top));
            }
            // pdfium draws an annotation appearance from a fresh graphics
            // state: DrawAppearance() plays the AP form with the page matrix
            // and the stream's own /Matrix (cpdf_annot.cpp:1109-1160), and
            // the form's parser starts at CPDF_AllStates' defaults.  Nothing
            // the page content leaves behind belongs to the appearance — the
            // CTM least of all, since a Word-style content stream that starts
            // with `1 0 0 -1 0 792 cm` leaves a page-sized flip installed and
            // every appearance then paints into the mirrored half of the page
            // and is clipped away by its own /Rect.
            self.reset_for_annotation_appearance();
            self.frames.push(Frame {
                clip: Some(rect),
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            });
            self.run_form_with_matrix(&form, extra);
            let frame = self.frames.pop().expect("pushed above");
            self.push_frame_to_parent(frame);
        }
        Ok(())
    }

    /// Whether an annotation's `/OC` entry resolves to hidden optional
    /// content.  The state comes from the same OCG visibility table that
    /// `/OC` marked-content uses (`ocg_states` / `hidden_ocg_names`).
    pub(crate) fn annotation_hidden_by_oc(
        &self,
        doc: &Document,
        annotation: &torcular_syntax::Dictionary,
    ) -> bool {
        let Some(object) = annotation.get_opt(b"OC") else {
            return false;
        };
        !self.annotation_oc_visible(doc, object, 0)
    }

    fn annotation_oc_visible(&self, doc: &Document, object: &Object, level: usize) -> bool {
        if level > 32 {
            return true;
        }
        if let Object::Array(array) = object {
            return self.ve_visible(array, level + 1).unwrap_or(false);
        }
        let id = object.as_reference().ok();
        let resolved = match object {
            Object::Reference(_) => doc
                .dereference(object)
                .ok()
                .map(|(_, value)| value.clone()),
            other => Some(other.clone()),
        };
        let Some(resolved) = resolved else {
            return true;
        };
        let Ok(dict) = resolved.as_dict() else {
            return true;
        };
        !self.optional_content_is_hidden(dict, id)
    }

    /// Restores the default graphics state (ISO 32000-1 Table 52) that an
    /// annotation appearance stream begins with; pdfium builds one per
    /// annotation in `CPDF_Annot::DrawAppearance` rather than reusing the
    /// page content's state.
    pub(crate) fn reset_for_annotation_appearance(&mut self) {
        self.core.ctm = Matrix::IDENTITY;
        self.stack.clear();
        self.core.text_state = TextState::default();
        self.core.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        self.current_font = None;
        self.fill = [0.0, 0.0, 0.0, 1.0];
        self.stroke = [0.0, 0.0, 0.0, 1.0];
        self.fill_alpha = 1.0;
        self.stroke_alpha = 1.0;
        self.line_width = 1.0;
        self.line_cap = StrokeCap::Butt;
        self.line_join = StrokeJoin::Miter;
        self.miter_limit = 10.0;
        self.dash.clear();
        self.dash_offset = 0.0;
        self.blend = BlendMode::Normal;
        self.fill_space = PdfColorSpace::Gray { icc: None };
        self.stroke_space = PdfColorSpace::Gray { icc: None };
        self.fill_pattern = None;
        self.stroke_pattern = None;
        self.fill_shading_pattern = None;
        self.stroke_shading_pattern = None;
        self.path.clear();
        self.path_ctm = None;
        self.pending_clip = None;
        self.current_point = None;
        self.subpath_start = None;
    }

    pub fn run_page(&mut self, doc: &Document, page_id: ObjectId) -> Result<(), InterpretError> {
        self.output_intent = output_intent_profile(doc);
        let page_defaults = self.res().default_color_spaces.clone();
        let page_group = doc
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page_group(doc, page, &page_defaults));
        self.page_group = page_group.as_ref().map(|(group, _)| *group);
        self.page_group_icc = page_group.and_then(|(_, icc)| icc);
        self.page_ink_possible = self.page_group == Some(PageGroup::Cmyk);
        let content = doc.get_page_content(page_id);
        self.run_streaming(&content)?;
        // The annotation appearances painted later are outside the page group,
        // so the group covers this many ops.
        self.page_content_ops = if self.page_group.is_some() {
            self.frames[0].ops.len()
        } else {
            0
        };
        if self.page_group == Some(PageGroup::Cmyk) && self.page_ink_possible {
            // The page content blends in CMYK: keep its normal ops as the
            // fallback and record the two ink passes.  Only a page whose
            // marks all have CMYK tints can be recorded, so a page with an
            // image or a DeviceGray colour costs nothing extra.  The
            // annotation appearances are appended to these passes by
            // run_annotations.
            let group = self.page_group_icc.clone();
            // A page group has no single Do; false is the default BPC.
            self.page_ink = self.record_ink_passes(&content, group, 0, None);
        }
        Ok(())
    }

    /// Page content is interpreted one operation at a time with a reused
    /// operand vector.  A decode error aborts the page exactly like the
    /// eager path; callers discard the interpreter on error.
    pub(crate) fn run_streaming(&mut self, content: &[u8]) -> Result<(), InterpretError> {
        let saved_stream_ctm = self.stream_ctm;
        self.stream_ctm = self.core.ctm;
        // The page path decodes lazily, so each inline image's space is
        // resolved while its BI is parsed and drained into the queue before
        // that BI is handled.
        let resolver = self.inline_color_space_resolver();
        let resolve = |object: &Object| {
            resolver
                .as_ref()
                .and_then(|resolver| resolver.resolve(object))
        };
        let saved_inline_spaces = std::mem::take(&mut self.inline_spaces);
        let mut operands = Vec::new();
        let mut operations = Content::decode_iter_with_inline_colorspaces(content, &resolve);
        let mut drained = 0usize;
        let mut result = Ok(());
        // No inline-image token means the resolver never records a space;
        // skip its per-operation RefCell check on ordinary content streams.
        let has_inline_images =
            resolver.is_some() && content.windows(2).any(|window| window == b"BI");
        while let Some(item) = operations.next_into(&mut operands) {
            if has_inline_images {
                if let Some(resolver) = resolver.as_ref() {
                    let spaces = resolver.spaces.borrow();
                    if spaces.len() > drained {
                        self.inline_spaces.extend(spaces[drained..].iter().cloned());
                        drained = spaces.len();
                    }
                }
            }
            match item {
                Ok(operator) => self.run_operation_parts(operator.as_ref(), &operands),
                Err(err) => {
                    result = Err(InterpretError {
                        message: format!("content stream decode failed: {err}"),
                    });
                    break;
                }
            }
        }
        self.inline_spaces = saved_inline_spaces;
        self.stream_ctm = saved_stream_ctm;
        result
    }

    /// Finishes the page for a raster-only consumer: the display list is
    /// built, but line/run grouping for the translation-facing `LayoutPage`
    /// is skipped.  A page render does not read the grouped layout, so this
    /// avoids walking every glyph twice on text-heavy pages.
    pub fn finish_display_list(mut self) -> DisplayList {
        let mut display_list = self.take_display_list();
        self.wrap_page_group(&mut display_list);
        display_list
    }

    pub fn finish_page(mut self) -> (LayoutPage, DisplayList) {
        if self.build_line_text {
            if self.flag_duplicates {
                self.core.page.group();
            } else {
                self.core.page.group_without_duplicate_flags();
            }
        } else {
            self.core.page.group_for_text();
        }
        let mut display_list = self.take_display_list();
        self.wrap_page_group(&mut display_list);
        (self.core.page, display_list)
    }

    /// Finishes the page without building runs, lines or blocks.
    ///
    /// Text-page consumers order glyphs themselves; skipping the layout
    /// grouping keeps their cost proportional to the glyph count and avoids
    /// constructing a paragraph model they never read.
    pub fn finish_ungrouped(self) -> LayoutPage {
        self.core.page
    }

    /// Wraps the finished page in its own transparency group when `/Group`
    /// names a non-RGB space and the group is isolated (ISO 32000-1 11.4.7).
    ///
    /// A grey page group greys everything the page painted, annotation
    /// appearances included.  A CMYK page group is the two ink recordings
    /// made while the content and then the annotations ran; an appearance
    /// that has no CMYK tint makes the page fall back as a whole.
    pub(crate) fn wrap_page_group(&mut self, list: &mut DisplayList) {
        // The page group covers the page content; the annotation
        // appearances painted after it stay outside, in the device space.
        let split = self.page_content_ops.min(list.ops.len());
        if let Some((cmy, k)) = self.page_ink.take() {
            let mut ops = Vec::with_capacity(list.ops.len() + 1);
            ops.push(DrawOp::CmykGroup {
                alpha: 1.0,
                blend: BlendMode::Normal,
                cmy,
                k,
                icc: self.page_group_icc.clone(),
                // A page group has no single Do; 0 and false are the
                // defaults.
                intent: 0,
                bpc: None,
            });
            ops.extend(list.ops.split_off(split));
            list.ops = ops;
        } else if self.page_group == Some(PageGroup::Gray) {
            let tail = list.ops.split_off(split);
            let ops = std::mem::take(&mut list.ops);
            list.ops = vec![DrawOp::Group {
                alpha: 1.0,
                blend: BlendMode::Normal,
                isolated: true,
                knockout: false,
                gray: true,
                ops,
            }];
            list.ops.extend(tail);
        }
    }

    pub(crate) fn take_display_list(&mut self) -> DisplayList {
        while self.frames.len() > 1 {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }
        let frame = self.frames.pop().expect("a base frame always exists");
        let mut ops = frame.ops;
        ops.shrink_to_fit();
        DisplayList { ops }
    }

    pub(crate) fn build_form_display_list(&mut self, form: &FormData) -> Option<DisplayList> {
        // The soft-mask form is evaluated at the CTM in force when `/SMask`
        // was set (pdfium cpdf_allstates.cpp:113-114).
        let ctm = form.matrix.then(self.core.ctm);
        self.build_form_display_list_at(form, ctm)
    }

    /// Renders `form` into a standalone display list at `ctm`.  This is the
    /// cell of a tiling pattern (rendered once, then replicated) or the form
    /// of a soft mask.  `run_form_with_ctm` handles the form's `/BBox` clip,
    /// `/Group` buffering and nested resource stack.
    pub(crate) fn build_form_display_list_at(
        &mut self,
        form: &FormData,
        ctm: Matrix,
    ) -> Option<DisplayList> {
        let saved_frames = std::mem::replace(
            &mut self.frames,
            vec![Frame {
                clip: None,
                clip_segments: None,
                clip_even_odd: false,
                alpha: None,
                blend: BlendMode::Normal,
                ops: Vec::new(),
                isolated: false,
                knockout: false,
                gray: false,
            }],
        );
        let saved_ctm = self.core.ctm;
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_font = self.current_font.clone();
        let saved_path = std::mem::take(&mut self.path);
        let saved_path_ctm = self.path_ctm.take();
        let saved_pending = self.pending_clip.take();
        let saved_glyphs = self.core.page.glyphs.len();
        let saved_text_matrix = self.core.text_matrix;
        let saved_line_matrix = self.line_matrix;
        let saved_fill = self.fill;
        let saved_stroke = self.stroke;
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_line_width = self.line_width;
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_form_depth = self.form_depth;
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        self.run_form_with_ctm(form, ctm);
        let result = Some(self.take_display_list());

        self.frames = saved_frames;
        self.core.ctm = saved_ctm;
        self.stack = saved_stack;
        self.current_font = saved_font;
        self.path = saved_path;
        self.path_ctm = saved_path_ctm;
        self.pending_clip = saved_pending;
        self.core.page.glyphs.truncate(saved_glyphs);
        self.core.text_matrix = saved_text_matrix;
        self.line_matrix = saved_line_matrix;
        self.fill = saved_fill;
        self.stroke = saved_stroke;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.line_width = saved_line_width;
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        self.form_depth = saved_form_depth;
        self.marked_stack = saved_marked_stack;
        result
    }

    /// Execute a form XObject in its own graphics state.
    ///
    /// ISO 32000-1 §8.10.1 saves the graphics state before a form runs and
    /// restores it afterwards.  A form is allowed to leave `q`/`Q` unbalanced
    /// (damaged writers do), so its internal stack must not become the caller's
    /// stack; otherwise a later `Q` pops the wrong state and the form's CTM
    /// leaks into the rest of the page.
    /// Paints one Type3 glyph by executing its CharProc stream with the
    /// caller's graphics state (pdfium ProcessType3Text, cpdf_renderstatus.cpp:
    /// 1004-1075): the glyph matrix is FontMatrix x font size, offset by the
    /// glyph position, then the text matrix and CTM.  A CharProc that sets its
    /// own colour, line width or pattern therefore comes out as written
    /// instead of being flattened to one path in the text colour.
    pub(crate) fn run_type3_char(
        &mut self,
        font: &Arc<Font>,
        code: u32,
        text_to_user: Matrix,
    ) -> bool {
        if self.type3_depth >= MAX_TYPE3_RUN_DEPTH {
            return false;
        }
        let Some(data) = font.type3_charproc(code) else {
            return false;
        };
        let size = self.core.text_state.font_size;
        let fm = font.font_matrix;
        let glyph_to_text = Matrix::new(
            fm[0] * size,
            fm[1] * size,
            fm[2] * size,
            fm[3] * size,
            fm[4] / 1000.0 * size,
            fm[5] / 1000.0 * size,
        );
        // GlyphPen applies the horizontal scale and the rise before the text
        // matrix; keep the same composition so an executed CharProc lands on
        // the geometry the flattened outline would have produced.
        let pen = Matrix::new(
            self.core.text_state.h_scale,
            0.0,
            0.0,
            1.0,
            0.0,
            self.core.text_state.rise,
        );
        let ctm = glyph_to_text.then(pen).then(text_to_user);

        let saved_ctm = self.core.ctm;
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_text_matrix = self.core.text_matrix;
        let saved_line_matrix = self.line_matrix;
        let saved_text_state = self.core.text_state;
        let saved_font = self.current_font.clone();
        let saved_path = std::mem::take(&mut self.path);
        let saved_path_ctm = self.path_ctm.take();
        let saved_pending_clip = self.pending_clip.take();
        let saved_current_point = self.current_point;
        let saved_subpath_start = self.subpath_start;
        let saved_fill = self.fill;
        let saved_stroke = self.stroke;
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_line_width = self.line_width;
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_frame_depth = self.frames.len();

        // A CharProc runs in the font's own /Resources when it has them and
        // in the caller's when it does not: pdf.js
        // `loadType3Data` takes `dict.get("Resources") || resources`
        // (pdf.worker.mjs), and ISO 32000-1 7.8.3 makes a font's dictionary
        // the complete list for its charprocs.  pdfium resolves the charproc
        // image case not at all; pdf.js paints it, so we follow pdf.js.
        let scope = match font.type3_scope.get() {
            Some(scope) => Arc::clone(scope),
            None => Arc::clone(self.res_arc()),
        };
        self.resource_scopes.push(scope);

        self.core.ctm = ctm;
        self.core.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        self.current_font = None;
        self.type3_depth += 1;
        // Text inside the CharProc paints but is not page text (pdfium renders
        // the Type3 form outside the page object list).
        self.core.type3_char_depth += 1;
        let _ = self.run(&data);
        self.core.type3_char_depth -= 1;
        self.type3_depth -= 1;
        while self.frames.len() > saved_frame_depth {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }

        self.resource_scopes.pop();
        self.core.ctm = saved_ctm;
        self.stack = saved_stack;
        self.core.text_matrix = saved_text_matrix;
        self.line_matrix = saved_line_matrix;
        self.core.text_state = saved_text_state;
        self.current_font = saved_font;
        self.path = saved_path;
        self.path_ctm = saved_path_ctm;
        self.pending_clip = saved_pending_clip;
        self.current_point = saved_current_point;
        self.subpath_start = saved_subpath_start;
        self.fill = saved_fill;
        self.stroke = saved_stroke;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.line_width = saved_line_width;
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        true
    }

    pub(crate) fn run_form(&mut self, form: &FormData) {
        self.run_form_with_matrix(form, Matrix::IDENTITY);
    }

    pub(crate) fn run_form_with_matrix(&mut self, form: &FormData, extra: Matrix) {
        let ctm = form.matrix.then(extra).then(self.core.ctm);
        self.run_form_with_ctm(form, ctm);
    }

    pub(crate) fn run_form_with_ctm(&mut self, form: &FormData, ctm: Matrix) {
        let saved_ctm = self.core.ctm;
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_text_matrix = self.core.text_matrix;
        let saved_line_matrix = self.line_matrix;
        let saved_text_state = self.core.text_state;
        let saved_font = self.current_font.clone();
        let saved_path = std::mem::take(&mut self.path);
        let saved_path_ctm = self.path_ctm.take();
        let saved_pending_clip = self.pending_clip.take();
        let saved_current_point = self.current_point;
        let saved_subpath_start = self.subpath_start;
        let saved_fill = self.fill;
        let saved_stroke = self.stroke;
        let saved_fill_alpha = self.fill_alpha;
        let saved_stroke_alpha = self.stroke_alpha;
        let saved_line_width = self.line_width;
        let saved_line_cap = self.line_cap;
        let saved_line_join = self.line_join;
        let saved_miter_limit = self.miter_limit;
        let saved_dash = self.dash.clone();
        let saved_dash_offset = self.dash_offset;
        let saved_blend = self.blend;
        let saved_render_intent = self.render_intent;
        let saved_black_point = self.black_point;
        let saved_soft_mask = self.soft_mask.clone();
        let saved_fill_space = self.fill_space.clone();
        let saved_stroke_space = self.stroke_space.clone();
        let saved_fill_pattern = self.fill_pattern.clone();
        let saved_stroke_pattern = self.stroke_pattern.clone();
        let saved_fill_shading_pattern = self.fill_shading_pattern.clone();
        let saved_stroke_shading_pattern = self.stroke_shading_pattern.clone();
        let saved_fill_pattern_ctm = self.fill_pattern_ctm;
        let saved_stroke_pattern_ctm = self.stroke_pattern_ctm;
        let saved_frame_depth = self.frames.len();
        let saved_marked_stack = std::mem::take(&mut self.marked_stack);

        // Resources are scoped, not merged: a form with its own /Resources
        // uses that dictionary alone and one without uses the caller's
        // (ISO 32000-1 7.8.3; pdfium cpdf_form.cpp:32-40, 335-338).
        let scope = if form.own_resources {
            Arc::clone(&form.resources)
        } else if form.page_fallback {
            Arc::clone(&self.resource_scopes[0])
        } else {
            Arc::clone(self.res_arc())
        };
        for note in &scope.notes {
            if self.reported_image_notes.insert(note.clone()) {
                self.diagnostics.push(note.clone());
            }
        }
        self.resource_scopes.push(scope);

        self.core.ctm = ctm;
        // A form XObject is one page object: pdfium buffers it, multiplies its
        // alpha by the mask and composites it with the form object's blend
        // (cpdf_renderstatus.cpp:773-804), and pdf.js wraps a form's whole
        // operator list in beginGroup/endGroup (evaluator.js:567-582).
        // Lift the mask for the content and attach it to the form's frame,
        // so the marks inside are not masked one at a time.
        let object_mask = self.soft_mask.take();
        if object_mask.is_some() {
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
        }
        let content_depth = self.frames.len();
        if let Some(bbox) = form.bbox {
            let clip = transform_bbox(
                self.core.ctm,
                bbox.left as f64 / 1_000_000.0,
                bbox.bottom as f64 / 1_000_000.0,
                bbox.right as f64 / 1_000_000.0,
                bbox.top as f64 / 1_000_000.0,
            );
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
        }
        if let Some(group) = form.group.clone() {
            // A transparency group's content starts with alpha 1, blend
            // Normal and no soft mask (cpdf_contentparser.cpp:128-133 clears
            // them for a group), and the group as a whole is what the mask
            // and the blend apply to.
            // The invocation alpha (the fill constant of the graphics state
            // at `Do`) belongs to the group as a whole; the group's contents
            // start at full alpha and the blend mode does not carry in
            // (pdfium cpdf_renderstatus.cpp:690-696,794 and
            // cpdf_renderstatus.cpp:421-445; pdf.js canvas.js:3448-3468).
            // A group with no visible effect (opaque, normal, not isolated
            // or knockout) needs no buffer.
            let invocation_alpha = self.fill_alpha.clamp(0.0, 1.0);
            // The invocation alpha belongs to the group as a whole, so the
            // content must not carry it too: pdfium sets the initial fill
            // alpha of a form to 1 before rendering it
            // (cpdf_renderstatus.cpp:443-445) and applies group_alpha once
            // when the buffer is composited (:793-795).  Passing it in as
            // well squares it - /ca 0.8 became 0.64, which is what
            // tcpdf/example_062 showed.
            let saved_alphas = (self.fill_alpha, self.stroke_alpha);
            self.fill_alpha = 1.0;
            self.stroke_alpha = 1.0;
            if group.cmyk && !group.knockout && self.ink.is_some() {
                // A CMYK group nested inside another CMYK group's ink pass
                // cannot be represented by two RGB passes: decline the outer
                // passes so it is drawn once in the fallback frame (with its
                // own ink passes).
                self.ink_unsupported = true;
            }
            if group.cmyk && !group.knockout && self.ink.is_none() {
                // ISO 32000-1 11.4.7: an isolated group whose /CS is
                // DeviceCMYK blends its elements in CMYK.  Run it normally
                // first - that pass collects the text page's glyphs and is
                // the fallback - then record the two ink passes that let the
                // RGB rasteriser compute the subtractive blend.  A mark
                // without a CMYK tint makes the passes unusable.
                let normal = self.run_group_frame(&form.content, invocation_alpha, saved_blend);
                let ink_group = group.icc.clone();
                match self.record_ink_passes(
                    &form.content,
                    ink_group,
                    saved_render_intent,
                    saved_black_point,
                ) {
                    Some((cmy, k)) => self.push_op(DrawOp::CmykGroup {
                        alpha: invocation_alpha,
                        blend: saved_blend,
                        cmy,
                        k,
                        icc: group.icc.clone(),
                        // The intent and BPC in force at Do select how the
                        // two passes combine.
                        intent: saved_render_intent,
                        bpc: saved_black_point,
                    }),
                    None => self.push_frame_to_parent(normal),
                }
            } else if invocation_alpha < 0.999
                || self.blend != BlendMode::Normal
                || group.isolated
                || group.knockout
            {
                self.frames.push(Frame {
                    clip: None,
                    clip_segments: None,
                    clip_even_odd: false,
                    alpha: Some(invocation_alpha),
                    // The group as a whole composites with the blend mode in
                    // force at `Do`, which pdfium copies onto the form object
                    // (SetGraphicStates, cpdf_streamcontentparser.cpp:628;
                    // read back at cpdf_renderstatus.cpp:680 and passed to
                    // CompositeDIBitmap at :804).  The content itself never
                    // inherits it, isolated or not (ISO 32000-1 11.4.7: the
                    // group's blend mode is a property of the group, applied
                    // when its result is composited; pdfium resets the
                    // content state to Normal at cpdf_contentparser.cpp:129-133;
                    // pdf.js canvas.js:3646-3651 sets BM source-over).
                    blend: saved_blend,
                    isolated: group.isolated,
                    knockout: group.knockout,
                    gray: group.gray,
                    ops: Vec::new(),
                });
                let saved_inner = std::mem::replace(&mut self.blend, BlendMode::Normal);
                let _ = self.run(&form.content);
                self.blend = saved_inner;
                let frame = self.frames.pop().expect("pushed above");
                self.push_frame_to_parent(frame);
            } else {
                let _ = self.run(&form.content);
            }
            self.fill_alpha = saved_alphas.0;
            self.stroke_alpha = saved_alphas.1;
        } else {
            // A form without /Group inherits the caller's alpha per object
            // (ISO 32000-1 11.6.6); nothing is buffered.
            let _ = self.run(&form.content);
        }
        while self.frames.len() > content_depth {
            let frame = self.frames.pop().expect("checked above");
            self.push_frame_to_parent(frame);
        }
        if let Some(mask) = object_mask {
            let frame = self.frames.pop().expect("object frame");
            // The form object's blend applies to the masked result: pdfium
            // composites after MultiplyAlphaMask (cpdf_renderstatus.cpp:804).
            self.push_op(DrawOp::SoftMask {
                mask: Arc::clone(&mask.list),
                luminance: mask.luminosity,
                blend: saved_blend,
                transfer: mask.transfer.clone(),
                backdrop: mask.backdrop,
                ops: frame.ops,
            });
        }

        self.resource_scopes.pop();

        self.core.ctm = saved_ctm;
        self.stack = saved_stack;
        self.core.text_matrix = saved_text_matrix;
        self.line_matrix = saved_line_matrix;
        self.core.text_state = saved_text_state;
        self.current_font = saved_font;
        self.path = saved_path;
        self.path_ctm = saved_path_ctm;
        self.pending_clip = saved_pending_clip;
        self.current_point = saved_current_point;
        self.subpath_start = saved_subpath_start;
        self.fill = saved_fill;
        self.stroke = saved_stroke;
        self.fill_alpha = saved_fill_alpha;
        self.stroke_alpha = saved_stroke_alpha;
        self.line_width = saved_line_width;
        self.line_cap = saved_line_cap;
        self.line_join = saved_line_join;
        self.miter_limit = saved_miter_limit;
        self.dash = saved_dash;
        self.dash_offset = saved_dash_offset;
        self.blend = saved_blend;
        self.render_intent = saved_render_intent;
        self.black_point = saved_black_point;
        self.soft_mask = saved_soft_mask;
        self.fill_space = saved_fill_space;
        self.stroke_space = saved_stroke_space;
        self.fill_pattern = saved_fill_pattern;
        self.stroke_pattern = saved_stroke_pattern;
        self.fill_shading_pattern = saved_fill_shading_pattern;
        self.stroke_shading_pattern = saved_stroke_shading_pattern;
        self.fill_pattern_ctm = saved_fill_pattern_ctm;
        self.stroke_pattern_ctm = saved_stroke_pattern_ctm;
        self.marked_stack = saved_marked_stack;
    }

    pub(crate) fn enter_hidden(&mut self) {
        if self.hidden_depth > 0 {
            self.hidden_depth += 1;
            return;
        }
        // Only marks are suppressed.  Graphics-state operators inside the
        // span still execute, so CTM/text/colour changes survive EMC
        // (pdfium cpdf_renderstatus.cpp:270-274; pdf.js canvas.js:4371-4383).
        self.hidden_frame_depth = Some(self.frames.len());
        self.hidden_depth = 1;
    }

    pub(crate) fn leave_hidden(&mut self) {
        if self.hidden_depth == 0 {
            return;
        }
        self.hidden_depth -= 1;
        if self.hidden_depth > 0 {
            return;
        }
        if let Some(depth) = self.hidden_frame_depth.take() {
            self.frames.truncate(depth);
        }
    }

    /// Evaluates an OCMD `/VE` visibility expression: `/And`, `/Or` and
    /// `/Not` arrays over OCG references or nested expressions
    /// (pdfium `GetOCGVE`, cpdf_occontext.cpp:202-250).
    pub(crate) fn ve_visible(&self, expression: &[Object], level: usize) -> Option<bool> {
        if level > 32 {
            return None;
        }
        let operator = expression.first()?.as_name().ok()?;
        if operator == b"Not" {
            let item = expression.get(1)?;
            return self.ve_item_visible(item, level).map(|visible| !visible);
        }
        if operator != b"Or" && operator != b"And" {
            return None;
        }
        let mut value = None;
        for item in &expression[1..] {
            let Some(item_visible) = self.ve_item_visible(item, level) else {
                continue;
            };
            value = Some(match value {
                None => item_visible,
                Some(current) if operator == b"Or" => current || item_visible,
                Some(current) => current && item_visible,
            });
        }
        // An empty expression is hidden, as in pdfium.
        Some(value.unwrap_or(false))
    }

    pub(crate) fn ve_item_visible(&self, item: &Object, level: usize) -> Option<bool> {
        match item {
            Object::Reference(id) => Some(self.ocg_states.get(id).copied().unwrap_or(true)),
            Object::Dictionary(dict) => Some(
                dict.get_opt(b"Name")
                    .and_then(|object| object.as_str().ok())
                    .map(|name| !self.hidden_ocg_names.contains(name))
                    .unwrap_or(true),
            ),
            Object::Array(array) => self.ve_visible(array, level + 1),
            _ => None,
        }
    }

    pub(crate) fn optional_content_is_hidden(
        &self,
        dict: &torcular_syntax::Dictionary,
        id: Option<ObjectId>,
    ) -> bool {
        let node_type = dict
            .get_opt(b"Type")
            .and_then(|object| object.as_name().ok());
        if node_type == Some(b"OCMD") {
            if let Some(expression) = dict
                .get_opt(b"VE")
                .and_then(|object| object.as_array().ok())
            {
                return !self.ve_visible(expression, 0).unwrap_or(false);
            }
            let policy = dict
                .get_opt(b"P")
                .and_then(|object| object.as_name().ok())
                .unwrap_or(b"AnyOn");
            let states = dict
                .get_opt(b"OCGs")
                .and_then(|object| object.as_array().ok())
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|object| object.as_reference().ok())
                        .map(|member| self.ocg_states.get(&member).copied().unwrap_or(true))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if states.is_empty() {
                return false;
            }
            let any_on = states.iter().any(|on| *on);
            let all_on = states.iter().all(|on| *on);
            let visible = match policy {
                b"AllOn" => all_on,
                b"AnyOff" => states.iter().any(|on| !*on),
                b"AllOff" => states.iter().all(|on| !*on),
                _ => any_on,
            };
            return !visible;
        }
        if node_type != Some(b"OCG") {
            return false;
        }
        if let Some(id) = id {
            return !self.ocg_states.get(&id).copied().unwrap_or(true);
        }
        dict.get_opt(b"Name")
            .and_then(|object| object.as_str().ok())
            .is_some_and(|name| self.hidden_ocg_names.contains(name))
    }

    /// Display-list op budget per page: a pathological content stream
    /// (a loop of millions of one-point fills) must fail the page instead
    /// of allocating an unbounded display list (the load-fuzz OOM
    /// findings, 2026-11-11 — 1M ops x ~200B/op ≈ 200MB per page, and
    /// pages nest via Form XObjects).
    pub(crate) const MAX_DISPLAY_LIST_OPS: usize = 1_000_000;

    /// Paint one *page object*: the unit pdfium's renderer walks and pdf.js
    /// groups.  A path, a text run, an image, a shading and a tiling pattern
    /// each are one object; a form is one object too, but its content is a
    /// whole run of ops and `run_form` gives it a frame of its own.
    ///
    /// The graphics-state soft mask applies to that unit (ISO 32000-1
    /// 11.6.5.2; pdfium buffers one object, multiplies its alpha by the mask
    /// and composites it, cpdf_renderstatus.cpp:773-804; pdf.js wraps a
    /// form's operator list in beginGroup/endGroup, evaluator.js:567-582),
    /// so the wrapper goes here rather than around a span of the graphics
    /// state.
    /// Returns the shared outline for `key`, normalising `segments`
    /// (page-space micro-points) to `origin` and compact f32 page points.
    pub(crate) fn cached_glyph_outline(
        &self,
        key: GlyphOutlineKey,
    ) -> Option<GlyphOutlineCacheEntry> {
        self.glyph_outlines.get(&key).cloned()
    }

    pub(crate) fn intern_glyph_outline(
        &mut self,
        key: GlyphOutlineKey,
        segments: &[PathSegment],
        origin: Point,
    ) -> Arc<GlyphOutline> {
        if let Some(existing) = self.glyph_outlines.get(&key) {
            return Arc::clone(&existing.outline);
        }
        let mut normalized = Vec::with_capacity(segments.len());
        let point = |p: Point| ClipPoint {
            x: (p.x.wrapping_sub(origin.x)) as f32 / 1_000_000.0,
            y: (p.y.wrapping_sub(origin.y)) as f32 / 1_000_000.0,
        };
        for segment in segments {
            normalized.push(match segment {
                PathSegment::MoveTo(p) => PathSegment::MoveTo(point(*p)),
                PathSegment::LineTo(p) => PathSegment::LineTo(point(*p)),
                PathSegment::CubicTo {
                    control1,
                    control2,
                    to,
                } => PathSegment::CubicTo {
                    control1: point(*control1),
                    control2: point(*control2),
                    to: point(*to),
                },
                PathSegment::Close => PathSegment::Close,
            });
        }
        let outline = Arc::new(GlyphOutline {
            segments: normalized,
            shape: glyph_shape_hash(segments, origin),
        });
        if self.glyph_outlines.len() < 8192 {
            let bounds = path_bbox(segments);
            self.glyph_outlines.insert(
                key,
                GlyphOutlineCacheEntry {
                    outline: Arc::clone(&outline),
                    bbox: Rect {
                        left: bounds.left - origin.x,
                        bottom: bounds.bottom - origin.y,
                        right: bounds.right - origin.x,
                        top: bounds.top - origin.y,
                    },
                },
            );
        }
        outline
    }

    pub(crate) fn push_op(&mut self, op: DrawOp) {
        if self.hidden_depth > 0 || self.text_only {
            return;
        }
        // A page blending in CMYK can only be recorded as two ink passes when
        // every mark has a CMYK tint; an image, a shading or an unsupported
        // pattern makes it fall back, and then the two extra interpretations
        // are skipped.
        // A tiling cell is content, so a pattern whose cell has only CMYK
        // marks is tintable too (checked here so a cell with an image or a
        // shading still skips the two extra interpretations).
        let tintable_pattern = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::TilingPattern { pattern, .. }
                    if ink_pass_supported(&pattern.cell.ops, self.page_group_icc.as_ref())
            );
        let tintable_image = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::Image { image, .. }
                    if image_ink_supported(image, self.page_group_icc.as_ref())
            );
        let tintable_shading = self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && matches!(
                &op,
                DrawOp::Shading { shading, .. }
                    if shading.ink_supported()
                        && shading_ink_matches(shading.icc.as_ref(), self.page_group_icc.as_ref())
            );
        if self.ink.is_none()
            && self.page_group == Some(PageGroup::Cmyk)
            && !tintable_pattern
            && !tintable_image
            && !tintable_shading
            && !matches!(
                op,
                DrawOp::Path { .. }
                    | DrawOp::Glyph { .. }
                    | DrawOp::GlyphPath { .. }
                    | DrawOp::Clip { .. }
                    | DrawOp::Group { .. }
            )
        {
            self.page_ink_possible = false;
        }
        let op = match &self.soft_mask {
            Some(mask) => DrawOp::SoftMask {
                mask: Arc::clone(&mask.list),
                luminance: mask.luminosity,
                // A mark keeps its own blend inside the masked buffer and the
                // buffer composites normally; only a form object carries the
                // blend in force at `Do` onto the composite (see run_form).
                blend: BlendMode::Normal,
                transfer: mask.transfer.clone(),
                backdrop: mask.backdrop,
                ops: vec![op],
            },
            None => op,
        };
        if let Some(frame) = self.frames.last_mut() {
            if frame.ops.len() >= Self::MAX_DISPLAY_LIST_OPS {
                return;
            }
            if frame.ops.is_empty() {
                // Vec's first push allocates four elements (672 bytes for a
                // DrawOp); a clip frame around a single mark is the common
                // case on figure-heavy pages, so start with exact capacity.
                frame.ops.reserve_exact(1);
            }
            frame.ops.push(op);
        }
    }

    /// Runs a group's content into a frame carrying its compositing state.
    pub(crate) fn run_group_frame(
        &mut self,
        content: &[u8],
        alpha: f32,
        blend: BlendMode,
    ) -> Frame {
        self.frames.push(Frame {
            clip: None,
            clip_segments: None,
            clip_even_odd: false,
            alpha: Some(alpha),
            blend,
            isolated: true,
            knockout: false,
            gray: false,
            ops: Vec::new(),
        });
        let saved_inner = std::mem::replace(&mut self.blend, BlendMode::Normal);
        let _ = self.run(content);
        self.blend = saved_inner;
        self.frames.pop().expect("pushed above")
    }

    /// Records the two ink passes of an isolated DeviceCMYK group.
    ///
    /// Each pass re-runs the content with its colours replaced by that
    /// pass's tints; the glyphs are not collected a second time (the normal
    /// frame already took them).  `None` when a mark has no CMYK tint.
    /// Maps a mark's CMYK components into the group's blend space.  A mark is
    /// converted to the group's colour space before it is composited (ISO
    /// 32000-1 11.6.6 Table 147); a DeviceCMYK mark is already in that space
    /// (11.7.2), and so is one whose profile matches the group's.  A profile
    /// without a B2A table cannot be a group space, so the group falls back.
    pub(crate) fn ink_components(
        &self,
        space: &PdfColorSpace,
        components: &[f32],
    ) -> Option<Vec<f32>> {
        let Some(IccProfile::Cmyk(dest)) = self.ink_group.as_deref() else {
            return Some(components.to_vec());
        };
        let PdfColorSpace::Cmyk { icc: Some(source) } = space else {
            return Some(components.to_vec());
        };
        let IccProfile::Cmyk(source) = source.as_ref() else {
            return Some(components.to_vec());
        };
        if source == dest || components.len() < 4 {
            return Some(components.to_vec());
        }
        let mut cmyk = [0u8; 4];
        for (channel, slot) in cmyk.iter_mut().enumerate() {
            *slot = to_byte(components[channel]);
        }
        let mapped = torcular_display::cmyk_icc::CmykIccTransform::link_with_policy(
            source,
            dest,
            cmyk,
            self.render_intent,
            Bpc::from(self.black_point),
        )?;
        Some(
            mapped
                .iter()
                .map(|value| f32::from(*value) / 255.0)
                .collect(),
        )
    }

    pub(crate) fn record_ink_passes(
        &mut self,
        content: &[u8],
        group: Option<Arc<IccProfile>>,
        intent: u8,
        bpc: Option<bool>,
    ) -> Option<(Vec<DrawOp>, Vec<DrawOp>)> {
        let saved_ink = self.ink;
        let saved_unsupported = self.ink_unsupported;
        let saved_group = self.ink_group.take();
        let saved_intent = self.render_intent;
        let saved_black_point = self.black_point;
        self.ink_group = group.clone();
        let mut passes = Vec::with_capacity(2);
        for pass in [InkPass::Cmy, InkPass::K] {
            let saved_glyphs = self.core.page.glyphs.len();
            self.ink = Some(pass);
            self.ink_unsupported = false;
            // Each pass re-interprets the content from the state it starts
            // in, so the caller-supplied intent and BPC (0/false for a page,
            // the Do-time values for a form) are the starting point.
            self.render_intent = intent;
            self.black_point = bpc;
            let frame = self.run_group_frame(content, 1.0, BlendMode::Normal);
            self.core.page.glyphs.truncate(saved_glyphs);
            let unsupported =
                self.ink_unsupported || !ink_pass_supported(&frame.ops, group.as_ref());
            self.ink = saved_ink;
            self.ink_unsupported = saved_unsupported;
            if unsupported {
                self.ink_group = saved_group.clone();
                self.render_intent = saved_intent;
                self.black_point = saved_black_point;
                return None;
            }
            passes.push(frame.ops);
        }
        self.ink_group = saved_group;
        self.render_intent = saved_intent;
        self.black_point = saved_black_point;
        let k = passes.pop()?;
        let cmy = passes.pop()?;
        Some((cmy, k))
    }

    pub(crate) fn push_frame_to_parent(&mut self, frame: Frame) {
        if self.hidden_depth > 0 {
            return;
        }
        let mut ops = frame.ops;
        ops.shrink_to_fit();
        let op = if let Some(alpha) = frame.alpha {
            DrawOp::Group {
                alpha,
                blend: frame.blend,
                isolated: frame.isolated,
                knockout: frame.knockout,
                gray: frame.gray,
                ops,
            }
        } else if let Some(clip) = frame.clip {
            let segments = simplify_clip_segments(
                frame.clip_segments.unwrap_or_default(),
                clip,
                frame.clip_even_odd,
            );
            // A rectangular clip around a single clip child whose whole path
            // is inside the rectangle adds nothing: the inner clip already
            // restricts every mark to its bbox.  Figure-heavy pages wrap each
            // cell image in `re W n` around the silhouette clip.
            if segments.is_empty() && ops.len() == 1 {
                if let DrawOp::Clip {
                    bbox: inner,
                    stroke: None,
                    ..
                } = &ops[0]
                {
                    if clip.left <= inner.left
                        && clip.bottom <= inner.bottom
                        && clip.right >= inner.right
                        && clip.top >= inner.top
                    {
                        let op = ops.pop().expect("checked one op");
                        self.push_op(op);
                        return;
                    }
                }
            }
            DrawOp::Clip {
                bbox: clip,
                segments: segments.into(),
                even_odd: frame.clip_even_odd,
                stroke: None,
                ops,
            }
        } else {
            if let Some(parent) = self.frames.last_mut() {
                parent.ops.extend(ops);
            }
            return;
        };
        self.push_op(op);
    }

    pub fn finish(self) -> LayoutPage {
        self.finish_page().0
    }
}
