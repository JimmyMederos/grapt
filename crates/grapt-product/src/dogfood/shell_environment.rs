//! Shell environment construction.
//! Copyright 2025 OpenAI.
//! SPDX-License-Identifier: Apache-2.0
//! Modified by Grapt: bounded JSONC config, OS-native values, mandatory final
//! credential filtering, and a prepared snapshot shared by shell/PTY adapters.
use grapt_config::ConfigValue;
use grapt_types::SessionId;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use super::catalog_config::CatalogDocument;

mod agent;
mod config;
pub(super) mod configured_program;
mod hooks;
#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum EnvironmentError {
    #[cfg(windows)]
    #[error("SystemRoot is unavailable for the shell adapter")]
    MissingSystemRoot,
    #[error("{0}")]
    CatalogDiscovery(String),
    #[error("{0}")]
    RepositoryAssignment(String),
    #[error("shell_environment_policy.{0} must be an array of globs")]
    PatternListNotArray(&'static str),
    #[error("shell environment glob could not be compiled")]
    GlobCompilation(#[source] regex::Error),
    #[error("{0}")]
    WorkspacePath(#[from] crate::dogfood::authority_path::RelativePathError),
    #[error("{0} executable must be absolute or a PATH name")]
    InvalidExecutableName(String),
    #[error("{0} PATH is unavailable; configure an absolute executable")]
    MissingPath(String),
    #[error("{0} PATH exceeds 1024 directories")]
    PathBudget(String),
    #[error("{label} PATH directory is unreadable; configure an absolute executable")]
    UnreadablePathDirectory {
        label: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{label} PATH candidate is unreadable; configure an absolute executable")]
    UnreadablePathCandidate {
        label: String,
        #[source]
        source: std::io::Error,
    },
    #[cfg(not(unix))]
    #[error("{0} PATH alias changes its dispatch name; configure an absolute user command for this alias")]
    PathAliasDispatchMismatch(String),
    #[error("{0} executable not found outside the workspace; install it or configure an absolute user-owned command")]
    NoExternalExecutable(String),
    #[error("configured command PATH directory is unreadable; fix the user PATH before retrying")]
    UnreadableConfiguredPathDirectory(#[source] std::io::Error),
    #[error("configured command PATH cannot be encoded; fix the user PATH before retrying")]
    UnencodableConfiguredPath(#[source] std::env::JoinPathsError),
    #[error("shell environment exceeds 1024 entries or 256 KiB")]
    EnvironmentBudget,
    #[error("parent shell environment exceeds 1024 entries or 256 KiB")]
    ParentBudget,
    #[error("shell environment name is not UTF-8")]
    NonUnicodeName,
    #[error("shell environment has an invalid name or value bound")]
    InvalidNameOrValue,
    #[error("config shell_environment_policy must be an object")]
    PolicyNotObject,
    #[error("config shell_environment_policy.inherit must be all, core or none")]
    InvalidInheritance,
    #[error("config shell_environment_policy.set must be an object of strings")]
    SetNotObject,
    #[error("shell environment set exceeds 64 entries")]
    SetBudget,
    #[error("shell environment set values must be strings")]
    NonStringSetValue,
    #[error("unsupported shell_environment_policy field; supported: inherit, exclude, include_only, set")]
    UnknownPolicyField,
    #[error("shell environment filters exceed 64 patterns")]
    PatternBudget,
    #[error("shell environment glob must contain 1..256 bytes")]
    InvalidGlob,
    #[error(
        "configured command environment exceeds its entry or byte bounds after PATH resolution"
    )]
    ConfiguredEnvironmentBudget,
    #[error("configured command PATH exceeds 1024 directories")]
    ConfiguredPathBudget,
    #[error(
        "configured command PATH has no external directories; add installed tools to the user PATH"
    )]
    NoExternalPathDirectories,
}

// Existing hook and tool output boundaries still take their detail as text.
impl From<EnvironmentError> for String {
    fn from(error: EnvironmentError) -> Self {
        error.to_string()
    }
}

const MAX_ENTRIES: usize = 1024;
const MAX_BYTES: usize = 256 * 1024;
const MAX_VALUE_BYTES: usize = 32 * 1024;
const MAX_NAME_BYTES: usize = 256;

/// Repository configuration can never place a value, such as a loader or
/// interpreter setting, into a command's environment.
const PROJECT_SET_REFUSAL: &str =
    "project configuration cannot set shell environment values; remove `shell_environment_policy.set` from this document and set them in your user configuration";

#[derive(Default, Clone, Copy)]
enum Inherit {
    #[default]
    All,
    Core,
    None,
}

#[derive(Default)]
struct Policy {
    inherit: Inherit,
    exclude: Vec<regex::Regex>,
    include_only: Vec<regex::Regex>,
    set: BTreeMap<OsString, OsString>,
    credentials: Vec<String>,
}

/// Values stay private and never enter Debug, approval metadata or diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::dogfood) struct Environment(BTreeMap<OsString, OsString>);

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellEnvironment")
            .field("names", &self.names())
            .finish_non_exhaustive()
    }
}

