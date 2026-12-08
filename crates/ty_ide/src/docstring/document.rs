use ruff_text_size::{TextRange, TextSize};
use strum_macros::EnumIter;

use self::syntax::{indentation, starts_with_markdown_list_item};
use crate::FxIndexMap;

pub(super) mod google;
pub(super) mod numpy;
pub(super) mod preformatted;
pub(super) mod rst;
pub(in crate::docstring) mod syntax;

pub(super) fn parameter_documentation(normalized_source: &str) -> FxIndexMap<String, String> {
    let mut parameters = google::parameter_documentation(normalized_source);
    parameters.extend(numpy::parameter_documentation(normalized_source));
    parameters.extend(rst::parameter_documentation(normalized_source));
    parameters
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter)]
pub(in crate::docstring) enum SectionKind {
    Parameters,
    KeywordArguments,
    OtherParameters,
    Attributes,
    Returns,
    Yields,
    Raises,
}

impl SectionKind {
    pub(super) const fn heading(self) -> &'static str {
        match self {
            SectionKind::Parameters => "Parameters",
            SectionKind::KeywordArguments => "Keyword Arguments",
            SectionKind::OtherParameters => "Other Parameters",
            SectionKind::Attributes => "Attributes",
            SectionKind::Returns => "Returns",
            SectionKind::Yields => "Yields",
            SectionKind::Raises => "Raises",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::docstring) struct Section<Name> {
    kind: SectionKind,
    range: TextRange,
    body: SectionBody<Name>,
}

impl<Name> Section<Name> {
    pub(in crate::docstring) const fn kind(&self) -> SectionKind {
        self.kind
    }

    pub(in crate::docstring) const fn range(&self) -> TextRange {
        self.range
    }

    pub(in crate::docstring) fn into_renderable_fragments(self) -> Option<Vec<BodyFragment<Name>>> {
        let SectionBody::Parsed {
            fragments,
            has_structural_ambiguity,
        } = self.body
        else {
            return None;
        };
        (!has_structural_ambiguity).then_some(fragments)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SectionBody<Name> {
    Parsed {
        fragments: Vec<BodyFragment<Name>>,
        has_structural_ambiguity: bool,
    },
    Opaque,
}

impl<Name> SectionBody<Name> {
    fn from_prose(description: String) -> Self {
        let fragments = (!description.is_empty())
            .then_some(BodyFragment::Prose(description))
            .into_iter()
            .collect();
        Self::Parsed {
            fragments,
            has_structural_ambiguity: false,
        }
    }

    fn into_fragments(self) -> Vec<BodyFragment<Name>> {
        match self {
            Self::Parsed { fragments, .. } => fragments,
            Self::Opaque => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::docstring) enum BodyFragment<Name> {
    Prose(String),
    Item(Item<Name>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::docstring) struct Item<Name> {
    display_name: Name,
    ty: Option<String>,
    description: String,
}

impl<Name> Item<Name> {
    pub(in crate::docstring) fn into_display_name_type_and_description(
        self,
    ) -> (Name, Option<String>, String) {
        (self.display_name, self.ty, self.description)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderKind {
    Structured(SectionKind),
    Opaque,
}

impl HeaderKind {
    fn is_parameter_section(self) -> bool {
        matches!(
            self,
            Self::Structured(
                SectionKind::Parameters
                    | SectionKind::KeywordArguments
                    | SectionKind::OtherParameters
            )
        )
    }
}

#[derive(Default)]
struct DescriptionBuilder<'a> {
    inline: Option<&'a str>,
    continuation_lines: Vec<&'a str>,
}

impl<'a> DescriptionBuilder<'a> {
    fn with_inline(inline: &'a str) -> Self {
        let inline = inline.trim();
        Self {
            inline: (!inline.is_empty()).then_some(inline),
            continuation_lines: Vec::new(),
        }
    }

    fn push_line(&mut self, line: &'a str) {
        if self.inline.is_none()
            && self.continuation_lines.is_empty()
            && !starts_with_markdown_list_item(line.trim_start())
        {
            self.inline = Some(line.trim());
        } else {
            self.push_continuation(line);
        }
    }

    fn push_continuation(&mut self, line: &'a str) {
        self.continuation_lines.push(line);
    }

    fn finish(mut self) -> String {
        if self.continuation_lines.is_empty() {
            return self.inline.map_or_default(str::to_string);
        }

        let continuation_indent = self
            .continuation_lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| indentation(line))
            .min()
            .unwrap_or_default();
        for line in &mut self.continuation_lines {
            *line = if line.trim().is_empty() {
                ""
            } else {
                strip_indentation(line, continuation_indent).trim_end()
            };
        }

        if let Some(inline) = self.inline {
            self.continuation_lines.insert(0, inline);
        }
        let lines = self.continuation_lines;

        let Some(start) = lines.iter().position(|line| !line.is_empty()) else {
            return String::new();
        };
        let end = lines
            .iter()
            .rposition(|line| !line.is_empty())
            .map_or(start, |index| index + 1);
        lines[start..end].join("\n")
    }
}

fn strip_indentation(line: &str, width: TextSize) -> &str {
    let mut indentation_width = TextSize::default();
    for (index, char) in line.char_indices() {
        let next_indentation_width = match char {
            ' ' => indentation_width + TextSize::new(1),
            '\t' => TextSize::new((indentation_width.to_u32() / 8 + 1) * 8),
            _ => return &line[index..],
        };

        if next_indentation_width > width {
            return &line[index..];
        }

        indentation_width = next_indentation_width;
        if indentation_width == width {
            return &line[index + char.len_utf8()..];
        }
    }

    ""
}
