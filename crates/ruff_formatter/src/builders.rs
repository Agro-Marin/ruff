use std::cell::Cell;
use std::marker::PhantomData;
use std::num::NonZeroU8;

#[allow(clippy::enum_glob_use)]
use Tag::*;
use ruff_text_size::TextRange;

use crate::format_element::tag::{Condition, Tag};
use crate::prelude::tag::{DedentMode, GroupMode, LabelId};
use crate::prelude::*;
use crate::{Argument, Arguments, FormatContext, FormatOptions, GroupId, TextSize, write};
use crate::{Buffer, VecBuffer};

#[doc = " A line break that only gets printed if the enclosing `Group` doesn't fit on a single line."]
#[doc = " It's omitted if the enclosing `Group` fits on a single line."]
#[doc = " A soft line break is identical to a hard line break when not enclosed inside of a `Group`."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Soft line breaks are omitted if the enclosing `Group` fits on a single line"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args![token(\"a,\"), soft_line_break(), token(\"b\")])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a,b\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = " See [`soft_line_break_or_space`] if you want to insert a space between the elements if the enclosing"]
#[doc = " `Group` fits on a single line."]
#[doc = ""]
#[doc = " Soft line breaks are emitted if the enclosing `Group` doesn't fit on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a long word,\"),"]
#[doc = "         soft_line_break(),"]
#[doc = "         token(\"so that the group doesn't fit on a single line\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a long word,\\nso that the group doesn't fit on a single line\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub const fn soft_line_break() -> Line {
    Line::new(LineMode::Soft)
}

#[doc = " A forced line break that are always printed. A hard line break forces any enclosing `Group`"]
#[doc = " to be printed over multiple lines."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " It forces a line break, even if the enclosing `Group` would otherwise fit on a single line."]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a,\"),"]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"b\"),"]
#[doc = "         hard_line_break()"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a,\\nb\\n\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub const fn hard_line_break() -> Line {
    Line::new(LineMode::Hard)
}

#[doc = " A forced empty line. An empty line inserts enough line breaks in the output for"]
#[doc = " the previous and next element to be separated by an empty line."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!("]
#[doc = "     SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a,\"),"]
#[doc = "         empty_line(),"]
#[doc = "         token(\"b\"),"]
#[doc = "         empty_line()"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a,\\n\\nb\\n\\n\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub const fn empty_line() -> Line {
    Line::new(LineMode::Empty)
}

#[doc = " A line break if the enclosing `Group` doesn't fit on a single line, a space otherwise."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " The line breaks are emitted as spaces if the enclosing `Group` fits on a single line:"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a,\"),"]
#[doc = "         soft_line_break_or_space(),"]
#[doc = "         token(\"b\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a, b\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The printer breaks the lines if the enclosing `Group` doesn't fit on a single line:"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format_args, format, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a long word,\"),"]
#[doc = "         soft_line_break_or_space(),"]
#[doc = "         token(\"so that the group doesn't fit on a single line\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a long word,\\nso that the group doesn't fit on a single line\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub const fn soft_line_break_or_space() -> Line {
    Line::new(LineMode::SoftOrSpace)
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub struct Line {
    mode: LineMode,
}

impl Line {
    const fn new(mode: LineMode) -> Self {
        Self { mode }
    }
}

impl<Context> Format<Context> for Line {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Line(self.mode));
        Ok(())
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Line").field(&self.mode).finish()
    }
}

#[doc = " Creates a token that gets written as is to the output. A token must be ASCII only and is not allowed"]
#[doc = " to contain any line breaks or tab characters."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), [token(\"Hello World\")])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"Hello World\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Printing a string literal as a literal requires that the string literal is properly escaped and"]
#[doc = " enclosed in quotes (depending on the target language)."]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " // the tab must be encoded as \\\\t to not literally print a tab character (\"Hello{tab}World\" vs \"Hello\\tWorld\")"]
#[doc = " let elements = format!(SimpleFormatContext::default(), [token(\"\\\"Hello\\\\tWorld\\\"\")])?;"]
#[doc = ""]
#[doc = " assert_eq!(r#\"\"Hello\\tWorld\"\"#, elements.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn token(text: &'static str) -> Token {
    debug_assert!(text.is_ascii(), "Token must be ASCII text only");
    debug_assert!(
        !text.contains(['\n', '\r', '\t']),
        "A token should not contain any newlines or tab characters"
    );

    Token { text }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Token {
    text: &'static str,
}

impl<Context> Format<Context> for Token {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Token { text: self.text });
        Ok(())
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::write!(f, "Token({})", self.text)
    }
}

#[doc = " Creates a source map entry from the passed source `position` to the position in the formatted output."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " // the tab must be encoded as \\\\t to not literally print a tab character (\"Hello{tab}World\" vs \"Hello\\tWorld\")"]
#[doc = " use ruff_text_size::TextSize;"]
#[doc = " use ruff_formatter::SourceMarker;"]
#[doc = ""]
#[doc = ""]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     source_position(TextSize::new(0)),"]
#[doc = "     token(\"\\\"Hello \"),"]
#[doc = "     source_position(TextSize::new(8)),"]
#[doc = "     token(\"'Ruff'\"),"]
#[doc = "     source_position(TextSize::new(14)),"]
#[doc = "     token(\"\\\"\"),"]
#[doc = "     source_position(TextSize::new(20))"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " let printed = elements.print()?;"]
#[doc = ""]
#[doc = " assert_eq!(printed.as_code(), r#\"\"Hello 'Ruff'\"\"#);"]
#[doc = " assert_eq!(printed.sourcemap(), ["]
#[doc = "     SourceMarker { source: TextSize::new(0), dest: TextSize::new(0) },"]
#[doc = "     SourceMarker { source: TextSize::new(8), dest: TextSize::new(7) },"]
#[doc = "     SourceMarker { source: TextSize::new(14), dest: TextSize::new(13) },"]
#[doc = "     SourceMarker { source: TextSize::new(20), dest: TextSize::new(14) },"]
#[doc = " ]);"]
#[doc = ""]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub const fn source_position(position: TextSize) -> SourcePosition {
    SourcePosition(position)
}

#[derive(Eq, PartialEq, Copy, Clone, Debug)]
pub struct SourcePosition(TextSize);

impl<Context> Format<Context> for SourcePosition {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        if let Some(FormatElement::SourcePosition(last_position)) = f.elements().last() {
            if *last_position == self.0 {
                return Ok(());
            }
        }

        f.write_element(FormatElement::SourcePosition(self.0));

        Ok(())
    }
}

pub fn text(text: &str) -> Text<'_> {
    #[cfg(debug_assertions)]
    debug_assert_no_newlines(text);

    Text { text }
}

#[derive(Eq, PartialEq)]
pub struct Text<'a> {
    text: &'a str,
}

impl<Context> Format<Context> for Text<'_>
where
    Context: FormatContext,
{
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Text {
            text: self.text.to_string().into_boxed_str(),
            text_width: TextWidth::from_text(self.text, f.options().indent_width()),
        });

        Ok(())
    }
}

impl std::fmt::Debug for Text<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::write!(f, "Text({})", self.text)
    }
}

pub const fn source_text_slice(range: TextRange) -> SourceTextSliceBuilder {
    SourceTextSliceBuilder { range }
}

#[derive(Eq, PartialEq, Debug)]
pub struct SourceTextSliceBuilder {
    range: TextRange,
}

impl<Context> Format<Context> for SourceTextSliceBuilder
where
    Context: FormatContext,
{
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let source_code = f.context().source_code();
        let slice = source_code.slice(self.range);
        #[cfg(debug_assertions)]
        debug_assert_no_newlines(slice.text(source_code));

        let text_width = TextWidth::from_text(
            slice.text(source_code),
            f.context().options().indent_width(),
        );

        f.write_element(FormatElement::SourceCodeSlice { slice, text_width });

        Ok(())
    }
}

#[cfg(debug_assertions)]
#[track_caller]
fn debug_assert_no_newlines(text: &str) {
    debug_assert!(
        !text.contains('\r'),
        "The content '{text}' contains an unsupported '\\r' line terminator character \
        but text must only use line feeds '\\n' as line separator. \
        Use '\\n' instead of '\\r' and '\\r\\n' to insert a line break in strings."
    );
}

