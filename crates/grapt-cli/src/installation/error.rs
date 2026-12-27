use thiserror::Error;

mod operations;
mod platform;

pub use operations::{InstallCommandError, PruneError, RetentionError};
#[cfg(target_os = "linux")]
pub use platform::ReleaseSignatureError;
pub use platform::{AclError, InstallPermissionError, LauncherError, UserPathError};

/// A local installation operation was refused or failed.
#[derive(Debug, Error)]
pub enum InstallationError {
    #[error("interrupt listener cannot start: {source_kind:?}", source_kind = .0.kind())]
    InterruptListenerStart(#[source] std::io::Error),
    #[error("LOCALAPPDATA is unknown")]
    MissingLocalAppData,
    #[error("installation current is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CurrentUnreadable(#[source] std::io::Error),
    #[error("installation prefix is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PrefixUnreadable(#[source] std::io::Error),
    #[error("installation binary cannot be located: {source_kind:?}", source_kind = .0.kind())]
    LocateInstallationBinary(#[source] std::io::Error),
    #[error("installation prefix cannot be resolved: {source_kind:?}", source_kind = .0.kind())]
    ResolveInstallationPrefix(#[source] std::io::Error),
    #[error("{operation}installation has no current build")]
    MissingCurrentBuild { operation: &'static str },
    #[cfg(any(target_os = "linux", windows))]
    #[error("{0}")]
    Retention(#[from] RetentionError),
    #[error("{0}")]
    InstallFile(#[from] InstallFileError),
    #[error("{0}")]
    Package(#[from] PackageError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    ReleaseSignature(#[from] ReleaseSignatureError),
    #[error("{0}")]
    CompatibilityAliases(#[from] CompatibilityAliasError),
    #[error("{0}")]
    Activation(#[from] ActivationError),
    #[error("{0}")]
    Launcher(#[from] LauncherError),
    #[error("{0}")]
    Prune(#[from] PruneError),
    #[error("{0}")]
    UserPath(#[from] UserPathError),
    #[error("{0}")]
    Acl(#[from] AclError),
    #[error("{0}")]
    InstallCommand(#[from] InstallCommandError),
    #[cfg(windows)]
    #[error("{0}")]
    Permissions(#[from] InstallPermissionError),
    #[error("{0}")]
    Prefix(#[from] grapt_service::installation::PrefixError),
    #[error("{0}")]
    TerminalArguments(#[from] crate::terminal_command::TerminalArgumentError),
    // Forward the injected I/O diagnostic verbatim for interruption tests.
    #[cfg(test)]
    #[error("{0}")]
    Interrupted(#[source] std::io::Error),
}

#[derive(Debug, Error)]
pub enum InstallFileError {
    #[error("installation {operation} refused: {:?}", source.kind())]
    WindowsIo {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("installation input has no parent")]
    MissingInputParent,
    #[error("installation input cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    InspectInput(#[source] std::io::Error),
    #[error("installation input must be a regular file, not a link")]
    LinkedOrNonregularInput,
    #[error("installation input cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    OpenInput(#[source] std::io::Error),
    #[error("installation input cannot be identified: {source_kind:?}", source_kind = .0.kind())]
    IdentifyInput(#[source] std::io::Error),
    #[error("installation input changed while it was opened")]
    InputChangedWhileOpened,
    #[error("installation input cannot be read: {source_kind:?}", source_kind = .0.kind())]
    ReadInput(#[source] std::io::Error),
    #[error("installation input exceeds its byte bound")]
    InputTooLarge,
    #[error("installation directory exceeds its component bound")]
    DirectoryExceedsComponentBound,
    #[error("installation directory cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    InspectDirectory(#[source] std::io::Error),
    #[error("installation directory must be a real directory, not a link")]
    LinkedInstallerDirectory,
    #[error("installation directory has no path")]
    MissingDirectoryPath,
    #[error("installation directory cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    OpenDirectory(#[source] std::io::Error),
    #[error("installation directory cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    SyncDirectory(#[source] std::io::Error),
    #[error("installation record has no parent")]
    MissingRecordParent,
    #[error("installation record cannot be created: {source_kind:?}", source_kind = .0.kind())]
    CreateRecord(#[source] std::io::Error),
    #[error("installation record cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    SyncRecord(#[source] std::io::Error),
    #[error("installation record has no name")]
    MissingRecordName,
    #[error("installation temporary cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    RemoveTemporary(#[source] std::io::Error),
    #[error("installation temporary is not a regular file")]
    UnsafeTemporaryFile,
    #[error("installation temporary is unreadable: {source_kind:?}", source_kind = .0.kind())]
    TemporaryUnreadable(#[source] std::io::Error),
    #[error("installation record cannot be replaced: {source_kind:?}", source_kind = .0.kind())]
    ReplaceRecord(#[source] std::io::Error),
    #[error("installation directory requires a bounded absolute disk path")]
    DirectoryRequiresBoundedAbsoluteDisk,
    #[error("installation directory is not a direct disk route")]
    IndirectDirectoryRoute,
    #[error("installation directory must be real, not a reparse point")]
    ReparseDirectory,
    #[error("installation input must be a regular file, not a reparse point")]
    ReparseOrNonregularInput,
    #[error("installation snapshot input changed while opening")]
    InputChangedDuringSnapshot,
    #[error("installation read bound overflows")]
    ReadBoundOverflows,
    #[error("installation directory changed before its flush")]
    DirectoryChangedBeforeFlush,
    #[error("installation temporary must be a regular file")]
    ReparseOrNonregularTemporary,
    #[error("published launcher handle is unavailable: {source_kind:?}", source_kind = .0.kind())]
    PublishedLauncherHandleUnavailable(#[source] std::io::Error),
    #[error("verified launcher changed during publication")]
    VerifiedLauncherChangedDuringPublication,
    #[error("verified input cannot be identified: {source_kind:?}", source_kind = .0.kind())]
    IdentifyVerifiedInput(#[source] std::io::Error),
    #[error("verified directory cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    OpenVerifiedDirectory(#[source] std::io::Error),
    #[error("verified directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedDirectoryUnreadable(#[source] std::io::Error),
    #[error("verified input is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputUnreadable(#[source] std::io::Error),
    #[error("verified installation input changed before activation")]
    VerifiedInputChangedBeforeActivation,
    #[error("package record cannot be read: {source_kind:?}", source_kind = .0.kind())]
    ReadPackageRecord(#[source] std::io::Error),
    #[error("package record exceeds its byte bound")]
    PackageRecordExceedsByteBound,
    #[error("verified input identity is unavailable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputIdentityUnavailable(#[source] std::io::Error),
    #[error("verified input handle is unavailable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputHandleUnavailable(#[source] std::io::Error),
    #[error("verified installation input changed while retaining identity")]
    VerifiedInputChangedWhileRetaining,
    #[error("verified input cannot be rechecked: {source_kind:?}", source_kind = .0.kind())]
    RecheckVerifiedInput(#[source] std::io::Error),
    #[error("verified input identity cannot be rechecked: {source_kind:?}", source_kind = .0.kind())]
    RecheckVerifiedInputIdentity(#[source] std::io::Error),
    #[error("package record bound overflows")]
    PackageRecordBoundOverflows,
}

#[derive(Debug, Error)]
pub enum PackageError {
    /// The StateEngine payload differs from what the package attests.
    #[error("StateEngine {0}")]
    StateEngine(&'static str),
    /// A filesystem step that failed, named by what it was doing.
    #[error("{op}: {:?}", .source.kind())]
    Io {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// A package whose binaries, receipt or signing claim cannot be verified.
    #[error("package {0}")]
    Package(&'static str),
    /// Plugin assets outside their attested bounds.
    #[error("plugin {0}")]
    Plugin(&'static str),
    /// A recorded JSON document that does not decode.
    #[error("{what} is malformed")]
    Decode {
        what: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// An included plugin runtime without its required assets.
    #[error("included plugin runtime {0}")]
    IncludedPluginRuntime(&'static str),
    /// A bundled resource that changed after verification.
    #[error("verified bundled resource {0}")]
    VerifiedResource(&'static str),
    /// A prune manifest that does not describe this package.
    #[error("prune manifest {0}")]
    PruneManifest(&'static str),
    /// A prune record of the StateEngine payload that is malformed.
    #[error("prune StateEngine {0}")]
    PruneStateEngine(&'static str),
    /// The bundled StateEngine entry cannot run here.
    #[error("bundled StateEngine {0}")]
    BundledStateEngine(&'static str),
    #[error("prune remaining input differs from its manifest at {0}")]
    PruneRemainingInputDiffersManifest(String),
    #[error("prune manifest declares unknown compatibility aliases")]
    UnknownPruneManifestAliases(#[source] CompatibilityAliasError),
    #[error("StateEngine inventory escaped its package")]
    StateEngineInventoryEscaped(#[source] std::path::StripPrefixError),
    #[error("this build does not include StateEngine")]
    StateEngineNotIncluded,
    #[error("bundled command exceeds 256 arguments or 256 KiB; use its file or stdin input")]
    BundledCommandTooLarge,
    #[error("bundled launcher has no installation prefix")]
    MissingBundledLauncherPrefix,
    #[error("launcher has no package directory")]
    MissingLauncherDirectory,
    #[error("installation has no active build")]
    MissingActiveBuild,
    #[error("installed package does not declare one known binary inventory")]
    UnknownInstalledBinaryInventory,
    #[error("package signature verifier returned malformed output")]
    SignatureVerifierReturnedMalformedOutput(#[source] serde_json::Error),
    #[error("package signature is not Valid ({0}); obtain a valid signed package or an explicitly unsigned local package")]
    SignatureInvalid(String),
    #[error("signed package binary differs from its attested bytes")]
    SignedBinaryDiffersAttestedBytes,
    #[error("package signature signer differs from its declared publisher; obtain a package from the declared publisher")]
    SignatureSignerDiffersDeclaredPublisher,
    #[error("signed package requires an expected publisher (--publisher <subject> or a publisher-pinned build); manifest.publisher is not a trust root")]
    UnanchoredPublisher,
    #[error("package declared publisher differs from the expected publisher")]
    DeclaredPublisherDiffersExpected,
    #[error("unsigned Windows package refused without explicit opt-in (--allow-unsigned) or expected signed publisher")]
    UnsignedPackageRefused,
}

#[cfg(any(target_os = "linux", windows))]
impl PackageError {
    /// The `Io` refusal for `map_err`, naming its op.
    pub(crate) fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io { op, source }
    }

    /// The `Decode` refusal for `map_err`, naming its what.
    pub(crate) fn decode(what: &'static str) -> impl FnOnce(serde_json::Error) -> Self {
        move |source| Self::Decode { what, source }
    }
}

#[derive(Debug, Error)]
pub enum ActivationError {
    /// A filesystem step that failed, named by what it was doing.
    #[error("{op}: {:?}", .source.kind())]
    Io {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// Installation state, history or pointers that are not as recorded.
    #[error("installation {0}")]
    Installation(&'static str),
    /// A recorded JSON document that does not decode.
    #[error("{what} is malformed")]
    Decode {
        what: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// A staging tree outside its bounds.
    #[error("staging {0}")]
    Staging(&'static str),
    #[error("installation record cannot be encoded")]
    EncodeRecord(#[source] serde_json::Error),
    #[error("installation history is not UTF-8")]
    HistoryNotUtf8(#[source] std::str::Utf8Error),
    #[error("active installation changed during verification; retry")]
    ActiveChangedDuringVerification,
    #[error("partial exceeds its entry bound")]
    PartialExceedsEntryBound,
    #[error("package input grew during copying")]
    PackageInputGrewDuringCopying,
    #[error("verified package input changed during copying")]
    VerifiedPackageInputChangedDuringCopy,
    #[error("installed identity has a different manifest")]
    InstalledIdentityDifferentManifest,
    #[error("verified package has no compatibility alias target")]
    MissingVerifiedAliasTarget,
    #[error("compatibility alias {0} differs from its signed target; remove it and retry")]
    CompatibilityAliasDiffersSignedTarget(String),
}

#[cfg(any(target_os = "linux", windows))]
impl ActivationError {
    /// The `Io` refusal for `map_err`, naming its op.
    pub(crate) fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io { op, source }
    }

    /// The `Decode` refusal for `map_err`, naming its what.
    pub(crate) fn decode(what: &'static str) -> impl FnOnce(serde_json::Error) -> Self {
        move |source| Self::Decode { what, source }
    }
}

#[cfg(test)]
impl From<InstallationError> for String {
    fn from(error: InstallationError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, Error)]
#[error("package compatibility aliases are not exactly the allowed set for its inventory")]
pub struct CompatibilityAliasError;

#[cfg(test)]
impl From<ActivationError> for String {
    fn from(error: ActivationError) -> Self {
        error.to_string()
    }
}
