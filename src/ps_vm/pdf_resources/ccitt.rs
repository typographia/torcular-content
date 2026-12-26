/// `CCITTFaxDecode` parameters (ISO 32000-1 7.4.6, Table 11).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CcittParams {
    pub k: i16,
    pub columns: u16,
    pub black_is_1: bool,
}

pub(super) fn decode_ccitt_raw_samples(
    data: &[u8],
    width: u32,
    height: u32,
    params: CcittParams,
    context: &str,
) -> Result<Vec<u8>, String> {
    let decoded_width = if params.columns != 0 {
        u32::from(params.columns)
    } else {
        width
    };
    if decoded_width != width {
        return Err(format!(
            "{context} CCITT /Columns {decoded_width} does not match width {width}"
        ));
    }
    if width == 0 || height == 0 || width > 65535 || height > 65535 {
        return Err(format!("{context} CCITT dimensions are invalid"));
    }
    let row_bytes = (width as usize).div_ceil(8);
    let total = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| format!("{context} CCITT dimensions overflow"))?;
    let mut out = vec![0xffu8; total];
    if params.k >= 0 {
        if params.k == 0 {
            decode_ccitt_g3_raw_samples(data, width as usize, height as usize, row_bytes, &mut out)
                .ok_or_else(|| format!("{context} CCITT Group 3 decode failed"))?;
        } else {
            decode_ccitt_g3_mixed_raw_samples(
                data,
                width as usize,
                height as usize,
                row_bytes,
                &mut out,
            )
            .ok_or_else(|| format!("{context} CCITT Group 3 2D decode failed"))?;
        }
    } else {
        let mut row_index = 0usize;
        let mut line = |transitions: &[u16]| {
            if row_index >= height as usize {
                return;
            }
            paint_ccitt_raw_row(
                &mut out[row_index * row_bytes..(row_index + 1) * row_bytes],
                width as usize,
                transitions,
            );
            row_index += 1;
        };
        fax::decoder::decode_g4(
            data.iter().copied(),
            width as u16,
            Some(height as u16),
            &mut line,
        )
        .ok_or_else(|| format!("{context} CCITT decode failed"))?;
    }
    if params.black_is_1 {
        for byte in &mut out {
            *byte = !*byte;
        }
    }
    Ok(out)
}

fn paint_ccitt_raw_row(row: &mut [u8], width: usize, transitions: &[u16]) {
    let mut black = false;
    let mut start = 0usize;
    for &position in transitions {
        let position = usize::from(position).min(width);
        if black {
            for bit in start..position {
                row[bit / 8] &= !(1 << (7 - bit % 8));
            }
        }
        black = !black;
        start = position;
    }
    if black {
        for bit in start..width {
            row[bit / 8] &= !(1 << (7 - bit % 8));
        }
    }
}

/// Decodes one-dimensional Group 3 rows (T.4 1D, `/K 0`) into packed PDF
/// samples.  EOL-framed rows and bare width-delimited rows are both handled;
/// trailing padding bytes keep the run-code lookahead satisfied at stream end.
fn decode_ccitt_g3_raw_samples(
    data: &[u8],
    width: usize,
    height: usize,
    row_bytes: usize,
    out: &mut [u8],
) -> Option<()> {
    use fax::BitReader as _;
    if data.is_empty() {
        return None;
    }
    let input = data
        .iter()
        .copied()
        .chain(std::iter::repeat(0u8).take(2))
        .map(Ok::<u8, std::convert::Infallible>);
    let mut reader = fax::ByteReader::new(input).ok()?;
    let eol_framed = reader.peek(12) == Some(1);
    if eol_framed {
        reader.consume(12).ok()?;
    }
    let mut transitions: Vec<u16> = Vec::new();
    for row_index in 0..height {
        if reader.peek(1).is_none() {
            return Some(());
        }
        transitions.clear();
        let mut x = 0usize;
        let mut black = false;
        let mut codes = 0usize;
        while x < width {
            let mut run = 0u32;
            loop {
                let part = if black {
                    fax::maps::black::decode(&mut reader)?
                } else {
                    fax::maps::white::decode(&mut reader)?
                };
                run = run.saturating_add(u32::from(part));
                if part < 64 {
                    break;
                }
            }
            x = x.saturating_add(run as usize);
            transitions.push(x.min(width) as u16);
            black = !black;
            codes += 1;
            if codes > width + 16 {
                return None;
            }
        }
        paint_ccitt_raw_row(
            &mut out[row_index * row_bytes..(row_index + 1) * row_bytes],
            width,
            &transitions,
        );
        if row_index + 1 < height && eol_framed {
            let mut fill = 0usize;
            while reader.peek(12) != Some(1) {
                if reader.peek(1) == Some(0) && fill < 16 {
                    reader.consume(1).ok()?;
                    fill += 1;
                } else {
                    return None;
                }
            }
            reader.consume(12).ok()?;
        }
    }
    Some(())
}

struct CcittTransitions<'a> {
    edges: &'a [u16],
    pos: usize,
}

impl<'a> CcittTransitions<'a> {
    fn new(edges: &'a [u16]) -> Self {
        Self { edges, pos: 0 }
    }

    fn seek_back(&mut self, start: u16) {
        self.pos = self.pos.min(self.edges.len().saturating_sub(1));
        while self.pos > 0 && start < self.edges[self.pos - 1] {
            self.pos -= 1;
        }
    }

