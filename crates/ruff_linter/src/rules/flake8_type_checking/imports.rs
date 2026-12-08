use ruff_python_semantic::{AnyImport, Binding, ResolvedReference, ResolvedReferenceId};
use ruff_text_size::{Ranged, TextRange};

pub(crate) struct ImportBinding<'a> {
    pub(crate) import: AnyImport<'a, 'a>,
    pub(crate) binding: &'a Binding<'a>,
    pub(crate) reference_id: ResolvedReferenceId,
    pub(crate) range: TextRange,
    pub(crate) parent_range: Option<TextRange>,
    pub(crate) needs_future_import: bool,
    pub(crate) runtime_reference: Option<&'a ResolvedReference>,
}

impl Ranged for ImportBinding<'_> {
    fn range(&self) -> TextRange {
        self.range
    }
}
