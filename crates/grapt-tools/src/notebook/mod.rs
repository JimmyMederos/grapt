//! Cell-aware editing of Jupyter v4 notebooks. Callers own file I/O and commit.

use std::collections::BTreeSet;
use std::io::{self, Write};

use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;

/// Byte ceiling for both parsing and serialized output.
pub const MAX_NOTEBOOK_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum NotebookError {
    #[error("notebook exceeds the {MAX_NOTEBOOK_BYTES}-byte limit")]
    TooLarge,
    #[error("invalid notebook JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid notebook: {0}")]
    InvalidNotebook(&'static str),
    #[error("expected notebook format 4, got {0}")]
    UnsupportedVersion(u64),
    #[error("invalid notebook cell {index}: {reason}")]
    InvalidCell { index: usize, reason: &'static str },
    #[error("notebook has no cell at index {0}")]
    IndexOutOfBounds(usize),
    #[error("notebook has no cell with ID {0:?}")]
    UnknownCellId(String),
}

/// Cell indices are zero-based. Use IDs for notebooks whose cells may move.
#[derive(Debug, Clone, Copy)]
pub enum CellSelector<'a> {
    Index(usize),
    Id(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Code,
    Markdown,
    Raw,
}

impl CellKind {
    fn name(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Markdown => "markdown",
            Self::Raw => "raw",
        }
    }
}

/// A borrowed cell. Its fields include metadata, outputs, and extension fields.
#[derive(Debug, Serialize)]
pub struct NotebookCell<'a> {
    pub index: usize,
    pub id: Option<&'a str>,
    pub kind: &'a str,
    pub source: String,
    pub fields: &'a Map<String, Value>,
}

#[derive(Debug, Serialize)]
pub struct Notebook {
    #[serde(flatten)]
    fields: Map<String, Value>,
    cells: Vec<Cell>,
}

#[derive(Debug, Serialize)]
struct Cell {
    #[serde(flatten)]
    fields: Map<String, Value>,
    #[serde(rename = "cell_type")]
    kind: String,
    source: Source,
}

#[derive(Debug)]
enum Source {
    Text(String),
    Fragments(Vec<String>),
    Lines(String),
}

impl Source {
    fn read(value: Option<Value>, index: usize) -> Result<Self, NotebookError> {
        match value {
            Some(Value::String(text)) => Ok(Self::Text(text)),
            Some(Value::Array(parts)) => {
                let parts = parts
                    .into_iter()
                    .map(|part| match part {
                        Value::String(part) => Ok(part),
                        _ => Err(invalid_cell(index, "source fragments must be strings")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Self::Fragments(parts))
            }
            _ => Err(invalid_cell(
                index,
                "source must be a string or an array of strings",
            )),
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Text(text) | Self::Lines(text) => text.clone(),
            Self::Fragments(parts) => parts.concat(),
        }
    }
}

impl Serialize for Source {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Fragments(parts) => parts.serialize(serializer),
            Self::Lines(text) => serializer.collect_seq(text.split_inclusive('\n')),
        }
    }
}

