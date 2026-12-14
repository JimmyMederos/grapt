//! Synchronous credential storage, bound to the destinations chosen at sign-in.
//! Backend selection never grants permission to send a credential. The caller
//! validates provider choice, then checks the retained API/refresh binding again
//! where it injects material into a request. Redirects require the same check.
use grapt_types::{ProviderId, Secret, Timestamp};
use zeroize::Zeroizing;

mod destination;
mod material;
mod messages;
mod sealed_file;
pub use destination::{
    localhost_as_loopback, ApiDestination, DestinationBinding, OAuthRefreshDestination,
};
pub use messages::MessagesDestination;
pub(crate) use sealed_file::OAuthRefreshWrite;
pub use sealed_file::SealedFileVault;

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("credential storage input is invalid")]
    InvalidInput,
    #[error("credential storage is being changed by another operation")]
    Busy,
    #[error("credential storage is locked")]
    Locked,
    #[error("credential storage is unavailable: {0}")]
    Unavailable(StorageFailure),
    #[error("credential protection refused: {0}")]
    Protection(String),
    #[error("credential storage is malformed")]
    Corrupt,
    #[error("credential belongs to another connection or destination")]
    BindingMismatch,
    #[error("legacy credential needs an explicit destination-bound import")]
    LegacyImportRequired,
    /// The stored credential's sealing key is gone; it can be replaced or
    /// removed, never read.
    #[error("{}", crate::profile_security::KEY_MISSING)]
    KeyMissing,
    /// The keystore that seals the stored credential cannot be reached. The
    /// credential is never read or overwritten another way; it can be removed.
    #[error(
        "the system keystore that seals this credential is unavailable; start it and try \
         again, or remove this connection and add it again"
    )]
    KeystoreUnavailable,
    /// The keystore on the bus `DBUS_SESSION_BUS_ADDRESS` names was not used:
    /// the address is malformed or that keystore failed.
    #[error("{}", .0.guidance())]
    KeystoreBus(crate::profile_security::BusRefusal),
}

impl VaultError {
    /// Whether the stored credential is only out of reach, so a caller that
    /// can go on without it may. Bytes that were altered or sealed under
    /// another key, a malformed document, a credential bound elsewhere, and a
    /// refusal from the file's own protection are integrity facts, never
    /// "signed out".
    pub fn is_only_unavailable(&self) -> bool {
        match self {
            // The store is held, or the keystore that seals it is down.
            Self::Busy | Self::Locked | Self::KeystoreUnavailable | Self::KeystoreBus(_) => true,
            // The sealing key is gone. Altering the key identity can reach
            // this too, but so can deleting the file: neither yields a
            // credential, and both are repaired by signing in again.
            Self::KeyMissing => true,
            // A file from before sealing, waiting for its explicit import.
            Self::LegacyImportRequired => true,
            Self::Unavailable(failure) => !failure.is_damage(),
            // On Windows these come from the file's protection (DPAPI open,
            // owner, ACL, foreign writer, verification): each says the file
            // is not as Grapt protected it, so none is safe to step past.
            Self::Protection(_) => false,
            Self::Corrupt | Self::BindingMismatch | Self::InvalidInput => false,
        }
    }
}

/// A finite storage boundary; never a caller-supplied path or request label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageOperation {
    VerifyDirectory,
    CanonicalizeRoot,
    RootIdentity,
    ReadEntry,
    OpenEnvelope,
    CreateLock,
    ProtectLock,
    OpenLock,
    VerifyLock,
    LockMetadata,
    AcquireLock,
    ReadStaging,
    SyncStaging,
    RemoveStaging,
    RemoveLock,
    #[cfg(unix)]
    SyncDirectory,
    Seal,
    WriteEntry,
    RemoveEntry,
}

