//! Outline and ink geometry: bboxes, bands, faces and outline emission.

use super::*;

impl Font {
    /// Outline-derived bbox at 1 em, cached per code.  This is the fallback
    /// when a font program has no direct glyph metric (Type1, Type3, or a
    /// substitute face that lacks the character).
    pub(crate) fn outline_bbox(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        if let Ok(cache) = self.outline_bbox_cache.lock() {
            if let Some(cached) = cache.get(&code) {
                return *cached;
            }
        }
        let mut pen = BoundsPen::default();
        let result = self.outline_to(code, code_len, 1.0, &mut pen);
        let bbox = result.then(|| pen.bbox()).flatten();
        if let Ok(mut cache) = self.outline_bbox_cache.lock() {
            cache.insert(code, bbox);
        }
        bbox
    }

    /// pdfium's Type3 `GetCharBBox`: a valid `d1` bbox wins over the painted
    /// path and is transformed by the font matrix (`CPDF_Type3Char::Transform`).
    pub(crate) fn type3_box(&self, code: u32) -> Option<[f64; 4]> {
        let name = self.type3_encoding.get(code as usize)?;
        let data = self.type3_charprocs.get(name)?;
        let [left, bottom, right, top] = type3_charproc_bbox(data)?;
        let fm = self.font_matrix;
        let corners = [(left, bottom), (right, bottom), (left, top), (right, top)];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in corners {
            // pdfium scales the bbox to glyph units (x1000) before applying
            // the font matrix, so the translation is in glyph units too.
            let tx = fm[0] * (x * 1000.0) + fm[2] * (y * 1000.0) + fm[4];
            let ty = fm[1] * (x * 1000.0) + fm[3] * (y * 1000.0) + fm[5];
            min_x = min_x.min(tx / 1000.0);
            max_x = max_x.max(tx / 1000.0);
            min_y = min_y.min(ty / 1000.0);
            max_y = max_y.max(ty / 1000.0);
        }
        Some([min_x, min_y, max_x, max_y])
    }

    /// Glyph ink box for one code, in em units, cached per code.  This is
    /// pdfium's `GetCharBBox` value: the font program's glyph bounds, a
    /// bare-CFF substitute's charstring bounds, or the outline fallback when
    /// the face has no direct metric.
    pub(crate) fn glyph_box(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        let key = (code, code_len);
        if let Ok(cache) = self.glyph_box_cache.lock() {
            if let Some(cached) = cache.get(&key) {
                return *cached;
            }
        }
        let bbox = self.glyph_box_uncached(code, code_len);
        if let Ok(mut cache) = self.glyph_box_cache.lock() {
            cache.insert(key, bbox);
        }
        bbox
    }

    /// Vertical band for one code, in em units.
    pub(crate) fn glyph_band(&self, code: u32, code_len: u8) -> Option<[f64; 2]> {
        self.glyph_box(code, code_len)
            .map(|bbox| [bbox[1], bbox[3]])
    }

    pub(crate) fn glyph_box_uncached(&self, code: u32, code_len: u8) -> Option<[f64; 4]> {
        if self.type3 {
            if let Some(bbox) = self.type3_box(code) {
                return Some(bbox);
            }
            if let Some(bbox) = self.type3_bbox(code, 1.0) {
                return Some(bbox);
            }
        }
        let font = if let Some(data) = &self.font_data {
            FontRef::new(data).ok()
        } else {
            self.substitute.as_ref().and_then(|sub| sub.font_ref())
        };
        let bbox = if let Some(font) = font.as_ref() {
            let Some(gid) = self.glyph_id(font, code, code_len) else {
                return None;
            };
            let upem = f64::from(
                font.metrics(Size::unscaled(), LocationRef::default())
                    .units_per_em
                    .max(1),
            );
            font.glyph_metrics(Size::unscaled(), LocationRef::default())
                .bounds(GlyphId::new(gid))
                .map(|bbox| {
                    [
                        f64::from(bbox.x_min) / upem,
                        f64::from(bbox.y_min) / upem,
                        f64::from(bbox.x_max) / upem,
                        f64::from(bbox.y_max) / upem,
                    ]
                })
        } else {
            self.substitute.as_ref().and_then(|sub| {
                let text = self.decode(code, code_len);
                let ch = text.chars().next()?;
                sub.glyph_bbox(ch)
            })
        };
        bbox.or_else(|| {
            let text = self.decode(code, code_len);
            let ch = text.chars().next()?;
            fallback_glyph_bbox(ch)
        })
        .or_else(|| {
            self.outline_bbox(code, code_len)
                .or_else(|| self.outline_bbox(0, code_len))
        })
    }