#[doc = " Pushes some content to the end of the current line."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"a\"),"]
#[doc = "     line_suffix(&token(\"c\"), 0),"]
#[doc = "     token(\"b\")"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!(\"abc\", elements.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Provide reserved width for the line suffix to include it during measurement."]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatContext, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     // Breaks"]
#[doc = "     group(&format_args!["]
#[doc = "         if_group_breaks(&token(\"(\")),"]
#[doc = "         soft_block_indent(&format_args![token(\"a\"), line_suffix(&token(\" // a comment\"), 13)]),"]
#[doc = "         if_group_breaks(&token(\")\"))"]
#[doc = "         ]),"]
#[doc = ""]
#[doc = "     // Fits"]
#[doc = "     group(&format_args!["]
#[doc = "         if_group_breaks(&token(\"(\")),"]
#[doc = "         soft_block_indent(&format_args![token(\"a\"), line_suffix(&token(\" // a comment\"), 0)]),"]
#[doc = "         if_group_breaks(&token(\")\"))"]
#[doc = "     ]),"]
#[doc = " ])?;"]
#[doc = " # assert_eq!(\"(\\n\\ta // a comment\\n)a // a comment\", elements.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn line_suffix<Content, Context>(
    inner: &Content,
    reserved_width: u32,
) -> LineSuffix<'_, Context>
where
    Content: Format<Context>,
{
    LineSuffix {
        content: Argument::new(inner),
        reserved_width,
    }
}

#[derive(Copy, Clone)]
pub struct LineSuffix<'a, Context> {
    content: Argument<'a, Context>,
    reserved_width: u32,
}

impl<Context> Format<Context> for LineSuffix<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartLineSuffix {
            reserved_width: self.reserved_width,
        }));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndLineSuffix));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for LineSuffix<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LineSuffix").field(&"{{content}}").finish()
    }
}

#[doc = " Inserts a boundary for line suffixes that forces the printer to print all pending line suffixes."]
#[doc = " Helpful if a line suffix shouldn't pass a certain point."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " Forces the line suffix \"c\" to be printed before the token `d`."]
#[doc = " ```"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn  main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"a\"),"]
#[doc = "     line_suffix(&token(\"c\"), 0),"]
#[doc = "     token(\"b\"),"]
#[doc = "     line_suffix_boundary(),"]
#[doc = "     token(\"d\")"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"abc\\nd\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub const fn line_suffix_boundary() -> LineSuffixBoundary {
    LineSuffixBoundary
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct LineSuffixBoundary;

impl<Context> Format<Context> for LineSuffixBoundary {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::LineSuffixBoundary);

        Ok(())
    }
}

#[doc = " Marks some content with a label."]
#[doc = ""]
#[doc = " This does not directly influence how this content will be printed, but some"]
#[doc = " parts of the formatter may inspect the [labelled element](Tag::StartLabelled)"]
#[doc = " using [`FormatElements::has_label`]."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{format, write, LineWidth};"]
#[doc = ""]
#[doc = " #[derive(Debug, Copy, Clone)]"]
#[doc = " enum MyLabels {"]
#[doc = "     Main"]
#[doc = " }"]
#[doc = ""]
#[doc = " impl tag::LabelDefinition for MyLabels {"]
#[doc = "     fn value(&self) -> u64 {"]
#[doc = "         *self as u64"]
#[doc = "     }"]
#[doc = ""]
#[doc = "     fn name(&self) -> &'static str {"]
#[doc = "         match self {"]
#[doc = "             Self::Main => \"Main\""]
#[doc = "         }"]
#[doc = "     }"]
#[doc = " }"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!("]
#[doc = "     SimpleFormatContext::default(),"]
#[doc = "     [format_with(|f| {"]
#[doc = "         let mut recording = f.start_recording();"]
#[doc = "         write!(recording, ["]
#[doc = "             labelled("]
#[doc = "                 LabelId::of(MyLabels::Main),"]
#[doc = "                 &token(\"'I have a label'\")"]
#[doc = "             )"]
#[doc = "         ])?;"]
#[doc = ""]
#[doc = "         let recorded = recording.stop();"]
#[doc = ""]
#[doc = "         let is_labelled = recorded.first().is_some_and( |element| element.has_label(LabelId::of(MyLabels::Main)));"]
#[doc = ""]
#[doc = "         if is_labelled {"]
#[doc = "             write!(f, [token(\" has label `Main`\")])"]
#[doc = "         } else {"]
#[doc = "             write!(f, [token(\" doesn't have label `Main`\")])"]
#[doc = "         }"]
#[doc = "     })]"]
#[doc = " )?;"]
#[doc = ""]
#[doc = " assert_eq!(\"'I have a label' has label `Main`\", formatted.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " ## Alternatives"]
#[doc = ""]
#[doc = " Use `Memoized.inspect(f)?.has_label(LabelId::of::<SomeLabelId>()` if you need to know if some content breaks that should"]
#[doc = " only be written later."]
#[inline]
pub fn labelled<Content, Context>(
    label_id: LabelId,
    content: &Content,
) -> FormatLabelled<'_, Context>
where
    Content: Format<Context>,
{
    FormatLabelled {
        label_id,
        content: Argument::new(content),
    }
}

#[derive(Copy, Clone)]
pub struct FormatLabelled<'a, Context> {
    label_id: LabelId,
    content: Argument<'a, Context>,
}

impl<Context> Format<Context> for FormatLabelled<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartLabelled(self.label_id)));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndLabelled));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for FormatLabelled<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Label")
            .field(&self.label_id)
            .field(&"{{content}}")
            .finish()
    }
}

#[doc = " Inserts a single space. Allows to separate different tokens."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::format;"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " // the tab must be encoded as \\\\t to not literally print a tab character (\"Hello{tab}World\" vs \"Hello\\tWorld\")"]
#[doc = " let elements = format!(SimpleFormatContext::default(), [token(\"a\"), space(), token(\"b\")])?;"]
#[doc = ""]
#[doc = " assert_eq!(\"a b\", elements.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub const fn space() -> Space {
    Space
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct Space;

impl<Context> Format<Context> for Space {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Space);

        Ok(())
    }
}

#[doc = " It adds a level of indentation to the given content"]
#[doc = ""]
#[doc = " It doesn't add any line breaks at the edges of the content, meaning that"]
#[doc = " the line breaks have to be manually added."]
#[doc = ""]
#[doc = " This helper should be used only in rare cases, instead you should rely more on"]
#[doc = " [`block_indent`] and [`soft_block_indent`]"]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let block = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"switch {\"),"]
#[doc = "     block_indent(&format_args!["]
#[doc = "         token(\"default:\"),"]
#[doc = "         indent(&format_args!["]
#[doc = "             // this is where we want to use a"]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"break;\"),"]
#[doc = "         ])"]
#[doc = "     ]),"]
#[doc = "     token(\"}\"),"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"switch {\\n\\tdefault:\\n\\t\\tbreak;\\n}\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn indent<Content, Context>(content: &Content) -> Indent<'_, Context>
where
    Content: Format<Context>,
{
    Indent {
        content: Argument::new(content),
    }
}

#[derive(Copy, Clone)]
pub struct Indent<'a, Context> {
    content: Argument<'a, Context>,
}

impl<Context> Format<Context> for Indent<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartIndent));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndIndent));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for Indent<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Indent").field(&"{{content}}").finish()
    }
}

#[doc = " It reduces the indentation for the given content depending on the closest [indent] or [align] parent element."]
#[doc = " - [align] Undoes the spaces added by [align]"]
#[doc = " - [indent] Reduces the indentation level by one"]
#[doc = ""]
#[doc = " This is a No-op if the indentation level is zero."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let block = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"root\"),"]
#[doc = "     align(2, &format_args!["]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"aligned\"),"]
#[doc = "         dedent(&format_args!["]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"not aligned\"),"]
#[doc = "         ]),"]
#[doc = "         dedent(&indent(&format_args!["]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"Indented, not aligned\")"]
#[doc = "         ]))"]
#[doc = "     ]),"]
#[doc = "     dedent(&format_args!["]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"Dedent on root level is a no-op.\")"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"root\\n  aligned\\nnot aligned\\n\\tIndented, not aligned\\nDedent on root level is a no-op.\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn dedent<Content, Context>(content: &Content) -> Dedent<'_, Context>
where
    Content: Format<Context>,
{
    Dedent {
        content: Argument::new(content),
        mode: DedentMode::Level,
    }
}

#[derive(Copy, Clone)]
pub struct Dedent<'a, Context> {
    content: Argument<'a, Context>,
    mode: DedentMode,
}

impl<Context> Format<Context> for Dedent<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartDedent(self.mode)));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndDedent));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for Dedent<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Dedent").field(&"{{content}}").finish()
    }
}

