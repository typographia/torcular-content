//! Rich-text (/RV) appearance generation for text fields.
//!
//! Acrobat stores a text field's rich value as a small XHTML fragment
//! (`<body><p>..</p></body>` with <b>/<i>/<span style>).  When a field has no
//! /AP, drawing the plain /V loses the styling; this module parses the subset
//! Acrobat writes and emits a form content stream using the standard
//! Helvetica family.

/// One styled run of rich text.
#[derive(Clone, Debug, PartialEq)]
pub struct RichRun {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub color: [f32; 3],
    pub size: f32,
}

#[derive(Clone, Copy)]
struct Style {
    bold: bool,
    italic: bool,
    color: [f32; 3],
    size: Option<f32>,
}

/// Parses the rich-text subset; newlines mark paragraph/line breaks.
pub fn parse_rich_text(xml: &str, base_size: f32, base_color: [f32; 3]) -> Vec<RichRun> {
    let base = Style {
        bold: false,
        italic: false,
        color: base_color,
        size: None,
    };
    let mut stack = vec![base];
    let mut runs: Vec<RichRun> = Vec::new();
    let mut text = String::new();
    let mut index = 0;
    let bytes = xml.as_bytes();
    while index < bytes.len() {
        if bytes[index] == b'<' {
            if let Some(offset) = xml[index..].find('>') {
                flush(
                    &mut runs,
                    &mut text,
                    *stack.last().unwrap_or(&base),
                    base_size,
                );
                let raw = &xml[index + 1..index + offset];
                let closing = raw.starts_with('/');
                let mut name = raw
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                let self_closing = raw.ends_with('/') || name == "br";
                match name.as_str() {
                    "br" => text.push('\n'),
                    "p" | "div" if closing => text.push('\n'),
                    "p" | "div" => {}
                    "b" | "strong" | "i" | "em" | "u" | "span" | "font" => {
                        if closing {
                            if stack.len() > 1 {
                                stack.pop();
                            }
                        } else {
                            let mut style = *stack.last().unwrap_or(&base);
                            match name.as_str() {
                                "b" | "strong" => style.bold = true,
                                "i" | "em" => style.italic = true,
                                _ => {}
                            }
                            if let Some(value) = attribute(raw, "style") {
                                apply_style(&value, &mut style);
                            }
                            if let Some(value) = attribute(raw, "color") {
                                if let Some(color) = parse_color(&value) {
                                    style.color = color;
                                }
                            }
                            if let Some(value) = attribute(raw, "size") {
                                if let Ok(size) = value.trim_end_matches("pt").parse::<f32>() {
                                    style.size = Some(size);
                                }
                            }
                            if !self_closing {
                                stack.push(style);
                            }
                        }
                    }
                    _ => {}
                }
                index += offset + 1;
                continue;
            }
            break;
        }
        if bytes[index] == b'&' {
            if let Some(end) = xml[index..].find(';') {
                let entity = &xml[index + 1..index + end];
                if let Some(character) = decode_entity(entity) {
                    text.push(character);
                    index += end + 1;
                    continue;
                }
            }
        }
        let character = xml[index..].chars().next().unwrap_or('\u{fffd}');
        text.push(character);
        index += character.len_utf8();
    }
    flush(
        &mut runs,
        &mut text,
        *stack.last().unwrap_or(&base),
        base_size,
    );
    runs
}

fn flush(runs: &mut Vec<RichRun>, text: &mut String, style: Style, base_size: f32) {
    if text.is_empty() {
        return;
    }
    runs.push(RichRun {
        text: std::mem::take(text),
        bold: style.bold,
        italic: style.italic,
        color: style.color,
        size: style.size.unwrap_or(base_size),
    });
}

fn attribute(raw: &str, name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let needle = format!("{name}=");
    let position = lower.find(&needle)? + needle.len();
    let rest = &raw[position..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = rest[1..].find(quote)? + 1;
    Some(rest[1..end].to_string())
}

fn apply_style(value: &str, style: &mut Style) {
    for part in value.split(';') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "font-weight" if value.trim() == "bold" || value.trim() == "700" => style.bold = true,
            "font-style" if value.trim() == "italic" => style.italic = true,
            "color" => {
                if let Some(color) = parse_color(value.trim()) {
                    style.color = color;
                }
            }
            "font-size" => {
                if let Ok(size) = value.trim().trim_end_matches("pt").parse::<f32>() {
                    style.size = Some(size);
                }
            }
            _ => {}
        }
    }
}

