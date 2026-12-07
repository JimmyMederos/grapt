//! Typed catalog failures, classified by the stage that refused.

use std::fmt;

/// A catalog failure. Every variant carries the exact diagnostic its stage
/// produced, so the user-facing text is preserved verbatim and the stage
/// never has to be guessed from the message.
///
/// # Stages
///
/// - [`CatalogError::Refused`] — validation refused the input: a bound, an
///   identity, a selection or a protocol choice. Nothing further was read.
/// - [`CatalogError::Parse`] — bytes that promised a JSON shape did not keep
///   that promise.
/// - [`CatalogError::Encode`] — a catalog value could not be encoded back to
///   JSON.
/// - [`CatalogError::Io`] — reading a file, or decompressing the bundled
///   catalog, failed.
/// - [`CatalogError::Client`] — the catalog client could not be constructed.
/// - [`CatalogError::Fetch`] — the catalog source could not be reached, or
///   did not answer the fetch within its bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    Refused(String),
    Parse(String),
    Encode(String),
    Io(String),
    Client(String),
    Fetch(String),
}

impl CatalogError {
    /// The exact user-facing diagnostic, preserved from the original string.
    pub fn message(&self) -> &str {
        match self {
            Self::Refused(message)
            | Self::Parse(message)
            | Self::Encode(message)
            | Self::Io(message)
            | Self::Client(message)
            | Self::Fetch(message) => message,
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for CatalogError {}
