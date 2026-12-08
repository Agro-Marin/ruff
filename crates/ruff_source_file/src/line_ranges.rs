use crate::find_newline;
use memchr::{memchr2, memrchr2};
use ruff_text_size::{TextLen, TextRange, TextSize};
use std::ops::Add;

pub trait LineRanges {
    #[doc = " Computes the start position of the line of `offset`."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::TextSize;"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\rthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.line_start(TextSize::from(0)), TextSize::from(0));"]
    #[doc = " assert_eq!(text.line_start(TextSize::from(4)), TextSize::from(0));"]
    #[doc = ""]
    #[doc = " assert_eq!(text.line_start(TextSize::from(14)), TextSize::from(11));"]
    #[doc = " assert_eq!(text.line_start(TextSize::from(28)), TextSize::from(23));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `offset` is out of bounds."]
    fn line_start(&self, offset: TextSize) -> TextSize;

    fn bom_start_offset(&self) -> TextSize;

    fn is_at_start_of_line(&self, offset: TextSize) -> bool {
        self.line_start(offset) == offset
    }

    #[doc = " Computes the offset that is right after the newline character that ends `offset`'s line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.full_line_end(TextSize::from(3)), TextSize::from(11));"]
    #[doc = " assert_eq!(text.full_line_end(TextSize::from(14)), TextSize::from(24));"]
    #[doc = " assert_eq!(text.full_line_end(TextSize::from(28)), TextSize::from(34));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " If `offset` is passed the end of the content."]
    fn full_line_end(&self, offset: TextSize) -> TextSize;

    #[doc = " Computes the offset that is right before the newline character that ends `offset`'s line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.line_end(TextSize::from(3)), TextSize::from(10));"]
    #[doc = " assert_eq!(text.line_end(TextSize::from(14)), TextSize::from(22));"]
    #[doc = " assert_eq!(text.line_end(TextSize::from(28)), TextSize::from(34));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = ""]
    #[doc = " If `offset` is passed the end of the content."]
    fn line_end(&self, offset: TextSize) -> TextSize;

    #[doc = " Computes the range of this `offset`s line."]
    #[doc = ""]
    #[doc = " The range starts at the beginning of the line and goes up to, and including, the new line character"]
    #[doc = " at the end of the line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.full_line_range(TextSize::from(3)), TextRange::new(TextSize::from(0), TextSize::from(11)));"]
    #[doc = " assert_eq!(text.full_line_range(TextSize::from(14)), TextRange::new(TextSize::from(11), TextSize::from(24)));"]
    #[doc = " assert_eq!(text.full_line_range(TextSize::from(28)), TextRange::new(TextSize::from(24), TextSize::from(34)));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `offset` is out of bounds."]
    fn full_line_range(&self, offset: TextSize) -> TextRange {
        TextRange::new(self.line_start(offset), self.full_line_end(offset))
    }

    #[doc = " Computes the range of this `offset`s line ending before the newline character."]
    #[doc = ""]
    #[doc = " The range starts at the beginning of the line and goes up to, but excluding, the new line character"]
    #[doc = " at the end of the line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.line_range(TextSize::from(3)), TextRange::new(TextSize::from(0), TextSize::from(10)));"]
    #[doc = " assert_eq!(text.line_range(TextSize::from(14)), TextRange::new(TextSize::from(11), TextSize::from(22)));"]
    #[doc = " assert_eq!(text.line_range(TextSize::from(28)), TextRange::new(TextSize::from(24), TextSize::from(34)));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `offset` is out of bounds."]
    fn line_range(&self, offset: TextSize) -> TextRange {
        TextRange::new(self.line_start(offset), self.line_end(offset))
    }

    #[doc = " Returns the text of the `offset`'s line."]
    #[doc = ""]
    #[doc = " The line includes the newline characters at the end of the line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.full_line_str(TextSize::from(3)), \"First line\\n\");"]
    #[doc = " assert_eq!(text.full_line_str(TextSize::from(14)), \"second line\\r\\n\");"]
    #[doc = " assert_eq!(text.full_line_str(TextSize::from(28)), \"third line\");"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `offset` is out of bounds."]
    fn full_line_str(&self, offset: TextSize) -> &str;

    #[doc = " Returns the text of the `offset`'s line."]
    #[doc = ""]
    #[doc = " Excludes the newline characters at the end of the line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!(text.line_str(TextSize::from(3)), \"First line\");"]
    #[doc = " assert_eq!(text.line_str(TextSize::from(14)), \"second line\");"]
    #[doc = " assert_eq!(text.line_str(TextSize::from(28)), \"third line\");"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If `offset` is out of bounds."]
    fn line_str(&self, offset: TextSize) -> &str;

    #[doc = " Computes the range of all lines that this `range` covers."]
    #[doc = ""]
    #[doc = " The range starts at the beginning of the line at `range.start()` and goes up to, and including, the new line character"]
    #[doc = " at the end of `range.ends()`'s line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     text.full_lines_range(TextRange::new(TextSize::from(3), TextSize::from(5))),"]
    #[doc = "     TextRange::new(TextSize::from(0), TextSize::from(11))"]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     text.full_lines_range(TextRange::new(TextSize::from(3), TextSize::from(14))),"]
    #[doc = "     TextRange::new(TextSize::from(0), TextSize::from(24))"]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If the start or end of `range` is out of bounds."]
    fn full_lines_range(&self, range: TextRange) -> TextRange {
        TextRange::new(
            self.line_start(range.start()),
            self.full_line_end(range.end()),
        )
    }