    fn next_color(&mut self, start: u16, color: fax::Color, start_of_row: bool) -> Option<u16> {
        if start_of_row {
            if color == fax::Color::Black {
                self.pos = 1;
                return self.edges.first().copied();
            }
            self.pos = 2;
            return self.edges.get(1).copied();
        }
        while self.pos < self.edges.len() {
            if self.edges[self.pos] <= start {
                self.pos += 1;
                continue;
            }
            if (self.pos % 2 == 0) != (color == fax::Color::Black) {
                self.pos += 1;
            }
            break;
        }
        if self.pos < self.edges.len() {
            let value = self.edges[self.pos];
            self.pos += 1;
            Some(value)
        } else {
            None
        }
    }

    fn next(&mut self) -> Option<u16> {
        let value = self.edges.get(self.pos).copied();
        if value.is_some() {
            self.pos += 1;
        }
        value
    }
}

fn ccitt_colored_run(reader: &mut impl fax::BitReader, color: fax::Color) -> Option<u16> {
    let mut total = 0u32;
    loop {
        let part = match color {
            fax::Color::Black => fax::maps::black::decode(reader)?,
            fax::Color::White => fax::maps::white::decode(reader)?,
        };
        total = total.saturating_add(u32::from(part));
        if part < 64 {
            return Some(total.min(u32::from(u16::MAX)) as u16);
        }
    }
}

/// Decodes mixed one-/two-dimensional Group 3 (`/K > 0`) into packed PDF
/// samples.  Each line starts with an EOL code followed by a tag bit
/// (1 = 1D T.4 run codes, 0 = 2D codes against the previous line).
fn decode_ccitt_g3_mixed_raw_samples(
    data: &[u8],
    width: usize,
    height: usize,
    row_bytes: usize,
    out: &mut [u8],
) -> Option<()> {
    use fax::BitReader as _;
    if data.is_empty() {
        return None;
    }
    let input = data
        .iter()
        .copied()
        .chain(std::iter::repeat(0u8).take(2))
        .map(Ok::<u8, std::convert::Infallible>);
    let mut reader = fax::ByteReader::new(input).ok()?;
    let mut reference: Vec<u16> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    for row_index in 0..height {
        let mut eol_fill = 0usize;
        while reader.peek(12) != Some(1) {
            if reader.peek(1) == Some(0) && eol_fill < 64 {
                reader.consume(1).ok()?;
                eol_fill += 1;
            } else {
                return None;
            }
        }
        reader.consume(12).ok()?;
        if reader.peek(12) == Some(1) {
            return Some(());
        }
        let tag = reader.peek(1)?;
        reader.consume(1).ok()?;
        current.clear();
        if tag == 1 {
            let mut x = 0usize;
            let mut black = false;
            let mut codes = 0usize;
            while x < width {
                let mut run = 0u32;
                loop {
                    let part = if black {
                        fax::maps::black::decode(&mut reader)?
                    } else {
                        fax::maps::white::decode(&mut reader)?
                    };
                    run = run.saturating_add(u32::from(part));
                    if part < 64 {
                        break;
                    }
                }
                x = x.saturating_add(run as usize);
                current.push(x.min(width) as u16);
                black = !black;
                codes += 1;
                if codes > width + 16 {
                    return None;
                }
            }
        } else {
            let mut transitions = CcittTransitions::new(&reference);
            let mut a0 = 0u16;
            let mut color = fax::Color::White;
            let mut start_of_row = true;
            loop {
                let mode = fax::maps::mode::decode(&mut reader)?;
                match mode {
                    fax::maps::Mode::Pass => {
                        if start_of_row && color == fax::Color::White {
                            transitions.pos += 1;
                        } else {
                            transitions.next_color(a0, !color, false)?;
                        }
                        if let Some(b2) = transitions.next() {
                            a0 = b2;
                        }
                    }
                    fax::maps::Mode::Vertical(delta) => {
                        let b1 = transitions
                            .next_color(a0, !color, start_of_row)
                            .unwrap_or(width as u16);
                        let a1 = i32::from(b1) + i32::from(delta);
                        if a1 < 0 {
                            return None;
                        }
                        let a1 = a1 as u16;
                        if usize::from(a1) >= width {
                            break;
                        }
                        current.push(a1);
                        color = !color;
                        a0 = a1;
                        if delta < 0 {
                            transitions.seek_back(a0);
                        }
                    }
                    fax::maps::Mode::Horizontal => {
                        let a0a1 = ccitt_colored_run(&mut reader, color)?;
                        let a1a2 = ccitt_colored_run(&mut reader, !color)?;
                        let a1 = a0.saturating_add(a0a1);
                        let a2 = a1.saturating_add(a1a2);
                        current.push(a1);
                        if usize::from(a2) >= width {
                            break;
                        }
                        current.push(a2);
                        a0 = a2;
                    }
                    fax::maps::Mode::Extension => return None,
                    fax::maps::Mode::EOF => return Some(()),
                }
                start_of_row = false;
                if usize::from(a0) >= width {
                    break;
                }
            }
        }
        paint_ccitt_raw_row(
            &mut out[row_index * row_bytes..(row_index + 1) * row_bytes],
            width,
            &current,
        );
        std::mem::swap(&mut reference, &mut current);
    }
    Some(())
}