fn parse_color(value: &str) -> Option<[f32; 3]> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let channel = |at: usize| {
            u8::from_str_radix(&hex[at..at + 2], 16)
                .ok()
                .map(|v| f32::from(v) / 255.0)
        };
        return Some([channel(0)?, channel(2)?, channel(4)?]);
    }
    None
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        other if other.starts_with("#x") || other.starts_with("#X") => {
            u32::from_str_radix(&other[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        other if other.starts_with('#') => other[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Font resource name for a style: F1 regular, F2 bold, F3 italic, F4 both.
pub fn font_resource(bold: bool, italic: bool) -> &'static str {
    match (bold, italic) {
        (false, false) => "F1",
        (true, false) => "F2",
        (false, true) => "F3",
        (true, true) => "F4",
    }
}

/// Builds the appearance content stream for `runs`, wrapped to `width`.
pub fn generate_content(runs: &[RichRun], width: f32, height: f32, align: u8) -> Vec<u8> {
    let mut content = String::new();
    content.push_str("q\n");
    let mut y = height - 2.0;
    let mut line: Vec<(usize, String)> = Vec::new(); // run index, text chunk
    let mut line_width = 0.0f32;
    let line_height = |size: f32| size * 1.2;
    let mut flush_line = |line: &mut Vec<(usize, String)>, y: &mut f32, content: &mut String| {
        if line.is_empty() {
            return;
        }
        let total: f32 = line
            .iter()
            .map(|(index, chunk)| estimated_width(&runs[*index], chunk))
            .sum();
        let x = match align {
            1 => ((width - total) / 2.0).max(2.0),
            2 => (width - total - 2.0).max(2.0),
            _ => 2.0,
        };
        let size = line
            .first()
            .map(|(index, _)| runs[*index].size)
            .unwrap_or(12.0);
        *y -= line_height(size);
        content.push_str(&format!("BT\n1 0 0 1 {x:.2} {:.2} Tm\n", *y));
        let mut current = ("", [0.0f32; 3]);
        for (index, chunk) in line.iter() {
            let run = &runs[*index];
            let font = font_resource(run.bold, run.italic);
            if current.0 != font || current.1 != run.color {
                content.push_str(&format!("/{font} {:.2} Tf\n", run.size));
                content.push_str(&format!(
                    "{:.3} {:.3} {:.3} rg\n",
                    run.color[0], run.color[1], run.color[2]
                ));
                current = (font, run.color);
            }
            content.push_str(&format!(
                "({}) Tj\n",
                crate::appearance::escape_literal(chunk)
            ));
        }
        content.push_str("ET\n");
        line.clear();
    };
    for (index, run) in runs.iter().enumerate() {
        for chunk in run.text.split_inclusive('\n') {
            let newline = chunk.ends_with('\n');
            let piece = chunk.trim_end_matches('\n');
            if !piece.is_empty() {
                let advance = estimated_width(run, piece);
                if line_width + advance > width - 4.0 && !line.is_empty() {
                    flush_line(&mut line, &mut y, &mut content);
                    line_width = 0.0;
                }
                line.push((index, piece.to_string()));
                line_width += advance;
            }
            if newline {
                flush_line(&mut line, &mut y, &mut content);
                line_width = 0.0;
            }
        }
    }
    flush_line(&mut line, &mut y, &mut content);
    content.push_str("Q\n");
    content.into_bytes()
}

fn estimated_width(run: &RichRun, text: &str) -> f32 {
    let factor = if run.bold { 0.56 } else { 0.5 };
    text.chars().count() as f32 * run.size * factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bold_italic_and_colour_and_draws_them() {
        let runs = parse_rich_text(
            "<body><p><b>Bold</b> plain <span style=\"color:#ff0000;font-size:18pt\">red
</span></p></body>",
            12.0,
            [0.0, 0.0, 0.0],
        );
        assert!(runs.iter().any(|run| run.bold && run.text == "Bold"));
        let red = runs.iter().find(|run| run.color[0] > 0.9).expect("red run");
        assert_eq!(red.size, 18.0);
        let content = String::from_utf8(generate_content(&runs, 200.0, 100.0, 0)).unwrap();
        assert!(content.contains("/F2 12.00 Tf"), "{content}");
        assert!(content.contains("1.000 0.000 0.000 rg"), "{content}");
        assert!(content.contains("(Bold) Tj"), "{content}");
    }
}
