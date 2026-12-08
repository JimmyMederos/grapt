//! SC-SEC-01: a repository profile needs a separate, content-bound user decision.
//! Canonical-path trust lookup, extended with a
//! configuration fingerprint. Profile selection never grants process consent.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/.
//! Modified by Grapt.
mod error;
use error::ProfileTrustError;

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use grapt_types::profile_names::{choose, Spelling};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::command::terminal::{ProfileSource, ProfileTrustDecision, TerminalCommand};

const DOCUMENT_BYTES: u64 = 256 * 1024;
const CONFIGURATION: &[&str] = &[
    "grapt.json",
    "grapt.jsonc",
    "service.conf",
    "connections.json",
];
/// A profile from before the product rename keeps its trust fingerprint: the
/// same framing over its own document names, absent names included.
const LEGACY_CONFIGURATION: &[&str] = &[
    "secode.json",  // grapt-rename: keep
    "secode.jsonc", // grapt-rename: keep
    "service.conf",
    "connections.json",
];

/// The document names a profile is fingerprinted under: the legacy names only
/// when neither current configuration file is present and a legacy one is.
fn configuration(profile: &Path) -> Result<&'static [&'static str], ProfileTrustError> {
    let present = |spelling: Spelling| -> Result<bool, ProfileTrustError> {
        for name in [spelling.config_json(), spelling.config_jsonc()] {
            match std::fs::symlink_metadata(profile.join(name)) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(ProfileTrustError::ProfileConfigurationUnreadable(error)),
            }
        }
        Ok(false)
    };
    Ok(
        match choose(present(Spelling::Current)?, present(Spelling::Legacy)?).spelling {
            Spelling::Current => CONFIGURATION,
            Spelling::Legacy => LEGACY_CONFIGURATION,
        },
    )
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSnapshot {
    canonical: PathBuf,
    fingerprint: [u8; 32],
}

fn linked(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, ProfileTrustError> {
    read_input(
        path,
        path.file_name() == Some(std::ffi::OsStr::new("connections.json")),
    )
}

fn read_input(path: &Path, private: bool) -> Result<Option<Vec<u8>>, ProfileTrustError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ProfileTrustError::InspectTrustInput(error)),
    };
    if !metadata.is_file() || linked(&metadata) || metadata.len() > DOCUMENT_BYTES {
        return Err(ProfileTrustError::ProfileTrustRequiresBoundedRegular);
    }
    #[cfg(windows)]
    let before_identity = same_file::Handle::from_path(path).map_err(ProfileTrustError::Failure)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NONBLOCK | libc::O_NOFOLLOW,
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000).share_mode(1);
    }
    let file = options
        .open(path)
        .map_err(ProfileTrustError::OpenTrustInput)?;
    let opened = file.metadata().map_err(ProfileTrustError::Failure)?;
    if !opened.is_file() || linked(&opened) {
        return Err(ProfileTrustError::TrustInputTypeChanged);
    }
    #[cfg(windows)]
    if before_identity
        != same_file::Handle::from_file(file.try_clone().map_err(ProfileTrustError::Failure)?)
            .map_err(ProfileTrustError::Failure)?
    {
        return Err(ProfileTrustError::TrustInputIdentityChanged);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
            return Err(ProfileTrustError::TrustInputIdentityChanged);
        }
    }
    if private {
        let verified = if path.file_name() == Some(std::ffi::OsStr::new("connections.json")) {
            grapt_login::profile_security::verify_owner_only_file(path, &file)
        } else {
            grapt_login::profile_security::verify_private_file(path, &file)
        };
        verified.map_err(ProfileTrustError::ProfileTrustRecordAuthorityInvalid)?;
    }
    let mut bytes = Vec::new();
    file.take(DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ProfileTrustError::ReadTrustInput)?;
    if bytes.len() as u64 > DOCUMENT_BYTES {
        return Err(ProfileTrustError::TrustInputTooLarge);
    }
    Ok(Some(bytes))
}

impl ProfileSnapshot {
    fn location(profile: &Path) -> Result<PathBuf, ProfileTrustError> {
        std::fs::canonicalize(profile).map_err(ProfileTrustError::ProfileTrustPathResolved)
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
            .ok_or(ProfileTrustError::ProfileTrustRequiresUtfPath)?;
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
        std::fs::create_dir_all(root).map_err(ProfileTrustError::Failure)?;
        let metadata = std::fs::symlink_metadata(root).map_err(ProfileTrustError::Failure)?;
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
        let mut file = options
            .open(&temporary)
            .map_err(ProfileTrustError::Failure)?;
        let result = (|| {
            grapt_login::profile_security::protect_new_private_file(&temporary, &file)
                .map_err(ProfileTrustError::NewTrustRecordProtection)?;
            let bytes = serde_json::to_vec(self).map_err(ProfileTrustError::FailureSource)?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(ProfileTrustError::Failure)?;
            drop(file);
            if Self::capture(&self.canonical)? != *self {
                return Err(ProfileTrustError::ConfigurationChangedDuringApproval);
            }
            std::fs::rename(&temporary, &target).map_err(ProfileTrustError::Failure)?;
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
    let mut resolved = std::fs::canonicalize(ancestor).map_err(ProfileTrustError::Failure)?;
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
    writeln!(out, "Repository profile {} can select providers and executable configuration. Trust this exact configuration? [y/N]", snapshot.canonical.display()).map_err(ProfileTrustError::Failure)?;
    out.flush().map_err(ProfileTrustError::Failure)?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .take(16)
        .read_line(&mut answer)
        .map_err(ProfileTrustError::Failure)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        return Err(ProfileTrustError::ApprovalDeclined);
    }
    snapshot.remember(&root)?;
    snapshot.launch()
}

#[cfg(test)]
#[path = "profile_trust_tests.rs"]
mod tests;
