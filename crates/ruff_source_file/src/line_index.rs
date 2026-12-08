use std::fmt;
use std::fmt::{Debug, Formatter};
use std::num::{NonZeroUsize, ParseIntError};
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;

use crate::{LineColumn, SourceLocation};
use ruff_text_size::{TextLen, TextRange, TextSize};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

#[derive(Clone, Eq, PartialEq)]
#[cfg_attr(feature = "get-size", derive(get_size2::GetSize))]
pub struct LineIndex {
    inner: Arc<LineIndexInner>,
}

#[derive(Eq, PartialEq)]
#[cfg_attr(feature = "get-size", derive(get_size2::GetSize))]
struct LineIndexInner {
    line_starts: Vec<TextSize>,
    kind: IndexKind,
}

impl LineIndex {
    pub fn from_source_text(text: &str) -> Self {
        let mut line_starts: Vec<TextSize> = Vec::with_capacity(text.len() / 88);
        line_starts.push(TextSize::default());

        let bytes = text.as_bytes();

        assert!(u32::try_from(bytes.len()).is_ok());

        for i in memchr::memchr2_iter(b'\n', b'\r', bytes) {
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                continue;
            }
            // SAFETY: Assertion above guarantees `i <= u32::MAX`
            #[expect(clippy::cast_possible_truncation)]
            line_starts.push(TextSize::from(i as u32) + TextSize::from(1));
        }

        let mut has_non_ascii = false;
        for byte in bytes {
            has_non_ascii |= !byte.is_ascii();
        }

        let kind = if has_non_ascii {
            IndexKind::Utf8
        } else {
            IndexKind::Ascii
        };

