//! Copyright 2025 OpenAI. Modified by Grapt: private bounded snapshots,
//! destination binding and the existing protected atomic-file writer.
use super::*;
use crate::profile_security::{self, LockFailure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

const SCHEMA: &str = "secode.credential-vault.v1";
const BYTE_CAP: usize = 32 * 1024;
const PREFIX: &[u8] = b"secode.credential-vault.v1\n";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    connection: String,
    binding: DestinationBinding,
    updated_ms: i64,
    material: material::Material,
}

struct RotationStage {
    path: PathBuf,
    document: Document,
    backend: BackendKind,
}

enum RotationState {
    Absent,
    Recoverable(RotationStage),
    StaleReady {
        path: PathBuf,
        committed: (Document, BackendKind),
    },
}

// Explicit release also frees a lock whose descriptor was briefly inherited
// by an unrelated concurrent process spawn before its close-on-exec boundary.
struct MutationLock(File);
impl Drop for MutationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub struct SealedFileVault {
    root: PathBuf,
    identity: same_file::Handle,
}
/// Own the replacement slot before sending a single-use OAuth refresh token.
pub(crate) struct OAuthRefreshWrite {
    vault: SealedFileVault,
    key: VaultKey,
    binding: DestinationBinding,
    _lock: MutationLock,
}

impl OAuthRefreshWrite {
    pub(crate) fn finish(self, tokens: Tokens, updated: Timestamp) -> Result<(), VaultError> {
        let secret = VaultSecret::oauth(tokens)?;
        let stored = self
            .vault
            .seal_entry(&self.key, &[], &self.binding, secret, updated)?;
        self.vault.commit_oauth_rotation(&self.key, &stored)
    }
}

impl std::fmt::Debug for SealedFileVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SealedFileVault(<private-profile>)")
    }
}

pub(super) fn unavailable(operation: StorageOperation) -> impl FnOnce(io::Error) -> VaultError {
    move |error| {
        if let Some(bus) = profile_security::bus_refusal(&error) {
            VaultError::KeystoreBus(bus)
        } else if profile_security::failure_code(&error) == "io" {
            VaultError::Unavailable(StorageFailure::capture(operation, &error))
        } else {
            VaultError::Protection(format!(
                "{operation:?}: {}",
                profile_security::failure_diagnostic(&error)
            ))
        }
    }
}

impl SealedFileVault {
    pub fn open(root: &Path) -> Result<Self, VaultError> {
        profile_security::verify_directory(root)
            .map_err(unavailable(StorageOperation::VerifyDirectory))?;
        let root =
            std::fs::canonicalize(root).map_err(unavailable(StorageOperation::CanonicalizeRoot))?;
        let identity = same_file::Handle::from_path(&root)
            .map_err(unavailable(StorageOperation::RootIdentity))?;
        Ok(Self { root, identity })
    }

