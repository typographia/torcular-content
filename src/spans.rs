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
    pub objects: Vec<std::ops::Range<usize>>,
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

impl TextSpans {
    /// True when the stream has no text to remove.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
            && self.stray_show_ops.is_empty()
            && self.inline_object_show_ops.is_empty()
    }

    /// The removed bytes if all text objects were spliced out (before any
    /// replacement text is appended).
    pub fn removed_bytes(&self) -> usize {
        self.objects.iter().map(|range| range.len()).sum()
    }
}

fn is_white(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x00 | 0x0C)
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%') || is_white(b)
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
                        if text_start.is_none() {
                            spans.stray_show_ops.push(word_start..at);
                        } else if text_inline {
                            // Inside an object that also carries an inline
                            // image: the object stays, its text goes.
                            spans.inline_object_show_ops.push(word_start..at);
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
        assert_eq!(&data[show.clone()], b"Tj");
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
    fn removed_bytes_counts_only_object_ranges() {
        let data = b"BT (a) Tj ET BT (bb) Tj ET";
        let spans = scan_text_spans(data);
        // The separating whitespace belongs to neither object.
        assert_eq!(spans.removed_bytes(), data.len() - 1);
    }
}