        Self {
            inner: Arc::new(LineIndexInner { line_starts, kind }),
        }
    }

    fn kind(&self) -> IndexKind {
        self.inner.kind
    }

    #[doc = " Returns the line and column number for an UTF-8 byte offset."]
    #[doc = ""]
    #[doc = " The `column` number is the nth-character of the line, except for the first line"]
    #[doc = " where it doesn't include the UTF-8 BOM marker at the start of the file."]
    #[doc = ""]
    #[doc = " ### BOM handling"]
    #[doc = ""]
    #[doc = " For files starting with a UTF-8 BOM marker, the byte offsets"]
    #[doc = " in the range `0...3` are all mapped to line 0 and column 0."]
    #[doc = " Because of this, the conversion isn't lossless."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::TextSize;"]
    #[doc = " # use ruff_source_file::{LineIndex, OneIndexed, LineColumn};"]
    #[doc = " let source = format!(\"\\u{FEFF}{}\", \"def a():\\n    pass\");"]
    #[doc = " let index = LineIndex::from_source_text(&source);"]
    #[doc = ""]
    #[doc = " // Before BOM, maps to after BOM"]
    #[doc = " assert_eq!("]
    #[doc = "     index.line_column(TextSize::from(0), &source),"]
    #[doc = "     LineColumn { line: OneIndexed::from_zero_indexed(0), column: OneIndexed::from_zero_indexed(0) }"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " // After BOM, maps to after BOM"]
    #[doc = " assert_eq!("]
    #[doc = "     index.line_column(TextSize::from(3), &source),"]
    #[doc = "     LineColumn { line: OneIndexed::from_zero_indexed(0), column: OneIndexed::from_zero_indexed(0) }"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     index.line_column(TextSize::from(7), &source),"]
    #[doc = "     LineColumn { line: OneIndexed::from_zero_indexed(0), column: OneIndexed::from_zero_indexed(4) }"]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     index.line_column(TextSize::from(16), &source),"]
    #[doc = "     LineColumn { line: OneIndexed::from_zero_indexed(1), column: OneIndexed::from_zero_indexed(4) }"]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " If the byte offset isn't within the bounds of `content`."]
    pub fn line_column(&self, offset: TextSize, content: &str) -> LineColumn {
        let location = self.source_location(offset, content, PositionEncoding::Utf32);

        let column = if location.line.to_zero_indexed() == 0 && content.starts_with('\u{feff}') {
            location.character_offset.saturating_sub(1)
        } else {
            location.character_offset
        };

        LineColumn {
            line: location.line,
            column,
        }
    }

    #[doc = " Given a UTF-8 byte offset, returns the line and character offset according to the given encoding."]
    #[doc = ""]
    #[doc = " ### BOM handling"]
    #[doc = ""]
    #[doc = " Unlike [`Self::line_column`], this method does not skip the BOM character at the start of the file."]
    #[doc = " This allows for bidirectional mapping between [`SourceLocation`] and [`TextSize`] (see [`Self::offset`])."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::TextSize;"]
    #[doc = " # use ruff_source_file::{LineIndex, OneIndexed, LineColumn, SourceLocation, PositionEncoding, Line};"]
    #[doc = " let source = format!(\"\\u{FEFF}{}\", \"def a():\\n    pass\");"]
    #[doc = " let index = LineIndex::from_source_text(&source);"]
    #[doc = ""]
    #[doc = " // Before BOM, maps to character 0"]
    #[doc = " assert_eq!("]
    #[doc = "     index.source_location(TextSize::from(0), &source, PositionEncoding::Utf32),"]
    #[doc = "     SourceLocation { line: OneIndexed::from_zero_indexed(0), character_offset: OneIndexed::from_zero_indexed(0) }"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " // After BOM, maps to after BOM"]
    #[doc = " assert_eq!("]
    #[doc = "     index.source_location(TextSize::from(3), &source, PositionEncoding::Utf32),"]
    #[doc = "     SourceLocation { line: OneIndexed::from_zero_indexed(0), character_offset: OneIndexed::from_zero_indexed(1) }"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     index.source_location(TextSize::from(7), &source, PositionEncoding::Utf32),"]
    #[doc = "     SourceLocation { line: OneIndexed::from_zero_indexed(0), character_offset: OneIndexed::from_zero_indexed(5) }"]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     index.source_location(TextSize::from(16), &source, PositionEncoding::Utf32),"]
    #[doc = "     SourceLocation { line: OneIndexed::from_zero_indexed(1), character_offset: OneIndexed::from_zero_indexed(4) }"]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " If the UTF-8 byte offset is out of bounds of `text`."]
    pub fn source_location(
        &self,
        offset: TextSize,
        text: &str,
        encoding: PositionEncoding,
    ) -> SourceLocation {
        let line = self.line_index(offset);
        let line_start = self.line_start(line, text);

        let character_offset =
            self.characters_between(TextRange::new(line_start, offset), text, encoding);

        SourceLocation {
            line,
            character_offset: OneIndexed::from_zero_indexed(character_offset),
        }
    }

    fn characters_between(
        &self,
        range: TextRange,
        text: &str,
        encoding: PositionEncoding,
    ) -> usize {
        if self.is_ascii() {
            return (range.end() - range.start()).to_usize();
        }

        match encoding {
            PositionEncoding::Utf8 => (range.end() - range.start()).to_usize(),
            PositionEncoding::Utf16 => {
                let up_to_character = &text[range];
                up_to_character.encode_utf16().count()
            }
            PositionEncoding::Utf32 => {
                let up_to_character = &text[range];
                up_to_character.chars().count()
            }
        }
    }

    pub fn line_len(&self, line: OneIndexed, text: &str, encoding: PositionEncoding) -> usize {
        let line_range = self.line_range(line, text);

        self.characters_between(line_range, text, encoding)
    }

    pub fn line_count(&self) -> usize {
        self.line_starts().len()
    }

    fn is_ascii(&self) -> bool {
        self.kind().is_ascii()
    }

    #[doc = " Returns the row number for a given offset."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::TextSize;"]
    #[doc = " # use ruff_source_file::{LineIndex, OneIndexed, LineColumn};"]
    #[doc = " let source = \"def a():\\n    pass\";"]
    #[doc = " let index = LineIndex::from_source_text(source);"]
    #[doc = ""]
    #[doc = " assert_eq!(index.line_index(TextSize::from(0)), OneIndexed::from_zero_indexed(0));"]
    #[doc = " assert_eq!(index.line_index(TextSize::from(4)), OneIndexed::from_zero_indexed(0));"]
    #[doc = " assert_eq!(index.line_index(TextSize::from(13)), OneIndexed::from_zero_indexed(1));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " If the offset is out of bounds."]
    pub fn line_index(&self, offset: TextSize) -> OneIndexed {
        match self.line_starts().binary_search(&offset) {
            Ok(row) => OneIndexed::from_zero_indexed(row),
            Err(row) => {
                // SAFETY: Safe because the index always contains an entry for the offset 0
                OneIndexed::from_zero_indexed(row - 1)
            }
        }
    }

    pub fn line_start(&self, line: OneIndexed, contents: &str) -> TextSize {
        let row_index = line.to_zero_indexed();
        let starts = self.line_starts();

        if row_index == starts.len() {
            contents.text_len()
        } else {
            starts[row_index]
        }
    }

    pub fn line_end(&self, line: OneIndexed, contents: &str) -> TextSize {
        let row_index = line.to_zero_indexed();
        let starts = self.line_starts();

        if row_index.saturating_add(1) >= starts.len() {
            contents.text_len()
        } else {
            starts[row_index + 1]
        }
    }

    pub(crate) fn line_end_exclusive(&self, line: OneIndexed, contents: &str) -> TextSize {
        let row_index = line.to_zero_indexed();
        let starts = self.line_starts();

        if row_index.saturating_add(1) >= starts.len() {
            contents.text_len()
        } else {
            let next_line_start = starts[row_index + 1].to_usize();
            let bytes = contents.as_bytes();

            let line_ending_len = if bytes[..next_line_start].ends_with(b"\r\n") {
                2
            } else {
                1
            };
            starts[row_index + 1] - TextSize::new(line_ending_len)
        }
    }

    pub fn line_range(&self, line: OneIndexed, contents: &str) -> TextRange {
        let starts = self.line_starts();

        if starts.len() == line.to_zero_indexed() {
            TextRange::empty(contents.text_len())
        } else {
            TextRange::new(
                self.line_start(line, contents),
                self.line_start(line.saturating_add(1), contents),
            )
        }
    }

    #[doc = " Returns the [UTF-8 byte offset](TextSize) at `line` and `character` where character is counted using the given encoding."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ### ASCII only source text"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_source_file::{SourceLocation, LineIndex, OneIndexed, PositionEncoding};"]
    #[doc = " # use ruff_text_size::TextSize;"]
    #[doc = " let source = r#\"a = 4"]
    #[doc = " c = \"some string\""]
    #[doc = " x = b\"#;"]
    #[doc = ""]
    #[doc = " let index = LineIndex::from_source_text(source);"]
    #[doc = ""]
    #[doc = " // First line, first character"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(0),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(0)"]
    #[doc = "         },"]
    #[doc = "         source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(0)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(1),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(4)"]
    #[doc = "         },"]
    #[doc = "         source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(10)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // Offset past the end of the first line"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(0),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(10)"]
    #[doc = "         },"]
    #[doc = "         source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(6)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // Offset past the end of the file"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(3),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(0)"]
    #[doc = "         },"]
    #[doc = "         source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(29)"]
    #[doc = "  );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ### Non-ASCII source text"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_source_file::{LineIndex, OneIndexed, SourceLocation, PositionEncoding};"]
    #[doc = " use ruff_text_size::TextSize;"]
    #[doc = " let source = format!(\"\\u{FEFF}{}\", r#\"a = 4"]
    #[doc = " c = \"❤️\""]
    #[doc = " x = b\"#);"]
    #[doc = ""]
    #[doc = " let index = LineIndex::from_source_text(&source);"]
    #[doc = ""]
    #[doc = " // First line, first character, points at the BOM"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(0),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(0)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(0)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // First line, after the BOM"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(0),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(1)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(3)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // second line, 7th character, after emoji, UTF32"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(1),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(7)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(20)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // Second line, 7th character, after emoji, UTF 16"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(1),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(7)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf16,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(20)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = ""]
    #[doc = " // Offset past the end of the second line"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(1),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(10)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(22)"]
    #[doc = "  );"]
    #[doc = ""]
    #[doc = " // Offset past the end of the file"]
    #[doc = " assert_eq!("]
    #[doc = "     index.offset("]
    #[doc = "         SourceLocation {"]
    #[doc = "             line: OneIndexed::from_zero_indexed(3),"]
    #[doc = "             character_offset: OneIndexed::from_zero_indexed(0)"]
    #[doc = "         },"]
    #[doc = "         &source,"]
    #[doc = "         PositionEncoding::Utf32,"]
    #[doc = "     ),"]
    #[doc = "     TextSize::new(27)"]
    #[doc = "  );"]
    #[doc = " ```"]
    pub fn offset(
        &self,
        position: SourceLocation,
        text: &str,
        position_encoding: PositionEncoding,
    ) -> TextSize {
        if position.line.to_zero_indexed() > self.line_starts().len() {
            return text.text_len();
        }

        let line_range = self.line_range(position.line, text);

        let character_offset = position.character_offset.to_zero_indexed();
        let character_byte_offset = if self.is_ascii() {
            TextSize::try_from(character_offset).unwrap()
        } else {
            let line = &text[line_range];

            match position_encoding {
                PositionEncoding::Utf8 => {
                    TextSize::try_from(position.character_offset.to_zero_indexed()).unwrap()
                }
                PositionEncoding::Utf16 => {
                    let mut byte_offset = TextSize::new(0);
                    let mut utf16_code_unit_offset = 0;

                    for c in line.chars() {
                        if utf16_code_unit_offset >= character_offset {
                            break;
                        }

                        byte_offset += c.text_len();
                        utf16_code_unit_offset += c.len_utf16();
                    }

                    byte_offset
                }
                PositionEncoding::Utf32 => line
                    .chars()
                    .take(position.character_offset.to_zero_indexed())
                    .map(ruff_text_size::TextLen::text_len)
                    .sum(),
            }
        };

        line_range.start() + character_byte_offset.clamp(TextSize::new(0), line_range.len())
    }

    pub fn line_starts(&self) -> &[TextSize] {
        &self.inner.line_starts
    }
}