    /// Ink-box union for a shown string, in em units, cached per string.
    ///
    /// This is pdfium's `CPDF_TextObject::CalcPositionDataInternal` value:
    /// the union of the per-character `GetCharBBox` values for the codes in
    /// `bytes`.  `/FontBBox` is only the fallback when no program is
    /// available.
    pub fn show_ink_box(&self, bytes: &[u8]) -> Option<[f64; 4]> {
        if let Ok(cache) = self.show_ink_cache.lock() {
            if let Some(cached) = cache.get(bytes) {
                return *cached;
            }
        }
        let mut bbox: Option<[f64; 4]> = None;
        let mut take = |code: u32, code_len: u8| {
            let Some([x_min, y_min, x_max, y_max]) = self.glyph_box(code, code_len) else {
                return;
            };
            bbox = Some(bbox.map_or([x_min, y_min, x_max, y_max], |bbox| {
                [
                    bbox[0].min(x_min),
                    bbox[1].min(y_min),
                    bbox[2].max(x_max),
                    bbox[3].max(y_max),
                ]
            }));
        };
        if self.embedded_cmap.is_none() && !self.shift_jis && !self.gbk {
            let code_len = usize::from(self.code_len.max(1));
            for chunk in bytes.chunks(code_len) {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                take(code, code_len as u8);
            }
        } else {
            for chunk in self.code_chunks(bytes) {
                let code = chunk
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
                take(code, chunk.len() as u8);
            }
        }
        if let Ok(mut cache) = self.show_ink_cache.lock() {
            if cache.len() < 4096 {
                cache.insert(bytes.to_vec(), bbox);
            }
        }
        bbox
    }

    /// Vertical band for a shown string, in em units.
    ///
    /// `/FontBBox` is the fallback when no code has a program metric.
    pub fn show_band(&self, bytes: &[u8]) -> (f64, f64) {
        match self.show_ink_box(bytes) {
            Some([_, y_min, _, y_max]) => (y_max, y_min),
            None => (self.bbox[3], self.bbox[1]),
        }
    }


