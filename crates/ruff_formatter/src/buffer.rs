use super::{Arguments, FormatElement, Formatter, write};
use crate::format_element::Interned;
use crate::prelude::{LineMode, Tag};
use crate::{FormatResult, FormatState};
use rustc_hash::FxHashMap;
use std::any::{Any, TypeId};
use std::fmt::Debug;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};

pub trait Buffer {
    type Context;

    #[doc = " Writes a [`crate::FormatElement`] into this buffer, returning whether the write succeeded."]
    #[doc = ""]
    #[doc = " # Errors"]
    #[doc = " This function will return an instance of [`crate::FormatError`] on error."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_formatter::{Buffer, FormatElement, FormatState, SimpleFormatContext, VecBuffer};"]
    #[doc = ""]
    #[doc = " let mut state = FormatState::new(SimpleFormatContext::default());"]
    #[doc = " let mut buffer = VecBuffer::new(&mut state);"]
    #[doc = ""]
    #[doc = " buffer.write_element(FormatElement::Token { text: \"test\"});"]
    #[doc = ""]
    #[doc = " assert_eq!(buffer.into_vec(), vec![FormatElement::Token { text: \"test\" }]);"]
    #[doc = " ```"]
    fn write_element(&mut self, element: FormatElement);

    #[doc(hidden)]
    fn elements(&self) -> &[FormatElement];

    #[doc = " Glue for usage of the [`write!`] macro with implementers of this trait."]
    #[doc = ""]
    #[doc = " This method should generally not be invoked manually, but rather through the [`write!`] macro itself."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_formatter::{Buffer, FormatState, SimpleFormatContext, VecBuffer, format_args};"]
    #[doc = ""]
    #[doc = " let mut state = FormatState::new(SimpleFormatContext::default());"]
    #[doc = " let mut buffer = VecBuffer::new(&mut state);"]
    #[doc = ""]
    #[doc = " buffer.write_fmt(format_args!(token(\"Hello World\"))).unwrap();"]
    #[doc = ""]
    #[doc = " assert_eq!(buffer.into_vec(), vec![FormatElement::Token{ text: \"Hello World\" }]);"]
    #[doc = " ```"]
    fn write_fmt(mut self: &mut Self, arguments: Arguments<Self::Context>) -> FormatResult<()> {
        write(&mut self, arguments)
    }

    fn state(&self) -> &FormatState<Self::Context>;

    fn state_mut(&mut self) -> &mut FormatState<Self::Context>;

    fn snapshot(&self) -> BufferSnapshot;

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot);
}

#[derive(Debug)]
pub enum BufferSnapshot {
    Position(usize),

    Any(Box<dyn Any>),
}

impl BufferSnapshot {
    const fn position(index: usize) -> Self {
        Self::Position(index)
    }

    fn unwrap_position(&self) -> usize {
        match self {
            BufferSnapshot::Position(index) => *index,
            BufferSnapshot::Any(_) => panic!("Tried to unwrap Any snapshot as a position."),
        }
    }

    fn unwrap_any<T: 'static>(self) -> T {
        match self {
            BufferSnapshot::Position(_) => {
                panic!("Tried to unwrap Position snapshot as Any snapshot.")
            }
            BufferSnapshot::Any(value) => match value.downcast::<T>() {
                Ok(snapshot) => *snapshot,
                Err(err) => {
                    panic!(
                        "Tried to unwrap snapshot of type {:?} as {:?}",
                        (*err).type_id(),
                        TypeId::of::<T>()
                    )
                }
            },
        }
    }
}

impl<W: Buffer<Context = Context> + ?Sized, Context> Buffer for &mut W {
    type Context = Context;

    fn write_element(&mut self, element: FormatElement) {
        (**self).write_element(element);
    }

    fn elements(&self) -> &[FormatElement] {
        (**self).elements()
    }

