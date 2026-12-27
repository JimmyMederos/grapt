use std::io::{self, IsTerminal, Read, Write};

use grapt_tools::{
    notebook::{Notebook, NotebookError, MAX_NOTEBOOK_BYTES},
    pdf::{read_page_report, PageRange, PdfError, MAX_PDF_BYTES},
};

use super::{diagnostic_exit, output_sink};
use crate::command::documents::{DocumentsCommand, NotebookCommand};
use crate::{CliLimits, ExitClass, OutputMode};

#[derive(Debug, thiserror::Error)]
enum DocumentError {
    #[error("provide the document on standard input; see grapt documents --help")]
    TerminalInput,
    #[error("cannot read document from standard input: {0}")]
    Input(#[source] io::Error),
    #[error(transparent)]
    Pdf(#[from] PdfError),
    #[error(transparent)]
    Notebook(#[from] NotebookError),
    #[error("cannot encode document output: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("cannot write document output: {0}")]
    Output(#[source] io::Error),
}

pub(super) async fn execute(command: DocumentsCommand, limits: CliLimits) -> u8 {
    let task = tokio::task::spawn_blocking(move || match run(command) {
        Ok(()) => ExitClass::Success.code(),
        Err(error) => {
            let class = match error {
                DocumentError::TerminalInput
                | DocumentError::Pdf(PdfError::InvalidPageRange | PdfError::TooManySelectedPages) => {
                    ExitClass::Usage
                }
                DocumentError::Input(_) | DocumentError::Pdf(_) | DocumentError::Notebook(_) => {
                    ExitClass::Refused
                }
                DocumentError::Encode(_) | DocumentError::Output(_) => ExitClass::Output,
            };
            diagnostic_exit(&mut output_sink(OutputMode::Text, limits), class, &error)
        }
    });
    match task.await {
        Ok(code) => code,
        Err(error) => diagnostic_exit(
            &mut output_sink(OutputMode::Text, limits),
            ExitClass::Child,
            &error,
        ),
    }
}

fn run(command: DocumentsCommand) -> Result<(), DocumentError> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(DocumentError::TerminalInput);
    }
    match command {
        DocumentsCommand::Pdf { pages } => {
            let pages = PageRange::parse(&pages)?;
            let bytes = read_input(stdin, MAX_PDF_BYTES)?;
            let mut report = read_page_report(&bytes, &pages)?;
            let warnings = std::mem::take(&mut report.warnings);
            let pages = report.into_pages()?;
            for (number, warning) in warnings {
                writeln!(io::stderr().lock(), "Warning: page {number}: {warning}")
                    .map_err(DocumentError::Output)?;
            }
            let mut output = io::stdout().lock();
            write_json(&mut output, &pages)?;
            output.flush().map_err(DocumentError::Output)
        }
        DocumentsCommand::Notebook(command) => {
            let bytes = read_input(stdin, MAX_NOTEBOOK_BYTES)?;
            let document = Notebook::from_bytes(&bytes)?;
            let mut output = io::stdout().lock();
            notebook(command, document, &mut output)?;
            output.flush().map_err(DocumentError::Output)
        }
    }
}

fn read_input(stdin: io::Stdin, max_bytes: usize) -> Result<Vec<u8>, DocumentError> {
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(DocumentError::Input)?;
    Ok(bytes)
}

fn notebook(
    command: NotebookCommand,
    mut notebook: Notebook,
    output: &mut impl Write,
) -> Result<(), DocumentError> {
    match command {
        NotebookCommand::Read => {
            return write_json(output, &notebook.read_cells().collect::<Vec<_>>())
        }
        NotebookCommand::Edit { cell, source } => notebook.edit_cell(cell.selector(), &source)?,
        NotebookCommand::Insert {
            index,
            kind,
            source,
        } => notebook.insert_cell(index, kind, &source)?,
        NotebookCommand::Delete(cell) => notebook.delete_cell(cell.selector())?,
        NotebookCommand::ClearOutputs(cell) => notebook.clear_outputs(cell.selector())?,
    }
    output
        .write_all(&notebook.to_bytes()?)
        .map_err(DocumentError::Output)
}

fn write_json(output: &mut impl Write, value: &impl serde::Serialize) -> Result<(), DocumentError> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n").map_err(DocumentError::Output)
}
