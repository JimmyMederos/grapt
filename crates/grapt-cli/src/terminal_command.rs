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

#[derive(Debug, thiserror::Error)]
pub enum TerminalArgumentError {
    #[error("{0}")]
    Ephemeral(#[source] crate::command_error::CommandError),
    #[error("{0}\nRun `grapt code --help` for usage.")]
    Usage(&'static str),
    #[error("{0}\nRun `grapt code --help` for usage.")]
    Selection(#[source] crate::command_error::CommandError),
    #[error("invalid --session identity\nRun `grapt code --help` for usage.")]
    Session(#[source] grapt_types::id::IdError),
    #[error(
        "repository profile {} is unreadable: {:?}; repair access or name a profile with --profile",
        path.display(), source.kind()
    )]
    UnreadableProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no user configuration directory is known (set HOME, XDG_CONFIG_HOME or APPDATA); name one with --profile <profile>")]
    MissingUserProfile,
}
