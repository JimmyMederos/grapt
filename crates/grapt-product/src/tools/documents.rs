//! Workspace documents through ordinary file authority: numbered text, PDF
//! pages and notebook cells.
//!
//! Reading any of them is a `read` of the file; editing a notebook is an
//! `fs.modify` of it, published through the same checked, undoable file
//! effect as `edit`. PDF and notebook parsing belong to `grapt_tools`.

use super::*;
use grapt_tools::notebook::{CellKind, CellSelector, Notebook, NotebookError};
use grapt_tools::pdf::{PageRange, PdfError, MAX_PDF_BYTES};
use serde::Serialize;

pub(crate) const READ_PDF_TOOL: &str = "read_pdf";
pub(crate) const READ_NOTEBOOK_TOOL: &str = "read_notebook";
pub(crate) const EDIT_NOTEBOOK_TOOL: &str = "edit_notebook";

pub(super) const READ_PDF_DESCRIPTION: &str = "Extract text from workspace PDF pages with read permission. pages like \"1-3,5\" selects at most 32; image-only pages read empty. Encrypted PDFs refuse.";
pub(super) const READ_NOTEBOOK_DESCRIPTION: &str = "Read a workspace Jupyter notebook's cells (index, id, type, source) with read permission; outputs are omitted. start pages from a cell index.";
pub(super) const EDIT_NOTEBOOK_DESCRIPTION: &str = "Change one Jupyter notebook cell with edit permission: replace or delete a cell's source, clear a code cell's outputs (cell_id or cell_index), or insert a cell (cell_type, at cell_index; omit to append). Other cells and metadata are kept.";

/// A rendered page of cells or PDF text, sized under the capture bound.
const RENDERED_BYTES: usize = 256 * 1024;

tool_arguments! {
    pub(super) struct ReadPdfArguments => READ_PDF_TOOL {
        required path: NonEmptyString,
        required pages: NonEmptyString,
    }
}

tool_arguments! {
    pub(super) struct ReadNotebookArguments => READ_NOTEBOOK_TOOL {
        required path: NonEmptyString,
        optional start: BoundedU64<0, 1_000_000>,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Replace,
    Insert,
    Delete,
    ClearOutputs,
}

impl ProviderFieldSchema for Operation {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "enum":["replace","insert","delete","clear_outputs"]})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum CellType {
    Code,
    Markdown,
    Raw,
}

impl ProviderFieldSchema for CellType {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "enum":["code","markdown","raw"]})
    }
}

tool_arguments! {
    pub(super) struct EditNotebookArguments => EDIT_NOTEBOOK_TOOL {
        required path: NonEmptyString,
        required operation: Operation,
        optional cell_index: BoundedU64<0, 1_000_000>,
        optional cell_id: NonEmptyString,
        optional cell_type: CellType,
        optional source: String,
    }
}

