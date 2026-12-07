//! Typed catalog failures, classified by the stage that refused.

use std::fmt;
use std::sync::Arc;

/// A catalog failure. Every variant carries the exact diagnostic its stage
/// produced, so the user-facing text is preserved verbatim and the stage
/// never has to be guessed from the message. A causal variant also keeps the
/// typed failure that produced it, reachable through [`std::error::Error::source`].
///
/// # Stages
///
/// - [`CatalogError::Refused`] — validation refused the input: a bound, an
///   identity, a selection, a protocol choice, or the source's own HTTP
///   refusal. Nothing further was read.
/// - [`CatalogError::Parse`] — bytes that promised a JSON shape did not keep
///   that promise. Where serde produced the failure, it is kept as the cause.
/// - [`CatalogError::Encode`] — a catalog value could not be encoded back to
///   JSON.
/// - [`CatalogError::Io`] — reading a file, or decompressing the bundled
///   catalog, failed. The io failure is kept as the cause.
/// - [`CatalogError::Client`] — the catalog client could not be constructed.
/// - [`CatalogError::Fetch`] — the catalog source could not be reached, or
///   stopped answering mid-fetch. The transport failure is kept as the cause.
#[derive(Debug)]
pub enum CatalogError {
    Refused(String),
    Parse(String, Option<Arc<serde_json::Error>>),
    Encode(String),
    Io(String, Arc<std::io::Error>),
    Client(String),
    Fetch(String, Arc<reqwest::Error>),
}

/// The typed causes are shared so a diagnostic stays cloneable exactly as
/// its message is; none of the three underlying error types is itself Clone.
impl Clone for CatalogError {
    fn clone(&self) -> Self {
        match self {
            Self::Refused(message) => Self::Refused(message.clone()),
            Self::Parse(message, cause) => {
                Self::Parse(message.clone(), cause.as_ref().map(Arc::clone))
            }
            Self::Encode(message) => Self::Encode(message.clone()),
            Self::Io(message, cause) => Self::Io(message.clone(), Arc::clone(cause)),
            Self::Client(message) => Self::Client(message.clone()),
            Self::Fetch(message, cause) => Self::Fetch(message.clone(), Arc::clone(cause)),
        }
    }
}

impl CatalogError {
    /// The exact user-facing diagnostic, preserved from the original string.
    pub fn message(&self) -> &str {
        match self {
            Self::Refused(message) | Self::Encode(message) | Self::Client(message) => message,
            Self::Parse(message, _) | Self::Io(message, _) | Self::Fetch(message, _) => message,
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

/// Equality is the diagnostic contract: the stage and its exact message. The
/// kept causes are opaque typed failures, not part of the message identity.
impl PartialEq for CatalogError {
    fn eq(&self, other: &Self) -> bool {
        self.message() == other.message()
            && std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl Eq for CatalogError {}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(_) | Self::Encode(_) | Self::Client(_) => None,
            Self::Parse(_, Some(cause)) => Some(&**cause),
            Self::Parse(_, None) => None,
            Self::Io(_, cause) => Some(&**cause),
            Self::Fetch(_, cause) => Some(&**cause),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CatalogError;
    use std::sync::Arc;

    #[test]
    fn causal_variants_keep_their_typed_causes() {
        let unreadable = CatalogError::Io(
            "unreadable".to_owned(),
            Arc::new(std::io::Error::other("nope")),
        );
        assert_eq!(unreadable.to_string(), "unreadable");
        assert!(std::error::Error::source(&unreadable).is_some());
        let cause = match serde_json::from_slice::<serde_json::Value>(b"not json") {
            Ok(_) => panic!("non-JSON must not parse"),
            Err(error) => error,
        };
        let damaged = CatalogError::Parse("not a catalog".to_owned(), Some(Arc::new(cause)));
        assert!(std::error::Error::source(&damaged).is_some());
        let absent = CatalogError::Parse("absent shape".to_owned(), None);
        assert!(std::error::Error::source(&absent).is_none());
    }
}
