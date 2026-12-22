//! Text-object byte spans in a content stream (the surgery map).
//!
//! The translation writer clones a page and removes its text operators from
//! the cloned content stream (ISO 32000-2 §7.8.2, §9.4).  To splice the bytes
//! it needs the byte ranges of the `BT … ET` text objects, which
//! [`Content::decode`](torcular_syntax's lopdf content parser) does not carry.
//! This module re-lexes the decoded stream bytes and records those ranges,
//! tolerantly: bytes it cannot make sense of are left in place rather than
//! failing the scan.
//!
//! The scanner is deliberately independent of the interpreter — it reads raw
//! bytes with no font or state tracking — so it stays cheap enough to run
//! once per page at translation time, and it never reports a text object the
//! byte-level view does not have.  Inline images (`BI … ID … EI`, §7.3.9) are
//! skipped as opaque data because their bytes routinely contain `BT`/`ET`
//! sequences that are not operators.

/// Byte spans of the text objects (and hazards) found in one content stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextSpans {
    /// Byte ranges of whole `BT … ET` text objects, in stream order.
    /// Ranges start at the `BT` keyword and end after the `ET` keyword.
    /// Report-only since the op-level surgery: the splice removes the
    /// operator spans inside (real generators set fill colours, draw rule
    /// rectangles and open/save graphics state *inside* text objects —
    /// pdfium executes those, so removing the whole object deletes live
    /// graphics; a LaTeX table header sets the next row-band gray just
    /// before `ET`).
    pub objects: Vec<std::ops::Range<usize>>,
    /// Byte ranges of the text operators inside `BT … ET` objects
    /// (`Tf Td TD Tm T* TL Tc Tw Tz Ts Tr Tj TJ ' "`), in stream order.
    /// This is what the surgery removes: the text goes, every non-text
    /// operator in the object (colour, path, `q/Q`, `cm`, inline images
    /// aside) stays exactly where the producer put it.
    pub op_spans: Vec<std::ops::Range<usize>>,
    /// Byte ranges of inline-image data (from `ID` to `EI`), in stream order.
    pub inline_images: Vec<std::ops::Range<usize>>,
    /// Text-showing operators found outside any text object (`Tj`, `TJ`,
    /// `'`, `"`).  Legal streams have none; a few writers emit them anyway
    /// and the surgery leaves them alone rather than guessing their state.
    pub stray_show_ops: Vec<std::ops::Range<usize>>,
    /// Text objects that directly contain an inline image.  Removing the
    /// whole object would lose the image, so the surgery reports them and
    /// keeps the object; the text-show operators *inside* such an object
    /// are listed separately in [`Self::inline_object_show_ops`] so the
    /// surgery can strip the text while keeping the image.
    pub objects_with_inline: Vec<std::ops::Range<usize>>,
    /// Show-operator ranges inside objects that carry an inline image.
    /// Disjoint from [`Self::objects`] (those objects stay whole).
    pub inline_object_show_ops: Vec<std::ops::Range<usize>>,
    /// Inline images whose `EI` terminator could not be located; their data
    /// runs to the end of the stream.
    pub ambiguous_images: usize,
}

/// One `/P <</MCID m>> BDC … EMC` pair in a decoded content stream.
///
/// ISO 32000-1 §14.8.4.4 keys a content sequence by an MCID unique within
/// the page's concatenated streams.  A translation that reuses an MCID must
/// remove the emptied source pair first; these byte ranges make that splice
/// possible without touching any other marked content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkedContentSpan {
    pub mcid: u32,
    /// Operands through the `BDC` keyword.
    pub begin: std::ops::Range<usize>,
    /// The matching `EMC` keyword.
    pub end: std::ops::Range<usize>,
}

impl TextSpans {
    /// True when the stream has no text to remove.
    pub fn is_empty(&self) -> bool {
        self.op_spans.is_empty()
            && self.stray_show_ops.is_empty()
            && self.inline_object_show_ops.is_empty()
    }

    /// The removed bytes under the op-level surgery: the text-operator
    /// spans inside text objects (before any replacement text is appended).
    pub fn removed_bytes(&self) -> usize {
        self.op_spans.iter().map(|range| range.len()).sum()
    }
}

