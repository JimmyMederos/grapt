//! Launcher, PATH, ACL, and permission verification errors.

use thiserror::Error;

use super::InstallationError;

#[derive(Debug, Error)]
pub enum LauncherError {
    #[error("{original}")]
    RecoverReceipt {
        original: Box<InstallationError>,
        #[source]
        verification: Box<InstallationError>,
    },
    #[error("{0}")]
    DecodePointer(&'static str),
    #[error("{0}")]
    EncodePointer(&'static str),
    #[error("fixed launcher cannot be refreshed: {:?}; {remedy}", source.kind())]
    Publish {
        remedy: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("active build wait failed: {:?}", .0.kind())]
    ActiveBuildWait(#[source] std::io::Error),
    // The launcher has historically printed the operating system diagnostic verbatim.
    #[error("{0}")]
    InspectLauncherPath(#[source] std::io::Error),
    #[error("fixed bundled launcher is not executable or is writable by other users")]
    UnsafeFixedBundledLauncherMode,
    #[error("fixed installation launcher differs from its receipt")]
    FixedLauncherDiffersReceipt,
    #[error("installation bootstrap receipt is malformed")]
    BootstrapReceiptMalformed(#[source] serde_json::Error),
    #[error("installation bootstrap is unreadable: {source_kind:?}", source_kind = .0.kind())]
    BootstrapUnreadable(#[source] std::io::Error),
    #[error("fixed installation launcher has no receipt")]
    MissingFixedLauncherReceipt,
    #[error("fixed installation launcher is unreadable: {source_kind:?}", source_kind = .0.kind())]
    FixedLauncherUnreadable(#[source] std::io::Error),
    #[error("active installation is missing its fixed launcher; activation refused")]
    ActiveMissingFixedLauncher,
    #[error("launcher partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    RemoveLauncherPartial(#[source] std::io::Error),
    #[error("launcher partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    LauncherPartialUnreadable(#[source] std::io::Error),
    #[error("{0}")]
    PreRename(&'static str),
    #[error("installation bootstrap receipt cannot be encoded")]
    EncodeBootstrapReceipt(#[source] serde_json::Error),
    #[error("fixed installation launcher cannot be published: {source_kind:?}", source_kind = .0.kind())]
    PublishFixedLauncher(#[source] std::io::Error),
    #[error("verified package has no CLI launcher")]
    MissingVerifiedCliLauncher,
    #[error("fixed launcher appeared during preparation; retry")]
    LauncherAppeared,
    #[error("fixed launcher has no directory")]
    MissingFixedLauncherDirectory,
    #[error("fixed launcher is unreadable: {source_kind:?}", source_kind = .0.kind())]
    FixedLauncherPathUnreadable(#[source] std::io::Error),
    #[error("launcher recovery receipt cannot be encoded")]
    EncodeLauncherRecoveryReceipt(#[source] serde_json::Error),
    #[error("HOME must name an absolute user directory for command installation")]
    MissingAbsoluteHome,
    #[error("installed command ownership record is malformed")]
    InstalledCommandOwnershipRecordMalformed(#[source] serde_json::Error),
    #[error("command ownership is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandOwnershipUnreadable(#[source] std::io::Error),
    #[error("installed command ownership does not match this user")]
    InstalledCommandOwnerMismatch,
    #[error("command alias cannot be read: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasRead(#[source] std::io::Error),
    #[error("command alias cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    InspectCommandAlias(#[source] std::io::Error),
    #[error("command directory or its user ancestors are writable by other users; remove group/other write access before installing commands")]
    CommandDirectoryUserAncestorsWritable,
    #[error("{path_display} already exists and is not this installation's command; choose another prefix or resolve the conflict", path_display = .path.display())]
    ConflictingCommand { path: std::path::PathBuf },
    #[error("command alias is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasUnreadable(#[source] std::io::Error),
    #[error("command ownership cannot be encoded")]
    EncodeCommandOwnership(#[source] serde_json::Error),
    #[error("command alias cannot be published: {source_kind:?}", source_kind = .0.kind())]
    PublishCommandAlias(#[source] std::io::Error),
    #[error("command link partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    RemoveCommandLinkPartial(#[source] std::io::Error),
    #[error("{path_display} is not a command link partial; remove it and retry", path_display = .path.display())]
    InvalidCommandLinkPartial { path: std::path::PathBuf },
    #[error("command link partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandLinkPartialUnreadable(#[source] std::io::Error),
    #[error("command link cannot be prepared: {source_kind:?}", source_kind = .0.kind())]
    PrepareCommandLink(#[source] std::io::Error),
    #[error("command link cannot be replaced: {source_kind:?}", source_kind = .0.kind())]
    ReplaceCommandLink(#[source] std::io::Error),
    #[error("owned command cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    RemoveOwnedCommand(#[source] std::io::Error),
    #[error("installation current must be a regular pointer file")]
    InvalidCurrentPointerFile,
    #[error("installation marker is unreadable: {source_kind:?}", source_kind = .0.kind())]
    MarkerUnreadable(#[source] std::io::Error),
    #[error("fixed shim has no directory")]
    MissingFixedShimDirectory,
    #[error("installation has no active build; install a local package first")]
    MissingActiveBuild,
    #[error("user installation route is unreadable: {source_kind:?}", source_kind = .0.kind())]
    InspectUserRoute(#[source] std::io::Error),
    #[error("installation prefix has no direct disk ancestor")]
    MissingDirectDiskAncestor,
    #[error("installation prefix must be inside LOCALAPPDATA")]
    PrefixOutsideLocalAppData,
    #[error("active build cannot start: {source_kind:?}", source_kind = .0.kind())]
    ActiveBuildStart(#[source] std::io::Error),
}

#[derive(Debug, Error)]
pub enum UserPathError {
    #[cfg(windows)]
    #[error("{0}")]
    WriteRegistry(#[source] windows_env::Error),
    #[error("PATH worker input exceeds its bound")]
    WorkerInputTooLarge,
    #[error("another Grapt USER Path writer is active: {0}")]
    WorkerLock(#[source] grapt_service::installation::PrefixError),
    #[error("USER Path changed concurrently; retry installation")]
    ConcurrentChange,
    #[error("PATH worker command directory is invalid")]
    WorkerDirectory,
    #[error("bundled launcher cannot be inspected: {:?}", .0.kind())]
    LauncherInspection(#[source] std::io::Error),
    #[error("USER Path write did not retain its exact registry type and bytes")]
    WriteMismatch,
    #[cfg(test)]
    #[error("native PATH worker is qualified by the snapshot/restore walk")]
    WorkerTestOnly,
    #[error("PATH worker input is malformed")]
    WorkerDecode(#[source] serde_json::Error),
    #[error("USER Path is outside its UTF-16 byte bound")]
    OutsideUtf16ByteBound,
    #[error("absent USER Path carries bytes")]
    AbsentCarriesBytes,
    #[error("USER Path is not terminated UTF-16")]
    UnterminatedUtf16,
    #[error("USER Path contains an embedded NUL")]
    EmbeddedNul,
    #[error("USER Path contains invalid UTF-16")]
    InvalidUtf16(#[source] std::string::FromUtf16Error),
    #[error("expanded USER Path segment exceeds its bound")]
    ExpandedSegmentExceedsBound,
    #[error("USER environment cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    OpenUserEnvironment(#[source] std::io::Error),
    #[error("System environment cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    OpenSystemEnvironment(#[source] std::io::Error),
    // The PATH worker forwards these operating system diagnostics verbatim.
    #[error("{0}")]
    WorkerIo(#[source] std::io::Error),
    #[error("{0} environment has a value above the registry read bound")]
    RegistryValueTooLarge(String),
    #[error("{scope} {name} is unreadable: {source_kind:?}", source_kind = .source.kind())]
    Unreadable {
        scope: String,
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{scope} {name} must be REG_SZ or REG_EXPAND_SZ; it was not changed")]
    InvalidRegistryStringType { scope: String, name: String },
    #[error("System Path contains an invalid variable name")]
    SystemContainsInvalidVariableName,
    #[error("System environment is unreadable: {source_kind:?}", source_kind = .0.kind())]
    SystemEnvironmentUnreadable(#[source] std::io::Error),
    #[error("System Windows directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    SystemWindowsDirectoryUnreadable(#[source] std::io::Error),
    #[error("System Path depends on a nested expandable System variable; use a literal System value before installation")]
    NestedExpandableSystemVariable,
    #[error("LOCALAPPDATA is not an absolute profile directory")]
    InvalidLocalAppDataPath,
    #[error("LOCALAPPDATA is not Unicode")]
    NonUnicodeLocalAppData,
    #[error("PATH worker cannot start: {source_kind:?}", source_kind = .0.kind())]
    WorkerStart(#[source] std::io::Error),
    #[error("PATH worker has no input pipe")]
    MissingWorkerInputPipe,
    #[error("PATH worker input cannot be encoded")]
    EncodeWorkerInput(#[source] serde_json::Error),
    #[error("USER Path worker refused the change; resolve its diagnostic and rerun installation")]
    WorkerRefusedChange,
    #[error("PATH worker could not be reaped within five seconds")]
    WorkerReapTimedOut(#[source] tokio::time::error::Elapsed),
    #[error(
        "USER Path worker exceeded 15 seconds; rerun installation to reconcile its recorded change"
    )]
    WorkerTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("USER Path ownership record is malformed")]
    OwnershipRecordMalformed(#[source] serde_json::Error),
    #[error("USER Path ownership is unreadable: {source_kind:?}", source_kind = .0.kind())]
    OwnershipUnreadable(#[source] std::io::Error),
    #[error("USER Path ownership does not match this installation")]
    OwnershipMismatch,
    #[error("USER Path ownership does not attest an added command directory")]
    UnattestedCommandDirectory,
    #[error("launcher directory cannot be represented as a USER Path entry")]
    UnrepresentableLauncherDirectory,
    #[error("launcher directory contains a percent sign that REG_EXPAND_SZ could expand; choose a prefix without percent signs")]
    LauncherDirectoryContainsPercentSign,
    #[error(
        "USER Path changed since interrupted installation; its owned intent requires inspection"
    )]
    ChangedSinceInterruptedInstallation,
    #[error("the command directory already occurs behind other USER Path entries that may shadow se or grapt; move that existing entry to the front and retry")]
    CommandDirectoryAlreadyOccursBehind,
    #[error("USER Path changed since interrupted installation; removal requires inspection")]
    ChangedBeforeRemoval,
    #[error("USER Path has duplicate owned entries; removal requires inspection")]
    DuplicateOwnedEntries,
    #[error("USER Path ownership cannot be encoded")]
    EncodeOwnership(#[source] serde_json::Error),
    #[error("expanded System Path directory exceeds its bound")]
    ExpandedSystemDirectoryExceedsBound,
    #[error("System Path contains an unresolved percent reference; repair it or use a fresh terminal before installation")]
    SystemContainsUnresolvedPercentReference,
    #[error("System Path contains an unknown environment variable; use a fresh terminal or repair it before installation")]
    SystemContainsUnknownEnvironmentVariable,
    #[error("System Path expansion exceeds its reference bound")]
    SystemExpansionExceedsReferenceBound,
    #[error("PATHEXT is not valid Unicode")]
    NonUnicodePathExt,
    #[error("PATHEXT exceeds its command-resolution bound")]
    PathExtExceedsCommandResolutionBound,
    #[error("PATHEXT exceeds 32 extensions")]
    TooManyPathExtExtensions,
    #[error("PATHEXT contains an unsupported command extension")]
    PathExtContainsUnsupportedCommandExtension,
    #[error("System Path exceeds 512 directories; command resolution refused")]
    SystemExceedsDirectories,
    #[error("System Path contains a relative directory that can shadow installed commands; repair it before installation")]
    RelativeSystemPathEntry,
    #[error("System Path shadows {0} before this installation's USER Path entry; remove or reorder that conflicting System Path command before retrying. System Path was not changed")]
    SystemPathShadowsCommand(String),
    #[error("System Path command resolution is unreadable: {source_kind:?}; installation refused", source_kind = .0.kind())]
    SystemCommandResolutionUnreadable(#[source] std::io::Error),
}

#[derive(Debug, Error)]
pub enum AclError {
    #[error("unrecognised account `{0}`")]
    UnrecognisedAccount(String),
    #[error("unrecognised rights `{token}`")]
    UnrecognisedRights {
        token: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("unrecognised rights `{0}`")]
    UnrecognisedRightsEntry(String),
    #[error("unrecognised label policy `{0}`")]
    UnrecognisedLabelPolicy(String),
    #[error("unrecognised access entry `({0})`")]
    UnrecognisedAccessEntry(String),
    #[error("unrecognised list flags `{0}`")]
    UnrecognisedListFlags(String),
    #[error("an access entry is not closed")]
    UnclosedAccessEntry,
    #[error("unrecognised text after the access entries `{0}`")]
    UnrecognisedTextAccessEntries(String),
    #[error("unrecognised descriptor text `{0}`")]
    UnrecognisedDescriptorText(String),
    #[error("descriptor part `{0}` is repeated or out of order")]
    DescriptorPartRepeatedOrOutOfOrder(String),
    #[error("the owner was not reported")]
    MissingOwner,
    #[error("icacls saved an unsafe relative name")]
    IcaclsSavedUnsafeRelativeName,
    #[error("icacls saved a noncanonical relative name")]
    IcaclsSavedNoncanonicalRelativeName,
    #[error("icacls saved inventory exceeds its byte or entry bound")]
    IcaclsInventoryTooLarge,
    #[error("icacls saved invalid UTF-16")]
    IcaclsInvalidUtf16(#[source] std::string::FromUtf16Error),
    #[error("icacls saved an incomplete or additional inventory")]
    IcaclsInventoryMismatch,
    #[error("icacls saved an unexpected security descriptor")]
    IcaclsSavedUnexpectedSecurityDescriptor,
    #[error("icacls saved duplicate names")]
    IcaclsSavedDuplicateNames,
    #[error("icacls did not save every inspected object")]
    IcaclsMissingInspectedObject,
    #[error("icacls saved objects outside the inspected tree")]
    IcaclsObjectsOutsideInspectedTree,
    #[error("SystemRoot is not an absolute path")]
    InvalidSystemRootPath,
}

/// The Windows permission check distinguishes unsafe and unverifiable paths.
#[derive(Debug, Error)]
pub enum InstallPermissionError {
    #[error("{0}; installation remains unchanged")]
    Unsafe(String),
    #[error("could not verify install permissions ({reason}); installation remains unchanged")]
    Unverifiable {
        reason: String,
        #[source]
        source: Option<Box<InstallationError>>,
    },
    #[cfg(windows)]
    #[error(
        "could not verify install permissions ({object}: {source}); installation remains unchanged"
    )]
    InspectObject {
        object: String,
        #[source]
        source: Box<InstallationError>,
    },
}

impl InstallPermissionError {
    #[cfg(test)]
    pub(crate) fn message(&self) -> String {
        self.to_string()
    }

    #[cfg(any(windows, test))]
    pub(in crate::installation) fn unverifiable(reason: String) -> Self {
        Self::Unverifiable {
            reason,
            source: None,
        }
    }

    #[cfg(windows)]
    pub(in crate::installation) fn read(source: InstallationError) -> Self {
        Self::Unverifiable {
            reason: source.to_string(),
            source: Some(Box::new(source)),
        }
    }
}

/// A Linux package its trusted release key does not vouch for.
#[cfg(target_os = "linux")]
#[derive(Debug, Error)]
pub enum ReleaseSignatureError {
    #[error(
        "this build's embedded Linux release key is malformed; install a correctly built release"
    )]
    MalformedEmbeddedKey,
    #[error("--release-key must be the 64 hexadecimal digits of an Ed25519 public key")]
    MalformedKey,
    #[error("--release-key differs from the release key embedded in this build")]
    KeyDiffersEmbedded,
    #[error("this build installs only releases signed with its embedded key, so --allow-unsigned is refused; obtain the signed release package")]
    UnsignedRefused,
    #[error("this build has no embedded release key; pass --release-key <public-key> for a signed package, or --allow-unsigned for a local build you trust")]
    NoTrustedKey,
    #[error("package has no release-manifest.sig; obtain the signed release package")]
    Missing,
    #[error("package signature does not match its manifest and the trusted release key; discard this package and download it again")]
    Invalid,
    #[error("signed package guide differs from its manifest; discard this package and download it again")]
    GuideDiffers,
    #[error("{0} release version is not three dotted numbers")]
    MalformedVersion(&'static str),
    #[error("signed release {candidate} is older than the installed {installed}; use grapt revert to return to the previous build")]
    Older {
        candidate: String,
        installed: String,
    },
    #[error("signed release {0} is a different build from the installed {0}; obtain a release with a newer version")]
    SameVersion(String),
}