    fn write_fmt(&mut self, args: Arguments<Context>) -> FormatResult<()> {
        (**self).write_fmt(args)
    }

    fn state(&self) -> &FormatState<Self::Context> {
        (**self).state()
    }

    fn state_mut(&mut self) -> &mut FormatState<Self::Context> {
        (**self).state_mut()
    }

    fn snapshot(&self) -> BufferSnapshot {
        (**self).snapshot()
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        (**self).restore_snapshot(snapshot);
    }
}

#[derive(Debug)]
pub struct VecBuffer<'a, Context> {
    state: &'a mut FormatState<Context>,
    elements: Vec<FormatElement>,
}

impl<'a, Context> VecBuffer<'a, Context> {
    pub fn new(state: &'a mut FormatState<Context>) -> Self {
        Self::new_with_vec(state, Vec::new())
    }

    fn new_with_vec(state: &'a mut FormatState<Context>, elements: Vec<FormatElement>) -> Self {
        Self { state, elements }
    }

    pub(crate) fn with_capacity(capacity: usize, state: &'a mut FormatState<Context>) -> Self {
        Self {
            state,
            elements: Vec::with_capacity(capacity),
        }
    }

    pub fn into_vec(self) -> Vec<FormatElement> {
        self.elements
    }

    pub fn take_vec(&mut self) -> Vec<FormatElement> {
        std::mem::take(&mut self.elements)
    }
}

impl<Context> Deref for VecBuffer<'_, Context> {
    type Target = [FormatElement];

    fn deref(&self) -> &Self::Target {
        &self.elements
    }
}

impl<Context> DerefMut for VecBuffer<'_, Context> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.elements
    }
}

impl<Context> Buffer for VecBuffer<'_, Context> {
    type Context = Context;

    fn write_fmt(&mut self, arguments: Arguments<Context>) -> FormatResult<()> {
        Formatter::new_vec(self).write_fmt(arguments)
    }

    fn write_element(&mut self, element: FormatElement) {
        self.elements.push(element);
    }

    fn elements(&self) -> &[FormatElement] {
        self
    }

    fn state(&self) -> &FormatState<Self::Context> {
        self.state
    }

    fn state_mut(&mut self) -> &mut FormatState<Self::Context> {
        self.state
    }

    fn snapshot(&self) -> BufferSnapshot {
        BufferSnapshot::position(self.elements.len())
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        let position = snapshot.unwrap_position();
        assert!(
            self.elements.len() >= position,
            r#"Outdated snapshot. This buffer contains fewer elements than at the time the snapshot was taken.
Make sure that you take and restore the snapshot in order and that this snapshot belongs to the current buffer."#
        );

        self.elements.truncate(position);
    }
}

pub struct Inspect<'inner, Context, Inspector> {
    inner: &'inner mut dyn Buffer<Context = Context>,
    inspector: Inspector,
}

impl<'inner, Context, Inspector> Inspect<'inner, Context, Inspector> {
    fn new(inner: &'inner mut dyn Buffer<Context = Context>, inspector: Inspector) -> Self {
        Self { inner, inspector }
    }
}

impl<Context, Inspector> Buffer for Inspect<'_, Context, Inspector>
where
    Inspector: FnMut(&FormatElement),
{
    type Context = Context;

    fn write_element(&mut self, element: FormatElement) {
        (self.inspector)(&element);
        self.inner.write_element(element);
    }

    fn elements(&self) -> &[FormatElement] {
        self.inner.elements()
    }

    fn state(&self) -> &FormatState<Self::Context> {
        self.inner.state()
    }

    fn state_mut(&mut self) -> &mut FormatState<Self::Context> {
        self.inner.state_mut()
    }

    fn snapshot(&self) -> BufferSnapshot {
        self.inner.snapshot()
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        self.inner.restore_snapshot(snapshot);
    }
}

