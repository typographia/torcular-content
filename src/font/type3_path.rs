//! Type3 character procedures and path emission.

use super::*;

pub(crate) fn type3_charproc_width(data: &[u8]) -> Option<f64> {
    let content = Content::decode(data).ok()?;
    for operation in &content.operations {
        let expected = match operation.operator.as_ref() {
            "d0" => 2,
            "d1" => 6,
            _ => continue,
        };
        if operation.operands.len() < expected {
            continue;
        }
        return operation.operands[0].as_float().ok().map(f64::from);
    }
    None
}

/// The bbox operands of a Type3 CharProc's first `d1` operator, in glyph
/// space.  pdfium treats a missing or inverted bbox as absent and falls back
/// to the form's painted bounds (cpdf_type3char.cpp:54-82).
pub(crate) fn type3_charproc_bbox(data: &[u8]) -> Option<[f64; 4]> {
    let content = Content::decode(data).ok()?;
    for operation in &content.operations {
        if operation.operator.as_ref() != "d1" || operation.operands.len() < 6 {
            continue;
        }
        let mut values = [0.0f64; 4];
        for (slot, operand) in values.iter_mut().zip(&operation.operands[2..6]) {
            *slot = operand.as_float().ok().map(f64::from)?;
        }
        let [left, bottom, right, top] = values;
        if right <= left || top <= bottom {
            return None;
        }
        return Some(values);
    }
    None
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Type3Segment {
    Move(f64, f64),
    Line(f64, f64),
    Curve(f64, f64, f64, f64, f64, f64),
    Close,
}

pub(crate) struct Type3Path<'a> {
    pub(crate) ctm: Matrix,
    pub(crate) stack: Vec<Matrix>,
    pub(crate) font_matrix: [f64; 6],
    pub(crate) size: f64,
    pub(crate) current: Option<(f64, f64)>,
    pub(crate) subpath: Option<(f64, f64)>,
    pub(crate) segments: Vec<Type3Segment>,
    pub(crate) xobjects: Option<&'a BTreeMap<String, [f64; 4]>>,
    pub(crate) text_fonts: Option<&'a BTreeMap<String, Arc<Font>>>,
    pub(crate) extra_bounds: Vec<(f64, f64)>,
    pub(crate) text_matrix: Matrix,
    pub(crate) line_matrix: Matrix,
    pub(crate) text_font: Option<&'a Arc<Font>>,
    pub(crate) text_size: f64,
    pub(crate) char_space: f64,
    pub(crate) word_space: f64,
    pub(crate) h_scale: f64,
    pub(crate) leading: f64,
    pub(crate) rise: f64,
}

