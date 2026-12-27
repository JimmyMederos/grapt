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

use super::catalog::documents::{
    CellType, EditNotebookArguments, Operation, ReadNotebookArguments, ReadPdfArguments,
};
pub(super) use super::catalog::documents::{EDIT_NOTEBOOK_TOOL, READ_NOTEBOOK_TOOL, READ_PDF_TOOL};
use super::Readable;

/// A rendered page of cells or PDF text, sized under the capture bound.
const RENDERED_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DocumentError {
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Path(#[from] super::paths::ResolveError),
    #[error("{0}")]
    Read(#[from] grapt_tools::local::BoundedReadError),
    #[error("{0}")]
    Pdf(#[from] PdfError),
    #[error("{0}")]
    Notebook(#[from] NotebookError),
    #[error("{0}")]
    ReadWindow(#[from] read_window::ReadWindowError),
    #[error("{0}")]
    Image(#[from] super::image::ImageReplayError),
    #[error("cannot apply line offset or limit to a raster image; call read with only path")]
    ImageLineRangeNotSupported,
    #[error("read target changed after authorization")]
    ReadTargetChanged,
    #[error("read refuses directory {0}; use list")]
    ReadDirectory(String),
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
            let path = paths::resolve_existing_allowing_external(root, args.path.as_str(), false)?;
            (
                path.clone(),
                EffectTarget::Document(Readable::Pdf(path)),
                false,
            )
        }
        READ_NOTEBOOK_TOOL => {
            let args: ReadNotebookArguments = decode_tool_input(input)?;
            let path = paths::resolve_existing_allowing_external(root, args.path.as_str(), false)?;
            (
                path.clone(),
                EffectTarget::Document(Readable::Notebook(path)),
                false,
            )
        }
        _ => {
            let args: EditNotebookArguments = decode_tool_input(input)?;
            change(&args)?;
            let path = paths::resolve_existing_allowing_external(root, args.path.as_str(), true)?;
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
        capability: filesystem_capability(class, &resource, write),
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
    let target = match paths::resolve_existing_allowing_external(root, &args.path, false) {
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

/// Typed result of `read` so the executor preserves immutable image receipts
/// across hooks/plugins and captures pixel artifacts as secret-bearing.
pub(super) enum ReadOutput {
    Text(Vec<u8>),
    Image(Vec<u8>),
}

#[cfg(test)]
pub(super) fn run_read(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, DocumentError> {
    match run_read_typed(root, expected, input)? {
        ReadOutput::Text(bytes) | ReadOutput::Image(bytes) => Ok(bytes),
    }
}

pub(super) fn run_read_typed(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<ReadOutput, DocumentError> {
    let args: ReadArguments = decode_tool_input(input)?;
    let target = paths::resolve_existing_allowing_external(root, &args.path, false)?;
    if target != expected {
        return Err(DocumentError::ReadTargetChanged);
    }
    if target.is_dir() {
        return Err(DocumentError::ReadDirectory(args.path));
    }
    if probe_supported_raster(root, &target)? {
        if args.offset.is_some_and(|offset| offset.get() > 1) || args.limit.is_some() {
            return Err(DocumentError::ImageLineRangeNotSupported);
        }
        return super::image::run_path(root, expected, &args.path, super::image::Detail::High)
            .map(ReadOutput::Image)
            .map_err(DocumentError::Image);
    }
    let offset = args.offset.map_or(1, BoundedU64::get);
    let limit = args
        .limit
        .map_or(read_window::DEFAULT_READ_LINES, BoundedU64::get);
    let file = grapt_tools::local::open_below(root, &target)
        .map_err(read_window::ReadWindowError::Open)?;
    let ranged = args.offset.is_some() || args.limit.is_some();
    let mut rendered = read_window::page(
        file,
        &args.path,
        offset,
        limit,
        FILE_EFFECT_MAX_BYTES,
        ranged,
    )?;
    if offset == 1 && !paths::is_outside_workspace(root, &target) {
        let scoped = crate::instructions::scoped_for_read(root, &target);
        rendered.push_str(&scoped.render_text());
    }
    Ok(ReadOutput::Text(rendered.into_bytes()))
}

fn is_supported_raster_header(bytes: &[u8], probe_truncated: bool) -> bool {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
    {
        return true;
    }
    // `GIF87a`/`GIF89a` are ASCII prefixes; treat plain UTF-8 text files
    // without NUL or non-whitespace control bytes as text rather than GIF.
    // A multi-byte UTF-8 sequence straddling the 512-byte probe cut reports
    // `error_len() == None` and is still valid text.
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let valid_utf8 = match std::str::from_utf8(bytes) {
            Ok(_) => true,
            Err(error) => probe_truncated && error.error_len().is_none(),
        };
        let plain_text = valid_utf8
            && !bytes.contains(&0)
            && !bytes
                .iter()
                .any(|&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'));
        return !plain_text;
    }
    false
}

fn probe_supported_raster(root: &Path, target: &Path) -> Result<bool, DocumentError> {
    use std::io::Read;
    let file =
        grapt_tools::local::open_below(root, target).map_err(read_window::ReadWindowError::Open)?;
    let mut header = [0u8; 512];
    let mut read = 0usize;
    let mut limited = file.take(header.len() as u64);
    while read < header.len() {
        let count = limited
            .read(&mut header[read..])
            .map_err(read_window::ReadWindowError::Read)?;
        if count == 0 {
            break;
        }
        read += count;
    }
    Ok(is_supported_raster_header(
        &header[..read],
        read == header.len(),
    ))
}

/// The authorized file's bytes, read only if it is still that regular file.
fn authorized_bytes(
    root: &Path,
    requested: &str,
    expected: &Path,
    write: bool,
    bound: usize,
) -> Result<Vec<u8>, DocumentError> {
    let target = paths::resolve_existing_allowing_external(root, requested, write)?;
    if target != expected {
        return Err(DocumentError::TargetChanged);
    }
    if !std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_file()) {
        return Err(DocumentError::NotRegular(requested.to_owned()));
    }
    Ok(grapt_tools::local::read_below(root, &target, bound as u64)?)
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
            let pages = grapt_tools::pdf::read_page_report(
                &bytes,
                &PageRange::parse(args.pages.as_str())?,
            )?;
            let mut rendered = String::new();
            if let Some(total) = pages.clamped_to {
                rendered.push_str(&format!(
                    "Note: document ends at page {total}. The requested range was shortened.\n"
                ));
            }
            for (number, reason) in pages.unreadable {
                rendered.push_str(&format!("Warning: page {number} unreadable ({reason})\n"));
            }
            for (number, warning) in pages.warnings {
                rendered.push_str(&format!("Warning: page {number}: {warning}\n"));
            }
            for page in pages.pages {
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
        "sha256": coding::patch::sha256(&after),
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
