#[doc = " Constructs the parameters for other formatting macros."]
#[doc = ""]
#[doc = " This macro functions by taking a list of objects implementing [`crate::Format`]. It will canonicalize the"]
#[doc = " arguments into a single type."]
#[doc = ""]
#[doc = " This macro produces a value of type [`crate::Arguments`]. This value can be passed to"]
#[doc = " the macros within [crate]. All other formatting macros ([`format!`](crate::format!),"]
#[doc = " [`write!`](crate::write!)) are proxied through this one. This macro avoids heap allocations."]
#[doc = ""]
#[doc = " You can use the [`Arguments`] value that `format_args!` returns in  `Format` contexts"]
#[doc = " as seen below."]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::{SimpleFormatContext, format, format_args};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!(SimpleFormatContext::default(), ["]
#[doc = "     format_args!(token(\"Hello World\"))"]
#[doc = " ])?;"]
#[doc = ""]
#[doc = " assert_eq!(\"Hello World\", formatted.print()?.as_code());"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " [`Format`]: crate::Format"]
#[doc = " [`Arguments`]: crate::Arguments"]
#[macro_export]
macro_rules! format_args {
    ($($value:expr),+ $(,)?) => {
        $crate::Arguments::new(&[
            $(
                $crate::Argument::new(&$value)
            ),+
        ])
    }
}

#[doc = " Writes formatted data into a buffer."]
#[doc = ""]
#[doc = " This macro accepts a 'buffer' and a list of format arguments. Each argument will be formatted"]
#[doc = " and the result will be passed to the buffer. The writer may be any value with a `write_fmt` method;"]
#[doc = " generally this comes from an implementation of the [`crate::Buffer`] trait."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{Buffer, FormatState, SimpleFormatContext, VecBuffer, write};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let mut state = FormatState::new(SimpleFormatContext::default());"]
#[doc = " let mut buffer = VecBuffer::new(&mut state);"]
#[doc = " write!(&mut buffer, [token(\"Hello\"), space()])?;"]
#[doc = " write!(&mut buffer, [token(\"World\")])?;"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     buffer.into_vec(),"]
#[doc = "     vec!["]
#[doc = "         FormatElement::Token { text: \"Hello\" },"]
#[doc = "         FormatElement::Space,"]
#[doc = "         FormatElement::Token { text: \"World\" },"]
#[doc = "     ]"]
#[doc = "  );"]
#[doc = " #  Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[macro_export]
macro_rules! write {
    ($dst:expr, [$($arg:expr),+ $(,)?]) => {{
        let result = $dst.write_fmt($crate::format_args!($($arg),+));
        result
    }}
}

#[doc = " Writes formatted data into the given buffer and prints all written elements for a quick and dirty debugging."]
#[doc = ""]
#[doc = " An example:"]
#[doc = ""]
#[doc = " ```rust"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::{FormatState, VecBuffer};"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let mut state = FormatState::new(SimpleFormatContext::default());"]
#[doc = " let mut buffer = VecBuffer::new(&mut state);"]
#[doc = ""]
#[doc = " dbg_write!(buffer, [token(\"Hello\")])?;"]
#[doc = " // ^-- prints: [src/main.rs:7][0] = StaticToken(\"Hello\")"]
#[doc = ""]
#[doc = " assert_eq!(buffer.into_vec(), vec![FormatElement::Token { text: \"Hello\" }]);"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Note that the macro is intended as debugging tool and therefore you should avoid having"]
#[doc = " uses of it in version control for long periods (other than in tests and similar). Format output"]
#[doc = " from production code is better done with `[write!]`"]
#[macro_export]
macro_rules! dbg_write {
    ($dst:expr, [$($arg:expr),+ $(,)?]) => {{
        use $crate::BufferExtensions;
        let mut count = 0;
        let mut inspect = $dst.inspect(|element: &FormatElement| {
            std::eprintln!(
                "[{}:{}][{}] = {element:#?}",
                std::file!(), std::line!(), count
            );
            count += 1;
        });
        let result = inspect.write_fmt($crate::format_args!($($arg),+));
        result
    }}
}