/// The surface value StateEngine's seat tooling expects; it is its id, not
/// the product's display name.
const SEAT_SURFACE: &str = "secode"; // grapt-rename: keep

impl Environment {
    /// Stamp runtime identity after user policy and launcher credentials are removed.
    pub(super) fn with_session(mut self, session: &SessionId) -> Result<Self, EnvironmentError> {
        self.0.retain(|name, _| {
            !["CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"]
                .iter()
                .any(|key| {
                    name.to_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(key))
                })
        });
        insert(
            &mut self.0,
            "SECODE_SESSION_ID".into(),
            session.as_str().into(),
            cfg!(windows),
        )?;
        insert(
            &mut self.0,
            "STATEENGINE_SEAT_SURFACE".into(),
            SEAT_SURFACE.into(),
            cfg!(windows),
        )?;
        insert(
            &mut self.0,
            "GIT_TERMINAL_PROMPT".into(),
            "0".into(),
            cfg!(windows),
        )?;
        insert(
            &mut self.0,
            "GIT_EDITOR".into(),
            "true".into(),
            cfg!(windows),
        )?;
        insert(
            &mut self.0,
            "GCM_INTERACTIVE".into(),
            "never".into(),
            cfg!(windows),
        )?;
        insert(&mut self.0, "GIT_ASKPASS".into(), "".into(), cfg!(windows))?;
        insert(&mut self.0, "SSH_ASKPASS".into(), "".into(), cfg!(windows))?;
        insert(
            &mut self.0,
            "SSH_ASKPASS_REQUIRE".into(),
            "never".into(),
            cfg!(windows),
        )?;
        if self.0.len() > MAX_ENTRIES
            || self.0.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > MAX_BYTES
        {
            return Err(EnvironmentError::EnvironmentBudget);
        }
        Ok(self)
    }

    /// A command environment: the user's documents set and filter values; each
    /// repository document can only remove names.
    pub(super) fn for_agent(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        documents: &[CatalogDocument],
        credentials: &[String],
    ) -> Result<Self, EnvironmentError> {
        let windows = cfg!(windows);
        let (user, repo) = config::split(documents);
        let mut policy = Policy::from_user(&user)?.for_agent(windows)?;
        policy.credentials.extend_from_slice(credentials);
        let narrowings = config::Narrowing::from_repo(&repo, PROJECT_SET_REFUSAL)?;
        // Repository filters remove inherited names only; harness defaults and
        // the user's own values stay.
        let inherited = parent.into_iter().filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                narrowings
                    .iter()
                    .all(|narrowing| narrowing.retains(name, windows))
            })
        });
        Self::from_parent(inherited, &policy, windows)
    }

    /// Keep only the names every repository narrowing retains.
    fn narrow(&mut self, narrowings: &[config::Narrowing], windows: bool) {
        self.0.retain(|name, _| {
            name.to_str().is_some_and(|name| {
                narrowings
                    .iter()
                    .all(|narrowing| narrowing.retains(name, windows))
            })
        });
    }

    #[cfg(test)]
    pub(super) fn filtered_parent(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, EnvironmentError> {
        Self::from_parent(parent, &Policy::default(), cfg!(windows))
    }

    #[cfg(test)]
    pub(super) fn parent() -> Result<Self, EnvironmentError> {
        Self::filtered_parent(std::env::vars_os())
    }

    fn from_parent(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        policy: &Policy,
        windows: bool,
    ) -> Result<Self, EnvironmentError> {
        let mut values = BTreeMap::new();
        let mut bytes = 0usize;
        for (index, (name, value)) in parent.into_iter().enumerate() {
            bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
            if index >= MAX_ENTRIES || bytes > MAX_BYTES {
                return Err(EnvironmentError::ParentBudget);
            }
            // A name that cannot be matched safely cannot bypass filtering.
            let Some(text) = name.to_str() else { continue };
            if (windows && text.starts_with('=')) || secret_name(text, &policy.credentials) {
                continue;
            }
            if matches!(policy.inherit, Inherit::None)
                || (matches!(policy.inherit, Inherit::Core) && !core_name(text, windows))
                || policy.exclude.iter().any(|p| p.is_match(text))
            {
                continue;
            }
            insert(&mut values, name, value, windows)?;
        }
        for (name, value) in &policy.set {
            insert(&mut values, name.clone(), value.clone(), windows)?;
        }
        values.retain(|name, _| {
            name.to_str().is_some_and(|text| {
                !secret_name(text, &policy.credentials)
                    && (policy.include_only.is_empty()
                        || policy.include_only.iter().any(|p| p.is_match(text)))
            })
        });
        if values.len() > MAX_ENTRIES
            || values.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > MAX_BYTES
        {
            return Err(EnvironmentError::EnvironmentBudget);
        }
        Ok(Self(values))
    }

    pub(in crate::dogfood) fn names(&self) -> Vec<String> {
        self.0
            .keys()
            .filter_map(|k| k.to_str().map(str::to_owned))
            .collect()
    }

    pub(in crate::dogfood) fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.0.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

fn insert(
    values: &mut BTreeMap<OsString, OsString>,
    name: OsString,
    value: OsString,
    windows: bool,
) -> Result<(), EnvironmentError> {
    let text = name.to_str().ok_or(EnvironmentError::NonUnicodeName)?;
    if text.is_empty()
        || text.len() > MAX_NAME_BYTES
        || text.contains(['=', '\0'])
        || value.len() > MAX_VALUE_BYTES
        || value.as_encoded_bytes().contains(&0)
    {
        return Err(EnvironmentError::InvalidNameOrValue);
    }
    if windows {
        values.retain(|existing, _| !existing.to_string_lossy().eq_ignore_ascii_case(text));
    }
    values.insert(name, value);
    Ok(())
}

pub(super) fn secret_name(name: &str, credentials: &[String]) -> bool {
    let upper = name.to_ascii_uppercase();
    grapt_service::launcher_environment::is_launcher_identity(OsStr::new(name))
        || ["KEY", "SECRET", "TOKEN", "PASSWORD"]
            .iter()
            .any(|p| upper.contains(p))
        || credentials.iter().any(|p| p.eq_ignore_ascii_case(name))
}

fn core_name(name: &str, windows: bool) -> bool {
    let core: &[&str] = if windows {
        &[
            "PATH",
            "PATHEXT",
            "SHELL",
            "COMSPEC",
            "SYSTEMROOT",
            "WINDIR",
            "SYSTEMDRIVE",
            "USERNAME",
            "USERDOMAIN",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "PROGRAMW6432",
            "PROGRAMDATA",
            "LOCALAPPDATA",
            "APPDATA",
            "TEMP",
            "TMP",
            "TMPDIR",
            "POWERSHELL",
            "PWSH",
        ]
    } else {
        &[
            "PATH", "SHELL", "TMPDIR", "TEMP", "TMP", "HOME", "LANG", "LC_ALL", "LC_CTYPE",
            "LOGNAME", "USER",
        ]
    };
    core.iter().any(|p| p.eq_ignore_ascii_case(name))
}

#[cfg(windows)]
pub(in crate::dogfood) fn allow_shell_environment(
    command: &mut tokio::process::Command,
) -> Result<(), EnvironmentError> {
    let root = std::env::var_os("SystemRoot").ok_or(EnvironmentError::MissingSystemRoot)?;
    command.env("SystemRoot", root);
    Ok(())
}

#[cfg(not(windows))]
pub(in crate::dogfood) fn allow_shell_environment(
    _command: &mut tokio::process::Command,
) -> Result<(), EnvironmentError> {
    Ok(())
}
