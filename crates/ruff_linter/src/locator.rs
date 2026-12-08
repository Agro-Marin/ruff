use std::cell::OnceCell;

use ruff_source_file::{LineColumn, LineIndex, LineRanges, OneIndexed, SourceCode};
use ruff_text_size::{Ranged, TextLen, TextRange, TextSize};

#[derive(Debug)]
pub struct Locator<'a> {
    contents: &'a str,
    index: OnceCell<LineIndex>,
}

impl<'a> Locator<'a> {
    pub const fn new(contents: &'a str) -> Self {
        Self {
            contents,
            index: OnceCell::new(),
        }
    }

    #[deprecated(
        note = "This is expensive, avoid using outside of the diagnostic phase. Prefer the other `Locator` methods instead."
    )]
    pub(crate) fn compute_line_index(&self, offset: TextSize) -> OneIndexed {
        self.to_index().line_index(offset)
    }

    #[deprecated(
        note = "This is expensive, avoid using outside of the diagnostic phase. Prefer the other `Locator` methods instead."
    )]
    pub(crate) fn compute_source_location(&self, offset: TextSize) -> LineColumn {
        self.to_source_code().line_column(offset)
    }

    pub fn to_index(&self) -> &LineIndex {
        self.index
            .get_or_init(|| LineIndex::from_source_text(self.contents))
    }

    pub fn to_source_code(&self) -> SourceCode<'_, '_> {
        SourceCode::new(self.contents, self.to_index())
    }

    #[inline]
    pub(crate) fn up_to(&self, offset: TextSize) -> &'a str {
        &self.contents[TextRange::up_to(offset)]
    }

    #[inline]
    pub(crate) fn after(&self, offset: TextSize) -> &'a str {
        &self.contents[usize::from(offset)..]
    }

    #[doc = " Finds the closest [`TextSize`] not exceeding the offset for which `is_char_boundary` is"]
    #[doc = " `true`."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # use ruff_text_size::{Ranged, TextRange, TextSize};"]
    #[doc = " # use ruff_linter::Locator;"]
    #[doc = ""]
    #[doc = " let locator = Locator::new(\"Hello\");"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     locator.floor_char_boundary(TextSize::from(0)),"]
    #[doc = "     TextSize::from(0)"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     locator.floor_char_boundary(TextSize::from(5)),"]
    #[doc = "     TextSize::from(5)"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " let locator = Locator::new(\"α\");"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     locator.floor_char_boundary(TextSize::from(0)),"]
    #[doc = "     TextSize::from(0)"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     locator.floor_char_boundary(TextSize::from(1)),"]
    #[doc = "     TextSize::from(0)"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     locator.floor_char_boundary(TextSize::from(2)),"]
    #[doc = "     TextSize::from(2)"]
    #[doc = " );"]
    #[doc = " ```"]
    pub fn floor_char_boundary(&self, offset: TextSize) -> TextSize {
        TextSize::try_from(self.contents.floor_char_boundary(offset.to_usize())).unwrap()
    }

    #[inline]
    pub(crate) fn slice<T: Ranged>(&self, ranged: T) -> &'a str {
        &self.contents[ranged.range()]
    }

    pub const fn contents(&self) -> &'a str {
        self.contents
    }

    pub(crate) const fn len(&self) -> usize {
        self.contents.len()
    }

    pub(crate) fn text_len(&self) -> TextSize {
        self.contents.text_len()
    }
}

impl<'a> Locator<'a> {
    pub(crate) fn full_line_str(&self, offset: TextSize) -> &'a str {
        self.contents.full_line_str(offset)
    }

    pub(crate) fn line_str(&self, offset: TextSize) -> &'a str {
        self.contents.line_str(offset)
    }

    pub(crate) fn lines_str(&self, range: TextRange) -> &'a str {
        self.contents.lines_str(range)
    }
}

impl LineRanges for Locator<'_> {
    #[inline]
    fn line_start(&self, offset: TextSize) -> TextSize {
        self.contents.line_start(offset)
    }

    #[inline]
    fn bom_start_offset(&self) -> TextSize {
        self.contents.bom_start_offset()
    }

    #[inline]
    fn full_line_end(&self, offset: TextSize) -> TextSize {
        self.contents.full_line_end(offset)
    }

    #[inline]
    fn line_end(&self, offset: TextSize) -> TextSize {
        self.contents.line_end(offset)
    }

    #[inline]
    fn full_line_str(&self, offset: TextSize) -> &str {
        self.contents.full_line_str(offset)
    }

    #[inline]
    fn line_str(&self, offset: TextSize) -> &str {
        self.contents.line_str(offset)
    }

    #[inline]
    fn contains_line_break(&self, range: TextRange) -> bool {
        self.contents.contains_line_break(range)
    }

    #[inline]
    fn lines_str(&self, range: TextRange) -> &str {
        self.contents.lines_str(range)
    }

    #[inline]
    fn full_lines_str(&self, range: TextRange) -> &str {
        self.contents.full_lines_str(range)
    }
}