impl<'a> Type3Path<'a> {
    pub(crate) fn new(font_matrix: [f64; 6], size: f64) -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            stack: Vec::new(),
            font_matrix,
            size,
            current: None,
            subpath: None,
            segments: Vec::new(),
            xobjects: None,
            text_fonts: None,
            extra_bounds: Vec::new(),
            text_matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            text_font: None,
            text_size: 0.0,
            char_space: 0.0,
            word_space: 0.0,
            h_scale: 1.0,
            leading: 0.0,
            rise: 0.0,
        }
    }

    pub(crate) fn with_resources(
        mut self,
        xobjects: &'a BTreeMap<String, [f64; 4]>,
        text_fonts: &'a BTreeMap<String, Arc<Font>>,
    ) -> Self {
        self.xobjects = Some(xobjects);
        self.text_fonts = Some(text_fonts);
        self
    }

    pub(crate) fn next_type3_line(&mut self) {
        self.line_matrix = Matrix::translate(0.0, -self.leading).then(self.line_matrix);
        self.text_matrix = self.line_matrix;
    }

    pub(crate) fn show_type3_string(&mut self, bytes: &[u8]) {
        let Some(font) = self.text_font else {
            return;
        };
        let font = font.clone();
        for chunk in font.code_chunks(bytes) {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let width = font.width(code) * font.font_matrix_a * self.text_size * self.h_scale;
            let bottom = self.rise + font.descent * self.text_size;
            let top = self.rise + font.ascent * self.text_size;
            let total = self.text_matrix.then(self.ctm);
            for (x, y) in [(0.0, bottom), (width, bottom), (0.0, top), (width, top)] {
                let (x, y) = total.apply_xy(x, y);
                let (x, y) = self.point(x, y);
                self.extra_bounds.push((f64::from(x), f64::from(y)));
            }
            let advance = width + self.char_space + if code == 32 { self.word_space } else { 0.0 };
            self.text_matrix = Matrix::translate(advance, 0.0).then(self.text_matrix);
        }
    }

    pub(crate) fn operation(&mut self, operation: &torcular_syntax::lopdf::content::Operation) {
        let n = |index: usize| {
            operation
                .operands
                .get(index)
                .and_then(|object| object.as_float().ok())
                .map(f64::from)
        };
        // Apply the CTM when the path point is recorded.  A `q ... Q` around
        // a CharProc would otherwise stamp every earlier point with the final
        // matrix, unlike pdfium's form interpreter.
        let map = |ctm: Matrix, x: f64, y: f64| ctm.apply_xy(x, y);
        match operation.operator.as_ref() {
            "BT" => {
                self.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
            }
            "ET" => {}
            "Tf" => {
                if let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_name().ok())
                {
                    let name = String::from_utf8_lossy(name).into_owned();
                    self.text_font = self.text_fonts.and_then(|fonts| fonts.get(&name));
                    if let Some(size) = n(1) {
                        self.text_size = size;
                    }
                }
            }
            "Tm" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    let matrix = Matrix::new(a, b, c, d, e, f);
                    self.text_matrix = matrix;
                    self.line_matrix = matrix;
                }
            }
            "Td" | "TD" => {
                if let (Some(tx), Some(ty)) = (n(0), n(1)) {
                    if operation.operator.as_ref() == "TD" {
                        self.leading = -ty;
                    }
                    self.line_matrix = Matrix::translate(tx, ty).then(self.line_matrix);
                    self.text_matrix = self.line_matrix;
                }
            }
            "T*" => self.next_type3_line(),
            "TL" => {
                if let Some(value) = n(0) {
                    self.leading = value;
                }
            }
            "Tc" => {
                if let Some(value) = n(0) {
                    self.char_space = value;
                }
            }
            "Tw" => {
                if let Some(value) = n(0) {
                    self.word_space = value;
                }
            }
            "Tz" => {
                if let Some(value) = n(0) {
                    self.h_scale = value / 100.0;
                }
            }
            "Ts" => {
                if let Some(value) = n(0) {
                    self.rise = value;
                }
            }
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_type3_string(bytes);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operation.operands.first() {
                    for item in items {
                        match item {
                            Object::String(bytes, _) => self.show_type3_string(bytes),
                            Object::Integer(_) | Object::Real(_) => {
                                if let Ok(value) = item.as_float() {
                                    let dx =
                                        -f64::from(value) / 1000.0 * self.text_size * self.h_scale;
                                    self.text_matrix =
                                        Matrix::translate(dx, 0.0).then(self.text_matrix);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "'" => {
                self.next_type3_line();
                if let Some(Object::String(bytes, _)) = operation.operands.first() {
                    self.show_type3_string(bytes);
                }
            }
            "\"" => {
                if let Some(value) = n(0) {
                    self.word_space = value;
                }
                if let Some(value) = n(1) {
                    self.char_space = value;
                }
                self.next_type3_line();
                if let Some(Object::String(bytes, _)) = operation.operands.get(2) {
                    self.show_type3_string(bytes);
                }
            }
            "q" => self.stack.push(self.ctm),
            "Q" => {
                if let Some(matrix) = self.stack.pop() {
                    self.ctm = matrix;
                }
            }
            "cm" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    self.ctm = Matrix::new(a, b, c, d, e, f).then(self.ctm);
                }
            }
            "m" => {
                if let (Some(x), Some(y)) = (n(0), n(1)) {
                    let (x, y) = map(self.ctm, x, y);
                    self.segments.push(Type3Segment::Move(x, y));
                    self.current = Some((x, y));
                    self.subpath = Some((x, y));
                }
            }
            "l" => {
                if let (Some(x), Some(y)) = (n(0), n(1)) {
                    let (x, y) = map(self.ctm, x, y);
                    self.segments.push(Type3Segment::Line(x, y));
                    self.current = Some((x, y));
                }
            }
            "c" => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) =
                    (n(0), n(1), n(2), n(3), n(4), n(5))
                {
                    let (a, b) = map(self.ctm, a, b);
                    let (c, d) = map(self.ctm, c, d);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments.push(Type3Segment::Curve(a, b, c, d, e, f));
                    self.current = Some((e, f));
                }
            }
            "v" => {
                if let (Some(p), Some(c), Some(d), Some(e), Some(f)) =
                    (self.current, n(0), n(1), n(2), n(3))
                {
                    let (c, d) = map(self.ctm, c, d);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments
                        .push(Type3Segment::Curve(p.0, p.1, c, d, e, f));
                    self.current = Some((e, f));
                }
            }
            "y" => {
                if let (Some(a), Some(b), Some(e), Some(f)) = (n(0), n(1), n(2), n(3)) {
                    let (a, b) = map(self.ctm, a, b);
                    let (e, f) = map(self.ctm, e, f);
                    self.segments.push(Type3Segment::Curve(a, b, e, f, e, f));
                    self.current = Some((e, f));
                }
            }
            "h" => self.close(),
            "re" => {
                if let (Some(rx), Some(ry), Some(w), Some(h)) = (n(0), n(1), n(2), n(3)) {
                    let (x, y) = map(self.ctm, rx, ry);
                    let (x1, y1) = map(self.ctm, rx + w, ry);
                    let (x2, y2) = map(self.ctm, rx + w, ry + h);
                    let (x3, y3) = map(self.ctm, rx, ry + h);
                    self.segments.push(Type3Segment::Move(x, y));
                    self.segments.push(Type3Segment::Line(x1, y1));
                    self.segments.push(Type3Segment::Line(x2, y2));
                    self.segments.push(Type3Segment::Line(x3, y3));
                    self.segments.push(Type3Segment::Close);
                    self.current = Some((x, y));
                    self.subpath = Some((x, y));
                }
            }
            "Do" => {
                if let Some(bbox) = self.xobjects.and_then(|xobjects| {
                    operation
                        .operands
                        .first()
                        .and_then(|object| object.as_name().ok())
                        .and_then(|name| xobjects.get(&String::from_utf8_lossy(name).into_owned()))
                }) {
                    let corners = [
                        (bbox[0], bbox[1]),
                        (bbox[2], bbox[1]),
                        (bbox[0], bbox[3]),
                        (bbox[2], bbox[3]),
                    ];
                    for (x, y) in corners {
                        let (x, y) = self.ctm.apply_xy(x, y);
                        let (x, y) = self.point(x, y);
                        self.extra_bounds.push((f64::from(x), f64::from(y)));
                    }
                }
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                if matches!(operation.operator.as_ref(), "s" | "b" | "b*") {
                    self.close();
                }
            }
            "n" => self.segments.clear(),
            _ => {}
        }
    }

    pub(crate) fn close(&mut self) {
        if self.subpath.is_some() && !matches!(self.segments.last(), Some(Type3Segment::Close)) {
            self.segments.push(Type3Segment::Close);
        }
    }

    pub(crate) fn point(&self, x: f64, y: f64) -> (f32, f32) {
        let fm = self.font_matrix;
        let gx = fm[0] * x + fm[2] * y + fm[4] / 1000.0;
        let gy = fm[1] * x + fm[3] * y + fm[5] / 1000.0;
        ((gx * self.size) as f32, (gy * self.size) as f32)
    }

    pub(crate) fn bounds(&self) -> Option<[f64; 4]> {
        let mut points: Vec<(f64, f64)> = self.extra_bounds.clone();
        for segment in &self.segments {
            match *segment {
                Type3Segment::Move(x, y) | Type3Segment::Line(x, y) => {
                    let (x, y) = self.point(x, y);
                    points.push((f64::from(x), f64::from(y)));
                }
                Type3Segment::Curve(a, b, c, d, e, f) => {
                    for (x, y) in [(a, b), (c, d), (e, f)] {
                        let (x, y) = self.point(x, y);
                        points.push((f64::from(x), f64::from(y)));
                    }
                }
                Type3Segment::Close => {}
            }
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in points {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        (min_x.is_finite() && min_y.is_finite()).then_some([min_x, min_y, max_x, max_y])
    }

    pub(crate) fn emit(&self, pen: &mut impl OutlinePen) {
        for segment in &self.segments {
            match *segment {
                Type3Segment::Move(x, y) => {
                    let (x, y) = self.point(x, y);
                    pen.move_to(x, y);
                }
                Type3Segment::Line(x, y) => {
                    let (x, y) = self.point(x, y);
                    pen.line_to(x, y);
                }
                Type3Segment::Curve(a, b, c, d, e, f) => {
                    let (ax, ay) = self.point(a, b);
                    let (cx, cy) = self.point(c, d);
                    let (ex, ey) = self.point(e, f);
                    pen.curve_to(ax, ay, cx, cy, ex, ey);
                }
                Type3Segment::Close => pen.close(),
            }
        }
    }
}