#[doc = " A Buffer that removes any soft line breaks or [`if_group_breaks`](crate::builders::if_group_breaks) elements."]
#[doc = ""]
#[doc = " - Removes [`lines`](FormatElement::Line) with the mode [`Soft`](LineMode::Soft)."]
#[doc = " - Replaces [`lines`](FormatElement::Line) with the mode [`Soft`](LineMode::SoftOrSpace) with a [`Space`](FormatElement::Space)"]
#[doc = " - Removes [`if_group_breaks`](crate::builders::if_group_breaks) and all its content."]
#[doc = " - Unwraps the content of [`if_group_fits_on_line`](crate::builders::if_group_fits_on_line) elements (but retains it)."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{format, write};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " use ruff_formatter::{RemoveSoftLinesBuffer, SimpleFormatContext, VecBuffer};"]
#[doc = " use ruff_formatter::prelude::format_with;"]
#[doc = " let formatted = format!("]
#[doc = "     SimpleFormatContext::default(),"]
#[doc = "     [format_with(|f| {"]
#[doc = "         let mut buffer = RemoveSoftLinesBuffer::new(f);"]
#[doc = ""]
#[doc = "         write!("]
#[doc = "             buffer,"]
#[doc = "             ["]
#[doc = "                 token(\"The next soft line or space gets replaced by a space\"),"]
#[doc = "                 soft_line_break_or_space(),"]
#[doc = "                 token(\"and the line here\"),"]
#[doc = "                 soft_line_break(),"]
#[doc = "                 token(\"is removed entirely.\")"]
#[doc = "             ]"]
#[doc = "         )"]
#[doc = "     })]"]
#[doc = " )?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     formatted.document().as_ref(),"]
#[doc = "     &["]
#[doc = "         FormatElement::Token { text: \"The next soft line or space gets replaced by a space\" },"]
#[doc = "         FormatElement::Space,"]
#[doc = "         FormatElement::Token { text: \"and the line here\" },"]
#[doc = "         FormatElement::Token { text: \"is removed entirely.\" }"]
#[doc = "     ]"]
#[doc = " );"]
#[doc = ""]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
pub struct RemoveSoftLinesBuffer<'a, Context> {
    inner: &'a mut dyn Buffer<Context = Context>,

    interned_cache: FxHashMap<Interned, Interned>,

    state: RemoveSoftLineBreaksState,
}

impl<'a, Context> RemoveSoftLinesBuffer<'a, Context> {
    pub fn new(inner: &'a mut dyn Buffer<Context = Context>) -> Self {
        Self {
            inner,
            state: RemoveSoftLineBreaksState::default(),
            interned_cache: FxHashMap::default(),
        }
    }

    fn clean_interned(&mut self, interned: &Interned) -> Interned {
        clean_interned(interned, &mut self.interned_cache)
    }
}