impl Deref for LineIndex {
    type Target = [TextSize];

    fn deref(&self) -> &Self::Target {
        self.line_starts()
    }
}

impl Debug for LineIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.line_starts()).finish()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[cfg_attr(feature = "get-size", derive(get_size2::GetSize))]
enum IndexKind {
    Ascii,

    Utf8,
}

impl IndexKind {
    const fn is_ascii(self) -> bool {
        matches!(self, IndexKind::Ascii)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OneIndexed(NonZeroUsize);

impl OneIndexed {
    pub const MAX: Self = Self::new(usize::MAX).unwrap();
    // SAFETY: These constants are being initialized with non-zero values
    pub const MIN: Self = Self::new(1).unwrap();
    const ONE: NonZeroUsize = NonZeroUsize::new(1).unwrap();

    pub const fn new(value: usize) -> Option<Self> {
        match NonZeroUsize::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub const fn from_zero_indexed(value: usize) -> Self {
        Self(Self::ONE.saturating_add(value))
    }

    pub const fn get(self) -> usize {
        self.0.get()
    }

    pub const fn to_zero_indexed(self) -> usize {
        self.0.get() - 1
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: usize) -> Self {
        match NonZeroUsize::new(self.0.get().saturating_add(rhs)) {
            Some(value) => Self(value),
            None => Self::MAX,
        }
    }

    #[must_use]
    pub const fn saturating_sub(self, rhs: usize) -> Self {
        match NonZeroUsize::new(self.0.get().saturating_sub(rhs)) {
            Some(value) => Self(value),
            None => Self::MIN,
        }
    }

    #[must_use]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0.get()).map(Self)
    }

    #[must_use]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.0.get().checked_sub(rhs.get()).and_then(Self::new)
    }

    #[doc = " Calculate the number of digits in `self`."]
    #[doc = ""]
    #[doc = " This is primarily intended for computing the length of the string representation for"]
    #[doc = " formatted printing."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_source_file::OneIndexed;"]
    #[doc = ""]
    #[doc = " let one = OneIndexed::new(1).unwrap();"]
    #[doc = " assert_eq!(one.digits().get(), 1);"]
    #[doc = ""]
    #[doc = " let hundred = OneIndexed::new(100).unwrap();"]
    #[doc = " assert_eq!(hundred.digits().get(), 3);"]
    #[doc = ""]
    #[doc = " let thousand = OneIndexed::new(1000).unwrap();"]
    #[doc = " assert_eq!(thousand.digits().get(), 4);"]
    #[doc = " ```"]
    pub const fn digits(self) -> NonZeroUsize {
        // Safety: the 1+ ensures this is always non-zero, and
        NonZeroUsize::new(1 + self.0.ilog10() as usize).unwrap()
    }
}

impl Default for OneIndexed {
    fn default() -> Self {
        Self::MIN
    }
}

impl fmt::Display for OneIndexed {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        std::fmt::Debug::fmt(&self.0.get(), f)
    }
}

