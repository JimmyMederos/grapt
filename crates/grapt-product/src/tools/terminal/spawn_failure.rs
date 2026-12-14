//! How a terminal launch fails: OS creation APIs can fail after a child has
//! run but before its handles return, so a failure says whether its effects
//! are uncertain, and on Windows carries its launch diagnostic.

/// OS creation APIs can fail after a child has run but before handles return.
#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub(in crate::tools) struct SpawnFailure {
    pub detail: String,
    pub effects_uncertain: bool,
    #[source]
    pub(in crate::tools) source: Option<Box<dyn std::error::Error + Send + Sync>>,
    #[cfg(windows)]
    pub diagnostic: Option<serde_json::Value>,
}
impl SpawnFailure {
    #[cfg(any(windows, unix, test))]
    pub fn uncertain(detail: String) -> Self {
        Self {
            detail,
            effects_uncertain: true,
            source: None,
            #[cfg(windows)]
            diagnostic: None,
        }
    }
}
impl From<String> for SpawnFailure {
    fn from(detail: String) -> Self {
        Self {
            detail,
            effects_uncertain: false,
            source: None,
            #[cfg(windows)]
            diagnostic: None,
        }
    }
}
impl From<&str> for SpawnFailure {
    fn from(detail: &str) -> Self {
        detail.to_owned().into()
    }
}
impl SpawnFailure {
    pub(in crate::tools) fn caused_by(
        detail: String,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            source: Some(Box::new(source)),
            ..Self::from(detail)
        }
    }
}
