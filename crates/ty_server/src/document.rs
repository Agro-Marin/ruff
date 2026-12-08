mod location;
mod notebook;
mod range;
mod text_document;

use std::collections::HashMap;

use lsp_types::{PositionEncodingKind, TextEdit, Uri};
use ruff_db::system::{SystemPathBuf, SystemVirtualPath, SystemVirtualPathBuf};
use ty_ide::RangedValue;

use crate::Db;
use crate::system::AnySystemPath;
pub(crate) use location::ToLink;
pub use notebook::NotebookDocument;
pub(crate) use range::{
    FileRangeExt, PositionExt, RangeExt, TextSizeExt, ToRangeExt, cell_range,
    resolve_file_uri_range,
};
pub use text_document::TextDocument;
pub(crate) use text_document::{DocumentVersion, LanguageId};

pub(crate) fn extend_lsp_edits<T: Into<String>>(
    db: &dyn Db,
    encoding: PositionEncoding,
    edits: impl IntoIterator<Item = RangedValue<T>>,
    changes: &mut HashMap<Uri, Vec<TextEdit>>,
) {
    for edit in edits {
        if let Some(range) = edit.range.to_lsp_range(db, encoding)
            && let Some(location) = range.into_location()
        {
            changes
                .entry(location.uri)
                .or_default()
                .push(TextEdit::new(location.range, edit.value.into()));
        } else {
            tracing::debug!(
                path = %edit.range.file().path(db),
                "Skipping edit because its LSP location could not be resolved"
            );
        }
    }
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PositionEncoding {
    #[default]
    UTF16,

    UTF32,

    UTF8,
}

impl From<PositionEncoding> for ruff_source_file::PositionEncoding {
    fn from(value: PositionEncoding) -> Self {
        match value {
            PositionEncoding::UTF8 => Self::Utf8,
            PositionEncoding::UTF16 => Self::Utf16,
            PositionEncoding::UTF32 => Self::Utf32,
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(super) enum DocumentKey {
    File(SystemPathBuf),

    Opaque(String),
}

impl DocumentKey {
    pub(crate) fn from_uri(uri: &Uri) -> Self {
        if uri.scheme() == "file" {
            if let Ok(path) = uri.to_file_path() {
                Self::File(SystemPathBuf::from_path_buf(path).expect("URI to be valid UTF-8"))
            } else {
                tracing::warn!(
                    "Treating `file:` uri `{uri}` as opaque URI as it isn't a valid file path"
                );
                Self::Opaque(uri.to_string())
            }
        } else {
            Self::Opaque(uri.to_string())
        }
    }

    pub(super) fn to_file_path(&self) -> AnySystemPath {
        match self {
            Self::File(path) => AnySystemPath::System(path.clone()),
            Self::Opaque(uri) => {
                AnySystemPath::SystemVirtual(SystemVirtualPath::new(uri).to_path_buf())
            }
        }
    }

    pub(super) fn into_file_path(self) -> AnySystemPath {
        match self {
            Self::File(path) => AnySystemPath::System(path),
            Self::Opaque(uri) => AnySystemPath::SystemVirtual(SystemVirtualPathBuf::from(uri)),
        }
    }
}

impl From<AnySystemPath> for DocumentKey {
    fn from(value: AnySystemPath) -> Self {
        match value {
            AnySystemPath::System(system_path) => Self::File(system_path),
            AnySystemPath::SystemVirtual(virtual_path) => Self::Opaque(virtual_path.to_string()),
        }
    }
}

impl std::fmt::Display for DocumentKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => path.fmt(f),
            Self::Opaque(uri) => uri.fmt(f),
        }
    }
}

impl From<PositionEncoding> for PositionEncodingKind {
    fn from(value: PositionEncoding) -> Self {
        match value {
            PositionEncoding::UTF8 => PositionEncodingKind::UTF8,
            PositionEncoding::UTF16 => PositionEncodingKind::UTF16,
            PositionEncoding::UTF32 => PositionEncodingKind::UTF32,
        }
    }
}

impl TryFrom<&PositionEncodingKind> for PositionEncoding {
    type Error = ();

    fn try_from(value: &PositionEncodingKind) -> Result<Self, Self::Error> {
        Ok(if value == &PositionEncodingKind::UTF8 {
            PositionEncoding::UTF8
        } else if value == &PositionEncodingKind::UTF16 {
            PositionEncoding::UTF16
        } else if value == &PositionEncodingKind::UTF32 {
            PositionEncoding::UTF32
        } else {
            return Err(());
        })
    }
}
