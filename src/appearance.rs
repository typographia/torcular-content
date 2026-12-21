//! Shared appearance-stream building blocks (A6).
//!
//! Every annotation / widget appearance generator lays out text the same way:
//! measurements turn a text run into wrapped lines, each line is emitted into
//! an appearance content stream, and the stream's `/Resources /Font` map is
//! deduplicated by the resource name it draws with.  This module owns that
//! shared core so FreeText, rich text and the text-widget generator cannot
//! drift apart (ISO 32000-1 §12.5.5, §12.7.3.3).
//!
//! The layout primitives are deliberately pure: the caller owns the form
//! dictionary and the font objects, and passes a `fits` predicate that encodes
//! its own metric rule.  Moving the primitives here does not change their
//! output bytes; each generator keeps its exact operator formatting.

/// Escapes a string for a PDF literal string: `\`, `(` and `)`.
///
/// ISO 32000-1 §7.3.4.2.
pub fn escape_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

/// Greedy word wrap driven by a caller-supplied width predicate.
///
/// Paragraphs are separated by `\n`; a word that alone exceeds the line is
/// kept on its own line (the caller's `fits` controls the metric).
pub fn wrap_text(text: &str, fits: &mut impl FnMut(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        for word in paragraph.split(' ') {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if fits(&candidate) || current.is_empty() {
                current = candidate;
            } else {
                lines.push(std::mem::take(&mut current));
                current = word.to_string();
            }
        }
        lines.push(current);
    }
    lines
}

/// Greedy wrap for measured text: split on spaces, and break a word that alone
/// exceeds the line at character boundaries (CJK has no spaces to break at).
pub fn wrap_text_measured(text: &str, fits: &mut impl FnMut(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        for word in paragraph.split(' ') {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if fits(&candidate) || current.is_empty() && fits(word) {
                current = candidate;
                continue;
            }
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                if fits(word) {
                    current = word.to_string();
                    continue;
                }
            }
            for ch in word.chars() {
                let candidate = format!("{current}{ch}");
                if current.is_empty() || fits(&candidate) {
                    current.push(ch);
                } else {
                    lines.push(std::mem::take(&mut current));
                    current.push(ch);
                }
            }
        }
        lines.push(current);
    }
    lines
}

/// One font resource an appearance stream names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontResource {
    /// The `/Resources /Font` name the content stream draws with.
    pub name: String,
    /// The font object the name maps to (absent for a viewer-substituted face).
    pub object: Option<(u32, u16)>,
}

/// Deduplicating `/Resources /Font` map shared by an appearance generator.
///
/// A one-line text field and a multi-paragraph FreeText both need the same
/// `name -> font object` mapping; collecting it here keeps every generator
/// from writing the dictionary twice (ISO 32000-1 §7.8.3).
#[derive(Clone, Debug, Default)]
pub struct FontResources {
    entries: Vec<FontResource>,
}

impl FontResources {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a font under `name`; an existing entry with the same name and
    /// object is reused.
    pub fn add(&mut self, name: impl Into<String>, object: Option<(u32, u16)>) {
        let name = name.into();
        if !self
            .entries
            .iter()
            .any(|entry| entry.name == name && entry.object == object)
        {
            self.entries.push(FontResource { name, object });
        }
    }

    pub fn entries(&self) -> &[FontResource] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_text_honours_the_predicate_and_paragraphs() {
        let lines = wrap_text("one two three", &mut |candidate| candidate.len() <= 7);
        assert_eq!(lines, vec!["one two", "three"]);
        let lines = wrap_text("a\nb", &mut |_| true);
        assert_eq!(lines, vec!["a", "b"]);
    }

    #[test]
    fn wrap_text_measured_breaks_long_words_at_characters() {
        let lines = wrap_text_measured("abcdef", &mut |candidate| candidate.len() <= 2);
        assert_eq!(lines, vec!["ab", "cd", "ef"]);
    }

    #[test]
    fn font_resources_deduplicate_names() {
        let mut resources = FontResources::new();
        resources.add("F1", Some((1, 0)));
        resources.add("F1", Some((1, 0)));
        resources.add("F1", Some((2, 0)));
        assert_eq!(resources.entries().len(), 2);
    }
}
