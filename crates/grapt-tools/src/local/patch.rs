//! Bounded text-patch parsing and contextual matching, without filesystem effects.
//!
//! The application resolves paths, authorizes changes and applies the resulting
//! contents through its governed filesystem plan.
//!
//! The patch model below is adapted from `openai/codex` (Copyright 2025 OpenAI,
//! Apache-2.0; see licenses/openai-codex), modified by Grapt for bounded parsing.

use std::path::PathBuf;

mod parser;
mod seek;
mod streaming;
mod text;
mod update;

pub use parser::parse_patch;
pub use update::{updated, PatchMatchError};

/// Text patch input grammar for providers that support freeform tool input.
pub const GRAMMAR: &str = include_str!("patch/grammar.lark");

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq, Clone)]
/// A malformed text patch or hunk.
pub enum ParseError {
    InvalidPatchError(String),
    InvalidHunkError { message: String, line_number: usize },
}
impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPatchError(message) => write!(f, "invalid patch: {message}"),
            Self::InvalidHunkError {
                message,
                line_number,
            } => write!(f, "invalid hunk at line {line_number}, {message}"),
        }
    }
}
impl std::error::Error for ParseError {}

pub const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub const END_PATCH_MARKER: &str = "*** End Patch";
pub const ADD_FILE_MARKER: &str = "*** Add File: ";
pub const DELETE_FILE_MARKER: &str = "*** Delete File: ";
pub const UPDATE_FILE_MARKER: &str = "*** Update File: ";
pub const MOVE_TO_MARKER: &str = "*** Move to: ";
pub const EOF_MARKER: &str = "*** End of File";
pub const CHANGE_CONTEXT_MARKER: &str = "@@ ";
pub const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

#[derive(Debug, PartialEq, Clone)]
/// One requested file addition, deletion or contextual update.
pub enum Hunk {
    Add {
        path: PathBuf,
        contents: String,
    },
    Delete {
        path: PathBuf,
    },
    Update {
        path: PathBuf,
        move_path: Option<PathBuf>,

        /// Chunks should be in order, i.e. the `change_context` of one chunk
        /// should occur later in the file than the previous chunk.
        chunks: Vec<Chunk>,
    },
}

#[derive(Debug, Default, PartialEq, Clone)]
/// A parsed contextual replacement; matching metadata stays internal.
pub struct Chunk {
    /// A single line of context used to narrow down the position of the chunk
    /// (this is usually a class, method, or function definition.)
    pub(super) change_context: Option<String>,

    /// A contiguous block of lines that should be replaced with `new_lines`.
    /// `old_lines` must occur strictly after `change_context`.
    pub(super) old_lines: Vec<String>,
    pub(super) new_lines: Vec<String>,

    /// Pairs of indices into `old_lines` and `new_lines` that identify lines
    /// parsed as context rather than inferred to be equal by their contents.
    pub(super) context_line_indices: Vec<(usize, usize)>,

    /// If set to true, `old_lines` must occur at the end of the source file.
    /// (Tolerance around trailing newlines should be encouraged.)
    pub(super) is_end_of_file: bool,
}

impl Chunk {
    /// Adds a context line to both sides while recording its corresponding
    /// indices so it remains distinguishable from identical changed lines.
    pub fn push_context_line(&mut self, line: String) {
        self.context_line_indices
            .push((self.old_lines.len(), self.new_lines.len()));
        self.old_lines.push(line.clone());
        self.new_lines.push(line);
    }
}
