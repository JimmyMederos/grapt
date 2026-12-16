use std::io;

use grapt_connections::setup::first_use::{CaptureError, ProfileFileError};
use grapt_platform::{ConfigPublicationError, CredentialRefusal, PlatformRefusal};

use super::staging::InitializeStageError;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct ProfileImportError(#[from] InitializationError);

#[derive(Debug, thiserror::Error)]
enum InitializationError {
    #[error("{0}")]
    Input(#[source] ImportError),
    #[error("{0}")]
    Stage(#[source] InitializeStageError<ImportError>),
}

impl From<ImportError> for ProfileImportError {
    fn from(error: ImportError) -> Self {
        InitializationError::Input(error).into()
    }
}

impl From<InitializeStageError<ImportError>> for ProfileImportError {
    fn from(error: InitializeStageError<ImportError>) -> Self {
        InitializationError::Stage(error).into()
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ImportError {
    #[error("profile initialization requires an absolute new service path")]
    RelativeEmptyProfile,
    #[error("setup needs absolute profile and account directory paths")]
    RelativeImport,
    #[error("profile protection could not start: {:?}", .0.kind())]
    ProtectionBatch(#[source] io::Error),
    #[error("{0}")]
    ProfileFile(#[from] ProfileFileError),
    #[error("{0}")]
    OpenStore(#[from] grapt_platform::PlatformStoreRefusal),
    #[error("profile configuration encoding failed")]
    EncodeEmptyConfig(#[source] serde_json::Error),
    #[error("profile authentication identity unavailable")]
    AuthenticationSeed(#[source] grapt_store::InstanceSeedError),
    #[error("{0}")]
    BundledCatalog(#[from] grapt_connections::catalog::CatalogError),
    #[error("empty connection metadata refused: {:?}", .0.kind())]
    EmptyConnections(#[source] io::Error),
    #[error("account directory cannot be retained")]
    RetainSource(#[source] io::Error),
    #[error("account connections cannot be imported: {0}; finish or repair the source connection operation before setup")]
    CaptureConnections(#[source] io::Error),
    #[error("new profile sign-in could not be stored: {0}")]
    SaveSignIn(#[source] grapt_login::chatgpt::SignInError),
    #[error("new profile connection import refused: {0}; repair the source connection inputs and rerun setup")]
    InstallConnections(#[source] io::Error),
    #[error("{}", platform_diagnostic(.0))]
    PrepareProfile(#[source] PlatformRefusal),
    #[error("{0}")]
    PublishedConfig(#[from] ConfigPublicationError),
    #[error("account changed during profile import")]
    ManagedSourceChanged(#[source] io::Error),
    #[error("{}", INPUTS_CHANGED)]
    InputsChanged,
    #[error("{}", INPUTS_CHANGED)]
    CatalogChanged(#[source] io::Error),
    #[error("{}", INPUTS_CHANGED)]
    CapturedInputChanged(#[source] Box<Self>),
    #[error(
        "account connections changed during profile import; retry with a stable account directory"
    )]
    ConnectionsChanged(#[source] io::Error),
    #[error("account directory changed during profile import")]
    SourceChanged(#[source] io::Error),
    #[error(transparent)]
    Capture(CaptureError),
    #[cfg(test)]
    #[error("{0}")]
    CrashFixture(String),
}

impl From<CaptureError> for ImportError {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::LocalModeRemoved => {
                Self::PublishedConfig(ConfigPublicationError::LocalModeRemoved)
            }
            other => Self::Capture(other),
        }
    }
}

impl From<CaptureError> for ProfileImportError {
    fn from(error: CaptureError) -> Self {
        ImportError::from(error).into()
    }
}

const INPUTS_CHANGED: &str =
    "account inputs changed during profile import; retry with a stable account directory";

fn platform_diagnostic(error: &PlatformRefusal) -> String {
    match error {
        PlatformRefusal::Config(ConfigPublicationError::Missing { path }) => {
            format!("account configuration is missing {path}; repair the source configuration")
        }
        PlatformRefusal::Config(ConfigPublicationError::WrongType { path, expected }) => {
            format!("account configuration field {path} must be {expected}")
        }
        PlatformRefusal::Config(
            ConfigPublicationError::LocalModeRemoved
            | ConfigPublicationError::Bounds(_)
            | ConfigPublicationError::Path(_)
            | ConfigPublicationError::Load(_)
            | ConfigPublicationError::CatalogComposition { .. }
            | ConfigPublicationError::CredentialReference
            | ConfigPublicationError::Empty { .. }
            | ConfigPublicationError::StoreDirective(_)
            | ConfigPublicationError::CatalogRows { .. }
            | ConfigPublicationError::DuplicateVariant(_)
            | ConfigPublicationError::SelectedVariantAbsent(_)
            | ConfigPublicationError::CatalogRejected
            | ConfigPublicationError::Issuance(_)
            | ConfigPublicationError::Reload(_)
            | ConfigPublicationError::TargetState
            | ConfigPublicationError::LocalCredentialRecord
            | ConfigPublicationError::AccountCount { .. }
            | ConfigPublicationError::DuplicateAccount { .. }
            | ConfigPublicationError::ProtocolFamily(_)
            | ConfigPublicationError::UnconfiguredProvider(_)
            | ConfigPublicationError::EndpointRequired(_),
        ) => "account/model configuration was rejected; repair the source configuration and model inventory".into(),
        PlatformRefusal::Credential(CredentialRefusal::Absent) => {
            "configured account credential is missing; supply the named credential file".into()
        }
        PlatformRefusal::Credential(CredentialRefusal::Read(_) | CredentialRefusal::Metadata(_)) => {
            "configured account credential is unreadable; repair its access".into()
        }
        PlatformRefusal::Credential(
            CredentialRefusal::RootNotAbsolute
            | CredentialRefusal::RootMetadata(_)
            | CredentialRefusal::RootNotDirectory
            | CredentialRefusal::RootLinked
            | CredentialRefusal::RootResolve(_)
            | CredentialRefusal::RootChanged
            | CredentialRefusal::GoogleAdc(_)
            | CredentialRefusal::NotAFile
            | CredentialRefusal::SourceLinked
            | CredentialRefusal::SourceEscaped
            | CredentialRefusal::SourceChanged
            | CredentialRefusal::TooLarge { .. }
            | CredentialRefusal::Encoding
            | CredentialRefusal::Empty
            | CredentialRefusal::EnvironmentAbsent { .. }
            | CredentialRefusal::GrantPlacementMismatch
            | CredentialRefusal::GrantStorageMismatch
            | CredentialRefusal::RecordMismatch
            | CredentialRefusal::ProviderMismatch
            | CredentialRefusal::ProtocolMismatch
            | CredentialRefusal::RouteMismatch
            | CredentialRefusal::AccountMismatch
            | CredentialRefusal::VersionMismatch
            | CredentialRefusal::PlacementMismatch
            | CredentialRefusal::StaleCapability { .. }
            | CredentialRefusal::ForeignIssuance
            | CredentialRefusal::RenewalExhausted
            | CredentialRefusal::RenewalDisabled
            | CredentialRefusal::Vault(_)
            | CredentialRefusal::Capability(_),
        ) => "configured account credential was rejected; repair the named credential file".into(),
        PlatformRefusal::Store(_) => {
            "new profile store could not be prepared; check storage access and rerun setup".into()
        }
        PlatformRefusal::HandoverBuildChanged => {
            "product changed during setup; extract a consistent installation".into()
        }
    }
}

impl From<ProfileImportError> for String {
    fn from(error: ProfileImportError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
impl From<ImportError> for String {
    fn from(error: ImportError) -> Self {
        error.to_string()
    }
}
