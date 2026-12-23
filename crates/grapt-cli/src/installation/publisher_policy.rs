//! Out-of-band Authenticode trust policy for package verification.
//!
//! Trust boundary: `release-manifest.json` ships inside the untrusted package
//! directory alongside the binaries, so `manifest.publisher` is self-declared
//! and NEVER a trust root on its own:
//! - `expected_publisher`: anchored outside the candidate package (compile-time
//!   `GRAPT_WINDOWS_PUBLISHER`, explicit CLI `--publisher <subject>`, or the
//!   verified currently installed build's publisher on upgrade/revert).
//! - `allow_unsigned`: explicit opt-in for local/dev unsigned Windows packages
//!   (`publisher: null`, `signing[*].signed == false`) when no expected
//!   publisher applies. Ignored whenever `expected_publisher` is `Some`.
//! - `allow_installed_publisher`: used ONLY when re-reading versions already
//!   installed inside the ACL-protected prefix so live Authenticode checks
//!   still run and upgrades can anchor to that verified publisher.

#[cfg(any(windows, test))]
use crate::installation::{error::PackageError, InstallationError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PublisherPolicy {
    pub(super) expected_publisher: Option<String>,
    pub(super) allow_unsigned: bool,
    pub(super) allow_installed_publisher: bool,
}

impl PublisherPolicy {
    #[cfg(windows)]
    pub(super) fn compile_time_pinned() -> Option<String> {
        option_env!("GRAPT_WINDOWS_PUBLISHER")
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 2048)
            .map(str::to_owned)
    }

    #[cfg(any(windows, test))]
    pub(super) fn pinned(publisher: impl Into<String>) -> Self {
        Self {
            expected_publisher: Some(publisher.into()),
            allow_unsigned: false,
            allow_installed_publisher: false,
        }
    }

    #[cfg(any(windows, test))]
    pub(super) fn allow_unsigned() -> Self {
        Self {
            expected_publisher: None,
            allow_unsigned: true,
            allow_installed_publisher: false,
        }
    }

    #[cfg(any(windows, test))]
    pub(super) fn require_signed() -> Self {
        Self {
            expected_publisher: None,
            allow_unsigned: false,
            allow_installed_publisher: false,
        }
    }

    /// Fail-closed default for verifying an incoming package: on Windows,
    /// refuses unsigned and self-declared signed packages unless a compile-time
    /// publisher is pinned; on Linux, ELF binaries have no Authenticode scheme and
    /// `release_signature` admits the package as a whole before it is staged.
    #[cfg(any(not(windows), test))]
    pub(super) fn default_for_platform() -> Self {
        #[cfg(windows)]
        {
            Self {
                expected_publisher: Self::compile_time_pinned(),
                allow_unsigned: false,
                allow_installed_publisher: false,
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                expected_publisher: None,
                allow_unsigned: true,
                allow_installed_publisher: false,
            }
        }
    }

    /// Policy for inspecting versions already installed inside the
    /// ACL-protected prefix (`verified_current`, `prune`, activation).
    pub(super) fn for_installed_version() -> Self {
        #[cfg(windows)]
        {
            if let Some(pinned) = Self::compile_time_pinned() {
                return Self::pinned(pinned);
            }
            Self {
                expected_publisher: None,
                allow_unsigned: true,
                allow_installed_publisher: true,
            }
        }
        #[cfg(not(windows))]
        {
            Self::default_for_platform()
        }
    }
}

/// Resolve the effective verification policy for a Windows `update`/`revert`
/// from out-of-band trust anchors only (compile-time pin, verified installed
/// build's publisher, and explicit CLI `--publisher` / `--allow-unsigned`).
#[cfg(any(windows, test))]
pub(super) fn resolve_target_policy(
    compiled_publisher: Option<&str>,
    installed_publisher: Option<&str>,
    cli_publisher: Option<&str>,
    cli_allow_unsigned: bool,
    is_revert: bool,
) -> Result<PublisherPolicy, InstallationError> {
    if let Some(publisher) = cli_publisher {
        if publisher.trim().is_empty() || publisher.len() > 2048 {
            return Err(PackageError::Package("publisher or signing claim is malformed").into());
        }
    }
    let mut expected = compiled_publisher;
    if let Some(installed) = installed_publisher {
        if expected.is_some_and(|compiled| compiled != installed) {
            return Err(PackageError::DeclaredPublisherDiffersExpected.into());
        }
        expected = Some(installed);
    }
    if let Some(cli) = cli_publisher {
        if expected.is_some_and(|anchor| anchor != cli) {
            return Err(PackageError::DeclaredPublisherDiffersExpected.into());
        }
        expected = Some(cli);
    }
    if let Some(expected) = expected {
        if cli_allow_unsigned {
            return Err(PackageError::UnsignedPackageRefused.into());
        }
        return Ok(PublisherPolicy::pinned(expected));
    }
    if cli_allow_unsigned || is_revert {
        return Ok(PublisherPolicy::allow_unsigned());
    }
    Ok(PublisherPolicy::require_signed())
}
