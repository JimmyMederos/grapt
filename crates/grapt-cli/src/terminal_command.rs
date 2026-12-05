//! Validated options for opening the native terminal.
use std::path::PathBuf;

use crate::selection::StartupSelection;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfileTrustDecision {
    #[default]
    Check,
    Remember,
    Revoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSource {
    Explicit,
    UserDefault,
    RepositoryDefault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCommand {
    pub profile: PathBuf,
    pub profile_source: ProfileSource,
    pub user_profile: Option<PathBuf>,
    pub profile_trust: ProfileTrustDecision,
    pub repository: PathBuf,
    pub setup: Option<PathBuf>,
    pub reasoning_effort: Option<String>,
    pub selection: StartupSelection,
    pub preset: Option<&'static str>,
    /// An existing Session to reopen in place of choosing or creating one.
    pub session: Option<grapt_types::SessionId>,
}