    pub(crate) fn read_credential(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<VaultSecret>, VaultError> {
        let Some((document, _)) = self.read_stored(key, binding)? else {
            return Ok(None);
        };
        if &document.binding != binding {
            return Err(VaultError::BindingMismatch);
        }
        Ok(Some(VaultSecret(Secret::new(document.material))))
    }

    fn check_root(&self) -> Result<(), VaultError> {
        profile_security::verify_directory(&self.root)
            .map_err(unavailable(StorageOperation::VerifyDirectory))?;
        if same_file::Handle::from_path(&self.root)
            .map_err(unavailable(StorageOperation::RootIdentity))?
            != self.identity
        {
            return Err(VaultError::BindingMismatch);
        }
        Ok(())
    }

    /// The entry and how its file is protected.
    fn read_stored(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<(Document, BackendKind)>, VaultError> {
        self.check_root()?;
        if self.rotation_candidate(key)?.is_some() {
            let _lock = self.lock()?;
            let _rotation = self.lock_rotation(key)?;
            match self.read_oauth_stage(key, Some(binding))? {
                RotationState::Absent => {}
                RotationState::Recoverable(stage) => {
                    // A valid rotation survives a blocked publication.
                    return Ok(Some((stage.document, stage.backend)));
                }
                RotationState::StaleReady { committed, .. } => return Ok(Some(committed)),
            }
        }
        self.read_file(key, &self.root.join(&key.file))
    }

    fn read_file(
        &self,
        key: &VaultKey,
        path: &Path,
    ) -> Result<Option<(Document, BackendKind)>, VaultError> {
        self.check_root()?;
        let stored = match profile_security::read_owner_only_file(
            path,
            profile_security::stored_bound(BYTE_CAP),
        ) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable(StorageOperation::ReadEntry)(error)),
        };
        #[cfg(windows)]
        if !profile_security::is_protected(&stored) {
            return Err(VaultError::LegacyImportRequired);
        }
        let plaintext =
            Zeroizing::new(profile_security::open(&stored, BYTE_CAP).map_err(|error| {
                if profile_security::is_key_missing(&error) {
                    VaultError::KeyMissing
                } else if profile_security::is_keystore_unavailable(&error) {
                    VaultError::KeystoreUnavailable
                } else {
                    unavailable(StorageOperation::OpenEnvelope)(error)
                }
            })?);
        self.check_root()?;
        let bytes = plaintext
            .strip_prefix(PREFIX)
            .ok_or(VaultError::LegacyImportRequired)?;
        let document: Document = serde_json::from_slice(bytes).map_err(|_| VaultError::Corrupt)?;
        if document.schema != SCHEMA
            || !document.binding.valid()
            || !document.material.valid()
            || document.binding.has_refresh() != document.material.oauth()
        {
            return Err(VaultError::Corrupt);
        }
        if document.connection != key.connection.as_str() {
            return Err(VaultError::BindingMismatch);
        }
        let backend = if profile_security::is_keystore_sealed(&stored) {
            BackendKind::SystemKeystoreEncryption
        } else if profile_security::is_protected(&stored) {
            BackendKind::WindowsCurrentUserEncryption
        } else {
            BackendKind::OwnerOnlyLegacyPlaintext
        };
        Ok(Some((document, backend)))
    }

    fn lock(&self) -> Result<MutationLock, VaultError> {
        self.lock_file(&self.root.join("credential-vault.lock"))
    }

    fn rotation_lock_path(&self, key: &VaultKey) -> PathBuf {
        self.root.join(format!(".{}.rotation.lock", key.file))
    }

    fn lock_rotation(&self, key: &VaultKey) -> Result<Option<MutationLock>, VaultError> {
        key.file
            .ends_with(".oauth.json")
            .then(|| self.lock_file(&self.rotation_lock_path(key)))
            .transpose()
    }