fn clean_interned(
    interned: &Interned,
    interned_cache: &mut FxHashMap<Interned, Interned>,
) -> Interned {
    if let Some(cleaned) = interned_cache.get(interned) {
        cleaned.clone()
    } else {
        let mut state = RemoveSoftLineBreaksState::default();

        let result = interned
            .iter()
            .enumerate()
            .find_map(|(index, element)| match element {
                FormatElement::Line(LineMode::SoftOrSpace) => {
                    let mut cleaned = Vec::new();
                    let (before, after) = interned.split_at(index);
                    cleaned.extend_from_slice(before);
                    Some((cleaned, &after[1..]))
                }
                FormatElement::Interned(inner) => {
                    let cleaned_inner = clean_interned(inner, interned_cache);

                    if &cleaned_inner == inner {
                        None
                    } else {
                        let mut cleaned = Vec::with_capacity(interned.len());
                        cleaned.extend_from_slice(&interned[..index]);
                        cleaned.push(FormatElement::Interned(cleaned_inner));
                        Some((cleaned, &interned[index + 1..]))
                    }
                }
                FormatElement::BestFitting { .. } => {
                    let mut cleaned = Vec::new();
                    cleaned.extend_from_slice(&interned[..index]);
                    Some((cleaned, &interned[index..]))
                }

                element => {
                    if state.should_drop(element) {
                        let mut cleaned = Vec::new();
                        let (before, after) = interned.split_at(index);
                        cleaned.extend_from_slice(before);
                        Some((cleaned, &after[1..]))
                    } else {
                        None
                    }
                }
            });

        let result = match result {
            Some((mut cleaned, rest)) => {
                let mut element_stack = rest.iter().rev().collect::<Vec<_>>();
                while let Some(element) = element_stack.pop() {
                    if state.should_drop(element) {
                        continue;
                    }

                    match element {
                        FormatElement::Line(LineMode::SoftOrSpace) => {
                            cleaned.push(FormatElement::Space);
                        }
                        FormatElement::Interned(interned) => {
                            cleaned.push(FormatElement::Interned(clean_interned(
                                interned,
                                interned_cache,
                            )));
                        }
                        FormatElement::BestFitting { variants, mode: _ } => {
                            element_stack.extend(variants.most_flat().iter().rev());
                        }

                        element => cleaned.push(element.clone()),
                    }
                }

                Interned::new(cleaned)
            }
            None => interned.clone(),
        };

        interned_cache.insert(interned.clone(), result.clone());
        result
    }
}

impl<Context> Buffer for RemoveSoftLinesBuffer<'_, Context> {
    type Context = Context;

    fn write_element(&mut self, element: FormatElement) {
        if self.state.should_drop(&element) {
            return;
        }

        let element = match element {
            FormatElement::Line(LineMode::SoftOrSpace) => FormatElement::Space,
            FormatElement::Interned(interned) => {
                FormatElement::Interned(self.clean_interned(&interned))
            }
            FormatElement::BestFitting { variants, mode: _ } => {
                for element in variants.most_flat() {
                    self.write_element(element.clone());
                }
                return;
            }

            element => element,
        };

        self.inner.write_element(element);
    }

    fn elements(&self) -> &[FormatElement] {
        self.inner.elements()
    }

    fn state(&self) -> &FormatState<Self::Context> {
        self.inner.state()
    }

    fn state_mut(&mut self) -> &mut FormatState<Self::Context> {
        self.inner.state_mut()
    }

    fn snapshot(&self) -> BufferSnapshot {
        BufferSnapshot::Any(Box::new(RemoveSoftLinebreaksSnapshot {
            inner: self.inner.snapshot(),
            state: self.state,
        }))
    }

    fn restore_snapshot(&mut self, snapshot: BufferSnapshot) {
        let RemoveSoftLinebreaksSnapshot { inner, state } = snapshot.unwrap_any();
        self.inner.restore_snapshot(inner);
        self.state = state;
    }
}

#[derive(Copy, Clone, Debug, Default)]
enum RemoveSoftLineBreaksState {
    #[default]
    Default,
    InIfGroupBreaks {
        conditional_content_level: NonZeroUsize,
    },
}

impl RemoveSoftLineBreaksState {
    fn should_drop(&mut self, element: &FormatElement) -> bool {
        match self {
            Self::Default => match element {
                FormatElement::Line(LineMode::Soft) => true,

                FormatElement::Tag(Tag::StartBestFittingEntry | Tag::EndBestFittingEntry) => true,

                FormatElement::Tag(Tag::StartConditionalContent(condition)) => {
                    if condition.mode.is_expanded() {
                        *self = Self::InIfGroupBreaks {
                            conditional_content_level: NonZeroUsize::new(1).unwrap(),
                        };
                    }
                    true
                }
                FormatElement::Tag(Tag::EndConditionalContent) => true,
                _ => false,
            },
            Self::InIfGroupBreaks {
                conditional_content_level,
            } => {
                match element {
                    FormatElement::Tag(Tag::StartConditionalContent(_)) => {
                        *conditional_content_level = conditional_content_level.saturating_add(1);
                    }
                    FormatElement::Tag(Tag::EndConditionalContent) => {
                        if let Some(level) = NonZeroUsize::new(conditional_content_level.get() - 1)
                        {
                            *conditional_content_level = level;
                        } else {
                            *self = RemoveSoftLineBreaksState::Default;
                        }
                    }
                    _ => {}
                }

                true
            }
        }
    }
}

