//! Construction, configuration setters and diagnostics of the interpreter.

use super::*;

impl Interpreter {
    /// Builds an interpreter for one page.  Font resources are resolved once,
    /// before the content stream runs, and stored as owned metrics.
    pub fn for_page(doc: &Document, page_id: ObjectId, page_index: u32, page_box: PageBox) -> Self {
        Self::for_page_with_search(
            doc,
            page_id,
            page_index,
            page_box,
            &crate::substitute::FontSearch::default(),
        )
    }

    /// Builds an interpreter with an explicit substitute-font search
    /// configuration.
    pub fn for_page_with_search(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
    ) -> Self {
        Self::for_page_with_search_and_fonts(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            &mut FontCache::new(),
        )
    }

    /// [`Interpreter::for_page_with_search`] with a cache shared across
    /// pages of one document.
    pub fn for_page_with_search_and_fonts(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_with_search_and_caches(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            fonts,
            &mut ImageCache::new(),
        )
    }

    /// [`Interpreter::for_page_with_search_and_fonts`] with a bounded
    /// cross-page image cache shared by the pages of one document.
    pub fn for_page_with_search_and_caches(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
        images: &mut ImageCache,
    ) -> Self {
        Self::for_page_in_mode(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            false,
            fonts,
            images,
        )
    }

    /// Builds a layout-only interpreter for text extraction.
    ///
    /// Text and layout commands need glyph origins and metrics, not pixels:
    /// this mode skips image decoding, shadings, patterns and the display
    /// list, while still executing Form XObjects so their text is included.
    /// It produces the same [`LayoutPage`] as [`Interpreter::for_page`].
    pub fn for_text(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
    ) -> Self {
        Self::for_text_with_search(
            doc,
            page_id,
            page_index,
            page_box,
            &crate::substitute::FontSearch::default(),
        )
    }

    /// [`Interpreter::for_text`] with an explicit substitute-font search
    /// configuration.
    pub fn for_text_with_search(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
    ) -> Self {
        Self::for_text_with_search_and_fonts(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            &mut FontCache::new(),
        )
    }

    /// [`Interpreter::for_text_with_search`] with a cache shared across
    /// pages of one document.
    pub fn for_text_with_search_and_fonts(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode(
            doc,
            page_id,
            page_index,
            page_box,
            search,
            true,
            fonts,
            &mut ImageCache::new(),
        )
    }

    /// [`Interpreter::for_text_with_search_and_fonts`] that reuses a
    /// previously finished page's buffers.  The page must be reset by the
    /// caller for the new page index and box.
    pub fn for_text_with_search_and_fonts_on_page(
        doc: &Document,
        page_id: ObjectId,
        page: LayoutPage,
        search: &crate::substitute::FontSearch,
        fonts: &mut FontCache,
    ) -> Self {
        Self::for_page_in_mode_with_page(
            doc,
            page_id,
            page,
            search,
            true,
            fonts,
            &mut ImageCache::new(),
        )
    }

    pub(crate) fn for_page_in_mode(
        doc: &Document,
        page_id: ObjectId,
        page_index: u32,
        page_box: PageBox,
        search: &crate::substitute::FontSearch,
        text_only: bool,
        font_cache: &mut FontCache,
        image_cache: &mut ImageCache,
    ) -> Self {
        Self::for_page_in_mode_with_page(
            doc,
            page_id,
            LayoutPage::new(page_index, page_box),
            search,
            text_only,
            font_cache,
            image_cache,
        )
    }