#[doc = " It resets the indent document so that the content will be printed at the start of the line."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let block = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"root\"),"]
#[doc = "     indent(&format_args!["]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"indent level 1\"),"]
#[doc = "         indent(&format_args!["]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"indent level 2\"),"]
#[doc = "             align(2, &format_args!["]
#[doc = "                 hard_line_break(),"]
#[doc = "                 token(\"two space align\"),"]
#[doc = "                 dedent_to_root(&format_args!["]
#[doc = "                     hard_line_break(),"]
#[doc = "                     token(\"starts at the beginning of the line\")"]
#[doc = "                 ]),"]
#[doc = "             ]),"]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"end indent level 2\"),"]
#[doc = "         ])"]
#[doc = "  ]),"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"root\\n\\tindent level 1\\n\\t\\tindent level 2\\n\\t\\t  two space align\\nstarts at the beginning of the line\\n\\t\\tend indent level 2\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " ## Prettier"]
#[doc = ""]
#[doc = " This resembles the behaviour of Prettier's `align(Number.NEGATIVE_INFINITY, content)` IR element."]
#[inline]
pub fn dedent_to_root<Content, Context>(content: &Content) -> Dedent<'_, Context>
where
    Content: Format<Context>,
{
    Dedent {
        content: Argument::new(content),
        mode: DedentMode::Root,
    }
}

#[doc = " Aligns its content by indenting the content by `count` spaces."]
#[doc = ""]
#[doc = " [align] is a variant of `[indent]` that indents its content by a specified number of spaces rather than"]
#[doc = " using the configured indent character (tab or a specified number of spaces)."]
#[doc = ""]
#[doc = " You should use [align] when you want to indent a content by a specific number of spaces."]
#[doc = " Using [indent] is preferred in all other situations as it respects the users preferred indent character."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ## Tab indentation"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use std::num::NonZeroU8;"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let block = format!(SimpleFormatContext::default(), ["]
#[doc = "     token(\"a\"),"]
#[doc = "     hard_line_break(),"]
#[doc = "     token(\"?\"),"]
#[doc = "     space(),"]
#[doc = "     align(2, &format_args!["]
#[doc = "         token(\"function () {\"),"]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"}\"),"]
#[doc = "     ]),"]
#[doc = "     hard_line_break(),"]
#[doc = "     token(\":\"),"]
#[doc = "     space(),"]
#[doc = "     align(2, &format_args!["]
#[doc = "         token(\"function () {\"),"]
#[doc = "         block_indent(&token(\"console.log('test');\")),"]
#[doc = "         token(\"}\"),"]
#[doc = "     ]),"]
#[doc = "     token(\";\")"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a\\n? function () {\\n  }\\n: function () {\\n\\t\\tconsole.log('test');\\n  };\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " You can see that:"]
#[doc = ""]
#[doc = " - the printer indents the function's `}` by two spaces because it is inside of an `align`."]
#[doc = " - the block `console.log` gets indented by two tabs."]
#[doc = "   This is because `align` increases the indentation level by one (same as `indent`)"]
#[doc = "   if you nest an `indent` inside an `align`."]
#[doc = "   Meaning that, `align > ... > indent` results in the same indentation as `indent > ... > indent`."]
#[doc = ""]
#[doc = " ## Spaces indentation"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use std::num::NonZeroU8;"]
#[doc = " use ruff_formatter::{format, format_args, IndentStyle, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " use ruff_formatter::IndentWidth;"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     indent_style: IndentStyle::Space,"]
#[doc = "     indent_width: IndentWidth::try_from(4).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let block = format!(context, ["]
#[doc = "     token(\"a\"),"]
#[doc = "     hard_line_break(),"]
#[doc = "     token(\"?\"),"]
#[doc = "     space(),"]
#[doc = "     align(2, &format_args!["]
#[doc = "         token(\"function () {\"),"]
#[doc = "         hard_line_break(),"]
#[doc = "         token(\"}\"),"]
#[doc = "     ]),"]
#[doc = "     hard_line_break(),"]
#[doc = "     token(\":\"),"]
#[doc = "     space(),"]
#[doc = "     align(2, &format_args!["]
#[doc = "         token(\"function () {\"),"]
#[doc = "         block_indent(&token(\"console.log('test');\")),"]
#[doc = "         token(\"}\"),"]
#[doc = "     ]),"]
#[doc = "     token(\";\")"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a\\n? function () {\\n  }\\n: function () {\\n      console.log('test');\\n  };\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The printing of `align` differs if using spaces as indentation sequence *and* it contains an `indent`."]
#[doc = " You can see the difference when comparing the indentation of the `console.log(...)` expression to the previous example:"]
#[doc = ""]
#[doc = " - tab indentation: Printer indents the expression with two tabs because the `align` increases the indentation level."]
#[doc = " - space indentation: Printer indents the expression by 4 spaces (one indentation level) **and** 2 spaces for the align."]
pub fn align<Content, Context>(count: u8, content: &Content) -> Align<'_, Context>
where
    Content: Format<Context>,
{
    Align {
        count: NonZeroU8::new(count).expect("Alignment count must be a non-zero number."),
        content: Argument::new(content),
    }
}

#[derive(Copy, Clone)]
pub struct Align<'a, Context> {
    count: NonZeroU8,
    content: Argument<'a, Context>,
}

impl<Context> Format<Context> for Align<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartAlign(tag::Align(self.count))));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndAlign));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for Align<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Align")
            .field("count", &self.count)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " Inserts a hard line break before and after the content and increases the indentation level for the content by one."]
#[doc = ""]
#[doc = " Block indents indent a block of code, such as in a function body, and therefore insert a line"]
#[doc = " break before and after the content."]
#[doc = ""]
#[doc = " Doesn't create an indentation if the passed in content is empty."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let block = format!["]
#[doc = "     SimpleFormatContext::default(),"]
#[doc = "     ["]
#[doc = "         token(\"{\"),"]
#[doc = "         block_indent(&format_args!["]
#[doc = "             token(\"let a = 10;\"),"]
#[doc = "             hard_line_break(),"]
#[doc = "             token(\"let c = a + 5;\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"}\"),"]
#[doc = "     ]"]
#[doc = " ]?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"{\\n\\tlet a = 10;\\n\\tlet c = a + 5;\\n}\","]
#[doc = "     block.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn block_indent<Context>(content: &impl Format<Context>) -> BlockIndent<'_, Context> {
    BlockIndent {
        content: Argument::new(content),
        mode: IndentMode::Block,
    }
}

#[doc = " Indents the content by inserting a line break before and after the content and increasing"]
#[doc = " the indentation level for the content by one if the enclosing group doesn't fit on a single line."]
#[doc = " Doesn't change the formatting if the enclosing group fits on a single line."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Indents the content by one level and puts in new lines if the enclosing `Group` doesn't fit on a single line"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"'First string',\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"'second string',\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[\\n\\t'First string',\\n\\t'second string',\\n]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Doesn't change the formatting if the enclosing `Group` fits on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"5,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"10\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[5, 10]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn soft_block_indent<Context>(content: &impl Format<Context>) -> BlockIndent<'_, Context> {
    BlockIndent {
        content: Argument::new(content),
        mode: IndentMode::Soft,
    }
}

#[doc = " If the enclosing `Group` doesn't fit on a single line, inserts a line break and indent."]
#[doc = " Otherwise, just inserts a space."]
#[doc = ""]
#[doc = " Line indents are used to break a single line of code, and therefore only insert a line"]
#[doc = " break before the content and not after the content."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Indents the content by one level and puts in new lines if the enclosing `Group` doesn't"]
#[doc = " fit on a single line. Otherwise, just inserts a space."]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"name\"),"]
#[doc = "         space(),"]
#[doc = "         token(\"=\"),"]
#[doc = "         soft_line_indent_or_space(&format_args!["]
#[doc = "             token(\"firstName\"),"]
#[doc = "             space(),"]
#[doc = "             token(\"+\"),"]
#[doc = "             space(),"]
#[doc = "             token(\"lastName\"),"]
#[doc = "         ]),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"name =\\n\\tfirstName + lastName\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Only adds a space if the enclosing `Group` fits on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"a\"),"]
#[doc = "         space(),"]
#[doc = "         token(\"=\"),"]
#[doc = "         soft_line_indent_or_space(&token(\"10\")),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a = 10\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn soft_line_indent_or_space<Context>(
    content: &impl Format<Context>,
) -> BlockIndent<'_, Context> {
    BlockIndent {
        content: Argument::new(content),
        mode: IndentMode::SoftLineOrSpace,
    }
}

