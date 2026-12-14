//! Local setup migration shared by the shell command and native import flow.
//!
//! Discovery and publication for external-agent migration.
//! Copyright 2025 OpenAI. Apache-2.0 (licenses/openai-codex/).
//! Modified for bounded reads, retained source text and exclusive creation.
use crate::command::import::{ImportCommand, ImportKind, ImportSource};
use std::path::{Path, PathBuf};

pub mod agents;
mod destination;
mod error;
pub(crate) use error::ImportError;
pub use error::MigrationError;
mod mcp_error;
pub(crate) use mcp_error::McpImportError;
mod files;
mod graph;
mod hooks;
mod instructions;
mod mcp;
mod mcp_source;
mod metadata;
mod plan;
mod rules;
mod skills;

/// Preview by default. Existing files and skill directories always win.
pub fn files(command: ImportCommand) -> Result<Vec<String>, MigrationError> {
    let directory = match command.directory {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir().map_err(MigrationError::io(
            "import working directory is unavailable",
        ))?,
    };
    let directory = std::fs::canonicalize(directory)
        .map_err(MigrationError::io("import directory cannot be resolved"))?;
    let home = home()?;
    let mut plan = plan::Plan::default();
    match command.kind {
        ImportKind::Instructions => {
            instructions::discover(&directory, &home, command.source, &mut plan)?
        }
        ImportKind::Skills => skills::discover(&directory, &home, command.source, &mut plan)?,
        ImportKind::Mcp | ImportKind::Hooks => {
            return Err(MigrationError::ImportKindRequiresRunningService);
        }
    }
    plan.finish(command.apply, command.kind.label(), command.source.label())
}

fn home() -> Result<PathBuf, MigrationError> {
    let value = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok_or(MigrationError::Import("home directory is unavailable"))?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(MigrationError::Import("home directory must be absolute"));
    }
    Ok(path)
}

fn display(path: &Path) -> String {
    path.to_string_lossy().escape_debug().to_string()
}

fn roots(directory: &Path, home: &Path, source: ImportSource) -> Vec<(PathBuf, PathBuf)> {
    let family = match source {
        ImportSource::Claude => ".claude",
        ImportSource::Codex => ".codex",
    };
    vec![
        (directory.join(family), directory.to_path_buf()),
        (home.join(family), home.to_path_buf()),
    ]
}

/// Run one explicitly selected import kind, rendering a diagnostic for the native UI.
pub async fn run(
    command: ImportCommand,
    limits: crate::CliLimits,
) -> Result<Vec<String>, (crate::ExitClass, String)> {
    run_typed(command, limits)
        .await
        .map_err(|error| (error.exit_class(), error.to_string()))
}

pub(crate) async fn run_typed(
    command: ImportCommand,
    limits: crate::CliLimits,
) -> Result<Vec<String>, ImportError> {
    if command.kind == ImportKind::Hooks && command.source != ImportSource::Claude {
        return Err(ImportError::HooksSource);
    }
    match command.kind {
        ImportKind::Mcp => mcp::report(command, limits).await,
        ImportKind::Hooks => hooks::run(command, limits).await,
        ImportKind::Instructions | ImportKind::Skills => {
            tokio::task::spawn_blocking(move || files(command))
                .await
                .map_err(ImportError::FileReader)?
                .map_err(ImportError::Files)
        }
    }
}
