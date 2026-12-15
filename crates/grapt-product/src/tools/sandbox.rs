//! Prepared shell isolation. Configuration selects policy; only the native
//! child reports what actually enforced it. MSYS degradation needs its own grant.
use grapt_extensions::{user_owned, CatalogSources};
use grapt_types::RealizedEnforcement;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

mod config;
pub(crate) use config::{private_paths, SandboxConfigError};
#[cfg(test)]
mod git_metadata_tests;
mod preflight;
pub(crate) use preflight::run as preflight;
pub(crate) mod msys;
mod notice;
mod receipt;
pub(super) use receipt::Receipt;
pub(crate) use receipt::{project as project_receipt, ReceiptError};
#[cfg(target_os = "linux")]
pub(crate) mod posix;
#[cfg(any(unix, windows, test))]
mod scratch;
#[cfg(windows)]
pub(super) mod windows;

fn backend() -> &'static str {
    if cfg!(target_os = "linux") {
        "bwrap"
    } else if cfg!(target_os = "macos") {
        "seatbelt"
    } else {
        "mxc"
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn unsupported_platform_refusal() -> String {
    if cfg!(target_os = "macos") {
        refusal(
            &degraded("macOS Seatbelt shell containment is not wired into this build"),
            "macOS Seatbelt sandbox unavailable; no command ran; set \"sandbox\": {\"enabled\": false} in user grapt.json to opt out",
        )
    } else {
        refusal(
            &degraded("OS shell containment is unavailable on this platform"),
            "sandbox unavailable; no command ran; set \"sandbox\": {\"enabled\": false} in user grapt.json to opt out",
        )
    }
}

/// Why sandbox enablement could not be read from configuration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnablementError {
    #[error("{0}")]
    Catalog(grapt_extensions::CatalogError),
    #[error("{0}")]
    Config(#[from] SandboxConfigError),
}

pub(crate) fn windows_enabled(root: &Path, service: &Path) -> Result<bool, EnablementError> {
    if !cfg!(windows) {
        return Ok(false);
    }
    Ok(Plan::configured(root, service)?.is_some())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::tools) struct Plan {
    git_metadata_read_only: bool,
    readable: Vec<PathBuf>,
    writable: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    /// Protected Git `commondir` slots. Host Git follows one whenever it
    /// exists, so a missing one is held by a file naming its own directory.
    #[serde(default)]
    git_pointers: Vec<PathBuf>,
    #[serde(default)]
    denied: Vec<PathBuf>,
    /// Denied credential files, each with the bytes that hold it while absent.
    #[serde(default)]
    credential_files: Vec<(PathBuf, Vec<u8>)>,
    network: bool,
    #[cfg(unix)]
    profile_scope: [u8; 16],
    /// When the host temp directory was omitted from `writable` because it is
    /// an ancestor of the workspace, the planner records it here so the helper
    /// (whose environment is cleared) creates a private per-command scratch
    /// directory inside it and sets `TMPDIR`/`TEMP`/`TMP`.
    #[serde(default)]
    private_temp_parent: Option<PathBuf>,
    /// Exact Unix per-UID scratch anchor path (`<temp_parent>/grapt-scratch-<euid>`)
    /// recorded by the planner when `private_temp_parent` is disabled due to a
    /// temp-overlapping write grant, so the helper precreates/verifies ONLY this
    /// exact path and never touches unrelated protected entries by basename.
    #[serde(default)]
    protected_scratch_anchor: Option<PathBuf>,
    /// Configuration slots left out of `protected` because no carveout needs
    /// them; a later write grant reaching one is refused. The helper never
    /// takes grants, so they stay with the planner.
    #[serde(skip)]
    config_fences: Vec<PathBuf>,
}

impl Plan {
    #[cfg(unix)]
    fn profile_scope_name(&self) -> String {
        self.profile_scope
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(super) fn git_metadata_read_only(&self) -> bool {
        self.git_metadata_read_only
    }

    pub(crate) fn network_enabled(&self) -> bool {
        self.network
    }

    pub(super) fn without_network(mut self) -> Self {
        self.network = false;
        self
    }

    #[cfg(any(target_os = "linux", windows, test))]
    pub(super) fn private_temp_parent(&self) -> Option<&Path> {
        self.private_temp_parent.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn protected_scratch_anchor(&self) -> Option<&Path> {
        self.protected_scratch_anchor.as_deref()
    }

    pub(super) fn policy(&self) -> grapt_sandbox::Policy {
        grapt_sandbox::Policy {
            readable_roots: self.readable.clone(),
            writable_roots: self.writable.clone(),
            protected_paths: self.protected.clone(),
            denied_paths: self.denied.clone(),
            network: if self.network {
                grapt_sandbox::NetworkAccess::On
            } else {
                grapt_sandbox::NetworkAccess::Off
            },
            file_placeholders: self
                .git_pointers
                .iter()
                .map(|path| grapt_sandbox::FilePlaceholder {
                    path: path.clone(),
                    // `.` names the Git directory itself as its common
                    // directory: how Git reads a directory without one.
                    contents: b".\n".to_vec(),
                })
                .chain(self.credential_files.iter().map(|(path, contents)| {
                    grapt_sandbox::FilePlaceholder {
                        path: path.clone(),
                        contents: contents.clone(),
                    }
                }))
                .collect(),
        }
    }

    /// Policy used when previewing scoped write grants before approval: guards
    /// the Unix per-UID scratch anchor even when `private_temp_parent` is still
    /// active, matching `Plan::filesystem()` so overlapping grants fail before
    /// approval rather than later during `WriteTarget::from_file`.
    pub(super) fn preview_policy(&self) -> grapt_sandbox::Policy {
        let mut policy = self.policy();
        policy.protected_paths = self.protected_paths_with_scratch_anchor();
        policy
    }

    fn protected_paths_with_scratch_anchor(&self) -> Vec<PathBuf> {
        #[cfg(unix)]
        {
            let mut protected = self.protected.clone();
            let temp_parent = self
                .private_temp_parent
                .clone()
                .or_else(|| config::canonical_temp_dir().ok());
            if let Some(parent) = temp_parent {
                let anchor = scratch::unix_scratch_anchor_path(&parent);
                if !protected.iter().any(|existing| existing == &anchor) {
                    protected.push(anchor);
                }
            }
            protected
        }
        #[cfg(not(unix))]
        {
            self.protected.clone()
        }
    }

    pub(super) fn path_count(&self) -> usize {
        self.readable.len()
            + self.writable.len()
            + self.protected.len()
            + self.denied.len()
            + usize::from(self.private_temp_parent.is_some())
    }

    pub(super) fn add_write_target(&mut self, path: &Path) -> Result<(), SandboxConfigError> {
        let canonical_target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let reaches = |grant: &Path| {
            self.config_fences
                .iter()
                .find(|slot| slot.starts_with(grant) || grant.starts_with(slot))
        };
        if let Some(slot) = reaches(path).or_else(|| reaches(&canonical_target)) {
            return Err(SandboxConfigError::ProtectedConfigGrant(slot.clone()));
        }
        if !self.writable.iter().any(|held| held == path) {
            self.writable.push(path.to_path_buf());
        }
        let temp_parent = match self.private_temp_parent.clone() {
            Some(parent) => parent,
            None => config::canonical_temp_dir()?,
        };
        if config::path_overlaps_scratch(path, &temp_parent)
            || config::path_overlaps_scratch(&canonical_target, &temp_parent)
        {
            self.private_temp_parent = None;
            self.protected_scratch_anchor =
                config::protect_unix_scratch_anchor(&mut self.protected, &temp_parent)?;
        }
        config::check_path_budget(self.path_count(), false)
    }

    pub(super) fn read(
        root: &Path,
        sources: &CatalogSources,
    ) -> Result<Option<Self>, SandboxConfigError> {
        config::read(root, sources)
    }

    /// The plan the user's and the workspace's configuration select for
    /// processes started in `root`; `None` when isolation is off.
    pub(super) fn configured(root: &Path, service: &Path) -> Result<Option<Self>, EnablementError> {
        let environment = grapt_extensions::CatalogEnvironment::read(service)
            .map_err(EnablementError::Catalog)?;
        let sources = CatalogSources::read(root, environment).map_err(EnablementError::Catalog)?;
        Ok(Self::read(root, &sources)?)
    }

    pub(super) fn filesystem(&self) -> grapt_types::FilesystemAuthority {
        let identities = |paths: &[PathBuf]| -> Vec<grapt_types::PathIdentity> {
            paths
                .iter()
                .map(|path| grapt_types::PathIdentity::canonical(super::path_text(path)))
                .collect()
        };
        let protected = self.protected_paths_with_scratch_anchor();
        grapt_types::FilesystemAuthority::new(
            identities(&self.readable),
            identities(&self.writable),
            identities(protected.as_slice()),
        )
        .with_read_deny(identities(&self.denied))
    }
    pub(super) fn egress(&self) -> grapt_types::EgressAuthority {
        // Explicit all-protocol/all-host/all-port authority differs from the
        // empty destination set used by network-off. It is never inferred.
        let destinations = if self.network {
            grapt_types::EgressDestination::new("*", "*", 0)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        grapt_types::EgressAuthority::new(destinations)
    }

    /// This is the intended authority, never a claim that a process ran.
    pub(super) fn intended(&self) -> RealizedEnforcement {
        RealizedEnforcement::PlatformSandbox {
            backend: backend().into(),
        }
    }
}

pub(super) fn degraded(reason: impl Into<String>) -> RealizedEnforcement {
    let mut reason = reason.into();
    while reason.len() > 2048 {
        reason.pop();
    }
    RealizedEnforcement::Degraded {
        backend: backend().into(),
        reason,
    }
}

pub(super) fn value(enforcement: &RealizedEnforcement) -> serde_json::Value {
    match enforcement {
        RealizedEnforcement::HarnessOnly => serde_json::json!({"kind":"harness_only"}),
        RealizedEnforcement::PlatformSandbox { backend } => {
            serde_json::json!({"kind":"platform_sandbox","backend":backend})
        }
        RealizedEnforcement::Degraded { backend, reason } => {
            serde_json::json!({"kind":"degraded","backend":backend,"reason":reason})
        }
    }
}

/// Refusals retain structured enforcement even when no process handle exists.
/// The existing failure artifact is their durable record.
pub(super) fn refusal(enforcement: &RealizedEnforcement, detail: &str) -> String {
    failure(enforcement, detail, Some(false))
}

pub(super) fn failure(
    enforcement: &RealizedEnforcement,
    detail: &str,
    ran: Option<bool>,
) -> String {
    failure_value(enforcement, detail, ran).to_string()
}

fn failure_value(
    enforcement: &RealizedEnforcement,
    detail: &str,
    ran: Option<bool>,
) -> serde_json::Value {
    serde_json::json!({"enforcement":value(enforcement),"ran":ran,"error":detail})
}

/// A sandbox start that did not run the command, rendered as the structured
/// receipt the shell tool records. A failure observed here keeps its cause.
#[derive(Debug)]
pub(in crate::tools) struct StartFailure {
    receipt: serde_json::Value,
    cause: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl StartFailure {
    /// The helper's own degraded receipt, relayed unchanged.
    #[cfg(any(target_os = "linux", windows))]
    fn reported(receipt: serde_json::Value) -> Self {
        Self {
            receipt,
            cause: None,
        }
    }

    /// A degraded start observed by this process.
    #[cfg(any(target_os = "linux", windows))]
    fn observed(cause: impl std::error::Error + Send + Sync + 'static) -> Self {
        let detail = cause.to_string();
        Self {
            receipt: failure_value(&degraded(detail.as_str()), &detail, None),
            cause: Some(Box::new(cause)),
        }
    }
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.receipt.fmt(formatter)
    }
}

impl std::error::Error for StartFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}
/// Internal interpolation consumes command bytes; the durable artifact keeps
/// their execution receipt. Other tools never use this envelope unwrapping.
pub(crate) fn command_text(text: &str) -> Result<String, CommandTextError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(CommandTextError::Malformed)?;
    if value.get("enforcement").is_none()
        || value.get("ran").and_then(serde_json::Value::as_bool) != Some(true)
    {
        return Err(CommandTextError::NotRunning);
    }
    value
        .get("output")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or(CommandTextError::NoOutput)
}

/// Why a shell receipt yields no command output to interpolate.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandTextError {
    #[error("shell receipt is malformed")]
    Malformed(#[source] serde_json::Error),
    #[error("shell receipt does not record a running command")]
    NotRunning,
    #[error("shell receipt has no command output")]
    NoOutput,
}

pub(crate) fn receipt(raw: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let enforcement = value.get("enforcement")?;
    match enforcement.get("kind")?.as_str()? {
        "harness_only" => {}
        "platform_sandbox" | "degraded"
            if matches!(
                enforcement.get("backend")?.as_str()?,
                "mxc" | "bwrap" | "seatbelt"
            ) => {}
        _ => return None,
    }
    value.get("ran")?;
    Some(value)
}

#[cfg(test)]
mod tests;