struct RemoveSoftLinebreaksSnapshot {
    inner: BufferSnapshot,
    state: RemoveSoftLineBreaksState,
}

pub trait BufferExtensions: Buffer + Sized {
    #[must_use]
    fn inspect<F>(&mut self, inspector: F) -> Inspect<'_, Self::Context, F>
    where
        F: FnMut(&FormatElement),
    {
        Inspect::new(self, inspector)
    }

    #[doc = " Starts a recording that gives you access to all elements that have been written between the start"]
    #[doc = " and end of the recording"]
    #[doc = ""]
    #[doc = " #Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use std::ops::Deref;"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_formatter::{write, format, SimpleFormatContext};"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [format_with(|f| {"]
    #[doc = "     let mut recording = f.start_recording();"]
    #[doc = ""]
    #[doc = "     write!(recording, [token(\"A\")])?;"]
    #[doc = "     write!(recording, [token(\"B\")])?;"]
    #[doc = ""]
    #[doc = "     write!(recording, [format_with(|f| write!(f, [token(\"C\"), token(\"D\")]))])?;"]
    #[doc = ""]
    #[doc = "     let recorded = recording.stop();"]
    #[doc = "     assert_eq!("]
    #[doc = "         recorded.deref(),"]
    #[doc = "         &["]
    #[doc = "             FormatElement::Token{ text: \"A\" },"]
    #[doc = "             FormatElement::Token{ text: \"B\" },"]
    #[doc = "             FormatElement::Token{ text: \"C\" },"]
    #[doc = "             FormatElement::Token{ text: \"D\" }"]
    #[doc = "         ]"]
    #[doc = "     );"]
    #[doc = ""]
    #[doc = "     Ok(())"]
    #[doc = " })])?;"]
    #[doc = ""]
    #[doc = " assert_eq!(formatted.print()?.as_code(), \"ABCD\");"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    #[must_use]
    fn start_recording(&mut self) -> Recording<'_, Self> {
        Recording::new(self)
    }

    fn write_elements<I>(&mut self, elements: I)
    where
        I: IntoIterator<Item = FormatElement>,
    {
        for element in elements {
            self.write_element(element);
        }
    }
}

impl<T> BufferExtensions for T where T: Buffer {}

#[derive(Debug)]
pub struct Recording<'buf, Buffer> {
    start: usize,
    buffer: &'buf mut Buffer,
}

impl<'buf, B> Recording<'buf, B>
where
    B: Buffer,
{
    fn new(buffer: &'buf mut B) -> Self {
        Self {
            start: buffer.elements().len(),
            buffer,
        }
    }

    #[inline]
    pub fn write_fmt(&mut self, arguments: Arguments<B::Context>) -> FormatResult<()> {
        self.buffer.write_fmt(arguments)
    }

    #[inline]
    pub fn write_element(&mut self, element: FormatElement) {
        self.buffer.write_element(element);
    }

    pub fn stop(self) -> Recorded<'buf> {
        let buffer: &'buf B = self.buffer;
        let elements = buffer.elements();

        let recorded = if self.start > elements.len() {
            &[]
        } else {
            &elements[self.start..]
        };

        Recorded(recorded)
    }
}

#[derive(Debug, Copy, Clone)]
pub struct Recorded<'a>(&'a [FormatElement]);

impl Deref for Recorded<'_> {
    type Target = [FormatElement];

    fn deref(&self) -> &Self::Target {
        self.0
    }
}
