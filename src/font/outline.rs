//! Outline and ink geometry: bboxes, bands, faces and outline emission.

use super::*;
use std::collections::VecDeque;
use std::hash::Hasher;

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
    pub fn render_face(&self, code: u32, code_len: u8) -> Option<(Arc<Vec<u8>>, u32, u32, bool)> {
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
                if self.composite && self.cff_program().is_some_and(|cff| cff.is_cid) {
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
                    self.type1_program()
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
            let gid = torcular_freetype::glyph_index_by_name(substitute.raw_data(), index, &name)?;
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

    /// Draws a face glyph id, bypassing PDF code lookup.  Used for shaped
    /// glyphs (complex-script substitutions and vertical `vert`/`vrt2`).
    pub(crate) fn outline_gid_to(&self, gid: u32, size: f64, pen: &mut impl OutlinePen) -> bool {
        if let Some(data) = &self.font_data {
            if let Ok(font) = FontRef::new(data) {
                if self.draw_embedded_gid(&font, data, gid, size, pen) {
                    return true;
                }
            }
        }
        if let Some(substitute) = &self.substitute {
            if let Some(font) = substitute.font_ref() {
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                    let settings =
                        DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn draw_embedded_gid(
        &self,
        font: &FontRef<'_>,
        data: &[u8],
        gid: u32,
        size: f64,
        pen: &mut impl OutlinePen,
    ) -> bool {
        let is_tt = font.outline_glyphs().format() == Some(OutlineGlyphFormat::Glyf);
        #[cfg(feature = "freetype-hinting")]
        if is_tt
            && freetype_hinting_enabled()
            && (torcular_freetype::face_is_tricky(data, 0) || all_outline_hinting_enabled())
        {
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
                        torcular_freetype::OutlineEvent::CubicTo(c1x, c1y, c2x, c2y, x, y) => pen
                            .curve_to(
                                c1x as f32, c1y as f32, c2x as f32, c2y as f32, x as f32, y as f32,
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
                if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
                    let settings = DrawSettings::hinted(&instance, false);
                    if glyph.draw(settings, pen).is_ok() {
                        return true;
                    }
                }
            }
        }
        if let Some(glyph) = font.outline_glyphs().get(skrifa::GlyphId::new(gid)) {
            let settings = DrawSettings::unhinted(Size::new(size as f32), LocationRef::default());
            if glyph.draw(settings, pen).is_ok() {
                return true;
            }
        }
        false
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
        if let Some(cff) = self.cff_program() {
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

    pub(crate) fn type1_program(&self) -> Option<&Type1Font> {
        if let Some(font) = &self.parsed_type1 {
            return Some(font.as_ref());
        }
        self.lazy_type1
            .get_or_init(|| {
                self.type1_data
                    .as_deref()
                    .map(Vec::as_slice)
                    .and_then(parse_type1_cached)
            })
            .as_deref()
    }

    pub(crate) fn type1_program_arc(&self) -> Option<Arc<Type1Font>> {
        if let Some(font) = &self.parsed_type1 {
            return Some(Arc::clone(font));
        }
        self.lazy_type1
            .get_or_init(|| {
                self.type1_data
                    .as_deref()
                    .map(Vec::as_slice)
                    .and_then(parse_type1_cached)
            })
            .clone()
    }

    pub(crate) fn cff_program(&self) -> Option<&CffFont> {
        if let Some(font) = &self.parsed_cff {
            return Some(font.as_ref());
        }
        self.lazy_cff
            .get_or_init(|| {
                self.font_data
                    .as_deref()
                    .map(Vec::as_slice)
                    .and_then(parse_cff_cached)
            })
            .as_deref()
    }

    pub(crate) fn cff_program_arc(&self) -> Option<Arc<CffFont>> {
        if let Some(font) = &self.parsed_cff {
            return Some(Arc::clone(font));
        }
        self.lazy_cff
            .get_or_init(|| {
                self.font_data
                    .as_deref()
                    .map(Vec::as_slice)
                    .and_then(parse_cff_cached)
            })
            .clone()
    }

    pub(crate) fn parse_legacy_program(&mut self) {
        let _ = self.type1_program_arc();
        let _ = self.cff_program_arc();
    }
}

fn find_bytes(data: &[u8], pattern: &[u8]) -> Option<usize> {
    let (&first, rest) = pattern.split_first()?;
    if rest.is_empty() {
        return data.iter().position(|&byte| byte == first);
    }
    let end = data.len().checked_sub(pattern.len())?;
    let mut index = 0usize;
    while index <= end {
        if data[index] == first && data[index + 1..index + pattern.len()] == *rest {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn t1_is_hex_encoded(data: &[u8]) -> bool {
    let mut hex_count = 0usize;
    for &byte in data.iter().take(40) {
        if matches!(byte, b' ' | b'\n' | b'\r' | b'\t') {
            continue;
        }
        if byte.is_ascii_hexdigit() {
            hex_count += 1;
        } else {
            return false;
        }
    }
    hex_count > 4
}

fn t1_decode_hex(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len() / 2);
    let mut nibble: Option<u8> = None;
    for &byte in data {
        let value = match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => continue,
        };
        if let Some(value) = value {
            match nibble {
                None => nibble = Some(value),
                Some(high) => {
                    result.push((high << 4) | value);
                    nibble = None;
                }
            }
        }
    }
    result
}

fn t1_decrypt_eexec(data: &[u8]) -> Vec<u8> {
    let mut state: u32 = 55665;
    let mut result = Vec::with_capacity(data.len().saturating_sub(4));
    for (index, &cipher) in data.iter().enumerate() {
        let plain = (cipher as u32 ^ (state >> 8)) as u8;
        if index >= 4 {
            result.push(plain);
        }
        state = ((cipher as u32 + state) * 52845 + 22719) & 0xFFFF;
    }
    result
}

fn t1_parse_font_name(header: &str) -> Option<String> {
    let index = header.find("/FontName")?;
    let after = &header[index + 9..];
    let trimmed = after.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let name_end = rest
        .find(|ch: char| ch.is_whitespace())
        .unwrap_or(rest.len());
    Some(rest[..name_end].to_string())
}

fn t1_parse_int_value(text: &str, key: &str) -> Option<i32> {
    let index = text.find(key)?;
    let after = &text[index + key.len()..];
    let trimmed = after.trim_start();
    trimmed.split_whitespace().next()?.parse().ok()
}

fn t1_parse_number_array(text: &str, key: &str, count: usize) -> Option<Vec<f64>> {
    let index = text.find(key)?;
    let after = &text[index + key.len()..];
    let bracket = after.find(['[', '{', '('])?;
    let closing = match after.as_bytes()[bracket] {
        b'[' => ']',
        b'{' => '}',
        _ => ')',
    };
    let inner_start = bracket + 1;
    let inner_end = after[inner_start..].find(closing)? + inner_start;
    let inner = &after[inner_start..inner_end];
    let numbers: Vec<f64> = inner
        .split_whitespace()
        .filter_map(|value| value.parse().ok())
        .collect();
    (numbers.len() >= count).then(|| numbers[..count].to_vec())
}

fn t1_parse_encoding(text: &str) -> Vec<String> {
    let mut encoding = vec![".notdef".to_string(); 256];
    if text.contains("StandardEncoding") && !text.contains("256 array") {
        for (index, name) in stet_fonts::encoding::STANDARD_ENCODING.iter().enumerate() {
            encoding[index] = (*name).to_string();
        }
        return encoding;
    }
    if text.contains("ISOLatin1Encoding") && !text.contains("256 array") {
        for (index, name) in stet_fonts::encoding::ISO_LATIN1_ENCODING.iter().enumerate() {
            encoding[index] = (*name).to_string();
        }
        return encoding;
    }
    if let Some(encoding_index) = text.find("/Encoding") {
        let section = &text[encoding_index..];
        let mut position = 0usize;
        while let Some(dup_offset) = section[position..].find("dup ") {
            let start = position + dup_offset + 4;
            let rest = &section[start..];
            let index_end = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(0);
            if index_end == 0 {
                position = start;
                continue;
            }
            let index: usize = match rest[..index_end].parse() {
                Ok(value) if value < 256 => value,
                _ => {
                    position = start;
                    continue;
                }
            };
            let after_index = rest[index_end..].trim_start();
            if let Some(name_rest) = after_index.strip_prefix('/') {
                let name_end = name_rest
                    .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
                    .unwrap_or(name_rest.len());
                let name = &name_rest[..name_end];
                if !name.is_empty() {
                    encoding[index] = name.to_string();
                }
            }
            position = start + index_end;
        }
    }
    encoding
}

fn t1_parse_weight_vector_text(text: &str) -> Option<Vec<f64>> {
    let index = text.find("/WeightVector")?;
    let after = &text[index + "/WeightVector".len()..];
    let bracket = after.find('[')?;
    let end = after[bracket..].find(']')?;
    let inner = &after[bracket + 1..bracket + end];
    let values: Vec<f64> = inner
        .split_whitespace()
        .filter_map(|value| value.parse().ok())
        .collect();
    (!values.is_empty()).then_some(values)
}

fn t1_parse_weight_vector_bytes(data: &[u8]) -> Option<Vec<f64>> {
    let position = find_bytes(data, b"/WeightVector")?;
    let text = String::from_utf8_lossy(&data[position..]);
    t1_parse_weight_vector_text(&text)
}

fn t1_parse_len_iv(decrypted: &[u8]) -> Option<usize> {
    let position = find_bytes(decrypted, b"/lenIV")?;
    let rest = &decrypted[position + b"/lenIV".len()..];
    let mut start = 0usize;
    while start < rest.len() && rest[start].is_ascii_whitespace() {
        start += 1;
    }
    let end = start
        + rest[start..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace())
            .unwrap_or(rest.len() - start);
    let token = std::str::from_utf8(&rest[start..end]).ok()?;
    let value: i32 = token.parse().ok()?;
    Some(if value < 0 {
        usize::MAX
    } else {
        value as usize
    })
}

fn t1_parse_charstring_entries(decrypted: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut entries = Vec::new();
    let Some(charstrings_start) = find_bytes(decrypted, b"/CharStrings") else {
        return entries;
    };
    let data = &decrypted[charstrings_start..];
    let mut position = 0usize;
    while position < data.len() {
        let Some(slash_offset) = data[position..].iter().position(|&byte| byte == b'/') else {
            break;
        };
        let slash = position + slash_offset;
        if slash + 1 >= data.len() {
            break;
        }
        let name_start = slash + 1;
        let Some(name_offset) = data[name_start..]
            .iter()
            .position(|&byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        else {
            break;
        };
        let name_end = name_start + name_offset;
        let Ok(glyph_name) = std::str::from_utf8(&data[name_start..name_end]) else {
            position = name_end;
            continue;
        };
        let glyph_name = glyph_name.to_string();
        let mut after_name = name_end;
        while after_name < data.len() && data[after_name].is_ascii_whitespace() {
            after_name += 1;
        }
        let Some(count_offset) = data[after_name..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
        else {
            break;
        };
        let count_end = after_name + count_offset;
        let byte_count: usize = match std::str::from_utf8(&data[after_name..count_end])
            .ok()
            .and_then(|text| text.parse().ok())
        {
            Some(value) => value,
            None => {
                position = count_end;
                continue;
            }
        };
        let mut marker = count_end;
        while marker < data.len() && data[marker].is_ascii_whitespace() {
            marker += 1;
        }
        if marker + 2 >= data.len() {
            break;
        }
        let is_rd = (data[marker] == b'R' && data[marker + 1] == b'D')
            || (data[marker] == b'-' && data[marker + 1] == b'|');
        if !is_rd {
            position = marker + 1;
            continue;
        }
        let binary_start = marker + 3;
        if binary_start + byte_count > data.len() {
            break;
        }
        entries.push((
            glyph_name,
            data[binary_start..binary_start + byte_count].to_vec(),
        ));
        position = binary_start + byte_count;
    }
    entries
}

fn t1_parse_subrs(decrypted: &[u8]) -> Vec<Vec<u8>> {
    let Some(subrs_start) = find_bytes(decrypted, b"/Subrs") else {
        return Vec::new();
    };
    let after_marker = &decrypted[subrs_start + b"/Subrs".len()..];
    let mut start = 0usize;
    while start < after_marker.len() && after_marker[start].is_ascii_whitespace() {
        start += 1;
    }
    let end = start
        + after_marker[start..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace())
            .unwrap_or(after_marker.len() - start);
    let count: usize = std::str::from_utf8(&after_marker[start..end])
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let count = count.min(decrypted.len().saturating_sub(subrs_start));
    let mut subrs = vec![Vec::new(); count];
    let data = &decrypted[subrs_start..];
    let mut position = 0usize;
    while position < data.len() {
        let Some(dup_offset) = find_bytes(&data[position..], b"dup ") else {
            break;
        };
        let dup = position + dup_offset;
        let after_dup = dup + 4;
        if after_dup >= data.len() {
            break;
        }
        let window_end = (dup + 20).min(data.len());
        if find_bytes(&data[dup..window_end], b"/CharStrings").is_some() {
            break;
        }
        let mut cursor = after_dup;
        while cursor < data.len() && data[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let index_end = cursor
            + data[cursor..]
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(data.len() - cursor);
        let Ok(index_text) = std::str::from_utf8(&data[cursor..index_end]) else {
            position = index_end;
            continue;
        };
        let Ok(index) = index_text.parse::<usize>() else {
            position = index_end;
            continue;
        };
        cursor = index_end;
        while cursor < data.len() && data[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let count_end = cursor
            + data[cursor..]
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(data.len() - cursor);
        let byte_count: usize = match std::str::from_utf8(&data[cursor..count_end])
            .ok()
            .and_then(|text| text.parse().ok())
        {
            Some(value) => value,
            None => {
                position = count_end;
                continue;
            }
        };
        cursor = count_end;
        while cursor < data.len() && data[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor + 2 >= data.len() {
            break;
        }
        let is_rd = (data[cursor] == b'R' && data[cursor + 1] == b'D')
            || (data[cursor] == b'-' && data[cursor + 1] == b'|');
        if !is_rd {
            position = cursor + 1;
            continue;
        }
        let binary_start = cursor + 3;
        if binary_start + byte_count > data.len() {
            break;
        }
        if index < subrs.len() {
            subrs[index] = data[binary_start..binary_start + byte_count].to_vec();
        }
        position = binary_start + byte_count;
    }
    subrs
}

pub(super) fn parse_type1_fast(data: &[u8]) -> Option<Type1Font> {
    let marker = b"currentfile eexec";
    let eexec_pos = find_bytes(data, marker)?;
    let header = std::str::from_utf8(&data[..eexec_pos]).ok()?;
    let font_name = t1_parse_font_name(header)?;
    let font_matrix = t1_parse_number_array(header, "/FontMatrix", 6)
        .map(|values| {
            [
                values[0], values[1], values[2], values[3], values[4], values[5],
            ]
        })
        .unwrap_or([0.001, 0.0, 0.0, 0.001, 0.0, 0.0]);
    let font_bbox = t1_parse_number_array(header, "/FontBBox", 4)
        .map(|values| [values[0], values[1], values[2], values[3]])
        .unwrap_or([0.0, 0.0, 1000.0, 1000.0]);
    let paint_type = t1_parse_int_value(header, "/PaintType").unwrap_or(0);
    let encoding = t1_parse_encoding(header);
    let after_marker = eexec_pos + marker.len();
    let mut binary_start = after_marker;
    while binary_start < data.len() && (data[binary_start] == b' ' || data[binary_start] == b'\t') {
        binary_start += 1;
    }
    if binary_start < data.len() {
        if data[binary_start] == b'\r' {
            binary_start += 1;
            if binary_start < data.len() && data[binary_start] == b'\n' {
                binary_start += 1;
            }
        } else if data[binary_start] == b'\n' {
            binary_start += 1;
        }
    }
    let binary_data = &data[binary_start..];
    let decrypted = if t1_is_hex_encoded(binary_data) {
        t1_decrypt_eexec(&t1_decode_hex(binary_data))
    } else {
        t1_decrypt_eexec(binary_data)
    };
    let len_iv = t1_parse_len_iv(&decrypted).unwrap_or(4);
    let subrs = t1_parse_subrs(&decrypted);
    let weight_vector =
        t1_parse_weight_vector_text(header).or_else(|| t1_parse_weight_vector_bytes(&decrypted));
    Some(Type1Font {
        font_name,
        font_matrix,
        font_bbox,
        paint_type,
        encoding,
        charstrings: t1_parse_charstring_entries(&decrypted)
            .into_iter()
            .collect(),
        subrs,
        len_iv,
        weight_vector,
    })
}

const LEGACY_CACHE_KIND_TYPE1: u8 = 1;
const LEGACY_CACHE_KIND_CFF: u8 = 2;
pub(super) const LEGACY_CACHE_ENTRIES: usize = 64;
pub(super) const LEGACY_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LegacyProgramKey {
    kind: u8,
    len: usize,
    hash: [u64; 2],
}

impl LegacyProgramKey {
    fn new(kind: u8, data: &[u8]) -> Self {
        let mut fx = rustc_hash::FxHasher::default();
        Hasher::write(&mut fx, data);
        let fx_hash = Hasher::finish(&fx);
        let mut fnv = 0xcbf29ce484222325u64;
        for byte in data {
            fnv ^= u64::from(*byte);
            fnv = fnv.wrapping_mul(0x100000001b3);
        }
        Self {
            kind,
            len: data.len(),
            hash: [fx_hash, fnv],
        }
    }
}

enum LegacyProgram {
    Type1(Arc<Type1Font>),
    Cff(Arc<CffFont>),
}

struct LegacyProgramCache {
    entries: FxHashMap<LegacyProgramKey, (LegacyProgram, usize)>,
    order: VecDeque<LegacyProgramKey>,
    bytes: usize,
}

impl LegacyProgramCache {
    fn new() -> Self {
        Self {
            entries: FxHashMap::default(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&self, key: &LegacyProgramKey) -> Option<LegacyProgram> {
        let (program, _) = self.entries.get(key)?;
        match program {
            LegacyProgram::Type1(font) => Some(LegacyProgram::Type1(Arc::clone(font))),
            LegacyProgram::Cff(font) => Some(LegacyProgram::Cff(Arc::clone(font))),
        }
    }

    fn insert(&mut self, key: LegacyProgramKey, program: LegacyProgram, bytes: usize) {
        if bytes > LEGACY_CACHE_BYTES || self.entries.contains_key(&key) {
            return;
        }
        while !self.order.is_empty()
            && (self.entries.len() >= LEGACY_CACHE_ENTRIES
                || self.bytes.saturating_add(bytes) > LEGACY_CACHE_BYTES)
        {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_bytes)) = self.entries.remove(&old) {
                self.bytes = self.bytes.saturating_sub(old_bytes);
            }
        }
        self.entries.insert(key, (program, bytes));
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

fn legacy_program_cache() -> &'static Mutex<LegacyProgramCache> {
    static CACHE: OnceLock<Mutex<LegacyProgramCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LegacyProgramCache::new()))
}

fn legacy_program_bytes(raw_len: usize) -> usize {
    raw_len.saturating_mul(2).saturating_add(4096)
}

fn legacy_cache_get(key: LegacyProgramKey) -> Option<LegacyProgram> {
    legacy_program_cache().lock().ok()?.get(&key)
}

fn legacy_cache_insert(key: LegacyProgramKey, program: LegacyProgram, bytes: usize) {
    if let Ok(mut cache) = legacy_program_cache().lock() {
        cache.insert(key, program, bytes);
    }
}

fn parse_type1_cached(data: &[u8]) -> Option<Arc<Type1Font>> {
    let key = LegacyProgramKey::new(LEGACY_CACHE_KIND_TYPE1, data);
    if let Some(LegacyProgram::Type1(font)) = legacy_cache_get(key) {
        return Some(font);
    }
    let font = Arc::new(
        parse_type1_fast(data).or_else(|| stet_fonts::type1_parser::parse_type1(data).ok())?,
    );
    legacy_cache_insert(
        key,
        LegacyProgram::Type1(Arc::clone(&font)),
        legacy_program_bytes(data.len()),
    );
    Some(font)
}

fn parse_cff_cached(data: &[u8]) -> Option<Arc<CffFont>> {
    let key = LegacyProgramKey::new(LEGACY_CACHE_KIND_CFF, data);
    if let Some(LegacyProgram::Cff(font)) = legacy_cache_get(key) {
        return Some(font);
    }
    let parsed = stet_fonts::cff_parser::parse_cff(data)
        .ok()
        .and_then(|mut fonts| (!fonts.is_empty()).then(|| fonts.remove(0)))
        .or_else(|| {
            let font = FontRef::new(data).ok()?;
            let cff = font.data_for_tag(skrifa::Tag::new(b"CFF "))?;
            let mut fonts = stet_fonts::cff_parser::parse_cff(cff.as_bytes()).ok()?;
            (!fonts.is_empty()).then(|| fonts.remove(0))
        })?;
    let font = Arc::new(parsed);
    legacy_cache_insert(
        key,
        LegacyProgram::Cff(Arc::clone(&font)),
        legacy_program_bytes(data.len()),
    );
    Some(font)
}

/// Drops all parsed Type1/CFF programs from the bounded process-wide cache.
pub fn clear_legacy_font_cache() {
    if let Ok(mut cache) = legacy_program_cache().lock() {
        cache.clear();
    }
}

#[cfg(test)]
pub(super) fn legacy_cache_stats() -> (usize, usize) {
    legacy_program_cache()
        .lock()
        .map(|cache| (cache.entries.len(), cache.bytes))
        .unwrap_or((0, 0))
}
