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
///   JSON. The encoding failure is kept as the cause.
/// - [`CatalogError::Io`] — reading a file, or decompressing the bundled
///   catalog, failed. The io failure is kept as the cause.
/// - [`CatalogError::Client`] — the catalog client could not be constructed.
///   The construction failure is kept as the cause.
/// - [`CatalogError::Invalid`] — the request itself could not be built: a
///   malformed header was refused before any connection was opened, so this
///   is never a fetch failure. The typed builder failure is kept as the cause.
/// - [`CatalogError::Fetch`] — the catalog source could not be reached, or
///   stopped answering mid-fetch. The transport failure is kept as the cause.
#[derive(Debug, Clone)]
pub enum CatalogError {
    Refused(String),
    Parse(String, Option<Arc<serde_json::Error>>),
    Encode(String, Arc<serde_json::Error>),
    Io(String, Arc<std::io::Error>),
    Client(String, Arc<dyn std::error::Error + Send + Sync>),
    Invalid(String, Arc<reqwest::Error>),
    Fetch(String, Arc<reqwest::Error>),
}

impl CatalogError {
    /// The exact user-facing diagnostic, preserved from the original string.
    pub fn message(&self) -> &str {
        match self {
            Self::Refused(message)
            | Self::Encode(message, _)
            | Self::Client(message, _)
            | Self::Invalid(message, _) => message,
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
            Self::Refused(_) => None,
            Self::Parse(_, Some(cause)) => Some(&**cause),
            Self::Parse(_, None) => None,
            Self::Encode(_, cause) => Some(&**cause),
            Self::Io(_, cause) => Some(&**cause),
            Self::Client(_, cause) => Some(&**cause),
            Self::Invalid(_, cause) => Some(&**cause),
            Self::Fetch(_, cause) => Some(&**cause),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CatalogError;
    use std::sync::Arc;

    /// A value whose serializer always fails, so the encode cause is real.
    struct Unencodable;

    impl serde::Serialize for Unencodable {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("this value cannot be encoded"))
        }
    }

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

    #[test]
    fn client_and_encode_keep_their_typed_causes() {
        let construction = CatalogError::Client(
            "the model catalog client is unavailable".to_owned(),
            Arc::new(std::io::Error::other("the trust store is unreadable")),
        );
        assert_eq!(
            construction.to_string(),
            "the model catalog client is unavailable"
        );
        assert!(
            std::error::Error::source(&construction)
                .and_then(|cause| cause.downcast_ref::<std::io::Error>())
                .is_some(),
            "a client failure must keep its typed cause"
        );
        let unencodable = match serde_json::to_vec(&Unencodable) {
            Ok(_) => panic!("an always-failing serializer must not encode"),
            Err(error) => error,
        };
        let encode = CatalogError::Encode(
            "model catalog cache cannot be encoded".to_owned(),
            Arc::new(unencodable),
        );
        assert_eq!(encode.to_string(), "model catalog cache cannot be encoded");
        assert!(
            std::error::Error::source(&encode)
                .and_then(|cause| cause.downcast_ref::<serde_json::Error>())
                .is_some(),
            "an encode failure must keep serde's cause"
        );
    }
}