    fn lock_file(&self, path: &Path) -> Result<MutationLock, VaultError> {
        self.check_root()?;
        let file = profile_security::open_private_lock(path).map_err(|failure| match failure {
            LockFailure::Create(error) => unavailable(StorageOperation::CreateLock)(error),
            LockFailure::Protect(error) => unavailable(StorageOperation::ProtectLock)(error),
            LockFailure::Open(error) => unavailable(StorageOperation::OpenLock)(error),
            LockFailure::Verify(error) => unavailable(StorageOperation::VerifyLock)(error),
            LockFailure::Metadata(error) => unavailable(StorageOperation::LockMetadata)(error),
            LockFailure::NotEmpty => VaultError::Corrupt,
        })?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => VaultError::Busy,
            std::fs::TryLockError::Error(error) => {
                unavailable(StorageOperation::AcquireLock)(error)
            }
        })?;
        self.check_root()?;
        Ok(MutationLock(file))
    }

    pub(crate) fn prepare_oauth_refresh(
        self,
        key: VaultKey,
        binding: DestinationBinding,
    ) -> Result<(OAuthRefreshWrite, VaultSecret), VaultError> {
        if !binding.valid() || !binding.has_refresh() {
            return Err(VaultError::InvalidInput);
        }
        let _namespace = self.lock()?;
        let rotation = self.lock_rotation(&key)?.ok_or(VaultError::InvalidInput)?;
        let stale_stage = self.recover_oauth_stage(&key, Some(&binding))?;
        let (current, _) = self
            .read_file(&key, &self.root.join(&key.file))?
            .ok_or(VaultError::InvalidInput)?;
        if current.binding != binding {
            return Err(VaultError::BindingMismatch);
        }
        if let Some(path) = stale_stage {
            self.discard_staged(&path)?;
            self.sync()?;
        }
        self.discard_staged(&self.write_stage(&key))?;
        let current = VaultSecret(Secret::new(current.material));
        Ok((
            OAuthRefreshWrite {
                vault: self,
                key,
                binding,
                _lock: rotation,
            },
            current,
        ))
    }

    fn oauth_stage(&self, key: &VaultKey) -> PathBuf {
        self.root.join(format!(".{}.rotated", key.file))
    }

    fn write_stage(&self, key: &VaultKey) -> PathBuf {
        self.root.join(format!(".{}.new", key.file))
    }

    fn rotation_candidate(&self, key: &VaultKey) -> Result<Option<(PathBuf, bool)>, VaultError> {
        if !key.file.ends_with(".oauth.json") {
            return Ok(None);
        }
        for (path, ready) in [
            (self.oauth_stage(key), true),
            (self.write_stage(key), false),
        ] {
            match std::fs::symlink_metadata(&path) {
                Ok(_) => return Ok(Some((path, ready))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(unavailable(StorageOperation::ReadStaging)(error)),
            }
        }
        Ok(None)
    }

    fn commit_oauth_rotation(&self, key: &VaultKey, stored: &[u8]) -> Result<(), VaultError> {
        let partial = self.write_stage(key);
        let ready = self.oauth_stage(key);
        self.check_root()?;
        profile_security::stage_private_file(&self.root, &partial, stored)
            .map_err(unavailable(StorageOperation::WriteEntry))?;
        self.sync()?;
        profile_security::rename_staged(&partial, &ready)
            .map_err(unavailable(StorageOperation::WriteEntry))?;
        self.sync()?;
        self.publish_oauth_stage(key, &ready)
    }

    fn read_oauth_stage(
        &self,
        key: &VaultKey,
        binding: Option<&DestinationBinding>,
    ) -> Result<RotationState, VaultError> {
        let Some((path, ready)) = self.rotation_candidate(key)? else {
            return Ok(RotationState::Absent);
        };
        let committed = match self.read_file(key, &self.root.join(&key.file)) {
            Ok(Some(committed)) => committed,
            // Only a committed, readable predecessor can authorize a .new
            // recovery. Normal read/replace/remove rules still govern it.
            Ok(None) | Err(VaultError::KeyMissing) if !ready => return Ok(RotationState::Absent),
            Ok(None) => return Err(VaultError::Corrupt),
            Err(error) => return Err(error),
        };
        let prior = &committed.0;
        let material::Material::OAuth {
            account: prior_account,
            ..
        } = &prior.material
        else {
            return Err(VaultError::BindingMismatch);
        };
        let (document, backend) = match self.read_file(key, &path) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Ok(RotationState::Absent),
            // A crash during a write can leave a partial .new file. The same
            // legacy slot can also contain a complete, authenticated rotation.
            Err(error) if !ready && incomplete_stage(&error) => return Ok(RotationState::Absent),
            // An already-published replacement can outlive stale-stage cleanup.
            Err(error) if ready && unrecoverable_stage(&error) => {
                return Ok(RotationState::StaleReady { path, committed });
            }
            Err(error) => return Err(error),
        };
        let material::Material::OAuth { account, .. } = &document.material else {
            return Err(VaultError::BindingMismatch);
        };
        if account != prior_account
            || prior.binding != document.binding
            || binding.is_some_and(|binding| binding != &document.binding)
        {
            return Err(VaultError::BindingMismatch);
        }
        Ok(RotationState::Recoverable(RotationStage {
            path,
            document,
            backend,
        }))
    }

    fn recover_oauth_stage(
        &self,
        key: &VaultKey,
        binding: Option<&DestinationBinding>,
    ) -> Result<Option<PathBuf>, VaultError> {
        let stage = match self.read_oauth_stage(key, binding)? {
            RotationState::Absent => return Ok(None),
            RotationState::StaleReady { path, .. } => return Ok(Some(path)),
            RotationState::Recoverable(stage) => stage,
        };
        profile_security::sync_owner_only_file(
            &stage.path,
            profile_security::stored_bound(BYTE_CAP),
        )
        .map_err(unavailable(StorageOperation::SyncStaging))?;
        self.publish_oauth_stage(key, &stage.path)?;
        Ok(None)
    }

    fn recover_before_removal(&self, key: &VaultKey) -> Result<(), VaultError> {
        match self.recover_oauth_stage(key, None) {
            Ok(Some(path)) => self.discard_staged(&path),
            Ok(None) => Ok(()),
            Err(error)
                if unrecoverable_stage(&error)
                    || matches!(
                        error,
                        VaultError::KeystoreUnavailable | VaultError::KeystoreBus(_)
                    ) =>
            {
                self.discard_staged(&self.oauth_stage(key))
            }
            Err(error) => Err(error),
        }
    }

    fn publish_oauth_stage(&self, key: &VaultKey, stage: &Path) -> Result<(), VaultError> {
        self.check_root()?;
        profile_security::rename_staged(stage, &self.root.join(&key.file))
            .map_err(unavailable(StorageOperation::WriteEntry))?;
        self.sync()
    }

    fn discard_staged(&self, path: &Path) -> Result<(), VaultError> {
        match profile_security::read_owner_only_file(path, profile_security::stored_bound(BYTE_CAP))
        {
            Ok(bytes) => {
                let _bytes = Zeroizing::new(bytes);
                std::fs::remove_file(path).map_err(unavailable(StorageOperation::RemoveStaging))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(unavailable(StorageOperation::ReadStaging)(error)),
        }
    }

    fn sync(&self) -> Result<(), VaultError> {
        #[cfg(unix)]
        File::open(&self.root)
            .and_then(|file| file.sync_all())
            .map_err(unavailable(StorageOperation::SyncDirectory))?;
        Ok(())
    }
}

