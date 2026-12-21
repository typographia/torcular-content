//! Type3 fonts: charproc parsing and outline/bbox extraction.

use super::*;

thread_local! {
    static TYPE3_PARSE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) const MAX_TYPE3_PARSE_DEPTH: usize = 4;

impl Font {
    /// The CharProc program for a character code (Type3 fonts only).
    pub fn type3_charproc(&self, code: u32) -> Option<Arc<Vec<u8>>> {
        let name = self.type3_encoding.get(code as usize)?;
        self.type3_charprocs.get(name).cloned()
    }

    pub(crate) fn type3_outline_to(&self, code: u32, size: f64, pen: &mut impl OutlinePen) -> bool {
        if !self.type3 {
            return false;
        }
        let Some(name) = self.type3_encoding.get(code as usize) else {
            return false;
        };
        let Some(data) = self.type3_charprocs.get(name) else {
            return false;
        };
        let Ok(content) = Content::decode(data) else {
            return false;
        };
        let mut interpreter = Type3Path::new(self.font_matrix, size);
        for operation in &content.operations {
            interpreter.operation(operation);
        }
        interpreter.emit(pen);
        true
    }

    /// Type3 band including `/Do` image/form boxes.  The renderer still
    /// emits only path segments; this is the pdfium form-bounds equivalent
    /// for `GetCharBBox`.
    pub(crate) fn type3_bbox(&self, code: u32, size: f64) -> Option<[f64; 4]> {
        if !self.type3 {
            return None;
        }
        let name = self.type3_encoding.get(code as usize)?;
        let data = self.type3_charprocs.get(name)?;
        let content = Content::decode(data).ok()?;
        let mut interpreter = Type3Path::new(self.font_matrix, size)
            .with_resources(&self.type3_xobject_boxes, &self.type3_text_fonts);
        for operation in &content.operations {
            interpreter.operation(operation);
        }
        interpreter.bounds()
    }