impl FromStr for OneIndexed {
    type Err = ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(OneIndexed(NonZeroUsize::from_str(s)?))
    }
}

#[derive(Copy, Clone, Debug)]
pub enum PositionEncoding {
    Utf8,

    Utf16,

    Utf32,
}

#[cfg(test)]
mod tests {
    use ruff_text_size::TextSize;

    use crate::line_index::LineIndex;
    use crate::{LineColumn, OneIndexed};

    #[test]
    fn ascii_index() {
        let index = LineIndex::from_source_text("");
        assert_eq!(index.line_starts(), &[TextSize::from(0)]);

        let index = LineIndex::from_source_text("x = 1");
        assert_eq!(index.line_starts(), &[TextSize::from(0)]);

        let index = LineIndex::from_source_text("x = 1\n");
        assert_eq!(index.line_starts(), &[TextSize::from(0), TextSize::from(6)]);

        let index = LineIndex::from_source_text("x = 1\ny = 2\nz = x + y\n");
        assert_eq!(
            index.line_starts(),
            &[
                TextSize::from(0),
                TextSize::from(6),
                TextSize::from(12),
                TextSize::from(22)
            ]
        );
    }

    #[test]
    fn ascii_source_location() {
        let contents = "x = 1\ny = 2";
        let index = LineIndex::from_source_text(contents);

        let loc = index.line_column(TextSize::from(2), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(2)
            }
        );