    pub(crate) fn for_page_in_mode_with_page(
        doc: &Document,
        page_id: ObjectId,
        page: LayoutPage,
        search: &crate::substitute::FontSearch,
        text_only: bool,
        font_cache: &mut FontCache,
        image_cache: &mut ImageCache,
    ) -> Self {
        let resources =
            page_resource_maps(doc, page_id, search, text_only, font_cache, image_cache);
        // Image-parse limits the page scope recorded while its XObjects were
        // decoded; form scopes add theirs when they are first entered.
        let image_notes = resources.notes.clone();
        let reported_image_notes = image_notes.iter().cloned().collect();
        let (ocg_states, hidden_ocg_names) = ocg_visibility(doc);

        Self {
            core: ContentInterpreter::new(page),
            line_matrix: Matrix::IDENTITY,
            text_only,
            flag_duplicates: true,
            build_line_text: true,
            ft_text: cfg!(feature = "freetype-text")
                && std::env::var("TORCULAR_FT_TEXT")
                    .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                    .unwrap_or(true),
            showed_since_eol: false,
            resource_scopes: vec![Arc::new(resources)],
            inline_spaces: VecDeque::new(),
            fill_pattern: None,
            stroke_pattern: None,
            fill_shading_pattern: None,
            stroke_shading_pattern: None,
            fill_pattern_ctm: Matrix::IDENTITY,
            stroke_pattern_ctm: Matrix::IDENTITY,
            fill_space: PdfColorSpace::Gray { icc: None },
            stroke_space: PdfColorSpace::Gray { icc: None },
            current_font: None,
            stack: Vec::new(),
            diagnostics: image_notes,
            reported_image_notes,
            ocg_states,
            hidden_ocg_names,
            property_ids: collect_property_ids(doc, page_id),
            stream_ctm: Matrix::IDENTITY,
            hidden_depth: 0,
            hidden_frame_depth: None,
            form_depth: 0,
            type3_depth: 0,
            active_forms: Vec::new(),
            marked_stack: Vec::new(),
            frames: vec![Frame {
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
            mcid_stack: Vec::new(),
            marked_epoch: 0,
            blend: BlendMode::Normal,
            render_intent: 0,
            black_point: None,
            ink: None,
            ink_group: None,
            ink_unsupported: false,
            page_group: None,
            output_intent: None,
            page_group_icc: None,
            page_ink: None,
            page_ink_possible: false,
            page_content_ops: 0,
            soft_mask: None,
            pending_clip: None,
            glyph_outlines: FxHashMap::default(),
            pending_tj: None,
            text_clip: Vec::new(),
            annotation_visibility: AnnotationVisibility::Screen,
            path: Vec::new(),
            path_ctm: None,
            current_point: None,
            subpath_start: None,
            fill: [0.0, 0.0, 0.0, 1.0],
            stroke: [0.0, 0.0, 0.0, 1.0],
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            line_width: 1.0,
            line_cap: StrokeCap::Butt,
            line_join: StrokeJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
        }
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Skip the paint-duplicate marking pass when the caller does not read
    /// `paint_duplicate` (plain text, search and translate).
    pub fn set_duplicate_flags(&mut self, enabled: bool) {
        self.flag_duplicates = enabled;
    }

    /// Skip the joined `Line::text` when callers read runs directly.
    pub fn set_line_text(&mut self, enabled: bool) {
        self.build_line_text = enabled;
    }

    /// Skip the loose glyph box and render-mode side table when the caller
    /// does not serialize or translate per-glyph paint data.
    pub fn set_paint_glyphs(&mut self, enabled: bool) {
        self.core.set_paint_glyphs(enabled);
    }

    /// Number of glyphs recorded so far.  The CLI uses this to fall back to
    /// the page content stream when a dynamic XFA template lays out no text
    /// (for example a script-only form).
    pub fn glyph_count(&self) -> usize {
        self.core.page.glyphs.len()
    }

    /// Selects which /F bits suppress annotation painting; see
    /// AnnotationVisibility.  Defaults to the specification's screen rule.
    pub fn set_annotation_visibility(&mut self, visibility: AnnotationVisibility) {
        self.annotation_visibility = visibility;
    }

    /// The resolver for the stream being decoded, or `None` in text-only mode
    /// where images are never decoded.
    pub(crate) fn inline_color_space_resolver(&self) -> Option<InlineColorSpaceResolver> {
        (!self.text_only).then(|| InlineColorSpaceResolver {
            resource_scopes: self.resource_scopes.clone(),
            defaults: self.scoped_default_color_spaces(),
            spaces: std::cell::RefCell::new(Vec::new()),
        })
    }

}