#[doc = " Creates the Format IR for a value."]
#[doc = ""]
#[doc = " The first argument `format!` receives is the [`crate::FormatContext`] that specify how elements must be formatted."]
#[doc = " Additional parameters passed get formatted by using their [`crate::Format`] implementation."]
#[doc = ""]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = " use ruff_formatter::format;"]
#[doc = ""]
#[doc = " let formatted = format!(SimpleFormatContext::default(), [token(\"(\"), token(\"a\"), token(\")\")]).unwrap();"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     formatted.into_document(),"]
#[doc = "     Document::from(vec!["]
#[doc = "         FormatElement::Token { text: \"(\" },"]
#[doc = "         FormatElement::Token { text: \"a\" },"]
#[doc = "         FormatElement::Token { text: \")\" },"]
#[doc = "     ])"]
#[doc = " );"]
#[doc = " ```"]
#[macro_export]
macro_rules! format {
    ($context:expr, [$($arg:expr),+ $(,)?]) => {{
        ($crate::format($context, $crate::format_args!($($arg),+)))
    }}
}

#[doc = " Provides multiple different alternatives and the printer picks the first one that fits."]
#[doc = " Use this as last resort because it requires that the printer must try all variants in the worst case."]
#[doc = " The passed variants must be in the following order:"]
#[doc = " - First: The variant that takes up most space horizontally"]
#[doc = " - Last: The variant that takes up the least space horizontally by splitting the content over multiple lines."]
#[doc = ""]
#[doc = " ## Examples"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_formatter::{Formatted, LineWidth, format, format_args, SimpleFormatOptions};"]
#[doc = " use ruff_formatter::prelude::*;"]
#[doc = ""]
#[doc = " # fn main() -> FormatResult<()> {"]
#[doc = " let formatted = format!("]
#[doc = "     SimpleFormatContext::default(),"]
#[doc = "     ["]
#[doc = "         token(\"aVeryLongIdentifier\"),"]
#[doc = "         best_fitting!("]
#[doc = "             // Everything fits on a single line"]
#[doc = "             format_args!("]
#[doc = "                 token(\"(\"),"]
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
#[doc = "                 token(\")\")"]
#[doc = "             ),"]
#[doc = ""]
#[doc = "             // Breaks after `[`, but prints all elements on a single line"]
#[doc = "             format_args!("]
#[doc = "                 token(\"(\"),"]
#[doc = "                 token(\"[\"),"]
#[doc = "                 block_indent(&token(\"1, 2, 3\")),"]
#[doc = "                 token(\"]\"),"]
#[doc = "                 token(\")\"),"]
#[doc = "             ),"]
#[doc = ""]
#[doc = "             // Breaks after `[` and prints each element on a single line"]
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
#[doc = "                 ]),"]
#[doc = "                 token(\")\")"]
#[doc = "             )"]
#[doc = "         )"]
#[doc = "     ]"]
#[doc = " )?;"]
#[doc = ""]
#[doc = " let document = formatted.into_document();"]
#[doc = ""]
#[doc = " // Takes the first variant if everything fits on a single line"]
#[doc = " assert_eq!("]
#[doc = "     \"aVeryLongIdentifier([1, 2, 3])\","]
#[doc = "     Formatted::new(document.clone(), SimpleFormatContext::default())"]
#[doc = "         .print()?"]
#[doc = "         .as_code()"]
#[doc = " );"]
#[doc = ""]
#[doc = " // It takes the second if the first variant doesn't fit on a single line. The second variant"]
#[doc = " // has some additional line breaks to make sure inner groups don't break"]
#[doc = " assert_eq!("]
#[doc = "     \"aVeryLongIdentifier([\\n\\t1, 2, 3\\n])\","]
#[doc = "     Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions { line_width: 21.try_into().unwrap(), ..SimpleFormatOptions::default() }))"]
#[doc = "         .print()?"]
#[doc = "         .as_code()"]
#[doc = " );"]
#[doc = ""]
#[doc = " // Prints the last option as last resort"]
#[doc = " assert_eq!("]
#[doc = "     \"aVeryLongIdentifier(\\n\\t[\\n\\t\\t1,\\n\\t\\t2,\\n\\t\\t3\\n\\t]\\n)\","]
#[doc = "     Formatted::new(document.clone(), SimpleFormatContext::new(SimpleFormatOptions { line_width: 20.try_into().unwrap(), ..SimpleFormatOptions::default() }))"]
#[doc = "         .print()?"]
#[doc = "         .as_code()"]
#[doc = " );"]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " ### Enclosing group with `should_expand: true`"]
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
#[doc = "             // Prints the method call on the line but breaks the array."]
#[doc = "             format_args!("]
#[doc = "                 token(\"expect(a).toMatch(\"),"]
#[doc = "                 group(&format_args!["]
#[doc = "                     token(\"[\"),"]
#[doc = "                     soft_block_indent(&format_args!["]
#[doc = "                         token(\"1,\"),"]
#[doc = "                         soft_line_break_or_space(),"]
#[doc = "                         token(\"2,\"),"]
#[doc = "                         soft_line_break_or_space(),"]
#[doc = "                         token(\"3\"),"]
#[doc = "                     ]),"]
#[doc = "                     token(\"]\")"]
#[doc = "                 ]).should_expand(true),"]
#[doc = "                 token(\")\")"]
#[doc = "             ),"]
#[doc = ""]
#[doc = "             // Breaks after `(`"]
#[doc = "            format_args!("]
#[doc = "                 token(\"expect(a).toMatch(\"),"]
#[doc = "                 group(&soft_block_indent("]
#[doc = "                     &group(&format_args!["]
#[doc = "                         token(\"[\"),"]
#[doc = "                         soft_block_indent(&format_args!["]
#[doc = "                             token(\"1,\"),"]
#[doc = "                             soft_line_break_or_space(),"]
#[doc = "                             token(\"2,\"),"]
#[doc = "                             soft_line_break_or_space(),"]
#[doc = "                             token(\"3\"),"]
#[doc = "                         ]),"]
#[doc = "                         token(\"]\")"]
#[doc = "                     ]).should_expand(true),"]
#[doc = "                 )).should_expand(true),"]
#[doc = "                 token(\")\")"]
#[doc = "             ),"]
#[doc = "         )"]
#[doc = "     ]"]
#[doc = " )?;"]
#[doc = ""]
#[doc = " let document = formatted.into_document();"]
#[doc = ""]
#[doc = " assert_eq!("]
#[doc = "     \"expect(a).toMatch([\\n\\t1,\\n\\t2,\\n\\t3\\n])\","]
#[doc = "     Formatted::new(document.clone(), SimpleFormatContext::default())"]
#[doc = "         .print()?"]
#[doc = "         .as_code()"]
#[doc = " );"]
#[doc = ""]
#[doc = " # Ok(())"]
#[doc = " # }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The first variant fits because all its content up to the first line break fit on the line without exceeding"]
#[doc = " the configured print width."]
#[doc = ""]
#[doc = " ## Complexity"]
#[doc = " Be mindful of using this IR element as it has a considerable performance penalty:"]
#[doc = " - There are multiple representation for the same content. This results in increased memory usage"]
#[doc = "   and traversal time in the printer."]
#[doc = " - The worst case complexity is that the printer tires each variant. This can result in quadratic"]
#[doc = "   complexity if used in nested structures."]
#[doc = ""]
#[doc = " ## Behavior"]
#[doc = " This IR is similar to Prettier's `conditionalGroup`. The printer measures each variant, except the [`MostExpanded`], in [`Flat`] mode"]
#[doc = " to find the first variant that fits and prints this variant in [`Flat`] mode. If no variant fits, then"]
#[doc = " the printer falls back to printing the [`MostExpanded`] variant in [`Expanded`] mode."]
#[doc = ""]
#[doc = " The definition of *fits* differs to groups in that the printer only tests if it is possible to print"]
#[doc = " the content up to the first non-soft line break without exceeding the configured print width."]
#[doc = " This definition differs from groups as that non-soft line breaks make group expand."]
#[doc = ""]
#[doc = " [`crate::BestFitting`] acts as a \"break\" boundary, meaning that it is considered to fit"]
#[doc = ""]
#[doc = ""]
#[doc = " [`Flat`]: crate::format_element::PrintMode::Flat"]
#[doc = " [`Expanded`]: crate::format_element::PrintMode::Expanded"]
#[doc = " [`MostExpanded`]: crate::format_element::BestFittingVariants::most_expanded"]
#[macro_export]
macro_rules! best_fitting {
    ($least_expanded:expr, $($tail:expr),+ $(,)?) => {
        $crate::BestFitting::from_arguments_unchecked($crate::format_args!($least_expanded, $($tail),+))
    }
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;
    use crate::{FormatState, SimpleFormatOptions, VecBuffer};

    struct TestFormat;

    impl Format<SimpleFormatContext> for TestFormat {
        fn fmt(&self, f: &mut Formatter<SimpleFormatContext>) -> FormatResult<()> {
            write!(f, [token("test")])
        }
    }

    #[test]
    fn test_single_element() {
        let mut state = FormatState::new(SimpleFormatContext::default());
        let mut buffer = VecBuffer::new(&mut state);

        write![&mut buffer, [TestFormat]].unwrap();

        assert_eq!(
            buffer.into_vec(),
            vec![FormatElement::Token { text: "test" }]
        );
    }

    #[test]
    fn test_multiple_elements() {
        let mut state = FormatState::new(SimpleFormatContext::default());
        let mut buffer = VecBuffer::new(&mut state);

        write![
            &mut buffer,
            [token("a"), space(), token("simple"), space(), TestFormat]
        ]
        .unwrap();

        assert_eq!(
            buffer.into_vec(),
            vec![
                FormatElement::Token { text: "a" },
                FormatElement::Space,
                FormatElement::Token { text: "simple" },
                FormatElement::Space,
                FormatElement::Token { text: "test" }
            ]
        );
    }

    #[test]
    fn best_fitting_variants_print_as_lists() {
        use crate::Formatted;
        use crate::prelude::*;

        let formatted_best_fitting = format!(
            SimpleFormatContext::default(),
            [
                token("aVeryLongIdentifier"),
                soft_line_break_or_space(),
                best_fitting![
                    format_args![token(
                        "Something that will not fit on a line with 30 character print width."
                    )],
                    format_args![
                        group(&format_args![
                            token("Start"),
                            soft_line_break(),
                            group(&soft_block_indent(&format_args![
                                token("1,"),
                                soft_line_break_or_space(),
                                token("2,"),
                                soft_line_break_or_space(),
                                token("3"),
                            ])),
                            soft_line_break_or_space(),
                            soft_block_indent(&format_args![
                                token("1,"),
                                soft_line_break_or_space(),
                                token("2,"),
                                soft_line_break_or_space(),
                                group(&format_args!(
                                    token("A,"),
                                    soft_line_break_or_space(),
                                    token("B")
                                )),
                                soft_line_break_or_space(),
                                token("3")
                            ]),
                            soft_line_break_or_space(),
                            token("End")
                        ])
                        .should_expand(true)
                    ],
                    format_args!(token("Most"), hard_line_break(), token("Expanded"))
                ]
            ]
        )
        .unwrap();

        let formatted_normal_list = format!(
            SimpleFormatContext::default(),
            [
                token("aVeryLongIdentifier"),
                soft_line_break_or_space(),
                format_args![
                    token("Start"),
                    soft_line_break(),
                    &group(&soft_block_indent(&format_args![
                        token("1,"),
                        soft_line_break_or_space(),
                        token("2,"),
                        soft_line_break_or_space(),
                        token("3"),
                    ])),
                    soft_line_break_or_space(),
                    &soft_block_indent(&format_args![
                        token("1,"),
                        soft_line_break_or_space(),
                        token("2,"),
                        soft_line_break_or_space(),
                        group(&format_args!(
                            token("A,"),
                            soft_line_break_or_space(),
                            token("B")
                        )),
                        soft_line_break_or_space(),
                        token("3")
                    ]),
                    soft_line_break_or_space(),
                    token("End")
                ],
            ]
        )
        .unwrap();

        let best_fitting_code = Formatted::new(
            formatted_best_fitting.into_document(),
            SimpleFormatContext::new(SimpleFormatOptions {
                line_width: 30.try_into().unwrap(),
                ..SimpleFormatOptions::default()
            }),
        )
        .print()
        .expect("Document to be valid")
        .as_code()
        .to_string();

        let normal_list_code = Formatted::new(
            formatted_normal_list.into_document(),
            SimpleFormatContext::new(SimpleFormatOptions {
                line_width: 30.try_into().unwrap(),
                ..SimpleFormatOptions::default()
            }),
        )
        .print()
        .expect("Document to be valid")
        .as_code()
        .to_string();

        assert_eq!(best_fitting_code, normal_list_code);
    }
}
