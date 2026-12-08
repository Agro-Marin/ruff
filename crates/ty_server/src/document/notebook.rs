use lsp_types::NotebookCellKind;
use ruff_notebook::CellMetadata;
use ruff_source_file::OneIndexed;
use rustc_hash::FxHashMap;

use super::{DocumentKey, DocumentVersion};
use crate::session::index::Index;

#[derive(Clone, Debug)]
pub struct NotebookDocument {
    uri: lsp_types::Uri,
    cells: Vec<NotebookCell>,
    metadata: ruff_notebook::RawNotebookMetadata,
    version: DocumentVersion,
    cell_index: FxHashMap<lsp_types::Uri, usize>,
}

#[derive(Clone, Debug)]
struct NotebookCell {
    uri: lsp_types::Uri,
    kind: NotebookCellKind,
    execution_summary: Option<lsp_types::ExecutionSummary>,
}

impl NotebookDocument {
    pub(crate) fn new(
        uri: lsp_types::Uri,
        notebook_version: DocumentVersion,
        cells: Vec<lsp_types::NotebookCell>,
        metadata: serde_json::Map<String, serde_json::Value>,
    ) -> crate::Result<Self> {
        let cells: Vec<_> = cells.into_iter().map(NotebookCell::new).collect();
        let index = cells
            .iter()
            .enumerate()
            .map(|(index, cell)| (cell.uri.clone(), index))
            .collect();

        Ok(Self {
            cell_index: index,
            uri,
            version: notebook_version,
            cells,
            metadata: serde_json::from_value(serde_json::to_value(metadata)?)?,
        })
    }

    pub(crate) fn uri(&self) -> &lsp_types::Uri {
        &self.uri
    }

    pub(crate) fn to_ruff_notebook(&self, index: &Index) -> ruff_notebook::Notebook {
        let cells = self
            .cells
            .iter()
            .filter_map(|cell| {
                let cell_text =
                    if let Ok(document) = index.document(&DocumentKey::from_uri(&cell.uri)) {
                        if let Some(text_document) = document.as_text() {
                            Some(text_document.contents().to_string())
                        } else {
                            tracing::warn!("Non-text document found for cell `{}`", cell.uri);
                            None
                        }
                    } else {
                        tracing::warn!("Text document not found for cell `{}`", cell.uri);
                        None
                    }
                    .unwrap_or_default();

                let source = ruff_notebook::SourceValue::String(cell_text);
                match cell.kind {
                    NotebookCellKind::Code => {
                        Some(ruff_notebook::Cell::Code(ruff_notebook::CodeCell {
                            execution_count: cell
                                .execution_summary
                                .as_ref()
                                .map(|summary| i64::from(summary.execution_order)),
                            id: None,
                            metadata: CellMetadata::default(),
                            outputs: vec![],
                            source,
                        }))
                    }
                    NotebookCellKind::Markup => {
                        Some(ruff_notebook::Cell::Markdown(ruff_notebook::MarkdownCell {
                            attachments: None,
                            id: None,
                            metadata: CellMetadata::default(),
                            source,
                        }))
                    }
                    NotebookCellKind::Custom(_) => {
                        None
                    }
                }
            })
            .collect();
        let raw_notebook = ruff_notebook::RawNotebook {
            cells,
            metadata: self.metadata.clone(),
            nbformat: 4,
            nbformat_minor: 5,
        };

        ruff_notebook::Notebook::from_raw_notebook(raw_notebook, false).unwrap_or_else(|err| {
            panic!(
                "Server notebook document could not be converted to ty's \
                notebook document format: {err}"
            )
        })
    }

    pub(crate) fn update(
        &mut self,
        array: lsp_types::NotebookCellArrayChange,
        updated_cells: Vec<lsp_types::NotebookCell>,
        metadata_change: Option<serde_json::Map<String, serde_json::Value>>,
        version: DocumentVersion,
    ) -> crate::Result<()> {
        self.version = version;

        let new_cells = array.cells.unwrap_or_default();
        let start = array.start as usize;

        let added = new_cells.len();
        let deleted_range = start..start + array.delete_count as usize;

        self.cells.splice(
            deleted_range.clone(),
            new_cells.into_iter().map(NotebookCell::new),
        );

        if !deleted_range.is_empty() || added > 0 {
            self.cell_index.clear();
            self.cell_index.extend(
                self.cells
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| (cell.uri.clone(), i)),
            );
        }

        for cell in updated_cells {
            if let Some(existing_cell_index) = self.cell_index.get(&cell.document).copied() {
                self.cells[existing_cell_index].kind = cell.kind;
            }
        }

        if let Some(metadata_change) = metadata_change {
            self.metadata = serde_json::from_value(serde_json::to_value(metadata_change)?)?;
        }

        Ok(())
    }

    pub(crate) fn version(&self) -> DocumentVersion {
        self.version
    }

    pub(crate) fn cell_uri_by_index(&self, index: OneIndexed) -> Option<&lsp_types::Uri> {
        self.cells
            .get(index.to_zero_indexed())
            .map(|cell| &cell.uri)
    }

    pub(crate) fn cell_uris(&self) -> impl Iterator<Item = &lsp_types::Uri> {
        self.cells.iter().map(|cell| &cell.uri)
    }

    pub(crate) fn cell_index_by_uri(&self, cell_uri: &lsp_types::Uri) -> Option<OneIndexed> {
        Some(OneIndexed::from_zero_indexed(
            self.cell_index.get(cell_uri).copied()?,
        ))
    }
}

impl NotebookCell {
    fn new(cell: lsp_types::NotebookCell) -> Self {
        Self {
            uri: cell.document,
            kind: cell.kind,
            execution_summary: cell.execution_summary,
        }
    }
}
