//! Small numeric, path and matrix helpers shared by the interpreter.

use super::*;

/// The image unit square as a page-space path, used when the image stencil
/// masks a fill pattern.
pub(crate) fn unit_square_segments(ctm: Matrix) -> Vec<PathSegment> {
    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    let mut points = corners.iter().map(|(x, y)| {
        let (px, py) = ctm.apply_xy(*x, *y);
        Point::new(
            to_micro(px),
            to_micro(py),
        )
    });
    let first = points.next().expect("four corners");
    let mut segments = vec![PathSegment::MoveTo(first)];
    for point in points {
        segments.push(PathSegment::LineTo(point));
    }
    segments.push(PathSegment::Close);
    segments
}

pub(crate) fn unit_square_bbox(ctm: Matrix) -> Rect {
    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let (px, py) = ctm.apply_xy(x, y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Rect::new(
        to_micro(min_x),
        to_micro(min_y),
        to_micro(max_x),
        to_micro(max_y),
    )
}

/// The operand count each content operator consumes.  Variable-arity
/// operators (`sc`/`scn` and their stroking forms) take components plus an
/// optional pattern name, so only unknown names are diagnosed.
pub(crate) enum OperandArity {
    Fixed(usize, usize),
    Variable,
    Unknown,
}

pub(crate) fn operand_arity(operator: &str) -> OperandArity {
    let fixed = |min: usize, max: usize| OperandArity::Fixed(min, max);
    match operator {
        "q" | "Q" | "h" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" | "W"
        | "W*" | "BT" | "ET" | "T*" | "EMC" | "BX" | "EX" => fixed(0, 0),
        "w" | "J" | "j" | "M" | "gs" | "g" | "G" | "cs" | "CS" | "sh" | "Do" | "BMC" | "MP"
        | "Tc" | "Tw" | "Tz" | "TL" | "Ts" | "Tr" | "Tj" | "TJ" | "'" | "BI" | "i" | "ri" => {
            fixed(1, 1)
        }
        "Td" | "TD" | "d" | "BDC" | "DP" | "m" | "l" | "d0" | "Tf" => fixed(2, 2),
        "rg" | "RG" | "\"" => fixed(3, 3),
        "k" | "K" | "re" | "v" | "y" => fixed(4, 4),
        "c" | "cm" | "Tm" | "d1" => fixed(6, 6),
        "sc" | "scn" | "SC" | "SCN" => OperandArity::Variable,
        _ => OperandArity::Unknown,
    }
}

pub(crate) fn number(operands: &[Object], index: usize) -> Option<f64> {
    operands
        .get(index)
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
}

pub(crate) struct GlyphPen {
    pub(crate) matrix: Matrix,
    pub(crate) x_scale: f64,
    pub(crate) rise: f64,
    pub(crate) current: Option<(f32, f32)>,
    pub(crate) segments: Vec<PathSegment>,
}

impl GlyphPen {
    pub(crate) fn new(matrix: Matrix, x_scale: f64, rise: f64) -> Self {
        Self {
            matrix,
            x_scale,
            rise,
            current: None,
            segments: Vec::new(),
        }
    }

    pub(crate) fn point(&self, x: f32, y: f32) -> Point {
        let (x, y) = self
            .matrix
            .apply_xy(f64::from(x) * self.x_scale, f64::from(y) + self.rise);
        Point::new(
            to_micro(x),
            to_micro(y),
        )
    }

    pub(crate) fn line(&mut self, x: f32, y: f32) {
        self.segments.push(PathSegment::LineTo(self.point(x, y)));
        self.current = Some((x, y));
    }

    pub(crate) fn curve(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.segments.push(PathSegment::CubicTo {
            control1: self.point(cx0, cy0),
            control2: self.point(cx1, cy1),
            to: self.point(x, y),
        });
        self.current = Some((x, y));
    }
}

impl OutlinePen for GlyphPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.segments.push(PathSegment::MoveTo(self.point(x, y)));
        self.current = Some((x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.line(x, y);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (px, py) = self.current.unwrap_or((cx, cy));
        let c1x = px + 2.0 / 3.0 * (cx - px);
        let c1y = py + 2.0 / 3.0 * (cy - py);
        let c2x = x + 2.0 / 3.0 * (cx - x);
        let c2y = y + 2.0 / 3.0 * (cy - y);
        self.curve(c1x, c1y, c2x, c2y, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.curve(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.segments.push(PathSegment::Close);
    }
}

pub(crate) fn micro_point(x: f64, y: f64) -> Point {
    Point::new(
        to_micro(x),
        to_micro(y),
    )
}

pub(crate) fn circle_segments(cx: f64, cy: f64, radius: f64, clockwise: bool) -> Vec<PathSegment> {
    if radius <= 0.0 {
        return Vec::new();
    }
    let k = radius * 0.552_284_749_830_793_6;
    let anchors = [
        (cx + radius, cy),
        (cx, cy + radius),
        (cx - radius, cy),
        (cx, cy - radius),
    ];
    let controls = [
        ((cx + radius, cy + k), (cx + k, cy + radius)),
        ((cx - k, cy + radius), (cx - radius, cy + k)),
        ((cx - radius, cy - k), (cx - k, cy - radius)),
        ((cx + k, cy - radius), (cx + radius, cy - k)),
    ];
    let mut segments = Vec::with_capacity(6);
    segments.push(PathSegment::MoveTo(micro_point(anchors[0].0, anchors[0].1)));
    if clockwise {
        for index in (0..4).rev() {
            let (control1, control2) = controls[index];
            let end = anchors[index];
            segments.push(PathSegment::CubicTo {
                control1: micro_point(control2.0, control2.1),
                control2: micro_point(control1.0, control1.1),
                to: micro_point(end.0, end.1),
            });
        }
    } else {
        for index in 0..4 {
            let (control1, control2) = controls[index];
            let end = anchors[(index + 1) % 4];
            segments.push(PathSegment::CubicTo {
                control1: micro_point(control1.0, control1.1),
                control2: micro_point(control2.0, control2.1),
                to: micro_point(end.0, end.1),
            });
        }
    }
    segments.push(PathSegment::Close);
    segments
}

/// The page-space region where an axial/radial shading is defined when both
/// `/Extend` entries are false.  Outside this region the `/Background` colour
/// (or nothing) is painted.
pub(crate) fn shading_domain_segments(kind: &ShadingKind, matrix: Matrix) -> Option<Vec<PathSegment>> {
    match kind {
        ShadingKind::Axial { start, end } => {
            let (sx, sy) = matrix.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = matrix.apply_xy(f64::from(end[0]), f64::from(end[1]));
            let dx = ex - sx;
            let dy = ey - sy;
            let length = dx.hypot(dy);
            if length < 1e-9 {
                return None;
            }
            let nx = -dy / length;
            let ny = dx / length;
            let extent = 10_000.0;
            let points = [
                (sx + nx * extent, sy + ny * extent),
                (ex + nx * extent, ey + ny * extent),
                (ex - nx * extent, ey - ny * extent),
                (sx - nx * extent, sy - ny * extent),
            ];
            let mut segments = Vec::with_capacity(5);
            for (index, (x, y)) in points.iter().enumerate() {
                segments.push(if index == 0 {
                    PathSegment::MoveTo(micro_point(*x, *y))
                } else {
                    PathSegment::LineTo(micro_point(*x, *y))
                });
            }
            segments.push(PathSegment::Close);
            Some(segments)
        }
        ShadingKind::Radial {
            start,
            start_radius,
            end,
            end_radius,
        } => {
            let (sx, sy) = matrix.apply_xy(f64::from(start[0]), f64::from(start[1]));
            let (ex, ey) = matrix.apply_xy(f64::from(end[0]), f64::from(end[1]));
            let (ox, oy) = matrix.apply_xy(0.0, 0.0);
            let (ux, uy) = matrix.apply_xy(1.0, 0.0);
            let (vx, vy) = matrix.apply_xy(0.0, 1.0);
            let scale = ((ux - ox).hypot(uy - oy) + (vx - ox).hypot(vy - oy)) / 2.0;
            let mut segments = circle_segments(ex, ey, f64::from(*end_radius) * scale, true);
            segments.extend(circle_segments(
                sx,
                sy,
                f64::from(*start_radius) * scale,
                false,
            ));
            Some(segments)
        }
        ShadingKind::Sampled { .. } => None,
    }
}

pub(crate) fn fill_rect_op(rect: Rect, color: [f32; 4], blend: BlendMode) -> DrawOp {
    DrawOp::Path {
        segments: vec![
            PathSegment::MoveTo(Point::new(rect.left, rect.bottom)),
            PathSegment::LineTo(Point::new(rect.right, rect.bottom)),
            PathSegment::LineTo(Point::new(rect.right, rect.top)),
            PathSegment::LineTo(Point::new(rect.left, rect.top)),
            PathSegment::Close,
        ],
        bbox: rect,
        fill: Some(color),
        stroke: None,
        width: 0.0,
        stroke_style: None,
        even_odd: false,
        glyph: None,
        rect_aa: false,
        blend,
    }
}

pub(crate) fn transform_segments(segments: &mut [PathSegment], delta: Matrix) {
    let map = |point: Point| {
        let (x, y) = delta.apply_xy(point.x as f64 / 1_000_000.0, point.y as f64 / 1_000_000.0);
        Point::new(to_micro(x), to_micro(y))
    };
    for segment in segments {
        match segment {
            PathSegment::MoveTo(point) | PathSegment::LineTo(point) => *point = map(*point),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => {
                *control1 = map(*control1);
                *control2 = map(*control2);
                *to = map(*to);
            }
            PathSegment::Close => {}
        }
    }
}

pub(crate) fn path_bbox(segments: &[PathSegment]) -> Rect {
    let mut points = Vec::new();
    for segment in segments {
        match segment {
            PathSegment::MoveTo(point) | PathSegment::LineTo(point) => points.push(*point),
            PathSegment::CubicTo {
                control1,
                control2,
                to,
            } => {
                points.push(*control1);
                points.push(*control2);
                points.push(*to);
            }
            PathSegment::Close => {}
        }
    }
    let Some(first) = points.first() else {
        return Rect::ZERO;
    };
    let mut left = first.x;
    let mut right = first.x;
    let mut bottom = first.y;
    let mut top = first.y;
    for point in &points[1..] {
        left = left.min(point.x);
        right = right.max(point.x);
        bottom = bottom.min(point.y);
        top = top.max(point.y);
    }
    Rect::new(left, bottom, right, top)
}

pub(crate) fn matrix_from_operands(operands: &[Object]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        number(operands, 0)?,
        number(operands, 1)?,
        number(operands, 2)?,
        number(operands, 3)?,
        number(operands, 4)?,
        number(operands, 5)?,
    ))
}

#[inline]
pub(crate) fn transform_bbox(matrix: Matrix, left: f64, bottom: f64, right: f64, top: f64) -> Rect {
    // Axis-aligned transforms are the common case for text and page boxes.
    // The general path below applies the matrix to four corners; with b and c
    // zero the x/y ranges are independent and only two corners matter.
    if matrix.b == 0.0 && matrix.c == 0.0 {
        let x0 = matrix.a * left + matrix.e;
        let x1 = matrix.a * right + matrix.e;
        let y0 = matrix.d * bottom + matrix.f;
        let y1 = matrix.d * top + matrix.f;
        return Rect::new(
            to_micro(x0.min(x1)),
            to_micro(y0.min(y1)),
            to_micro(x0.max(x1)),
            to_micro(y0.max(y1)),
        );
    }
    let corners = [(left, bottom), (right, bottom), (left, top), (right, top)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let (px, py) = matrix.apply_xy(x, y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Rect::new(
        to_micro(min_x),
        to_micro(min_y),
        to_micro(max_x),
        to_micro(max_y),
    )
}