impl Notebook {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NotebookError> {
        check_size(bytes.len())?;
        let mut fields: Map<String, Value> = serde_json::from_slice(bytes)?;
        let version = integer_field(&fields, "nbformat")?;
        if version != 4 {
            return Err(NotebookError::UnsupportedVersion(version));
        }
        let minor = integer_field(&fields, "nbformat_minor")?;
        if !fields.get("metadata").is_some_and(Value::is_object) {
            return Err(NotebookError::InvalidNotebook("metadata must be an object"));
        }
        let Some(Value::Array(cells)) = fields.remove("cells") else {
            return Err(NotebookError::InvalidNotebook("cells must be an array"));
        };
        let mut parsed = Vec::with_capacity(cells.len());
        let mut ids = BTreeSet::new();
        for (index, cell) in cells.into_iter().enumerate() {
            let Value::Object(mut fields) = cell else {
                return Err(invalid_cell(index, "expected an object"));
            };
            let kind = match fields.remove("cell_type") {
                Some(Value::String(kind)) if !kind.is_empty() => kind,
                _ => return Err(invalid_cell(index, "cell_type must be a nonempty string")),
            };
            let source = Source::read(fields.remove("source"), index)?;
            validate_fields(&fields, &kind, minor, index)?;
            if fields
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !ids.insert(id.to_owned()))
            {
                return Err(invalid_cell(index, "duplicate cell ID"));
            }
            parsed.push(Cell {
                fields,
                kind,
                source,
            });
        }
        Ok(Self {
            fields,
            cells: parsed,
        })
    }

    /// Yields cells in notebook order with their source fragments joined verbatim.
    pub fn read_cells(&self) -> impl ExactSizeIterator<Item = NotebookCell<'_>> {
        self.cells
            .iter()
            .enumerate()
            .map(|(index, cell)| NotebookCell {
                index,
                id: cell.fields.get("id").and_then(Value::as_str),
                kind: &cell.kind,
                source: cell.source.text(),
                fields: &cell.fields,
            })
    }

    /// Replaces only the source, retaining the existing string or array shape.
    pub fn edit_cell(
        &mut self,
        selector: CellSelector<'_>,
        source: &str,
    ) -> Result<(), NotebookError> {
        check_size(source.len())?;
        let index = self.cell_index(selector)?;
        let cell = &mut self.cells[index];
        cell.source = match cell.source {
            Source::Text(_) => Source::Text(source.to_owned()),
            Source::Fragments(_) | Source::Lines(_) => Source::Lines(source.to_owned()),
        };
        Ok(())
    }

    /// Inserts before `index`. Passing the cell count appends a cell.
    pub fn insert_cell(
        &mut self,
        index: usize,
        kind: CellKind,
        source: &str,
    ) -> Result<(), NotebookError> {
        if index > self.cells.len() {
            return Err(NotebookError::IndexOutOfBounds(index));
        }
        check_size(source.len())?;
        let mut fields = Map::new();
        fields.insert("metadata".to_owned(), Value::Object(Map::new()));
        if matches!(kind, CellKind::Code) {
            reset_outputs(&mut fields);
        }
        if integer_field(&self.fields, "nbformat_minor")? >= 5 {
            let ids: BTreeSet<_> = self
                .cells
                .iter()
                .filter_map(|cell| cell.fields.get("id").and_then(Value::as_str))
                .collect();
            // n cells can occupy at most n of the n + 1 candidates.
            let id = (0..=self.cells.len())
                .map(|number| format!("cell-{number}"))
                .find(|id| !ids.contains(id.as_str()))
                .ok_or(NotebookError::InvalidNotebook("no unused cell ID"))?;
            fields.insert("id".to_owned(), Value::String(id));
        }
        let cell = Cell {
            fields,
            kind: kind.name().to_owned(),
            source: Source::Lines(source.to_owned()),
        };
        self.cells.insert(index, cell);
        Ok(())
    }

    pub fn delete_cell(&mut self, selector: CellSelector<'_>) -> Result<(), NotebookError> {
        let index = self.cell_index(selector)?;
        self.cells.remove(index);
        Ok(())
    }

    /// Clears a code cell's outputs and execution count.
    pub fn clear_outputs(&mut self, selector: CellSelector<'_>) -> Result<(), NotebookError> {
        let index = self.cell_index(selector)?;
        let cell = &mut self.cells[index];
        if cell.kind != "code" {
            return Err(invalid_cell(index, "only code cells have outputs"));
        }
        reset_outputs(&mut cell.fields);
        Ok(())
    }

    /// Serializes the entire document as deterministic pretty JSON with a final LF.
    pub fn to_bytes(&self) -> Result<Vec<u8>, NotebookError> {
        let mut output = NotebookWriter::default();
        if let Err(error) = serde_json::to_writer_pretty(&mut output, self) {
            return Err(if output.exceeded {
                NotebookError::TooLarge
            } else {
                NotebookError::Json(error)
            });
        }
        check_size(output.bytes.len().saturating_add(1))?;
        output.bytes.push(b'\n');
        Ok(output.bytes)
    }

    fn cell_index(&self, selector: CellSelector<'_>) -> Result<usize, NotebookError> {
        match selector {
            CellSelector::Index(index) if index < self.cells.len() => Ok(index),
            CellSelector::Index(index) => Err(NotebookError::IndexOutOfBounds(index)),
            CellSelector::Id(id) => self
                .cells
                .iter()
                .position(|cell| cell.fields.get("id").and_then(Value::as_str) == Some(id))
                .ok_or_else(|| NotebookError::UnknownCellId(id.chars().take(64).collect())),
        }
    }
}

fn integer_field(fields: &Map<String, Value>, key: &'static str) -> Result<u64, NotebookError> {
    fields
        .get(key)
        .and_then(Value::as_u64)
        .ok_or(NotebookError::InvalidNotebook(key))
}

fn validate_fields(
    cell: &Map<String, Value>,
    kind: &str,
    minor: u64,
    index: usize,
) -> Result<(), NotebookError> {
    if !cell.get("metadata").is_some_and(Value::is_object) {
        return Err(invalid_cell(index, "metadata must be an object"));
    }
    match cell.get("id") {
        Some(Value::String(id)) if valid_id(id) => {}
        None if minor < 5 => {}
        _ => return Err(invalid_cell(index, "missing or invalid cell ID")),
    }
    if kind == "code" {
        if !cell
            .get("outputs")
            .and_then(Value::as_array)
            .is_some_and(|outputs| outputs.iter().all(Value::is_object))
        {
            return Err(invalid_cell(
                index,
                "code outputs must be an array of objects",
            ));
        }
        if !cell
            .get("execution_count")
            .is_some_and(|value| value.is_null() || value.as_u64().is_some())
        {
            return Err(invalid_cell(
                index,
                "execution_count must be null or a nonnegative integer",
            ));
        }
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn invalid_cell(index: usize, reason: &'static str) -> NotebookError {
    NotebookError::InvalidCell { index, reason }
}

fn reset_outputs(cell: &mut Map<String, Value>) {
    cell.insert("outputs".to_owned(), Value::Array(Vec::new()));
    cell.insert("execution_count".to_owned(), Value::Null);
}

fn check_size(len: usize) -> Result<(), NotebookError> {
    if len > MAX_NOTEBOOK_BYTES {
        return Err(NotebookError::TooLarge);
    }
    Ok(())
}

#[derive(Default)]
struct NotebookWriter {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl Write for NotebookWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Leave room for the final newline.
        if bytes.len() >= MAX_NOTEBOOK_BYTES.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(io::Error::other("notebook byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