#[derive(Copy, Clone)]
pub struct BlockIndent<'a, Context> {
    content: Argument<'a, Context>,
    mode: IndentMode,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum IndentMode {
    Soft,
    Block,
    SoftSpace,
    SoftLineOrSpace,
}

impl<Context> Format<Context> for BlockIndent<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let snapshot = f.snapshot();

        f.write_element(FormatElement::Tag(StartIndent));

        match self.mode {
            IndentMode::Soft => write!(f, [soft_line_break()])?,
            IndentMode::Block => write!(f, [hard_line_break()])?,
            IndentMode::SoftLineOrSpace | IndentMode::SoftSpace => {
                write!(f, [soft_line_break_or_space()])?;
            }
        }

        let is_empty = {
            let mut recording = f.start_recording();
            recording.write_fmt(Arguments::from(&self.content))?;
            recording.stop().is_empty()
        };

        if is_empty {
            f.restore_snapshot(snapshot);
            return Ok(());
        }

        f.write_element(FormatElement::Tag(EndIndent));

        match self.mode {
            IndentMode::Soft => write!(f, [soft_line_break()]),
            IndentMode::Block => write!(f, [hard_line_break()]),
            IndentMode::SoftSpace => write!(f, [soft_line_break_or_space()]),
            IndentMode::SoftLineOrSpace => Ok(()),
        }
    }
}

impl<Context> std::fmt::Debug for BlockIndent<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.mode {
            IndentMode::Soft => "SoftBlockIndent",
            IndentMode::Block => "HardBlockIndent",
            IndentMode::SoftLineOrSpace => "SoftLineIndentOrSpace",
            IndentMode::SoftSpace => "SoftSpaceBlockIndent",
        };

        f.debug_tuple(name).field(&"{{content}}").finish()
    }
}

#[doc = " Adds spaces around the content if its enclosing group fits on a line, otherwise indents the content and separates it by line breaks."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Adds line breaks and indents the content if the enclosing group doesn't fit on the line."]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(10).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"{\"),"]
#[doc = "         soft_space_or_block_indent(&format_args!["]
#[doc = "             token(\"aPropertyThatExceeds\"),"]
#[doc = "             token(\":\"),"]
#[doc = "             space(),"]
#[doc = "             token(\"'line width'\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"}\")"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"{\\n\\taPropertyThatExceeds: 'line width'\\n}\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Adds spaces around the content if the group fits on the line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"{\"),"]
#[doc = "         soft_space_or_block_indent(&format_args!["]
#[doc = "             token(\"a\"),"]
#[doc = "             token(\":\"),"]
#[doc = "             space(),"]
#[doc = "             token(\"5\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"}\")"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"{ a: 5 }\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub fn soft_space_or_block_indent<Context>(
    content: &impl Format<Context>,
) -> BlockIndent<'_, Context> {
    BlockIndent {
        content: Argument::new(content),
        mode: IndentMode::SoftSpace,
    }
}

#[doc = " Creates a logical `Group` around the content that should either consistently be printed on a single line"]
#[doc = " or broken across multiple lines."]
#[doc = ""]
#[doc = " The printer will try to print the content of the `Group` on a single line, ignoring all soft line breaks and"]
#[doc = " emitting spaces for soft line breaks or spaces. The printer tracks back if it isn't successful either"]
#[doc = " because it encountered a hard line break, or because printing the `Group` on a single line exceeds"]
#[doc = " the configured line width, and thus it must print all its content on multiple lines,"]
#[doc = " emitting line breaks for all line break kinds."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " `Group` that fits on a single line"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"1,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[1, 2, 3]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The printer breaks the `Group` over multiple lines if its content doesn't fit on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(20).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"'Good morning! How are you today?',\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[\\n\\t'Good morning! How are you today?',\\n\\t2,\\n\\t3\\n]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn group<Context>(content: &impl Format<Context>) -> Group<'_, Context> {
    Group {
        content: Argument::new(content),
        id: None,
        should_expand: false,
    }
}

#[derive(Copy, Clone)]
pub struct Group<'a, Context> {
    content: Argument<'a, Context>,
    id: Option<GroupId>,
    should_expand: bool,
}

impl<Context> Group<'_, Context> {
    #[must_use]
    pub fn with_id(mut self, group_id: Option<GroupId>) -> Self {
        self.id = group_id;
        self
    }

    #[must_use]
    pub fn should_expand(mut self, should_expand: bool) -> Self {
        self.should_expand = should_expand;
        self
    }
}

impl<Context> Format<Context> for Group<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let mode = if self.should_expand {
            GroupMode::Expand
        } else {
            GroupMode::Flat
        };

        f.write_element(FormatElement::Tag(StartGroup(
            tag::Group::new().with_id(self.id).with_mode(mode),
        )));

        Arguments::from(&self.content).fmt(f)?;

        f.write_element(FormatElement::Tag(EndGroup));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for Group<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Group")
            .field("id", &self.id)
            .field("should_expand", &self.should_expand)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " Content that may get parenthesized if it exceeds the configured line width but only if the parenthesized"]
#[doc = " layout doesn't exceed the line width too, in which case it falls back to the flat layout."]
#[doc = ""]
#[doc = " This IR is identical to the following [`best_fitting`] layout but is implemented as custom IR for"]
#[doc = " better performance."]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::format_args;"]
#[doc = ""]
#[doc = " let format_expression = format_with(|f: &mut Formatter<SimpleFormatContext>| token(\"A long string\").fmt(f));"]
#[doc = " let _ = best_fitting!["]
#[doc = "     // ---------------------------------------------------------------------"]
#[doc = "     // Variant 1:"]
#[doc = "     // Try to fit the expression without any parentheses"]
#[doc = "     group(&format_expression),"]
#[doc = "     // ---------------------------------------------------------------------"]
#[doc = "     // Variant 2:"]
#[doc = "     // Try to fit the expression by adding parentheses and indenting the expression."]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"(\"),"]
#[doc = "         soft_block_indent(&format_expression),"]
#[doc = "         token(\")\")"]
#[doc = "     ])"]
#[doc = "     .should_expand(true),"]
#[doc = "     // ---------------------------------------------------------------------"]
#[doc = "     // Variant 3: Fallback, no parentheses"]
#[doc = "     // Expression doesn't fit regardless of adding the parentheses. Remove the parentheses again."]
#[doc = "     group(&format_expression).should_expand(true)"]
#[doc = " ]"]
#[doc = " // Measure all lines, to avoid that the printer decides that this fits right after hitting"]
#[doc = " // the `(`."]
#[doc = " .with_mode(BestFittingMode::AllLines)        ;"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The element breaks from left-to-right because it uses the unintended version as *expanded* layout, the same as the above showed best fitting example."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ### Content that fits into the configured line width."]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::{format, PrintResult, write};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = "     let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
#[doc = "         write!(f, ["]
#[doc = "             token(\"aLongerVariableName = \"),"]
#[doc = "             best_fit_parenthesize(&token(\"'a string that fits into the configured line width'\"))"]
#[doc = "         ])"]
#[doc = "     })])?;"]
#[doc = ""]
#[doc = "     assert_eq!(formatted.print()?.as_code(), \"aLongerVariableName = 'a string that fits into the configured line width'\");"]
#[doc = "     # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " ### Content that fits parenthesized"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::{format, PrintResult, write};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = "     let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
#[doc = "         write!(f, ["]
#[doc = "             token(\"aLongerVariableName = \"),"]
#[doc = "             best_fit_parenthesize(&token(\"'a string that exceeds configured line width but fits parenthesized'\"))"]
#[doc = "         ])"]
#[doc = "     })])?;"]
#[doc = ""]
#[doc = "     assert_eq!(formatted.print()?.as_code(), \"aLongerVariableName = (\\n\\t'a string that exceeds configured line width but fits parenthesized'\\n)\");"]
#[doc = "     # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " ### Content that exceeds the line width, parenthesized or not"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::{format, PrintResult, write};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = "     let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
#[doc = "         write!(f, ["]
#[doc = "             token(\"aLongerVariableName = \"),"]
#[doc = "             best_fit_parenthesize(&token(\"'a string that exceeds the configured line width and even parenthesizing doesn't make it fit'\"))"]
#[doc = "         ])"]
#[doc = "     })])?;"]
#[doc = ""]
#[doc = "     assert_eq!(formatted.print()?.as_code(), \"aLongerVariableName = 'a string that exceeds the configured line width and even parenthesizing doesn't make it fit'\");"]
#[doc = "     # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn best_fit_parenthesize<Context>(
    content: &impl Format<Context>,
) -> BestFitParenthesize<'_, Context> {
    BestFitParenthesize {
        content: Argument::new(content),
        group_id: None,
    }
}

