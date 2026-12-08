use serde::{Deserialize, Serialize};

use ruff_source_file::{LineColumn, OneIndexed, SourceLocation};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NotebookIndex {
    pub(super) cell_starts: Vec<CellStart>,
}

impl NotebookIndex {
    fn find_cell(&self, row: OneIndexed) -> Option<CellStart> {
        match self
            .cell_starts
            .binary_search_by_key(&row, |start| start.start_row)
        {
            Ok(cell_index) => Some(self.cell_starts[cell_index]),
            Err(insertion_point) => Some(self.cell_starts[insertion_point.checked_sub(1)?]),
        }
    }

    pub fn cell(&self, row: OneIndexed) -> Option<OneIndexed> {
        self.find_cell(row).map(|start| start.raw_cell_index)
    }

    pub fn cell_row(&self, row: OneIndexed) -> Option<OneIndexed> {
        self.find_cell(row)
            .map(|start| OneIndexed::from_zero_indexed(row.get() - start.start_row.get()))
    }

    pub fn iter(&self) -> impl Iterator<Item = CellStart> + '_ {
        self.cell_starts.iter().copied()
    }

    pub fn translate_line_column(&self, source_location: &LineColumn) -> LineColumn {
        LineColumn {
            line: self
                .cell_row(source_location.line)
                .unwrap_or(OneIndexed::MIN),
            column: source_location.column,
        }
    }

    pub fn translate_source_location(&self, source_location: &SourceLocation) -> SourceLocation {
        SourceLocation {
            line: self
                .cell_row(source_location.line)
                .unwrap_or(OneIndexed::MIN),
            character_offset: source_location.character_offset,
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct CellStart {
    pub(super) start_row: OneIndexed,

    pub(super) raw_cell_index: OneIndexed,
}

impl CellStart {
    pub fn start_row(&self) -> OneIndexed {
        self.start_row
    }

    pub fn cell_index(&self) -> OneIndexed {
        self.raw_cell_index
    }
}