    pub(crate) fn read_type3(&mut self, doc: &Document, dict: &Dictionary) {
        self.type3_encoding = vec![String::new(); 256];
        if let Ok(encoding) = dict.get_deref(b"Encoding", doc).and_then(Object::as_dict) {
            if let Ok(differences) = encoding
                .get_deref(b"Differences", doc)
                .and_then(Object::as_array)
            {
                let mut code = 0usize;
                for item in differences {
                    if let Ok(value) = item.as_i64() {
                        code = value.max(0) as usize;
                    } else if let Ok(name) = item.as_name() {
                        if code < 256 {
                            self.type3_encoding[code] = String::from_utf8_lossy(name).into_owned();
                            code += 1;
                        }
                    }
                }
            }
        }
        if let Ok(procs) = dict.get_deref(b"CharProcs", doc).and_then(Object::as_dict) {
            for (name, value) in procs.iter() {
                let stream = match value {
                    Object::Reference(id) => doc.get_object(*id).and_then(Object::as_stream).ok(),
                    Object::Stream(stream) => Some(stream),
                    _ => None,
                };
                if let Some(stream) = stream {
                    if let Ok(data) = stream.get_plain_content() {
                        self.type3_charprocs
                            .insert(String::from_utf8_lossy(name).into_owned(), Arc::new(data));
                    }
                }
            }
        }
        for (name, data) in &self.type3_charprocs {
            if let Some(width) = type3_charproc_width(data) {
                self.type3_char_widths.insert(name.clone(), width);
            }
        }
        // A CharProc may be reachable only through the base encoding when
        // `/Differences` does not name its code (pdfium
        // cpdf_simplefont.cpp:66-120, cpdf_type3font.cpp:116-126).
        let names_by_unicode: FxHashMap<char, String> = self
            .type3_charprocs
            .keys()
            .filter_map(|name| glyph_name_unicode(name).map(|ch| (ch, name.clone())))
            .collect();
        let encoding = dict
            .get_font_encoding(doc)
            .unwrap_or(Encoding::OneByteEncoding(&STANDARD_ENCODING));
        for code in 0u16..=255 {
            if !self.type3_encoding[code as usize].is_empty() {
                continue;
            }
            let Ok(text) = encoding.bytes_to_string(&[code as u8]) else {
                continue;
            };
            let Some(ch) = text.chars().next() else {
                continue;
            };
            if let Some(name) = names_by_unicode.get(&ch) {
                self.type3_encoding[code as usize] = name.clone();
            }
        }
        if let Ok(resources) = dict.get_deref(b"Resources", doc).and_then(Object::as_dict) {
            if let Ok(fonts) = resources.get_deref(b"Font", doc).and_then(Object::as_dict) {
                for (name, value) in fonts.iter() {
                    let object = match value {
                        Object::Reference(id) => doc.get_object(*id).ok(),
                        other => Some(other),
                    };
                    let Some(dict) = object.and_then(|object| object.as_dict().ok()) else {
                        continue;
                    };
                    let nested_type3 = dict
                        .get(b"Subtype")
                        .and_then(Object::as_name)
                        .is_ok_and(|subtype| subtype == b"Type3");
                    if nested_type3
                        && TYPE3_PARSE_DEPTH.with(|depth| depth.get()) >= MAX_TYPE3_PARSE_DEPTH
                    {
                        continue;
                    }
                    if nested_type3 {
                        TYPE3_PARSE_DEPTH.with(|depth| depth.set(depth.get() + 1));
                    }
                    let font = Font::from_dict(doc, dict);
                    if nested_type3 {
                        TYPE3_PARSE_DEPTH.with(|depth| depth.set(depth.get() - 1));
                    }
                    self.type3_text_fonts
                        .insert(String::from_utf8_lossy(name).into_owned(), Arc::new(font));
                }
            }
            if let Ok(xobjects) = resources
                .get_deref(b"XObject", doc)
                .and_then(Object::as_dict)
            {
                for (name, value) in xobjects.iter() {
                    let object = match value {
                        Object::Reference(id) => doc.get_object(*id).ok(),
                        other => Some(other),
                    };
                    let Some(stream) = object.and_then(|object| object.as_stream().ok()) else {
                        continue;
                    };
                    let mut bbox = [0.0, 0.0, 1.0, 1.0];
                    if let Ok(array) = stream
                        .dict
                        .get_deref(b"BBox", doc)
                        .and_then(Object::as_array)
                    {
                        let mut values = [0.0f64; 4];
                        let mut found = 0;
                        for (slot, object) in values.iter_mut().zip(array.iter()) {
                            if let Ok((_, object)) = doc.dereference(object) {
                                if let Ok(value) = object.as_float() {
                                    *slot = f64::from(value);
                                    found += 1;
                                }
                            }
                        }
                        if found == 4 {
                            bbox = values;
                        }
                    }
                    self.type3_xobject_boxes
                        .insert(String::from_utf8_lossy(name).into_owned(), bbox);
                }
            }
        }
        // Type3 glyph space is FontMatrix-scaled; its ink box follows the
        // font dictionary's /FontBBox (cpdf_type3font.cpp:76-86).
        if let Ok(bbox) = dict.get_deref(b"FontBBox", doc).and_then(Object::as_array) {
            let mut values = [0.0f64; 4];
            let mut found = 0;
            for (slot, object) in values.iter_mut().zip(bbox.iter()) {
                if let Ok((_, object)) = doc.dereference(object) {
                    if let Ok(value) = object.as_float() {
                        *slot = f64::from(value);
                        found += 1;
                    }
                }
            }
            if found == 4 {
                let fm = self.font_matrix;
                let corners = [
                    (values[0], values[1]),
                    (values[2], values[1]),
                    (values[0], values[3]),
                    (values[2], values[3]),
                ];
                let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
                let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for (x, y) in corners {
                    let tx = fm[0] * x + fm[2] * y + fm[4];
                    let ty = fm[1] * x + fm[3] * y + fm[5];
                    min_x = min_x.min(tx);
                    min_y = min_y.min(ty);
                    max_x = max_x.max(tx);
                    max_y = max_y.max(ty);
                }
                if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()
                {
                    self.bbox = [min_x, min_y, max_x, max_y];
                }
            }
        }
    }

}
