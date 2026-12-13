use thiserror::Error;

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
}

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

#[cfg(test)]
impl From<InstallationError> for String {
    fn from(error: InstallationError) -> Self {
        error.to_string()
    }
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

#[derive(Debug, Error)]
#[error("package compatibility aliases are not exactly the allowed set for its inventory")]
pub struct CompatibilityAliasError;

#[cfg(test)]
impl From<ActivationError> for String {
    fn from(error: ActivationError) -> Self {
        error.to_string()
    }
}