fn incomplete_stage(error: &VaultError) -> bool {
    matches!(
        error,
        VaultError::Corrupt
            | VaultError::LegacyImportRequired
            | VaultError::Unavailable(StorageFailure {
                operation: StorageOperation::OpenEnvelope,
                kind: io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof,
                ..
            })
    )
}

fn unrecoverable_stage(error: &VaultError) -> bool {
    incomplete_stage(error) || matches!(error, VaultError::KeyMissing)
}

/// Whether an entry exists that may be replaced or removed: a readable one of
/// this connection, or one whose sealing key is gone. Anything else refuses.
/// Whether an entry exists that may be removed: one that may be replaced, or
/// one whose keystore cannot be reached, since removing it overwrites nothing.
fn removable(read: Result<Option<Document>, VaultError>) -> Result<bool, VaultError> {
    match read {
        Err(VaultError::KeystoreUnavailable) => Ok(true),
        read => replaceable(read),
    }
}

fn replaceable(read: Result<Option<Document>, VaultError>) -> Result<bool, VaultError> {
    match read {
        Ok(document) => Ok(document.is_some()),
        Err(VaultError::KeyMissing) => Ok(true),
        Err(error) => Err(error),
    }
}

impl SealedFileVault {
    /// Store `secret` as `key`, the next generation of the connection whose
    /// current files are `predecessors`. While no keystore is present, this
    /// refuses as keystore unavailable when any of those files is sealed, so a
    /// reconnect never succeeds a sealed credential with an unsealed one.
    pub fn put_succeeding(
        &mut self,
        key: &VaultKey,
        predecessors: &[VaultKey],
        binding: &DestinationBinding,
        secret: VaultSecret,
        updated: Timestamp,
    ) -> Result<(), VaultError> {
        self.store(key, predecessors, binding, secret, updated)
    }

