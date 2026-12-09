// Copyright 2023-2026 SpaceXAI. Licensed under Apache-2.0.
// Modified by Grapt: public DTO pages, JSON, bounded output and no-overwrite publication.
use super::Completion;
use grapt_client::{client::SessionExport, wire::Spelled, Client, Connection};
use std::path::PathBuf;

mod file;
mod markdown;

#[derive(Clone, Copy, Debug)]
enum Format {
    Markdown,
    Json,
}
impl Format {
    fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Json => "json",
        }
    }
}

/// Why an export was not written.
#[derive(Debug, thiserror::Error)]
pub(super) enum ExportError {
    #[error("Use /export [markdown|json] [path].")]
    Usage,
    #[error("Select a session first.")]
    NoSession,
    #[error("Missing path.")]
    MissingPath,
    #[error("Unclosed or empty quoted path.")]
    UnclosedPath,
    #[error("{} already exists; choose a new path.", .0.display())]
    Exists(PathBuf),
    #[error("{0}")]
    InspectPath(#[source] std::io::Error),
    #[error("the Session changed during the export; no file written")]
    SessionChanged,
    #[error("Cannot create staging file {}: {source}", stage.display())]
    Stage {
        stage: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Cannot publish {}: {source}", path.display())]
    Publish {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Export failed: {source}; could not remove staging file {}: {cleanup}", stage.display())]
    PublishAndCleanup {
        stage: PathBuf,
        #[source]
        source: std::io::Error,
        cleanup: std::io::Error,
    },
    #[error("Complete export saved to {}; could not remove staging file {}: {source}", path.display(), stage.display())]
    Cleanup {
        path: PathBuf,
        stage: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Where an export is written, settled before its history is read.
#[derive(Debug)]
pub struct Target {
    format: Format,
    path: PathBuf,
}

/// Plan `/export [markdown|json] [path]` for the selected Session: refused
/// before anything is read when the arguments or the path will not do.
pub(super) fn plan<C: Connection>(client: &Client<C>, args: &str) -> Result<Target, ExportError> {
    let args = args.trim();
    let (format, path) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let format = match format {
        "" | "markdown" => Format::Markdown,
        "json" => Format::Json,
        _ => return Err(ExportError::Usage),
    };
    let session = client.selected().ok_or(ExportError::NoSession)?;
    let path = path.trim();
    // The rest of the line is one path, including spaces; no shell expansion.
    let path = if path.starts_with('"') || path.starts_with('\'') {
        let quote = path.chars().next().ok_or(ExportError::MissingPath)?;
        path.strip_prefix(quote)
            .and_then(|p| p.strip_suffix(quote))
            .filter(|p| !p.is_empty())
            .ok_or(ExportError::UnclosedPath)?
    } else {
        path
    };
    let path = if path.is_empty() {
        PathBuf::from(format!(
            "{}-export.{}",
            session.spelled(),
            format.extension()
        ))
    } else {
        PathBuf::from(path)
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return Err(ExportError::Exists(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ExportError::InspectPath(error)),
    }
    Ok(Target { format, path })
}

impl Target {
    /// Write the complete history; the file is never replaced.
    pub(super) fn publish(&self, history: &SessionExport, done: &mut Completion) {
        match file::publish(history, self.format, &self.path) {
            Ok(()) => {
                done.consume = true;
                done.notice = format!("Session exported to {}", self.path.display());
            }
            Err(error) => refused(done, &error),
        }
    }
}

/// An export that will not be written, and why.
pub(super) fn refused(done: &mut Completion, error: &dyn std::fmt::Display) {
    done.notice = format!("Export refused: {error}");
}