fn is_white(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x00 | 0x0C)
}

/// True when the byte at `index` is preceded by an odd number of
/// backslashes (an escape sequence reaches it).
fn is_escaped(data: &[u8], index: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = index;
    while i > 0 && data[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

/// From the start of an operator keyword, walks back over its operands:
/// literal/hex strings, `[ … ]` arrays, names and numbers.  The removal
/// spans must carry the operands — removing a bare keyword leaves operand
/// dust that every interpreter then re-associates with the NEXT operator
/// (a CLCE table band's `0.925 g` survived the splice but the leftover
/// `Tf`/`Td` operands before it made pdfium and muPDF disagree on what the
/// following `re f` should fill).  A bare-letter token (a keyword like
/// `BT`) is not an operand: the walk stops there.
fn operand_start(data: &[u8], keyword_at: usize, count: usize) -> usize {
    let mut at = keyword_at;
    for _ in 0..count {
        let consumed = at;
        while at > 0 && is_white(data[at - 1]) {
            at -= 1;
        }
        if at == 0 {
            return keyword_at;
        }
        match data[at - 1] {
            b')' => {
                // Literal string: back to the matching `(` (§7.3.4.2).
                // Parens inside the string — escaped or balanced — are
                // content; only unescaped depth-0 openers terminate.
                let mut depth = 1usize;
                let mut i = at - 1;
                while i > 0 {
                    i -= 1;
                    let c = data[i];
                    if c == b')' && !is_escaped(data, i) {
                        depth += 1;
                    } else if c == b'(' && !is_escaped(data, i) {
                        depth -= 1;
                        if depth == 0 {
                            at = i;
                            break;
                        }
                    }
                }
            }
            b'>' => {
                // Hex string: back to the matching `<`.
                let mut i = at - 1;
                while i > 0 {
                    i -= 1;
                    if data[i] == b'<' {
                        at = i;
                        break;
                    }
                }
            }
            b']' => {
                // Array: back to the matching `[`, skipping string
                // literals.  TJ arrays are full of citation strings like
                // `([1][2])` whose brackets are content, not structure —
                // counting them corrupts the removal span and leaves a
                // dangling `(` that swallows the rest of the stream in
                // the interpreter (a whole clone page went glyph-less
                // this way on an Elsevier cover).
                let mut depth = 1usize;
                let mut in_string = false;
                let mut i = at - 1;
                while i > 0 {
                    i -= 1;
                    let c = data[i];
                    if in_string {
                        if c == b'(' && !is_escaped(data, i) {
                            // String opener (backwards): string ends.
                            in_string = false;
                        }
                    } else if c == b')' && !is_escaped(data, i) {
                        // String closer (backwards): entering a string.
                        in_string = true;
                    } else if c == b']' {
                        depth += 1;
                    } else if c == b'[' {
                        depth -= 1;
                        if depth == 0 {
                            at = i;
                            break;
                        }
                    }
                }
            }
            c if !is_delimiter(c) => {
                // One token of non-delimiter bytes: a number or a name.
                // Walk back to the token start, extend over a leading `/`,
                // then classify — bare letters would be a keyword, which is
                // not an operand.
                let mut i = at - 1;
                while i > 0 && !is_delimiter(data[i - 1]) {
                    i -= 1;
                }
                let mut start = i;
                if start > 0 && data[start - 1] == b'/' {
                    start -= 1;
                }
                let is_number = data[start..at]
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.'));
                let is_name = data[start] == b'/';
                if !is_number && !is_name {
                    // A bare-letter token is a keyword, not an operand:
                    // keep the operands already consumed.
                    at = consumed;
                    break;
                }
                at = start;
            }
            _ => {
                at = consumed;
                break;
            }
        }
    }
    at
}

fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    ) || is_white(b)
}