    /// Face bytes, glyph id and hinting flag for the FreeType bitmap
    /// rasteriser.  Substitutes return their bundled/system face; embedded
    /// CFF faces without an sfnt wrapper return None.
    pub fn render_face(
        &self,
        code: u32,
        code_len: u8,
    ) -> Option<(Arc<Vec<u8>>, u32, u32, bool)> {
        if self.type3 {
            return None;
        }
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                let gid = self.glyph_id(&font, code, code_len)?;
                let hinted = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
                return Some((Arc::clone(data), 0, gid, hinted));
            }
            // A bare CFF (/Type1C) is not an sfnt, so skrifa cannot open it.
            // FreeType can, and pdfium rasterises such a face through it with
            // FT_LOAD_NO_HINTING (cfx_face.cpp), addressing the glyph through
            // the CFF charset - the same index the outline path uses.
            #[cfg(not(target_arch = "wasm32"))]
            {
                // A CID-keyed CFF is not addressable by FreeType's glyph
                // index here: FT_Load_Glyph answers kInvalid_GlyphIndex
                // (0x06) for every glyph of the face, so no bitmap comes
                // back and the text would vanish.  The outline path resolves
                // the CID through the CFF charset and the per-FD local subrs
                // instead, so those glyphs are drawn as outlines.
                if self.composite && self.parsed_cff.as_ref().is_some_and(|cff| cff.is_cid) {
                    return None;
                }
                let gid = self.cff_glyph_index(code, code_len)?;
                return Some((Arc::clone(data), 0, gid, false));
            }
        }
        // A bare Type 1 program (/FontFile) has no sfnt tables, so skrifa
        // cannot open it and the glyph used to fall back to an outline.  pdfium
        // rasterises it with FreeType and addresses the glyph by the name the
        // encoding produced (cpdf_type1font.cpp, FT_Get_Name_Index), with
        // FT_LOAD_NO_HINTING for a Type 1 face (cfx_face.cpp).  Handing it to
        // the same bitmap path is what makes the text gamma apply; without it
        // every Type 1 stem came out about 1.5% lighter than the reference.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(data) = &self.type1_data {
            // Without /Encoding /Differences the code has no name from the
            // PDF side; pdfium then falls back to the program's built-in
            // encoding (cpdf_type1font.cpp), which is what the outline path
            // already uses.
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| {
                    self.parsed_type1
                        .as_ref()
                        .and_then(|font| font.encoding.get(code as usize))
                        .filter(|name| !name.is_empty())
                        .cloned()
                })?;
            let gid = torcular_freetype::glyph_index_by_name(data, 0, &name)?;
            return Some((Arc::clone(data), 0, gid, false));
        }
        let substitute = self.substitute.as_ref()?;
        let index = substitute.face_index();
        #[cfg(not(target_arch = "wasm32"))]
        if substitute.type1_program().is_some() {
            // A Type 1 substitute (the generic Chrome Sans/Serif faces) has no
            // charmap: pdfium addresses its glyphs by the name the font
            // encoding produced (FT_Get_Name_Index), and the face is a Type 1
            // program, so FreeType never hints it.
            let name = self
                .simple_glyph_names
                .get(code as usize)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| substitute.type1_encoding_name(code))?;
            let gid = torcular_freetype::glyph_index_by_name(
                substitute.raw_data(),
                index,
                &name,
            )?;
            return Some((substitute.face_data(), index, gid, false));
        }
        if let Some(font) = substitute.font_ref() {
            let ch = self.decode_char(code, code_len)?;
            let gid = font.charmap().map(ch)?;
            let gid = gid.to_u32();
            if gid == 0 {
                return None;
            }
            let hinted = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
            Some((substitute.face_data(), index, gid, hinted))
        } else {
            let ch = self.decode_char(code, code_len);
            let gid = substitute.cff_gid(ch, code)?;
            Some((substitute.face_data(), index, u32::from(gid), false))
        }
    }
    /// Draws one glyph outline into `pen`, scaled to `size` points, with the
    /// baseline origin at (0, 0).  Returns false when the font is not
    /// embedded, has no outline table, or the code has no glyph.
    pub fn outline_to(
        &self,
        code: u32,
        code_len: u8,
        size: f64,
        pen: &mut impl OutlinePen,
    ) -> bool {
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                if let Some(gid) = self.glyph_id(&font, code, code_len) {
                    // pdfium parity (`cfx_face.cpp`): TrueType faces load
                    // hinted through FreeType's interpreter, CFF/Type1 faces
                    // load with FT_LOAD_NO_HINTING.  skrifa's embedded
                    // interpreter is wired but OFF by default: it diverges
                    // from pdfium's FreeType build (two corpus fixtures flip
                    // to fail), so the unhinted outlines stay the default and
                    // TORCULAR_HINTING=1 opts in for comparison runs.
                    let is_tt = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
                    // The FreeType bridge behind `freetype-hinting` mirrors
                    // pdfium's glyph pipeline exactly (64px face, the size
                    // riding the transform, TT bytecode hinting).
                    #[cfg(feature = "freetype-hinting")]
                    if is_tt
                        && freetype_hinting_enabled()
                        && (torcular_freetype::face_is_tricky(data, 0)
                            || all_outline_hinting_enabled())
                    {
                        if std::env::var_os("TORCULAR_FT_DEBUG").is_some() {
                            std::eprintln!("ft: gid={gid} size={size} len={}", data.len());
                        }
                        let events = torcular_freetype::glyph_outline_events(data, gid, size, true);
                        if let Some(events) = events {
                            for event in events {
                                match event {
                                    torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                        pen.move_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                        pen.line_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                        pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::CubicTo(
                                        c1x,
                                        c1y,
                                        c2x,
                                        c2y,
                                        x,
                                        y,
                                    ) => pen.curve_to(
                                        c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                        y as f32,
                                    ),
                                }
                            }
                            pen.close();
                            return true;
                        }
                    }
                    if is_tt && hinting_enabled() {
                        if let Ok(instance) = HintingInstance::new(
                            &font.outline_glyphs(),
                            Size::new(size as f32),
                            LocationRef::default(),
                            HintingOptions::default(),
                        ) {
                            if let Some(glyph) =
                                font.outline_glyphs().get(skrifa::GlyphId::new(gid))
                            {
                                let settings = DrawSettings::hinted(&instance, false);
                                if glyph.draw(settings, pen).is_ok() {
                                    return true;
                                }
                            }
                        }
                    }
                    // Unhinted path (the default; also the fallback for CFF
                    // faces and hinting failures).
                    if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                        let settings =
                            DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                        if glyph.draw(settings, pen).is_ok() {
                            return true;
                        }
                    }
                }
            }
        }
        if let Some(cff) = self.parsed_cff.clone() {
            let bare = self
                .font_data
                .as_deref()
                .is_some_and(|data| FontRef::new(data).is_err());
            if bare && self.composite && cff.is_cid {
                let cid = self.cid(code);
                if let Some(gid) = cff.cid_to_gid.get(cid as usize).copied() {
                    if self.cff_outline_to(&cff, u32::from(gid), size, pen) {
                        return true;
                    }
                }
            }
        }
        if let Some(substitute) = &self.substitute {
            // The substitute faces (Foxit CFF) are the same files pdfium
            // bundles, so the outline source matches; run it through the
            // FreeType bridge for pdfium's 64px-face + 16.16-transform
            // coordinate pipeline (CFF substitutes load unhinted, like
            // pdfium's non-TT faces).
            #[cfg(feature = "freetype-hinting")]
            if all_outline_hinting_enabled() {
                let gid = match FontRef::from_index(substitute.raw_data(), substitute.face_index())
                {
                    Ok(font) => self
                        .glyph_id(&font, code, code_len)
                        .map(|gid| u32::from(gid)),
                    Err(_) => substitute
                        .cff_gid(self.decode_char(code, code_len), code)
                        .map(|gid| u32::from(gid)),
                };
                if let Some(gid) = gid {
                    let events = torcular_freetype::glyph_outline_events(
                        substitute.raw_data(),
                        gid,
                        size,
                        false,
                    );
                    if let Some(events) = events {
                        for event in events {
                            match event {
                                torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                    pen.move_to(x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                    pen.line_to(x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                    pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                }
                                torcular_freetype::OutlineEvent::CubicTo(
                                    c1x,
                                    c1y,
                                    c2x,
                                    c2y,
                                    x,
                                    y,
                                ) => pen.curve_to(
                                    c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                    y as f32,
                                ),
                            }
                        }
                        pen.close();
                        return true;
                    }
                }
            }
            // A Type 1 substitute (the generic Chrome Sans/Serif faces) has
            // multiple-master charstrings our own interpreter cannot blend, so
            // its outline comes from FreeType, addressed by glyph name.
            #[cfg(not(target_arch = "wasm32"))]
            if substitute.type1_program().is_some() {
                let name = self
                    .simple_glyph_names
                    .get(code as usize)
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .or_else(|| substitute.type1_encoding_name(code));
                if let Some(name) = name {
                    if let Some(gid) = torcular_freetype::glyph_index_by_name(
                        substitute.raw_data(),
                        substitute.face_index(),
                        &name,
                    ) {
                        if let Some(events) = torcular_freetype::glyph_outline_events(
                            substitute.raw_data(),
                            gid,
                            size,
                            false,
                        ) {
                            for event in events {
                                match event {
                                    torcular_freetype::OutlineEvent::MoveTo(x, y) => {
                                        pen.move_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::LineTo(x, y) => {
                                        pen.line_to(x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::QuadTo(cx, cy, x, y) => {
                                        pen.quad_to(cx as f32, cy as f32, x as f32, y as f32)
                                    }
                                    torcular_freetype::OutlineEvent::CubicTo(
                                        c1x,
                                        c1y,
                                        c2x,
                                        c2y,
                                        x,
                                        y,
                                    ) => pen.curve_to(
                                        c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32,
                                        y as f32,
                                    ),
                                }
                            }
                            pen.close();
                            return true;
                        }
                    }
                }
            }
            if let Some(font) = substitute.font_ref() {
                if let Some(gid) = self.glyph_id(&font, code, code_len) {
                    if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                        let settings =
                            DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                        let font_width = font
                            .glyph_metrics(Size::new(1000.0), LocationRef::default())
                            .advance_width(skrifa::GlyphId::new(gid))
                            .map(f64::from);
                        if let Some((dx, scale_x)) = self.spacing_adjust(code, font_width, size) {
                            let mut spacing = SpacingPen {
                                inner: &mut *pen,
                                dx: dx as f32,
                                scale_x: scale_x as f32,
                            };
                            if glyph.draw(settings, &mut spacing).is_ok() {
                                return true;
                            }
                        } else if glyph.draw(settings, pen).is_ok() {
                            return true;
                        }
                    }
                }
            }
            if let Some(font) = substitute.cff_font() {
                let ch = self.decode_char(code, code_len);
                if let Some(gid) = substitute.cff_gid(ch, code) {
                    let font_width = substitute.cff_gid_width(gid);
                    if let Some((dx, scale_x)) = self.spacing_adjust(code, font_width, size) {
                        let mut spacing = SpacingPen {
                            inner: &mut *pen,
                            dx: dx as f32,
                            scale_x: scale_x as f32,
                        };
                        if self.cff_outline_to(font, u32::from(gid), size, &mut spacing) {
                            return true;
                        }
                    } else if self.cff_outline_to(font, u32::from(gid), size, pen) {
                        return true;
                    }
                }
            }
        }
        if self.stet_outline_to(code, size, pen) {
            return true;
        }
        if self.type3_outline_to(code, size, pen) {
            return true;
        }
        // ISO 32000-1 9.6.6: a *simple* font paints its .notdef glyph for a
        // character code it has no glyph for, so a missing character shows the
        // face's box instead of nothing.  A composite (CID) font has no such
        // rule, and pdfium paints nothing there, which is what the caller sees
        // when this returns false.  TORCULAR_NOTDEF=1 asks for the mark in the
        // composite case too.
        if notdef_gate(self.composite, notdef_for_composite_enabled()) {
            return self.notdef_outline_to(size, pen);
        }
        false
    }

    /// The face's own .notdef outline (glyph 0), the mark 9.6.6 prescribes
    /// for a simple font with no glyph for a code.
    pub(crate) fn notdef_outline_to(&self, size: f64, pen: &mut impl OutlinePen) -> bool {
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                let settings =
                    DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(0)) {
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        if let Some(substitute) = &self.substitute {
            if let Some(font) = substitute.font_ref() {
                let settings =
                    DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(0)) {
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn parse_legacy_program(&mut self) {
        if let Some(data) = &self.type1_data {
            if let Ok(font) = stet_fonts::type1_parser::parse_type1(data) {
                self.parsed_type1 = Some(Arc::new(font));
            }
        }
        if let Some(data) = &self.font_data {
            // A bare CFF program parses directly; an sfnt-wrapped CFF needs
            // its `CFF ` table extracted first so CID-keyed faces can map
            // CIDs through the charset (pdfium cpdf_cidfont.cpp:806-815).
            let parsed = stet_fonts::cff_parser::parse_cff(data)
                .ok()
                .and_then(|mut fonts| (!fonts.is_empty()).then(|| fonts.remove(0)))
                .or_else(|| {
                    let font = FontRef::new(data).ok()?;
                    let cff = font.data_for_tag(skrifa::Tag::new(b"CFF "))?;
                    let mut fonts = stet_fonts::cff_parser::parse_cff(cff.as_bytes()).ok()?;
                    (!fonts.is_empty()).then(|| fonts.remove(0))
                });
            if let Some(font) = parsed {
                self.parsed_cff = Some(Arc::new(font));
            }
        }
    }

}
