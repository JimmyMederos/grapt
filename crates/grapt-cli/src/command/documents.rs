use grapt_tools::notebook::{CellKind, CellSelector};

use super::CommandError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentsCommand {
    Pdf { pages: String },
    Notebook(NotebookCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotebookCommand {
    Read,
    Edit {
        cell: Cell,
        source: String,
    },
    Insert {
        index: usize,
        kind: CellKind,
        source: String,
    },
    Delete(Cell),
    ClearOutputs(Cell),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Id(String),
    Index(usize),
}

impl Cell {
    pub(crate) fn selector(&self) -> CellSelector<'_> {
        match self {
            Self::Id(id) => CellSelector::Id(id),
            Self::Index(index) => CellSelector::Index(*index),
        }
    }
}

pub(super) fn parse(arguments: &[String]) -> Result<DocumentsCommand, CommandError> {
    match arguments {
        [kind, pages] if kind == "pdf" => Ok(DocumentsCommand::Pdf {
            pages: pages.clone(),
        }),
        [kind, rest @ ..] if kind == "notebook" => notebook(rest).map(DocumentsCommand::Notebook),
        _ => Err(usage()),
    }
}

fn notebook(arguments: &[String]) -> Result<NotebookCommand, CommandError> {
    match arguments {
        [verb] if verb == "read" => Ok(NotebookCommand::Read),
        [verb, cell, source] if verb == "edit" => Ok(NotebookCommand::Edit {
            cell: parse_cell(cell)?,
            source: source.clone(),
        }),
        [verb, index, kind, source] if verb == "insert" => Ok(NotebookCommand::Insert {
            index: parse_index(index)?,
            kind: match kind.as_str() {
                "code" => CellKind::Code,
                "markdown" => CellKind::Markdown,
                "raw" => CellKind::Raw,
                _ => {
                    return Err(CommandError::Documents(
                        "cell kind must be code, markdown, or raw",
                    ))
                }
            },
            source: source.clone(),
        }),
        [verb, cell] if verb == "delete" => parse_cell(cell).map(NotebookCommand::Delete),
        [verb, cell] if verb == "clear-outputs" => {
            parse_cell(cell).map(NotebookCommand::ClearOutputs)
        }
        _ => Err(usage()),
    }
}

fn parse_cell(value: &str) -> Result<Cell, CommandError> {
    match value.split_once(':') {
        Some(("index", index)) => parse_index(index).map(Cell::Index),
        Some(("id", id)) if !id.is_empty() => Ok(Cell::Id(id.to_owned())),
        _ => Err(CommandError::Documents(
            "select a cell with id:<id> or index:<zero-based index>",
        )),
    }
}

fn parse_index(value: &str) -> Result<usize, CommandError> {
    value
        .parse()
        .map_err(|_| CommandError::Documents("cell index must be a zero-based integer"))
}

fn usage() -> CommandError {
    CommandError::Documents("invalid document arguments; see grapt documents --help")
}

pub(super) const HELP: &str = "\
usage: grapt documents pdf <page-range>
       grapt documents notebook read
       grapt documents notebook edit <cell> <source>
       grapt documents notebook insert <index> <code|markdown|raw> <source>
       grapt documents notebook delete <cell>
       grapt documents notebook clear-outputs <cell>

Read the document from standard input. PDF ranges use one-based page numbers
such as 1-3,5. Notebook selectors use id:<id> or index:<zero-based index>.

Reads print JSON to standard output. Notebook edits print the updated notebook
to standard output. Redirect it to a new path to keep the original file.

Examples:
  grapt documents pdf 1-3 < report.pdf
  grapt documents notebook edit id:summary 'Updated text' < notes.ipynb > updated.ipynb
";