/// Lexes one already-decoded content stream and reports its text-object byte
/// spans.  The stream must be the decoded (`get_plain_content`) bytes, not
/// the encoded file bytes.
pub fn scan_text_spans(data: &[u8]) -> TextSpans {
    let mut spans = TextSpans::default();
    let mut at = 0usize;
    // Start of the current text object; `None` outside `BT … ET`.
    let mut text_start: Option<usize> = None;
    // Whether the current text object has seen an inline image.
    let mut text_inline = false;
    let mut in_inline = false;

    while at < data.len() {
        let b = data[at];
        if is_white(b) {
            at += 1;
            continue;
        }
        if b == b'%' {
            // Comment: to the end of line (§7.2.3).
            while at < data.len() && data[at] != b'\r' && data[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        match b {
            b'(' => {
                at = skip_literal_string(data, at);
            }
            b'<' if data.get(at + 1) == Some(&b'<') => {
                at += 2;
            }
            b'<' => {
                at = skip_hex_string(data, at);
            }
            b'\\' => {
                // A bare escape outside any other token: skip both bytes so
                // a following keyword byte cannot be misread.
                at = (at + 2).min(data.len());
            }
            _ if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' => {
                let word_start = at;
                at = skip_name(data, at);
                let word = &data[word_start..at];
                if in_inline {
                    continue;
                }
                match word {
                    b"BT" => {
                        if text_start.is_none() {
                            text_start = Some(word_start);
                            text_inline = false;
                        }
                    }
                    b"ET" => {
                        if let Some(start) = text_start.take() {
                            if text_inline {
                                spans.objects_with_inline.push(start..at);
                            } else {
                                spans.objects.push(start..at);
                            }
                        }
                    }
                    b"BI" => {
                        // Inline image starts: the dictionary follows until
                        // `ID`, then binary data until `EI`.
                        if text_start.is_some() {
                            text_inline = true;
                        }
                        if let Some((data_start, dict_end)) = find_inline_id(data, at) {
                            match find_inline_end(data, data_start) {
                                Some(end) => {
                                    spans.inline_images.push(data_start..end);
                                    at = end;
                                }
                                None => {
                                    spans.inline_images.push(data_start..data.len());
                                    spans.ambiguous_images += 1;
                                    // Data runs to the end of the stream.
                                    if text_start.is_some() {
                                        // The text object never closes
                                        // cleanly; close it here.
                                        let start = text_start.take().unwrap_or(word_start);
                                        if text_inline {
                                            spans.objects_with_inline.push(start..data.len());
                                        } else {
                                            spans.objects.push(start..data.len());
                                        }
                                    }
                                    return spans;
                                }
                            }
                            at = at.max(dict_end);
                        }
                    }
                    b"ID" | b"EI" => {
                        // Bare `ID`/`EI` outside a `BI`: malformed; ignore.
                    }
                    b"Tj" | b"TJ" | b"'" | b"\"" => {
                        // Show operators take their string/array operand
                        // with them: the "no source text bytes on the
                        // clone" invariant is checked at the byte level,
                        // and a leftover operand would defeat it.
                        let span = operand_start(data, word_start, 1)..at;
                        if text_start.is_none() {
                            spans.stray_show_ops.push(span);
                        } else if text_inline {
                            // Inside an object that also carries an inline
                            // image: the object stays, its text goes.
                            spans.inline_object_show_ops.push(span);
                        } else {
                            spans.op_spans.push(span);
                        }
                    }
                    b"\"" => {
                        // `"` takes a string plus two numeric operands.
                        let span = operand_start(data, word_start, 3)..at;
                        if text_start.is_none() {
                            spans.stray_show_ops.push(span);
                        } else if text_inline {
                            spans.inline_object_show_ops.push(span);
                        } else {
                            spans.op_spans.push(span);
                        }
                    }
                    // Text-state and text-positioning operators inside a
                    // text object go with the text, operands included —
                    // keyword-only removal leaves operand dust that the
                    // interpreter re-associates with the next operator.
                    // Colour, path and graphics-state operators
                    // (`g rg sc scn q Q cm re …`) are deliberately NOT
                    // listed: real producers set the next table row-band's
                    // fill colour right before `ET`, and pdfium honours it
                    // — removing those deletes live graphics from the clone.
                    b"Tf" => {
                        if text_start.is_some() {
                            spans.op_spans.push(operand_start(data, word_start, 2)..at);
                        }
                    }
                    b"Td" | b"TD" | b"T*" => {
                        if text_start.is_some() {
                            spans.op_spans.push(operand_start(data, word_start, 2)..at);
                        }
                    }
                    b"Tm" => {
                        if text_start.is_some() {
                            spans.op_spans.push(operand_start(data, word_start, 6)..at);
                        }
                    }
                    b"TL" | b"Tc" | b"Tw" | b"Tz" | b"Ts" | b"Tr" => {
                        if text_start.is_some() {
                            spans.op_spans.push(operand_start(data, word_start, 1)..at);
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                // Numbers, delimiters, names, anything else: one byte step.
                // `/Name` and `#`-escaped names are skipped byte-wise, which
                // cannot hide a keyword because keywords are plain ASCII
                // letters separated from operands by whitespace.
                if b == b'/' {
                    at = skip_name(data, at);
                } else {
                    at += 1;
                }
            }
        }
    }

    // An unterminated text object: keep the span to the end so the surgery
    // removes what was opened (matching how a tolerant interpreter stops).
    if let Some(start) = text_start {
        if text_inline {
            spans.objects_with_inline.push(start..data.len());
        } else {
            spans.objects.push(start..data.len());
        }
    }
    spans
}

/// Finds the integer value of `/MCID` in a BDC property dictionary (or any
/// operand slice).  A name such as `/MCIDish` is not a match, and a negative
/// or overflowing value is ignored — a conservative scanner never invents a
/// tag from malformed bytes.
fn dict_mcid(data: &[u8]) -> Option<u32> {
    let mut at = 0usize;
    while at + 5 <= data.len() {
        if data[at] == b'/'
            && &data[at + 1..at + 5] == b"MCID"
            && (at + 5 == data.len() || is_delimiter(data[at + 5]))
        {
            let mut cursor = at + 5;
            while cursor < data.len() && is_white(data[cursor]) {
                cursor += 1;
            }
            let start = cursor;
            if cursor < data.len() && matches!(data[cursor], b'+' | b'-') {
                cursor += 1;
            }
            while cursor < data.len() && data[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor > start {
                if let Ok(text) = std::str::from_utf8(&data[start..cursor]) {
                    if let Ok(value) = text.parse::<i64>() {
                        if value >= 0 {
                            return u32::try_from(value).ok();
                        }
                    }
                }
            }
        }
        at += 1;
    }
    None
}

/// Lexes one decoded content stream and reports the MCID-bearing
/// `BDC … EMC` pairs with their byte ranges.  Untagged `BMC` sequences are
/// tracked only to keep `EMC` matching balanced.  Inline-image bytes are
/// skipped as opaque, exactly as in [`scan_text_spans`].
pub fn scan_marked_content_spans(data: &[u8]) -> Vec<MarkedContentSpan> {
    struct Open {
        begin: std::ops::Range<usize>,
        mcid: Option<u32>,
    }
    let mut stack: Vec<Open> = Vec::new();
    let mut spans = Vec::new();
    let mut at = 0usize;
    // Starts of the operand tokens since the previous operator keyword.
    // Tracking them while lexing handles `<< … >>` properly; the generic
    // backward `operand_start` walk stops at the inner `<` of a dictionary.
    let mut operands: Vec<usize> = Vec::new();

    while at < data.len() {
        let b = data[at];
        if is_white(b) {
            at += 1;
            continue;
        }
        if b == b'%' {
            while at < data.len() && data[at] != b'\r' && data[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        match b {
            b'(' => {
                let token = at;
                at = skip_literal_string(data, at);
                operands.push(token);
            }
            b'<' if data.get(at + 1) == Some(&b'<') => {
                let token = at;
                at = skip_dictionary(data, at);
                operands.push(token);
            }
            b'<' => {
                let token = at;
                at = skip_hex_string(data, at);
                operands.push(token);
            }
            b'\\' => at = (at + 2).min(data.len()),
            b'/' => {
                let token = at;
                at = skip_name(data, at);
                operands.push(token);
            }
            _ if b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.') => {
                let token = at;
                at += 1;
                while at < data.len() && !is_delimiter(data[at]) && !matches!(data[at], b'+' | b'-')
                {
                    at += 1;
                }
                operands.push(token);
            }
            _ if b.is_ascii_alphabetic() => {
                let start = at;
                at = skip_name(data, at);
                match &data[start..at] {
                    b"BDC" => {
                        // The tag name is the first operand; the property
                        // dictionary/name carries the MCID.
                        let begin = operands.first().copied().unwrap_or(start);
                        let mcid = dict_mcid(&data[begin..start]);
                        stack.push(Open {
                            begin: begin..at,
                            mcid,
                        });
                    }
                    b"BMC" => stack.push(Open {
                        begin: start..at,
                        mcid: None,
                    }),
                    b"EMC" => {
                        if let Some(open) = stack.pop() {
                            if let Some(mcid) = open.mcid {
                                spans.push(MarkedContentSpan {
                                    mcid,
                                    begin: open.begin,
                                    end: start..at,
                                });
                            }
                        }
                    }
                    b"BI" => {
                        if let Some((data_start, _)) = find_inline_id(data, at) {
                            match find_inline_end(data, data_start) {
                                Some(end) => at = end,
                                None => return spans,
                            }
                        }
                    }
                    _ => {}
                }
                operands.clear();
            }
            _ => at += 1,
        }
    }
    spans
}

/// Skips a `<< … >>` dictionary as one balanced operand, ignoring strings and
/// hex strings inside it (§7.3.7).
fn skip_dictionary(data: &[u8], start: usize) -> usize {
    let mut at = start + 2;
    let mut depth = 1usize;
    while at < data.len() {
        match data[at] {
            b'<' if data.get(at + 1) == Some(&b'<') => {
                depth += 1;
                at += 2;
            }
            b'>' if data.get(at + 1) == Some(&b'>') => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return at;
                }
            }
            b'(' => at = skip_literal_string(data, at),
            b'<' => at = skip_hex_string(data, at),
            _ => at += 1,
        }
    }
    data.len()
}

/// Skips a literal string starting at its `(`, returning the byte after the
/// matching `)`.  Handles nesting and `\` escapes (§7.3.4.2).
fn skip_literal_string(data: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    let mut depth = 1usize;
    while at < data.len() {
        match data[at] {
            b'\\' => at += 2,
            b'(' => {
                depth += 1;
                at += 1;
            }
            b')' => {
                depth -= 1;
                at += 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => at += 1,
        }
    }
    data.len()
}

/// Skips a hex string starting at its `<` (not `<<`), returning the byte
/// after the closing `>`.
fn skip_hex_string(data: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    while at < data.len() {
        if data[at] == b'>' {
            return at + 1;
        }
        at += 1;
    }
    data.len()
}

/// Skips a name starting at its `/`, returning the byte after it (§7.3.5).
fn skip_name(data: &[u8], start: usize) -> usize {
    let mut at = start;
    if data.get(at) == Some(&b'/') {
        at += 1;
    }
    while at < data.len() && !is_delimiter(data[at]) {
        // `#xx` escapes are two hex digits; both are regular name bytes, so
        // the delimiter check alone walks them correctly.
        at += 1;
    }
    at
}

/// From a `BI` keyword, walks the image dictionary to its `ID` keyword.
/// Returns `(data_start, bytes_consumed)` — the first byte after `ID` and
/// how far the walk reached — or `None` when the stream ends first.
fn find_inline_id(data: &[u8], bi_at: usize) -> Option<(usize, usize)> {
    let mut at = bi_at + 2; // after `BI`
    loop {
        while at < data.len() && is_white(data[at]) {
            at += 1;
        }
        if at >= data.len() {
            return None;
        }
        if data[at] == b'%' {
            while at < data.len() && data[at] != b'\r' && data[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        match data[at] {
            b'(' => at = skip_literal_string(data, at),
            b'<' if data.get(at + 1) == Some(&b'<') => at += 2,
            b'<' => at = skip_hex_string(data, at),
            b'/' => at = skip_name(data, at),
            _ if data[at].is_ascii_alphabetic() => {
                let word_start = at;
                at = skip_name(data, at);
                if &data[word_start..at] == b"ID" {
                    // One whitespace byte separates `ID` from the data
                    // (§7.3.9); binary data bytes are not whitespace to
                    // skip, so exactly one is consumed here.
                    if at < data.len() && is_white(data[at]) {
                        at += 1;
                    }
                    return Some((at, at));
                }
            }
            _ => at += 1,
        }
    }
}

/// From the first data byte after `ID`, finds the `EI` keyword: the first
/// `EI` token preceded by a whitespace byte (the terminator cannot be glued
/// to the image data, §7.3.9).  Returns the byte after `EI`.
fn find_inline_end(data: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    while at + 2 <= data.len() {
        if is_white(data[at])
            && data[at + 1] == b'E'
            && data.get(at + 2) == Some(&b'I')
            && (at + 3 == data.len() || is_delimiter(data[at + 3]))
        {
            return Some(at + 3);
        }
        at += 1;
    }
    // `EI` glued to the first data byte (no leading whitespace) — accept a
    // delimiter-terminated `EI` at the very start of the data.
    if data.len() >= 2 && &data[from..from + 2] == b"EI" {
        return Some(from + 2);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn objects(data: &[u8]) -> Vec<std::ops::Range<usize>> {
        scan_text_spans(data).objects
    }

    #[test]
    fn simple_text_object() {
        let data = b"1 0 0 1 10 20 cm\nBT /F1 12 Tf 5 6 Td (Hi) Tj ET\n0 0 1 rg";
        let spans = objects(data);
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(&data[span.clone()], b"BT /F1 12 Tf 5 6 Td (Hi) Tj ET");
    }

    #[test]
    fn multiple_objects_and_whitespace_variants() {
        let data = b"BT(a)Tj ET\r\nBT\n(b)\nTJ\rET\tBT [1 2] TJ ET";
        let spans = objects(data);
        assert_eq!(spans.len(), 3);
    }

    #[test]
    fn escaped_parens_and_nesting_stay_inside_the_string() {
        let data = b"BT (a(b)c) Tj ET end";
        let spans = objects(data);
        assert_eq!(spans.len(), 1);
        assert!(data[spans[0].end..].starts_with(b" end"));
        let data = b"BT (nested (deep (deeper)) done) Tj ET tail";
        assert_eq!(objects(data).len(), 1);
    }

    #[test]
    fn hex_string_containing_keyword_bytes_is_not_an_operator() {
        // <…> bytes spell "ET" inside a hex string; the scan must not close
        // the text object on them.
        let data = b"BT <45544554> Tj ET rest";
        let spans = objects(data);
        assert_eq!(spans.len(), 1);
        assert_eq!(&data[spans[0].clone()], b"BT <45544554> Tj ET");
    }

    #[test]
    fn comment_containing_bt_is_ignored() {
        let data = b"% BT ET Tj\nBT (x) Tj ET";
        assert_eq!(objects(data).len(), 1);
    }

    #[test]
    fn inline_image_bytes_never_open_a_text_object() {
        // The image payload contains BT/ET/Tj sequences.
        let mut data = b"q 100 0 0 100 0 0 cm BI /W 2 /H 2 /CS /G ID ".to_vec();
        data.extend_from_slice(b"\x00BT\xFF ET fake Tj binary EI Q");
        data.extend_from_slice(b" BT (real) Tj ET");
        let spans = scan_text_spans(&data);
        assert_eq!(spans.objects.len(), 1);
        assert_eq!(spans.inline_images.len(), 1);
        assert_eq!(spans.ambiguous_images, 0);
        // The reported image span is the data between ID and EI.
        let image = &spans.inline_images[0];
        assert_eq!(
            &data[image.clone()],
            b"\x00BT\xFF ET fake Tj binary EI".as_slice()
        );
    }

    #[test]
    fn inline_image_inside_a_text_object_is_flagged() {
        let data = b"BT q BI /W 1 /H 1 /CS /G ID \x00 EI Q (x) Tj ET";
        let spans = scan_text_spans(data);
        // The object is flagged rather than listed as removable, so the
        // default surgery keeps it (and its image) intact.
        assert!(spans.objects.is_empty());
        assert_eq!(spans.objects_with_inline.len(), 1);
        assert_eq!(spans.inline_images.len(), 1);
        assert_eq!(spans.inline_images[0].clone(), 28..32);
    }

    #[test]
    fn unterminated_inline_image_runs_to_the_end() {
        let mut data = b"BI /W 1 /H 1 ID \x00\x01".to_vec();
        data.extend_from_slice(b" BT (x) Tj ET");
        let spans = scan_text_spans(&data);
        assert_eq!(spans.ambiguous_images, 1);
        assert_eq!(spans.inline_images.len(), 1);
        assert!(spans.objects.is_empty());
    }

    #[test]
    fn inline_object_show_ops_are_recorded_separately() {
        let data = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let spans = scan_text_spans(data);
        assert!(spans.objects.is_empty());
        assert_eq!(spans.objects_with_inline.len(), 1);
        assert_eq!(spans.inline_object_show_ops.len(), 1);
        let show = &spans.inline_object_show_ops[0];
        assert_eq!(&data[show.clone()], b"(x) Tj");
        // The image span is untouched by the show-op range.
        assert!(spans.inline_images[0].end <= show.start);
    }

    #[test]
    fn stray_show_operator_outside_text_object_is_recorded() {
        let data = b"(orphan) Tj BT (inside) Tj ET";
        let spans = scan_text_spans(data);
        assert_eq!(spans.stray_show_ops.len(), 1);
        assert_eq!(spans.objects.len(), 1);
    }

    #[test]
    fn names_with_hash_escapes_do_not_hide_keywords() {
        let data = b"/Na#20me BT (x) Tj ET";
        assert_eq!(objects(data).len(), 1);
    }

    #[test]
    fn unterminated_text_object_extends_to_stream_end() {
        let data = b"BT (never closed) Tj";
        let spans = objects(data);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].end, data.len());
    }

    #[test]
    fn empty_and_operatorless_streams() {
        assert!(scan_text_spans(b"").is_empty());
        assert!(scan_text_spans(b"0 0 1 rg 10 20 m 30 40 l S").is_empty());
        let spans = scan_text_spans(b"q Q");
        assert!(spans.is_empty());
        assert_eq!(spans.removed_bytes(), 0);
    }

    #[test]
    fn removed_bytes_counts_operator_spans_with_operands() {
        let data = b"BT (a) Tj ET BT (bb) Tj ET";
        let spans = scan_text_spans(data);
        // "(a) Tj" + "(bb) Tj"; the objects and BT/ET stay.
        assert_eq!(spans.removed_bytes(), 13);
    }

    #[test]
    fn non_text_operators_inside_a_text_object_are_not_removed() {
        // The real-world shape that motivated op-level surgery: a producer
        // sets the next table row-band's fill colour just before `ET` and
        // fills the band rect after it.  Removing the whole object deleted
        // that colour and the band painted black on the clone.  Removed
        // state operators take their operands so no operand dust is left
        // for the interpreter to re-associate.
        let data = b"BT /F1 11 Tf 1 2 Td (x) Tj 0.925 g ET q cm 0 0 8 9 re f Q";
        let spans = scan_text_spans(data);
        assert_eq!(spans.objects.len(), 1);
        let removed: String = spans
            .op_spans
            .iter()
            .map(|range| String::from_utf8_lossy(&data[range.clone()]).to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert_eq!(
            removed, "/F1 11 Tf | 1 2 Td | (x) Tj",
            "colour op must NOT be in the removal set"
        );
        assert_eq!(spans.stray_show_ops.len(), 0);
        assert_eq!(spans.inline_object_show_ops.len(), 0);
    }

    #[test]
    fn text_state_ops_take_their_operands_but_show_outside_is_stray() {
        let data = b"BT 12 Tf 3 4 Td (a) Tj ET (orphan) Tj";
        let spans = scan_text_spans(data);
        let ops: Vec<&str> = spans
            .op_spans
            .iter()
            .map(|range| std::str::from_utf8(&data[range.clone()]).unwrap())
            .collect();
        assert_eq!(ops, vec!["12 Tf", "3 4 Td", "(a) Tj"]);
        assert_eq!(spans.stray_show_ops.len(), 1);
    }

    #[test]
    fn tm_takes_six_operands() {
        let data = b"BT 1 0 0 1 10 20 Tm (x) Tj ET";
        let spans = scan_text_spans(data);
        let ops: Vec<&str> = spans
            .op_spans
            .iter()
            .map(|range| std::str::from_utf8(&data[range.clone()]).unwrap())
            .collect();
        assert_eq!(ops, vec!["1 0 0 1 10 20 Tm", "(x) Tj"]);
    }

    #[test]
    fn tj_array_with_citation_brackets_and_escapes_matches_whole() {
        // The Elsevier cover corruption: `[`/`]` inside the TJ array's
        // strings are content.  The backward array walk must skip string
        // literals (with escapes) or the removal span splits mid-string
        // and a dangling `(` swallows the rest of the stream.
        let data = b"BT [(A [1] B) -6.5 (C \\() <x>] TJ ET q 0 0 8 9 re f Q";
        let spans = scan_text_spans(data);
        let removed: Vec<&str> = spans
            .op_spans
            .iter()
            .map(|range| std::str::from_utf8(&data[range.clone()]).unwrap())
            .collect();
        assert_eq!(removed, vec!["[(A [1] B) -6.5 (C \\() <x>] TJ"]);
        let kept: String = (0..data.len())
            .filter(|index| !spans.op_spans.iter().any(|range| range.contains(index)))
            .map(|index| data[index] as char)
            .collect();
        // The path fill after the text object survives untouched.
        assert!(kept.contains("q 0 0 8 9 re f Q"));
        assert!(kept.contains("BT") && kept.contains("ET"));
    }

    #[test]
    fn show_operand_variants_are_taken_with_the_operator() {
        // Array operand, hex operand, numeric-quote operands of `"`.
        let data = b"BT [(F) -62 (P)] TJ <4142> Tj ET";
        let spans = scan_text_spans(data);
        let ops: Vec<&str> = spans
            .op_spans
            .iter()
            .map(|range| std::str::from_utf8(&data[range.clone()]).unwrap())
            .collect();
        assert_eq!(ops, vec!["[(F) -62 (P)] TJ", "<4142> Tj"]);
        let kept: String = (0..data.len())
            .filter(|index| !spans.op_spans.iter().any(|range| range.contains(index)))
            .map(|index| data[index] as char)
            .collect();
        assert!(!kept.contains("(F)") && !kept.contains("4142"));
    }

    #[test]
    fn marked_content_spans_cover_operands_and_matching_emc() {
        let data = b"BT /P <</MCID 0>> BDC (hello) Tj EMC /Span <</MCID 3 /ActualText (x)>> BDC (y) Tj EMC ET";
        let spans = scan_marked_content_spans(data);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].mcid, 0);
        assert_eq!(&data[spans[0].begin.clone()], b"/P <</MCID 0>> BDC");
        assert_eq!(&data[spans[0].end.clone()], b"EMC");
        assert_eq!(spans[1].mcid, 3);
        assert_eq!(
            &data[spans[1].begin.clone()],
            b"/Span <</MCID 3 /ActualText (x)>> BDC"
        );
    }

    #[test]
    fn marked_content_spans_skip_untagged_and_nested_is_balanced() {
        let data = b"/Artifact BMC 1 0 0 1 cm /P <</MCID 2>> BDC q /Span <</MCID 5>> BDC (x) Tj EMC Q EMC EMC";
        let spans = scan_marked_content_spans(data);
        // The outer /Artifact BMC has no MCID; its trailing EMC matches it
        // and is not paired with a tagged BDC.  The two tagged pairs are
        // matched in nesting order.
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans.iter().map(|span| span.mcid).collect::<Vec<_>>(),
            vec![5, 2]
        );
    }

    #[test]
    fn marked_content_scanner_ignores_fake_operators_in_strings() {
        let data = b"/P <</MCID 0 /ActualText (BDC EMC)>> BDC (hello) Tj EMC";
        let spans = scan_marked_content_spans(data);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].mcid, 0);
    }
}