    #[doc = " Computes the range of all lines that this `range` covers."]
    #[doc = ""]
    #[doc = " The range starts at the beginning of the line at `range.start()` and goes up to, but excluding, the new line character"]
    #[doc = " at the end of `range.end()`'s line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     text.lines_range(TextRange::new(TextSize::from(3), TextSize::from(5))),"]
    #[doc = "     TextRange::new(TextSize::from(0), TextSize::from(10))"]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     text.lines_range(TextRange::new(TextSize::from(3), TextSize::from(14))),"]
    #[doc = "     TextRange::new(TextSize::from(0), TextSize::from(22))"]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If the start or end of `range` is out of bounds."]
    fn lines_range(&self, range: TextRange) -> TextRange {
        TextRange::new(self.line_start(range.start()), self.line_end(range.end()))
    }

    #[doc = " Returns true if the text of `range` contains any line break."]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert!("]
    #[doc = "     !text.contains_line_break(TextRange::new(TextSize::from(3), TextSize::from(5))),"]
    #[doc = " );"]
    #[doc = " assert!("]
    #[doc = "     text.contains_line_break(TextRange::new(TextSize::from(3), TextSize::from(14))),"]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If the `range` is out of bounds."]
    fn contains_line_break(&self, range: TextRange) -> bool;

    #[doc = " Returns the text of all lines that include `range`."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     text.lines_str(TextRange::new(TextSize::from(3), TextSize::from(5))),"]
    #[doc = "     \"First line\""]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     text.lines_str(TextRange::new(TextSize::from(3), TextSize::from(14))),"]
    #[doc = "     \"First line\\nsecond line\""]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If the start or end of `range` is out of bounds."]
    fn lines_str(&self, range: TextRange) -> &str;

    #[doc = " Returns the text of all lines that include `range`."]
    #[doc = ""]
    #[doc = " Includes the newline characters of the last line."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " let text = \"First line\\nsecond line\\r\\nthird line\";"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     text.full_lines_str(TextRange::new(TextSize::from(3), TextSize::from(5))),"]
    #[doc = "     \"First line\\n\""]
    #[doc = " );"]
    #[doc = " assert_eq!("]
    #[doc = "     text.full_lines_str(TextRange::new(TextSize::from(3), TextSize::from(14))),"]
    #[doc = "     \"First line\\nsecond line\\r\\n\""]
    #[doc = " );"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Panics"]
    #[doc = " If the start or end of `range` is out of bounds."]
    fn full_lines_str(&self, range: TextRange) -> &str;

    #[doc = " The number of lines `range` spans."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange};"]
    #[doc = " # use ruff_source_file::LineRanges;"]
    #[doc = ""]
    #[doc = " assert_eq!(\"a\\nb\".count_lines(TextRange::up_to(1.into())), 0);"]
    #[doc = " assert_eq!(\"a\\nb\\r\\nc\".count_lines(TextRange::up_to(3.into())), 1, \"Up to the end of the second line\");"]
    #[doc = " assert_eq!(\"a\\nb\\r\\nc\".count_lines(TextRange::up_to(4.into())), 2, \"In between the line break characters\");"]
    #[doc = " assert_eq!(\"a\\nb\\r\\nc\".count_lines(TextRange::up_to(5.into())), 2);"]
    #[doc = " assert_eq!(\"Single line\".count_lines(TextRange::up_to(13.into())), 0);"]
    #[doc = " assert_eq!(\"out\\nof\\nbounds end\".count_lines(TextRange::up_to(55.into())), 2);"]
    #[doc = " ```"]
    fn count_lines(&self, range: TextRange) -> u32 {
        let mut count = 0;
        let mut line_end = self.line_end(range.start());

        loop {
            let next_line_start = self.full_line_end(line_end);

            if next_line_start == line_end {
                break count;
            }

            if line_end >= range.end() {
                break count;
            }

            count += 1;

            line_end = self.line_end(next_line_start);
        }
    }
}

impl LineRanges for str {
    fn line_start(&self, offset: TextSize) -> TextSize {
        let bytes = self[TextRange::up_to(offset)].as_bytes();
        if let Some(index) = memrchr2(b'\n', b'\r', bytes) {
            // SAFETY: Safe because `index < offset`
            TextSize::try_from(index).unwrap().add(TextSize::from(1))
        } else {
            self.bom_start_offset()
        }
    }

    fn bom_start_offset(&self) -> TextSize {
        if self.starts_with('\u{feff}') {
            '\u{feff}'.text_len()
        } else {
            TextSize::default()
        }
    }

    fn full_line_end(&self, offset: TextSize) -> TextSize {
        let slice = &self[usize::from(offset)..];
        if let Some((index, line_ending)) = find_newline(slice) {
            offset + TextSize::try_from(index).unwrap() + line_ending.text_len()
        } else {
            self.text_len()
        }
    }

    fn line_end(&self, offset: TextSize) -> TextSize {
        let slice = &self[offset.to_usize()..];
        if let Some(index) = memchr2(b'\n', b'\r', slice.as_bytes()) {
            offset + TextSize::try_from(index).unwrap()
        } else {
            self.text_len()
        }
    }

    fn full_line_str(&self, offset: TextSize) -> &str {
        &self[self.full_line_range(offset)]
    }

    fn line_str(&self, offset: TextSize) -> &str {
        &self[self.line_range(offset)]
    }

    fn contains_line_break(&self, range: TextRange) -> bool {
        memchr2(b'\n', b'\r', self[range].as_bytes()).is_some()
    }

    fn lines_str(&self, range: TextRange) -> &str {
        &self[self.lines_range(range)]
    }

    fn full_lines_str(&self, range: TextRange) -> &str {
        &self[self.full_lines_range(range)]
    }
}
