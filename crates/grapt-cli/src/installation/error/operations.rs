//! Prune, retention, and installation command execution errors.

use thiserror::Error;

use super::InstallationError;

#[derive(Debug, Error)]
pub enum PruneError {
    #[error("prune cannot inspect {path}: {source}")]
    Inspect {
        path: String,
        #[source]
        source: Box<InstallationError>,
    },
    #[error("prune version inventory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VersionInventoryUnreadable(#[source] std::io::Error),
    #[error("prune version inventory exceeds 64 entries")]
    VersionInventoryExceedsEntries,
    #[error("prune version entry is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VersionEntryUnreadable(#[source] std::io::Error),
    #[error("prune version name is not UTF-8")]
    VersionNameNotUtf8,
    #[error("prune refuses unknown or colliding version entry {0}")]
    RefusesUnknownCollidingVersionEntry(String),
    #[error("prune tree exceeds the package byte bound")]
    TreeExceedsPackageByteBound,
    #[error("prune inventory recheck failed: {source_kind:?}", source_kind = .0.kind())]
    InventoryRecheck(#[source] std::io::Error),
    #[error("prune inventory grew beyond its bound")]
    InventoryGrewBeyondBound,
    #[error("prune inventory changed during preparation")]
    InventoryChangedDuringPreparation,
    #[error("prune declared path escapes its package")]
    DeclaredPathEscapesPackage,
    #[error("prune refuses an undeclared package entry in {0}")]
    RefusesUndeclaredPackageEntry(String),
    #[error("prune cannot verify {path}: {source}")]
    Verify {
        path: String,
        #[source]
        source: Box<InstallationError>,
    },
    #[error("prune quarantine {0} has payload without its manifest")]
    QuarantinePayloadWithoutManifest(String),
    #[error("prune version name differs from its verified build")]
    VersionNameDiffersVerifiedBuild,
    #[error("prune refuses protected build {0}")]
    RefusesProtectedBuild(String),
    #[error(
        "{source}; {removed} files removed from {path}; rerun `grapt update --prune` to resume"
    )]
    Failure {
        removed: usize,
        path: String,
        #[source]
        source: Box<InstallationError>,
    },
    #[error("prune quarantine already exists at {0}")]
    QuarantineAlreadyExists(String),
    #[error("prune quarantine cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    InspectQuarantine(#[source] std::io::Error),
    #[error("prune cannot quarantine {path}: {source_kind:?}; quit processes using that inactive build and retry", source_kind = .source.kind())]
    Quarantine {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune cannot remove {path}: {source_kind:?}", source_kind = .source.kind())]
    Remove {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune cannot remove manifest {path}: {source_kind:?}", source_kind = .source.kind())]
    RemoveManifest {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune cannot remove directory {path}: {source_kind:?}", source_kind = .source.kind())]
    RemoveDirectory {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune directory has no parent")]
    MissingDirectoryParent,
    #[error("old-version byte count overflows")]
    OldVersionByteCountOverflows,
    #[error("prune entry has no parent")]
    MissingEntryParent,
    #[error("prune entry {path} cannot be inspected: {source_kind:?}", source_kind = .source.kind())]
    InspectEntry {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune refuses linked entry {0}")]
    RefusesLinkedEntry(String),
    #[error("prune refuses nonregular entry {0}")]
    RefusesNonregularEntry(String),
    #[error("prune refuses hard-link alias {0}")]
    RefusesHardLinkAlias(String),
    #[error("prune opened metadata is unreadable: {source_kind:?}", source_kind = .0.kind())]
    OpenedMetadataUnreadable(#[source] std::io::Error),
    #[error("prune identity {path} is unreadable: {source_kind:?}", source_kind = .source.kind())]
    IdentityUnreadable {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune tree exceeds its depth or entry bound")]
    TreeExceedsDepthEntryBound,
    #[error("prune directory {path} cannot be read: {source_kind:?}", source_kind = .source.kind())]
    DirectoryRead {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("prune directory entry is unreadable: {source_kind:?}", source_kind = .0.kind())]
    DirectoryEntryUnreadable(#[source] std::io::Error),
    #[error("prune directory recheck failed: {source_kind:?}", source_kind = .0.kind())]
    DirectoryRecheck(#[source] std::io::Error),
    #[error("prune directory changed beyond its entry bound")]
    DirectoryChangedBeyondEntryBound,
    #[error("prune entry recheck failed: {source_kind:?}", source_kind = .0.kind())]
    EntryRecheck(#[source] std::io::Error),
    #[error("prune directory acquired an uninspected entry")]
    DirectoryAcquiredUninspectedEntry,
    #[error("prune entry was not inspected")]
    UninspectedEntry,
    #[error("prune entry identity or metadata changed at {0}")]
    EntryIdentityMetadataChanged(String),
    #[error("prune path escaped its inspected tree")]
    PathEscapedInspectedTree(#[source] std::path::StripPrefixError),
    #[error("prune byte count overflow")]
    ByteCountOverflow,
}

#[derive(Debug, Error)]
pub enum InstallCommandError {
    #[error("installation has no previous build to revert to")]
    MissingPredecessor,
    #[error("no user installation directory is known; name LOCALAPPDATA")]
    MissingUserDirectoryForLocalAppData,
    #[error("no user installation directory is known; name --prefix")]
    MissingUserDirectoryForPrefix,
    #[error("installation directory cannot be created: {source_kind:?}", source_kind = .0.kind())]
    CreateDirectory(#[source] std::io::Error),
    #[error("installation directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    DirectoryUnreadable(#[source] std::io::Error),
    #[error("{0}")]
    Usage(&'static str),
    #[error("current directory unreadable: {source_kind:?}", source_kind = .0.kind())]
    CurrentDirectoryUnreadable(#[source] std::io::Error),
    #[error("LOCALAPPDATA is unknown; installation remains unchanged")]
    LocalAppDataUnknown,
    #[error("revert predecessor changed during verification; retry")]
    RevertPredecessorChangedDuringVerification,
    #[error("installation has no verified launcher")]
    MissingVerifiedLauncher,
    #[error("older build's read-only profile check cannot start: {source_kind:?}; revert refused", source_kind = .0.kind())]
    StartOlderBuildReadOnlyCheck(#[source] std::io::Error),
    #[error("older build refused its read-only profile check; installation remains unchanged")]
    OlderBuildRefusedReadOnly,
    #[error("older build check failed: {source_kind:?}; installation remains unchanged", source_kind = .0.kind())]
    OlderBuildCheck(#[source] std::io::Error),
    #[error("older build check could not be stopped: {source_kind:?}", source_kind = .0.kind())]
    StopOlderBuildCheck(#[source] std::io::Error),
    #[error("older build check reap failed: {source_kind:?}", source_kind = .0.kind())]
    OlderBuildCheckReap(#[source] std::io::Error),
    #[error("older build check could not be reaped within 5 seconds")]
    OlderBuildCheckReapTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("older build check exceeded 10 seconds; revert refused")]
    OlderBuildCheckTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("LOCALAPPDATA is unknown; the installed launcher cannot select a build")]
    LocalAppDataUnknownEntry,
    #[error("local update and revert are available on Linux and Windows; this platform's launcher is not implemented yet")]
    LocalUpdateRevertUnsupported,
    #[error("directory publication failed: {source_kind:?}", source_kind = .0.kind())]
    DirectoryPublication(#[source] std::io::Error),
    #[error("durable directory publication is not supported on this platform")]
    DurableDirectoryPublicationUnsupported,
    #[error("sign-in format recovery is available only on Windows")]
    RecoveryRequiresWindows,
    #[error("recovery requires an absolute --profile path")]
    RecoveryRequiresAbsoluteProfilePath,
    #[error("SystemRoot is unknown; recovery did not start")]
    SystemRootUnknown,
    #[error("compiled recovery operator exceeds its command bound")]
    RecoveryOperatorCommandTooLarge,
    #[error("sign-in recovery cannot start: {source_kind:?}", source_kind = .0.kind())]
    SignInRecoveryStart(#[source] std::io::Error),
    #[error("sign-in recovery refused; see the named error above")]
    SignInRecoveryRefused,
    #[error("sign-in recovery wait failed: {source_kind:?}", source_kind = .0.kind())]
    SignInRecoveryWait(#[source] std::io::Error),
    #[error("sign-in recovery cannot stop: {source_kind:?}", source_kind = .0.kind())]
    SignInRecoveryStop(#[source] std::io::Error),
    #[error("sign-in recovery reap failed: {source_kind:?}", source_kind = .0.kind())]
    SignInRecoveryReap(#[source] std::io::Error),
    #[error("sign-in recovery could not be reaped within five seconds")]
    SignInRecoveryReapTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("sign-in recovery exceeded thirty seconds")]
    SignInRecoveryTimedOut(#[source] tokio::time::error::Elapsed),
}

#[derive(Debug, thiserror::Error)]
pub enum RetentionError {
    #[error("installation exceeds the version inventory bound")]
    InventoryBound,
    #[error("installation protected identities are invalid")]
    ProtectedIdentities,
    #[error("installation version inventory is invalid or duplicated")]
    InvalidInventory,
    #[error("installation protected version is missing")]
    MissingProtectedVersion,
    #[error("installation activation history has an invalid build")]
    InvalidActivation,
}
