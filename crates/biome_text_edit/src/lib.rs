//! Representation of a `TextEdit`.
//!
//! This is taken from [rust-analyzer's text_edit crate](https://rust-analyzer.github.io/rust-analyzer/text_edit/index.html)

#![deny(clippy::use_self)]
#![warn(
    rust_2018_idioms,
    unused_lifetimes,
    semicolon_in_expressions_from_macros
)]

use biome_text_size::{TextRange, TextSize};
pub use similar::ChangeTag;
use similar::{TextDiff, utils::TextDiffRemapper};
use std::{cmp::Ordering, num::NonZeroU32};

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct TextEdit {
    dictionary: String,
    ops: Vec<CompressedOp>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub enum CompressedOp {
    DiffOp(DiffOp),
    /// Skips `line_count + 1` lines of input. At the end of an edit the last
    /// line can be unterminated, so only `line_count` newlines are skipped.
    EqualLines {
        line_count: NonZeroU32,
    },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub enum DiffOp {
    Equal { range: TextRange },
    Insert { range: TextRange },
    Delete { range: TextRange },
}

impl DiffOp {
    pub fn tag(self) -> ChangeTag {
        match self {
            Self::Equal { .. } => ChangeTag::Equal,
            Self::Insert { .. } => ChangeTag::Insert,
            Self::Delete { .. } => ChangeTag::Delete,
        }
    }

    pub fn text(self, diff: &TextEdit) -> &str {
        let range = match self {
            Self::Equal { range } => range,
            Self::Insert { range } => range,
            Self::Delete { range } => range,
        };

        diff.get_text(range)
    }
}

#[derive(Debug, Default, Clone)]
pub struct TextEditBuilder {
    index: Vec<TextRange>,
    edit: TextEdit,
}

impl TextEdit {
    /// Convenience method for creating a new [TextEditBuilder]
    pub fn builder() -> TextEditBuilder {
        TextEditBuilder::default()
    }

    /// Create a diff of `old` to `new`, tokenized by Unicode words
    pub fn from_unicode_words(old: &str, new: &str) -> Self {
        Self::builder().finish_with_unicode_words_diff(old, new)
    }

    /// Returns the number of [DiffOp] in this [TextEdit]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Return `true` is this [TextEdit] doesn't contain any [DiffOp]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Returns an [Iterator] over the [DiffOp] of this [TextEdit]
    pub fn iter(&self) -> std::slice::Iter<'_, CompressedOp> {
        self.into_iter()
    }

    /// Return the text value of range interned in this [TextEdit] dictionary
    pub fn get_text(&self, range: TextRange) -> &str {
        &self.dictionary[range]
    }

    /// Return the content of the "new" revision of the text represented in
    /// this [TextEdit]. This methods needs to be provided with the "old"
    /// revision of the string since [TextEdit] doesn't store the content of
    /// text sections that are equal between revisions
    pub fn new_string(&self, old_string: &str) -> String {
        let mut output = String::new();
        let mut input_position = TextSize::from(0);

        for op in &self.ops {
            match op {
                CompressedOp::DiffOp(DiffOp::Equal { range }) => {
                    output.push_str(&self.dictionary[*range]);
                    input_position += range.len();
                }
                CompressedOp::DiffOp(DiffOp::Insert { range }) => {
                    output.push_str(&self.dictionary[*range]);
                }
                CompressedOp::DiffOp(DiffOp::Delete { range }) => {
                    input_position += range.len();
                }
                CompressedOp::EqualLines { line_count } => {
                    let start = u32::from(input_position) as usize;
                    let input = &old_string[start..];

                    let line_break_count = line_count.get() as usize + 1;
                    for line in input.split_inclusive('\n').take(line_break_count) {
                        output.push_str(line);
                        input_position += TextSize::of(line);
                    }
                }
            }
        }

        output
    }
}

impl IntoIterator for TextEdit {
    type Item = CompressedOp;
    type IntoIter = std::vec::IntoIter<CompressedOp>;

    fn into_iter(self) -> Self::IntoIter {
        self.ops.into_iter()
    }
}

impl<'a> IntoIterator for &'a TextEdit {
    type Item = &'a CompressedOp;
    type IntoIter = std::slice::Iter<'a, CompressedOp>;

    fn into_iter(self) -> Self::IntoIter {
        self.ops.iter()
    }
}

impl TextEditBuilder {
    pub fn is_empty(&self) -> bool {
        self.edit.ops.is_empty()
    }

    /// Add a piece of string to the dictionary, returning the corresponding
    /// range in the dictionary string
    fn intern(&mut self, value: &str) -> TextRange {
        let value_bytes = value.as_bytes();
        let value_len = TextSize::of(value);

        let index = self.index.binary_search_by(|range| {
            let entry = self.edit.dictionary[*range].as_bytes();

            for (lhs, rhs) in entry.iter().zip(value_bytes) {
                match lhs.cmp(rhs) {
                    Ordering::Equal => {}
                    ordering => return ordering,
                }
            }

            match entry.len().cmp(&value_bytes.len()) {
                // If all bytes in the shared sub-slice match, the dictionary
                // entry is allowed to be longer than the text being inserted
                Ordering::Greater => Ordering::Equal,
                ordering => ordering,
            }
        });

        match index {
            Ok(index) => {
                let range = self.index[index];
                let len = value_len.min(range.len());
                TextRange::at(range.start(), len)
            }
            Err(index) => {
                let start = TextSize::of(&self.edit.dictionary);
                self.edit.dictionary.push_str(value);

                let range = TextRange::at(start, value_len);
                self.index.insert(index, range);
                range
            }
        }
    }

    pub fn equal(&mut self, text: &str) {
        self.push_equal(text, false);
    }

    /// Finishes an edit with the unchanged text after the last change.
    pub fn finish_with_suffix(mut self, suffix: &str) -> TextEdit {
        self.push_equal(suffix, true);
        self.finish()
    }

    fn push_equal(&mut self, text: &str, last: bool) {
        match compress_equal_op(text, self.is_empty(), last) {
            Some((start, mid, end)) => {
                let start = self.intern(start);
                self.edit
                    .ops
                    .push(CompressedOp::DiffOp(DiffOp::Equal { range: start }));

                self.edit
                    .ops
                    .push(CompressedOp::EqualLines { line_count: mid });

                if let Some(end) = end {
                    let end = self.intern(end);
                    self.edit
                        .ops
                        .push(CompressedOp::DiffOp(DiffOp::Equal { range: end }));
                }
            }
            None => {
                let range = self.intern(text);
                self.edit
                    .ops
                    .push(CompressedOp::DiffOp(DiffOp::Equal { range }));
            }
        }
    }

    pub fn insert(&mut self, text: &str) {
        let range = self.intern(text);
        self.edit
            .ops
            .push(CompressedOp::DiffOp(DiffOp::Insert { range }));
    }

    pub fn delete(&mut self, text: &str) {
        let range = self.intern(text);
        self.edit
            .ops
            .push(CompressedOp::DiffOp(DiffOp::Delete { range }));
    }

    pub fn replace(&mut self, old: &str, new: &str) {
        self.delete(old);
        self.insert(new);
    }

    pub fn finish(self) -> TextEdit {
        self.edit
    }

    /// A higher level utility function for the text edit builder to generate
    /// multiple text edit steps (equal, delete and insert) to represent the
    /// diff from the old string to the new string.
    pub fn with_unicode_words_diff(&mut self, old: &str, new: &str) {
        self.push_unicode_words_diff(old, new, false);
    }

    /// Finishes an edit with a replacement that extends to the end of the file.
    pub fn finish_with_unicode_words_diff(mut self, old: &str, new: &str) -> TextEdit {
        self.push_unicode_words_diff(old, new, true);
        self.finish()
    }

    fn push_unicode_words_diff(&mut self, old: &str, new: &str, last: bool) {
        let diff = TextDiff::configure()
            .newline_terminated(true)
            .diff_unicode_words(old, new);

        let remapper = TextDiffRemapper::from_text_diff(&diff, old, new);

        let mut slices = diff
            .ops()
            .iter()
            .flat_map(|op| remapper.iter_slices(op))
            .peekable();
        while let Some((tag, text)) = slices.next() {
            match tag {
                ChangeTag::Equal => {
                    self.push_equal(text, last && slices.peek().is_none());
                }
                ChangeTag::Delete => {
                    self.delete(text);
                }
                ChangeTag::Insert => {
                    self.insert(text);
                }
            }
        }
    }
}

/// Unchanged lines shown on each side of a change in a diagnostic.
const COMPRESSED_DIFFS_CONTEXT_LINES: usize = 2;

fn compress_equal_op(
    text: &str,
    first: bool,
    last: bool,
) -> Option<(&str, NonZeroU32, Option<&str>)> {
    let mut breaks = text.match_indices('\n');
    // No earlier change needs context at the start of the file.
    let start = if first {
        breaks.next()?;
        0
    } else {
        breaks.nth(COMPRESSED_DIFFS_CONTEXT_LINES)?.0
    };
    let end = if last {
        None
    } else {
        let offset = breaks.nth_back(COMPRESSED_DIFFS_CONTEXT_LINES)?.0 + 1;
        Some(&text[offset..])
    };

    let count = NonZeroU32::new(u32::try_from(breaks.count() + 1).ok()?)?;
    Some((&text[..start], count, end))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use crate::{TextEdit, compress_equal_op};

    #[test]
    fn compress_short() {
        let output = compress_equal_op(
            "
start 1
start 2
end 1
end 2
",
            false,
            false,
        );

        assert_eq!(output, None);
    }

    #[test]
    fn compress_long() {
        let output = compress_equal_op(
            "
start 1
start 2
mid 1
mid 2
mid 3
end 1
end 2
",
            false,
            false,
        );

        assert_eq!(
            output,
            Some((
                "\nstart 1\nstart 2",
                NonZeroU32::new(3).unwrap(),
                Some("end 1\nend 2\n")
            ))
        );
    }

    #[test]
    fn unchanged_file_edges_do_not_fill_the_dictionary() {
        let long_line = "é".repeat(32_768);
        let prefix = format!("{long_line}\r\nextra\r\nbefore 1\r\nbefore 2\r\nleft ");
        let suffix = format!(" right\nafter 1\nafter 2\nextra\n{long_line}");
        let mut builder = TextEdit::builder();
        builder.equal(&prefix);
        builder.replace("old", "new");
        let edit = builder.finish_with_suffix(&suffix);

        let old = format!("{prefix}old{suffix}");
        let new = format!("{prefix}new{suffix}");
        for edit in [edit, TextEdit::from_unicode_words(&old, &new)] {
            assert_eq!(edit.new_string(&old), new);
            assert!(!edit.dictionary.contains('é'));
            assert!(edit.dictionary.contains("before 1\r\nbefore 2\r\nleft "));
            assert!(edit.dictionary.contains(" right\nafter 1\nafter 2"));
        }
    }

    #[test]
    fn new_string_compressed() {
        const OLD: &str = "line 1 old
line 2
line 3
line 4
line 5
line 6
line 7 old";

        const NEW: &str = "line 1 new
line 2
line 3
line 4
line 5
line 6
line 7 new";

        let diff = TextEdit::from_unicode_words(OLD, NEW);
        let new_string = diff.new_string(OLD);

        assert_eq!(new_string, NEW);
    }
}
