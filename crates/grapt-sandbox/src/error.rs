//! Typed preparation failures for the contained-launch backends.

use std::fmt;

/// A failure raised while preparing a contained shell, before the backend
/// returns a running process. Each variant carries the backend's exact
/// diagnostic; the launch boundary folds it into a `SpawnFailure` refusal
/// with `effects_possible` decided where the attempt is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxError {
    /// Request, policy, write-target or path validation refused the input.
    Invalid(String),
    /// Backend preparation failed: mounts, profiles, filters, registries,
    /// leases, or launcher startup.
    Preparation(String),
    /// The backend's inner helper failed after containment was installed.
    Helper(String),
}

impl SandboxError {
    /// The exact user-facing diagnostic, preserved from the original string.
    pub fn message(&self) -> &str {
        match self {
            Self::Invalid(message) | Self::Preparation(message) | Self::Helper(message) => message,
        }
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for SandboxError {}
