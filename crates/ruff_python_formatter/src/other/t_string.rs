use super::interpolated_string_element::FormatInterpolatedStringElement;
use crate::context::WithInterpolatedStringState;
use crate::other::interpolated_string::{InterpolatedStringContext, InterpolatedStringLayout};
use crate::prelude::*;
use crate::string::{StringNormalizer, StringQuotes};
use ruff_formatter::write;
use ruff_python_ast::{StringFlags, TString};

#[derive(Default)]
pub struct FormatTString;

impl FormatNodeRule<TString> for FormatTString {
    fn fmt_fields(&self, item: &TString, f: &mut PyFormatter) -> FormatResult<()> {
        let normalizer = StringNormalizer::from_context(f.context());

        let string_kind = normalizer.choose_quotes(item.into()).flags();

        let context = InterpolatedStringContext::new(
            string_kind,
            InterpolatedStringLayout::from_interpolated_string_elements(
                &item.elements,
                f.context().source(),
            ),
        );

        let quotes = StringQuotes::from(string_kind);
        write!(f, [string_kind.prefix(), quotes])?;

        {
            let state = f
                .context()
                .interpolated_string_state()
                .enter_string(context);
            let f = &mut WithInterpolatedStringState::new(state, &mut *f);
            for element in &item.elements {
                FormatInterpolatedStringElement::new(element, context).fmt(f)?;
            }
        }

        quotes.fmt(f)
    }
}