#[derive(Copy, Clone)]
pub struct BestFitParenthesize<'a, Context> {
    content: Argument<'a, Context>,
    group_id: Option<GroupId>,
}

impl<Context> BestFitParenthesize<'_, Context> {
    #[must_use]
    pub fn with_group_id(mut self, group_id: Option<GroupId>) -> Self {
        self.group_id = group_id;
        self
    }
}

impl<Context> Format<Context> for BestFitParenthesize<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartBestFitParenthesize {
            id: self.group_id,
        }));

        Arguments::from(&self.content).fmt(f)?;

        f.write_element(FormatElement::Tag(EndBestFitParenthesize));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for BestFitParenthesize<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BestFitParenthesize")
            .field("group_id", &self.group_id)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " Sets the `condition` for the group. The element will behave as a regular group if `condition` is met,"]
#[doc = " and as *ungrouped* content if the condition is not met."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " Only expand before operators if the parentheses are necessary."]
#[doc = ""]
#[doc = " ```"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " use ruff_formatter::Formatted;"]
#[doc = " let content = format_with(|f| {"]
#[doc = "     let parentheses_id = f.group_id(\"parentheses\");"]
#[doc = "     group(&format_args!["]
#[doc = "         if_group_breaks(&token(\"(\")),"]
#[doc = "         indent_if_group_breaks(&format_args!["]
#[doc = "             soft_line_break(),"]
#[doc = "             conditional_group(&format_args!["]
#[doc = "                 token(\"'aaaaaaa'\"),"]
#[doc = "                 soft_line_break_or_space(),"]
#[doc = "                 token(\"+\"),"]
#[doc = "                 space(),"]
#[doc = "                 fits_expanded(&conditional_group(&format_args!["]
#[doc = "                     token(\"[\"),"]
#[doc = "                     soft_block_indent(&format_args!["]
#[doc = "                         token(\"'Good morning!',\"),"]
#[doc = "                         soft_line_break_or_space(),"]
#[doc = "                         token(\"'How are you?'\"),"]
#[doc = "                     ]),"]
#[doc = "                     token(\"]\"),"]
#[doc = "                 ], tag::Condition::if_group_fits_on_line(parentheses_id))),"]
#[doc = "                 soft_line_break_or_space(),"]
#[doc = "                 token(\"+\"),"]
#[doc = "                 space(),"]
#[doc = "                 conditional_group(&format_args!["]
#[doc = "                     token(\"'bbbb'\"),"]
#[doc = "                     soft_line_break_or_space(),"]
#[doc = "                     token(\"and\"),"]
#[doc = "                     space(),"]
#[doc = "                     token(\"'c'\")"]
#[doc = "                 ], tag::Condition::if_group_fits_on_line(parentheses_id))"]
#[doc = "             ], tag::Condition::if_breaks()),"]
#[doc = "         ], parentheses_id),"]
#[doc = "         soft_line_break(),"]
#[doc = "         if_group_breaks(&token(\")\"))"]
#[doc = "     ])"]
#[doc = "     .with_id(Some(parentheses_id))"]
#[doc = "     .fmt(f)"]
#[doc = " });"]
#[doc = ""]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [content])?;"]
#[doc = " let document = formatted.into_document();"]
#[doc = ""]
#[doc = " // All content fits"]
#[doc = " let all_fits = Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(65).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " }));"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"'aaaaaaa' + ['Good morning!', 'How are you?'] + 'bbbb' and 'c'\","]
#[doc = "     all_fits.print()?.as_code()"]
#[doc = " );"]
#[doc = ""]
#[doc = " // The parentheses group fits, because it can expand the list,"]
#[doc = " let list_expanded = Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(21).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " }));"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"'aaaaaaa' + [\\n\\t'Good morning!',\\n\\t'How are you?'\\n] + 'bbbb' and 'c'\","]
#[doc = "     list_expanded.print()?.as_code()"]
#[doc = " );"]
#[doc = ""]
#[doc = " // It is necessary to split all groups to fit the content"]
#[doc = " let all_expanded = Formatted::new(document, SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(11).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " }));"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"(\\n\\t'aaaaaaa'\\n\\t+ [\\n\\t\\t'Good morning!',\\n\\t\\t'How are you?'\\n\\t]\\n\\t+ 'bbbb'\\n\\tand 'c'\\n)\","]
#[doc = "     all_expanded.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn conditional_group<Content, Context>(
    content: &Content,
    condition: Condition,
) -> ConditionalGroup<'_, Context>
where
    Content: Format<Context>,
{
    ConditionalGroup {
        content: Argument::new(content),
        condition,
    }
}

#[derive(Clone)]
pub struct ConditionalGroup<'content, Context> {
    content: Argument<'content, Context>,
    condition: Condition,
}

impl<Context> Format<Context> for ConditionalGroup<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartConditionalGroup(
            tag::ConditionalGroup::new(self.condition),
        )));
        f.write_fmt(Arguments::from(&self.content))?;
        f.write_element(FormatElement::Tag(EndConditionalGroup));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for ConditionalGroup<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConditionalGroup")
            .field("condition", &self.condition)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " IR element that forces the parent group to print in expanded mode."]
#[doc = ""]
#[doc = " Has no effect if used outside of a group or element that introduce implicit groups (fill element)."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"'Good morning! How are you today?',\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             expand_parent(), // Forces the parent to expand"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[\\n\\t'Good morning! How are you today?',\\n\\t2,\\n\\t3\\n]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " # Prettier"]
#[doc = " Equivalent to Prettier's `break_parent` IR element"]
pub const fn expand_parent() -> ExpandParent {
    ExpandParent
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct ExpandParent;

impl<Context> Format<Context> for ExpandParent {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::ExpandParent);

        Ok(())
    }
}

#[doc = " Adds a conditional content that is emitted only if it isn't inside an enclosing `Group` that"]
#[doc = " is printed on a single line. The element allows, for example, to insert a trailing comma after the last"]
#[doc = " array element only if the array doesn't fit on a single line."]
#[doc = ""]
#[doc = " The element has no special meaning if used outside of a `Group`. In that case, the content is always emitted."]
#[doc = ""]
#[doc = " If you're looking for a way to only print something if the `Group` fits on a single line see [`self::if_group_fits_on_line`]."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Omits the trailing comma for the last array element if the `Group` fits on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let elements = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"1,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "             if_group_breaks(&token(\",\"))"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[1, 2, 3]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Prints the trailing comma for the last array element if the `Group` doesn't fit on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format_args, format, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(20).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let elements = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"'A somewhat longer string to force a line break',\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "             if_group_breaks(&token(\",\"))"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[\\n\\t'A somewhat longer string to force a line break',\\n\\t2,\\n\\t3,\\n]\","]
#[doc = "     elements.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn if_group_breaks<Content, Context>(content: &Content) -> IfGroupBreaks<'_, Context>
where
    Content: Format<Context>,
{
    IfGroupBreaks {
        content: Argument::new(content),
        group_id: None,
        mode: PrintMode::Expanded,
    }
}

#[doc = " Adds a conditional content specific for `Group`s that fit on a single line. The content isn't"]
#[doc = " emitted for `Group`s spanning multiple lines."]
#[doc = ""]
#[doc = " See [`if_group_breaks`] if you're looking for a way to print content only for groups spanning multiple lines."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Adds the trailing comma for the last array element if the `Group` fits on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!(SimpleFormatContext::default(), ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"1,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "             if_group_fits_on_line(&token(\",\"))"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[1, 2, 3,]\","]
#[doc = "     formatted.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Omits the trailing comma for the last array element if the `Group` doesn't fit on a single line"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(20).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let formatted = format!(context, ["]
#[doc = "     group(&format_args!["]
#[doc = "         token(\"[\"),"]
#[doc = "         soft_block_indent(&format_args!["]
#[doc = "             token(\"'A somewhat longer string to force a line break',\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"2,\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"3\"),"]
#[doc = "             if_group_fits_on_line(&token(\",\"))"]
#[doc = "         ]),"]
#[doc = "         token(\"]\"),"]
#[doc = "     ])"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"[\\n\\t'A somewhat longer string to force a line break',\\n\\t2,\\n\\t3\\n]\","]
#[doc = "     formatted.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn if_group_fits_on_line<Content, Context>(flat_content: &Content) -> IfGroupBreaks<'_, Context>
where
    Content: Format<Context>,
{
    IfGroupBreaks {
        mode: PrintMode::Flat,
        group_id: None,
        content: Argument::new(flat_content),
    }
}

