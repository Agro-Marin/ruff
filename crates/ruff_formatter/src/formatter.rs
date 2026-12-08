use crate::buffer::BufferSnapshot;
use crate::builders::{FillBuilder, JoinBuilder};
use crate::prelude::*;
use crate::{Arguments, Buffer, FormatContext, FormatState, GroupId, VecBuffer};

pub struct Formatter<'buf, 'state, Context> {
    buffer: FormatterBuffer<'buf, 'state, Context>,
}

impl<'buf, 'state, Context> Formatter<'buf, 'state, Context> {
    pub(crate) fn new(buffer: &'buf mut (dyn Buffer<Context = Context> + 'buf)) -> Self {
        Self {
            buffer: FormatterBuffer::Other(buffer),
        }
    }

    pub(crate) fn new_vec(buffer: &'buf mut VecBuffer<'state, Context>) -> Self {
        Self {
            buffer: FormatterBuffer::Vec(buffer),
        }
    }

    pub fn options(&self) -> &Context::Options
    where
        Context: FormatContext,
    {
        self.context().options()
    }

    pub fn context(&self) -> &Context {
        self.state().context()
    }

    pub fn context_mut(&mut self) -> &mut Context {
        self.state_mut().context_mut()
    }

    pub fn group_id(&self, debug_name: &'static str) -> GroupId {
        self.state().group_id(debug_name)
    }

    #[doc = " Joins multiple [Format] together without any separator"]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " use ruff_formatter::format;"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
    #[doc = "     f.join()"]
    #[doc = "         .entry(&token(\"a\"))"]
    #[doc = "         .entry(&space())"]
    #[doc = "         .entry(&token(\"+\"))"]
    #[doc = "         .entry(&space())"]
    #[doc = "         .entry(&token(\"b\"))"]
    #[doc = "         .finish()"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     \"a + b\","]
    #[doc = "     formatted.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    pub fn join<'a>(&'a mut self) -> JoinBuilder<'a, 'buf, 'state, (), Context> {
        JoinBuilder::new(self)
    }

    #[doc = " Joins the objects by placing the specified separator between every two items."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " Joining different tokens by separating them with a comma and a space."]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_formatter::{format, format_args};"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
    #[doc = "     f.join_with(&format_args!(token(\",\"), space()))"]
    #[doc = "         .entry(&token(\"1\"))"]
    #[doc = "         .entry(&token(\"2\"))"]
    #[doc = "         .entry(&token(\"3\"))"]
    #[doc = "         .entry(&token(\"4\"))"]
    #[doc = "         .finish()"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     \"1, 2, 3, 4\","]
    #[doc = "     formatted.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    pub fn join_with<'a, Joiner>(
        &'a mut self,
        joiner: Joiner,
    ) -> JoinBuilder<'a, 'buf, 'state, Joiner, Context>
    where
        Joiner: Format<Context>,
    {
        JoinBuilder::with_separator(self, joiner)
    }

    #[doc = " Concatenates a list of [`crate::Format`] objects with spaces and line breaks to fit"]
    #[doc = " them on as few lines as possible. Each element introduces a conceptual group. The printer"]
    #[doc = " first tries to print the item in flat mode but then prints it in expanded mode if it doesn't fit."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_formatter::{format, format_args};"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
    #[doc = "     f.fill()"]
    #[doc = "         .entry(&soft_line_break_or_space(), &token(\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"))"]
    #[doc = "         .entry(&soft_line_break_or_space(), &token(\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"))"]
    #[doc = "         .entry(&soft_line_break_or_space(), &token(\"cccccccccccccccccccccccccccccc\"))"]
    #[doc = "         .entry(&soft_line_break_or_space(), &token(\"dddddddddddddddddddddddddddddd\"))"]
    #[doc = "         .finish()"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\\ncccccccccccccccccccccccccccccc dddddddddddddddddddddddddddddd\","]
    #[doc = "     formatted.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_formatter::{format, format_args};"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let entries = vec!["]
    #[doc = "     token(\"<b>Important: </b>\"),"]
    #[doc = "     token(\"Please do not commit memory bugs such as segfaults, buffer overflows, etc. otherwise you \"),"]
    #[doc = "     token(\"<em>will</em>\"),"]
    #[doc = "     token(\" be reprimanded\")"]
    #[doc = " ];"]
    #[doc = ""]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
    #[doc = "     f.fill().entries(&soft_line_break(), entries.iter()).finish()"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     &std::format!(\"<b>Important: </b>\\nPlease do not commit memory bugs such as segfaults, buffer overflows, etc. otherwise you \\n<em>will</em> be reprimanded\"),"]
    #[doc = "     formatted.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    pub fn fill<'a>(&'a mut self) -> FillBuilder<'a, 'buf, 'state, Context> {
        FillBuilder::new(self)
    }

    pub(crate) fn intern(
        &mut self,
        content: &dyn Format<Context>,
    ) -> FormatResult<Option<FormatElement>> {
        let mut buffer = VecBuffer::new(self.state_mut());
        crate::write!(&mut buffer, [content])?;
        let elements = buffer.into_vec();

        Ok(self.intern_vec(elements))
    }

    pub fn intern_vec(&mut self, mut elements: Vec<FormatElement>) -> Option<FormatElement> {
        match elements.len() {
            0 => None,
            // SAFETY: Safe because of the `len == 1` check in the match arm.
            1 => Some(elements.pop().unwrap()),
            _ => Some(FormatElement::Interned(Interned::new(elements))),
        }
    }
}