/// Which document a read names, fixed at authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Readable {
    Pdf(PathBuf),
    Notebook(PathBuf),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DocumentError {
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Path(#[from] super::paths::ResolveError),
    #[error("{0}")]
    Read(#[from] crate::tools_local::filesystem::BoundedReadError),
    #[error("{0}")]
    Pdf(#[from] PdfError),
    #[error("{0}")]
    Notebook(#[from] NotebookError),
    #[error("document target changed after authorization")]
    TargetChanged,
    #[error("{0} is not a regular file")]
    NotRegular(String),
    #[error("extracted text exceeds {RENDERED_BYTES} bytes; select fewer pages")]
    PagesTooLarge,
    #[error("notebook edits are limited to {FILE_EFFECT_MAX_BYTES}-byte notebooks")]
    EditTooLarge,
    #[error("{0}")]
    Arguments(&'static str),
}

pub(super) fn prepare(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, DocumentError> {
    let (path, target, write) = match tool {
        READ_PDF_TOOL => {
            let args: ReadPdfArguments = decode_tool_input(input)?;
            PageRange::parse(args.pages.as_str())?;
            let path = resolve_existing(root, args.path.as_str(), false)?;
            (
                path.clone(),
                EffectTarget::Document(Readable::Pdf(path)),
                false,
            )
        }
        READ_NOTEBOOK_TOOL => {
            let args: ReadNotebookArguments = decode_tool_input(input)?;
            let path = resolve_existing(root, args.path.as_str(), false)?;
            (
                path.clone(),
                EffectTarget::Document(Readable::Notebook(path)),
                false,
            )
        }
        _ => {
            let args: EditNotebookArguments = decode_tool_input(input)?;
            change(&args)?;
            let path = resolve_existing(root, args.path.as_str(), true)?;
            (path.clone(), EffectTarget::NotebookEdit(path), true)
        }
    };
    let resource = path_text(&path);
    let (class, action) = if write {
        (EffectClass::FilesystemWrite, "fs.modify")
    } else {
        (EffectClass::FilesystemRead, "read")
    };
    Ok(PreparedEffect {
        capability: filesystem_capability(class, &resource, false),
        target,
        action: action.to_owned(),
        resource,
    })
}

/// `read` names one existing file; a missing one is decided as a `list` of
/// the directory that would hold it.
pub(super) fn prepare_read(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, PreparationError> {
    let args: ReadArguments = decode_tool_input(input).map_err(PreparationError::native)?;
    let target = match resolve_existing(root, &args.path, false) {
        Ok(target) => target,
        Err(error) => {
            return coding::prepare_missing(root, &args.path, error)
                .map_err(PreparationError::native)
        }
    };
    let resource = path_text(&target);
    Ok(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemRead, &resource, false),
        target: EffectTarget::Read(target),
        action: "read".to_owned(),
        resource,
    })
}

pub(super) fn run_read(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, String> {
    let args: ReadArguments = decode_input(input)?;
    let target = resolve_existing(root, &args.path, false).map_err(|error| error.to_string())?;
    if target != expected {
        return Err("read target changed after authorization".to_owned());
    }
    if target.is_dir() {
        return Err(format!("read refuses directory {}; use list", args.path));
    }
    let offset = args.offset.map_or(1, BoundedU64::get);
    let limit = args.limit.map_or(read_window::READ_LINES, BoundedU64::get);
    let mut rendered =
        read_window::page(&target, &args.path, offset, limit, FILE_EFFECT_MAX_BYTES)?;
    if offset == 1 {
        let scoped = crate::instructions::scoped_for_read(root, &target);
        rendered.push_str(&scoped.render_text());
    }
    Ok(rendered.into_bytes())
}

/// The authorized file's bytes, read only if it is still that regular file.
fn authorized_bytes(
    root: &Path,
    requested: &str,
    expected: &Path,
    write: bool,
    bound: usize,
) -> Result<Vec<u8>, DocumentError> {
    let target = resolve_existing(root, requested, write)?;
    if target != expected {
        return Err(DocumentError::TargetChanged);
    }
    if !std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_file()) {
        return Err(DocumentError::NotRegular(requested.to_owned()));
    }
    Ok(crate::tools_local::filesystem::read_bounded_typed(
        &target,
        bound as u64,
    )?)
}

pub(super) fn run_document(
    root: &Path,
    expected: &Readable,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, DocumentError> {
    match expected {
        Readable::Pdf(expected) => {
            let args: ReadPdfArguments = decode_tool_input(input)?;
            let bytes = authorized_bytes(root, args.path.as_str(), expected, false, MAX_PDF_BYTES)?;
            let pages =
                grapt_tools::pdf::read_pages(&bytes, &PageRange::parse(args.pages.as_str())?)?;
            let mut rendered = String::new();
            for page in pages {
                rendered.push_str(&format!("--- page {} ---\n{}\n", page.number, page.text));
                if rendered.len() > RENDERED_BYTES {
                    return Err(DocumentError::PagesTooLarge);
                }
            }
            Ok(rendered.into_bytes())
        }
        Readable::Notebook(expected) => {
            let args: ReadNotebookArguments = decode_tool_input(input)?;
            let bytes = authorized_bytes(
                root,
                args.path.as_str(),
                expected,
                false,
                grapt_tools::notebook::MAX_NOTEBOOK_BYTES,
            )?;
            render_cells(
                &Notebook::from_bytes(&bytes)?,
                args.start.map_or(0, |start| start.get()),
            )
        }
    }
}

#[derive(Serialize)]
struct CellView<'a> {
    index: usize,
    id: Option<&'a str>,
    cell_type: &'a str,
    source: String,
}

/// Cells from `start` until the next would pass the rendering bound; a later
/// page is named by `next_start`, never silently dropped.
fn render_cells(notebook: &Notebook, start: u64) -> Result<Vec<u8>, DocumentError> {
    let total = notebook.read_cells().len();
    let mut cells = Vec::new();
    let mut bytes = 0;
    let mut next_start = None;
    for cell in notebook
        .read_cells()
        .skip(usize::try_from(start).unwrap_or(usize::MAX))
    {
        let view = CellView {
            index: cell.index,
            id: cell.id,
            cell_type: cell.kind,
            source: cell.source,
        };
        let size = serde_json::to_vec(&view).map_or(usize::MAX, |encoded| encoded.len());
        if !cells.is_empty() && bytes + size > RENDERED_BYTES {
            next_start = Some(view.index);
            break;
        }
        bytes += size;
        cells.push(view);
    }
    Ok(serde_json::to_vec(&serde_json::json!({
        "cells": cells,
        "total_cells": total,
        "next_start": next_start,
    }))
    .map_err(NotebookError::Json)?)
}

/// The validated change an edit applies; shape errors refuse before approval.
enum Change<'a> {
    Replace(CellSelector<'a>, &'a str),
    Insert(Option<usize>, CellKind, &'a str),
    Delete(CellSelector<'a>),
    ClearOutputs(CellSelector<'a>),
}

fn change(args: &EditNotebookArguments) -> Result<Change<'_>, DocumentError> {
    let index = args
        .cell_index
        .map(|index| usize::try_from(index.get()).unwrap_or(usize::MAX));
    let selector = || match (args.cell_id.as_ref(), index) {
        (Some(id), None) => Ok(CellSelector::Id(id.as_str())),
        (None, Some(index)) => Ok(CellSelector::Index(index)),
        _ => Err(DocumentError::Arguments(
            "name the cell with exactly one of cell_id or cell_index",
        )),
    };
    let source = || {
        args.source
            .as_deref()
            .ok_or(DocumentError::Arguments("this operation requires source"))
    };
    Ok(match args.operation {
        Operation::Replace => Change::Replace(selector()?, source()?),
        Operation::Delete => Change::Delete(selector()?),
        Operation::ClearOutputs => Change::ClearOutputs(selector()?),
        Operation::Insert => {
            if args.cell_id.is_some() {
                return Err(DocumentError::Arguments(
                    "insert places a cell by cell_index; cell_id is not accepted",
                ));
            }
            let kind = match args.cell_type {
                Some(CellType::Code) => CellKind::Code,
                Some(CellType::Markdown) => CellKind::Markdown,
                Some(CellType::Raw) => CellKind::Raw,
                None => return Err(DocumentError::Arguments("insert requires cell_type")),
            };
            Change::Insert(index, kind, source()?)
        }
    })
}

/// The edited notebook as a checked file effect over the bytes it was read from.
pub(super) fn prepare_edit(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<coding::file_effects::PreparedFile, DocumentError> {
    let args: EditNotebookArguments = decode_tool_input(input)?;
    let change = change(&args)?;
    let before = authorized_bytes(
        root,
        args.path.as_str(),
        expected,
        true,
        FILE_EFFECT_MAX_BYTES as usize + 1,
    )?;
    if before.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(DocumentError::EditTooLarge);
    }
    let mut notebook = Notebook::from_bytes(&before)?;
    match change {
        Change::Replace(selector, source) => notebook.edit_cell(selector, source)?,
        Change::Insert(index, kind, source) => {
            let at = index.unwrap_or_else(|| notebook.read_cells().len());
            notebook.insert_cell(at, kind, source)?;
        }
        Change::Delete(selector) => notebook.delete_cell(selector)?,
        Change::ClearOutputs(selector) => notebook.clear_outputs(selector)?,
    }
    let after = notebook.to_bytes()?;
    if after.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(DocumentError::EditTooLarge);
    }
    let output = serde_json::json!({
        "path": path_text(expected),
        "operation": args.operation_name(),
        "beforeBytes": before.len(),
        "afterBytes": after.len(),
        "cells": notebook.read_cells().len(),
    })
    .to_string()
    .into_bytes();
    Ok(coding::file_effects::PreparedFile::edit(
        expected.to_path_buf(),
        args.path.as_str().to_owned(),
        before,
        after,
        output,
    ))
}

impl EditNotebookArguments {
    fn operation_name(&self) -> &'static str {
        match self.operation {
            Operation::Replace => "replace",
            Operation::Insert => "insert",
            Operation::Delete => "delete",
            Operation::ClearOutputs => "clear_outputs",
        }
    }
}

#[cfg(test)]
mod tests;