#[derive(Copy, Clone)]
pub struct IfGroupBreaks<'a, Context> {
    content: Argument<'a, Context>,
    group_id: Option<GroupId>,
    mode: PrintMode,
}

impl<Context> IfGroupBreaks<'_, Context> {
    #[doc = " Inserts some content that the printer only prints if the group with the specified `group_id`"]
    #[doc = " is printed in multiline mode. The referred group must appear before this element in the document"]
    #[doc = " but doesn't have to one of its ancestors."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " Prints the trailing comma if the array group doesn't fit. The `group_id` is necessary"]
    #[doc = " because `fill` creates an implicit group around each item and tries to print the item in flat mode."]
    #[doc = " The item `[4]` in this example fits on a single line but the trailing comma should still be printed"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_formatter::{format, format_args, write, LineWidth, SimpleFormatOptions};"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
    #[doc = "     line_width: LineWidth::try_from(20).unwrap(),"]
    #[doc = "     ..SimpleFormatOptions::default()"]
    #[doc = " });"]
    #[doc = ""]
    #[doc = " let formatted = format!(context, [format_with(|f| {"]
    #[doc = "     let group_id = f.group_id(\"array\");"]
    #[doc = ""]
    #[doc = "     write!(f, ["]
    #[doc = "         group("]
    #[doc = "             &format_args!["]
    #[doc = "                 token(\"[\"),"]
    #[doc = "                 soft_block_indent(&format_with(|f| {"]
    #[doc = "                     f.fill()"]
    #[doc = "                         .entry(&soft_line_break_or_space(), &token(\"1,\"))"]
    #[doc = "                         .entry(&soft_line_break_or_space(), &token(\"234568789,\"))"]
    #[doc = "                         .entry(&soft_line_break_or_space(), &token(\"3456789,\"))"]
    #[doc = "                         .entry(&soft_line_break_or_space(), &format_args!("]
    #[doc = "                             token(\"[\"),"]
    #[doc = "                             soft_block_indent(&token(\"4\")),"]
    #[doc = "                             token(\"]\"),"]
    #[doc = "                             if_group_breaks(&token(\",\")).with_group_id(Some(group_id))"]
    #[doc = "                         ))"]
    #[doc = "                     .finish()"]
    #[doc = "                 })),"]
    #[doc = "                 token(\"]\")"]
    #[doc = "             ],"]
    #[doc = "         ).with_id(Some(group_id))"]
    #[doc = "     ])"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     \"[\\n\\t1, 234568789,\\n\\t3456789, [4],\\n]\","]
    #[doc = "     formatted.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    #[must_use]
    pub fn with_group_id(mut self, group_id: Option<GroupId>) -> Self {
        self.group_id = group_id;
        self
    }
}

impl<Context> Format<Context> for IfGroupBreaks<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartConditionalContent(
            Condition::new(self.mode).with_group_id(self.group_id),
        )));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndConditionalContent));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for IfGroupBreaks<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.mode {
            PrintMode::Flat => "IfGroupFitsOnLine",
            PrintMode::Expanded => "IfGroupBreaks",
        };

        f.debug_struct(name)
            .field("group_id", &self.group_id)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " Increases the indent level by one if the group with the specified id breaks."]
#[doc = ""]
#[doc = " This IR has the same semantics as using [`if_group_breaks`] and [`if_group_fits_on_line`] together."]
#[doc = ""]
#[doc = " ```"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = " # use ruff_formatter::write;"]
#[doc = " # let format = format_with(|f: &mut Formatter<SimpleFormatContext>| {"]
#[doc = " let id = f.group_id(\"head\");"]
#[doc = ""]
#[doc = " write!(f, ["]
#[doc = "     group(&token(\"Head\")).with_id(Some(id)),"]
#[doc = "     if_group_breaks(&indent(&token(\"indented\"))).with_group_id(Some(id)),"]
#[doc = "     if_group_fits_on_line(&token(\"indented\")).with_group_id(Some(id))"]
#[doc = " ])"]
#[doc = ""]
#[doc = " # });"]
#[doc = " ```"]
#[doc = ""]
#[doc = " If you want to indent some content if the enclosing group breaks, use [`indent`]."]
#[doc = ""]
#[doc = " Use [`if_group_breaks`] or [`if_group_fits_on_line`] if the fitting and breaking content differs more than just the"]
#[doc = " indentation level."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " Indent the body of an arrow function if the group wrapping the signature breaks:"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions, write};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let content = format_with(|f| {"]
#[doc = "     let group_id = f.group_id(\"header\");"]
#[doc = ""]
#[doc = "     write!(f, ["]
#[doc = "         group(&token(\"(aLongHeaderThatBreaksForSomeReason) =>\")).with_id(Some(group_id)),"]
#[doc = "         indent_if_group_breaks(&format_args![hard_line_break(), token(\"a => b\")], group_id)"]
#[doc = "     ])"]
#[doc = " });"]
#[doc = ""]
#[doc = " let context = SimpleFormatContext::new(SimpleFormatOptions {"]
#[doc = "     line_width: LineWidth::try_from(20).unwrap(),"]
#[doc = "     ..SimpleFormatOptions::default()"]
#[doc = " });"]
#[doc = ""]
#[doc = " let formatted = format!(context, [content])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"(aLongHeaderThatBreaksForSomeReason) =>\\n\\ta => b\","]
#[doc = "     formatted.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " It doesn't add an indent if the group wrapping the signature doesn't break:"]
#[doc = " ```"]
#[doc = " use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions, write};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let content = format_with(|f| {"]
#[doc = "     let group_id = f.group_id(\"header\");"]
#[doc = ""]
#[doc = "     write!(f, ["]
#[doc = "         group(&token(\"(aLongHeaderThatBreaksForSomeReason) =>\")).with_id(Some(group_id)),"]
#[doc = "         indent_if_group_breaks(&format_args![hard_line_break(), token(\"a => b\")], group_id)"]
#[doc = "     ])"]
#[doc = " });"]
#[doc = ""]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [content])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"(aLongHeaderThatBreaksForSomeReason) =>\\na => b\","]
#[doc = "     formatted.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[inline]
pub fn indent_if_group_breaks<Content, Context>(
    content: &Content,
    group_id: GroupId,
) -> IndentIfGroupBreaks<'_, Context>
where
    Content: Format<Context>,
{
    IndentIfGroupBreaks {
        group_id,
        content: Argument::new(content),
    }
}

#[derive(Copy, Clone)]
pub struct IndentIfGroupBreaks<'a, Context> {
    content: Argument<'a, Context>,
    group_id: GroupId,
}

impl<Context> Format<Context> for IndentIfGroupBreaks<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartIndentIfGroupBreaks(self.group_id)));
        Arguments::from(&self.content).fmt(f)?;
        f.write_element(FormatElement::Tag(EndIndentIfGroupBreaks));

        Ok(())
    }
}

impl<Context> std::fmt::Debug for IndentIfGroupBreaks<'_, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndentIfGroupBreaks")
            .field("group_id", &self.group_id)
            .field("content", &"{{content}}")
            .finish()
    }
}

#[doc = " Changes the definition of *fits* for `content`. It measures the width of all lines and allows"]
#[doc = " the content inside of the [`fits_expanded`] to exceed the configured line width. The content"]
#[doc = " coming before and after [`fits_expanded`] must fit into the configured line width."]
#[doc = ""]
#[doc = " The [`fits_expanded`] acts as a expands boundary similar to best fitting,"]
#[doc = " meaning that a [`hard_line_break`] will not cause the parent group to expand."]
#[doc = ""]
#[doc = " Useful in conjunction with a group with a condition."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = " The outer group with the binary expression remains *flat* regardless of the array expression that"]
#[doc = " spans multiple lines with items exceeding the configured line width."]
#[doc = ""]
#[doc = " ```"]
#[doc = " # use ruff_formatter::{format, format_args, LineWidth, SimpleFormatOptions, write};"]
#[doc = " # use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let content = format_with(|f| {"]
#[doc = "     let group_id = f.group_id(\"header\");"]
#[doc = ""]
#[doc = "     write!(f, ["]
#[doc = "         group(&format_args!["]
#[doc = "             token(\"a\"),"]
#[doc = "             soft_line_break_or_space(),"]
#[doc = "             token(\"+\"),"]
#[doc = "             space(),"]
#[doc = "             fits_expanded(&group(&format_args!["]
#[doc = "                 token(\"[\"),"]
#[doc = "                 soft_block_indent(&format_args!["]
#[doc = "                     token(\"a,\"), space(), token(\"# comment\"), expand_parent(), soft_line_break_or_space(),"]
#[doc = "                     token(\"'A very long string that exceeds the configured line width of 80 characters but the enclosing binary expression still fits.'\")"]
#[doc = "                 ]),"]
#[doc = "                 token(\"]\")"]
#[doc = "             ]))"]
#[doc = "         ]),"]
#[doc = "     ])"]
#[doc = " });"]
#[doc = ""]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [content])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"a + [\\n\\ta, # comment\\n\\t'A very long string that exceeds the configured line width of 80 characters but the enclosing binary expression still fits.'\\n]\","]
#[doc = "     formatted.print()?.as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub fn fits_expanded<Content, Context>(content: &Content) -> FitsExpanded<'_, Context>
where
    Content: Format<Context>,
{
    FitsExpanded {
        content: Argument::new(content),
        condition: None,
    }
}