    fn store(
        &mut self,
        key: &VaultKey,
        predecessors: &[VaultKey],
        binding: &DestinationBinding,
        secret: VaultSecret,
        updated: Timestamp,
    ) -> Result<(), VaultError> {
        if !binding.valid()
            || secret.0.expose().oauth() != binding.has_refresh()
            || predecessors
                .iter()
                .any(|predecessor| predecessor.connection != key.connection)
        {
            return Err(VaultError::InvalidInput);
        }
        let _lock = self.lock()?;
        let _rotation = self.lock_rotation(key)?;
        // Never replace an entry belonging to another connection or silently
        // erase corrupt/legacy storage while trying to reconnect. An entry
        // whose sealing key is gone can only be replaced, so replacing it is
        // the way back.
        replaceable(
            self.read_file(key, &self.root.join(&key.file))
                .map(|entry| entry.map(|(document, _)| document)),
        )?;
        let stored = self.seal_entry(key, predecessors, binding, secret, updated)?;
        self.replace_entry(key, &stored)
    }

    fn replace_entry(&self, key: &VaultKey, stored: &[u8]) -> Result<(), VaultError> {
        // Retain an unreadable ready stage until publication is durable.
        let stale_stage = match self.recover_oauth_stage(key, None) {
            Ok(stale_stage) => stale_stage,
            Err(error) if unrecoverable_stage(&error) => Some(self.oauth_stage(key)),
            Err(error) => return Err(error),
        };
        self.discard_staged(&self.write_stage(key))?;
        self.check_root()?;
        profile_security::replace_private_file(&self.root, &key.file, stored)
            .map_err(unavailable(StorageOperation::WriteEntry))?;
        self.sync()?;
        if let Some(path) = stale_stage {
            self.discard_staged(&path)?;
            self.sync()?;
        }
        Ok(())
    }

    fn seal_entry(
        &self,
        key: &VaultKey,
        predecessors: &[VaultKey],
        binding: &DestinationBinding,
        secret: VaultSecret,
        updated: Timestamp,
    ) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        let document = Document {
            schema: SCHEMA.into(),
            connection: key.connection.as_str().into(),
            binding: binding.clone(),
            updated_ms: updated.as_millis(),
            material: secret.0.into_inner(),
        };
        let encoded =
            Zeroizing::new(serde_json::to_vec(&document).map_err(|_| VaultError::InvalidInput)?);
        let mut plaintext = Zeroizing::new(Vec::with_capacity(PREFIX.len() + encoded.len()));
        plaintext.extend_from_slice(PREFIX);
        plaintext.extend_from_slice(&encoded);
        if plaintext.len() > BYTE_CAP {
            return Err(VaultError::InvalidInput);
        }
        let mut paths: Vec<PathBuf> = std::iter::once(key)
            .chain(predecessors)
            .map(|entry| self.root.join(&entry.file))
            .collect();
        if key.file.ends_with(".oauth.json") {
            // Superseding a protected rotation must also preserve its protection.
            paths.extend([self.oauth_stage(key), self.write_stage(key)]);
        }
        let targets: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        profile_security::seal_replacing(&plaintext, &targets)
            .map(Zeroizing::new)
            .map_err(|error| {
                if profile_security::is_keystore_unavailable(&error) {
                    VaultError::KeystoreUnavailable
                } else {
                    unavailable(StorageOperation::Seal)(error)
                }
            })
    }
}

impl CredentialVault for SealedFileVault {
    fn put(
        &mut self,
        key: &VaultKey,
        binding: &DestinationBinding,
        secret: VaultSecret,
        updated: Timestamp,
    ) -> Result<(), VaultError> {
        self.store(key, &[], binding, secret, updated)
    }

