use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProfileTrustError {
    #[error("{0}")]
    Publish(#[source] crate::installation::InstallationError),
    #[error("profile configuration is unreadable: {source_kind:?}", source_kind = .0.kind())]
    ProfileConfigurationUnreadable(#[source] std::io::Error),
    #[error("profile trust input is unreadable: {source_kind:?}", source_kind = .0.kind())]
    InspectTrustInput(#[source] std::io::Error),
    #[error("profile trust requires bounded, regular, unlinked configuration files")]
    ProfileTrustRequiresBoundedRegular,
    // Profile trust has historically forwarded these platform diagnostics verbatim.
    #[error("{0}")]
    Io(#[source] std::io::Error),
    #[error("profile trust input cannot open: {source_kind:?}", source_kind = .0.kind())]
    OpenTrustInput(#[source] std::io::Error),
    #[error("profile trust input changed type")]
    TrustInputTypeChanged,
    #[error("profile trust input changed identity")]
    TrustInputIdentityChanged,
    #[error("profile trust record authority is invalid: {source_kind:?}", source_kind = .0.kind())]
    ProfileTrustRecordAuthorityInvalid(#[source] std::io::Error),
    #[error("profile trust input cannot read: {source_kind:?}", source_kind = .0.kind())]
    ReadTrustInput(#[source] std::io::Error),
    #[error("profile trust input exceeds its byte bound")]
    TrustInputTooLarge,
    #[error("profile trust path cannot be resolved: {source_kind:?}", source_kind = .0.kind())]
    ResolveProfileTrustPath(#[source] std::io::Error),
    #[error("profile trust directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    InspectProfileDirectory(#[source] std::io::Error),
    #[error("profile trust requires a real profile directory")]
    InvalidProfileDirectory,
    #[error("profile trust requires a UTF-8 path")]
    NonUtf8TrustPath,
    #[error("profile trust record is malformed; revoke it explicitly")]
    MalformedTrustRecord(#[source] serde_json::Error),
    #[error("profile trust storage must be a real user-owned directory")]
    InvalidTrustDirectory,
    #[error("profile trust storage protection failed: {source_kind:?}", source_kind = .0.kind())]
    ProfileTrustStorageProtection(#[source] std::io::Error),
    #[error("new trust record protection failed: {source_kind:?}", source_kind = .0.kind())]
    NewTrustRecordProtection(#[source] std::io::Error),
    // Preserve the profile trust command diagnostic and retain the encoder cause.
    #[error("{0}")]
    EncodeTrustRecord(#[source] serde_json::Error),
    #[error("profile configuration changed while trust was being recorded")]
    ConfigurationChangedDuringApproval,
    #[error("repository profile trust needs a user configuration directory; use --profile for this launch only")]
    RepositoryProfileTrustNeedsUser,
    #[error("invalid trust storage path")]
    InvalidTrustStoragePath,
    #[error("trust storage path exceeds ancestor bound")]
    TrustStorageAncestorLimit,
    #[error("trust storage is unreadable: {source_kind:?}", source_kind = .0.kind())]
    TrustStorageUnreadable(#[source] std::io::Error),
    #[error("profile trust must be stored outside the opened repository")]
    TrustStorageInsideRepository,
    #[error("profile trust storage protection is invalid: {source_kind:?}", source_kind = .0.kind())]
    UntrustedStoragePermissions(#[source] std::io::Error),
    #[error("profile trust revocation failed: {source_kind:?}", source_kind = .0.kind())]
    RevokeTrustRecord(#[source] std::io::Error),
    #[error("profile trust publication failed: {source_kind:?}", source_kind = .0.kind())]
    PublishTrustRecord(#[source] std::io::Error),
    #[error("profile approval cannot be encoded")]
    EncodeApproval(#[source] serde_json::Error),
    #[error("repository profile is not trusted for its current path and configuration; select it explicitly with --profile, or review it in an interactive terminal")]
    TrustRequired,
    #[error("repository profile trust declined; nothing was started")]
    ApprovalDeclined,
}

#[cfg(test)]
impl From<ProfileTrustError> for String {
    fn from(error: ProfileTrustError) -> Self {
        error.to_string()
    }
}