/// Keep only bounded diagnostics before dropping the original I/O error.
#[derive(Debug)]
pub struct StorageFailure {
    operation: StorageOperation,
    kind: std::io::ErrorKind,
    os_code: Option<i32>,
    protection: &'static str,
}
impl StorageFailure {
    /// The sealed bytes failed authentication or ended early: they were
    /// altered, cut short, or sealed under another key.
    fn is_damage(&self) -> bool {
        self.operation == StorageOperation::OpenEnvelope
            && matches!(
                self.kind,
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
            )
    }
    fn capture(operation: StorageOperation, error: &std::io::Error) -> Self {
        Self {
            operation,
            kind: error.kind(),
            os_code: error.raw_os_error(),
            protection: crate::profile_security::failure_code(error),
        }
    }
}
impl std::fmt::Display for StorageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} [operation={:?}", self.kind, self.operation)?;
        if let Some(code) = self.os_code {
            write!(f, " os={code}")?;
        }
        if self.protection != "io" {
            write!(f, " protection={}", self.protection)?;
        }
        f.write_str("]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultKey {
    connection: ProviderId,
    file: String,
}
impl VaultKey {
    pub fn new(connection: ProviderId, file: &str) -> Result<Self, VaultError> {
        if !local(connection.as_str())
            || !local(file)
            || !(file.ends_with(".credential") || file.ends_with(".oauth.json"))
        {
            return Err(VaultError::InvalidInput);
        }
        Ok(Self {
            connection,
            file: file.into(),
        })
    }
}

fn local(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('.')
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Secret<T> redacts formatting; each retained payload additionally zeroizes.
pub struct VaultSecret(Secret<material::Material>);
impl std::fmt::Debug for VaultSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultSecret(<redacted>)")
    }
}
impl VaultSecret {
    pub fn azure_cli() -> Self {
        Self(Secret::new(material::Material::AzureCli))
    }
    pub fn vertex_adc() -> Self {
        Self(Secret::new(material::Material::VertexAdc))
    }
    pub fn aws_chain(selection: crate::aws::Selection) -> Result<Self, VaultError> {
        if !selection.valid() {
            return Err(VaultError::InvalidInput);
        }
        Ok(Self(Secret::new(material::Material::AwsChain {
            selection,
        })))
    }
    pub fn api_key(value: Zeroizing<String>) -> Result<Self, VaultError> {
        material::key(value).map(|value| Self(Secret::new(value)))
    }
    pub fn vertex(key: Zeroizing<String>, token: crate::vertex::Token) -> Result<Self, VaultError> {
        material::vertex(key, token).map(|value| Self(Secret::new(value)))
    }
    pub fn watsonx(
        key: Zeroizing<String>,
        token: crate::watsonx::Token,
    ) -> Result<Self, VaultError> {
        material::watsonx(key, token).map(|value| Self(Secret::new(value)))
    }
    pub fn oauth(tokens: Tokens) -> Result<Self, VaultError> {
        material::oauth(tokens).map(|value| Self(Secret::new(value)))
    }
    pub fn expose(&self) -> CredentialView<'_> {
        self.0.expose().view()
    }
}

/// A signed-in account's tokens. `Debug` never shows a token.
#[derive(Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
    pub expires_at: grapt_types::Timestamp,
    pub account: String,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("expires_at", &self.expires_at)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

/// A borrow used only at the injection boundary; it has no formatter or codec.
#[allow(
    missing_debug_implementations,
    reason = "a secret view has no formatter"
)]
pub enum CredentialView<'a> {
    AzureCli,
    VertexAdc,
    AwsChain(&'a crate::aws::Selection),
    ApiKey(&'a str),
    WatsonxIam {
        key: &'a str,
        access: &'a str,
        expires_at: Timestamp,
    },
    VertexServiceAccount {
        key: &'a str,
        access: &'a str,
        expires_at: Timestamp,
    },
    OAuth {
        access: &'a str,
        refresh: &'a str,
        expires_at: Timestamp,
        account: &'a str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// Sealed under a key the operating system's keystore holds.
    SystemKeystoreEncryption,
    /// Sealed with Windows DPAPI by an earlier release.
    WindowsCurrentUserEncryption,
    /// An owner-only file, not sealed.
    OwnerOnlyLegacyPlaintext,
}

#[derive(Debug)]
pub struct CredentialDescription {
    pub backend: BackendKind,
    pub last4: Option<String>,
    pub updated: Timestamp,
}

/// CRUD is synchronous. A service runs potentially blocking backend operations
/// in its bounded I/O owner; no storage lock may outlive the operation.
pub trait CredentialVault {
    fn put(
        &mut self,
        key: &VaultKey,
        binding: &DestinationBinding,
        secret: VaultSecret,
        updated: Timestamp,
    ) -> Result<(), VaultError>;
    fn get(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<VaultSecret>, VaultError>;
    fn remove(&mut self, key: &VaultKey) -> Result<bool, VaultError>;
    fn describe(
        &self,
        key: &VaultKey,
        binding: &DestinationBinding,
    ) -> Result<Option<CredentialDescription>, VaultError>;
}

#[cfg(test)]
mod diagnostic_tests;
#[cfg(test)]
mod tests;
