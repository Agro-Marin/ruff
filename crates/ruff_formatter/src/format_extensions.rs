use crate::prelude::*;
use std::cell::OnceCell;
use std::marker::PhantomData;

use crate::Buffer;

pub trait MemoizeFormat<Context> {
    #[doc = " Returns a formattable object that memoizes the result of `Format` by cloning."]
    #[doc = " Mainly useful if the same sub-tree can appear twice in the formatted output because it's"]
    #[doc = " used inside of `if_group_breaks` or `if_group_fits_single_line`."]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use std::cell::Cell;"]
    #[doc = " use ruff_formatter::{format, write};"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_text_size::{Ranged, TextSize};"]
    #[doc = ""]
    #[doc = " struct MyFormat {"]
    #[doc = "   value: Cell<u64>"]
    #[doc = " }"]
    #[doc = ""]
    #[doc = " impl MyFormat {"]
    #[doc = "     pub fn new() -> Self {"]
    #[doc = "         Self { value: Cell::new(1) }"]
    #[doc = "     }"]
    #[doc = " }"]
    #[doc = ""]
    #[doc = " impl Format<SimpleFormatContext> for MyFormat {"]
    #[doc = "     fn fmt(&self, f: &mut Formatter<SimpleFormatContext>) -> FormatResult<()> {"]
    #[doc = "         let value = self.value.get();"]
    #[doc = "         self.value.set(value + 1);"]
    #[doc = ""]
    #[doc = "         write!(f, [text(&std::format!(\"Formatted {value} times.\"))])"]
    #[doc = "     }"]
    #[doc = " }"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let normal = MyFormat::new();"]
    #[doc = ""]
    #[doc = " // Calls `format` every time the object gets formatted"]
    #[doc = " assert_eq!("]
    #[doc = "     \"Formatted 1 times. Formatted 2 times.\","]
    #[doc = "     format!(SimpleFormatContext::default(), [normal, space(), normal])?.print()?.as_code()"]
    #[doc = " );"]
    #[doc = ""]
    #[doc = " // Memoized memoizes the result and calls `format` only once."]
    #[doc = " let memoized = normal.memoized();"]
    #[doc = " assert_eq!("]
    #[doc = "     \"Formatted 3 times. Formatted 3 times.\","]
    #[doc = "     format![SimpleFormatContext::default(), [memoized, space(), memoized]]?.print()?.as_code()"]
    #[doc = " );"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    fn memoized(self) -> Memoized<Self, Context>
    where
        Self: Sized + Format<Context>,
    {
        Memoized::new(self)
    }
}

impl<T, Context> MemoizeFormat<Context> for T where T: Format<Context> {}

#[derive(Debug)]
pub struct Memoized<F, Context> {
    inner: F,
    memory: OnceCell<FormatResult<Option<FormatElement>>>,
    options: PhantomData<Context>,
}

impl<F, Context> Memoized<F, Context>
where
    F: Format<Context>,
{
    fn new(inner: F) -> Self {
        Self {
            inner,
            memory: OnceCell::new(),
            options: PhantomData,
        }
    }

    #[doc = " Gives access to the memoized content."]
    #[doc = ""]
    #[doc = " Performs the formatting if the content hasn't been formatted at this point."]
    #[doc = ""]
    #[doc = " # Example"]
    #[doc = ""]
    #[doc = " Inspect if some memoized content breaks."]
    #[doc = ""]
    #[doc = " ```rust"]
    #[doc = " use std::cell::Cell;"]
    #[doc = " use ruff_formatter::{format, write};"]
    #[doc = " use ruff_formatter::prelude::*;"]
    #[doc = " use ruff_text_size::{Ranged, TextSize};"]
    #[doc = ""]
    #[doc = " #[derive(Default)]"]
    #[doc = " struct Counter {"]
    #[doc = "   value: Cell<u64>"]
    #[doc = " }"]
    #[doc = ""]
    #[doc = " impl Format<SimpleFormatContext> for Counter {"]
    #[doc = "     fn fmt(&self, f: &mut Formatter<SimpleFormatContext>) -> FormatResult<()> {"]
    #[doc = "         let current = self.value.get();"]
    #[doc = ""]
    #[doc = "         write!(f, ["]
    #[doc = "             token(\"Count:\"),"]
    #[doc = "             space(),"]
    #[doc = "             text(&std::format!(\"{current}\")),"]
    #[doc = "             hard_line_break()"]
    #[doc = "         ])?;"]
    #[doc = ""]
    #[doc = "         self.value.set(current + 1);"]
    #[doc = "         Ok(())"]
    #[doc = "     }"]
    #[doc = " }"]
    #[doc = ""]
    #[doc = " # fn main() -> FormatResult<()> {"]
    #[doc = " let content = format_with(|f| {"]
    #[doc = "     let mut counter = Counter::default().memoized();"]
    #[doc = "     let counter_content = counter.inspect(f)?;"]
    #[doc = ""]
    #[doc = "     if counter_content.will_break() {"]
    #[doc = "         write!(f, [token(\"Counter:\"), block_indent(&counter)])"]
    #[doc = "     } else {"]
    #[doc = "         write!(f, [token(\"Counter:\"), counter])"]
    #[doc = "     }?;"]
    #[doc = ""]
    #[doc = "     write!(f, [counter])"]
    #[doc = " });"]
    #[doc = ""]
    #[doc = ""]
    #[doc = " let formatted = format!(SimpleFormatContext::default(), [content])?;"]
    #[doc = " assert_eq!(\"Counter:\\n\\tCount: 0\\nCount: 0\\n\", formatted.print()?.as_code());"]
    #[doc = " # Ok(())"]
    #[doc = " # }"]
    #[doc = " ```"]
    pub fn inspect(&self, f: &mut Formatter<Context>) -> FormatResult<&[FormatElement]> {
        let result = self.memory.get_or_init(|| f.intern(&self.inner));

        match result.as_ref() {
            Ok(Some(FormatElement::Interned(interned))) => Ok(&**interned),
            Ok(Some(other)) => Ok(std::slice::from_ref(other)),
            Ok(None) => Ok(&[]),
            Err(error) => Err(*error),
        }
    }
}

impl<F, Context> Format<Context> for Memoized<F, Context>
where
    F: Format<Context>,
{
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let result = self.memory.get_or_init(|| f.intern(&self.inner));

        match result {
            Ok(Some(elements)) => {
                f.write_element(elements.clone());

                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(*err),
        }
    }
}