impl<Context> Formatter<'_, '_, Context>
where
    Context: FormatContext,
{
    #[inline]
    pub fn state_snapshot(&self) -> FormatterSnapshot {
        FormatterSnapshot {
            buffer: self.buffer.snapshot(),
        }
    }

    #[inline]
    pub fn restore_state_snapshot(&mut self, snapshot: FormatterSnapshot) {
        self.buffer.restore_snapshot(snapshot.buffer);
    }
}

impl<Context> Buffer for Formatter<'_, '_, Context> {
    type Context = Context;

    #[inline]
    fn write_element(&mut self, element: FormatElement) {
        self.buffer.write_element(element);
    }

    fn elements(&self) -> &[FormatElement] {
        self.buffer.elements()
    }

    #[inline]
    fn write_fmt(&mut self, arguments: Arguments<Self::Context>) -> FormatResult<()> {
        for argument in arguments.items() {
            argument.format(self)?;
        }
        Ok(())
    }

    fn state(&self) -> &FormatState<Self::Context> {
        self.buffer.state()
    }

    fn state_mut(&mut self) -> &mut FormatState<Self::Context> {
        self.buffer.state_mut()
    }

    fn snapshot(&self) -> BufferSnapshot {
        self.buffer.snapshot()
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        self.buffer.restore_snapshot(snapshot);
    }
}

enum FormatterBuffer<'buf, 'state, Context> {
    Vec(&'buf mut VecBuffer<'state, Context>),
    Other(&'buf mut dyn Buffer<Context = Context>),
}

impl<Context> Buffer for FormatterBuffer<'_, '_, Context> {
    type Context = Context;

    #[inline]
    fn write_element(&mut self, element: FormatElement) {
        match self {
            Self::Vec(buffer) => buffer.write_element(element),
            Self::Other(buffer) => buffer.write_element(element),
        }
    }

    fn elements(&self) -> &[FormatElement] {
        match self {
            Self::Vec(buffer) => buffer.elements(),
            Self::Other(buffer) => buffer.elements(),
        }
    }

    fn state(&self) -> &FormatState<Context> {
        match self {
            Self::Vec(buffer) => buffer.state(),
            Self::Other(buffer) => buffer.state(),
        }
    }

    fn state_mut(&mut self) -> &mut FormatState<Context> {
        match self {
            Self::Vec(buffer) => buffer.state_mut(),
            Self::Other(buffer) => buffer.state_mut(),
        }
    }

    fn snapshot(&self) -> BufferSnapshot {
        match self {
            Self::Vec(buffer) => buffer.snapshot(),
            Self::Other(buffer) => buffer.snapshot(),
        }
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        match self {
            Self::Vec(buffer) => buffer.restore_snapshot(snapshot),
            Self::Other(buffer) => buffer.restore_snapshot(snapshot),
        }
    }
}

pub struct FormatterSnapshot {
    buffer: BufferSnapshot,
}