        let loc = index.line_column(TextSize::from(6), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );

        let loc = index.line_column(TextSize::from(11), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(5)
            }
        );
    }

    #[test]
    fn ascii_carriage_return() {
        let contents = "x = 4\ry = 3";
        let index = LineIndex::from_source_text(contents);
        assert_eq!(index.line_starts(), &[TextSize::from(0), TextSize::from(6)]);

        assert_eq!(
            index.line_column(TextSize::from(4), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(4)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(6), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(7), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(1)
            }
        );
    }

    #[test]
    fn ascii_carriage_return_newline() {
        let contents = "x = 4\r\ny = 3";
        let index = LineIndex::from_source_text(contents);
        assert_eq!(index.line_starts(), &[TextSize::from(0), TextSize::from(7)]);

        assert_eq!(
            index.line_column(TextSize::from(4), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(4)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(7), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(8), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(1)
            }
        );
    }

    #[test]
    fn line_end_exclusive_handles_different_line_endings() {
        let lf_contents = "a\nb";
        let lf_index = LineIndex::from_source_text(lf_contents);
        assert_eq!(
            lf_index.line_end_exclusive(OneIndexed::from_zero_indexed(0), lf_contents),
            TextSize::from(1)
        );
        assert_eq!(
            lf_index.line_end_exclusive(OneIndexed::from_zero_indexed(1), lf_contents),
            TextSize::from(3)
        );

        let crlf_contents = "a\r\nb";
        let crlf_index = LineIndex::from_source_text(crlf_contents);
        assert_eq!(
            crlf_index.line_end_exclusive(OneIndexed::from_zero_indexed(0), crlf_contents),
            TextSize::from(1)
        );
        assert_eq!(
            crlf_index.line_end_exclusive(OneIndexed::from_zero_indexed(1), crlf_contents),
            TextSize::from(4)
        );

        let cr_contents = "a\rb";
        let cr_index = LineIndex::from_source_text(cr_contents);
        assert_eq!(
            cr_index.line_end_exclusive(OneIndexed::from_zero_indexed(0), cr_contents),
            TextSize::from(1)
        );
        assert_eq!(
            cr_index.line_end_exclusive(OneIndexed::from_zero_indexed(1), cr_contents),
            TextSize::from(3)
        );
    }

    #[test]
    fn utf8_index() {
        let index = LineIndex::from_source_text("x = '🫣'");
        assert_eq!(index.line_count(), 1);
        assert_eq!(index.line_starts(), &[TextSize::from(0)]);

        let index = LineIndex::from_source_text("x = '🫣'\n");
        assert_eq!(index.line_count(), 2);
        assert_eq!(
            index.line_starts(),
            &[TextSize::from(0), TextSize::from(11)]
        );

        let index = LineIndex::from_source_text("x = '🫣'\ny = 2\nz = x + y\n");
        assert_eq!(index.line_count(), 4);
        assert_eq!(
            index.line_starts(),
            &[
                TextSize::from(0),
                TextSize::from(11),
                TextSize::from(17),
                TextSize::from(27)
            ]
        );

        let index = LineIndex::from_source_text("# 🫣\nclass Foo:\n    \"\"\".\"\"\"");
        assert_eq!(index.line_count(), 3);
        assert_eq!(
            index.line_starts(),
            &[TextSize::from(0), TextSize::from(7), TextSize::from(18)]
        );
    }

    #[test]
    fn utf8_carriage_return() {
        let contents = "x = '🫣'\ry = 3";
        let index = LineIndex::from_source_text(contents);
        assert_eq!(index.line_count(), 2);
        assert_eq!(
            index.line_starts(),
            &[TextSize::from(0), TextSize::from(11)]
        );

        assert_eq!(
            index.line_column(TextSize::from(9), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(6)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(11), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(12), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(1)
            }
        );
    }

    #[test]
    fn utf8_carriage_return_newline() {
        let contents = "x = '🫣'\r\ny = 3";
        let index = LineIndex::from_source_text(contents);
        assert_eq!(index.line_count(), 2);
        assert_eq!(
            index.line_starts(),
            &[TextSize::from(0), TextSize::from(12)]
        );

        assert_eq!(
            index.line_column(TextSize::from(9), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(6)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(12), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );
        assert_eq!(
            index.line_column(TextSize::from(13), contents),
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(1)
            }
        );
    }

    #[test]
    fn utf8_byte_offset() {
        let contents = "x = '☃'\ny = 2";
        let index = LineIndex::from_source_text(contents);
        assert_eq!(
            index.line_starts(),
            &[TextSize::from(0), TextSize::from(10)]
        );

        let loc = index.line_column(TextSize::from(0), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(0)
            }
        );

        let loc = index.line_column(TextSize::from(5), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(5)
            }
        );

        let loc = index.line_column(TextSize::from(8), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(0),
                column: OneIndexed::from_zero_indexed(6)
            }
        );

        let loc = index.line_column(TextSize::from(10), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(0)
            }
        );

        let loc = index.line_column(TextSize::from(15), contents);
        assert_eq!(
            loc,
            LineColumn {
                line: OneIndexed::from_zero_indexed(1),
                column: OneIndexed::from_zero_indexed(5)
            }
        );
    }
}
