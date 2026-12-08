use thiserror::Error;

/// A local installation operation was refused or failed.
#[derive(Debug, Error)]
pub enum InstallationError {
    #[cfg(any(target_os = "linux", windows))]
    #[error("{0}")]
    Retention(#[from] RetentionError),
    #[error(transparent)]
    InstallFile(#[from] InstallFileError),
    #[error(transparent)]
    Package(#[from] PackageError),
    #[error("{0}")]
    CompatibilityAliases(#[from] CompatibilityAliasError),
    #[error(transparent)]
    Activation(#[from] ActivationError),
    #[error(transparent)]
    Launcher(#[from] LauncherError),
    #[error(transparent)]
    Prune(#[from] PruneError),
    #[error(transparent)]
    UserPath(#[from] UserPathError),
    #[error(transparent)]
    Acl(#[from] AclError),
    #[error(transparent)]
    InstallCommand(#[from] InstallCommandError),
    #[cfg(windows)]
    #[error("{0}")]
    Permissions(#[from] InstallPermissionError),
    #[error("{0}")]
    Prefix(#[from] grapt_service::installation::PrefixError),
    #[error("{0}")]
    TerminalArguments(#[from] crate::command::terminal::TerminalArgumentError),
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
    InputParent,
    #[error("installation input cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    InputInspected(#[source] std::io::Error),
    #[error("installation input must be a regular file, not a link")]
    LinkedOrNonregularInput,
    #[error("installation input cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    InputOpened(#[source] std::io::Error),
    #[error("installation input cannot be identified: {source_kind:?}", source_kind = .0.kind())]
    InputIdentified(#[source] std::io::Error),
    #[error("installation input changed while it was opened")]
    InputChangedWhileOpened,
    #[error("installation input cannot be read: {source_kind:?}", source_kind = .0.kind())]
    InputRead(#[source] std::io::Error),
    #[error("installation input exceeds its byte bound")]
    InputTooLarge,
    #[error("installation directory exceeds its component bound")]
    DirectoryExceedsComponentBound,
    #[error("installation directory cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    DirectoryInspected(#[source] std::io::Error),
    #[error("installation directory must be a real directory, not a link")]
    LinkedInstallerDirectory,
    #[error("installation directory has no path")]
    DirectoryPath,
    #[error("installation directory cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    DirectoryOpened(#[source] std::io::Error),
    #[error("installation directory cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    DirectorySynced(#[source] std::io::Error),
    #[error("installation record has no parent")]
    RecordParent,
    #[error("installation record cannot be created: {source_kind:?}", source_kind = .0.kind())]
    RecordCreated(#[source] std::io::Error),
    #[error("installation record cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    RecordSynced(#[source] std::io::Error),
    #[error("installation record has no name")]
    RecordName,
    #[error("installation temporary cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    TemporaryRemoved(#[source] std::io::Error),
    #[error("installation temporary is not a regular file")]
    UnsafeTemporaryFile,
    #[error("installation temporary is unreadable: {source_kind:?}", source_kind = .0.kind())]
    TemporaryUnreadable(#[source] std::io::Error),
    #[error("installation record cannot be replaced: {source_kind:?}", source_kind = .0.kind())]
    RecordReplaced(#[source] std::io::Error),
    #[error("installation directory requires a bounded absolute disk path")]
    DirectoryRequiresBoundedAbsoluteDisk,
    #[error("installation directory is not a direct disk route")]
    DirectoryDirectDiskRoute,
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
    VerifiedInputIdentified(#[source] std::io::Error),
    #[error("verified directory cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    VerifiedDirectoryOpened(#[source] std::io::Error),
    #[error("verified directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedDirectoryUnreadable(#[source] std::io::Error),
    #[error("verified input is unreadable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputUnreadable(#[source] std::io::Error),
    #[error("verified installation input changed before activation")]
    VerifiedInputChangedBeforeActivation,
    #[error("package record cannot be read: {source_kind:?}", source_kind = .0.kind())]
    PackageRecordRead(#[source] std::io::Error),
    #[error("package record exceeds its byte bound")]
    PackageRecordExceedsByteBound,
    #[error("verified input identity is unavailable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputIdentityUnavailable(#[source] std::io::Error),
    #[error("verified input handle is unavailable: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputHandleUnavailable(#[source] std::io::Error),
    #[error("verified installation input changed while retaining identity")]
    VerifiedInputChangedWhileRetaining,
    #[error("verified input cannot be rechecked: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputRechecked(#[source] std::io::Error),
    #[error("verified input identity cannot be rechecked: {source_kind:?}", source_kind = .0.kind())]
    VerifiedInputIdentityRechecked(#[source] std::io::Error),
    #[error("package record bound overflows")]
    PackageRecordBoundOverflows,
}

#[derive(Debug, Error)]
pub enum PackageError {
    #[error("StateEngine payload path is absent")]
    MissingPayloadPath,
    #[error("bundled StateEngine wait failed: {:?}", .0.kind())]
    BundledWait(#[source] std::io::Error),
    #[error("package does not declare the complete shipped binary set")]
    IncompleteBinarySet,
    #[error("package byte count overflow")]
    ByteCountOverflow,
    #[error("package binary size is outside its bound")]
    BinarySizeOutsideBound,
    #[error("plugin asset count exceeds its bound")]
    PluginAssetCountExceedsBound,
    #[error("plugin asset size exceeds its bound")]
    PluginAssetSizeExceedsBound,
    #[error("package exceeds its total byte bound")]
    PackageTooLarge,
    #[error("package binaries disagree on build identity or digests")]
    InconsistentBuildIdentity,
    #[error("package publisher or signing claim is malformed")]
    InvalidSigningClaim,
    #[error("package publisher verification requires Windows")]
    PublisherVerificationRequiresWindows,
    #[error("package signing claim cannot be verified")]
    UnverifiedSigningClaim,
    #[error("package binary differs from its digest, size or executable mode")]
    UnverifiedBinary,
    #[error("package build receipt has an unsafe location")]
    UnsafeBuildReceiptPath,
    #[error("package binaries disagree on their build receipt digest")]
    InconsistentReceiptDigest,
    #[error("package must carry one common build receipt")]
    MissingCommonBuildReceipt,
    #[error("package build receipt is malformed")]
    BuildReceiptMalformed(#[source] serde_json::Error),
    #[error("package build receipt does not attest these inputs")]
    UnattestedBuildInputs,
    #[error("package receipt has no build command for a binary")]
    MissingBinaryBuildCommand,
    #[error("package build receipt does not attest each binary")]
    UnattestedBinary,
    #[error("included plugin runtime has no asset inventory")]
    MissingPluginAssetInventory,
    #[error("plugin runtime asset count is outside its bound")]
    PluginInventoryLimit,
    #[error("included plugin runtime is missing a required package asset")]
    MissingRequiredPluginAsset,
    #[error("plugin runtime asset is outside its package directory")]
    PluginRuntimeAssetOutsideDirectory,
    #[error("plugin asset digest is malformed")]
    PluginAssetDigestMalformed,
    #[error("plugin asset size is malformed")]
    PluginAssetSizeMalformed,
    #[error("plugin runtime asset differs from its attestation")]
    PluginRuntimeAssetDiffersAttestation,
    #[error("package plugin-runtime status is unsupported")]
    PluginRuntimeStatusUnsupported,
    #[error("package input has an unsafe relative path")]
    InputUnsafeRelativePath,
    #[error("package input path exceeds its nesting bound")]
    InputPathExceedsNestingBound,
    #[error("package mode cannot be read: {source_kind:?}", source_kind = .0.kind())]
    ModeRead(#[source] std::io::Error),
    #[error("package input cannot be read: {source_kind:?}", source_kind = .0.kind())]
    InputRead(#[source] std::io::Error),
    #[error("package input exceeds its byte bound")]
    InputTooLarge,
    #[error("release-manifest.json is malformed")]
    ReleaseManifestJsonMalformed(#[source] serde_json::Error),
    #[error("package schema, platform or build identity is unsupported")]
    SchemaPlatformBuildIdentityUnsupported,
    #[error("package guide is unreadable: {source_kind:?}", source_kind = .0.kind())]
    GuideUnreadable(#[source] std::io::Error),
    #[error("verified bundled resource inventory changed before activation")]
    VerifiedBundledResourceInventoryChanged,
    #[error("verified bundled resource mode changed before activation")]
    VerifiedBundledResourceModeChanged,
    #[error("verified bundled resource changed before activation")]
    VerifiedBundledResourceChangedBefore,
    #[error("prune remaining input is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PruneRemainingInputUnreadable(#[source] std::io::Error),
    #[error("prune remaining input differs from its manifest at {0}")]
    PruneRemainingInputDiffersManifest(String),
    #[error("prune manifest is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PruneManifestUnreadable(#[source] std::io::Error),
    #[error("prune manifest is malformed")]
    PruneManifestMalformed(#[source] serde_json::Error),
    #[error("prune manifest does not identify this package")]
    PruneManifestIdentity,
    #[error("prune manifest declares unknown compatibility aliases")]
    PruneManifestAliases(#[source] CompatibilityAliasError),
    #[error("prune manifest has an invalid binary declaration")]
    PruneManifestInvalidBinaryDeclaration,
    #[error("prune manifest has an invalid receipt path")]
    PruneManifestInvalidReceiptPath,
    #[error("prune manifest must identify one build receipt")]
    MissingPruneManifestReceipt,
    #[error("prune manifest has no compatibility alias target")]
    PruneManifestCompatibilityAliasTarget,
    #[error("prune manifest has no plugin inventory")]
    PruneManifestPluginInventory,
    #[error("prune manifest asset count exceeds its bound")]
    PruneManifestAssetCountExceeds,
    #[error("prune manifest has an invalid asset declaration")]
    PruneManifestInvalidAssetDeclaration,
    #[error("prune manifest has an unsupported plugin inventory")]
    PruneManifestUnsupportedPluginInventory,
    #[error("installed package manifest is malformed")]
    InstalledManifestMalformed(#[source] serde_json::Error),
    #[error("package StateEngine status is unsupported")]
    StateEngineStatusUnsupported,
    #[error("StateEngine asset count is outside its bound")]
    StateEngineAssetCountOutsideBound,
    #[error("StateEngine asset size exceeds its bound")]
    StateEngineAssetSizeExceedsBound,
    #[error("StateEngine payload exceeds its total byte bound")]
    StateEnginePayloadExceedsTotalByte,
    #[error("StateEngine asset has an unsafe path")]
    StateEngineAssetUnsafePath,
    #[error("StateEngine asset is outside its package directory")]
    StateEngineAssetOutsideDirectory,
    #[error("StateEngine resource tree exceeds its nesting bound")]
    StateEngineResourceTreeExceedsNesting,
    #[error("StateEngine directory cannot be read: {source_kind:?}", source_kind = .0.kind())]
    StateEngineDirectoryRead(#[source] std::io::Error),
    #[error("StateEngine resource tree exceeds its entry bound")]
    StateEngineResourceTreeExceedsEntry,
    #[error("StateEngine entry cannot be read: {source_kind:?}", source_kind = .0.kind())]
    StateEngineEntryRead(#[source] std::io::Error),
    #[error("StateEngine type cannot be read: {source_kind:?}", source_kind = .0.kind())]
    StateEngineTypeRead(#[source] std::io::Error),
    #[error("StateEngine inventory escaped its package")]
    StateEngineInventoryEscaped(#[source] std::path::StripPrefixError),
    #[error("StateEngine resource tree contains a nonregular entry")]
    StateEngineResourceTreeContainsNonregular,
    #[error("StateEngine entry is absent")]
    StateEngineEntryAbsent,
    #[error("StateEngine payload manifest is missing or ambiguous")]
    StateEnginePayloadManifestMissingAmbiguous,
    #[error("StateEngine manifest differs from its attestation")]
    StateEngineManifestDiffersAttestation,
    #[error("StateEngine payload manifest is malformed")]
    StateEnginePayloadManifestMalformed(#[source] serde_json::Error),
    #[error("StateEngine payload and package identities disagree")]
    StateEnginePayloadIdentitiesDisagree,
    #[error("StateEngine payload has no file inventory")]
    StateEnginePayloadFileInventory,
    #[error("StateEngine payload and package inventories disagree")]
    StateEnginePayloadInventoriesDisagree,
    #[error("StateEngine resource tree contains unlisted or missing files")]
    StateEngineResourceTreeContainsUnlisted,
    #[error("StateEngine legal notice is absent")]
    StateEngineLegalNoticeAbsent,
    #[error("StateEngine Node license is absent")]
    StateEngineNodeLicenseAbsent,
    #[error("StateEngine runtime or legal notice is missing from its inventory")]
    StateEngineRuntimeLegalNoticeMissing,
    #[error("StateEngine resource prefix is malformed")]
    StateEngineResourcePrefixMalformed,
    #[error("StateEngine payload and package file attestations disagree")]
    StateEnginePayloadFileAttestationsDisagree,
    #[error("StateEngine resource digest is malformed")]
    StateEngineResourceDigestMalformed,
    #[error("StateEngine resource size is malformed")]
    StateEngineResourceSizeMalformed,
    #[error("StateEngine resource differs from its digest, size or executable mode")]
    StateEngineResourceDiffersDigestSize,
    #[error("prune StateEngine digest is malformed")]
    PruneStateEngineDigestMalformed,
    #[error("prune StateEngine size is malformed")]
    PruneStateEngineSizeMalformed,
    #[error("this build does not include StateEngine")]
    BuildIncludeStateEngine,
    #[error("bundled StateEngine target is unsupported")]
    BundledStateEngineTargetUnsupported,
    #[error("bundled StateEngine entry is absent")]
    BundledStateEngineEntryAbsent,
    #[error("bundled StateEngine entry is not an attested resource")]
    BundledStateEngineEntryAttestedResource,
    #[error("bundled StateEngine requires a native Windows entry")]
    BundledStateEngineRequiresNativeWindows,
    #[error("bundled command exceeds 256 arguments or 256 KiB; use its file or stdin input")]
    BundledCommandExceedsArgumentsKiB,
    #[error("launcher cannot be located: {source_kind:?}", source_kind = .0.kind())]
    LauncherLocated(#[source] std::io::Error),
    #[error("interrupt listener cannot start: {source_kind:?}", source_kind = .0.kind())]
    InterruptListenerStart(#[source] std::io::Error),
    #[error("bundled StateEngine cannot start: {source_kind:?}", source_kind = .0.kind())]
    BundledStateEngineStart(#[source] std::io::Error),
    #[error("bundled launcher has no installation prefix")]
    BundledLauncherInstallationPrefix,
    #[error("bundled launcher ownership is unreadable: {source_kind:?}", source_kind = .0.kind())]
    BundledLauncherOwnershipUnreadable(#[source] std::io::Error),
    #[error("launcher has no package directory")]
    LauncherDirectory,
    #[error("LOCALAPPDATA is unknown")]
    LocalAppDataUnknown,
    #[error("installation has no active build")]
    InstallationActiveBuild,
    #[error("installed package does not declare one known binary inventory")]
    InstalledDeclareOneKnownBinary,
    #[error("package signature verifier output exceeds its bound")]
    SignatureVerifierOutputExceedsBound,
    #[error("package signature verifier returned malformed output")]
    SignatureVerifierReturnedMalformedOutput(#[source] serde_json::Error),
    #[error("package signature is not Valid ({0}); obtain a valid signed package or an explicitly unsigned local package")]
    SignatureValid(String),
    #[error("signed package binary differs from its attested bytes")]
    SignedBinaryDiffersAttestedBytes,
    #[error("package signature signer differs from its declared publisher; obtain a package from the declared publisher")]
    SignatureSignerDiffersDeclaredPublisher,
}

#[derive(Debug, Error)]
pub enum ActivationError {
    #[error("installation record is unreadable: {source_kind:?}", source_kind = .0.kind())]
    RecordUnreadable(#[source] std::io::Error),
    #[error("installation current must be a version symlink")]
    CurrentVersionSymlink,
    #[error("installation current is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CurrentUnreadable(#[source] std::io::Error),
    #[error("installation current cannot be read: {source_kind:?}", source_kind = .0.kind())]
    CurrentRead(#[source] std::io::Error),
    #[error("installation current names an invalid version")]
    CurrentNamesInvalidVersion,
    #[error("installation current is outside its version directory")]
    CurrentOutsideVersionDirectory,
    #[error("installation state is malformed")]
    StateMalformed(#[source] serde_json::Error),
    #[error("installation state names an invalid version")]
    StateNamesInvalidVersion,
    #[error("installation state disagrees with its current version")]
    StateDisagreesCurrentVersion,
    #[error("installation state disagrees with its intent predecessor")]
    StateDisagreesIntentPredecessor,
    #[error("installation record cannot be encoded")]
    RecordEncoded(#[source] serde_json::Error),
    #[error("installation history must be a regular file")]
    HistoryRegularFile,
    #[error("installation history is unreadable: {source_kind:?}", source_kind = .0.kind())]
    HistoryUnreadable(#[source] std::io::Error),
    #[error("installation history is full; archive history.jsonl before retrying")]
    HistoryFull,
    #[error("installation history cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    HistoryOpened(#[source] std::io::Error),
    #[error("installation history cannot be identified: {source_kind:?}", source_kind = .0.kind())]
    HistoryIdentified(#[source] std::io::Error),
    #[error("installation history cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    HistorySynced(#[source] std::io::Error),
    #[error("installation intent cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    IntentRemoved(#[source] std::io::Error),
    #[error("installation intent is malformed")]
    IntentMalformed(#[source] serde_json::Error),
    #[error("installation intent names an invalid transition")]
    IntentNamesInvalidTransition,
    #[error("installation history is not UTF-8")]
    HistoryUtf(#[source] std::str::Utf8Error),
    #[error("installation history has an invalid record bound")]
    HistoryInvalidRecordBound,
    #[error("installation history is malformed")]
    HistoryMalformed(#[source] serde_json::Error),
    #[error("installation history names an invalid activation")]
    HistoryNamesInvalidActivation,
    #[error("installation current disagrees with both sides of its intent")]
    CurrentDisagreesBothSidesIntent,
    #[error("active installation changed during verification; retry")]
    ActiveChangedDuringVerification,
    #[error("installation target identity is invalid")]
    TargetIdentityInvalid,
    #[error("installation history is nonregular or full; archive history.jsonl before retrying")]
    HistoryNonregularFull,
    #[error("installation pointer temporary cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    PointerTemporaryRemoved(#[source] std::io::Error),
    #[error("installation pointer temporary is not a symlink")]
    PointerTemporarySymlink,
    #[error("installation pointer temporary is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PointerTemporaryUnreadable(#[source] std::io::Error),
    #[error("installation pointer cannot be created: {source_kind:?}", source_kind = .0.kind())]
    PointerCreated(#[source] std::io::Error),
    #[error("installation pointer cannot be switched: {source_kind:?}", source_kind = .0.kind())]
    PointerSwitched(#[source] std::io::Error),
    #[error("staging directory has no parent")]
    StagingDirectoryParent,
    #[error("staging directory cannot be created: {source_kind:?}", source_kind = .0.kind())]
    StagingDirectoryCreated(#[source] std::io::Error),
    #[error("installation partial exceeds its directory bound")]
    PartialExceedsDirectoryBound,
    #[error("partial cannot be read: {source_kind:?}", source_kind = .0.kind())]
    PartialRead(#[source] std::io::Error),
    #[error("partial entry cannot be read: {source_kind:?}", source_kind = .0.kind())]
    PartialEntryRead(#[source] std::io::Error),
    #[error("partial exceeds its entry bound")]
    PartialExceedsEntryBound,
    #[error("partial type cannot be read: {source_kind:?}", source_kind = .0.kind())]
    PartialTypeRead(#[source] std::io::Error),
    #[error("partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    PartialRemoved(#[source] std::io::Error),
    #[error("installation partial contains a nonregular input")]
    PartialContainsNonregularInput,
    #[error("partial directory cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    PartialDirectoryRemoved(#[source] std::io::Error),
    #[error("staging file has no parent")]
    StagingFileParent,
    #[error("staging file cannot be created: {source_kind:?}", source_kind = .0.kind())]
    StagingFileCreated(#[source] std::io::Error),
    #[error("package copy failed: {source_kind:?}", source_kind = .0.kind())]
    PackageCopy(#[source] std::io::Error),
    #[error("package input grew during copying")]
    PackageInputGrewDuringCopying,
    #[error("staging write failed: {source_kind:?}", source_kind = .0.kind())]
    StagingWrite(#[source] std::io::Error),
    #[error("verified package input changed during copying")]
    VerifiedPackageInputChangedDuring,
    #[error("staging mode cannot be set: {source_kind:?}", source_kind = .0.kind())]
    StagingModeSet(#[source] std::io::Error),
    #[error("staging file cannot be synced: {source_kind:?}", source_kind = .0.kind())]
    StagingFileSynced(#[source] std::io::Error),
    #[error("installation prefix is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PrefixUnreadable(#[source] std::io::Error),
    #[error("installed identity has a different manifest")]
    InstalledIdentityDifferentManifest,
    #[error("installed version is unreadable: {source_kind:?}", source_kind = .0.kind())]
    InstalledVersionUnreadable(#[source] std::io::Error),
    #[error("installation partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PartialUnreadable(#[source] std::io::Error),
    #[error("verified version cannot be published: {source_kind:?}", source_kind = .0.kind())]
    VerifiedVersionPublished(#[source] std::io::Error),
    #[error("staging directory nesting exceeds its bound")]
    StagingDirectoryNestingExceedsBound,
    #[error("staging cannot be read: {source_kind:?}", source_kind = .0.kind())]
    StagingRead(#[source] std::io::Error),
    #[error("staging entry cannot be read: {source_kind:?}", source_kind = .0.kind())]
    StagingEntryRead(#[source] std::io::Error),
    #[error("staging exceeds its entry bound")]
    StagingExceedsEntryBound,
    #[error("staging type unreadable: {source_kind:?}", source_kind = .0.kind())]
    StagingTypeUnreadable(#[source] std::io::Error),
    #[error("verified package has no compatibility alias target")]
    VerifiedPackageCompatibilityAliasTarget,
    #[error("compatibility alias partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    CompatibilityAliasPartialRemoved(#[source] std::io::Error),
    #[error("compatibility alias partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CompatibilityAliasPartialUnreadable(#[source] std::io::Error),
    #[error("compatibility alias cannot be published: {source_kind:?}", source_kind = .0.kind())]
    CompatibilityAliasPublished(#[source] std::io::Error),
    #[error("compatibility alias is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CompatibilityAliasUnreadable(#[source] std::io::Error),
    #[error("compatibility alias {0} differs from its signed target; remove it and retry")]
    CompatibilityAliasDiffersSignedTarget(String),
    #[error("installer progress cannot start: {source_kind:?}", source_kind = .0.kind())]
    InstallerProgressStart(#[source] std::io::Error),
    #[error("installation binary cannot be located: {source_kind:?}", source_kind = .0.kind())]
    BinaryLocated(#[source] std::io::Error),
    #[error("installation has no active version")]
    ActiveVersion,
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
    #[error("{0}")]
    Failure(#[source] std::io::Error),
    #[error("fixed bundled launcher is not executable or is writable by other users")]
    FixedBundledLauncherExecutableWritable,
    #[error("fixed installation launcher differs from its receipt")]
    FixedLauncherDiffersReceipt,
    #[error("installation bootstrap receipt is malformed")]
    BootstrapReceiptMalformed(#[source] serde_json::Error),
    #[error("installation bootstrap is unreadable: {source_kind:?}", source_kind = .0.kind())]
    BootstrapUnreadable(#[source] std::io::Error),
    #[error("fixed installation launcher has no receipt")]
    FixedLauncherReceipt,
    #[error("fixed installation launcher is unreadable: {source_kind:?}", source_kind = .0.kind())]
    FixedLauncherUnreadable(#[source] std::io::Error),
    #[error("active installation is missing its fixed launcher; activation refused")]
    ActiveMissingFixedLauncher,
    #[error("launcher partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    LauncherPartialRemoved(#[source] std::io::Error),
    #[error("launcher partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    LauncherPartialUnreadable(#[source] std::io::Error),
    #[error("{0}")]
    PreRename(&'static str),
    #[error("installation bootstrap receipt cannot be encoded")]
    EncodeBootstrapReceipt(#[source] serde_json::Error),
    #[error("fixed installation launcher cannot be published: {source_kind:?}", source_kind = .0.kind())]
    FixedLauncherPublished(#[source] std::io::Error),
    #[error("verified package has no CLI launcher")]
    MissingVerifiedCliLauncher,
    #[error("fixed launcher appeared during preparation; retry")]
    LauncherAppeared,
    #[error("fixed launcher has no directory")]
    FixedLauncherDirectory,
    #[error("fixed launcher is unreadable: {source_kind:?}", source_kind = .0.kind())]
    FixedLauncherUnreadableSource(#[source] std::io::Error),
    #[error("launcher recovery receipt cannot be encoded")]
    LauncherRecoveryReceiptEncoded(#[source] serde_json::Error),
    #[error("HOME must name an absolute user directory for command installation")]
    MissingAbsoluteHome,
    #[error("installed command ownership record is malformed")]
    InstalledCommandOwnershipRecordMalformed(#[source] serde_json::Error),
    #[error("command ownership is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandOwnershipUnreadable(#[source] std::io::Error),
    #[error("installed command ownership does not match this user")]
    InstalledCommandOwnershipMatchUser,
    #[error("command alias cannot be read: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasRead(#[source] std::io::Error),
    #[error("command alias cannot be inspected: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasInspected(#[source] std::io::Error),
    #[error("command directory or its user ancestors are writable by other users; remove group/other write access before installing commands")]
    CommandDirectoryUserAncestorsWritable,
    #[error("{path_display} already exists and is not this installation's command; choose another prefix or resolve the conflict", path_display = .path.display())]
    AlreadyExistsSCommand { path: std::path::PathBuf },
    #[error("command alias is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasUnreadable(#[source] std::io::Error),
    #[error("command ownership cannot be encoded")]
    CommandOwnershipEncoded(#[source] serde_json::Error),
    #[error("command alias cannot be published: {source_kind:?}", source_kind = .0.kind())]
    CommandAliasPublished(#[source] std::io::Error),
    #[error("command link partial cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    CommandLinkPartialRemoved(#[source] std::io::Error),
    #[error("{path_display} is not a command link partial; remove it and retry", path_display = .path.display())]
    CommandLinkPartial { path: std::path::PathBuf },
    #[error("command link partial is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CommandLinkPartialUnreadable(#[source] std::io::Error),
    #[error("command link cannot be prepared: {source_kind:?}", source_kind = .0.kind())]
    CommandLinkPrepared(#[source] std::io::Error),
    #[error("command link cannot be replaced: {source_kind:?}", source_kind = .0.kind())]
    CommandLinkReplaced(#[source] std::io::Error),
    #[error("owned command cannot be removed: {source_kind:?}", source_kind = .0.kind())]
    OwnedCommandRemoved(#[source] std::io::Error),
    #[error("installation current must be a regular pointer file")]
    CurrentRegularPointerFile,
    #[error("installation current is unreadable: {source_kind:?}", source_kind = .0.kind())]
    CurrentUnreadable(#[source] std::io::Error),
    #[error("installation marker is unreadable: {source_kind:?}", source_kind = .0.kind())]
    MarkerUnreadable(#[source] std::io::Error),
    #[error("fixed shim has no directory")]
    FixedShimDirectory,
    #[error("installation has no active build; install a local package first")]
    ActiveBuild,
    #[error("user installation route is unreadable: {source_kind:?}", source_kind = .0.kind())]
    InspectUserRoute(#[source] std::io::Error),
    #[error("installation prefix has no direct disk ancestor")]
    PrefixDirectDiskAncestor,
    #[error("installation prefix is unreadable: {source_kind:?}", source_kind = .0.kind())]
    PrefixUnreadable(#[source] std::io::Error),
    #[error("installation prefix cannot be resolved: {source_kind:?}", source_kind = .0.kind())]
    PrefixResolved(#[source] std::io::Error),
    #[error("installation prefix must be inside LOCALAPPDATA")]
    PrefixInsideLocalAppData,
    #[error("interrupt listener cannot start: {source_kind:?}", source_kind = .0.kind())]
    InterruptListenerStart(#[source] std::io::Error),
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
    VersionNameUtf,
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
    #[error("prune installation has no current build")]
    InstallationCurrentBuild,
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
    QuarantineInspected(#[source] std::io::Error),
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
    DirectoryParent,
    #[error("installation has no current build")]
    InstallationCurrentBuildEntry,
    #[error("old-version byte count overflows")]
    OldVersionByteCountOverflows,
    #[error("prune entry has no parent")]
    EntryParent,
    #[error("prune entry {path} cannot be inspected: {source_kind:?}", source_kind = .source.kind())]
    EntryInspected {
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
    EntryInspectedEntry,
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
    #[error("LOCALAPPDATA is unknown")]
    MissingLocalAppData,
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
    OutsideUtfByteBound,
    #[error("absent USER Path carries bytes")]
    AbsentCarriesBytes,
    #[error("USER Path is not terminated UTF-16")]
    TerminatedUtf,
    #[error("USER Path contains an embedded NUL")]
    ContainsEmbeddedNUL,
    #[error("USER Path contains invalid UTF-16")]
    ContainsInvalidUtf(#[source] std::string::FromUtf16Error),
    #[error("expanded USER Path segment exceeds its bound")]
    ExpandedSegmentExceedsBound,
    #[error("USER environment cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    EnvironmentOpened(#[source] std::io::Error),
    #[error("System environment cannot be opened: {source_kind:?}", source_kind = .0.kind())]
    SystemEnvironmentOpened(#[source] std::io::Error),
    #[error("{0}")]
    Failure(#[source] std::io::Error),
    #[error("{0} environment has a value above the registry read bound")]
    EnvironmentValueAboveRegistryRead(String),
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
    SystemDependsNestedExpandableSystem,
    #[error("LOCALAPPDATA is not an absolute profile directory")]
    LocalAppDataAbsoluteProfileDirectory,
    #[error("LOCALAPPDATA is not Unicode")]
    LocalAppDataUnicode,
    #[error("PATH worker cannot start: {source_kind:?}", source_kind = .0.kind())]
    WorkerStart(#[source] std::io::Error),
    #[error("PATH worker has no input pipe")]
    WorkerInputPipe,
    #[error("PATH worker input cannot be encoded")]
    WorkerInputEncoded(#[source] serde_json::Error),
    #[error("USER Path worker refused the change; resolve its diagnostic and rerun installation")]
    WorkerRefusedChange,
    #[error("PATH worker could not be reaped within five seconds")]
    WorkerReapedWithinFiveSeconds(#[source] tokio::time::error::Elapsed),
    #[error(
        "USER Path worker exceeded 15 seconds; rerun installation to reconcile its recorded change"
    )]
    WorkerSeconds(#[source] tokio::time::error::Elapsed),
    #[error("USER Path ownership record is malformed")]
    OwnershipRecordMalformed(#[source] serde_json::Error),
    #[error("USER Path ownership is unreadable: {source_kind:?}", source_kind = .0.kind())]
    OwnershipUnreadable(#[source] std::io::Error),
    #[error("USER Path ownership does not match this installation")]
    OwnershipMatchInstallation,
    #[error("USER Path ownership does not attest an added command directory")]
    OwnershipAttestAddedCommandDirectory,
    #[error("launcher directory cannot be represented as a USER Path entry")]
    LauncherDirectoryRepresentedAsEntry,
    #[error("launcher directory contains a percent sign that REG_EXPAND_SZ could expand; choose a prefix without percent signs")]
    LauncherDirectoryContainsPercentSign,
    #[error(
        "USER Path changed since interrupted installation; its owned intent requires inspection"
    )]
    ChangedSinceInterruptedInstallation,
    #[error("the command directory already occurs behind other USER Path entries that may shadow se or grapt; move that existing entry to the front and retry")]
    CommandDirectoryAlreadyOccursBehind,
    #[error("USER Path changed since interrupted installation; removal requires inspection")]
    ChangedSinceInterruptedInstallationEntry,
    #[error("USER Path has duplicate owned entries; removal requires inspection")]
    DuplicateOwnedEntries,
    #[error("USER Path ownership cannot be encoded")]
    OwnershipEncoded(#[source] serde_json::Error),
    #[error("expanded System Path directory exceeds its bound")]
    ExpandedSystemDirectoryExceedsBound,
    #[error("System Path contains an unresolved percent reference; repair it or use a fresh terminal before installation")]
    SystemContainsUnresolvedPercentReference,
    #[error("System Path contains an unknown environment variable; use a fresh terminal or repair it before installation")]
    SystemContainsUnknownEnvironmentVariable,
    #[error("System Path expansion exceeds its reference bound")]
    SystemExpansionExceedsReferenceBound,
    #[error("PATHEXT is not valid Unicode")]
    PathExtValidUnicode,
    #[error("PATHEXT exceeds its command-resolution bound")]
    PathExtExceedsCommandResolutionBound,
    #[error("PATHEXT exceeds 32 extensions")]
    PathExtExceedsExtensions,
    #[error("PATHEXT contains an unsupported command extension")]
    PathExtContainsUnsupportedCommandExtension,
    #[error("System Path exceeds 512 directories; command resolution refused")]
    SystemExceedsDirectories,
    #[error("System Path contains a relative directory that can shadow installed commands; repair it before installation")]
    SystemContainsRelativeDirectoryThat,
    #[error("System Path shadows {0} before this installation's USER Path entry; remove or reorder that conflicting System Path command before retrying. System Path was not changed")]
    SystemShadowsBeforeInstallationS(String),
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
    AccessEntryClosed,
    #[error("unrecognised text after the access entries `{0}`")]
    UnrecognisedTextAccessEntries(String),
    #[error("unrecognised descriptor text `{0}`")]
    UnrecognisedDescriptorText(String),
    #[error("descriptor part `{0}` is repeated or out of order")]
    DescriptorPartRepeatedOutOrder(String),
    #[error("the owner was not reported")]
    OwnerReported,
    #[error("icacls saved an unsafe relative name")]
    IcaclsSavedUnsafeRelativeName,
    #[error("icacls saved a noncanonical relative name")]
    IcaclsSavedNoncanonicalRelativeName,
    #[error("icacls saved inventory exceeds its byte or entry bound")]
    IcaclsSavedInventoryExceedsByte,
    #[error("icacls saved invalid UTF-16")]
    IcaclsSavedInvalidUtf(#[source] std::string::FromUtf16Error),
    #[error("icacls saved an incomplete or additional inventory")]
    IcaclsSavedIncompleteAdditionalInventory,
    #[error("icacls saved an unexpected security descriptor")]
    IcaclsSavedUnexpectedSecurityDescriptor,
    #[error("icacls saved duplicate names")]
    IcaclsSavedDuplicateNames,
    #[error("icacls did not save every inspected object")]
    IcaclsDidSaveEveryInspected,
    #[error("icacls saved objects outside the inspected tree")]
    IcaclsSavedObjectsOutsideInspected,
    #[error("SystemRoot is not an absolute path")]
    SystemRootAbsolutePath,
}

#[derive(Debug, Error)]
pub enum InstallCommandError {
    #[error("installation has no previous build to revert to")]
    MissingPredecessor,
    #[error("installation binary cannot be located: {source_kind:?}", source_kind = .0.kind())]
    BinaryLocated(#[source] std::io::Error),
    #[error("no user installation directory is known; name LOCALAPPDATA")]
    UserDirectoryKnown,
    #[error("no user installation directory is known; name --prefix")]
    UserDirectoryKnownEntry,
    #[error("installation directory cannot be created: {source_kind:?}", source_kind = .0.kind())]
    DirectoryCreated(#[source] std::io::Error),
    #[error("installation directory is unreadable: {source_kind:?}", source_kind = .0.kind())]
    DirectoryUnreadable(#[source] std::io::Error),
    #[error("{0}")]
    Usage(&'static str),
    #[error("current directory unreadable: {source_kind:?}", source_kind = .0.kind())]
    CurrentDirectoryUnreadable(#[source] std::io::Error),
    #[error("LOCALAPPDATA is unknown; installation remains unchanged")]
    LocalAppDataUnknown,
    #[error("installation prefix cannot be resolved: {source_kind:?}", source_kind = .0.kind())]
    PrefixResolved(#[source] std::io::Error),
    #[error("installation has no current build")]
    MissingCurrentBuild,
    #[error("revert predecessor changed during verification; retry")]
    RevertPredecessorChangedDuringVerification,
    #[error("installation has no verified launcher")]
    VerifiedLauncher,
    #[error("older build's read-only profile check cannot start: {source_kind:?}; revert refused", source_kind = .0.kind())]
    OlderBuildSReadOnly(#[source] std::io::Error),
    #[error("older build refused its read-only profile check; installation remains unchanged")]
    OlderBuildRefusedReadOnly,
    #[error("older build check failed: {source_kind:?}; installation remains unchanged", source_kind = .0.kind())]
    OlderBuildCheck(#[source] std::io::Error),
    #[error("older build check could not be stopped: {source_kind:?}", source_kind = .0.kind())]
    OlderBuildCheckStopped(#[source] std::io::Error),
    #[error("older build check reap failed: {source_kind:?}", source_kind = .0.kind())]
    OlderBuildCheckReap(#[source] std::io::Error),
    #[error("older build check could not be reaped within 5 seconds")]
    OlderBuildCheckReapedWithin(#[source] tokio::time::error::Elapsed),
    #[error("older build check exceeded 10 seconds; revert refused")]
    OlderBuildCheckSeconds(#[source] tokio::time::error::Elapsed),
    #[error("LOCALAPPDATA is unknown; the installed launcher cannot select a build")]
    LocalAppDataUnknownEntry,
    #[error("local update and revert are available on Linux and Windows; this platform's launcher is not implemented yet")]
    LocalUpdateRevertAvailableLinux,
    #[error("directory publication failed: {source_kind:?}", source_kind = .0.kind())]
    DirectoryPublication(#[source] std::io::Error),
    #[error("durable directory publication is not supported on this platform")]
    DurableDirectoryPublicationSupportedPlatform,
    #[error("sign-in format recovery is available only on Windows")]
    RecoveryRequiresWindows,
    #[error("recovery requires an absolute --profile path")]
    RecoveryRequiresAbsoluteProfilePath,
    #[error("SystemRoot is unknown; recovery did not start")]
    SystemRootUnknown,
    #[error("compiled recovery operator exceeds its command bound")]
    CompiledRecoveryOperatorExceedsCommand,
    #[error("sign-in recovery cannot start: {source_kind:?}", source_kind = .0.kind())]
    SignRecoveryStart(#[source] std::io::Error),
    #[error("sign-in recovery refused; see the named error above")]
    SignRecoveryRefused,
    #[error("sign-in recovery wait failed: {source_kind:?}", source_kind = .0.kind())]
    SignRecoveryWait(#[source] std::io::Error),
    #[error("sign-in recovery cannot stop: {source_kind:?}", source_kind = .0.kind())]
    SignRecoveryStop(#[source] std::io::Error),
    #[error("sign-in recovery reap failed: {source_kind:?}", source_kind = .0.kind())]
    SignRecoveryReap(#[source] std::io::Error),
    #[error("sign-in recovery could not be reaped within five seconds")]
    SignRecoveryReapedWithinFive(#[source] tokio::time::error::Elapsed),
    #[error("sign-in recovery exceeded thirty seconds")]
    SignRecoveryThirtySeconds(#[source] tokio::time::error::Elapsed),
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
    #[error("could not verify install permissions ({0}); installation remains unchanged")]
    Unverifiable(String),
    #[cfg(windows)]
    #[error("could not verify install permissions ({0}); installation remains unchanged")]
    Read(#[source] Box<InstallationError>),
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

    #[cfg(windows)]
    pub(in crate::installation) fn read(source: InstallationError) -> Self {
        Self::Read(Box::new(source))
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