    fn get(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<VaultSecret>, VaultError> {
        self.read_credential(key, binding)
    }

    fn remove(&mut self, key: &VaultKey) -> Result<bool, VaultError> {
        let _lock = self.lock()?;
        let rotation = self.lock_rotation(key)?;
        // An entry whose sealing key is gone cannot be read; removing the file
        // this key names is how it is cleared.
        let present = removable(
            self.read_file(key, &self.root.join(&key.file))
                .map(|entry| entry.map(|(document, _)| document)),
        )?;
        self.recover_before_removal(key)?;
        self.discard_staged(&self.write_stage(key))?;
        if present {
            self.check_root()?;
            std::fs::remove_file(self.root.join(&key.file))
                .map_err(unavailable(StorageOperation::RemoveEntry))?;
        }
        if let Some(rotation) = rotation {
            // Every opener takes the namespace lock before opening the slot
            // lock. With no slot owner left, retirement can unlink it safely.
            drop(rotation);
            std::fs::remove_file(self.rotation_lock_path(key))
                .map_err(unavailable(StorageOperation::RemoveLock))?;
        }
        self.sync()?;
        Ok(present)
    }

    fn describe(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<CredentialDescription>, VaultError> {
        let Some((document, backend)) = self.read_stored(key, binding)? else {
            return Ok(None);
        };
        if &document.binding != binding {
            return Err(VaultError::BindingMismatch);
        }
        Ok(Some(CredentialDescription {
            backend,
            last4: document.material.last4(),
            updated: Timestamp::from_millis(document.updated_ms),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_oauth_refresh(secret: &VaultSecret, expected: &str) {
        assert!(matches!(
            secret.expose(),
            CredentialView::OAuth { refresh, .. } if refresh == expected
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_keystore_outage_during_replacement_preserves_the_synced_rotation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_replacement_preserves_stage_on_outage(
            "rotation-ready-outage",
            SealedFileVault::oauth_stage,
        )
    }

    #[cfg(not(windows))]
    #[test]
    fn a_keystore_outage_during_replacement_preserves_the_synced_pre_rename_rotation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_replacement_preserves_stage_on_outage(
            "rotation-pre-rename-outage",
            SealedFileVault::write_stage,
        )
    }

    #[cfg(not(windows))]
    fn assert_replacement_preserves_stage_on_outage(
        label: &str,
        stage_path: fn(&SealedFileVault, &VaultKey) -> PathBuf,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let profile = crate::vault::tests::Profile::new(label)?;
        let key = VaultKey::new(
            ProviderId::new("oauth-fixture").ok_or("connection")?,
            "account.oauth.json",
        )?;
        let binding = DestinationBinding::oauth(
            ApiDestination::parse("https://api.example.test")?,
            OAuthRefreshDestination::parse("https://auth.example.test")?,
        );
        let mut vault = SealedFileVault::open(&profile.0)?;
        let mut tokens = Tokens {
            access: "access-one".into(),
            refresh: "refresh-one".into(),
            account: "account".into(),
            expires_at: Timestamp::from_millis(100),
        };
        vault.put(
            &key,
            &binding,
            VaultSecret::oauth(tokens.clone())?,
            Timestamp::from_millis(1),
        )?;
        let canonical = profile.0.join(&key.file);
        let committed = std::fs::read(&canonical)?;
        tokens.refresh = "refresh-two".into();
        let rotated = vault.seal_entry(
            &key,
            &[],
            &binding,
            VaultSecret::oauth(tokens.clone())?,
            Timestamp::from_millis(2),
        )?;
        let stage = stage_path(&vault, &key);
        profile_security::stage_private_file(&profile.0, &stage, &rotated)?;
        vault.sync()?;
        tokens.refresh = "replacement-refresh".into();
        let replacement = vault.seal_entry(
            &key,
            &[],
            &binding,
            VaultSecret::oauth(tokens)?,
            Timestamp::from_millis(3),
        )?;
        {
            let _outage = profile_security::TestKeystoreUnavailable::now();
            assert!(
                matches!(
                    vault.replace_entry(&key, &replacement),
                    Err(VaultError::KeystoreUnavailable)
                ),
                "replacement must surface the keystore outage"
            );
            assert!(std::fs::read(&stage)?.as_slice() == rotated.as_slice());
            assert!(std::fs::read(&canonical)? == committed);
        }
        let recovered = vault.get(&key, &binding)?.ok_or("missing rotation")?;
        assert!(matches!(
            recovered.expose(),
            CredentialView::OAuth {
                refresh: "refresh-two",
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_committed_oauth_replacement_survives_interrupted_stage_cleanup(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let profile = crate::vault::tests::Profile::new("rotation-cleanup-interrupted")?;
        let key = VaultKey::new(
            ProviderId::new("oauth-fixture").ok_or("connection")?,
            "account.oauth.json",
        )?;
        let binding = DestinationBinding::oauth(
            ApiDestination::parse("https://api.example.test")?,
            OAuthRefreshDestination::parse("https://auth.example.test")?,
        );
        let mut vault = SealedFileVault::open(&profile.0)?;
        let mut tokens = Tokens {
            access: "access-one".into(),
            refresh: "refresh-one".into(),
            account: "account".into(),
            expires_at: Timestamp::from_millis(100),
        };
        vault.put(
            &key,
            &binding,
            VaultSecret::oauth(tokens.clone())?,
            Timestamp::from_millis(1),
        )?;
        let stage = vault.oauth_stage(&key);
        profile_security::stage_private_file(&profile.0, &stage, b"unreadable old rotation")?;
        vault.sync()?;

        tokens.refresh = "replacement-refresh".into();
        let replacement = vault.seal_entry(
            &key,
            &[],
            &binding,
            VaultSecret::oauth(tokens)?,
            Timestamp::from_millis(2),
        )?;
        // Publication completed before the process could remove the stale stage.
        profile_security::replace_private_file(&profile.0, &key.file, &replacement)?;
        vault.sync()?;
        drop(vault);

        let vault = SealedFileVault::open(&profile.0)?;
        let committed = vault.get(&key, &binding)?.ok_or("missing replacement")?;
        assert_oauth_refresh(&committed, "replacement-refresh");
        assert!(stage.is_file());
        let (writer, current) = vault.prepare_oauth_refresh(key, binding)?;
        assert_oauth_refresh(&current, "replacement-refresh");
        assert!(!stage.exists());
        drop(writer);
        Ok(())
    }

    #[test]
    fn a_failed_rotation_publish_is_recovered_by_a_reopened_vault(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let profile = crate::vault::tests::Profile::new("rotated-publish")?;
        let key = VaultKey::new(
            ProviderId::new("oauth-fixture").ok_or("connection")?,
            "account.oauth.json",
        )?;
        let binding = DestinationBinding::oauth(
            ApiDestination::parse("https://api.example.test")?,
            OAuthRefreshDestination::parse("https://auth.example.test")?,
        );
        let mut vault = SealedFileVault::open(&profile.0)?;
        let mut tokens = Tokens {
            access: "access-one".into(),
            refresh: "refresh-one".into(),
            account: "account".into(),
            expires_at: Timestamp::from_millis(100),
        };
        vault.put(
            &key,
            &binding,
            VaultSecret::oauth(tokens.clone())?,
            Timestamp::from_millis(1),
        )?;
        tokens.refresh = "refresh-two".into();
        let stored = vault.seal_entry(
            &key,
            &[],
            &binding,
            VaultSecret::oauth(tokens)?,
            Timestamp::from_millis(2),
        )?;
        let canonical = profile.0.join(&key.file);
        let backup = profile.0.join("committed-backup");
        std::fs::rename(&canonical, &backup)?;
        std::fs::create_dir(&canonical)?;
        assert!(vault.commit_oauth_rotation(&key, &stored).is_err());
        assert!(vault.oauth_stage(&key).is_file());
        drop(vault);
        std::fs::remove_dir(&canonical)?;
        std::fs::rename(&backup, &canonical)?;
        let vault = SealedFileVault::open(&profile.0)?;
        let material = vault
            .get(&key, &binding)?
            .ok_or("missing recovered credentials")?;
        assert!(matches!(
            material.expose(),
            CredentialView::OAuth {
                refresh: "refresh-two",
                ..
            }
        ));
        let (next_writer, current) = vault.prepare_oauth_refresh(key.clone(), binding.clone())?;
        assert!(matches!(
            current.expose(),
            CredentialView::OAuth {
                refresh: "refresh-two",
                ..
            }
        ));
        drop(next_writer);
        assert!(!profile.0.join(format!(".{}.rotated", key.file)).exists());
        Ok(())
    }

    #[test]
    fn a_truncated_oauth_stage_is_discarded_and_a_complete_legacy_stage_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let profile = crate::vault::tests::Profile::new("partial-rotation")?;
        let key = VaultKey::new(
            ProviderId::new("oauth-fixture").ok_or("connection")?,
            "account.oauth.json",
        )?;
        let binding = DestinationBinding::oauth(
            ApiDestination::parse("https://api.example.test")?,
            OAuthRefreshDestination::parse("https://auth.example.test")?,
        );
        let mut vault = SealedFileVault::open(&profile.0)?;
        let mut tokens = Tokens {
            access: "access-one".into(),
            refresh: "refresh-one".into(),
            account: "account".into(),
            expires_at: Timestamp::from_millis(100),
        };
        vault.put(
            &key,
            &binding,
            VaultSecret::oauth(tokens.clone())?,
            Timestamp::from_millis(1),
        )?;
        tokens.refresh = "refresh-two".into();
        let stored = vault.seal_entry(
            &key,
            &[],
            &binding,
            VaultSecret::oauth(tokens)?,
            Timestamp::from_millis(2),
        )?;
        let truncated = stored
            .get(..stored.len().saturating_sub(1))
            .ok_or("staging bytes")?;
        let partial = vault.write_stage(&key);
        profile_security::stage_private_file(&profile.0, &partial, truncated)?;
        drop(vault);

        let vault = SealedFileVault::open(&profile.0)?;
        let committed = vault
            .get(&key, &binding)?
            .ok_or("missing committed credential")?;
        assert!(matches!(
            committed.expose(),
            CredentialView::OAuth {
                refresh: "refresh-one",
                ..
            }
        ));
        let (writer, prior) = vault.prepare_oauth_refresh(key.clone(), binding.clone())?;
        assert!(matches!(
            prior.expose(),
            CredentialView::OAuth {
                refresh: "refresh-one",
                ..
            }
        ));
        assert!(!partial.exists());
        drop(writer);

        profile_security::stage_private_file(&profile.0, &partial, &stored)?;
        let vault = SealedFileVault::open(&profile.0)?;
        let recovered = vault.get(&key, &binding)?.ok_or("missing complete stage")?;
        assert!(matches!(
            recovered.expose(),
            CredentialView::OAuth {
                refresh: "refresh-two",
                ..
            }
        ));
        let (writer, _) = vault.prepare_oauth_refresh(key.clone(), binding.clone())?;
        assert!(!partial.exists());
        drop(writer);

        let mut vault = SealedFileVault::open(&profile.0)?;
        let damaged = vault.oauth_stage(&key);
        profile_security::stage_private_file(&profile.0, &damaged, truncated)?;
        let committed = vault
            .get(&key, &binding)?
            .ok_or("missing committed credential")?;
        assert_oauth_refresh(&committed, "refresh-two");
        let replacement = Tokens {
            access: "new-sign-in".into(),
            refresh: "new-refresh".into(),
            account: "account".into(),
            expires_at: Timestamp::from_millis(200),
        };
        vault.put(
            &key,
            &binding,
            VaultSecret::oauth(replacement)?,
            Timestamp::from_millis(3),
        )?;
        assert!(!damaged.exists());
        profile_security::stage_private_file(&profile.0, &damaged, truncated)?;
        profile_security::stage_private_file(&profile.0, &partial, truncated)?;
        assert!(vault.remove(&key)?);
        assert!(!damaged.exists());
        assert!(!partial.exists());
        assert!(vault.get(&key, &binding)?.is_none());
        Ok(())
    }
}