#[derive(Clone)]
pub struct FitsExpanded<'a, Context> {
    content: Argument<'a, Context>,
    condition: Option<Condition>,
}

impl<Context> FitsExpanded<'_, Context> {
    #[must_use]
    pub fn with_condition(mut self, condition: Option<Condition>) -> Self {
        self.condition = condition;
        self
    }
}

impl<Context> Format<Context> for FitsExpanded<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        f.write_element(FormatElement::Tag(StartFitsExpanded(
            tag::FitsExpanded::new().with_condition(self.condition),
        )));
        f.write_fmt(Arguments::from(&self.content))?;
        f.write_element(FormatElement::Tag(EndFitsExpanded));

        Ok(())
    }
}

#[derive(Copy, Clone)]
pub struct FormatWith<Context, T> {
    formatter: T,
    context: PhantomData<Context>,
}

impl<Context, T> Format<Context> for FormatWith<Context, T>
where
    T: Fn(&mut Formatter<Context>) -> FormatResult<()>,
{
    #[inline]
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        (self.formatter)(f)
    }
}

impl<Context, T> std::fmt::Debug for FormatWith<Context, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FormatWith").field(&"{{formatter}}").finish()
    }
}

#[doc = " Creates an object implementing `Format` that calls the passed closure to perform the formatting."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{SimpleFormatContext, format, write};"]
#[doc = " use ruff_text_size::TextSize;"]
#[doc = ""]
#[doc = " struct MyFormat {"]
#[doc = "     items: Vec<&'static str>,"]
#[doc = " }"]
#[doc = ""]
#[doc = " impl Format<SimpleFormatContext> for MyFormat {"]
#[doc = "     fn fmt(&self, f: &mut Formatter<SimpleFormatContext>) -> FormatResult<()> {"]
#[doc = "         write!(f, ["]
#[doc = "             token(\"(\"),"]
#[doc = "             block_indent(&format_with(|f| {"]
#[doc = "                 let separator = space();"]
#[doc = "                 let mut join = f.join_with(&separator);"]
#[doc = ""]
#[doc = "                 for item in &self.items {"]
#[doc = "                     join.entry(&format_with(|f| write!(f, [text(item)])));"]
#[doc = "                 }"]
#[doc = "                 join.finish()"]
#[doc = "             })),"]
#[doc = "             token(\")\")"]
#[doc = "         ])"]
#[doc = "     }"]
#[doc = " }"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [MyFormat { items: vec![\"a\", \"b\", \"c\"]}])?;"]
#[doc = ""]
#[doc = " assert_eq!(\"(\\n\\ta b c\\n)\", formatted.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub const fn format_with<Context, T>(formatter: T) -> FormatWith<Context, T>
where
    T: Fn(&mut Formatter<Context>) -> FormatResult<()>,
{
    FormatWith {
        formatter,
        context: PhantomData,
    }
}

#[doc = " Creates an inline `Format` object that can only be formatted once."]
#[doc = ""]
#[doc = " This can be useful in situation where the borrow checker doesn't allow you to use [`format_with`]"]
#[doc = " because the code formatting the content consumes the value and cloning the value is too expensive."]
#[doc = " An example of this is if you want to nest a `FormatElement` or non-cloneable `Iterator` inside of a"]
#[doc = " `block_indent` as shown can see in the examples section."]
#[doc = ""]
#[doc = " # Panics"]
#[doc = ""]
#[doc = " Panics if the object gets formatted more than once."]
#[doc = ""]
#[doc = " # Example"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{SimpleFormatContext, format, write, Buffer};"]
#[doc = ""]
#[doc = " struct MyFormat;"]
#[doc = ""]
#[doc = " fn generate_values() -> impl Iterator<Item=Token> {"]
#[doc = "     vec![token(\"1\"), token(\"2\"), token(\"3\"), token(\"4\")].into_iter()"]
#[doc = " }"]
#[doc = ""]
#[doc = " impl Format<SimpleFormatContext> for MyFormat {"]
#[doc = "     fn fmt(&self, f: &mut Formatter<SimpleFormatContext>) -> FormatResult<()> {"]
#[doc = "         let mut values = generate_values();"]
#[doc = ""]
#[doc = "         let first = values.next();"]
#[doc = ""]
#[doc = "         // Formats the first item outside of the block and all other items inside of the block,"]
#[doc = "         // separated by line breaks"]
#[doc = "         write!(f, ["]
#[doc = "             first,"]
#[doc = "             block_indent(&format_once(|f| {"]
#[doc = "                 // Using format_with isn't possible here because the iterator gets consumed here"]
#[doc = "                 f.join_with(&hard_line_break()).entries(values).finish()"]
#[doc = "             })),"]
#[doc = "         ])"]
#[doc = "     }"]
#[doc = " }"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [MyFormat])?;"]
#[doc = ""]
#[doc = " assert_eq!(\"1\\n\\t2\\n\\t3\\n\\t4\\n\", formatted.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Formatting the same value twice results in a panic."]
#[doc = ""]
#[doc = " ```should_panic"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{SimpleFormatContext, format, write, Buffer};"]
#[doc = " use ruff_text_size::TextSize;"]
#[doc = ""]
#[doc = " let mut count = 0;"]
#[doc = ""]
#[doc = " let value = format_once(|f| {"]
#[doc = "     write!(f, [text(&std::format!(\"Formatted {count}.\"))])"]
#[doc = " });"]
#[doc = ""]
#[doc = " format!(SimpleFormatContext::default(), [value]).expect(\"Formatting once works fine\");"]
#[doc = ""]
#[doc = " // Formatting the value more than once panics"]
#[doc = " format!(SimpleFormatContext::default(), [value]);"]
#[doc = " ```"]
pub const fn format_once<T, Context>(formatter: T) -> FormatOnce<T, Context>
where
    T: FnOnce(&mut Formatter<Context>) -> FormatResult<()>,
{
    FormatOnce {
        formatter: Cell::new(Some(formatter)),
        context: PhantomData,
    }
}

pub struct FormatOnce<T, Context> {
    formatter: Cell<Option<T>>,
    context: PhantomData<Context>,
}

impl<T, Context> Format<Context> for FormatOnce<T, Context>
where
    T: FnOnce(&mut Formatter<Context>) -> FormatResult<()>,
{
    #[inline]
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let formatter = self.formatter.take().expect(
            "Tried to format a `format_once` at least twice. \
            This is not allowed. \
            You may want to use `format_with` or `format.memoized` instead.",
        );

        (formatter)(f)
    }
}

impl<T, Context> std::fmt::Debug for FormatOnce<T, Context> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FormatOnce").field(&"{{formatter}}").finish()
    }
}

#[must_use = "must eventually call `finish()` on Format builders"]
pub struct JoinBuilder<'fmt, 'buf, 'state, Separator, Context> {
    result: FormatResult<()>,
    fmt: &'fmt mut Formatter<'buf, 'state, Context>,
    with: Option<Separator>,
    has_elements: bool,
}

