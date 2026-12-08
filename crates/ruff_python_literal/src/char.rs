use icu_properties::props::{EnumeratedProperty, GeneralCategory};

pub(crate) fn is_printable(c: char) -> bool {
    let cat = GeneralCategory::for_char(c);

    !matches!(
        cat,
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::Surrogate
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::SpaceSeparator
    )
}
