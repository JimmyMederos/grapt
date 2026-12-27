//! SC-SEC-01: a repository profile needs a separate, content-bound user decision.
//! Canonical-path trust lookup, extended with a
//! configuration fingerprint. Profile selection never grants process consent.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/.
//! Modified by Grapt.
mod error;
use error::ProfileTrustError;

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(test)]
use grapt_login::profile_files::CONFIGURATION;
use grapt_login::profile_files::{
    configuration_names, is_linked as linked, profile_spelling, read_bounded_unlinked,
    ReadBoundedError, VerifyOrder,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::command::terminal::{ProfileSource, ProfileTrustDecision, TerminalCommand};

/// The document names a profile is fingerprinted under: the legacy names only
/// when neither current configuration file is present and a legacy one is.
fn configuration(profile: &Path) -> Result<&'static [&'static str], ProfileTrustError> {
    let choice =
        profile_spelling(profile).map_err(ProfileTrustError::ProfileConfigurationUnreadable)?;
    Ok(configuration_names(choice.spelling))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSnapshot {
    canonical: PathBuf,
    fingerprint: [u8; 32],
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, ProfileTrustError> {
    read_input(
        path,
        path.file_name() == Some(std::ffi::OsStr::new("connections.json")),
    )
}

fn read_input(path: &Path, private: bool) -> Result<Option<Vec<u8>>, ProfileTrustError> {
    read_bounded_unlinked(path, VerifyOrder::AfterIdentity, |path, file| {
        if !private {
            return Ok(());
        }
        if path.file_name() == Some(std::ffi::OsStr::new("connections.json")) {
            grapt_login::profile_security::verify_owner_only_file(path, file)
        } else {
            grapt_login::profile_security::verify_private_file(path, file)
        }
    })
    .map_err(|error| match error {
        ReadBoundedError::Inspect(error) => ProfileTrustError::InspectTrustInput(error),
        ReadBoundedError::NotBoundedRegular => {
            ProfileTrustError::ProfileTrustRequiresBoundedRegular
        }
        ReadBoundedError::Io(error) => ProfileTrustError::Io(error),
        ReadBoundedError::Open(error) => ProfileTrustError::OpenTrustInput(error),
        ReadBoundedError::TypeChanged => ProfileTrustError::TrustInputTypeChanged,
        ReadBoundedError::IdentityChanged => ProfileTrustError::TrustInputIdentityChanged,
        ReadBoundedError::AuthorityInvalid(error) => {
            ProfileTrustError::ProfileTrustRecordAuthorityInvalid(error)
        }
        ReadBoundedError::Read(error) => ProfileTrustError::ReadTrustInput(error),
        ReadBoundedError::TooLarge => ProfileTrustError::TrustInputTooLarge,
    })
}

impl ProfileSnapshot {
    fn location(profile: &Path) -> Result<PathBuf, ProfileTrustError> {
        std::fs::canonicalize(profile).map_err(ProfileTrustError::ResolveProfileTrustPath)
    }

    fn capture(profile: &Path) -> Result<Self, ProfileTrustError> {
        let metadata = std::fs::symlink_metadata(profile)
            .map_err(ProfileTrustError::InspectProfileDirectory)?;
        if !metadata.is_dir() || linked(&metadata) {
            return Err(ProfileTrustError::InvalidProfileDirectory);
        }
        let canonical = Self::location(profile)?;
        let mut hash = Sha256::new();
        hash.update(b"secode.repository-profile-trust.v1\0");
        for name in configuration(&canonical)? {
            hash.update(name.as_bytes());
            match read(&canonical.join(name))? {
                Some(bytes) => {
                    hash.update([1]);
                    hash.update((bytes.len() as u64).to_le_bytes());
                    hash.update(bytes);
                }
                None => hash.update([0]),
            }
        }
        Ok(Self {
            canonical,
            fingerprint: hash.finalize().into(),
        })
    }

    fn record(&self, root: &Path) -> Result<PathBuf, ProfileTrustError> {
        Self::record_path(&self.canonical, root)
    }

    fn record_path(canonical: &Path, root: &Path) -> Result<PathBuf, ProfileTrustError> {
        let path = canonical
            .to_str()
            .ok_or(ProfileTrustError::NonUtf8TrustPath)?;
        Ok(root.join(format!("{:x}.json", Sha256::digest(path.as_bytes()))))
    }

    fn trusted(&self, root: &Path) -> Result<bool, ProfileTrustError> {
        let Some(bytes) = read_input(&self.record(root)?, true)? else {
            return Ok(false);
        };
        let previous: Self =
            serde_json::from_slice(&bytes).map_err(ProfileTrustError::MalformedTrustRecord)?;
        Ok(previous == *self)
    }

    fn remember(&self, root: &Path) -> Result<(), ProfileTrustError> {
        std::fs::create_dir_all(root).map_err(ProfileTrustError::Io)?;
        let metadata = std::fs::symlink_metadata(root).map_err(ProfileTrustError::Io)?;
        if !metadata.is_dir() || linked(&metadata) {
            return Err(ProfileTrustError::InvalidTrustDirectory);
        }
        grapt_login::profile_security::protect_directory(root)
            .map_err(ProfileTrustError::ProfileTrustStorageProtection)?;
        let target = self.record(root)?;
        let temporary = target.with_extension(format!("{}.new", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary).map_err(ProfileTrustError::Io)?;
        let result = (|| {
            grapt_login::profile_security::protect_new_private_file(&temporary, &file)
                .map_err(ProfileTrustError::NewTrustRecordProtection)?;
            let bytes = serde_json::to_vec(self).map_err(ProfileTrustError::EncodeTrustRecord)?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(ProfileTrustError::Io)?;
            drop(file);
            if Self::capture(&self.canonical)? != *self {
                return Err(ProfileTrustError::ConfigurationChangedDuringApproval);
            }
            std::fs::rename(&temporary, &target).map_err(ProfileTrustError::Io)?;
            crate::installation::sync_directory(root).map_err(ProfileTrustError::Publish)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}

fn storage(command: &TerminalCommand, repository: &Path) -> Result<PathBuf, ProfileTrustError> {
    let root = command
        .user_profile
        .as_deref()
        .and_then(Path::parent)
        .ok_or(ProfileTrustError::RepositoryProfileTrustNeedsUser)?;
    // Existing parents are resolved before appending missing components. Trust
    // must never be read from a repository-supplied registry or an alias of it.
    let mut ancestor = root;
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tail.push(
                    ancestor
                        .file_name()
                        .ok_or(ProfileTrustError::InvalidTrustStoragePath)?,
                );
                ancestor = ancestor
                    .parent()
                    .ok_or(ProfileTrustError::InvalidTrustStoragePath)?;
                if tail.len() > 64 {
                    return Err(ProfileTrustError::TrustStorageAncestorLimit);
                }
            }
            Err(error) => return Err(ProfileTrustError::TrustStorageUnreadable(error)),
        }
    }
    let mut resolved = std::fs::canonicalize(ancestor).map_err(ProfileTrustError::Io)?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    if resolved.starts_with(repository) {
        return Err(ProfileTrustError::TrustStorageInsideRepository);
    }
    let root = resolved.join("profile-trust");
    match std::fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.is_dir() && !linked(&metadata) => {
            grapt_login::profile_security::verify_directory(&root)
                .map_err(ProfileTrustError::UntrustedStoragePermissions)?;
        }
        Ok(_) => return Err(ProfileTrustError::InvalidTrustDirectory),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ProfileTrustError::TrustStorageUnreadable(error)),
    }
    Ok(root)
}

fn revoke_record(
    root: &Path,
    record: &Path,
    publish: impl FnOnce(&Path) -> Result<(), crate::installation::InstallationError>,
) -> Result<(), ProfileTrustError> {
    match std::fs::remove_file(record) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ProfileTrustError::RevokeTrustRecord(error)),
    }
    match std::fs::symlink_metadata(root) {
        Ok(_) => publish(root).map_err(ProfileTrustError::Publish),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ProfileTrustError::PublishTrustRecord(error)),
    }
}

