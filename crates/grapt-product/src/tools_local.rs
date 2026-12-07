//! Local file reads, search, text patches and terminal I/O support.
//!
//! The application owns authorization, process adapters and durable effects.

/// Maximum bytes in one local file effect.
pub const FILE_EFFECT_MAX_BYTES: u64 = 1_024 * 1_024;

pub mod filesystem;
pub mod patch;
pub mod read_lines;
pub mod read_window;
pub(crate) mod schema;
pub mod search;
pub mod terminal;