impl<'fmt, 'buf, 'state, Separator, Context> JoinBuilder<'fmt, 'buf, 'state, Separator, Context>
where
    Separator: Format<Context>,
{
    pub(super) fn new(fmt: &'fmt mut Formatter<'buf, 'state, Context>) -> Self {
        Self {
            result: Ok(()),
            fmt,
            has_elements: false,
            with: None,
        }
    }

    pub(super) fn with_separator(
        fmt: &'fmt mut Formatter<'buf, 'state, Context>,
        with: Separator,
    ) -> Self {
        Self {
            result: Ok(()),
            fmt,
            has_elements: false,
            with: Some(with),
        }
    }

    pub fn entry(&mut self, entry: &dyn Format<Context>) -> &mut Self {
        self.result = self.result.and_then(|()| {
            if let Some(with) = &self.with {
                if self.has_elements {
                    with.fmt(self.fmt)?;
                }
            }
            self.has_elements = true;

            entry.fmt(self.fmt)
        });

        self
    }

    pub fn entries<F, I>(&mut self, entries: I) -> &mut Self
    where
        F: Format<Context>,
        I: IntoIterator<Item = F>,
    {
        for entry in entries {
            self.entry(&entry);
        }

        self
    }

    pub fn finish(&mut self) -> FormatResult<()> {
        self.result
    }
}

#[must_use = "must eventually call `finish()` on Format builders"]
pub struct FillBuilder<'fmt, 'buf, 'state, Context> {
    result: FormatResult<()>,
    fmt: &'fmt mut Formatter<'buf, 'state, Context>,
    empty: bool,
}

impl<'a, 'buf, 'state, Context> FillBuilder<'a, 'buf, 'state, Context> {
    pub(crate) fn new(fmt: &'a mut Formatter<'buf, 'state, Context>) -> Self {
        fmt.write_element(FormatElement::Tag(StartFill));

        Self {
            result: Ok(()),
            fmt,
            empty: true,
        }
    }

    pub fn entries<F, I>(&mut self, separator: &dyn Format<Context>, entries: I) -> &mut Self
    where
        F: Format<Context>,
        I: IntoIterator<Item = F>,
    {
        for entry in entries {
            self.entry(separator, &entry);
        }

        self
    }

    pub fn entry(
        &mut self,
        separator: &dyn Format<Context>,
        entry: &dyn Format<Context>,
    ) -> &mut Self {
        self.result = self.result.and_then(|()| {
            if self.empty {
                self.empty = false;
            } else {
                self.fmt.write_element(FormatElement::Tag(StartEntry));
                separator.fmt(self.fmt)?;
                self.fmt.write_element(FormatElement::Tag(EndEntry));
            }

            self.fmt.write_element(FormatElement::Tag(StartEntry));
            entry.fmt(self.fmt)?;
            self.fmt.write_element(FormatElement::Tag(EndEntry));
            Ok(())
        });

        self
    }

    pub fn finish(&mut self) -> FormatResult<()> {
        if self.result.is_ok() {
            self.fmt.write_element(FormatElement::Tag(EndFill));
        }
        self.result
    }
}

#[derive(Copy, Clone)]
pub struct BestFitting<'a, Context> {
    variants: Arguments<'a, Context>,
    mode: BestFittingMode,
}

impl<'a, Context> BestFitting<'a, Context> {
    pub const fn from_arguments_unchecked(variants: Arguments<'a, Context>) -> Self {
        assert!(
            variants.0.len() >= 2,
            "Requires at least the least expanded and most expanded variants"
        );

        Self {
            variants,
            mode: BestFittingMode::FirstLine,
        }
    }

    #[doc = " Changes the mode used by this best fitting element to determine whether a variant fits."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ### All Lines"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_formatter::{Formatted, LineWidth, format, format_args, SimpleFormatOptions};"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let formatted = format!("]
    #[doc = "     SimpleFormatContext::default(),"]
    #[doc = "     ["]
    #[doc = "         best_fitting!("]
    #[doc = "             // Everything fits on a single line"]
    #[doc = "             format_args!("]
    #[doc = "                 group(&format_args!["]
    #[doc = "                     token(\"[\"),"]
    #[doc = "                         soft_block_indent(&format_args!["]
    #[doc = "                         token(\"1,\"),"]
    #[doc = "                         soft_line_break_or_space(),"]
    #[doc = "                         token(\"2,\"),"]
    #[doc = "                         soft_line_break_or_space(),"]
    #[doc = "                         token(\"3\"),"]
    #[doc = "                     ]),"]
    #[doc = "                     token(\"]\")"]
    #[doc = "                 ]),"]
    #[doc = "                 space(),"]
    #[doc = "                 token(\"+\"),"]
    #[doc = "                 space(),"]
    #[doc = "                 token(\"aVeryLongIdentifier\")"]
    #[doc = "             ),"]
    #[doc = ""]
    #[doc = "             // Breaks after `[` and prints each elements on a single line"]
    #[doc = "             // The group is necessary because the variant, by default is printed in flat mode and a"]
    #[doc = "             // hard line break indicates that the content doesn't fit."]
    #[doc = "             format_args!("]
    #[doc = "                 token(\"[\"),"]
    #[doc = "                 group(&block_indent(&format_args![token(\"1,\"), hard_line_break(), token(\"2,\"), hard_line_break(), token(\"3\")])).should_expand(true),"]
    #[doc = "                 token(\"]\"),"]
    #[doc = "                 space(),"]
    #[doc = "                 token(\"+\"),"]
    #[doc = "                 space(),"]
    #[doc = "                 token(\"aVeryLongIdentifier\")"]
    #[doc = "             ),"]
    #[doc = ""]
    #[doc = "             // Adds parentheses and indents the body, breaks after the operator"]
    #[doc = "             format_args!("]
    #[doc = "                 token(\"(\"),"]
    #[doc = "                 block_indent(&format_args!["]
    #[doc = "                     token(\"[\"),"]
    #[doc = "                     block_indent(&format_args!["]
    #[doc = "                         token(\"1,\"),"]
    #[doc = "                         hard_line_break(),"]
    #[doc = "                         token(\"2,\"),"]
    #[doc = "                         hard_line_break(),"]
    #[doc = "                         token(\"3\"),"]
    #[doc = "                     ]),"]
    #[doc = "                     token(\"]\"),"]
    #[doc = "                     hard_line_break(),"]
    #[doc = "                     token(\"+\"),"]
    #[doc = "                     space(),"]
    #[doc = "                     token(\"aVeryLongIdentifier\")"]
    #[doc = "                 ]),"]
    #[doc = "                 token(\")\")"]
    #[doc = "             )"]
    #[doc = "         ).with_mode(BestFittingMode::AllLines)"]
    #[doc = "     ]"]
    #[doc = " )?;"]
    #[doc = ""]
    #[doc = " let document = formatted.into_document();"]
    #[doc = ""]
    #[doc = " // Takes the first variant if everything fits on a single line"]
    #[doc = " assert_eq!("]
    #[doc = "     \"[1, 2, 3] + aVeryLongIdentifier\","]
    #[doc = "     Formatted::new(document.clone(), SimpleFormatContext::default())"]
    #[doc = "         .print()?"]
    #[doc = "         .as_code()"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " // It takes the second if the first variant doesn't fit on a single line. The second variant"]
    #[doc = " // has some additional line breaks to make sure inner groups don't break"]
    #[doc = " assert_eq!("]
    #[doc = "     \"[\\n\\t1,\\n\\t2,\\n\\t3\\n] + aVeryLongIdentifier\","]
    #[doc = "     Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions { line_width: 23.try_into().unwrap(), ..SimpleFormatOptions::default() }))"]
    #[doc = "         .print()?"]
    #[doc = "         .as_code()"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " // Prints the last option as last resort"]
    #[doc = " assert_eq!("]
    #[doc = "     \"(\\n\\t[\\n\\t\\t1,\\n\\t\\t2,\\n\\t\\t3\\n\\t]\\n\\t+ aVeryLongIdentifier\\n)\","]
    #[doc = "     Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions { line_width: 22.try_into().unwrap(), ..SimpleFormatOptions::default() }))"]
    #[doc = "         .print()?"]
    #[doc = "         .as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    #[must_use]
    pub fn with_mode(mut self, mode: BestFittingMode) -> Self {
        self.mode = mode;
        self
    }
}

impl<Context> Format<Context> for BestFitting<'_, Context> {
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let variants = self.variants.items();

        let mut buffer = VecBuffer::with_capacity(variants.len() * 8, f.state_mut());

        for variant in variants {
            buffer.write_element(FormatElement::Tag(StartBestFittingEntry));
            buffer.write_fmt(Arguments::from(variant))?;
            buffer.write_element(FormatElement::Tag(EndBestFittingEntry));
        }

        let variants = BestFittingVariants::from_vec_unchecked(buffer.into_vec());
        let element = FormatElement::BestFitting {
            variants,
            mode: self.mode,
        };

        f.write_element(element);

        Ok(())
    }
}