#[derive(Debug)]
pub(super) enum Authorization {
    Revoked,
    Launch(Option<String>),
}

impl ProfileSnapshot {
    fn launch(&self) -> Result<Authorization, ProfileTrustError> {
        serde_json::to_string(self)
            .map(|encoded| Authorization::Launch(Some(encoded)))
            .map_err(ProfileTrustError::EncodeApproval)
    }
}

pub(super) fn authorize(
    command: &TerminalCommand,
    repository: &Path,
) -> Result<Authorization, ProfileTrustError> {
    authorize_inner(command, repository, super::first_run::interactive())
}

fn authorize_inner(
    command: &TerminalCommand,
    repository: &Path,
    interactive: bool,
) -> Result<Authorization, ProfileTrustError> {
    let decision = command.profile_trust;
    if decision == ProfileTrustDecision::Check
        && command.profile_source != ProfileSource::RepositoryDefault
    {
        return Ok(Authorization::Launch(None));
    }
    let root = storage(command, repository)?;
    if decision == ProfileTrustDecision::Revoke {
        // Revocation removes the decision for a location, not for its current
        // contents. A malformed or newly linked configuration must not prevent
        // the user from withdrawing an earlier grant.
        let canonical = ProfileSnapshot::location(&command.profile)?;
        let record = ProfileSnapshot::record_path(&canonical, &root)?;
        revoke_record(&root, &record, crate::installation::sync_directory)?;
        return Ok(Authorization::Revoked);
    }
    let snapshot = ProfileSnapshot::capture(&command.profile)?;
    if decision == ProfileTrustDecision::Remember {
        snapshot.remember(&root)?;
        return snapshot.launch();
    }
    if snapshot.trusted(&root)? {
        return snapshot.launch();
    }
    if !interactive {
        return Err(ProfileTrustError::TrustRequired);
    }
    let mut out = std::io::stderr().lock();
    writeln!(out, "Repository profile {} can select providers and executable configuration. Trust this exact configuration? [y/N]", snapshot.canonical.display()).map_err(ProfileTrustError::Io)?;
    out.flush().map_err(ProfileTrustError::Io)?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .take(16)
        .read_line(&mut answer)
        .map_err(ProfileTrustError::Io)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        return Err(ProfileTrustError::ApprovalDeclined);
    }
    snapshot.remember(&root)?;
    snapshot.launch()
}

#[cfg(test)]
#[path = "profile_trust_tests.rs"]
mod tests;
